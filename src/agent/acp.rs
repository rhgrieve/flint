//! ACP runner: initialize → session/new → optional mode/model setup →
//! session/prompt, with session/update notifications streamed as `Event`s.

use super::{log_tail, Cmd, Event, PermOption};
use crate::config::Harness;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, Debug)]
enum Pending {
    Init,
    NewSession,
    /// A session setting applied before the first prompt ("mode", "model").
    Setup(&'static str),
    Prompt,
}

struct Writer(Mutex<Box<dyn Write + Send>>);
impl Writer {
    fn send(&self, v: Value) {
        let mut w = self.0.lock().unwrap();
        let _ = writeln!(w, "{v}");
        let _ = w.flush();
    }
}

struct AcpState {
    next_id: u64,
    pending: HashMap<u64, Pending>,
    /// Set once the session is ready for prompts.
    session: Option<String>,
    /// Session created but still being set up; prompts wait in `queued`.
    setup_session: Option<String>,
    setup: VecDeque<(Pending, &'static str, Value)>,
    queued: Vec<String>,
    /// Ids of session/request_permission requests we haven't answered yet.
    permissions: Vec<Value>,
}

impl AcpState {
    // Requests are written while the state lock is held, so ids, the
    // session/queue hand-off and the order on the wire all agree.
    fn request(&mut self, w: &Writer, kind: Pending, method: &str, params: Value) {
        let id = self.next_id;
        self.next_id += 1;
        self.pending.insert(id, kind);
        w.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
    }

    fn prompt(&mut self, w: &Writer, text: String) {
        match self.session.clone() {
            Some(sid) => self.request(
                w,
                Pending::Prompt,
                "session/prompt",
                json!({"sessionId": sid, "prompt": [{"type":"text","text":text}]}),
            ),
            None => self.queued.push(text),
        }
    }

    /// Send the next setup request, or mark the session ready and send any
    /// prompts that were waiting for it.
    fn next_setup(&mut self, w: &Writer) {
        if let Some((kind, method, params)) = self.setup.pop_front() {
            self.request(w, kind, method, params);
            return;
        }
        let Some(sid) = self.setup_session.take() else { return };
        self.session = Some(sid);
        for text in std::mem::take(&mut self.queued) {
            self.prompt(w, text);
        }
    }

