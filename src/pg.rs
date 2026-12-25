//! A synchronous PostgreSQL client: the part of the `postgres` crate Citrus
//! uses, on std sockets and rustls, without tokio.
//!
//! Protocol 3.0: startup (trust, cleartext, MD5 and SCRAM-SHA-256), simple
//! queries for batches, the extended protocol for statements with `$N`
//! parameters, transactions, COPY as text, and LISTEN/NOTIFY notifications. Parameters go
//! as text (byte strings as binary) and results come back as text, decoded by
//! the Rust type a caller asks for. URLs are `postgres://user:secret@host:port/db?sslmode=…`
//! (or `key=value` pairs); `sslmode` is disable, prefer (default) or require,
//! and TLS verifies the server against the roots the caller passes.
//!
//! Passwords go into SCRAM as they are, without SASLprep: one outside ASCII may have to be
//! written in its normalized form. An option this client cannot honour is refused.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::fd::AsRawFd as _;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

// ---------------------------------------------------------------- errors

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SqlState(Cow<'static, str>);

impl SqlState {
    pub const T_R_DEADLOCK_DETECTED: SqlState = SqlState(Cow::Borrowed("40P01"));
    pub const T_R_SERIALIZATION_FAILURE: SqlState = SqlState(Cow::Borrowed("40001"));
}

/// An ErrorResponse from the server.
#[derive(Debug, Clone)]
pub struct DbError {
    severity: String,
    code: SqlState,
    message: String,
    detail: Option<String>,
    hint: Option<String>,
}

impl DbError {
    fn parse(body: &[u8]) -> DbError {
        let mut error = DbError {
            severity: String::new(),
            code: SqlState(Cow::Borrowed("XX000")),
            message: String::new(),
            detail: None,
            hint: None,
        };
        let mut rest = body;
        while let Some((&kind, tail)) = rest.split_first() {
            if kind == 0 {
                break;
            }
            let end = tail.iter().position(|&b| b == 0).unwrap_or(tail.len());
            let value = String::from_utf8_lossy(&tail[..end]).into_owned();
            rest = tail.get(end + 1..).unwrap_or(&[]);
            match kind {
                b'S' if error.severity.is_empty() => error.severity = value,
                b'V' => error.severity = value,
                b'C' => error.code = SqlState(Cow::Owned(value)),
                b'M' => error.message = value,
                b'D' => error.detail = Some(value),
                b'H' => error.hint = Some(value),
                _ => {}
            }
        }
        error
    }

    pub fn code(&self) -> &SqlState {
        &self.code
    }
}

impl fmt::Display for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.severity, self.message)?;
        if let Some(detail) = &self.detail {
            write!(f, "\nDETAIL: {detail}")?;
        }
        if let Some(hint) = &self.hint {
            write!(f, "\nHINT: {hint}")?;
        }
        Ok(())
    }
}

impl std::error::Error for DbError {}

#[derive(Debug)]
enum Kind {
    Db(DbError),
    Io(io::Error),
    Connect(io::Error),
    Tls(String),
    Config(String),
    Auth(String),
    Protocol(String),
    Column(String),
    Decode(String),
    Closed,
}

#[derive(Debug)]
pub struct Error(Box<Kind>);

impl Error {
    fn new(kind: Kind) -> Error {
        Error(Box::new(kind))
    }
    fn protocol(message: impl Into<String>) -> Error {
        Error::new(Kind::Protocol(message.into()))
    }
    fn config(message: impl Into<String>) -> Error {
        Error::new(Kind::Config(message.into()))
    }

    /// The SQLSTATE of a server error.
    pub fn code(&self) -> Option<&SqlState> {
        self.as_db_error().map(DbError::code)
    }

    pub fn as_db_error(&self) -> Option<&DbError> {
        match &*self.0 {
            Kind::Db(error) => Some(error),
            _ => None,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &*self.0 {
            Kind::Db(error) => write!(f, "db error: {error}"),
            Kind::Io(error) => write!(f, "error communicating with the server: {error}"),
            Kind::Connect(error) => write!(f, "error connecting to server: {error}"),
            Kind::Tls(error) => write!(f, "error performing TLS handshake: {error}"),
            Kind::Config(error) => write!(f, "invalid configuration: {error}"),
            Kind::Auth(error) => write!(f, "authentication error: {error}"),
            Kind::Protocol(error) => write!(f, "unexpected message from server: {error}"),
            Kind::Column(error) => write!(f, "invalid column `{error}`"),
            Kind::Decode(error) => write!(f, "error deserializing column: {error}"),
            Kind::Closed => f.write_str("connection closed"),
        }
    }
}

/// No `source`: `Display` already includes the cause, and an error chain
/// printed with `{:#}` would repeat it.
impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Error {
        match error.kind() {
            io::ErrorKind::UnexpectedEof => Error::new(Kind::Closed),
            _ => Error::new(Kind::Io(error)),
        }
    }
}

// ---------------------------------------------------------------- config

#[derive(Debug, Clone, Copy, PartialEq)]
enum SslMode {
    Disable,
    Prefer,
    Require,
}

#[derive(Debug, Clone)]
struct Config {
    user: Option<String>,
    password: Option<Vec<u8>>,
    dbname: Option<String>,
    options: Option<String>,
    application_name: Option<String>,
    hosts: Vec<String>,
    ports: Vec<u16>,
    ssl: SslMode,
    connect_timeout: Option<Duration>,
    keepalive: Keepalive,
}

/// Finds a connection whose other end is gone while a query waits for its answer.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Keepalive {
    on: bool,
    /// Seconds of silence before the first probe, seconds between probes, their number.
    idle: u32,
    interval: u32,
    probes: u32,
}

const KEEPALIVE: Keepalive = Keepalive {
    on: true,
    idle: 60,
    interval: 15,
    probes: 4,
};

/// TLS and authentication together, when the URL has no `connect_timeout`.
const HANDSHAKE: Duration = Duration::from_secs(60);
/// The longest message a server sends (its allocation limit).
const LONGEST: usize = 0x3fff_ffff;

