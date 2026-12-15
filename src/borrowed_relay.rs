//! Docker Desktop runs in the owner's session and its socket stays in the
//! owner's home, which the borrowed agent's user cannot enter. A LaunchAgent
//! in that session runs this relay. It is the only way a borrowed job reaches
//! Docker: a Unix socket for the broker's job script (agent user only) and a
//! loopback TCP port for the job's runner container (host.docker.internal).
//!
//! Every request must name its job and that job's token. Container creation
//! is filtered: binds only inside that job's work directory (symlinks
//! resolved), no privileged mode, host namespaces, devices, added
//! capabilities or unconfined security options (owner, hub 20462).
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
#[cfg(target_os = "macos")]
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Root-owned: `owner` names the user whose Docker Desktop is lent.
pub(super) const DIR: &str = "/Library/CitrusDocker";
/// Owner-owned directory holding the relay socket.
pub(super) const RUN: &str = "/Library/CitrusDocker/run";
pub(super) const SOCKET: &str = "/Library/CitrusDocker/run/docker.sock";
/// Loopback port the runner container reaches as host.docker.internal.
pub(super) const PORT: u16 = 59228;
/// `<work directory name>.<token>`; the token file lives in that directory.
pub(super) const HEADER: &str = "X-Citrus-Job";
#[cfg(any(not(test), target_os = "macos"))]
pub(super) const WORK_PREFIX: &str = "/private/tmp/citrus-docker.";
#[cfg(all(test, not(target_os = "macos")))]
pub(super) const WORK_PREFIX: &str = "/tmp/citrus-docker.";
pub(super) const TOKEN_FILE: &str = "relay-token";
const AGENT: &str = "citrus";
const MAX_HEAD: usize = 64 << 10;
const MAX_CREATE: usize = 4 << 20;

pub(super) fn owner() -> Option<String> {
    let name = fs::read_to_string(Path::new(DIR).join("owner")).ok()?;
    let name = name.trim();
    (!name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)))
    .then(|| name.to_owned())
}

fn uid_of(name: &str) -> Option<libc::uid_t> {
    let name = std::ffi::CString::new(name).ok()?;
    // SAFETY: getpwnam returns a pointer into static storage or null.
    let entry = unsafe { libc::getpwnam(name.as_ptr()) };
    // SAFETY: checked for null above.
    (!entry.is_null()).then(|| unsafe { (*entry).pw_uid })
}

pub(crate) fn serve() -> Result<i32> {
    ensure!(
        cfg!(target_os = "macos"),
        "Docker Desktop relay requires macOS"
    );
    let owner = owner().context("missing Docker Desktop owner")?;
    // The LaunchAgent is loaded for every GUI session; only the owner relays.
    // SAFETY: getuid cannot fail.
    if uid_of(&owner) != Some(unsafe { libc::getuid() }) {
        return Ok(0);
    }
    let agent = uid_of(AGENT).context("missing agent user")?;
    let home = std::env::var_os("HOME").context("missing HOME")?;
    let upstream = Path::new(&home).join(".docker/run/docker.sock");
    let path = Path::new(SOCKET);
    if let Ok(meta) = fs::symlink_metadata(path) {
        ensure!(meta.file_type().is_socket(), "unexpected file at {SOCKET}");
        fs::remove_file(path)?;
    }
    let unix = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    let acl = format!("user:{AGENT} allow read,write,append,readattr,readextattr,readsecurity");
    ensure!(
        Command::new("/bin/chmod")
            .args(["+a", &acl])
            .arg(path)
            .status()?
            .success(),
        "cannot grant the agent user the relay socket"
    );
    let tcp = TcpListener::bind(("127.0.0.1", PORT))?;
    listen(unix, tcp, upstream, Policy { agent })
}

