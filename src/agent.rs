//! Harness layer: runs an agent process and turns its output into `Event`s.
//! ACP (Agent Client Protocol, JSON-RPC over stdio) is the primary transport;
//! "raw" runs any CLI one prompt at a time.

use crate::config::{Harness, HarnessKind};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};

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
            HarnessKind::Acp => run_acp(&h, &cwd, prompt, crx, etx.clone()),
            HarnessKind::Raw => run_raw(&h, &cwd, prompt, crx, etx.clone()),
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

/// Process groups of running agents, so the daemon can stop them on exit.
static GROUPS: Mutex<Vec<i32>> = Mutex::new(Vec::new());

/// Stop every running agent (called when the daemon is shutting down).
pub fn kill_all() {
    for pgid in GROUPS.lock().unwrap().drain(..) {
        unsafe {
            libc::kill(-pgid, libc::SIGTERM);
        }
    }
}

fn forget(child: &Child) {
    let pid = child.id() as i32;
    GROUPS.lock().unwrap().retain(|p| *p != pid);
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

/// Stop whatever is left in an agent's process group (e.g. a child the
/// adapter started before it died) and stop tracking it.
fn reap_group(child: &Child) {
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGTERM);
    }
    forget(child);
}

fn spawn(argv: &[String], h: &Harness, cwd: &Path) -> anyhow::Result<(Child, PathBuf)> {
    let (bin, args) = argv.split_first().ok_or_else(|| anyhow::anyhow!("empty command"))?;
    let log = log_path();
    let stderr = std::fs::File::create(&log).map(Stdio::from).unwrap_or_else(|_| Stdio::null());
    let mut c = Command::new(bin);
    c.args(args)
        .current_dir(cwd)
        .envs(&h.env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(stderr)
        .process_group(0);
    // Backstop if the daemon is killed outright: the agent gets SIGTERM.
    unsafe {
        c.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
    let child = c.spawn().map_err(|e| anyhow::anyhow!("couldn't start `{bin}`: {e}"))?;
    GROUPS.lock().unwrap().push(child.id() as i32);
    Ok((child, log))
}

fn kill_group(child: &mut Child) {
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGTERM);
    }
    let _ = child.kill();
}

// ---------------------------------------------------------------- ACP

#[derive(Clone, Copy)]
enum Pending {
    Init,
    NewSession,
    SetMode,
    Prompt,
}

struct AcpState {
    next_id: u64,
    pending: HashMap<u64, Pending>,
    session: Option<String>,
    /// Session created but its mode not yet applied; prompts wait.
    pending_session: Option<String>,
    queued: Vec<String>,
}

struct Writer(Mutex<ChildStdin>);
impl Writer {
    fn send(&self, v: Value) {
        let mut w = self.0.lock().unwrap();
        let _ = writeln!(w, "{v}");
        let _ = w.flush();
    }
}

