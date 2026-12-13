use crate::config::{expand, Config, FilesConfig};
use crate::history::{self, Entry};
use nucleo_matcher::pattern::{AtomKind, CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config as MConfig, Matcher, Utf32Str};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex, RwLock};

pub use crate::sys::tilde;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Ask,
    App,
    Setting,
    Recent,
    File,
    Site,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::Ask => "Agent",
            Kind::App => "Applications",
            Kind::Setting => "Settings",
            Kind::Recent => "Recent tasks",
            Kind::File => "Files",
            Kind::Site => "Website",
        }
    }
    /// The "file:" style prefix that limits a search to this kind.
    pub fn from_prefix(word: &str) -> Option<Kind> {
        match word.to_lowercase().as_str() {
            "ask" | "agent" => Some(Kind::Ask),
            "app" | "apps" => Some(Kind::App),
            "file" | "files" => Some(Kind::File),
            "task" | "tasks" => Some(Kind::Recent),
            "setting" | "settings" => Some(Kind::Setting),
            "site" | "url" | "web" => Some(Kind::Site),
            _ => None,
        }
    }

    /// Label for the scope pill.
    pub fn prefix(self) -> &'static str {
        match self {
            Kind::Ask => "ask",
            Kind::App => "app",
            Kind::File => "file",
            Kind::Recent => "task",
            Kind::Setting => "setting",
            Kind::Site => "site",
        }
    }

    /// Tag at the right of a result row.
    pub fn tag(self) -> &'static str {
        match self {
            Kind::Ask => "↵ run",
            Kind::App => "App",
            Kind::Setting => "Setting",
            Kind::Recent => "Task",
            Kind::File => "File",
            Kind::Site => "Website",
        }
    }

    /// Cap per section; a scoped search shows more of its one kind.
    fn cap_scoped(self, scoped: bool) -> usize {
        if scoped { self.cap() * 3 } else { self.cap() }
    }

    fn cap(self) -> usize {
        match self {
            Kind::Ask => 1,
            Kind::App => 5,
            Kind::Setting => 4,
            Kind::Recent => 3,
            Kind::File => 8,
            Kind::Site => 1,
        }
    }
}

#[derive(Clone, Debug)]
pub enum Action {
    App(String),
    Open(PathBuf),
    Exec(String),
    Ask(String),
    Recent(Entry),
    /// A web address, opened in the default browser.
    Url(String),
}

#[derive(Clone, Debug)]
pub struct Item {
    pub kind: Kind,
    pub title: String,
    pub subtitle: String,
    /// Themed icon name, or a serialized GIcon for apps (prefixed "gicon:").
    pub icon: String,
    pub action: Action,
    /// Stable key for frecency.
    pub key: String,
    pub haystack: String,
    pub score: u32,
}

impl Item {
    /// The "Ask <harness>" row that sends `text` to the agent.
    pub fn ask(text: &str, harness_label: &str) -> Item {
        Item {
            kind: Kind::Ask,
            title: match split_dir_prefix(text.trim_start_matches('>')) {
                Some((dir, _)) => format!("Ask {harness_label} in {}", tilde(&dir)),
                None => format!("Ask {harness_label}"),
            },
            subtitle: text.to_string(),
            icon: "starred-symbolic".into(),
            action: Action::Ask(text.to_string()),
            key: "ask".into(),
            haystack: String::new(),
            score: 0,
        }
    }
}

pub struct Section {
    pub kind: Kind,
    pub items: Vec<Item>,
}

pub struct Request {
    pub seq: u64,
    pub query: String,
    pub harness_label: String,
    /// Limit results to one kind (from an "app:" style prefix).
    pub scope: Option<Kind>,
}

// ---------- frecency ----------

#[derive(Default, Clone)]
pub struct Frecency {
    map: HashMap<String, (u32, u64)>,
}

impl Frecency {
    fn path() -> PathBuf {
        crate::config::state_dir().join("frecency.json")
    }
    pub fn load() -> Self {
        let mut map: HashMap<String, (u32, u64)> = std::fs::read_to_string(Self::path())
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        // Older versions recorded "recent:<id>" keys, which never repeat.
        map.retain(|k, _| !k.starts_with("recent:"));
        Self { map }
    }
    pub fn record(&mut self, key: &str) {
        let e = self.map.entry(key.to_string()).or_insert((0, 0));
        e.0 += 1;
        e.1 = history::now_ms();
        if let Ok(s) = serde_json::to_string(&self.map)
            && let Err(e) = crate::sys::write_atomic(&Self::path(), s.as_bytes())
        {
            eprintln!("flint: save frecency: {e}");
        }
    }
    /// Roughly "uses per week, decayed".
    pub fn weight(&self, key: &str) -> f64 {
        match self.map.get(key) {
            None => 0.0,
            Some((count, last)) => {
                let age_days = (history::now_ms().saturating_sub(*last)) as f64 / 86_400_000.0;
                *count as f64 / (1.0 + age_days / 7.0)
            }
        }
    }
}