/// Verification on Mac Home: the same relay on given paths, for the current
/// user, in front of this machine's Docker Desktop.
pub(crate) fn serve_at(socket: &Path, port: u16, upstream: &Path) -> Result<i32> {
    ensure!(
        cfg!(target_os = "macos"),
        "Docker Desktop relay requires macOS"
    );
    let _ = fs::remove_file(socket);
    let unix = UnixListener::bind(socket)?;
    let tcp = TcpListener::bind(("127.0.0.1", port))?;
    // SAFETY: getuid cannot fail.
    let agent = unsafe { libc::getuid() };
    listen(unix, tcp, upstream.to_owned(), Policy { agent })
}

fn listen(unix: UnixListener, tcp: TcpListener, upstream: PathBuf, policy: Policy) -> Result<i32> {
    let agent = policy.agent;
    let up = upstream.clone();
    std::thread::spawn(move || {
        for stream in tcp.incoming() {
            let Ok(client) = stream else { continue };
            let up = up.clone();
            std::thread::spawn(move || {
                let _ = relay(client, &up, policy);
            });
        }
    });
    for stream in unix.incoming() {
        let Ok(client) = stream else { continue };
        if peer_uid(&client) != Some(agent) {
            continue;
        }
        let up = upstream.clone();
        std::thread::spawn(move || {
            let _ = relay(client, &up, policy);
        });
    }
    Ok(0)
}

#[cfg(target_os = "macos")]
fn peer_uid(stream: &UnixStream) -> Option<libc::uid_t> {
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: the descriptor is a connected Unix socket owned by `stream`.
    (unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } == 0).then_some(uid)
}

#[cfg(not(target_os = "macos"))]
fn peer_uid(_: &UnixStream) -> Option<libc::uid_t> {
    None
}

#[derive(Clone, Copy)]
struct Policy {
    /// Owner of every job's token file.
    agent: libc::uid_t,
}

trait Duplex: Read + Write + Send + 'static {
    fn split(&self) -> std::io::Result<Self>
    where
        Self: Sized;
    fn close(&self, how: Shutdown);
}

impl Duplex for UnixStream {
    fn split(&self) -> std::io::Result<Self> {
        self.try_clone()
    }
    fn close(&self, how: Shutdown) {
        let _ = self.shutdown(how);
    }
}

impl Duplex for TcpStream {
    fn split(&self) -> std::io::Result<Self> {
        self.try_clone()
    }
    fn close(&self, how: Shutdown) {
        let _ = self.shutdown(how);
    }
}

/// Requests are parsed and checked one by one; responses flow back untouched.
/// After a hijacking request (attach, exec start, Upgrade) both directions
/// become raw streams.
fn relay<C: Duplex>(client: C, upstream: &Path, policy: Policy) -> std::io::Result<()> {
    let server = UnixStream::connect(upstream)?;
    let mut to_client = client.split()?;
    let mut from_server = server.try_clone()?;
    // Responses flow back untouched; when Docker closes, so does the client's
    // read side. A refusal is written before Docker's side is closed.
    let back = std::thread::spawn(move || {
        let _ = std::io::copy(&mut from_server, &mut to_client);
        to_client.close(Shutdown::Write);
    });
    let mut reader = BufReader::new(client.split()?);
    let mut to_server = server.try_clone()?;
    let result = forward(&mut reader, &mut to_server, policy);
    match result {
        Ok(true) => {
            // Hijacked: the rest of the client stream is raw stdin.
            let _ = std::io::copy(&mut reader, &mut to_server);
            let _ = server.shutdown(Shutdown::Write);
        }
        Ok(false) => {
            let _ = server.shutdown(Shutdown::Write);
        }
        Err(Denied(message)) => {
            // The refused request never reached Docker; earlier responses are complete.
            let body = serde_json::json!({ "message": message }).to_string();
            let mut out = client.split()?;
            let _ = write!(
                out,
                "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = out.flush();
            let _ = server.shutdown(Shutdown::Both);
            let _ = back.join();
            client.close(Shutdown::Both);
            return Ok(());
        }
    }
    let _ = back.join();
    Ok(())
}

#[derive(Debug)]
struct Denied(String);

fn deny<T>(message: impl Into<String>) -> Result<T, Denied> {
    Err(Denied(message.into()))
}

impl From<std::io::Error> for Denied {
    fn from(error: std::io::Error) -> Self {
        Denied(format!("relay read error: {error}"))
    }
}

struct Head {
    method: String,
    path: String,
    lines: Vec<String>,
}

impl Head {
    fn header(&self, name: &str) -> Option<&str> {
        self.lines.iter().skip(1).find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
        })
    }

    fn single_header(&self, name: &str) -> Result<Option<&str>, Denied> {
        let mut values = self.lines.iter().skip(1).filter_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name).then(|| value.trim())
        });
        let value = values.next();
        if values.next().is_some() {
            return deny(format!("repeated {name} header"));
        }
        Ok(value)
    }
}