fn run_acp(
    h: &Harness,
    cwd: &Path,
    prompt: String,
    cmds: async_channel::Receiver<Cmd>,
    ev: async_channel::Sender<Event>,
) -> anyhow::Result<()> {
    let (mut child, log) = spawn(&h.command, h, cwd)?;
    let killed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let child = Arc::new(Mutex::new(child));
    let w = Arc::new(Writer(Mutex::new(stdin)));
    let st = Arc::new(Mutex::new(AcpState {
        next_id: 1,
        pending: HashMap::new(),
        session: None,
        pending_session: None,
        queued: vec![prompt],
    }));

    let request = |st: &Mutex<AcpState>, w: &Writer, kind: Pending, method: &str, params: Value| {
        let id = {
            let mut s = st.lock().unwrap();
            let id = s.next_id;
            s.next_id += 1;
            s.pending.insert(id, kind);
            id
        };
        w.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
    };

    // Mark the session ready and send any prompts that were waiting for it.
    let flush = |st: &Mutex<AcpState>, w: &Writer, sid: String| {
        let queued = {
            let mut s = st.lock().unwrap();
            s.session = Some(sid.clone());
            s.pending_session = None;
            std::mem::take(&mut s.queued)
        };
        for text in queued {
            request(
                st,
                w,
                Pending::Prompt,
                "session/prompt",
                json!({"sessionId": sid, "prompt": [{"type":"text","text":text}]}),
            );
        }
    };

    request(
        &st,
        &w,
        Pending::Init,
        "initialize",
        json!({
            "protocolVersion": 1,
            "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false},
            "clientInfo": {"name": "flint", "version": env!("CARGO_PKG_VERSION")}
        }),
    );

    // Command pump.
    {
        let (w, st, child, killed) = (w.clone(), st.clone(), child.clone(), killed.clone());
        std::thread::spawn(move || {
            while let Ok(c) = cmds.recv_blocking() {
                match c {
                    Cmd::Prompt(text) => {
                        let sid = st.lock().unwrap().session.clone();
                        match sid {
                            Some(sid) => request(
                                &st,
                                &w,
                                Pending::Prompt,
                                "session/prompt",
                                json!({"sessionId": sid, "prompt": [{"type":"text","text":text}]}),
                            ),
                            None => st.lock().unwrap().queued.push(text),
                        }
                    }
                    Cmd::Permission { req, option } => {
                        let outcome = match option {
                            Some(id) => json!({"outcome":"selected","optionId":id}),
                            None => json!({"outcome":"cancelled"}),
                        };
                        w.send(json!({"jsonrpc":"2.0","id":req,"result":{"outcome":outcome}}));
                    }
                    Cmd::Cancel => {
                        if let Some(sid) = st.lock().unwrap().session.clone() {
                            w.send(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":sid}}));
                        }
                    }
                    Cmd::Kill => {
                        killed.store(true, std::sync::atomic::Ordering::SeqCst);
                        kill_group(&mut child.lock().unwrap());
                        break;
                    }
                }
            }
        });
    }

    let cwd_s = cwd.display().to_string();
    for line in BufReader::new(stdout).lines() {
        let Ok(line) = line else { break };
        let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
        let method = msg.get("method").and_then(|m| m.as_str());
        let id = msg.get("id").cloned();
        match (method, id) {
            // Request from the agent.
            (Some(m), Some(id)) => {
                if m == "session/request_permission" {
                    let p = &msg["params"];
                    let title = p["toolCall"]["title"].as_str().unwrap_or("Allow this action?").to_string();
                    let options = p["options"]
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .map(|o| PermOption {
                                    id: o["optionId"].as_str().unwrap_or("").into(),
                                    name: o["name"].as_str().unwrap_or("").into(),
                                    kind: o["kind"].as_str().unwrap_or("").into(),
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    let _ = ev.send_blocking(Event::Permission { req: id, title, options });
                } else {
                    w.send(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":format!("flint does not support {m}")}}));
                }
            }
            // Notification.
            (Some("session/update"), None) => {
                if let Some(e) = map_update(&msg["params"]["update"]) {
                    let _ = ev.send_blocking(e);
                }
            }
            (Some(_), None) => {}
            // Response to one of our requests.
            (None, Some(id)) => {
                let Some(id) = id.as_u64() else { continue };
                let kind = st.lock().unwrap().pending.remove(&id);
                if let Some(err) = msg.get("error") {
                    let m = err["message"].as_str().unwrap_or("agent error").to_string();
                    let detail = err.get("data").map(|d| format!(" ({d})")).unwrap_or_default();
                    if matches!(kind, Some(Pending::SetMode)) {
                        // Not fatal: report it and run in the agent's default mode.
                        let _ = ev.send_blocking(Event::Notice(format!("couldn't set mode: {m}")));
                        let sid = st.lock().unwrap().pending_session.clone().unwrap_or_default();
                        flush(&st, &w, sid);
                        continue;
                    }
                    let _ = ev.send_blocking(Event::Error(format!("{m}{detail}")));
                    if matches!(kind, Some(Pending::Init) | Some(Pending::NewSession)) {
                        kill_group(&mut child.lock().unwrap());
                    }
                    continue;
                }
                let res = &msg["result"];
                match kind {
                    Some(Pending::Init) => request(
                        &st,
                        &w,
                        Pending::NewSession,
                        "session/new",
                        json!({"cwd": cwd_s, "mcpServers": []}),
                    ),
                    Some(Pending::NewSession) => {
                        let sid = res["sessionId"].as_str().unwrap_or("").to_string();
                        let _ = ev.send_blocking(Event::Session(sid.clone()));
                        match &h.mode {
                            Some(mode) => {
                                st.lock().unwrap().pending_session = Some(sid.clone());
                                request(
                                    &st,
                                    &w,
                                    Pending::SetMode,
                                    "session/set_mode",
                                    json!({"sessionId": sid, "modeId": mode}),
                                );
                            }
                            None => flush(&st, &w, sid),
                        }
                    }
                    Some(Pending::SetMode) => {
                        let sid = st.lock().unwrap().pending_session.clone().unwrap_or_default();
                        flush(&st, &w, sid);
                    }
                    Some(Pending::Prompt) => {
                        let reason = res["stopReason"].as_str().unwrap_or("end_turn").to_string();
                        let _ = ev.send_blocking(Event::TurnEnd(reason));
                    }
                    None => {}
                }
            }
            (None, None) => {}
        }
    }
    let status = child.lock().unwrap().wait();
    reap_group(&child.lock().unwrap());
    if !killed.load(std::sync::atomic::Ordering::SeqCst) {
        // The agent went away on its own: say how, with its last stderr lines.
        let how = match status {
            Ok(s) if s.success() => "agent process exited".to_string(),
            Ok(s) => format!("agent process exited ({s})"),
            Err(e) => format!("agent process lost: {e}"),
        };
        let tail = log_tail(&log);
        let msg = if tail.is_empty() { how } else { format!("{how}\n{tail}") };
        let _ = ev.send_blocking(Event::Crashed(msg));
    }
    let _ = ev.send_blocking(Event::Exited);
    Ok(())
}

fn content_text(c: &Value) -> Option<String> {
    match c["type"].as_str() {
        Some("text") => c["text"].as_str().map(String::from),
        _ => None,
    }
}

fn map_update(u: &Value) -> Option<Event> {
    let kind = u["sessionUpdate"].as_str()?;
    match kind {
        "agent_message_chunk" => content_text(&u["content"]).map(Event::Text),
        "agent_thought_chunk" => content_text(&u["content"]).map(Event::Thought),
        "tool_call" => Some(Event::Tool {
            id: u["toolCallId"].as_str().unwrap_or("").into(),
            title: u["title"].as_str().unwrap_or("tool").into(),
            status: u["status"].as_str().unwrap_or("pending").into(),
        }),
        "tool_call_update" => Some(Event::ToolUpdate {
            id: u["toolCallId"].as_str().unwrap_or("").into(),
            title: u["title"].as_str().map(String::from),
            status: u["status"].as_str().map(String::from),
        }),
        _ => None,
    }
}

// ---------------------------------------------------------------- raw

fn fill(template: &[String], prompt: &str, session: &str) -> Vec<String> {
    template
        .iter()
        .map(|a| a.replace("{prompt}", prompt).replace("{session}", session))
        .collect()
}

fn run_raw(
    h: &Harness,
    cwd: &Path,
    prompt: String,
    cmds: async_channel::Receiver<Cmd>,
    ev: async_channel::Sender<Event>,
) -> anyhow::Result<()> {
    let current: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
    let session: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let stream_json = h.format.as_deref() == Some("claude-stream-json");

    let run_one = |argv: Vec<String>| -> anyhow::Result<()> {
        let (mut child, log) = spawn(&argv, h, cwd)?;
        drop(child.stdin.take());
        let stdout = child.stdout.take().unwrap();
        *current.lock().unwrap() = Some(child);
        let mut got_result = false;
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if !stream_json {
                let _ = ev.send_blocking(Event::Text(line + "\n"));
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
            for e in map_claude_stream(&v) {
                if let Event::Session(s) = &e {
                    *session.lock().unwrap() = Some(s.clone());
                }
                if matches!(e, Event::TurnEnd(_)) {
                    got_result = true;
                }
                let _ = ev.send_blocking(e);
            }
        }
        let status = current.lock().unwrap().take().map(|mut c| {
            let st = c.wait();
            reap_group(&c);
            st
        });
        if !got_result {
            match status {
                Some(Ok(s)) if s.success() => {
                    let _ = ev.send_blocking(Event::TurnEnd("end_turn".into()));
                }
                Some(Ok(s)) => {
                    let tail = log_tail(&log);
                    let msg = if tail.is_empty() { format!("exited ({s})") } else { format!("exited ({s})\n{tail}") };
                    let _ = ev.send_blocking(Event::Crashed(msg));
                }
                _ => {
                    let _ = ev.send_blocking(Event::TurnEnd("cancelled".into()));
                }
            }
        }
        Ok(())
    };

    // Kill handling runs beside the prompt loop.
    let (ptx, prx) = std::sync::mpsc::channel::<String>();
    {
        let current = current.clone();
        let ev = ev.clone();
        std::thread::spawn(move || {
            while let Ok(c) = cmds.recv_blocking() {
                match c {
                    Cmd::Prompt(p) => {
                        let _ = ptx.send(p);
                    }
                    Cmd::Cancel | Cmd::Kill => {
                        if let Some(c) = current.lock().unwrap().as_mut() {
                            kill_group(c);
                        }
                        if matches!(c, Cmd::Kill) {
                            break;
                        }
                    }
                    Cmd::Permission { .. } => {
                        let _ = ev.send_blocking(Event::Error("this harness can't take approvals".into()));
                    }
                }
            }
        });
    }

    run_one(fill(&h.command, &prompt, ""))?;
    while let Ok(p) = prx.recv() {
        let sid = session.lock().unwrap().clone();
        match (&h.resume_command, sid) {
            (Some(tpl), Some(sid)) => run_one(fill(tpl, &p, &sid))?,
            _ => {
                let _ = ev.send_blocking(Event::Error("this harness can't take follow-ups".into()));
            }
        }
    }
    let _ = ev.send_blocking(Event::Exited);
    Ok(())
}

fn tool_title(name: &str, input: &Value) -> String {
    let arg = ["command", "file_path", "path", "pattern", "url", "description"]
        .iter()
        .find_map(|k| input[*k].as_str());
    match arg {
        Some(a) => format!("{name}: {a}"),
        None => name.to_string(),
    }
}

fn map_claude_stream(v: &Value) -> Vec<Event> {
    let mut out = vec![];
    match v["type"].as_str() {
        Some("system") => {
            if let Some(s) = v["session_id"].as_str() {
                out.push(Event::Session(s.into()));
            }
        }
        Some("assistant") => {
            for c in v["message"]["content"].as_array().into_iter().flatten() {
                match c["type"].as_str() {
                    Some("text") => out.push(Event::Text(c["text"].as_str().unwrap_or("").to_string() + "\n")),
                    Some("thinking") => out.push(Event::Thought(c["thinking"].as_str().unwrap_or("").into())),
                    Some("tool_use") => out.push(Event::Tool {
                        id: c["id"].as_str().unwrap_or("").into(),
                        title: tool_title(c["name"].as_str().unwrap_or("tool"), &c["input"]),
                        status: "in_progress".into(),
                    }),
                    _ => {}
                }
            }
        }
        Some("user") => {
            for c in v["message"]["content"].as_array().into_iter().flatten() {
                if c["type"].as_str() == Some("tool_result") {
                    let failed = c["is_error"].as_bool().unwrap_or(false);
                    out.push(Event::ToolUpdate {
                        id: c["tool_use_id"].as_str().unwrap_or("").into(),
                        title: None,
                        status: Some(if failed { "failed" } else { "completed" }.into()),
                    });
                }
            }
        }
        Some("result") => {
            if v["is_error"].as_bool().unwrap_or(false) {
                out.push(Event::Error(v["result"].as_str().unwrap_or("failed").into()));
            }
            out.push(Event::TurnEnd(v["subtype"].as_str().unwrap_or("end_turn").into()));
        }
        _ => {}
    }
    out
}

/// argv to resume a session in a terminal, if the harness knows how.
pub fn terminal_argv(term: &[String], h: &Harness, session: &str, cwd: &PathBuf) -> Option<Vec<String>> {
    let tpl = h.terminal_resume.as_ref()?;
    let cwd_s = cwd.display().to_string();
    let mut v: Vec<String> = term.iter().map(|a| a.replace("{cwd}", &cwd_s)).collect();
    v.extend(tpl.iter().map(|a| a.replace("{session}", session)));
    Some(v)
}