    /// Cancel the turn. Per ACP this also answers every open permission
    /// request with "cancelled".
    fn cancel(&mut self, w: &Writer) {
        if let Some(sid) = &self.session {
            w.send(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":sid}}));
        }
        for req in std::mem::take(&mut self.permissions) {
            w.send(json!({"jsonrpc":"2.0","id":req,"result":{"outcome":{"outcome":"cancelled"}}}));
        }
    }

    /// Answer a permission request, unless it was already answered (e.g.
    /// cancelled by a turn cancel).
    fn answer(&mut self, w: &Writer, req: &Value, outcome: Value) {
        let Some(i) = self.permissions.iter().position(|r| r == req) else { return };
        self.permissions.remove(i);
        w.send(json!({"jsonrpc":"2.0","id":req,"result":{"outcome":outcome}}));
    }
}

/// How to select `model` given a session/new result: the `configOptions` entry
/// with id "model" (session/set_config_option) or the older `models` list
/// (session/set_model). Prefers whichever actually lists the id, then
/// configOptions. None if the agent offers neither.
fn model_request(res: &Value, sid: &str, model: &str) -> Option<(&'static str, Value)> {
    let opt = res["configOptions"].as_array().and_then(|a| a.iter().find(|o| o["id"] == "model"));
    // Option values, flattening grouped options.
    let opt_values: Vec<&str> = opt
        .and_then(|o| o["options"].as_array())
        .into_iter()
        .flatten()
        .flat_map(|o| match o["options"].as_array() {
            Some(group) => group.iter().collect(),
            None => vec![o],
        })
        .filter_map(|o| o["value"].as_str())
        .collect();
    let models = res["models"]["availableModels"].as_array();
    let model_ids: Vec<&str> = models.into_iter().flatten().filter_map(|m| m["modelId"].as_str()).collect();
    let via_config = (
        "session/set_config_option",
        json!({"sessionId": sid, "configId": "model", "value": model}),
    );
    let via_model = ("session/set_model", json!({"sessionId": sid, "modelId": model}));
    if opt.is_some() && opt_values.contains(&model) {
        Some(via_config)
    } else if models.is_some() && model_ids.contains(&model) {
        Some(via_model)
    } else if opt.is_some() {
        Some(via_config)
    } else if models.is_some() {
        Some(via_model)
    } else {
        None
    }
}

pub(super) fn run(
    h: &Harness,
    cwd: &Path,
    prompt: String,
    cmds: async_channel::Receiver<Cmd>,
    ev: async_channel::Sender<Event>,
) -> anyhow::Result<()> {
    let (run, stdin, stdout) = super::spawn(&h.command, h, cwd)?;
    let proc = run.proc.clone();
    // We stopped the agent (Kill, or a failed handshake already reported):
    // don't also report its exit as a crash.
    let stopped = Arc::new(AtomicBool::new(false));
    let w = Arc::new(Writer(Mutex::new(Box::new(stdin))));
    let st = Arc::new(Mutex::new(AcpState {
        next_id: 1,
        pending: HashMap::new(),
        session: None,
        setup_session: None,
        setup: VecDeque::new(),
        queued: vec![prompt],
        permissions: Vec::new(),
    }));

    st.lock().unwrap().request(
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
        let (w, st, proc, stopped) = (w.clone(), st.clone(), proc.clone(), stopped.clone());
        std::thread::spawn(move || {
            while let Ok(c) = cmds.recv_blocking() {
                match c {
                    Cmd::Prompt(text) => st.lock().unwrap().prompt(&w, text),
                    Cmd::Permission { req, option } => {
                        let outcome = match option {
                            Some(id) => json!({"outcome":"selected","optionId":id}),
                            None => json!({"outcome":"cancelled"}),
                        };
                        st.lock().unwrap().answer(&w, &req, outcome);
                    }
                    Cmd::Cancel => st.lock().unwrap().cancel(&w),
                    Cmd::Kill => {
                        stopped.store(true, Ordering::SeqCst);
                        proc.terminate();
                        break;
                    }
                }
            }
        });
    }

    let cwd_s = cwd.display().to_string();
    for line in super::lines(stdout) {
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
                    st.lock().unwrap().permissions.push(id.clone());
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
                let mut s = st.lock().unwrap();
                let kind = s.pending.remove(&id);
                if let Some(err) = msg.get("error") {
                    let m = err["message"].as_str().unwrap_or("agent error").to_string();
                    let detail = err.get("data").map(|d| format!(" ({d})")).unwrap_or_default();
                    match kind {
                        // Not fatal: report it and carry on with the agent's default.
                        Some(Pending::Setup(what)) => {
                            let _ = ev.send_blocking(Event::Notice(format!("couldn't set {what}: {m}")));
                            s.next_setup(&w);
                        }
                        Some(Pending::Init | Pending::NewSession) => {
                            // The error is the whole story; skip the exit report.
                            let _ = ev.send_blocking(Event::Error(format!("{m}{detail}")));
                            stopped.store(true, Ordering::SeqCst);
                            proc.terminate();
                        }
                        _ => {
                            let _ = ev.send_blocking(Event::Error(format!("{m}{detail}")));
                        }
                    }
                    continue;
                }
                let res = &msg["result"];
                match kind {
                    Some(Pending::Init) => s.request(
                        &w,
                        Pending::NewSession,
                        "session/new",
                        json!({"cwd": cwd_s, "mcpServers": []}),
                    ),
                    Some(Pending::NewSession) => {
                        let sid = res["sessionId"].as_str().unwrap_or("").to_string();
                        let _ = ev.send_blocking(Event::Session(sid.clone()));
                        if let Some(mode) = &h.mode {
                            let params = json!({"sessionId": sid, "modeId": mode});
                            s.setup.push_back((Pending::Setup("mode"), "session/set_mode", params));
                        }
                        if let Some(model) = &h.model {
                            match model_request(res, &sid, model) {
                                Some((method, params)) => s.setup.push_back((Pending::Setup("model"), method, params)),
                                None => {
                                    let n = format!("couldn't set model: {} doesn't offer a model choice", h.label());
                                    let _ = ev.send_blocking(Event::Notice(n));
                                }
                            }
                        }
                        s.setup_session = Some(sid);
                        s.next_setup(&w);
                    }
                    Some(Pending::Setup(_)) => s.next_setup(&w),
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
    let (status, log) = run.finish();
    if !stopped.load(Ordering::SeqCst) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_via_config_option() {
        // codex-acp: both, with the base model in configOptions.
        let res = json!({
            "configOptions": [{"id": "model", "options": [{"value": "gpt-6.2-sol"}, {"value": "gpt-6.3-astra"}]}],
            "models": {"availableModels": [{"modelId": "gpt-6.2-sol[high]"}]}
        });
        let (m, p) = model_request(&res, "s", "gpt-6.2-sol").unwrap();
        assert_eq!(m, "session/set_config_option");
        assert_eq!(p, json!({"sessionId":"s","configId":"model","value":"gpt-6.2-sol"}));
        // An id only the models list knows goes through set_model.
        let (m, p) = model_request(&res, "s", "gpt-6.2-sol[high]").unwrap();
        assert_eq!(m, "session/set_model");
        assert_eq!(p, json!({"sessionId":"s","modelId":"gpt-6.2-sol[high]"}));
        // Unknown: prefer configOptions and let the agent report the error.
        assert_eq!(model_request(&res, "s", "nope").unwrap().0, "session/set_config_option");
    }

    #[test]
    fn model_grouped_and_legacy() {
        let grouped = json!({"configOptions": [{"id": "model", "options": [{"group": "g", "options": [{"value": "sonnet"}]}]}]});
        assert_eq!(model_request(&grouped, "s", "sonnet").unwrap().0, "session/set_config_option");
        let legacy = json!({"models": {"availableModels": [{"modelId": "x"}]}});
        assert_eq!(model_request(&legacy, "s", "y").unwrap().0, "session/set_model");
        assert!(model_request(&json!({"sessionId": "s"}), "s", "x").is_none());
    }

    /// A Writer whose output the test can read back, one JSON value per line.
    #[derive(Clone, Default)]
    struct Buf(Arc<Mutex<Vec<u8>>>);
    impl Write for Buf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl Buf {
        fn take(&self) -> Vec<Value> {
            let b = std::mem::take(&mut *self.0.lock().unwrap());
            String::from_utf8(b).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
        }
    }

    fn state() -> AcpState {
        AcpState {
            next_id: 1,
            pending: HashMap::new(),
            session: None,
            setup_session: None,
            setup: VecDeque::new(),
            queued: vec!["first".into()],
            permissions: vec![],
        }
    }

    #[test]
    fn cancel_answers_open_permissions_once() {
        let buf = Buf::default();
        let w = Writer(Mutex::new(Box::new(buf.clone())));
        let mut s = state();
        s.session = Some("s".into());
        s.permissions = vec![json!(7), json!("x")];
        s.cancel(&w);
        let out = buf.take();
        assert_eq!(out[0]["method"], "session/cancel");
        assert_eq!(out[1], json!({"jsonrpc":"2.0","id":7,"result":{"outcome":{"outcome":"cancelled"}}}));
        assert_eq!(out[2]["id"], "x");
        // The HUD's answer to a request that was already cancelled is dropped.
        s.answer(&w, &json!(7), json!({"outcome":"selected","optionId":"allow"}));
        assert!(buf.take().is_empty());
    }

    #[test]
    fn setup_then_queued_prompts() {
        let buf = Buf::default();
        let w = Writer(Mutex::new(Box::new(buf.clone())));
        let mut s = state();
        s.setup_session = Some("s".into());
        s.setup.push_back((Pending::Setup("model"), "session/set_model", json!({})));
        s.next_setup(&w);
        // A follow-up typed during setup waits with the first prompt.
        s.prompt(&w, "second".into());
        assert_eq!(buf.take()[0]["method"], "session/set_model");
        s.next_setup(&w);
        let out = buf.take();
        let texts: Vec<&Value> = out.iter().map(|m| &m["params"]["prompt"][0]["text"]).collect();
        assert_eq!(texts, [&json!("first"), &json!("second")]);
        assert_eq!(s.session.as_deref(), Some("s"));
    }
}