fn read_head(reader: &mut impl BufRead) -> Result<Option<Head>, Denied> {
    let mut lines = Vec::new();
    let mut size = 0;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            return if lines.is_empty() {
                Ok(None)
            } else {
                deny("truncated request")
            };
        }
        size += n;
        if size > MAX_HEAD {
            return deny("request head too large");
        }
        let line = line.trim_end_matches(['\r', '\n']).to_owned();
        if line.is_empty() {
            if lines.is_empty() {
                continue;
            }
            break;
        }
        if !lines.is_empty()
            && !line.split_once(':').is_some_and(|(key, _)| {
                !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
        {
            return deny("malformed request header");
        }
        lines.push(line);
    }
    let mut first = lines[0].split(' ');
    let (Some(method), Some(path)) = (first.next(), first.next()) else {
        return deny("malformed request line");
    };
    Ok(Some(Head {
        method: method.to_owned(),
        path: path.to_owned(),
        lines,
    }))
}

/// `/v1.47/containers/create?name=x` -> `/containers/create`.
fn endpoint(path: &str) -> String {
    let path = path.split('?').next().unwrap_or_default();
    let rest = path.strip_prefix("/v").and_then(|rest| {
        let (version, tail) = rest.split_once('/')?;
        version
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b'.')
            .then_some(tail)
    });
    match rest {
        Some(tail) => format!("/{tail}"),
        None => path.to_owned(),
    }
}

/// Returns true when the connection was hijacked.
fn forward(
    reader: &mut impl BufRead,
    out: &mut impl Write,
    policy: Policy,
) -> Result<bool, Denied> {
    while let Some(head) = read_head(reader)? {
        let path = endpoint(&head.path);
        let open = matches!(head.method.as_str(), "GET" | "HEAD")
            && matches!(path.as_str(), "/_ping" | "/version");
        let work = if open {
            None
        } else {
            Some(job_work(head.header(HEADER), policy)?)
        };
        for prefix in [
            "/plugins",
            "/swarm",
            "/services",
            "/secrets",
            "/configs",
            "/nodes",
            "/tasks",
            "/session",
            "/grpc",
        ] {
            if path == prefix || path.starts_with(&format!("{prefix}/")) {
                return deny(format!("{prefix} is not available to borrowed jobs"));
            }
        }
        let chunked = match head.single_header("Transfer-Encoding")? {
            None => false,
            Some(value) if value.eq_ignore_ascii_case("chunked") => true,
            Some(_) => return deny("unsupported Transfer-Encoding"),
        };
        let length = match head.single_header("Content-Length")? {
            Some(v) => Some(
                v.parse::<u64>()
                    .map_err(|_| Denied("bad Content-Length".into()))?,
            ),
            None => None,
        };
        if chunked && length.is_some() {
            return deny("ambiguous request body framing");
        }
        let hijack = head.method == "POST"
            && ((path.starts_with("/containers/") && path.ends_with("/attach"))
                || (path.starts_with("/exec/") && path.ends_with("/start")));
        if head.header("Upgrade").is_some() && !hijack {
            return deny("unexpected HTTP upgrade");
        }
        let inspect = head.method == "POST"
            && (path == "/containers/create"
                || path == "/volumes/create"
                || (path.starts_with("/containers/") && path.ends_with("/exec")));
        if inspect {
            let body = read_body(reader, chunked, length)?;
            let value: Value = if body.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&body).map_err(|_| Denied("invalid JSON body".into()))?
            };
            if path == "/containers/create" {
                check_create(&value, work.as_deref().unwrap_or(Path::new("/nonexistent")))?;
            } else if path == "/volumes/create" {
                check_volume_create(&value)?;
            } else {
                require_field_spelling(&value, &["Privileged"])?;
                if value.get("Privileged").and_then(Value::as_bool) == Some(true) {
                    return deny("privileged exec is not allowed");
                }
            }
            let body =
                serde_json::to_vec(&value).map_err(|_| Denied("invalid JSON body".into()))?;
            for line in &head.lines {
                let key = line.split(':').next().unwrap_or_default().trim();
                if key.eq_ignore_ascii_case("Content-Length")
                    || key.eq_ignore_ascii_case("Transfer-Encoding")
                {
                    continue;
                }
                write!(out, "{line}\r\n")?;
            }
            write!(out, "Content-Length: {}\r\n\r\n", body.len())?;
            out.write_all(&body)?;
        } else {
            for line in &head.lines {
                write!(out, "{line}\r\n")?;
            }
            out.write_all(b"\r\n")?;
            copy_body(reader, out, chunked, length)?;
        }
        out.flush()?;
        if hijack {
            return Ok(true);
        }
    }
    Ok(false)
}

