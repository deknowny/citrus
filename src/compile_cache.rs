//! A wedged sccache server (citrus#174).
//!
//! The server lends the tokens of its own jobserver to the compilers it runs;
//! a compiler that is killed returns none. After several cancelled runs none
//! is left: clients wait, no compiler runs and nothing says why (Mac Home,
//! 23.12). The server is ended; its keeper or the next client starts another.
//! A client whose compile the server had accepted goes on without it
//! (`compiling locally instead`). One that still waited for the server to look
//! at its compiler fails; it would have waited forever.

use std::process::{Command, Stdio};
use std::time::Duration;

/// How often the agent looks.
pub const LOOK_EVERY: Duration = Duration::from_secs(20);
/// Looks in a row at the same server, without a compiler, and the same client.
const LOOKS: usize = 4;
/// The client has waited this long.
const CLIENT_WAITS: i64 = 60;

struct Process {
    pid: i64,
    parent: i64,
    age: i64,
    state: String,
    command: String,
}

fn parse(listing: &str) -> Vec<Process> {
    listing
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            Some(Process {
                pid: words.next()?.parse().ok()?,
                parent: words.next()?.parse().ok()?,
                age: crate::budget::parse_etime(words.next()?)?,
                state: words.next()?.to_owned(),
                command: words.collect::<Vec<_>>().join(" "),
            })
        })
        .collect()
}

/// The words after the program when it is sccache: none for the server, the
/// compiler for a client.
fn sccache(command: &str) -> Option<Vec<&str>> {
    let mut words = command.split_whitespace();
    let program = words.next()?;
    (program.rsplit('/').next() == Some("sccache")).then(|| words.collect())
}

/// The server that runs no compiler, and the clients that have waited for it
/// for a minute. A client with a process of its own does not wait: what the
/// server does not cache (binaries, tests, links) and what it left behind when
/// it ended, the client compiles itself. Of several servers it cannot tell
/// whose the clients are.
fn stuck(processes: &[Process]) -> Option<(i64, Vec<i64>)> {
    let mut servers = processes
        .iter()
        .filter(|process| sccache(&process.command).is_some_and(|words| words.is_empty()))
        .filter(|process| !process.state.starts_with('Z'));
    let server = servers.next()?;
    if servers.next().is_some() || crate::budget::is_stopped(&server.state) {
        return None;
    }
    let works = |pid: i64| {
        processes
            .iter()
            .any(|process| process.parent == pid && !process.state.starts_with('Z'))
    };
    let clients: Vec<i64> = processes
        .iter()
        .filter(|process| {
            process.age >= CLIENT_WAITS
                && !process.state.starts_with(['T', 't', 'Z'])
                && sccache(&process.command)
                    .is_some_and(|words| words.first().is_some_and(|word| !word.starts_with('-')))
                && !works(process.pid)
        })
        .map(|process| process.pid)
        .collect();
    (!works(server.pid) && !clients.is_empty()).then_some((server.pid, clients))
}

/// What the looks in a row had in common.
#[derive(Default)]
pub struct Watch {
    server: i64,
    clients: Vec<i64>,
    looks: usize,
}

impl Watch {
    /// The server to end, and how many clients wait for it.
    fn look(&mut self, processes: &[Process]) -> Option<(i64, usize)> {
        let Some((server, clients)) = stuck(processes) else {
            *self = Self::default();
            return None;
        };
        let same: Vec<i64> = clients
            .iter()
            .filter(|pid| self.clients.contains(pid))
            .copied()
            .collect();
        if self.server != server || same.is_empty() {
            *self = Self {
                server,
                clients,
                looks: 1,
            };
            return None;
        }
        self.clients = same;
        self.looks += 1;
        if self.looks < LOOKS {
            return None;
        }
        let waiting = clients.len();
        *self = Self::default();
        Some((server, waiting))
    }

    /// Look at the machine once; end a wedged server and say so.
    pub fn check(&mut self, machine: &str) {
        // Without a listing nothing is known: the count starts again.
        let processes = processes().unwrap_or_default();
        let Some((server, waiting)) = self.look(&processes) else {
            return;
        };
        let text = match crate::budget::terminate(server) {
            Ok(()) => format!(
                "{machine}: the sccache server (pid {server}) was stuck: {waiting} compilers waited for over a minute and it ran none. Ended it; the next ones get a new server"
            ),
            Err(error) => format!(
                "{machine}: the sccache server (pid {server}) is stuck, {waiting} compilers wait, and it cannot be ended: {error:#}"
            ),
        };
        eprintln!("citrus agent {text}");
        crate::pool::tell_keeper("on-stuck-cache", &text);
    }
}