/// A `%` that starts no code stands for itself. Nothing of the text is ever in an error: it
/// may be a password.
fn percent_decode(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let digit = |at: usize| (*bytes.get(at)? as char).to_digit(16);
            if let (Some(high), Some(low)) = (digit(i + 1), digit(i + 2)) {
                out.push((high * 16 + low) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn decoded(text: &str) -> Result<String, Error> {
    String::from_utf8(percent_decode(text)).map_err(|_| Error::config("invalid UTF-8 in the URL"))
}

impl Config {
    fn parse(text: &str) -> Result<Config, Error> {
        let mut config = Config {
            user: None,
            password: None,
            dbname: None,
            options: None,
            application_name: None,
            hosts: Vec::new(),
            ports: Vec::new(),
            ssl: SslMode::Prefer,
            connect_timeout: None,
            keepalive: KEEPALIVE,
        };
        let rest = text
            .strip_prefix("postgresql://")
            .or_else(|| text.strip_prefix("postgres://"));
        match rest {
            Some(rest) => config.url(rest)?,
            None => config.pairs(text)?,
        }
        Ok(config)
    }

    fn url(&mut self, rest: &str) -> Result<(), Error> {
        // Credentials end at the first `@`: a password may have `/` and `?` in it.
        let rest = match rest.split_once('@') {
            Some((credentials, rest)) => {
                match credentials.split_once(':') {
                    Some((user, password)) => {
                        self.user = Some(decoded(user)?);
                        self.password = Some(percent_decode(password));
                    }
                    None => self.user = Some(decoded(credentials)?),
                }
                rest
            }
            None => rest,
        };
        let (rest, query) = match rest.split_once('?') {
            Some((rest, query)) => (rest, Some(query)),
            None => (rest, None),
        };
        let (hosts, path) = match rest.split_once('/') {
            Some((hosts, path)) => (hosts, Some(path)),
            None => (rest, None),
        };
        for host in hosts.split(',').filter(|h| !h.is_empty()) {
            let (name, port) = if let Some(inner) = host.strip_prefix('[') {
                let (name, after) = inner
                    .split_once(']')
                    .ok_or_else(|| Error::config("unterminated [ in a host"))?;
                (name, after.strip_prefix(':'))
            } else {
                match host.rsplit_once(':') {
                    Some((name, port)) => (name, Some(port)),
                    None => (host, None),
                }
            };
            if !name.is_empty() {
                self.hosts.push(decoded(name)?);
            }
            if let Some(port) = port {
                self.set("port", port)?;
            }
        }
        if let Some(path) = path.filter(|p| !p.is_empty()) {
            self.dbname = Some(decoded(path)?);
        }
        for pair in query
            .into_iter()
            .flat_map(|q| q.split('&'))
            .filter(|p| !p.is_empty())
        {
            let (key, value) = pair
                .split_once('=')
                .ok_or_else(|| Error::config("a URL parameter without `=`"))?;
            self.set(&decoded(key)?, &decoded(value)?)?;
        }
        Ok(())
    }

    /// `host=… user=… password='a b'`.
    fn pairs(&mut self, text: &str) -> Result<(), Error> {
        let mut chars = text.chars().peekable();
        loop {
            while chars.peek().is_some_and(|c| c.is_whitespace()) {
                chars.next();
            }
            if chars.peek().is_none() {
                return Ok(());
            }
            let key: String =
                std::iter::from_fn(|| chars.next_if(|c| *c != '=' && !c.is_whitespace())).collect();
            while chars.peek().is_some_and(|c| c.is_whitespace()) {
                chars.next();
            }
            if chars.next() != Some('=') {
                return Err(Error::config("a key without `=`"));
            }
            while chars.peek().is_some_and(|c| c.is_whitespace()) {
                chars.next();
            }
            let mut value = String::new();
            if chars.peek() == Some(&'\'') {
                chars.next();
                loop {
                    match chars.next() {
                        Some('\\') => value.extend(chars.next()),
                        Some('\'') => break,
                        Some(c) => value.push(c),
                        None => return Err(Error::config("unterminated quoted value")),
                    }
                }
            } else {
                while let Some(c) = chars.next_if(|c| !c.is_whitespace()) {
                    if c == '\\' {
                        value.extend(chars.next());
                    } else {
                        value.push(c);
                    }
                }
            }
            self.set(&key, &value)?;
        }
    }

    fn set(&mut self, key: &str, value: &str) -> Result<(), Error> {
        match key {
            "user" => self.user = Some(value.to_owned()),
            "password" => self.password = Some(value.as_bytes().to_vec()),
            "dbname" => self.dbname = Some(value.to_owned()),
            "options" => self.options = Some(value.to_owned()),
            "application_name" => self.application_name = Some(value.to_owned()),
            "host" => self.hosts.extend(value.split(',').map(str::to_owned)),
            "port" => {
                for port in value.split(',') {
                    self.ports.push(if port.is_empty() {
                        5432
                    } else {
                        port.parse().map_err(|_| Error::config("invalid port"))?
                    });
                }
            }
            "sslmode" => {
                self.ssl = match value {
                    "disable" => SslMode::Disable,
                    "prefer" => SslMode::Prefer,
                    "require" => SslMode::Require,
                    _ => {
                        return Err(Error::config(
                            "sslmode is one of disable, prefer and require",
                        ));
                    }
                }
            }
            "connect_timeout" => {
                let seconds: i64 = value
                    .parse()
                    .map_err(|_| Error::config("invalid connect_timeout"))?;
                self.connect_timeout = (seconds > 0).then(|| Duration::from_secs(seconds as u64));
            }
            "keepalives" => self.keepalive.on = value != "0",
            "keepalives_idle" | "keepalives_interval" | "keepalives_retries" => {
                let number: i64 = value
                    .parse()
                    .map_err(|_| Error::config(format!("invalid {key}")))?;
                // As libpq: zero and less mean the default.
                if let Some(number) = u32::try_from(number).ok().filter(|n| *n > 0) {
                    match key {
                        "keepalives_idle" => self.keepalive.idle = number,
                        "keepalives_interval" => self.keepalive.interval = number,
                        _ => self.keepalive.probes = number,
                    }
                }
            }
            // The values that ask for nothing beyond what is done.
            "channel_binding" if matches!(value, "disable" | "prefer") => {}
            "target_session_attrs" if value == "any" => {}
            "load_balance_hosts" if value == "disable" => {}
            "sslnegotiation" if value == "postgres" => {}
            "channel_binding"
            | "target_session_attrs"
            | "load_balance_hosts"
            | "sslnegotiation"
            | "sslrootcert"
            | "hostaddr"
            | "tcp_user_timeout" => {
                return Err(Error::config(format!("this `{key}` is not supported")));
            }
            _ => return Err(Error::config("unknown option")),
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- transport

enum Raw {
    Tcp(TcpStream),
    Unix(UnixStream),
}

/// While `until` is set, every read ends by then: a handshake of many reads has one deadline.
struct Socket {
    raw: Raw,
    until: Option<Instant>,
}

impl Socket {
    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match &self.raw {
            Raw::Tcp(socket) => socket.set_read_timeout(timeout),
            Raw::Unix(socket) => socket.set_read_timeout(timeout),
        }
    }
    fn set_nonblocking(&self, on: bool) -> io::Result<()> {
        match &self.raw {
            Raw::Tcp(socket) => socket.set_nonblocking(on),
            Raw::Unix(socket) => socket.set_nonblocking(on),
        }
    }
}

impl Read for Socket {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let late = || io::Error::new(io::ErrorKind::TimedOut, "no answer to the handshake");
        loop {
            if let Some(until) = self.until {
                let left = until.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(late());
                }
                self.set_read_timeout(Some(left))?;
            }
            let read = match &mut self.raw {
                Raw::Tcp(socket) => socket.read(buf),
                Raw::Unix(socket) => socket.read(buf),
            };
            match read {
                // A signal ends a read with a timeout, and rustls does not repeat it.
                Err(error)
                    if self.until.is_some() && error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if self.until.is_some() && error.kind() == io::ErrorKind::WouldBlock => {
                    return Err(late());
                }
                read => return read,
            }
        }
    }
}

impl Write for Socket {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match &mut self.raw {
            Raw::Tcp(socket) => socket.write(buf),
            Raw::Unix(socket) => socket.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match &mut self.raw {
            Raw::Tcp(socket) => socket.flush(),
            Raw::Unix(socket) => socket.flush(),
        }
    }
}

enum Stream {
    Plain(Socket),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, Socket>>),
}

impl Stream {
    fn socket(&self) -> &Socket {
        match self {
            Stream::Plain(socket) => socket,
            Stream::Tls(tls) => &tls.sock,
        }
    }
    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.socket().set_read_timeout(timeout)
    }
    fn set_nonblocking(&self, on: bool) -> io::Result<()> {
        self.socket().set_nonblocking(on)
    }
    /// The handshake is over: reads wait as long as a query takes.
    fn settled(&mut self) -> io::Result<()> {
        match self {
            Stream::Plain(socket) => socket.until = None,
            Stream::Tls(tls) => tls.sock.until = None,
        }
        self.set_read_timeout(None)
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(socket) => socket.read(buf),
            Stream::Tls(tls) => tls.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(socket) => socket.write(buf),
            Stream::Tls(tls) => tls.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Stream::Plain(socket) => socket.flush(),
            Stream::Tls(tls) => tls.flush(),
        }
    }
}

/// Frontend messages, built into one buffer and sent together.
#[derive(Default)]
struct Out(Vec<u8>);

impl Out {
    fn begin(&mut self, kind: u8) -> usize {
        self.0.push(kind);
        let at = self.0.len();
        self.0.extend([0; 4]);
        at
    }
    fn end(&mut self, at: usize) {
        let len = (self.0.len() - at) as u32;
        self.0[at..at + 4].copy_from_slice(&len.to_be_bytes());
    }
    fn cstr(&mut self, text: &str) {
        self.0.extend(text.as_bytes());
        self.0.push(0);
    }
    fn i16(&mut self, value: i16) {
        self.0.extend(value.to_be_bytes());
    }
    fn i32(&mut self, value: i32) {
        self.0.extend(value.to_be_bytes());
    }
}

/// A backend message: its type byte and body.
struct Message {
    kind: u8,
    body: Vec<u8>,
}

/// Reads fields of a message body.
struct Fields<'a>(&'a [u8]);

impl<'a> Fields<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], Error> {
        if self.0.len() < n {
            return Err(Error::protocol("short message"));
        }
        let (head, tail) = self.0.split_at(n);
        self.0 = tail;
        Ok(head)
    }
    fn i16(&mut self) -> Result<i16, Error> {
        Ok(i16::from_be_bytes(
            self.take(2)?.try_into().expect("2 bytes"),
        ))
    }
    fn i32(&mut self) -> Result<i32, Error> {
        Ok(i32::from_be_bytes(
            self.take(4)?.try_into().expect("4 bytes"),
        ))
    }
    fn cstr(&mut self) -> Result<&'a str, Error> {
        let end = self
            .0
            .iter()
            .position(|&b| b == 0)
            .ok_or_else(|| Error::protocol("unterminated string"))?;
        let text =
            std::str::from_utf8(&self.0[..end]).map_err(|_| Error::protocol("invalid UTF-8"))?;
        self.0 = &self.0[end + 1..];
        Ok(text)
    }
}

// ---------------------------------------------------------------- client

#[derive(Debug, Clone)]
pub struct Column {
    name: String,
}

/// A statement prepared on one connection.
#[derive(Debug, Clone)]
pub struct Statement(Arc<StatementInner>);

#[derive(Debug)]
struct StatementInner {
    name: String,
    columns: Arc<Vec<Column>>,
}

/// A NOTIFY received; Citrus only wakes on one, the fields show in `Debug`.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct Notification {
    process_id: i32,
    channel: String,
    payload: String,
}

pub struct Client {
    stream: Stream,
    input: Vec<u8>,
    notifications: VecDeque<Notification>,
    next_statement: u64,
    /// A failed write or read leaves the protocol state unknown.
    broken: bool,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Client")
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        if !self.broken {
            let _ = self.stream.write_all(b"X\0\0\0\x04");
            let _ = self.stream.flush();
        }
    }
}