fn read_body(
    reader: &mut impl BufRead,
    chunked: bool,
    length: Option<u64>,
) -> Result<Vec<u8>, Denied> {
    let mut body = Vec::new();
    copy_body(reader, &mut body, chunked, length)?;
    if chunked {
        // copy_body keeps the chunk framing; decode it for inspection.
        return dechunk(&body);
    }
    Ok(body)
}

fn copy_body(
    reader: &mut impl BufRead,
    out: &mut impl Write,
    chunked: bool,
    length: Option<u64>,
) -> Result<(), Denied> {
    if chunked {
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line)? == 0 {
                return deny("truncated chunked body");
            }
            out.write_all(line.as_bytes())?;
            let size = u64::from_str_radix(line.trim().split(';').next().unwrap_or_default(), 16)
                .map_err(|_| Denied("bad chunk size".into()))?;
            if size == 0 {
                // Trailers until an empty line.
                loop {
                    let mut trailer = String::new();
                    if reader.read_line(&mut trailer)? == 0 {
                        return deny("truncated chunk trailer");
                    }
                    out.write_all(trailer.as_bytes())?;
                    if trailer.trim().is_empty() {
                        return Ok(());
                    }
                }
            }
            let copied = std::io::copy(&mut reader.by_ref().take(size + 2), out)?;
            if copied != size + 2 {
                return deny("truncated chunk");
            }
        }
    } else if let Some(length) = length {
        let copied = std::io::copy(&mut reader.by_ref().take(length), out)?;
        if copied != length {
            return deny("truncated body");
        }
    }
    Ok(())
}

fn dechunk(framed: &[u8]) -> Result<Vec<u8>, Denied> {
    let mut reader = BufReader::new(framed);
    let mut body = Vec::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let size = usize::from_str_radix(line.trim().split(';').next().unwrap_or_default(), 16)
            .map_err(|_| Denied("bad chunk size".into()))?;
        if size == 0 {
            return Ok(body);
        }
        if body.len() + size > MAX_CREATE {
            return deny("request body too large");
        }
        let mut chunk = vec![0; size + 2];
        reader.read_exact(&mut chunk)?;
        body.extend_from_slice(&chunk[..size]);
    }
}

