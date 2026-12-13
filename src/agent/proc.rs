//! A spawned agent process that leads its own process group.
//!
//! The leader is waited for with `WNOWAIT` first, so it stays a zombie (and its
//! pid, which is also the pgid, can't be reused) until the rest of the group is
//! gone. Only then is it reaped, and from that point the group is never
//! signalled again.

use std::io;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{ChildStdin, ChildStdout, Command, ExitStatus};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long a group gets to exit after SIGTERM before it gets SIGKILL.
const GRACE: Duration = Duration::from_millis(1500);

/// Running agents, so the daemon can stop them on exit.
static GROUPS: Mutex<Vec<Arc<Proc>>> = Mutex::new(Vec::new());

pub struct Proc {
    /// Leader pid, and the group's pgid (spawned with `process_group(0)`).
    pid: i32,
    /// Set once the leader is reaped. Held while signalling so a reap can't
    /// slip in between the check and the kill().
    reaped: Mutex<bool>,
}

impl Proc {
    /// Spawn `c` as the leader of a new process group. stdin/stdout are
    /// returned if the command piped them.
    pub fn spawn(c: &mut Command) -> io::Result<(Arc<Proc>, Option<ChildStdin>, Option<ChildStdout>)> {
        let mut child = c.process_group(0).spawn()?;
        let p = Arc::new(Proc { pid: child.id() as i32, reaped: Mutex::new(false) });
        GROUPS.lock().unwrap().push(p.clone());
        // `child` is dropped without waiting: `wait()` below reaps it.
        Ok((p, child.stdin.take(), child.stdout.take()))
    }

    /// Signal the whole group unless the leader has been reaped.
    fn signal(&self, sig: i32) -> bool {
        let reaped = self.reaped.lock().unwrap();
        if *reaped {
            return false;
        }
        unsafe { libc::kill(-self.pid, sig) == 0 }
    }

    /// SIGTERM the group, then SIGKILL whatever is left after the grace period.
    /// Returns at once; the escalation happens on its own thread.
    pub fn terminate(self: &Arc<Self>) {
        if !self.signal(libc::SIGTERM) {
            return;
        }
        let p = self.clone();
        std::thread::spawn(move || p.stop_group());
    }

    /// Blocking: TERM, wait up to GRACE for the group to empty, then KILL.
    fn stop_group(&self) {
        if !group_alive(self.pid) || !self.signal(libc::SIGTERM) {
            return;
        }
        let deadline = Instant::now() + GRACE;
        while Instant::now() < deadline {
            if !group_alive(self.pid) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        self.signal(libc::SIGKILL);
    }

    /// Wait for the leader to exit, stop anything it left in its group, then
    /// reap it. Call from one thread only; it doesn't block `terminate()`.
    pub fn wait(&self) -> io::Result<ExitStatus> {
        let r = loop {
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            let r = unsafe {
                libc::waitid(libc::P_PID, self.pid as libc::id_t, &mut info, libc::WEXITED | libc::WNOWAIT)
            };
            if r == 0 {
                break Ok(());
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                break Err(e);
            }
        };
        if r.is_ok() {
            // The zombie leader still pins the pgid: clean up leftovers (e.g.
            // a grandchild holding our stdout pipe open) before reaping.
            self.stop_group();
        }
        let status = {
            let mut reaped = self.reaped.lock().unwrap();
            let mut status = 0;
            let w = unsafe { libc::waitpid(self.pid, &mut status, 0) };
            *reaped = true;
            if w == self.pid { Ok(ExitStatus::from_raw(status)) } else { Err(io::Error::last_os_error()) }
        };
        GROUPS.lock().unwrap().retain(|p| p.pid != self.pid);
        r.and(status)
    }
}

/// Stop every running agent (called when the daemon is shutting down). Blocks
/// for at most GRACE, and only if something ignores SIGTERM.
pub fn kill_all() {
    let procs: Vec<Arc<Proc>> = GROUPS.lock().unwrap().clone();
    for p in &procs {
        p.signal(libc::SIGTERM);
    }
    let deadline = Instant::now() + GRACE;
    while Instant::now() < deadline && procs.iter().any(|p| group_alive(p.pid)) {
        std::thread::sleep(Duration::from_millis(50));
    }
    for p in &procs {
        if group_alive(p.pid) {
            p.signal(libc::SIGKILL);
        }
    }
}

/// (state, pgrp) from a /proc/<pid>/stat line. The command name may contain
/// spaces and parentheses, so parse from the last ')'.
fn parse_stat(stat: &str) -> Option<(char, i32)> {
    let rest = &stat[stat.rfind(')')? + 1..];
    let mut f = rest.split_whitespace();
    let state = f.next()?.chars().next()?;
    let _ppid = f.next()?;
    let pgrp = f.next()?.parse().ok()?;
    Some((state, pgrp))
}

/// Whether any live (non-zombie) process is in group `pgid`.
fn group_alive(pgid: i32) -> bool {
    let Ok(dir) = std::fs::read_dir("/proc") else { return false };
    dir.flatten()
        .filter(|e| e.file_name().to_str().is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit())))
        .filter_map(|e| std::fs::read_to_string(e.path().join("stat")).ok())
        .filter_map(|s| parse_stat(&s))
        .any(|(state, pgrp)| pgrp == pgid && !matches!(state, 'Z' | 'X'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;

    fn sh(script: &str) -> Arc<Proc> {
        let mut c = Command::new("sh");
        c.args(["-c", script]).stdin(Stdio::null()).stdout(Stdio::null());
        Proc::spawn(&mut c).unwrap().0
    }

    #[test]
    fn parses_stat() {
        assert_eq!(parse_stat("123 (we) ird) S 1 456 456 0"), Some(('S', 456)));
        assert_eq!(parse_stat("7 (sleep) Z 1 7 7"), Some(('Z', 7)));
        assert_eq!(parse_stat("garbage"), None);
    }

    #[test]
    fn terminate_kills_whole_group() {
        let p = sh("sleep 30 & sleep 30");
        std::thread::sleep(Duration::from_millis(200));
        assert!(group_alive(p.pid));
        p.terminate();
        let st = p.wait().unwrap();
        assert_eq!(st.signal(), Some(libc::SIGTERM));
        assert!(!group_alive(p.pid));
        // Reaped: the group must never be signalled again.
        assert!(!p.signal(0));
        p.terminate();
    }

    #[test]
    fn escalates_to_sigkill() {
        // Ignored signals survive exec, so both sleeps ignore TERM too.
        let p = sh("trap '' TERM; sleep 30 & sleep 30");
        std::thread::sleep(Duration::from_millis(200));
        let t = Instant::now();
        p.terminate();
        let st = p.wait().unwrap();
        assert_eq!(st.signal(), Some(libc::SIGKILL));
        assert!(t.elapsed() < Duration::from_secs(5));
        assert!(!group_alive(p.pid));
    }

    #[test]
    fn wait_cleans_up_leftovers() {
        // The leader exits on its own; its background child must not outlive it.
        let p = sh("sleep 30 & exit 3");
        let st = p.wait().unwrap();
        assert_eq!(st.code(), Some(3));
        assert!(!group_alive(p.pid));
    }
}