fn keep_alive(socket: &TcpStream, keepalive: Keepalive) -> io::Result<()> {
    if !keepalive.on {
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    let idle = libc::TCP_KEEPALIVE;
    #[cfg(not(target_os = "macos"))]
    let idle = libc::TCP_KEEPIDLE;
    for (level, option, value) in [
        (libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1),
        (libc::IPPROTO_TCP, idle, keepalive.idle),
        (libc::IPPROTO_TCP, libc::TCP_KEEPINTVL, keepalive.interval),
        (libc::IPPROTO_TCP, libc::TCP_KEEPCNT, keepalive.probes),
    ] {
        let value = value as libc::c_int;
        // SAFETY: the descriptor is open while `socket` is borrowed; the option is an int.
        let set = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                level,
                option,
                (&raw const value).cast(),
                size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if set != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn tcp(host: &str, port: u16, timeout: Option<Duration>) -> io::Result<TcpStream> {
    let mut last = io::Error::new(io::ErrorKind::NotFound, format!("no address for {host}"));
    for addr in (host, port).to_socket_addrs()? {
        let attempt = match timeout {
            Some(timeout) => TcpStream::connect_timeout(&addr, timeout),
            None => TcpStream::connect(addr),
        };
        match attempt {
            Ok(socket) => {
                socket.set_nodelay(true)?;
                return Ok(socket);
            }
            Err(error) => last = error,
        }
    }
    Err(last)
}

impl Client {
    /// Connect with `tls` for servers that offer it (`sslmode` prefer or
    /// require); without it, prefer is plain and require fails.
    pub fn connect(url: &str, tls: Option<Arc<rustls::ClientConfig>>) -> Result<Client, Error> {
        let config = Config::parse(url)?;
        let hosts = if config.hosts.is_empty() {
            vec!["localhost".to_owned()]
        } else {
            config.hosts.clone()
        };
        if config.ports.len() > 1 && config.ports.len() != hosts.len() {
            return Err(Error::config(
                "the number of ports differs from the number of hosts",
            ));
        }
        let mut last = None;
        for (i, host) in hosts.iter().enumerate() {
            let port = config
                .ports
                .get(i)
                .or(config.ports.first())
                .copied()
                .unwrap_or(5432);
            match Client::connect_one(&config, host, port, &tls) {
                Ok(client) => return Ok(client),
                Err(error) => last = Some(error),
            }
        }
        Err(last.expect("at least one host"))
    }

    fn connect_one(
        config: &Config,
        host: &str,
        port: u16,
        tls: &Option<Arc<rustls::ClientConfig>>,
    ) -> Result<Client, Error> {
        let socket = |raw| Socket {
            raw,
            until: Some(Instant::now() + config.connect_timeout.unwrap_or(HANDSHAKE)),
        };
        let stream = if host.starts_with('/') {
            let path = format!("{}/.s.PGSQL.{port}", host.trim_end_matches('/'));
            let unix = UnixStream::connect(path).map_err(|e| Error::new(Kind::Connect(e)))?;
            Stream::Plain(socket(Raw::Unix(unix)))
        } else {
            let tcp = tcp(host, port, config.connect_timeout)
                .and_then(|tcp| keep_alive(&tcp, config.keepalive).map(|()| tcp))
                .map_err(|e| Error::new(Kind::Connect(e)))?;
            let mut socket = socket(Raw::Tcp(tcp));
            if config.ssl == SslMode::Disable || (config.ssl == SslMode::Prefer && tls.is_none()) {
                Stream::Plain(socket)
            } else {
                // SSLRequest: length 8, code 80877103.
                socket.write_all(&[0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f])?;
                let mut answer = [0u8; 1];
                socket.read_exact(&mut answer)?;
                match answer[0] {
                    b'S' => {
                        let tls = tls.clone().ok_or_else(|| {
                            Error::new(Kind::Tls(
                                "sslmode=require without a TLS configuration".into(),
                            ))
                        })?;
                        let name = rustls::pki_types::ServerName::try_from(host.to_owned())
                            .map_err(|e| Error::new(Kind::Tls(e.to_string())))?;
                        let connection = rustls::ClientConnection::new(tls, name)
                            .map_err(|e| Error::new(Kind::Tls(e.to_string())))?;
                        let mut tls = rustls::StreamOwned::new(connection, socket);
                        while tls.conn.is_handshaking() {
                            tls.conn
                                .complete_io(&mut tls.sock)
                                .map_err(|e| Error::new(Kind::Tls(e.to_string())))?;
                        }
                        Stream::Tls(Box::new(tls))
                    }
                    b'N' if config.ssl == SslMode::Prefer => Stream::Plain(socket),
                    b'N' => {
                        return Err(Error::new(Kind::Tls("server does not support TLS".into())));
                    }
                    other => {
                        return Err(Error::protocol(format!(
                            "SSLRequest answered with {other:#x}"
                        )));
                    }
                }
            }
        };
        let mut client = Client {
            stream,
            input: Vec::with_capacity(8192),
            notifications: VecDeque::new(),
            next_statement: 0,
            broken: false,
        };
        client.startup(config)?;
        client.stream.settled()?;
        Ok(client)
    }

    fn startup(&mut self, config: &Config) -> Result<(), Error> {
        let user = config
            .user
            .clone()
            .or_else(|| std::env::var("USER").ok())
            .ok_or_else(|| Error::config("user missing"))?;
        let mut out = Out::default();
        out.0.extend([0; 4]);
        out.i32(196608);
        for (key, value) in [
            ("user", Some(user.as_str())),
            ("database", config.dbname.as_deref()),
            ("options", config.options.as_deref()),
            ("application_name", config.application_name.as_deref()),
            ("client_encoding", Some("UTF8")),
        ] {
            if let Some(value) = value {
                out.cstr(key);
                out.cstr(value);
            }
        }
        out.0.push(0);
        let len = out.0.len() as u32;
        out.0[..4].copy_from_slice(&len.to_be_bytes());
        self.send(&out)?;
        let password = || {
            config
                .password
                .clone()
                .ok_or_else(|| Error::new(Kind::Auth("password missing".into())))
        };
        let mut scram: Option<Scram> = None;
        let mut authenticated = false;
        loop {
            let message = self.message()?;
            match message.kind {
                b'R' => {
                    let mut fields = Fields(&message.body);
                    match fields.i32()? {
                        // Whoever answers without its signature does not know the password.
                        0 if scram.as_ref().is_some_and(|scram| !scram.verified) => {
                            return Err(Error::new(Kind::Auth(
                                "SCRAM: the server did not prove itself".into(),
                            )));
                        }
                        0 => authenticated = true,
                        3 => {
                            let mut out = Out::default();
                            let at = out.begin(b'p');
                            out.0.extend(password()?);
                            out.0.push(0);
                            out.end(at);
                            self.send(&out)?;
                        }
                        5 => {
                            let salt = fields.take(4)?;
                            let inner =
                                md5_hex(&[password()?.as_slice(), user.as_bytes()].concat());
                            let outer = md5_hex(&[inner.as_bytes(), salt].concat());
                            let mut out = Out::default();
                            let at = out.begin(b'p');
                            out.cstr(&format!("md5{outer}"));
                            out.end(at);
                            self.send(&out)?;
                        }
                        10 => {
                            let mut mechanisms = Vec::new();
                            loop {
                                let name = fields.cstr()?;
                                if name.is_empty() {
                                    break;
                                }
                                mechanisms.push(name.to_owned());
                            }
                            if !mechanisms.iter().any(|m| m == "SCRAM-SHA-256") {
                                return Err(Error::new(Kind::Auth(format!(
                                    "unsupported SASL mechanisms {mechanisms:?}"
                                ))));
                            }
                            let state = Scram::new(password()?)?;
                            let first = state.client_first();
                            let mut out = Out::default();
                            let at = out.begin(b'p');
                            out.cstr("SCRAM-SHA-256");
                            out.i32(first.len() as i32);
                            out.0.extend(first.as_bytes());
                            out.end(at);
                            self.send(&out)?;
                            scram = Some(state);
                        }
                        11 => {
                            let state = scram
                                .as_mut()
                                .ok_or_else(|| Error::protocol("SASL continue before start"))?;
                            let last = state.client_final(fields.0)?;
                            let mut out = Out::default();
                            let at = out.begin(b'p');
                            out.0.extend(last.as_bytes());
                            out.end(at);
                            self.send(&out)?;
                        }
                        12 => {
                            scram
                                .as_mut()
                                .ok_or_else(|| Error::protocol("SASL final before start"))?
                                .verify(fields.0)?;
                        }
                        other => {
                            return Err(Error::new(Kind::Auth(format!(
                                "unsupported authentication method {other}"
                            ))));
                        }
                    }
                }
                b'K' => {}
                b'Z' if authenticated => return Ok(()),
                b'E' => return Err(Error::new(Kind::Db(DbError::parse(&message.body)))),
                other => {
                    return Err(Error::protocol(format!(
                        "{:?} during startup",
                        other as char
                    )));
                }
            }
        }
    }

    fn send(&mut self, out: &Out) -> Result<(), Error> {
        let sent = self
            .stream
            .write_all(&out.0)
            .and_then(|()| self.stream.flush());
        if sent.is_err() {
            self.broken = true;
        }
        Ok(sent?)
    }

    /// A complete message already buffered.
    fn buffered(&mut self) -> Result<Option<Message>, Error> {
        if self.input.len() < 5 {
            return Ok(None);
        }
        let len = u32::from_be_bytes(self.input[1..5].try_into().expect("4 bytes")) as usize;
        if !(4..=LONGEST).contains(&len) {
            self.broken = true;
            return Err(Error::protocol("a message of an impossible length"));
        }
        if self.input.len() < 1 + len {
            return Ok(None);
        }
        let kind = self.input[0];
        let body = self.input[5..1 + len].to_vec();
        self.input.drain(..1 + len);
        Ok(Some(Message { kind, body }))
    }

    fn fill(&mut self) -> io::Result<()> {
        let mut chunk = [0u8; 16384];
        // A signal ends a read with a timeout, even where others are restarted.
        let n = loop {
            match self.stream.read(&mut chunk) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                read => break read?,
            }
        };
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed",
            ));
        }
        self.input.extend_from_slice(&chunk[..n]);
        Ok(())
    }

    /// Sorts asynchronous messages out: notifications are kept, notices and
    /// parameter changes dropped. Returns the message if it is neither.
    fn sort(&mut self, message: Message) -> Result<Option<Message>, Error> {
        match message.kind {
            b'A' => {
                let mut fields = Fields(&message.body);
                let process_id = fields.i32()?;
                let channel = fields.cstr()?.to_owned();
                let payload = fields.cstr()?.to_owned();
                self.notifications.push_back(Notification {
                    process_id,
                    channel,
                    payload,
                });
                Ok(None)
            }
            b'N' | b'S' => Ok(None),
            _ => Ok(Some(message)),
        }
    }

    /// The next synchronous message, blocking.
    fn message(&mut self) -> Result<Message, Error> {
        loop {
            while let Some(message) = self.buffered()? {
                if let Some(message) = self.sort(message)? {
                    return Ok(message);
                }
            }
            if let Err(error) = self.fill() {
                self.broken = true;
                return Err(error.into());
            }
        }
    }

    /// Messages until ReadyForQuery; the first error is returned after it.
    fn until_ready(
        &mut self,
        mut each: impl FnMut(Message) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut failure = None;
        loop {
            let message = match self.message() {
                Ok(message) => message,
                // A server that closes says why first.
                Err(error) => return Err(failure.unwrap_or(error)),
            };
            match message.kind {
                b'Z' => return failure.map_or(Ok(()), Err),
                b'E' => {
                    failure.get_or_insert(Error::new(Kind::Db(DbError::parse(&message.body))));
                }
                _ if failure.is_some() => {}
                _ => {
                    if let Err(error) = each(message) {
                        failure.get_or_insert(error);
                    }
                }
            }
        }
    }

    fn check(&self) -> Result<(), Error> {
        if self.broken {
            Err(Error::new(Kind::Closed))
        } else {
            Ok(())
        }
    }

    /// Statements separated by `;`, without parameters or results.
    pub fn batch_execute(&mut self, query: &str) -> Result<(), Error> {
        self.check()?;
        let mut out = Out::default();
        let at = out.begin(b'Q');
        out.cstr(query);
        out.end(at);
        self.send(&out)?;
        self.until_ready(|_| Ok(()))
    }

    pub fn prepare(&mut self, query: &str) -> Result<Statement, Error> {
        self.check()?;
        self.next_statement += 1;
        let name = format!("s{}", self.next_statement);
        let mut out = Out::default();
        parse_describe(&mut out, &name, query);
        let at = out.begin(b'S');
        out.end(at);
        self.send(&out)?;
        let mut columns = Vec::new();
        self.until_ready(|message| describe(message, &mut columns))?;
        Ok(Statement(Arc::new(StatementInner {
            name,
            columns: Arc::new(columns),
        })))
    }

    /// Runs a statement; rows and the command tag's count.
    fn run(
        &mut self,
        statement: &dyn ToStatement,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<(Vec<Row>, u64), Error> {
        self.check()?;
        let mut out = Out::default();
        let (name, mut columns) = match statement.as_statement() {
            Either::Prepared(statement) => {
                (statement.0.name.as_str(), Some(statement.0.columns.clone()))
            }
            Either::Text(query) => {
                parse_describe(&mut out, "", query);
                ("", None)
            }
        };
        let at = out.begin(b'B');
        out.cstr("");
        out.cstr(name);
        let encoded: Vec<(Format, Option<Vec<u8>>)> =
            params.iter().map(|param| param.to_sql()).collect();
        out.i16(encoded.len() as i16);
        for (format, _) in &encoded {
            out.i16(*format as i16);
        }
        out.i16(encoded.len() as i16);
        for (_, value) in &encoded {
            match value {
                Some(bytes) => {
                    out.i32(bytes.len() as i32);
                    out.0.extend(bytes);
                }
                None => out.i32(-1),
            }
        }
        // Every result column as text.
        out.i16(1);
        out.i16(0);
        out.end(at);
        let at = out.begin(b'E');
        out.cstr("");
        out.i32(0);
        out.end(at);
        let at = out.begin(b'S');
        out.end(at);
        self.send(&out)?;
        let mut rows = Vec::new();
        let mut affected = 0;
        let mut described = Vec::new();
        self.until_ready(|message| {
            match message.kind {
                b't' | b'T' | b'n' => {
                    describe(message, &mut described)?;
                    if columns.is_none() && !described.is_empty() {
                        columns = Some(Arc::new(std::mem::take(&mut described)));
                    }
                }
                b'D' => {
                    let columns = columns.get_or_insert_with(|| Arc::new(Vec::new())).clone();
                    rows.push(Row::parse(columns, message.body)?);
                }
                b'C' => {
                    let mut fields = Fields(&message.body);
                    let tag = fields.cstr()?;
                    affected = tag
                        .rsplit(' ')
                        .next()
                        .and_then(|n| n.parse().ok())
                        .unwrap_or(0);
                }
                b'1' | b'2' | b'I' | b's' | b'3' => {}
                other => return Err(Error::protocol(format!("{:?} in a query", other as char))),
            }
            Ok(())
        })?;
        Ok((rows, affected))
    }

    pub fn query<T: ToStatement + ?Sized>(
        &mut self,
        statement: &T,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<Row>, Error> {
        Ok(self.run(&Wrap(statement), params)?.0)
    }

    pub fn query_one<T: ToStatement + ?Sized>(
        &mut self,
        statement: &T,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Row, Error> {
        let mut rows = self.query(statement, params)?;
        match rows.len() {
            1 => Ok(rows.remove(0)),
            0 => Err(Error::protocol("query returned no rows")),
            _ => Err(Error::protocol("query returned more than one row")),
        }
    }

    pub fn query_opt<T: ToStatement + ?Sized>(
        &mut self,
        statement: &T,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Option<Row>, Error> {
        let mut rows = self.query(statement, params)?;
        match rows.len() {
            0 => Ok(None),
            1 => Ok(Some(rows.remove(0))),
            _ => Err(Error::protocol("query returned more than one row")),
        }
    }

    /// Rows changed (or returned) by the statement.
    pub fn execute<T: ToStatement + ?Sized>(
        &mut self,
        statement: &T,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<u64, Error> {
        Ok(self.run(&Wrap(statement), params)?.1)
    }

    /// BEGIN; the transaction rolls back unless committed.
    pub fn transaction(&mut self) -> Result<Transaction<'_>, Error> {
        self.batch_execute("BEGIN")?;
        Ok(Transaction {
            client: self,
            done: false,
        })
    }

    /// The same, and every statement sees the database as the first one did.
    pub fn repeatable_read(&mut self) -> Result<Transaction<'_>, Error> {
        self.batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ")?;
        Ok(Transaction {
            client: self,
            done: false,
        })
    }

    /// Start a COPY; the server must answer with `started` (`G` in, `H` out).
    fn start_copy(&mut self, query: &str, started: u8) -> Result<(), Error> {
        self.check()?;
        let mut out = Out::default();
        let at = out.begin(b'Q');
        out.cstr(query);
        out.end(at);
        self.send(&out)?;
        let message = self.message()?;
        if message.kind == started {
            return Ok(());
        }
        let error = match message.kind {
            b'E' => Error::new(Kind::Db(DbError::parse(&message.body))),
            b'G' | b'H' | b'Z' => {
                // The other direction, or an empty query: nothing sane follows.
                self.broken = true;
                return Err(Error::protocol("the statement is not this COPY"));
            }
            _ => Error::protocol("the statement is not a COPY"),
        };
        let _ = self.until_ready(|_| Ok(()));
        Err(error)
    }

    pub fn notifications(&mut self) -> Notifications<'_> {
        Notifications { client: self }
    }

    /// The next notification within `timeout` (None: only what is already
    /// buffered or readable without waiting).
    fn wait_notification(
        &mut self,
        timeout: Option<Duration>,
    ) -> Result<Option<Notification>, Error> {
        self.check()?;
        let deadline = timeout.map(|t| Instant::now() + t);
        loop {
            if let Some(found) = self.notifications.pop_front() {
                return Ok(Some(found));
            }
            if let Some(message) = self.buffered()? {
                if let Some(message) = self.sort(message)? {
                    self.broken = true;
                    if message.kind == b'E' {
                        return Err(Error::new(Kind::Db(DbError::parse(&message.body))));
                    }
                    return Err(Error::protocol(format!(
                        "{:?} outside a query",
                        message.kind as char
                    )));
                }
                continue;
            }
            let read = match deadline {
                None => {
                    self.stream.set_nonblocking(true)?;
                    let read = self.fill();
                    self.stream.set_nonblocking(false)?;
                    read
                }
                Some(deadline) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Ok(None);
                    }
                    self.stream.set_read_timeout(Some(left))?;
                    let read = self.fill();
                    self.stream.set_read_timeout(None)?;
                    read
                }
            };
            match read {
                Ok(()) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    if deadline.is_none() {
                        return Ok(None);
                    }
                }
                Err(error) => {
                    self.broken = true;
                    return Err(error.into());
                }
            }
        }
    }
}