/// The work directory of the job named in the header, after its token matches.
fn job_work(header: Option<&str>, policy: Policy) -> Result<PathBuf, Denied> {
    let Some((name, token)) = header.and_then(|h| h.rsplit_once('.')) else {
        return deny(format!("{HEADER} is required"));
    };
    let suffix = name.strip_prefix("citrus-docker.").unwrap_or_default();
    if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return deny("unknown job");
    }
    let work = PathBuf::from(format!("{WORK_PREFIX}{suffix}"));
    let root = fs::symlink_metadata(&work).map_err(|_| Denied("unknown job".into()))?;
    if !root.is_dir() || root.uid() != policy.agent {
        return deny("unknown job");
    }
    let file = work.join(TOKEN_FILE);
    let meta = fs::symlink_metadata(&file).map_err(|_| Denied("unknown job".into()))?;
    if !meta.is_file() || meta.uid() != policy.agent {
        return deny("unknown job");
    }
    let expected = fs::read_to_string(&file).map_err(|_| Denied("unknown job".into()))?;
    let expected = expected.trim();
    if expected.len() != 64
        || token.len() != expected.len()
        || token
            .bytes()
            .zip(expected.bytes())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            != 0
    {
        return deny("unknown job");
    }
    Ok(work)
}

/// A bind source must resolve inside the job's work directory.
fn bind_allowed(source: &str, work: &Path) -> bool {
    if !source.starts_with('/') {
        // A volume name is not a relative host path.
        return source
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
            && source
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b));
    }
    let source = if cfg!(target_os = "macos")
        && let Some(rest) = source.strip_prefix("/tmp/")
    {
        PathBuf::from("/private/tmp").join(rest)
    } else {
        PathBuf::from(source)
    };
    if source
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return false;
    }
    // Docker must never create or resolve a host path that the relay could not check.
    fs::canonicalize(&source).is_ok_and(|resolved| resolved == source && resolved.starts_with(work))
}

fn check_volume_create(value: &Value) -> Result<(), Denied> {
    let Some(fields) = value.as_object() else {
        return deny("invalid volume request");
    };
    for (name, value) in fields {
        if name.eq_ignore_ascii_case("Driver") && !matches!(value.as_str(), Some("" | "local")) {
            return deny("custom volume drivers are not allowed");
        }
        if name.eq_ignore_ascii_case("DriverOpts")
            && !value.is_null()
            && !value.as_object().is_some_and(|options| options.is_empty())
        {
            return deny("volume driver options are not allowed");
        }
    }
    Ok(())
}