/// This user's processes: another's server is not ours to end.
fn processes() -> Option<Vec<Process>> {
    // SAFETY: getuid has no arguments and cannot fail.
    let user = unsafe { libc::getuid() }.to_string();
    let output = Command::new("ps")
        .args([
            "-ww",
            "-U",
            &user,
            "-o",
            "pid=,ppid=,etime=,state=,command=",
        ])
        .env("LC_ALL", "C")
        .stderr(Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| parse(&String::from_utf8_lossy(&output.stdout)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SERVER: &str = "62247 1 23:55:18 S /opt/homebrew/bin/sccache\n";
    const CLIENT: &str =
        "49848 95919 06:03 S+ /opt/homebrew/bin/sccache /rust/bin/rustc --crate-name backend\n";

    fn seen(lines: &[&str]) -> Vec<Process> {
        parse(&lines.concat())
    }

    #[test]
    fn a_server_without_a_compiler_and_an_old_client_is_stuck() {
        assert_eq!(stuck(&seen(&[SERVER, CLIENT])), Some((62247, vec![49848])),);
        for other in [
            // It compiles for someone: the client waits its turn.
            "55074 62247 05:06 R /rust/bin/rustc --crate-name x\n",
            // The client compiles by itself.
            "55074 49848 05:06 R /rust/bin/rustc --crate-name x\n",
            // Two servers: whose is the client?
            "700 1 01:00:00 S sccache\n",
        ] {
            assert_eq!(stuck(&seen(&[SERVER, CLIENT, other])), None, "{other}");
        }
        // A dead child is no compiler.
        let dead = "55074 62247 05:06 Z (rustc)\n";
        assert!(stuck(&seen(&[SERVER, CLIENT, dead])).is_some());
        for lines in [
            [SERVER, ""],
            [CLIENT, ""],
            [SERVER, "9 1 00:59 S sccache rustc a.rs\n"],
            // Stopped on purpose, or not a compile.
            [SERVER, "9 1 09:00 T sccache rustc a.rs\n"],
            [SERVER, "9 1 09:00 S sccache --show-stats\n"],
            [SERVER, "9 1 09:00 S vim sccache rustc\n"],
            ["62247 1 23:55:18 T sccache\n", CLIENT],
        ] {
            assert_eq!(stuck(&seen(&lines)), None, "{lines:?}");
        }
    }

    #[test]
    fn only_the_same_client_waiting_look_after_look_ends_the_server() {
        let stuck = || seen(&[SERVER, CLIENT]);
        let mut watch = Watch::default();
        for _ in 1..LOOKS {
            assert_eq!(watch.look(&stuck()), None);
        }
        assert_eq!(watch.look(&stuck()), Some((62247, 1)));
        assert_eq!(watch.look(&stuck()), None, "and counts anew");

        // One look at a compiler, and the count starts again.
        let mut watch = Watch::default();
        for _ in 1..LOOKS {
            assert_eq!(watch.look(&stuck()), None);
        }
        let works = "55074 62247 05:06 R rustc\n";
        assert_eq!(watch.look(&seen(&[SERVER, CLIENT, works])), None);
        assert_eq!(watch.look(&stuck()), None);

        // The clients of the server that was ended compile by themselves for
        // minutes: the new, idle one stays.
        let next = "700 1 02:00 S /opt/homebrew/bin/sccache\n";
        let mut watch = Watch::default();
        for _ in 0..10 {
            let own = "55074 49848 02:00 R rustc\n";
            assert_eq!(watch.look(&seen(&[next, CLIENT, own])), None);
        }

        // Other clients each time: the server answers them.
        let mut watch = Watch::default();
        for pid in 100..110 {
            let client = format!("{pid} 1 01:30 S sccache cc -c a.c\n");
            assert_eq!(watch.look(&seen(&[SERVER, &client])), None);
        }
    }

    #[test]
    fn this_users_processes_are_read() {
        let own = i64::from(std::process::id());
        assert!(
            processes()
                .unwrap()
                .iter()
                .any(|process| process.pid == own)
        );
    }
}
