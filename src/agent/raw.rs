//! Raw runner: one CLI invocation per prompt, output streamed as text or
//! parsed as Claude's stream-json.

use super::{log_tail, Cmd, Event};
use crate::config::Harness;
use super::proc::Proc;
use serde_json::Value;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

fn fill(template: &[String], prompt: &str, session: &str) -> Vec<String> {
    template
        .iter()
        .map(|a| a.replace("{prompt}", prompt).replace("{session}", session))
        .collect()
}

pub(super) fn run(
    h: &Harness,
    cwd: &Path,
    prompt: String,
    cmds: async_channel::Receiver<Cmd>,
    ev: async_channel::Sender<Event>,
) -> anyhow::Result<()> {
    let current: Arc<Mutex<Option<Arc<Proc>>>> = Arc::new(Mutex::new(None));
    // Set by Cancel/Kill so the run's exit reads as cancelled, not a crash.
    let cancelled = Arc::new(AtomicBool::new(false));
    let session: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let stream_json = h.format.as_deref() == Some("claude-stream-json");

    let run_one = |argv: Vec<String>| -> anyhow::Result<()> {
        cancelled.store(false, Ordering::SeqCst);
        let (run, stdin, stdout) = super::spawn(&argv, h, cwd)?;
        drop(stdin);
        {
            // Checked under the lock the pump cancels under: a Cancel sent
            // while we were spawning still applies.
            let mut cur = current.lock().unwrap();
            if cancelled.load(Ordering::SeqCst) {
                run.proc.terminate();
            }
            *cur = Some(run.proc.clone());
        }
        let mut got_result = false;
        for line in super::lines(stdout) {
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
        let (status, log) = run.finish();
        *current.lock().unwrap() = None;
        if !got_result {
            let e = match status {
                _ if cancelled.load(Ordering::SeqCst) => Event::TurnEnd("cancelled".into()),
                Ok(s) if s.success() => Event::TurnEnd("end_turn".into()),
                Ok(s) => {
                    let tail = log_tail(&log);
                    Event::Crashed(if tail.is_empty() { format!("exited ({s})") } else { format!("exited ({s})\n{tail}") })
                }
                Err(e) => Event::Crashed(format!("lost: {e}")),
            };
            let _ = ev.send_blocking(e);
        }
        Ok(())
    };

    // Cancel/kill handling runs beside the prompt loop.
    let (ptx, prx) = std::sync::mpsc::channel::<String>();
    {
        let (current, cancelled, ev) = (current.clone(), cancelled.clone(), ev.clone());
        std::thread::spawn(move || {
            while let Ok(c) = cmds.recv_blocking() {
                match c {
                    Cmd::Prompt(p) => {
                        let _ = ptx.send(p);
                    }
                    Cmd::Cancel | Cmd::Kill => {
                        let cur = current.lock().unwrap();
                        cancelled.store(true, Ordering::SeqCst);
                        if let Some(p) = cur.as_ref() {
                            p.terminate();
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
