//! Docker Desktop runs in the owner's session and its socket stays in the
//! owner's home, which the borrowed agent's user cannot enter. A LaunchAgent
//! in that session runs this relay: it re-exposes the socket at one path that
//! only the agent user may open, and checks the peer of every connection.
use anyhow::{Context, Result, ensure};
use std::fs;
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::Command;

/// Root-owned: `owner` names the user whose Docker Desktop is lent.
pub(super) const DIR: &str = "/Library/CitrusDocker";
/// Owner-owned directory holding the relay socket.
pub(super) const RUN: &str = "/Library/CitrusDocker/run";
pub(super) const SOCKET: &str = "/Library/CitrusDocker/run/docker.sock";
const AGENT: &str = "citrus";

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
    let listener = UnixListener::bind(path)?;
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
    for stream in listener.incoming() {
        let Ok(client) = stream else { continue };
        if peer_uid(&client) != Some(agent) {
            continue;
        }
        let upstream = upstream.clone();
        std::thread::spawn(move || {
            let _ = pipe(client, &upstream);
        });
    }
    Ok(0)
}

fn peer_uid(stream: &UnixStream) -> Option<libc::uid_t> {
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: the descriptor is a connected Unix socket owned by `stream`.
    (unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } == 0).then_some(uid)
}

fn pipe(client: UnixStream, upstream: &Path) -> std::io::Result<()> {
    let server = UnixStream::connect(upstream)?;
    let (mut from_client, mut to_server) = (client.try_clone()?, server.try_clone()?);
    let up = std::thread::spawn(move || {
        let _ = std::io::copy(&mut from_client, &mut to_server);
        let _ = to_server.shutdown(Shutdown::Write);
    });
    let (mut from_server, mut to_client) = (server, client);
    let _ = std::io::copy(&mut from_server, &mut to_client);
    let _ = to_client.shutdown(Shutdown::Write);
    let _ = up.join();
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

    #[test]
    fn relay_copies_both_directions_and_pings() {
        let dir = tempfile::tempdir().unwrap();
        let upstream = dir.path().join("up.sock");
        let server = UnixListener::bind(&upstream).unwrap();
        std::thread::spawn(move || {
            for stream in server.incoming() {
                let mut stream = stream.unwrap();
                let mut request = [0u8; 64];
                let _ = stream.read(&mut request).unwrap();
                stream.write_all(b"HTTP/1.1 200 OK\r\n\r\nOK").unwrap();
            }
        });
        let front = dir.path().join("front.sock");
        let listener = UnixListener::bind(&front).unwrap();
        let up = upstream.clone();
        std::thread::spawn(move || {
            for client in listener.incoming() {
                let up = up.clone();
                std::thread::spawn(move || pipe(client.unwrap(), &up));
            }
        });
        assert!(ping(&front));
        assert!(!ping(&dir.path().join("missing.sock")));
        let stream = UnixStream::connect(&front).unwrap();
        // SAFETY: getuid cannot fail.
        assert_eq!(peer_uid(&stream), Some(unsafe { libc::getuid() }));
    }
}