/// Parse + Describe of a statement named `name` (unnamed when empty).
fn parse_describe(out: &mut Out, name: &str, query: &str) {
    let at = out.begin(b'P');
    out.cstr(name);
    out.cstr(query);
    out.i16(0);
    out.end(at);
    let at = out.begin(b'D');
    out.0.push(b'S');
    out.cstr(name);
    out.end(at);
}

/// ParameterDescription, RowDescription or NoData.
fn describe(message: Message, columns: &mut Vec<Column>) -> Result<(), Error> {
    let mut fields = Fields(&message.body);
    match message.kind {
        b'T' => {
            for _ in 0..fields.i16()? {
                let name = fields.cstr()?.to_owned();
                // Table OID, column number, type OID, size, modifier, format.
                fields.take(18)?;
                columns.push(Column { name });
            }
        }
        b'1' | b't' | b'n' => {}
        other => {
            return Err(Error::protocol(format!(
                "{:?} describing a statement",
                other as char
            )));
        }
    }
    Ok(())
}

pub struct Transaction<'a> {
    client: &'a mut Client,
    done: bool,
}

impl fmt::Debug for Transaction<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Transaction")
    }
}

impl Transaction<'_> {
    pub fn commit(mut self) -> Result<(), Error> {
        self.done = true;
        self.client.batch_execute("COMMIT")
    }

    pub fn prepare(&mut self, query: &str) -> Result<Statement, Error> {
        self.client.prepare(query)
    }

    pub fn batch_execute(&mut self, query: &str) -> Result<(), Error> {
        self.client.batch_execute(query)
    }

    pub fn query<T: ToStatement + ?Sized>(
        &mut self,
        statement: &T,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<Row>, Error> {
        self.client.query(statement, params)
    }

    pub fn query_one<T: ToStatement + ?Sized>(
        &mut self,
        statement: &T,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Row, Error> {
        self.client.query_one(statement, params)
    }

    /// The output of `copy … to stdout`. Its end is reported only after the server
    /// confirmed the whole statement.
    pub fn copy_out(&mut self, query: &str) -> Result<CopyOut<'_>, Error> {
        self.client.start_copy(query, b'H')?;
        Ok(CopyOut {
            client: self.client,
            row: Vec::new(),
            at: 0,
            done: false,
            failed: false,
        })
    }

    /// The input of `copy … from stdin`; without `finish` nothing is copied.
    pub fn copy_in(&mut self, query: &str) -> Result<CopyIn<'_>, Error> {
        self.client.start_copy(query, b'G')?;
        Ok(CopyIn {
            client: self.client,
            data: Vec::new(),
            done: false,
        })
    }

    pub fn query_opt<T: ToStatement + ?Sized>(
        &mut self,
        statement: &T,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Option<Row>, Error> {
        self.client.query_opt(statement, params)
    }

    pub fn execute<T: ToStatement + ?Sized>(
        &mut self,
        statement: &T,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<u64, Error> {
        self.client.execute(statement, params)
    }
}

impl Drop for Transaction<'_> {
    fn drop(&mut self) {
        if !self.done && !self.client.broken {
            let _ = self.client.batch_execute("ROLLBACK");
        }
    }
}

pub struct CopyOut<'a> {
    client: &'a mut Client,
    row: Vec<u8>,
    at: usize,
    done: bool,
    failed: bool,
}

impl fmt::Debug for CopyOut<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CopyOut")
    }
}

impl CopyOut<'_> {
    /// The next piece into `row`; false after the last one.
    fn next(&mut self) -> Result<bool, Error> {
        loop {
            let message = self.client.message()?;
            match message.kind {
                b'd' if message.body.is_empty() => {}
                b'd' => {
                    self.row = message.body;
                    self.at = 0;
                    return Ok(true);
                }
                b'c' => {
                    self.done = true;
                    self.client.until_ready(|_| Ok(()))?;
                    return Ok(false);
                }
                b'E' => {
                    self.done = true;
                    let error = Error::new(Kind::Db(DbError::parse(&message.body)));
                    let _ = self.client.until_ready(|_| Ok(()));
                    return Err(error);
                }
                other => {
                    self.client.broken = true;
                    return Err(Error::protocol(format!("{:?} in a COPY", other as char)));
                }
            }
        }
    }
}