// ---------- sources ----------

pub fn settings_items(cfg: &Config) -> Vec<Item> {
    let has = |bin: &str| which(bin);
    let mut v: Vec<(String, String, String, String)> = Vec::new();
    let mut push = |name: &str, exec: &str, icon: &str, kw: &str| {
        v.push((name.into(), exec.into(), icon.into(), kw.into()))
    };
    if has("noctalia") {
        push("Noctalia settings", "noctalia msg settings-toggle", "preferences-system-symbolic", "preferences shell bar theme");
        push("Control center", "noctalia msg panel-toggle control-center", "preferences-system-symbolic", "wifi wi-fi network bluetooth volume audio brightness");
        push("Wallpaper", "noctalia msg panel-toggle wallpaper", "preferences-desktop-wallpaper-symbolic", "background");
        push("Session menu", "noctalia msg panel-toggle session", "system-shutdown-symbolic", "power off reboot restart logout shutdown suspend");
        push("Lock screen", "noctalia msg session lock", "system-lock-screen-symbolic", "lock");
    }
    if has("niri") {
        push("Turn off monitors", "niri msg action power-off-monitors", "video-display-symbolic", "screen display dpms");
        push("Keyboard shortcuts", "niri msg action show-hotkey-overlay", "input-keyboard-symbolic", "hotkeys keybinds");
    }
    for (bin, name, icon, kw) in [
        ("nm-connection-editor", "Network connections", "network-wired-symbolic", "wifi ethernet vpn"),
        ("blueman-manager", "Bluetooth", "bluetooth-symbolic", "bt headphones"),
        ("pavucontrol", "Sound", "audio-volume-high-symbolic", "audio volume output input mic"),
        ("nwg-displays", "Displays", "video-display-symbolic", "monitor resolution scale"),
        ("gnome-control-center", "System settings", "preferences-system-symbolic", "gnome"),
        ("systemsettings", "System settings", "preferences-system-symbolic", "kde plasma"),
    ] {
        if has(bin) {
            push(name, bin, icon, kw);
        }
    }
    for s in &cfg.settings {
        v.push((
            s.name.clone(),
            s.exec.clone(),
            s.icon.clone().unwrap_or_else(|| "emblem-system-symbolic".into()),
            s.keywords.clone().unwrap_or_default(),
        ));
    }
    let mut items: Vec<Item> = v.into_iter()
        .map(|(name, exec, icon, kw)| Item {
            kind: Kind::Setting,
            haystack: format!("{name} {kw}"),
            key: format!("setting:{name}"),
            title: name,
            subtitle: exec.clone(),
            icon,
            action: Action::Exec(exec),
            score: 0,
        })
        .collect();
    let cfg_path = crate::config::config_path();
    items.push(Item {
        kind: Kind::Setting,
        title: "Edit Flint config".into(),
        subtitle: tilde(&cfg_path),
        icon: "document-edit-symbolic".into(),
        action: Action::Open(cfg_path),
        key: "setting:Edit Flint config".into(),
        haystack: "Edit Flint config flint launcher preferences harness settings".into(),
        score: 0,
    });
    items
}

pub fn which(bin: &str) -> bool {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| d.join(bin).is_file()))
        .unwrap_or(false)
}

pub struct FileEntry {
    pub name: String,
    pub path: PathBuf,
}

