//! Send known diagnostic codes through the broker's existing TLS session.
use super::*;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::OpenOptionsExt;

pub(super) fn available(c: &mut Client) -> bool {
    c.query_one(
        "select to_regprocedure('borrowed.runtime_diagnostic(bigint,text,text)') is not null",
        &[],
    )
    .is_ok_and(|row| row.get(0))
}

pub(super) fn runtime(c: &mut Client, enabled: bool, generation: i64, phase: &str, code: &str) {
    if enabled {
        let _ = c.query_one(
            "select borrowed.runtime_diagnostic($1,$2,$3)",
            &[&generation, &phase, &code],
        );
    }
}

pub(super) fn job(c: &mut Client, job: &Job, stage: &str, code: &str) {
    if available(c) {
        let _ = c.query_one(
            "select borrowed.job_diagnostic($1,$2,$3)",
            &[&job.ticket, &stage, &code],
        );
    }
}

pub(super) fn tail(path: &Path) -> Option<String> {
    const LIMIT: u64 = 8192;
    let mut file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    file.seek(SeekFrom::Start(meta.len().saturating_sub(LIMIT)))
        .ok()?;
    let mut bytes = Vec::new();
    file.take(LIMIT).read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

pub(super) fn lima_code(tail: &str) -> Option<&'static str> {
    // Lima logs some failures it ignores (the mDNS port) with a reason.
    let s = tail
        .lines()
        .filter(|line| !line.contains("negligible-reason"))
        .collect::<Vec<_>>()
        .join("\n")
        .to_ascii_lowercase();
    if s.contains("unix_path_max") || s.contains("socket path") && s.contains("too long") {
        Some("socket-error")
    } else if s.contains("sandbox") && s.contains("deny")
        || s.contains("operation not permitted")
        || s.contains("permission denied")
    {
        Some("permission-denied")
    } else if s.contains("vzerrordomain")
        || s.contains("vz driver state stopped")
        || s.contains("failed to start the virtual machine")
    {
        Some("vz-error")
    } else if s.contains("provision") && (s.contains("failed") || s.contains("error"))
        || s.contains("citrus-docker.service")
    {
        Some("guest-provision-error")
    } else if s.contains("ssh") && (s.contains("failed") || s.contains("timed out")) {
        Some("ssh-error")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lima_errors_are_reduced_to_known_codes() {
        assert_eq!(
            lima_code("VZErrorDomain Code=1 URL=/Users/owner"),
            Some("vz-error")
        );
        assert_eq!(
            lima_code("ssh socket path is too long"),
            Some("socket-error")
        );
        assert_eq!(lima_code("unexpected key=secret /Users/owner"), None);
        assert_eq!(
            lima_code(
                r#"{"error":"listen udp 127.0.0.1:5353: bind: operation not permitted","negligible-reason":"mDNS port"}"#
            ),
            None
        );
        assert_eq!(
            lima_code(
                "level=fatal msg=\"cannot evaluate symlinks\": lstat /Users: operation not permitted"
            ),
            Some("permission-denied")
        );
    }
}