fn check_create(value: &Value, work: &Path) -> Result<(), Denied> {
    require_field_spelling(value, &["HostConfig"])?;
    let host = value.get("HostConfig").unwrap_or(&Value::Null);
    require_field_spelling(
        host,
        &[
            "Privileged",
            "PidMode",
            "IpcMode",
            "UTSMode",
            "UsernsMode",
            "CgroupnsMode",
            "Devices",
            "DeviceRequests",
            "CapAdd",
            "VolumesFrom",
            "DeviceCgroupRules",
            "SecurityOpt",
            "Binds",
            "Mounts",
        ],
    )?;
    if host.get("Privileged").and_then(Value::as_bool) == Some(true) {
        return deny("privileged containers are not allowed");
    }
    // NetworkMode=host is Docker Desktop's VM network, not the Mac's (lead, 13.12);
    // Citrus runs image checks with it.
    for key in [
        "PidMode",
        "IpcMode",
        "UTSMode",
        "UsernsMode",
        "CgroupnsMode",
    ] {
        if host.get(key).and_then(Value::as_str) == Some("host") {
            return deny(format!("{key}=host is not allowed"));
        }
    }
    for key in [
        "Devices",
        "DeviceRequests",
        "CapAdd",
        "VolumesFrom",
        "DeviceCgroupRules",
    ] {
        if host
            .get(key)
            .and_then(Value::as_array)
            .is_some_and(|items| !items.is_empty())
        {
            return deny(format!("{key} is not allowed"));
        }
    }
    if let Some(options) = host.get("SecurityOpt").and_then(Value::as_array) {
        for option in options {
            let option = option.as_str().unwrap_or_default().to_ascii_lowercase();
            if option.contains("unconfined") || option.starts_with("no-new-privileges=false") {
                return deny(format!("SecurityOpt {option} is not allowed"));
            }
        }
    }
    if let Some(binds) = host.get("Binds").and_then(Value::as_array) {
        for bind in binds {
            let source = bind.as_str().unwrap_or_default().split(':');
            let mut fields = source;
            let source = fields.next().unwrap_or_default();
            if !bind_allowed(source, work) {
                return deny(format!("bind {source} is outside the job"));
            }
            if fields.nth(1).is_some_and(|options| {
                options
                    .split(',')
                    .any(|value| matches!(value, "shared" | "rshared" | "slave" | "rslave"))
            }) {
                return deny("shared bind propagation is not allowed");
            }
        }
    }
    if let Some(mounts) = host.get("Mounts").and_then(Value::as_array) {
        for mount in mounts {
            require_field_spelling(mount, &["Type", "Source", "VolumeOptions", "BindOptions"])?;
            match mount
                .get("Type")
                .and_then(Value::as_str)
                .unwrap_or("volume")
            {
                "volume" | "tmpfs" => {
                    let options = mount.get("VolumeOptions").unwrap_or(&Value::Null);
                    require_field_spelling(options, &["DriverConfig"])?;
                    if mount.get("Type").and_then(Value::as_str) == Some("volume")
                        && options.get("DriverConfig").is_some_and(|d| !d.is_null())
                    {
                        return deny("volume driver options are not allowed");
                    }
                }
                "bind" => {
                    let source = mount
                        .get("Source")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if !source.starts_with('/') || !bind_allowed(source, work) {
                        return deny(format!("bind {source} is outside the job"));
                    }
                    let options = mount.get("BindOptions").unwrap_or(&Value::Null);
                    require_field_spelling(options, &["CreateMountpoint", "Propagation"])?;
                    if options.get("CreateMountpoint").and_then(Value::as_bool) == Some(true)
                        || options
                            .get("Propagation")
                            .and_then(Value::as_str)
                            .is_some_and(|value| !matches!(value, "" | "private" | "rprivate"))
                    {
                        return deny("bind creation and shared propagation are not allowed");
                    }
                }
                other => return deny(format!("mount type {other} is not allowed")),
            }
        }
    }
    Ok(())
}

fn require_field_spelling(value: &Value, protected: &[&str]) -> Result<(), Denied> {
    if let Some(fields) = value.as_object() {
        for field in fields.keys() {
            if protected
                .iter()
                .any(|key| field.eq_ignore_ascii_case(key) && field.as_str() != *key)
            {
                return deny("noncanonical Docker request field");
            }
        }
    }
    Ok(())
}