impl Read for CopyOut<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.at == self.row.len() {
            // A failed COPY must not look like a finished one, however often it is read.
            if self.failed {
                return Err(io::Error::other("the COPY failed"));
            }
            if self.done {
                return Ok(0);
            }
            match self.next() {
                Ok(true) => {}
                Ok(false) => return Ok(0),
                Err(error) => {
                    self.failed = true;
                    return Err(io::Error::other(error));
                }
            }
        }
        let n = buf.len().min(self.row.len() - self.at);
        buf[..n].copy_from_slice(&self.row[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

impl Drop for CopyOut<'_> {
    /// The rest is read, so the connection can go on.
    fn drop(&mut self) {
        while !self.done && !self.client.broken {
            let _ = self.next();
        }
    }
}

pub struct CopyIn<'a> {
    client: &'a mut Client,
    data: Vec<u8>,
    done: bool,
}

impl fmt::Debug for CopyIn<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CopyIn")
    }
}

impl CopyIn<'_> {
    fn send_data(&mut self) -> Result<(), Error> {
        self.client.check()?;
        if self.data.is_empty() {
            return Ok(());
        }
        let mut out = Out::default();
        let at = out.begin(b'd');
        out.0.append(&mut self.data);
        out.end(at);
        self.client.send(&out)
    }

    /// End the input and wait for the server's verdict.
    pub fn finish(mut self) -> Result<(), Error> {
        self.send_data()?;
        self.done = true;
        let mut out = Out::default();
        let at = out.begin(b'c');
        out.end(at);
        self.client.send(&out)?;
        self.client.until_ready(|_| Ok(()))
    }
}

impl Write for CopyIn<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.data.extend_from_slice(buf);
        if self.data.len() >= 65536 {
            self.send_data().map_err(io::Error::other)?;
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.send_data().map_err(io::Error::other)
    }
}

impl Drop for CopyIn<'_> {
    /// Without `finish` the server is told to forget the input.
    fn drop(&mut self) {
        if self.done || self.client.broken {
            return;
        }
        let mut out = Out::default();
        let at = out.begin(b'f');
        out.cstr("the input was not finished");
        out.end(at);
        if self.client.send(&out).is_ok() {
            let _ = self.client.until_ready(|_| Ok(()));
        }
    }
}

pub struct Notifications<'a> {
    client: &'a mut Client,
}

impl fmt::Debug for Notifications<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Notifications")
    }
}

impl<'a> Notifications<'a> {
    /// Notifications already received; never waits.
    pub fn iter(&mut self) -> Iter<'_> {
        Iter {
            client: self.client,
            timeout: None,
        }
    }

    /// Notifications, each awaited for up to `timeout`.
    pub fn timeout_iter(&mut self, timeout: Duration) -> Iter<'_> {
        Iter {
            client: self.client,
            timeout: Some(timeout),
        }
    }
}

pub struct Iter<'a> {
    client: &'a mut Client,
    timeout: Option<Duration>,
}

impl fmt::Debug for Iter<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Iter")
    }
}

impl Iter<'_> {
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<Notification>, Error> {
        self.client.wait_notification(self.timeout)
    }
}

// ---------------------------------------------------------------- statements

pub enum Either<'a> {
    Prepared(&'a Statement),
    Text(&'a str),
}

/// A query text or a prepared statement.
pub trait ToStatement {
    fn as_statement(&self) -> Either<'_>;
}

impl ToStatement for str {
    fn as_statement(&self) -> Either<'_> {
        Either::Text(self)
    }
}

impl ToStatement for String {
    fn as_statement(&self) -> Either<'_> {
        Either::Text(self)
    }
}

impl ToStatement for Statement {
    fn as_statement(&self) -> Either<'_> {
        Either::Prepared(self)
    }
}

struct Wrap<'a, T: ?Sized>(&'a T);

impl<T: ToStatement + ?Sized> ToStatement for Wrap<'_, T> {
    fn as_statement(&self) -> Either<'_> {
        self.0.as_statement()
    }
}

// ---------------------------------------------------------------- rows

#[derive(Debug, Clone)]
pub struct Row {
    columns: Arc<Vec<Column>>,
    body: Vec<u8>,
    /// Each value's range in `body`; None is NULL.
    ranges: Vec<Option<std::ops::Range<usize>>>,
}

impl Row {
    fn parse(columns: Arc<Vec<Column>>, body: Vec<u8>) -> Result<Row, Error> {
        let mut fields = Fields(&body);
        let count = fields.i16()?;
        let mut ranges = Vec::with_capacity(count as usize);
        let mut at = 2;
        for _ in 0..count {
            let len = fields.i32()?;
            at += 4;
            if len < 0 {
                ranges.push(None);
            } else {
                fields.take(len as usize)?;
                ranges.push(Some(at..at + len as usize));
                at += len as usize;
            }
        }
        Ok(Row {
            columns,
            body,
            ranges,
        })
    }

    pub fn try_get<'a, I, T>(&'a self, index: I) -> Result<T, Error>
    where
        I: RowIndex + fmt::Display,
        T: FromSql<'a>,
    {
        let at = index
            .index(&self.columns, self.ranges.len())
            .ok_or_else(|| Error::new(Kind::Column(index.to_string())))?;
        let raw = self.ranges[at].clone().map(|range| &self.body[range]);
        T::from_sql(raw).map_err(|error| {
            let name = self
                .columns
                .get(at)
                .map_or_else(|| at.to_string(), |c| c.name.clone());
            Error::new(Kind::Decode(format!("column `{name}`: {error}")))
        })
    }

    /// Panics where `try_get` fails, as the `postgres` crate's `get`.
    pub fn get<'a, I, T>(&'a self, index: I) -> T
    where
        I: RowIndex + fmt::Display,
        T: FromSql<'a>,
    {
        match self.try_get(index) {
            Ok(value) => value,
            Err(error) => panic!("error retrieving column: {error}"),
        }
    }
}

pub trait RowIndex {
    fn index(&self, columns: &[Column], len: usize) -> Option<usize>;
}

impl RowIndex for usize {
    fn index(&self, _: &[Column], len: usize) -> Option<usize> {
        (*self < len).then_some(*self)
    }
}

impl RowIndex for str {
    fn index(&self, columns: &[Column], _: usize) -> Option<usize> {
        columns.iter().position(|c| c.name == self).or_else(|| {
            columns
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(self))
        })
    }
}

impl<T: RowIndex + ?Sized> RowIndex for &T {
    fn index(&self, columns: &[Column], len: usize) -> Option<usize> {
        (**self).index(columns, len)
    }
}

// ---------------------------------------------------------------- values

type DecodeError = Box<dyn std::error::Error + Sync + Send>;

/// A value read from its text form (None: NULL).
pub trait FromSql<'a>: Sized {
    fn from_sql(raw: Option<&'a [u8]>) -> Result<Self, DecodeError>;
}

fn text(raw: Option<&[u8]>) -> Result<&str, DecodeError> {
    let raw = raw.ok_or("unexpected NULL")?;
    Ok(std::str::from_utf8(raw)?)
}

impl<'a> FromSql<'a> for &'a str {
    fn from_sql(raw: Option<&'a [u8]>) -> Result<Self, DecodeError> {
        text(raw)
    }
}

impl<'a> FromSql<'a> for String {
    fn from_sql(raw: Option<&'a [u8]>) -> Result<Self, DecodeError> {
        text(raw).map(str::to_owned)
    }
}

macro_rules! parsed {
    ($($t:ty),*) => {$(
        impl<'a> FromSql<'a> for $t {
            fn from_sql(raw: Option<&'a [u8]>) -> Result<Self, DecodeError> {
                Ok(text(raw)?.parse::<$t>()?)
            }
        }
    )*};
}
parsed!(i16, i32, i64, u32, f32, f64);

impl<'a> FromSql<'a> for bool {
    fn from_sql(raw: Option<&'a [u8]>) -> Result<Self, DecodeError> {
        match text(raw)? {
            "t" => Ok(true),
            "f" => Ok(false),
            other => Err(format!("invalid boolean `{other}`").into()),
        }
    }
}

/// `bytea` in its hex output form (`\x…`).
impl<'a> FromSql<'a> for Vec<u8> {
    fn from_sql(raw: Option<&'a [u8]>) -> Result<Self, DecodeError> {
        let hex = text(raw)?
            .strip_prefix("\\x")
            .ok_or("bytea not in hex form")?
            .as_bytes();
        if hex.len() % 2 != 0 {
            return Err("odd bytea hex".into());
        }
        let digit = |b: u8| match b {
            b'0'..=b'9' => Ok(b - b'0'),
            b'a'..=b'f' => Ok(b - b'a' + 10),
            b'A'..=b'F' => Ok(b - b'A' + 10),
            _ => Err(DecodeError::from("invalid bytea hex")),
        };
        hex.chunks(2)
            .map(|pair| Ok(digit(pair[0])? << 4 | digit(pair[1])?))
            .collect()
    }
}

impl<'a> FromSql<'a> for serde_json::Value {
    fn from_sql(raw: Option<&'a [u8]>) -> Result<Self, DecodeError> {
        Ok(serde_json::from_slice(raw.ok_or("unexpected NULL")?)?)
    }
}

impl<'a, T: FromSql<'a>> FromSql<'a> for Option<T> {
    fn from_sql(raw: Option<&'a [u8]>) -> Result<Self, DecodeError> {
        match raw {
            None => Ok(None),
            Some(_) => T::from_sql(raw).map(Some),
        }
    }
}

