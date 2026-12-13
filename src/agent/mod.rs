//! Harness layer: runs an agent process and turns its output into `Event`s.
//! ACP (Agent Client Protocol, JSON-RPC over stdio) is the primary transport;
//! "raw" runs any CLI one prompt at a time.

mod acp;
mod proc;
mod raw;

pub use proc::kill_all;

use crate::config::{Harness, HarnessKind};
use proc::Proc;
use serde_json::Value;
use std::io::{BufRead, BufReader, Read};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::Arc;

#[derive(Clone, Debug)]
pub struct PermOption {
    pub id: String,
    pub name: String,
    pub kind: String,
}

#[derive(Debug)]
pub enum Event {
    Session(String),
    Text(String),
    Thought(String),
    Tool { id: String, title: String, status: String },
    ToolUpdate { id: String, title: Option<String>, status: Option<String> },
    Permission { req: Value, title: String, options: Vec<PermOption> },
    TurnEnd(String),
    /// Informational line that isn't a failure.
    Notice(String),
    /// The agent process died on its own (message includes its last stderr lines).
    Crashed(String),
    Error(String),
    Exited,
}

#[derive(Debug)]
pub enum Cmd {
    Prompt(String),
    Permission { req: Value, option: Option<String> },
    Cancel,
    Kill,
}

pub type Events = async_channel::Receiver<Event>;
pub type Cmds = async_channel::Sender<Cmd>;

pub fn start(h: &Harness, cwd: &Path, prompt: String) -> (Cmds, Events) {
    let (ctx, crx) = async_channel::unbounded::<Cmd>();
    let (etx, erx) = async_channel::unbounded::<Event>();
    let h = h.clone();
    let cwd = cwd.to_path_buf();
    std::thread::spawn(move || {
        let r = match h.kind {
            HarnessKind::Acp => acp::run(&h, &cwd, prompt, crx, etx.clone()),
            HarnessKind::Raw => raw::run(&h, &cwd, prompt, crx, etx.clone()),
        };
        if let Err(e) = r {
            let _ = etx.send_blocking(Event::Error(e.to_string()));
            let _ = etx.send_blocking(Event::Exited);
        }
    });
    (ctx, erx)
}

fn log_path() -> PathBuf {
    let dir = crate::config::state_dir().join("logs");
    let _ = std::fs::create_dir_all(&dir);
    dir.join(format!("{}.log", crate::history::now_ms()))
}

/// The last few error-looking lines of an agent's stderr log (agents also log
/// plenty of debug noise there), followed by where the full log is.
fn log_tail(p: &Path) -> String {
    let text = std::fs::read_to_string(p).unwrap_or_default();
    let errs: Vec<&str> = text
        .lines()
        .filter(|l| {
            let l = l.to_lowercase();
            ["error", "fatal", "panic", "exception", "not found", "denied", "failed"]
                .iter()
                .any(|k| l.contains(k))
        })
        .collect();
    let mut out = errs[errs.len().saturating_sub(3)..].join("\n");
    if !text.trim().is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&format!("log: {}", crate::search::tilde(p)));
    }
    out
}

/// A spawned agent: its process, stderr log, and exit status to come.
struct Running {
    proc: Arc<Proc>,
    log: PathBuf,
    /// Delivers the leader's exit status once it has exited and been reaped.
    status: std::sync::mpsc::Receiver<std::io::Result<ExitStatus>>,
}

fn spawn(argv: &[String], h: &Harness, cwd: &Path) -> anyhow::Result<(Running, ChildStdin, ChildStdout)> {
    let (bin, args) = argv.split_first().ok_or_else(|| anyhow::anyhow!("empty command"))?;
    let log = log_path();
    let stderr = std::fs::File::create(&log).map(Stdio::from).unwrap_or_else(|_| Stdio::null());
    let mut c = Command::new(bin);
    c.args(args)
        .current_dir(cwd)
        .envs(&h.env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(stderr);
    // Backstop if the daemon is killed outright: the agent gets SIGTERM.
    unsafe {
        c.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
    let (proc, stdin, stdout) = Proc::spawn(&mut c).map_err(|e| anyhow::anyhow!("couldn't start `{bin}`: {e}"))?;
    // Wait beside the output reader: if the agent exits but something it
    // started still holds stdout, wait() stops that and the reader gets EOF.
    let (tx, status) = std::sync::mpsc::channel();
    let p = proc.clone();
    std::thread::spawn(move || {
        let _ = tx.send(p.wait());
    });
    Ok((Running { proc, log, status }, stdin.unwrap(), stdout.unwrap()))
}

impl Running {
    /// After stdout closed: make sure the process goes away and get its status.
    fn finish(self) -> (std::io::Result<ExitStatus>, PathBuf) {
        // No-op once reaped; stops an agent that closed stdout but kept running.
        self.proc.terminate();
        let st = self.status.recv().unwrap_or_else(|_| Err(std::io::Error::other("waiter gone")));
        (st, self.log)
    }
}

/// Lines of a child's output. Invalid UTF-8 is replaced instead of ending
/// the stream.
fn lines(r: impl Read) -> impl Iterator<Item = String> {
    let mut r = BufReader::new(r);
    std::iter::from_fn(move || {
        let mut buf = Vec::new();
        match r.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => None,
            Ok(_) => {
                if buf.last() == Some(&b'\n') {
                    buf.pop();
                    if buf.last() == Some(&b'\r') {
                        buf.pop();
                    }
                }
                Some(String::from_utf8_lossy(&buf).into_owned())
            }
        }
    })
}

/// argv to resume a session in a terminal, if the harness knows how.
pub fn terminal_argv(term: &[String], h: &Harness, session: &str, cwd: &Path) -> Option<Vec<String>> {
    let tpl = h.terminal_resume.as_ref()?;
    let cwd_s = cwd.display().to_string();
    let mut v: Vec<String> = term.iter().map(|a| a.replace("{cwd}", &cwd_s)).collect();
    v.extend(tpl.iter().map(|a| a.replace("{session}", session)));
    Some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lossy_lines() {
        let input: &[u8] = b"one\r\ntw\xffo\nthree";
        let v: Vec<String> = lines(input).collect();
        assert_eq!(v, ["one", "tw\u{fffd}o", "three"]);
    }
}