/// Docker answers `/_ping` through the relay.
pub(super) fn ping(socket: &Path) -> bool {
    let Ok(mut stream) = UnixStream::connect(socket) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
    if stream
        .write_all(b"GET /_ping HTTP/1.0\r\nHost: docker\r\n\r\n")
        .is_err()
    {
        return false;
    }
    let mut reply = Vec::new();
    let _ = stream.take(4096).read_to_end(&mut reply);
    reply.starts_with(b"HTTP/1.0 200") || reply.starts_with(b"HTTP/1.1 200")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn me() -> Policy {
        // SAFETY: getuid cannot fail.
        Policy {
            agent: unsafe { libc::getuid() },
        }
    }

    #[test]
    fn create_is_limited_to_the_job() {
        let work = tempfile::tempdir().unwrap();
        let work = work.path().canonicalize().unwrap();
        let inside = work.join("tree");
        fs::create_dir(&inside).unwrap();
        std::os::unix::fs::symlink("/etc", inside.join("escape")).unwrap();
        let ok = json!({"HostConfig": {"Binds": [format!("{}:/w", inside.display()), "cache:/c"],
            "Mounts": [{"Type": "bind", "Source": inside.display().to_string(), "Target": "/x"},
                       {"Type": "tmpfs", "Target": "/t"}], "NetworkMode": "host"}});
        assert!(check_create(&ok, &work).is_ok());
        assert!(bind_allowed("job-cache", &work));
        assert!(!bind_allowed("tree/missing", &work));
        assert!(!bind_allowed(
            &inside.join("missing").to_string_lossy(),
            &work
        ));
        assert!(check_volume_create(&json!({"Driver": "local"})).is_ok());
        assert!(check_volume_create(&json!({"DriverOpts": {"option": "value"}})).is_err());
        for bad in [
            json!({"HostConfig": {"Binds": ["/private/var:/v"]}}),
            json!({"HostConfig": {"Binds": ["/private/tmp:/v"]}}),
            json!({"HostConfig": {"Binds": ["/tmp:/v"]}}),
            json!({"HostConfig": {"Binds": ["/private:/v"]}}),
            json!({"HostConfig": {"Binds": ["/:/v"]}}),
            json!({"HostConfig": {"Binds": ["/Users:/v"]}}),
            json!({"HostConfig": {"Binds": [format!("{}x:/v", work.display())]}}),
            json!({"HostConfig": {"Mounts": [{"Type": "bind", "Source": "/private", "Target": "/v"}]}}),
            json!({"HostConfig": {"Binds": [format!("{}/../..:/v", work.display())]}}),
            json!({"HostConfig": {"Binds": [format!("{}:/v", inside.join("escape").display())]}}),
            json!({"HostConfig": {"Mounts": [{"Type": "bind", "Source": "/Volumes", "Target": "/v"}]}}),
            json!({"HostConfig": {"Mounts": [{"Type": "npipe", "Source": "x", "Target": "/v"}]}}),
            json!({"HostConfig": {"Privileged": true}}),
            json!({"HostConfig": {"PidMode": "host"}}),
            json!({"HostConfig": {"Devices": [{"PathOnHost": "/dev/kvm"}]}}),
            json!({"HostConfig": {"CapAdd": ["SYS_ADMIN"]}}),
            json!({"HostConfig": {"SecurityOpt": ["seccomp=unconfined"]}}),
            json!({"HostConfig": {"VolumesFrom": ["owner-container"]}}),
            json!({"HostConfig": {"Binds": [format!("{}:/v:rshared", inside.display())]}}),
            json!({"HostConfig": {"Mounts": [{"Type": "bind", "Source": inside.display().to_string(), "Target": "/v", "BindOptions": {"CreateMountpoint": true}}]}}),
        ] {
            assert!(check_create(&bad, &work).is_err(), "{bad}");
        }
    }

    #[test]
    fn requests_need_the_job_token_and_hijack_switches_to_raw() {
        let work = tempfile::Builder::new()
            .prefix("citrus-docker.")
            .tempdir_in(Path::new(WORK_PREFIX).parent().unwrap())
            .unwrap();
        let name = work
            .path()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let token = "a".repeat(64);
        fs::write(work.path().join(TOKEN_FILE), &token).unwrap();
        let header = format!("{HEADER}: {name}.{token}");
        let run = |request: String| {
            let mut out = Vec::new();
            let result = forward(&mut BufReader::new(request.as_bytes()), &mut out, me());
            (
                result.map_err(|d| d.0),
                String::from_utf8_lossy(&out).into_owned(),
            )
        };
        let (ok, _) = run("GET /_ping HTTP/1.1\r\nHost: d\r\n\r\n".into());
        assert_eq!(ok, Ok(false));
        assert!(
            run("GET /containers/json HTTP/1.1\r\nHost: d\r\n\r\n".into())
                .0
                .is_err()
        );
        let wrong = format!("{HEADER}: {name}.{}", "b".repeat(64));
        assert!(
            run(format!("GET /info HTTP/1.1\r\n{wrong}\r\n\r\n"))
                .0
                .is_err()
        );
        let body = r#"{"Image":"x","HostConfig":{"Privileged":true}}"#;
        let create = format!(
            "POST /v1.47/containers/create HTTP/1.1\r\n{header}\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        assert!(run(create).0.unwrap_err().contains("privileged"));
        let body = r#"{"Image":"x"}"#;
        let chunked = format!(
            "POST /containers/create HTTP/1.1\r\n{header}\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{body}\r\n0\r\n\r\nGET /info HTTP/1.1\r\n{header}\r\n\r\n",
            body.len()
        );
        let (ok, out) = run(chunked);
        assert_eq!(ok, Ok(false));
        assert!(out.contains(&format!("Content-Length: {}\r\n\r\n{body}", body.len())));
        assert!(out.contains("GET /info"));
        let attach = format!(
            "POST /containers/x/attach?stream=1 HTTP/1.1\r\n{header}\r\nUpgrade: tcp\r\n\r\nraw"
        );
        assert_eq!(run(attach).0, Ok(true));
        assert!(
            run(format!("GET /plugins HTTP/1.1\r\n{header}\r\n\r\n"))
                .0
                .is_err()
        );
    }

    #[test]
    fn a_reply_ends_when_docker_closes() {
        let dir = tempfile::tempdir().unwrap();
        let upstream = dir.path().join("up.sock");
        let server = UnixListener::bind(&upstream).unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = server.accept().unwrap();
            assert!(read_head(&mut BufReader::new(&stream)).unwrap().is_some());
            stream.write_all(b"HTTP/1.0 200 OK\r\n\r\nOK").unwrap();
        });
        let (mut client, relayed) = UnixStream::pair().unwrap();
        let up = upstream.clone();
        std::thread::spawn(move || relay(relayed, &up, me()));
        client
            .write_all(b"GET /_ping HTTP/1.0\r\nHost: d\r\n\r\n")
            .unwrap();
        client
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let mut reply = String::new();
        client.read_to_string(&mut reply).unwrap();
        assert!(reply.ends_with("OK"), "{reply}");
    }

    #[test]
    fn a_refusal_reaches_the_client() {
        let dir = tempfile::tempdir().unwrap();
        let upstream = dir.path().join("up.sock");
        let _server = UnixListener::bind(&upstream).unwrap();
        let (mut client, relayed) = UnixStream::pair().unwrap();
        let up = upstream.clone();
        let worker = std::thread::spawn(move || relay(relayed, &up, me()));
        client
            .write_all(b"GET /containers/json HTTP/1.0\r\nHost: d\r\n\r\n")
            .unwrap();
        let mut reply = String::new();
        client.read_to_string(&mut reply).unwrap();
        assert!(reply.starts_with("HTTP/1.1 403 "), "{reply}");
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn ping_through_a_unix_socket() {
        let dir = tempfile::tempdir().unwrap();
        let upstream = dir.path().join("up.sock");
        let server = UnixListener::bind(&upstream).unwrap();
        std::thread::spawn(move || {
            for stream in server.incoming() {
                let mut stream = stream.unwrap();
                assert!(read_head(&mut BufReader::new(&stream)).unwrap().is_some());
                stream.write_all(b"HTTP/1.1 200 OK\r\n\r\nOK").unwrap();
            }
        });
        let front = dir.path().join("front.sock");
        let listener = UnixListener::bind(&front).unwrap();
        let up = upstream.clone();
        std::thread::spawn(move || {
            for client in listener.incoming() {
                let up = up.clone();
                std::thread::spawn(move || relay(client.unwrap(), &up, me()));
            }
        });
        assert!(ping(&front));
        assert!(!ping(&dir.path().join("missing.sock")));
        let stream = UnixStream::connect(&front).unwrap();
        #[cfg(target_os = "macos")]
        // SAFETY: getuid cannot fail.
        assert_eq!(peer_uid(&stream), Some(unsafe { libc::getuid() }));
        #[cfg(not(target_os = "macos"))]
        assert_eq!(peer_uid(&stream), None);
    }
}