/// One-dimensional arrays: `{a,"b c",NULL}`.
impl<'a, T: for<'b> FromSql<'b>> FromSql<'a> for Vec<T>
where
    T: ArrayElement,
{
    fn from_sql(raw: Option<&'a [u8]>) -> Result<Self, DecodeError> {
        let text = text(raw)?;
        // A lower bound other than 1 prefixes `[2:3]=`.
        let text = match text.find("={") {
            Some(at) if text.starts_with('[') => &text[at + 1..],
            _ => text,
        };
        let inner = text
            .strip_prefix('{')
            .and_then(|t| t.strip_suffix('}'))
            .ok_or("not an array")?;
        let mut items = Vec::new();
        if inner.is_empty() {
            return Ok(items);
        }
        let mut chars = inner.chars().peekable();
        loop {
            let mut item = String::new();
            let quoted = chars.peek() == Some(&'"');
            if quoted {
                chars.next();
                loop {
                    match chars.next() {
                        Some('\\') => item.extend(chars.next()),
                        Some('"') => break,
                        Some(c) => item.push(c),
                        None => return Err("unterminated array element".into()),
                    }
                }
            } else {
                while let Some(c) = chars.next_if(|c| *c != ',') {
                    if c == '{' {
                        return Err("multi-dimensional arrays are not read".into());
                    }
                    item.push(c);
                }
            }
            if !quoted && item == "NULL" {
                items.push(T::from_sql(None)?);
            } else {
                items.push(T::from_sql(Some(item.as_bytes()))?);
            }
            match chars.next() {
                None => return Ok(items),
                Some(',') => {}
                Some(c) => return Err(format!("unexpected `{c}` in an array").into()),
            }
        }
    }
}

/// Types that may be array elements (not byte strings, which are `bytea`).
pub trait ArrayElement {}
impl ArrayElement for String {}
impl ArrayElement for i16 {}
impl ArrayElement for i32 {}
impl ArrayElement for i64 {}
impl ArrayElement for f64 {}
impl ArrayElement for bool {}
impl<T: ArrayElement> ArrayElement for Option<T> {}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Format {
    Text = 0,
    Binary = 1,
}

/// A parameter: its format and bytes (None: NULL).
pub trait ToSql: fmt::Debug {
    fn to_sql(&self) -> (Format, Option<Vec<u8>>);
}

fn shown(value: impl fmt::Display) -> (Format, Option<Vec<u8>>) {
    (Format::Text, Some(value.to_string().into_bytes()))
}

impl ToSql for str {
    fn to_sql(&self) -> (Format, Option<Vec<u8>>) {
        (Format::Text, Some(self.as_bytes().to_vec()))
    }
}

impl ToSql for String {
    fn to_sql(&self) -> (Format, Option<Vec<u8>>) {
        self.as_str().to_sql()
    }
}

macro_rules! displayed {
    ($($t:ty),*) => {$(
        impl ToSql for $t {
            fn to_sql(&self) -> (Format, Option<Vec<u8>>) {
                shown(self)
            }
        }
    )*};
}
displayed!(i16, i32, i64, u32);

impl ToSql for f32 {
    fn to_sql(&self) -> (Format, Option<Vec<u8>>) {
        shown(float(f64::from(*self), self.to_string()))
    }
}

impl ToSql for f64 {
    fn to_sql(&self) -> (Format, Option<Vec<u8>>) {
        shown(float(*self, self.to_string()))
    }
}

/// Postgres spells the special floats `NaN`, `Infinity`, `-Infinity`.
fn float(value: f64, shown: String) -> String {
    if value.is_nan() {
        "NaN".into()
    } else if value.is_infinite() {
        if value > 0.0 {
            "Infinity".into()
        } else {
            "-Infinity".into()
        }
    } else {
        shown
    }
}

impl ToSql for bool {
    fn to_sql(&self) -> (Format, Option<Vec<u8>>) {
        (
            Format::Text,
            Some(if *self { b"t".to_vec() } else { b"f".to_vec() }),
        )
    }
}

/// `bytea`, sent as raw bytes.
impl ToSql for [u8] {
    fn to_sql(&self) -> (Format, Option<Vec<u8>>) {
        (Format::Binary, Some(self.to_vec()))
    }
}

impl ToSql for Vec<u8> {
    fn to_sql(&self) -> (Format, Option<Vec<u8>>) {
        self.as_slice().to_sql()
    }
}

impl ToSql for serde_json::Value {
    fn to_sql(&self) -> (Format, Option<Vec<u8>>) {
        (Format::Text, Some(self.to_string().into_bytes()))
    }
}

impl<T: ToSql> ToSql for Option<T> {
    fn to_sql(&self) -> (Format, Option<Vec<u8>>) {
        match self {
            Some(value) => value.to_sql(),
            None => (Format::Text, None),
        }
    }
}

impl<T: ToSql + ?Sized> ToSql for &T {
    fn to_sql(&self) -> (Format, Option<Vec<u8>>) {
        (**self).to_sql()
    }
}

/// Text arrays: `{"a","b \"c\""}`.
fn array<T: ToSql>(items: &[T]) -> (Format, Option<Vec<u8>>) {
    let mut out = String::from("{");
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        match item.to_sql() {
            (Format::Text, Some(bytes)) => {
                out.push('"');
                for c in String::from_utf8_lossy(&bytes).chars() {
                    if c == '"' || c == '\\' {
                        out.push('\\');
                    }
                    out.push(c);
                }
                out.push('"');
            }
            (_, None) => out.push_str("NULL"),
            (Format::Binary, Some(_)) => out.push_str("NULL"),
        }
    }
    out.push('}');
    (Format::Text, Some(out.into_bytes()))
}

impl<T: ToSql + ArrayElementParam> ToSql for Vec<T> {
    fn to_sql(&self) -> (Format, Option<Vec<u8>>) {
        array(self)
    }
}

impl<T: ToSql + ArrayElementParam> ToSql for [T] {
    fn to_sql(&self) -> (Format, Option<Vec<u8>>) {
        array(self)
    }
}

/// Parameter types sent as array elements.
pub trait ArrayElementParam {}
impl ArrayElementParam for String {}
impl ArrayElementParam for &str {}
impl ArrayElementParam for &String {}
impl ArrayElementParam for i32 {}
impl ArrayElementParam for i64 {}
impl ArrayElementParam for bool {}

// ---------------------------------------------------------------- auth

/// SCRAM-SHA-256 without channel binding (RFC 5802, 7677).
struct Scram {
    password: Vec<u8>,
    nonce: String,
    /// client-first-bare, server-first, client-final-without-proof.
    auth: String,
    salted: [u8; 32],
    /// The server proved that it knows the password.
    verified: bool,
}

impl Scram {
    fn new(password: Vec<u8>) -> Result<Scram, Error> {
        let mut random = [0u8; 18];
        std::fs::File::open("/dev/urandom")
            .and_then(|mut file| file.read_exact(&mut random))
            .map_err(|e| Error::new(Kind::Auth(format!("no randomness: {e}"))))?;
        Ok(Scram {
            password,
            nonce: base64(&random),
            auth: String::new(),
            salted: [0; 32],
            verified: false,
        })
    }

    fn client_first(&self) -> String {
        format!("n,,n=,r={}", self.nonce)
    }

    fn client_final(&mut self, server_first: &[u8]) -> Result<String, Error> {
        let auth_error = |m: &str| Error::new(Kind::Auth(format!("SCRAM: {m}")));
        let server_first =
            std::str::from_utf8(server_first).map_err(|_| auth_error("invalid UTF-8"))?;
        let mut nonce = None;
        let mut salt = None;
        let mut iterations = None;
        for part in server_first.split(',') {
            match part.split_at_checked(2) {
                Some(("r=", value)) => nonce = Some(value),
                Some(("s=", value)) => {
                    salt = Some(unbase64(value).ok_or_else(|| auth_error("invalid salt"))?)
                }
                Some(("i=", value)) => iterations = value.parse::<u32>().ok(),
                _ => {}
            }
        }
        let (Some(nonce), Some(salt), Some(iterations)) = (nonce, salt, iterations) else {
            return Err(auth_error("incomplete server message"));
        };
        if !nonce.starts_with(&self.nonce) || iterations == 0 {
            return Err(auth_error("invalid server nonce"));
        }
        self.salted = pbkdf2(&self.password, &salt, iterations);
        let client_key = hmac(&self.salted, b"Client Key");
        let stored_key: [u8; 32] = Sha256::digest(client_key).into();
        let without_proof = format!("c=biws,r={nonce}");
        self.auth = format!("n=,r={},{server_first},{without_proof}", self.nonce);
        let signature = hmac(&stored_key, self.auth.as_bytes());
        let proof: Vec<u8> = client_key
            .iter()
            .zip(signature)
            .map(|(a, b)| a ^ b)
            .collect();
        Ok(format!("{without_proof},p={}", base64(&proof)))
    }

    fn verify(&mut self, server_final: &[u8]) -> Result<(), Error> {
        // Before the exchange the key is zeros, and anybody can sign with it.
        if self.auth.is_empty() {
            return Err(Error::protocol("SASL final before the exchange"));
        }
        let text = String::from_utf8_lossy(server_final);
        if let Some(error) = text.strip_prefix("e=") {
            return Err(Error::new(Kind::Auth(format!("SCRAM: {error}"))));
        }
        let signature = text
            .strip_prefix("v=")
            .and_then(|v| unbase64(v.trim_end()))
            .ok_or_else(|| Error::new(Kind::Auth("SCRAM: invalid server final".into())))?;
        let server_key = hmac(&self.salted, b"Server Key");
        if signature != hmac(&server_key, self.auth.as_bytes()) {
            return Err(Error::new(Kind::Auth(
                "SCRAM: server signature mismatch".into(),
            )));
        }
        self.verified = true;
        Ok(())
    }
}