/// Background indexer: walks the configured roots now and every 15 minutes.
pub fn spawn_file_indexer(cfg: FilesConfig) -> Arc<RwLock<Vec<FileEntry>>> {
    let index = Arc::new(RwLock::new(Vec::new()));
    let out = index.clone();
    std::thread::spawn(move || loop {
        let mut v = Vec::new();
        'roots: for root in &cfg.roots {
            let excl = cfg.exclude.clone();
            // hidden(true) already skips dot-dirs (.git, .cache, .venv), so
            // the exclude list only matters for the rest.
            let walker = ignore::WalkBuilder::new(expand(root))
                .hidden(true)
                .git_ignore(true)
                .max_depth(Some(cfg.max_depth))
                .filter_entry(move |e| {
                    let n = e.file_name().to_string_lossy();
                    !excl.iter().any(|x| x == n.as_ref())
                })
                .build();
            for e in walker.flatten() {
                if e.depth() == 0 {
                    continue;
                }
                v.push(FileEntry {
                    name: e.file_name().to_string_lossy().into_owned(),
                    path: e.into_path(),
                });
                if v.len() >= cfg.max_entries {
                    break 'roots;
                }
            }
        }
        *out.write().unwrap() = v;
        std::thread::sleep(std::time::Duration::from_secs(15 * 60));
    });
    index
}

// ---------- worker ----------

pub struct Searcher {
    /// Replaced when apps are installed or removed (see main.rs).
    pub apps: Arc<RwLock<Vec<Item>>>,
    pub settings: Vec<Item>,
    pub files: Arc<RwLock<Vec<FileEntry>>>,
    pub history: Arc<Mutex<Vec<Entry>>>,
    pub frecency: Arc<Mutex<Frecency>>,
    pub auto_promote: bool,
    /// The default agent folder; tasks elsewhere show their folder.
    pub workspace: PathBuf,
}

pub fn spawn_worker(
    s: Searcher,
    out: async_channel::Sender<(u64, Vec<Section>)>,
) -> mpsc::Sender<Request> {
    let (tx, rx) = mpsc::channel::<Request>();
    std::thread::spawn(move || {
        let mut matcher = Matcher::new(MConfig::DEFAULT);
        let mut path_matcher = Matcher::new(MConfig::DEFAULT.match_paths());
        while let Ok(mut req) = rx.recv() {
            // Only the newest query matters.
            while let Ok(r) = rx.try_recv() {
                req = r;
            }
            let res = s.search(&req, &mut matcher, &mut path_matcher);
            if out.send_blocking((req.seq, res)).is_err() {
                break;
            }
        }
    });
    tx
}

fn recent_item(e: &Entry, workspace: &Path) -> Item {
    let cwd = Path::new(&e.cwd);
    let status = e.status.clone().unwrap_or_default();
    let subtitle = if cwd == workspace || e.cwd.is_empty() {
        format!("{} · {status}", e.harness)
    } else {
        format!("{} · {} · {status}", e.harness, tilde(cwd))
    };
    Item {
        kind: Kind::Recent,
        title: e.prompt.lines().next().unwrap_or("").to_string(),
        subtitle,
        icon: "document-open-recent-symbolic".into(),
        action: Action::Recent(e.clone()),
        key: format!("recent:{}", e.id),
        haystack: e.prompt.clone(),
        score: 0,
    }
}

fn file_item(f: &FileEntry, score: u32) -> Item {
    let shown = tilde(f.path.parent().unwrap_or(Path::new("")));
    let is_dir = f.path.is_dir();
    Item {
        kind: Kind::File,
        title: f.name.clone(),
        subtitle: shown,
        icon: if is_dir { "folder-symbolic".into() } else { "text-x-generic-symbolic".into() },
        action: Action::Open(f.path.clone()),
        key: format!("file:{}", f.path.display()),
        haystack: f.name.clone(),
        score,
    }
}

