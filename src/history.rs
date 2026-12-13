use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Write;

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

fn path() -> std::path::PathBuf {
    crate::config::state_dir().join("history.jsonl")
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Newest first, one entry per id (later lines win).
pub fn load() -> Vec<Entry> {
    let text = std::fs::read_to_string(path()).unwrap_or_default();
    let mut by_id: HashMap<u64, Entry> = HashMap::new();
    for line in text.lines() {
        if let Ok(e) = serde_json::from_str::<Entry>(line) {
            by_id.insert(e.id, e);
        }
    }
    let mut v: Vec<Entry> = by_id.into_values().collect();
    v.sort_by(|a, b| b.id.cmp(&a.id));
    // The same prompt run twice in the same folder shows once (newest run
    // wins); in different folders they're different tasks.
    let mut seen = std::collections::HashSet::new();
    v.retain(|e| seen.insert((e.prompt.trim().to_lowercase(), e.cwd.clone())));
    v.truncate(200);
    v
}

pub fn append(e: &Entry) {
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path()) {
        if let Ok(s) = serde_json::to_string(e) {
            let _ = writeln!(f, "{s}");
        }
    }
}