fn hmac(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(block.map(|b| b ^ 0x36));
    inner.update(message);
    let mut outer = Sha256::new();
    outer.update(block.map(|b| b ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}

fn pbkdf2(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut u = hmac(password, &[salt, &1u32.to_be_bytes()].concat());
    let mut out = u;
    for _ in 1..iterations {
        u = hmac(password, &u);
        for (o, x) in out.iter_mut().zip(u) {
            *o ^= x;
        }
    }
    out
}

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = u32::from(chunk[0]) << 16
            | u32::from(*chunk.get(1).unwrap_or(&0)) << 8
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(BASE64[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn unbase64(text: &str) -> Option<Vec<u8>> {
    let text = text.trim_end_matches('=');
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let mut acc = 0u32;
    let mut bits = 0;
    for c in text.bytes() {
        let v = BASE64.iter().position(|&b| b == c)? as u32;
        acc = acc << 6 | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

/// MD5 (RFC 1321), for the `md5` password method only.
fn md5_hex(data: &[u8]) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    let k: Vec<u32> = (0..64)
        .map(|i| ((i as f64 + 1.0).sin().abs() * 4294967296.0) as u32)
        .collect();
    let mut state: [u32; 4] = [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476];
    let mut message = data.to_vec();
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend(((data.len() as u64).wrapping_mul(8)).to_le_bytes());
    for block in message.chunks(64) {
        let m: Vec<u32> = block
            .chunks(4)
            .map(|w| u32::from_le_bytes(w.try_into().expect("4 bytes")))
            .collect();
        let [mut a, mut b, mut c, mut d] = state;
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let rotated = a
                .wrapping_add(f)
                .wrapping_add(k[i])
                .wrapping_add(m[g])
                .rotate_left(S[i]);
            (a, d, c) = (d, c, b);
            b = b.wrapping_add(rotated);
        }
        for (s, v) in state.iter_mut().zip([a, b, c, d]) {
            *s = s.wrapping_add(v);
        }
    }
    state
        .iter()
        .flat_map(|w| w.to_le_bytes())
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls() {
        let config = Config::parse(
            "postgres://ci%40x:p%3Ass@db.example:6432/state?sslmode=require&connect_timeout=5",
        )
        .unwrap();
        assert_eq!(config.user.as_deref(), Some("ci@x"));
        assert_eq!(config.password.as_deref(), Some(&b"p:ss"[..]));
        assert_eq!(config.hosts, ["db.example"]);
        assert_eq!(config.ports, [6432]);
        assert_eq!(config.dbname.as_deref(), Some("state"));
        assert_eq!(config.ssl, SslMode::Require);
        assert_eq!(config.connect_timeout, Some(Duration::from_secs(5)));
        let config = Config::parse("postgresql://[::1]/x").unwrap();
        assert_eq!(
            (config.hosts, config.ssl),
            (vec!["::1".to_owned()], SslMode::Prefer)
        );
        let config =
            Config::parse("host=/tmp user=me password='a b' dbname=d sslmode=disable").unwrap();
        assert_eq!(config.hosts, ["/tmp"]);
        assert_eq!(config.password.as_deref(), Some(&b"a b"[..]));
        assert_eq!(config.ssl, SslMode::Disable);
        assert!(Config::parse("postgres://h/?sslmode=verify-full").is_err());
        assert!(Config::parse("postgres://h/?nope=1").is_err());
        // A password as it was typed: only `@` and `%` with two digits need a code.
        let config = Config::parse("postgres://u:Zm9v/YmFy?=100%real%2@h:1/d").unwrap();
        assert_eq!(
            config.password.as_deref(),
            Some(&b"Zm9v/YmFy?=100%real%2"[..])
        );
        assert_eq!(
            (config.hosts, config.ports),
            (vec!["h".to_owned()], vec![1])
        );
        // Without the `@` it is no password any more, and still not shown.
        for text in [
            "postgres://u:s3cret/x",
            "postgres://h/d?s3cret",
            "postgres://h/d?s3cret=1",
            "password=a s3cret",
            "password=a s3cret=1",
        ] {
            let error = Config::parse(text).unwrap_err().to_string();
            assert!(!error.contains("s3cret"), "{error}");
        }
        for option in [
            "channel_binding=require",
            "sslrootcert=/x",
            "hostaddr=127.0.0.1",
            "target_session_attrs=read-write",
        ] {
            let parsed = Config::parse(&format!("postgres://h/?{option}"));
            assert!(parsed.is_err(), "{option}");
        }
        let config = Config::parse("host=h keepalives_idle=9 keepalives_retries=0").unwrap();
        assert_eq!(
            config.keepalive,
            Keepalive {
                idle: 9,
                ..KEEPALIVE
            }
        );
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn digests() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(
            md5_hex(b"The quick brown fox jumps over the lazy dog"),
            "9e107d9d372bb6826bd81d3542a419d6"
        );
        // RFC 4231 case 2.
        assert_eq!(
            hex(&hmac(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        // RFC 7914 PBKDF2-HMAC-SHA256 vector (first 32 bytes).
        assert_eq!(
            hex(&pbkdf2(b"passwd", b"salt", 1)),
            "55ac046e56e3089fec1691c22544b605f94185216dde0465e68b9d57c20dacbc"
        );
        assert_eq!(base64(b"n,,"), "biws");
        assert_eq!(base64(b"ab"), "YWI=");
        assert_eq!(unbase64("YWI=").unwrap(), b"ab");
        assert_eq!(unbase64(&base64(&[0, 255, 7, 9])).unwrap(), [0, 255, 7, 9]);
    }

    /// RFC 7677's example exchange.
    #[test]
    fn scram_exchange() {
        let mut scram = Scram {
            password: b"pencil".to_vec(),
            nonce: "rOprNGfwEbeRWgbNEkqO".into(),
            auth: String::new(),
            salted: [0; 32],
            verified: false,
        };
        // A signature anybody can make before the exchange.
        let zeros = hmac(&hmac(&[0; 32], b"Server Key"), b"");
        let early = format!("v={}", base64(&zeros));
        assert!(scram.verify(early.as_bytes()).is_err());
        // The RFC's client-first carries n=user; Postgres sends n= empty, so
        // the proof and the signature differ from the RFC's (computed with hashlib).
        let last = scram
            .client_final(b"r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096")
            .unwrap();
        assert_eq!(
            last,
            "c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,\
             p=qvT2SWdEH5Q06albL+hjSYuUhCG7VndFyzIb7CK4n9k="
        );
        assert!(scram.verify(b"v=bogus").is_err());
        assert!(scram.verify(b"e=invalid-proof").is_err());
        assert!(!scram.verified);
        let signature = b"v=3HO6Qt1M4MKJrmlKaoOqLAI0/0TV0HZe7J9H3MBtSOg=";
        scram.verify(signature).unwrap();
        assert!(scram.verified);
    }

    fn told(kind: u8, body: &[u8]) -> Vec<u8> {
        let mut out = Out::default();
        let at = out.begin(kind);
        out.0.extend(body);
        out.end(at);
        out.0
    }

    /// A server of one connection: `answer` gets what the client sent each time.
    fn server(
        mut answer: impl FnMut(&[u8]) -> Option<Vec<u8>> + Send + 'static,
    ) -> (String, std::thread::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let thread = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut said = [0; 4096];
            while let Ok(n @ 1..) = socket.read(&mut said) {
                match answer(&said[..n]) {
                    // The client may be gone by now.
                    Some(bytes) => drop(socket.write_all(&bytes)),
                    None => return,
                }
            }
        });
        (
            format!("postgres://u:pencil@127.0.0.1:{port}/d?sslmode=disable&connect_timeout=2"),
            thread,
        )
    }

    #[test]
    fn a_server_that_skips_its_signature_is_refused() {
        let mut turn = 0;
        let (url, thread) = server(move |said| {
            turn += 1;
            Some(match turn {
                1 => told(b'R', b"\0\0\0\x0aSCRAM-SHA-256\0\0"),
                2 => {
                    let text = String::from_utf8_lossy(said).into_owned();
                    let nonce = text.rsplit_once("r=").unwrap().1;
                    let first = format!("r={nonce}more,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096");
                    told(b'R', &[&b"\0\0\0\x0b"[..], first.as_bytes()].concat())
                }
                _ => [told(b'R', &[0; 4]), told(b'Z', b"I")].concat(),
            })
        });
        let error = Client::connect(&url, None).unwrap_err().to_string();
        assert!(error.contains("did not prove itself"), "{error}");
        thread.join().unwrap();
        // Nor one that asks for nothing and is ready.
        let (url, thread) = server(|_| Some(told(b'Z', b"I")));
        assert!(Client::connect(&url, None).is_err());
        thread.join().unwrap();
    }

    #[test]
    fn a_message_of_an_impossible_length_is_an_error() {
        for length in [[0, 0, 0, 3], [0xff; 4]] {
            let (url, thread) = server(move |_| Some([&b"R"[..], &length].concat()));
            let error = Client::connect(&url, None).unwrap_err().to_string();
            assert!(error.contains("impossible length"), "{error}");
            thread.join().unwrap();
        }
    }

    #[test]
    fn a_silent_server_is_given_up() {
        // The TLS question, and then the startup message.
        for mode in ["require", "disable"] {
            let (url, thread) = server(|_| Some(Vec::new()));
            let started = Instant::now();
            let url = url.replace("disable", mode);
            let error = Client::connect(&url, None).unwrap_err().to_string();
            assert!(error.contains("no answer"), "{error}");
            assert!(started.elapsed() < Duration::from_secs(20));
            thread.join().unwrap();
        }
    }

    #[test]
    fn a_server_that_closes_is_quoted() {
        let mut turn = 0;
        let (url, thread) = server(move |_| {
            turn += 1;
            match turn {
                1 => Some([told(b'R', &[0; 4]), told(b'Z', b"I")].concat()),
                2 => Some(told(b'E', b"SFATAL\0C57P01\0Mgoing down\0\0")),
                _ => None,
            }
        });
        let mut client = Client::connect(&url, None).unwrap();
        let mut waits = client.wait_notification(Some(Duration::from_millis(50)));
        assert!(matches!(waits, Ok(None)), "{waits:?}");
        client.send(&Out(told(b'Q', b"\0"))).unwrap();
        waits = client.wait_notification(Some(Duration::from_secs(10)));
        let error = waits.unwrap_err().to_string();
        assert!(error.contains("going down"), "{error}");
        drop(client);
        thread.join().unwrap();

        // In a query, with the connection closed right after.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let thread = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut said = [0; 4096];
            for answer in [
                [told(b'R', &[0; 4]), told(b'Z', b"I")].concat(),
                told(b'E', b"SFATAL\0C57P01\0Mgoing down\0\0"),
            ] {
                assert!(socket.read(&mut said).unwrap() > 0);
                socket.write_all(&answer).unwrap();
            }
        });
        let url = format!("postgres://u@127.0.0.1:{port}/d?sslmode=disable");
        let mut client = Client::connect(&url, None).unwrap();
        let error = client.batch_execute("select 1").unwrap_err().to_string();
        assert!(error.contains("going down"), "{error}");
        thread.join().unwrap();
    }

    /// scripts/test-pg-tls.sh: a server that asks for a password over TLS.
    #[test]
    fn a_password_over_tls_on_a_server() {
        let Ok(url) = std::env::var("CITRUS_TEST_PG_TLS") else {
            return;
        };
        let trusted = std::fs::read(std::env::var("CITRUS_TEST_PG_CERT").unwrap()).unwrap();
        let tls = |certificates: Vec<Vec<u8>>| {
            let mut roots = rustls::RootCertStore::empty();
            for certificate in certificates {
                roots.add(certificate.into()).unwrap();
            }
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            Some(Arc::new(
                rustls::ClientConfig::builder_with_provider(provider)
                    .with_safe_default_protocol_versions()
                    .unwrap()
                    .with_root_certificates(roots)
                    .with_no_client_auth(),
            ))
        };
        let mut client = Client::connect(&url, tls(vec![trusted.clone()])).unwrap();
        let row = client
            .query_one(
                "select ssl::text from pg_stat_ssl where pid = pg_backend_pid()",
                &[],
            )
            .unwrap();
        assert_eq!(row.get::<_, &str>(0), "true");
        let big = "x".repeat(3_000_000);
        let row = client.query_one("select $1::text", &[&big]).unwrap();
        assert_eq!(row.get::<_, &str>(0), big);
        assert!(client.wait_notification(None).unwrap().is_none());
        // A stranger's certificate, a wrong password, and no TLS at all.
        let error = Client::connect(&url, tls(Vec::new())).unwrap_err();
        assert!(matches!(&*error.0, Kind::Tls(_)), "{error}");
        let wrong = url.replace("p%2Fss", "other");
        assert_ne!(wrong, url);
        let error = Client::connect(&wrong, tls(vec![trusted])).unwrap_err();
        assert_eq!(
            error.code(),
            Some(&SqlState(Cow::Borrowed("28P01"))),
            "{error}"
        );
        assert!(Client::connect(&url, None).is_err());
    }

    /// Against a real server (CITRUS_TEST_STATE, as the CLI tests): every
    /// value kind both ways, errors, transactions and notifications.
    #[test]
    fn round_trips_on_a_server() {
        let Ok(url) = std::env::var("CITRUS_TEST_STATE") else {
            return;
        };
        let mut client = Client::connect(&url, None).unwrap();
        client
            .batch_execute("create temporary table pg_probe (n bigint, t text, b bytea, a text[], j jsonb, f real, ok boolean)")
            .unwrap();
        let blob: Vec<u8> = (0..=255u8).cycle().take(70_000).collect();
        let names = vec!["a".to_owned(), "b, \"c\"".to_owned(), "NULL".to_owned()];
        let json = serde_json::json!({"k": [1, "two"]});
        let inserted = client
            .execute(
                "insert into pg_probe values ($1, $2, $3, $4, $5, $6, $7), (null, null, null, null, null, null, null)",
                &[&-7i64, &"é'x", &blob, &names, &json, &1.5f32, &true],
            )
            .unwrap();
        assert_eq!(inserted, 2);
        let statement = client
            .prepare("select n, t, b, a, j, f, ok from pg_probe where n = $1")
            .unwrap();
        for _ in 0..2 {
            let row = client.query_one(&statement, &[&-7i64]).unwrap();
            assert_eq!(row.get::<_, i64>(0), -7);
            assert_eq!(row.get::<_, &str>("t"), "é'x");
            assert_eq!(row.get::<_, Vec<u8>>(2), blob);
            assert_eq!(row.get::<_, Vec<String>>(3), names);
            assert_eq!(row.get::<_, serde_json::Value>(4), json);
            assert_eq!(row.get::<_, f32>(5), 1.5);
            assert!(row.get::<_, bool>("ok"));
        }
        let row = client
            .query_one("select n, t, a from pg_probe where n is null", &[])
            .unwrap();
        assert_eq!(row.get::<_, Option<i64>>(0), None);
        assert_eq!(row.get::<_, Option<String>>(1), None);
        assert!(row.try_get::<_, i64>(0).is_err());
        assert!(row.try_get::<_, i64>("missing").is_err());
        assert_eq!(client.query("select 1 where false", &[]).unwrap().len(), 0);
        assert!(
            client
                .query_opt("select 1 where false", &[])
                .unwrap()
                .is_none()
        );

        let error = client
            .execute("select * from no_such_table", &[])
            .unwrap_err();
        assert_eq!(error.code().map(|c| &*c.0), Some("42P01"));
        assert!(
            error.to_string().starts_with("db error: ERROR: "),
            "{error}"
        );
        // The connection is usable after an error.
        assert_eq!(
            client
                .query_one("select 2::int", &[])
                .unwrap()
                .get::<_, i32>(0),
            2
        );

        {
            let mut transaction = client.transaction().unwrap();
            transaction.execute("delete from pg_probe", &[]).unwrap();
        }
        let count: i64 = client
            .query_one("select count(*) from pg_probe", &[])
            .unwrap()
            .get(0);
        assert_eq!(count, 2, "an uncommitted transaction rolls back");
        let mut transaction = client.transaction().unwrap();
        transaction
            .execute("delete from pg_probe where n is null", &[])
            .unwrap();
        transaction.commit().unwrap();
        let count: i64 = client
            .query_one("select count(*) from pg_probe", &[])
            .unwrap()
            .get(0);
        assert_eq!(count, 1);

        client.batch_execute("listen pg_probe_channel").unwrap();
        assert!(client.notifications().iter().next().unwrap().is_none());
        let started = Instant::now();
        assert!(
            client
                .notifications()
                .timeout_iter(Duration::from_millis(200))
                .next()
                .unwrap()
                .is_none()
        );
        assert!(started.elapsed() >= Duration::from_millis(200));
        let mut other = Client::connect(&url, None).unwrap();
        other
            .execute("select pg_notify($1, $2)", &[&"pg_probe_channel", &"hi"])
            .unwrap();
        let note = client
            .notifications()
            .timeout_iter(Duration::from_secs(5))
            .next()
            .unwrap()
            .expect("a notification");
        assert_eq!(
            (note.channel.as_str(), note.payload.as_str()),
            ("pg_probe_channel", "hi")
        );
        other
            .execute("select pg_notify('pg_probe_channel', 'again')", &[])
            .unwrap();
        // Arrives while a query runs: kept for later.
        std::thread::sleep(Duration::from_millis(100));
        client.query_one("select 1", &[]).unwrap();
        assert!(client.notifications().iter().next().unwrap().is_some());
        assert!(client.notifications().iter().next().unwrap().is_none());
    }

    #[test]
    fn copies_on_a_server() {
        let Ok(url) = std::env::var("CITRUS_TEST_STATE") else {
            return;
        };
        let mut client = Client::connect(&url, None).unwrap();
        client
            .batch_execute("create temporary table pg_copy (n bigint, t text)")
            .unwrap();
        let text: String = (0..20_000)
            .map(|n| format!("{n}\trow {n} \\\\ é\n"))
            .collect();
        let mut tx = client.repeatable_read().unwrap();
        let level: String = tx
            .query_one("select current_setting('transaction_isolation')", &[])
            .unwrap()
            .get(0);
        assert_eq!(level, "repeatable read");
        let mut writer = tx.copy_in("copy pg_copy from stdin").unwrap();
        writer.write_all(text.as_bytes()).unwrap();
        writer.finish().unwrap();
        let mut back = String::new();
        tx.copy_out("copy (select n, t from pg_copy order by n) to stdout")
            .unwrap()
            .read_to_string(&mut back)
            .unwrap();
        assert!(back == text, "the copy differs");
        // Dropped in the middle: the connection goes on.
        let mut some = [0; 10];
        tx.copy_out("copy pg_copy to stdout")
            .unwrap()
            .read_exact(&mut some)
            .unwrap();
        tx.commit().unwrap();

        // Without `finish` nothing is copied, and the transaction is spoiled.
        let mut tx = client.transaction().unwrap();
        let mut writer = tx.copy_in("copy pg_copy from stdin").unwrap();
        writer.write_all(b"1\tlost\n").unwrap();
        drop(writer);
        assert!(tx.query_one("select 1", &[]).is_err());
        drop(tx);

        // A bad row, a failure while rows are sent, a statement that is no COPY.
        let mut tx = client.transaction().unwrap();
        let mut writer = tx.copy_in("copy pg_copy from stdin").unwrap();
        writer.write_all(b"word\tx\n").unwrap();
        assert_eq!(
            writer.finish().unwrap_err().code().map(|c| &*c.0),
            Some("22P02")
        );
        drop(tx);
        let mut tx = client.transaction().unwrap();
        let mut read = Vec::new();
        let mut reader = tx
            .copy_out("copy (select 1 / (3 - n) from generate_series(1, 5) n) to stdout")
            .unwrap();
        assert!(reader.read_to_end(&mut read).is_err());
        assert!(reader.read_to_end(&mut read).is_err(), "still failed");
        drop(reader);
        drop(tx);
        let mut tx = client.transaction().unwrap();
        assert!(tx.copy_out("select 1").is_err());
        assert!(tx.copy_out("copy no_such_table to stdout").is_err());
        drop(tx);

        let count: i64 = client
            .query_one("select count(*) from pg_copy", &[])
            .unwrap()
            .get(0);
        assert_eq!(count, 20_000);
    }

    #[test]
    fn text_values() {
        assert!(<Vec<String>>::from_sql(Some(b"{a,NULL}")).is_err());
        assert_eq!(
            <Vec<String>>::from_sql(Some(br#"{a,"b c","q\"x","NULL"}"#)).unwrap(),
            ["a", "b c", "q\"x", "NULL"]
        );
        assert_eq!(
            <Vec<Option<String>>>::from_sql(Some(b"{a,NULL}")).unwrap(),
            [Some("a".into()), None]
        );
        assert_eq!(
            <Vec<i64>>::from_sql(Some(b"{}")).unwrap(),
            Vec::<i64>::new()
        );
        assert_eq!(<Vec<u8>>::from_sql(Some(b"\\x00ff")).unwrap(), [0, 255]);
        assert!(bool::from_sql(Some(b"t")).unwrap());
        assert_eq!(<Option<i32>>::from_sql(None).unwrap(), None);
        assert!(i32::from_sql(None).is_err());
        let names = vec!["a".to_owned(), "b \"c\"\\".to_owned()];
        assert_eq!(names.to_sql().1.unwrap(), br#"{"a","b \"c\"\\"}"#);
        assert_eq!(f64::NAN.to_sql().1.unwrap(), b"NaN");
        assert_eq!(None::<i64>.to_sql().1, None);
    }
}