impl Searcher {
    fn search(&self, req: &Request, m: &mut Matcher, pm: &mut Matcher) -> Vec<Section> {
        let q = req.query.trim();
        // A snapshot: the GTK thread takes this lock on Enter, so don't hold it
        // across plocate or a directory listing.
        let frec = self.frecency.lock().unwrap().clone();
        let history = self.history.lock().unwrap().clone();
        let scope = req.scope;
        let scoped = scope.is_some();

        // "site:github.com" opens the address in the default browser.
        if scope == Some(Kind::Site) {
            return match to_url(q) {
                Some(url) => vec![Section { kind: Kind::Site, items: vec![site_item(&url)] }],
                None => vec![],
            };
        }

        // An empty scoped search lists that kind.
        if q.is_empty() && scoped {
            let items: Vec<Item> = match scope {
                Some(Kind::App) => {
                    let mut apps = self.apps.read().unwrap().clone();
                    sort_by_frecency(&mut apps, &frec);
                    apps
                }
                Some(Kind::Setting) => self.settings.clone(),
                Some(Kind::Recent) => history.iter().map(|e| recent_item(e, &self.workspace)).collect(),
                _ => vec![],
            };
            return if items.is_empty() { vec![] } else { vec![Section { kind: scope.unwrap(), items }] };
        }

        if q.is_empty() {
            let mut apps = self.apps.read().unwrap().clone();
            sort_by_frecency(&mut apps, &frec);
            apps.truncate(6);
            let recents: Vec<Item> = history.iter().take(3).map(|e| recent_item(e, &self.workspace)).collect();
            let mut out = vec![Section { kind: Kind::App, items: apps }];
            if !recents.is_empty() {
                out.push(Section { kind: Kind::Recent, items: recents });
            }
            return out;
        }

        let ask = |text: &str| Item::ask(text, &req.harness_label);

        if scope == Some(Kind::Ask) {
            return vec![Section { kind: Kind::Ask, items: vec![ask(q)] }];
        }

        if let Some(rest) = q.strip_prefix('>') {
            return vec![Section { kind: Kind::Ask, items: vec![ask(rest.trim())] }];
        }

        // "~/proj: fix the tests" is a task for that folder, not a path search.
        if split_dir_prefix(q).is_some() {
            return vec![Section { kind: Kind::Ask, items: vec![ask(q)] }];
        }

        // Path mode: "/" or "~/" prefix lists that folder like shell completion,
        // falling back to plocate when nothing in the folder matches.
        if (q.starts_with('/') || q.starts_with("~/")) && matches!(scope, None | Some(Kind::File)) {
            let mut files = list_dir_prefix(q);
            if files.is_empty() {
                files = plocate(q);
            }
            let mut out = vec![];
            if !files.is_empty() {
                out.push(Section { kind: Kind::File, items: files });
            }
            if !scoped {
                out.push(Section { kind: Kind::Ask, items: vec![ask(q)] });
            }
            return out;
        }
        let want = |k: Kind| scope.is_none_or(|s| s == k);

        // Short queries are fuzzy; sentences need each word as a substring so
        // a prompt doesn't fuzzy-match random apps.
        let pat = if q.split_whitespace().count() >= 3 {
            Pattern::new(q, CaseMatching::Ignore, Normalization::Smart, AtomKind::Substring)
        } else {
            Pattern::parse(q, CaseMatching::Ignore, Normalization::Smart)
        };
        let ql = q.to_lowercase();
        let mut buf = Vec::new();
        let mut score_items = |items: &[Item], kind: Kind, m: &mut Matcher| -> Vec<Item> {
            let mut v: Vec<Item> = items
                .iter()
                .filter_map(|it| {
                    // Title matches beat keyword/description matches.
                    let hay = it.haystack.to_lowercase();
                    let s = if kind == Kind::Recent {
                        // Prompts are long sentences: only whole-word substrings count.
                        if !ql.split_whitespace().all(|w| hay.contains(w)) {
                            return None;
                        }
                        pat.score(Utf32Str::new(&it.haystack, &mut buf), m)?
                    } else {
                        match pat.score(Utf32Str::new(&it.title, &mut buf), m) {
                            // A title starting with the query ("cla" -> Claude) beats one
                            // matching mid-word.
                            Some(t) => t + 40 + title_prefix_bonus(&it.title, &ql),
                            None => {
                                let h = pat.score(Utf32Str::new(&it.haystack, &mut buf), m)?;
                                // An exact keyword hit ("wifi" -> Control center) ranks high,
                                // but below a title match ("cla" -> Qtractor's CLAP keyword).
                                if hay.contains(&ql) { h + 20 } else { h / 2 }
                            }
                        }
                    };
                    let boost = (frec.weight(&it.key) * 15.0).min(120.0) as u32;
                    let mut it = it.clone();
                    it.score = s + boost;
                    Some(it)
                })
                .collect();
            v.sort_by_key(|i| std::cmp::Reverse(i.score));
            drop_weak(&mut v);
            v.truncate(kind.cap_scoped(scoped));
            v
        };
        let apps = if want(Kind::App) { score_items(&self.apps.read().unwrap(), Kind::App, m) } else { vec![] };
        let settings = if want(Kind::Setting) { score_items(&self.settings, Kind::Setting, m) } else { vec![] };
        let recents = if want(Kind::Recent) {
            let all: Vec<Item> = history.iter().map(|e| recent_item(e, &self.workspace)).collect();
            score_items(&all, Kind::Recent, m)
        } else {
            vec![]
        };

        let mut files: Vec<Item> = if !want(Kind::File) { vec![] } else {
            let idx = self.files.read().unwrap();
            let mut scored: Vec<(u32, usize)> = idx
                .iter()
                .enumerate()
                .filter_map(|(i, f)| {
                    let s = pat.score(Utf32Str::new(&f.name, &mut buf), pm)?;
                    // Prefer shallow paths a little.
                    let depth = f.path.components().count() as u32;
                    Some((s.saturating_sub(depth), i))
                })
                .collect();
            scored.sort_by_key(|s| std::cmp::Reverse(s.0));
            scored.truncate(Kind::File.cap_scoped(scoped) * 3);
            scored
                .into_iter()
                .map(|(s, i)| {
                    let f = &idx[i];
                    let key = format!("file:{}", f.path.display());
                    let boost = (frec.weight(&key) * 15.0).min(120.0) as u32;
                    file_item(f, s + boost)
                })
                .collect()
        };
        files.sort_by_key(|i| std::cmp::Reverse(i.score));
        drop_weak(&mut files);
        files.truncate(Kind::File.cap_scoped(scoped));

        let mut sections: Vec<Section> = [
            (Kind::App, apps),
            (Kind::Setting, settings),
            (Kind::File, files),
        ]
        .into_iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(kind, items)| Section { kind, items })
        .collect();
        sections.sort_by(|a, b| {
            let top = |s: &Section| s.items.first().map(|i| i.score).unwrap_or(0);
            // Files are noisy: make them win only on clearly better matches.
            let bias = |s: &Section| if s.kind == Kind::File { 0 } else { 20 };
            (top(b) + bias(b)).cmp(&(top(a) + bias(a)))
        });
        // Past tasks always come last, however well they match.
        if !recents.is_empty() {
            sections.push(Section { kind: Kind::Recent, items: recents });
        }
        if scoped {
            return sections;
        }

