//! The launcher's Ctrl+K action menu: what it lists for each kind of result.

use crate::launcher::{Cmd, Mode};
use crate::search::{tilde, Action, Item};
use crate::sys;
use gtk::gio;
use gtk::prelude::*;
use std::path::{Path, PathBuf};

/// What a menu entry does.
#[derive(Clone, Debug)]
pub enum MenuCmd {
    /// Same as Enter / Ctrl+Enter / Ctrl+Y on the item.
    Activate(Mode),
    /// Second-level list of apps for this path.
    OpenWithMenu(PathBuf),
    /// Put text in the query and send it to the agent on Enter.
    Prefill(String),
    /// Handed to the daemon.
    Run(Cmd),
}

#[derive(Clone)]
pub struct MenuEntry {
    pub label: String,
    pub icon: String,
    pub hint: &'static str,
    pub cmd: MenuCmd,
}

pub struct Menu {
    pub item: Item,
    pub title: String,
    /// Every action, and the ones matching what you've typed.
    all: Vec<MenuEntry>,
    pub entries: Vec<MenuEntry>,
    pub filter: String,
    pub sel: usize,
    /// Where Esc goes back to ("Open with…" is a second level).
    pub parent: Option<Box<Menu>>,
}

impl Menu {
    pub fn new(item: Item, title: String, entries: Vec<MenuEntry>, parent: Option<Box<Menu>>) -> Self {
        Menu { item, title, all: entries.clone(), entries, filter: String::new(), sel: 0, parent }
    }

    /// Keep the actions whose label contains every typed word.
    pub fn refilter(&mut self) {
        let f = self.filter.to_lowercase();
        self.entries = self
            .all
            .iter()
            .filter(|e| f.split_whitespace().all(|w| e.label.to_lowercase().contains(w)))
            .cloned()
            .collect();
        self.sel = 0;
    }

    /// The header line: the title, plus the filter while you type one.
    pub fn header(&self) -> String {
        if self.filter.is_empty() {
            self.title.clone()
        } else {
            format!("{} · \u{201c}{}\u{201d}", self.title, self.filter)
        }
    }
}

fn e(label: &str, icon: &str, hint: &'static str, cmd: MenuCmd) -> MenuEntry {
    MenuEntry { label: label.into(), icon: icon.into(), hint, cmd }
}

/// The actions for a result. `harness_label` names the current agent.
pub fn menu_entries(it: &Item, harness_label: &str) -> Vec<MenuEntry> {
    use MenuCmd::{Activate, OpenWithMenu, Prefill, Run};
    match &it.action {
        Action::Open(p) => {
            let dir = sys::dir_of(p);
            let parent = p.parent().map(Path::to_path_buf).unwrap_or_default();
            let mut v = vec![
                e("Open", "document-open-symbolic", "↵", Activate(Mode::Primary)),
                e("Open with…", "view-more-symbolic", "", OpenWithMenu(p.clone())),
                e("Open containing folder", "folder-open-symbolic", if p.is_dir() { "" } else { "ctrl+↵" }, Run(Cmd::Open(parent))),
                e("Copy path", "edit-copy-symbolic", "ctrl+y", Activate(Mode::Copy)),
                e("Open in terminal", "utilities-terminal-symbolic", "", Run(Cmd::OpenTerminal(dir.clone()))),
            ];
            if p.is_dir() {
                // Runs inside the folder.
                v.push(e("Ask agent in this folder", "starred-symbolic", "", Prefill(format!("{}: ", tilde(p)))));
            } else {
                // Runs next to the file, which the prompt names.
                let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                v.push(e("Ask agent about this", "starred-symbolic", "", Prefill(format!("{}: {name} ", tilde(&dir)))));
                v.push(e("Run agent in this folder", "folder-symbolic", "", Prefill(format!("{}: ", tilde(&dir)))));
            }
            v
        }
        Action::App(id) => {
            let mut v = vec![
                e("Open", "system-run-symbolic", "↵", Activate(Mode::Primary)),
                e("Copy name", "edit-copy-symbolic", "", Run(Cmd::Copy(it.title.clone()))),
            ];
            let cmdline = gio_unix::DesktopAppInfo::new(id).and_then(|a| a.commandline());
            if let Some(c) = cmdline {
                v.push(e("Copy command", "edit-copy-symbolic", "", Run(Cmd::Copy(c.to_string_lossy().into_owned()))));
            }
            v
        }
        Action::Exec(_) => vec![
            e("Run", "system-run-symbolic", "↵", Activate(Mode::Primary)),
            e("Copy command", "edit-copy-symbolic", "ctrl+y", Activate(Mode::Copy)),
        ],
        Action::Url(_) => vec![
            e("Open in browser", "web-browser-symbolic", "↵", Activate(Mode::Primary)),
            e("Copy address", "edit-copy-symbolic", "ctrl+y", Activate(Mode::Copy)),
        ],
        Action::Ask(_) => vec![
            e(&format!("Ask {harness_label}"), "starred-symbolic", "↵", Activate(Mode::Primary)),
            e("Copy prompt", "edit-copy-symbolic", "ctrl+y", Activate(Mode::Copy)),
        ],
        Action::Recent(r) => {
            let mut v = vec![];
            if r.session.is_some() {
                v.push(e("Resume in terminal", "utilities-terminal-symbolic", "ctrl+↵", Activate(Mode::Alt)));
            }
            v.push(e("Re-run", "view-refresh-symbolic", "↵", Activate(Mode::Primary)));
            v.push(e("Copy prompt", "edit-copy-symbolic", "ctrl+y", Activate(Mode::Copy)));
            v.push(e("Open task folder", "folder-open-symbolic", "", Run(Cmd::Open(r.cwd.clone().into()))));
            v
        }
    }
}

/// Apps that can open `p`, the default first.
pub fn open_with_entries(p: &Path) -> Vec<MenuEntry> {
    let ctype = sys::content_type(p);
    let default = gio::AppInfo::default_for_type(&ctype, false).and_then(|a| a.id());
    let mut v: Vec<MenuEntry> = gio::AppInfo::all_for_type(&ctype)
        .into_iter()
        .filter_map(|a| {
            let id = a.id()?;
            Some(MenuEntry {
                label: a.display_name().to_string(),
                icon: sys::app_icon(&a),
                hint: if Some(&id) == default.as_ref() { "default" } else { "" },
                cmd: MenuCmd::Run(Cmd::OpenWith(id.to_string(), p.to_path_buf())),
            })
        })
        .collect();
    v.sort_by_key(|e| (e.hint != "default", e.label.to_lowercase()));
    v.dedup_by(|a, b| a.label == b.label);
    v
}
