use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Write;
use std::sync::OnceLock;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Entry {
    pub id: u64,
    pub prompt: String,
    pub harness: String,
    #[serde(default)]
    pub session: Option<String>,
    pub cwd: String,
    #[serde(default)]
    pub status: Option<String>,
}

/// Rewrite history.jsonl once it has this many lines...
const COMPACT_LINES: usize = 2000;
/// ...keeping the newest record of this many tasks.
const COMPACT_KEEP: usize = 1000;

fn path() -> std::path::PathBuf {
    crate::config::state_dir().join("history.jsonl")
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

static DAEMON_START: OnceLock<u64> = OnceLock::new();

/// Call once at daemon start: tasks "running" from before it are dead.
pub fn mark_daemon_start() {
    DAEMON_START.get_or_init(now_ms);
}

/// Newest first, one entry per id (later lines win).
pub fn load() -> Vec<Entry> {
    let text = std::fs::read_to_string(path()).unwrap_or_default();
    let (mut v, lines) = parse(&text);
    if lines > COMPACT_LINES {
        compact(&v);
    }
    // A previous daemon died with these running; don't show them as live.
    let start = *DAEMON_START.get_or_init(now_ms);
    mark_stale(&mut v, start);
    // The same prompt run twice in the same folder shows once (newest run
    // wins); in different folders they're different tasks.
    let mut seen = std::collections::HashSet::new();
    v.retain(|e| seen.insert((e.prompt.trim().to_lowercase(), e.cwd.clone())));
    v.truncate(200);
    v
}

/// Every task's newest record, newest first, and the number of lines read.
fn parse(text: &str) -> (Vec<Entry>, usize) {
    let mut by_id: HashMap<u64, Entry> = HashMap::new();
    let mut lines = 0;
    for line in text.lines() {
        lines += 1;
        if let Ok(e) = serde_json::from_str::<Entry>(line) {
            by_id.insert(e.id, e);
        }
    }
    let mut v: Vec<Entry> = by_id.into_values().collect();
    v.sort_by_key(|e| std::cmp::Reverse(e.id));
    (v, lines)
}

fn mark_stale(v: &mut [Entry], start: u64) {
    for e in v.iter_mut().filter(|e| e.id < start && e.status.as_deref() == Some("running")) {
        e.status = Some("stopped".into());
    }
}

/// One line per task (the newest), oldest first, as append() would write them.
fn compacted(newest_first: &[Entry]) -> String {
    let mut s = String::new();
    for e in newest_first.iter().take(COMPACT_KEEP).rev() {
        if let Ok(line) = serde_json::to_string(e) {
            s.push_str(&line);
            s.push('\n');
        }
    }
    s
}

/// Runs on the GTK thread like append(), so the two can't interleave.
fn compact(newest_first: &[Entry]) {
    if let Err(e) = crate::sys::write_atomic(&path(), compacted(newest_first).as_bytes()) {
        eprintln!("flint: compact history: {e}");
    }
}

pub fn append(e: &Entry) {
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path())
        && let Ok(s) = serde_json::to_string(e)
    {
        let _ = writeln!(f, "{s}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: u64, status: &str) -> Entry {
        Entry {
            id,
            prompt: format!("p{id}"),
            harness: "h".into(),
            session: None,
            cwd: "/".into(),
            status: Some(status.into()),
        }
    }

    #[test]
    fn newest_record_wins_and_compacts() {
        let lines: Vec<String> = [entry(1, "running"), entry(2, "running"), entry(1, "done"), entry(3, "running")]
            .iter()
            .map(|e| serde_json::to_string(e).unwrap())
            .collect();
        let (v, n) = parse(&(lines.join("\n") + "\nnot json\n"));
        assert_eq!(n, 5);
        assert_eq!(v.iter().map(|e| e.id).collect::<Vec<_>>(), [3, 2, 1]);
        assert_eq!(v[2].status.as_deref(), Some("done"));
        let (again, n) = parse(&compacted(&v));
        assert_eq!(n, 3);
        assert_eq!(again.iter().map(|e| (e.id, e.status.clone())).collect::<Vec<_>>(),
                   v.iter().map(|e| (e.id, e.status.clone())).collect::<Vec<_>>());
    }

    #[test]
    fn running_before_start_is_stopped() {
        let mut v = vec![entry(10, "running"), entry(5, "running"), entry(4, "done")];
        mark_stale(&mut v, 8);
        let s: Vec<_> = v.iter().map(|e| e.status.as_deref().unwrap()).collect();
        assert_eq!(s, ["running", "stopped", "done"]);
    }
}