        let words = q.split_whitespace().count();
        let strong_title = sections
            .iter()
            .flat_map(|s| s.items.iter())
            .any(|i| i.kind != Kind::File && i.title.to_lowercase().starts_with(&ql));
        let promote = self.auto_promote && words >= 4 && !strong_title;
        let ask_sec = Section { kind: Kind::Ask, items: vec![ask(q)] };
        if promote || sections.is_empty() {
            sections.insert(0, ask_sec);
        } else {
            sections.push(ask_sec);
        }
        sections
    }
}

/// Most used first, then by name.
/// Extra score when the title starts with the query (30) or one of its words
/// does (15).
fn title_prefix_bonus(title: &str, ql: &str) -> u32 {
    let t = title.to_lowercase();
    if t.starts_with(ql) {
        30
    } else if t.split(|c: char| !c.is_alphanumeric()).any(|w| w.starts_with(ql)) {
        15
    } else {
        0
    }
}

/// A typed web address as a URL: "github.com/x" -> "https://github.com/x".
/// None for an empty query or one with spaces (not an address).
pub fn to_url(q: &str) -> Option<String> {
    let q = q.trim();
    if q.is_empty() || q.contains(char::is_whitespace) {
        return None;
    }
    if q.contains("://") {
        Some(q.to_string())
    } else {
        Some(format!("https://{q}"))
    }
}

fn site_item(url: &str) -> Item {
    let shown = url.strip_prefix("https://").unwrap_or(url);
    Item {
        kind: Kind::Site,
        title: format!("Open {}", shown.trim_end_matches('/')),
        subtitle: url.to_string(),
        icon: "web-browser-symbolic".into(),
        action: Action::Url(url.to_string()),
        key: format!("site:{shown}"),
        haystack: url.to_string(),
        score: 0,
    }
}

fn sort_by_frecency(apps: &mut [Item], frec: &Frecency) {
    apps.sort_by(|a, b| {
        frec.weight(&b.key)
            .partial_cmp(&frec.weight(&a.key))
            .unwrap()
            .then(a.title.to_lowercase().cmp(&b.title.to_lowercase()))
    });
}

/// Drop fuzzy matches far weaker than the best one in their group
/// ("wifi" shouldn't list windowFilter.ts next to wifi_status.jpg).
fn drop_weak(v: &mut Vec<Item>) {
    if let Some(top) = v.first().map(|i| i.score) {
        v.retain(|i| i.score * 2 >= top);
    }
}

/// Split "~/proj: fix the tests" into ("~/proj", "fix the tests"). The path
/// ends at the first ':' followed by whitespace, so paths may contain spaces.
pub fn parse_dir_prefix(q: &str) -> Option<(&str, &str)> {
    let q = q.trim_start();
    if !(q.starts_with('/') || q.starts_with('~')) {
        return None;
    }
    let (i, _) = q
        .char_indices()
        .find(|&(i, c)| c == ':' && q[i + 1..].chars().next().is_none_or(char::is_whitespace))?;
    let path = match q[..i].trim_end_matches('/') {
        "" => "/",
        p => p,
    };
    let rest = q[i + 1..].trim();
    (!rest.is_empty()).then_some((path, rest))
}

/// `parse_dir_prefix`, but only when the path is an existing directory.
pub fn split_dir_prefix(q: &str) -> Option<(PathBuf, String)> {
    let (path, rest) = parse_dir_prefix(q)?;
    let dir = expand(path);
    dir.is_dir().then(|| (dir, rest.to_string()))
}

fn list_dir_prefix(q: &str) -> Vec<Item> {
    let full = expand(q);
    let (dir, prefix) = if q.ends_with('/') {
        (full.clone(), String::new())
    } else {
        (
            full.parent().map(Path::to_path_buf).unwrap_or_default(),
            full.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default(),
        )
    };
    let Ok(rd) = std::fs::read_dir(&dir) else { return vec![] };
    let mut v: Vec<(bool, String, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') && !prefix.starts_with('.') {
                return None;
            }
            if !name.to_lowercase().starts_with(&prefix) {
                return None;
            }
            let path = e.path();
            Some((!path.is_dir(), name.to_lowercase(), path))
        })
        .collect();
    v.sort();
    v.into_iter()
        .take(40)
        .map(|(_, _, path)| {
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            file_item(&FileEntry { name, path }, 0)
        })
        .collect()
}

fn plocate(q: &str) -> Vec<Item> {
    let needle = expand(q).display().to_string();
    std::process::Command::new("plocate")
        .args(["-i", "-l", "40", "--", &needle])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).lines().map(String::from).collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .map(|p| {
            let path = PathBuf::from(&p);
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or(p.clone());
            file_item(&FileEntry { name, path }, 0)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_prefix_bonus_prefers_starts() {
        assert_eq!(title_prefix_bonus("Claude", "cla"), 30);
        assert_eq!(title_prefix_bonus("Visual Studio Code", "stu"), 15);
        assert_eq!(title_prefix_bonus("Qtractor", "cla"), 0);
    }

    #[test]
    fn site_urls() {
        assert_eq!(to_url("github.com").as_deref(), Some("https://github.com"));
        assert_eq!(to_url(" github.com/rhgrieve/flint ").as_deref(), Some("https://github.com/rhgrieve/flint"));
        assert_eq!(to_url("http://localhost:8080").as_deref(), Some("http://localhost:8080"));
        assert_eq!(to_url(""), None);
        assert_eq!(to_url("two words"), None);
    }

    #[test]
    fn dir_prefix() {
        assert_eq!(parse_dir_prefix("~/Workspace/foo: fix it"), Some(("~/Workspace/foo", "fix it")));
        assert_eq!(parse_dir_prefix("  /abs/path/:  run tests "), Some(("/abs/path", "run tests")));
        assert_eq!(parse_dir_prefix("~/My Stuff: hi"), Some(("~/My Stuff", "hi")));
        assert_eq!(parse_dir_prefix("/: list"), Some(("/", "list")));
        assert_eq!(parse_dir_prefix("~: tidy home"), Some(("~", "tidy home")));
        // A colon inside the path (no space after) is part of it.
        assert_eq!(parse_dir_prefix("/a:b/c: go"), Some(("/a:b/c", "go")));
        // Nothing to ask yet, or not a path.
        assert_eq!(parse_dir_prefix("~/foo: "), None);
        assert_eq!(parse_dir_prefix("~/foo"), None);
        assert_eq!(parse_dir_prefix("note: buy milk"), None);
        assert_eq!(parse_dir_prefix("fix ~/foo: now"), None);
    }

    #[test]
    fn split_needs_existing_dir() {
        let tmp = std::env::temp_dir();
        let q = format!("{}: hello", tmp.display());
        assert_eq!(split_dir_prefix(&q), Some((tmp.clone(), "hello".to_string())));
        assert_eq!(split_dir_prefix("/definitely/not/here/xyz: hello"), None);
    }
}
