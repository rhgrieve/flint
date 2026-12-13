mod agent;
mod config;
mod history;
mod hud;
mod ipc;
mod launcher;
mod md;
mod search;
mod theme;

use config::Config;
use gtk::prelude::*;
use gtk::{gdk, gio, glib};
use launcher::{Cmd, Launcher, Mode};
use search::{Action, Frecency, Item, Kind, Searcher};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

const USAGE: &str = "usage: flint [daemon | toggle | show [query] | hide | focus-hud | ask [--harness NAME] <prompt>]";

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None | Some("daemon") => run_daemon(),
        Some("show") if args.len() > 1 => ipc::send(&["show".into(), args[1..].join(" ")]),
        Some(c @ ("toggle" | "show" | "hide" | "focus-hud")) => ipc::send(&[c.to_string()]),
        Some("ask") if args.len() > 1 => {
            // flint ask [--harness NAME] <prompt>
            let (harness, rest) = match args.get(1).map(String::as_str) {
                Some("--harness" | "-H") if args.len() > 3 => (args[2].clone(), &args[3..]),
                _ => (String::new(), &args[1..]),
            };
            ipc::send(&["ask".into(), rest.join(" "), harness])
        }
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(2)
        }
    }
}

fn load_apps() -> Vec<Item> {
    gio::AppInfo::all()
        .into_iter()
        .filter(|a| a.should_show())
        .filter_map(|a| {
            let id = a.id()?.to_string();
            let name = a.display_name().to_string();
            let mut hay = name.clone();
            if let Some(d) = a.downcast_ref::<gio_unix::DesktopAppInfo>() {
                for k in d.keywords().iter() {
                    hay.push(' ');
                    hay.push_str(&k);
                }
                if let Some(g) = d.generic_name() {
                    hay.push(' ');
                    hay.push_str(&g);
                }
            }
            hay.push(' ');
            if let Some(x) = a.executable() { hay.push_str(&x.display().to_string()); }
            Some(Item {
                kind: Kind::App,
                subtitle: a.description().map(|s| s.to_string()).unwrap_or_default(),
                icon: a
                    .icon()
                    .and_then(|i| IconExt::to_string(&i))
                    .map(|s| format!("gicon:{s}"))
                    .unwrap_or_else(|| "application-x-executable".into()),
                action: Action::App(id.clone()),
                key: format!("app:{id}"),
                haystack: hay,
                title: name,
                score: 0,
            })
        })
        .collect()
}

fn run_daemon() -> anyhow::Result<()> {
    let (ipc_tx, ipc_rx) = async_channel::unbounded::<Vec<String>>();
    ipc::listen(ipc_tx)?;

    let app = gtk::Application::builder()
        .application_id("dev.flint.Launcher")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    let ipc_rx = Rc::new(std::cell::RefCell::new(Some(ipc_rx)));
    app.connect_activate(move |app| {
        let Some(rx) = ipc_rx.borrow_mut().take() else { return };
        build(app, rx);
    });
    // Stop running agents when the daemon is asked to quit (niri reload,
    // logout, pkill). If it's killed outright, PDEATHSIG covers the agents.
    for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        let app = app.clone();
        glib_unix::unix_signal_add_local(sig, move || {
            agent::kill_all();
            app.quit();
            glib::ControlFlow::Break
        });
    }
    let _hold = app.hold();
    app.run_with_args::<&str>(&[]);
    Ok(())
}

fn build(app: &gtk::Application, ipc_rx: async_channel::Receiver<Vec<String>>) {
    let (cfg, cfg_error) = Config::load();
    // TODO: show in HUD (load() already printed it to stderr).
    let _ = cfg_error;

    let display = gdk::Display::default().expect("display");
    let css = gtk::CssProvider::new();
    css.load_from_string(include_str!("style.css"));
    gtk::style_context_add_provider_for_display(&display, &css, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
    if cfg.ui.theme != config::Theme::Default {
        theme::install(&display);
    }

    let frecency = Arc::new(Mutex::new(Frecency::load()));
    let history = Arc::new(Mutex::new(history::load()));
    let (res_tx, res_rx) = async_channel::unbounded();
    let search_tx = search::spawn_worker(
        Searcher {
            apps: load_apps(),
            settings: search::settings_items(&cfg),
            files: search::spawn_file_indexer(cfg.files.clone()),
            history: history.clone(),
            frecency: frecency.clone(),
            auto_promote: cfg.agent.auto_promote,
            workspace: cfg.agent_cwd(),
        },
        res_tx,
    );

    let harnesses: Vec<(String, String)> = cfg
        .harness_order()
        .into_iter()
        .map(|n| {
            let label = cfg.harness[&n].label().to_string();
            (n, label)
        })
        .collect();
    let launcher = Launcher::new(app, cfg.ui.launcher_margin_top, harnesses, search_tx);
    let hud = hud::Hud::new(app, cfg.clone());

    {
        let history = history.clone();
        hud.set_on_history(move || *history.lock().unwrap() = history::load());
    }
    {
        let l = Rc::downgrade(&launcher);
        hud.set_inline_host(launcher.inline_host(), move || {
            if let Some(l) = l.upgrade() {
                l.show_results();
            }
        });
        let h = Rc::downgrade(&hud);
        launcher.set_on_inline_key(move |k, s| match h.upgrade() {
            Some(h) => h.inline_key(k, s),
            None => glib::Propagation::Proceed,
        });
        let h = Rc::downgrade(&hud);
        launcher.set_on_hide(move || {
            if let Some(h) = h.upgrade() {
                h.release_inline();
            }
        });
    }

    {
        let l = Rc::downgrade(&launcher);
        let h = Rc::downgrade(&hud);
        let frecency = frecency.clone();
        let terminal = cfg.terminal.clone();
        let inline = cfg.agent.display == config::Display::Inline;
        launcher.set_on_activate(move |item, mode, harness| {
            let (Some(l), Some(h)) = (l.upgrade(), h.upgrade()) else { return };
            if item.kind != Kind::Ask {
                frecency.lock().unwrap().record(&item.key);
            }
            // display = "inline": the answer shows under the input instead.
            if let (true, Action::Ask(p), Mode::Primary) = (inline, &item.action, mode) {
                l.show_inline();
                h.start_inline(p.clone(), &harness);
                return;
            }
            l.hide();
            activate(&item, mode, &harness, &h, &terminal);
        });
    }
    {
        let l = Rc::downgrade(&launcher);
        let terminal = cfg.terminal.clone();
        launcher.set_on_command(move |cmd| {
            if let Some(l) = l.upgrade() {
                l.hide();
            }
            run_command(cmd, &terminal);
        });
    }

    let l = Rc::downgrade(&launcher);
    glib::spawn_future_local(async move {
        while let Ok((seq, secs)) = res_rx.recv().await {
            if let Some(l) = l.upgrade() {
                l.set_results(seq, secs);
            }
        }
    });

    let (l, h) = (launcher.clone(), hud.clone());
    glib::spawn_future_local(async move {
        while let Ok(args) = ipc_rx.recv().await {
            match args.first().map(String::as_str) {
                Some("toggle") if l.is_visible() => l.hide(),
                Some("toggle") | Some("show") => l.show(args.get(1).map(String::as_str)),
                Some("hide") => l.hide(),
                Some("focus-hud") => h.focus(),
                Some("ask") => {
                    if let Some(p) = args.get(1) {
                        let harness = args.get(2).filter(|s| !s.is_empty()).cloned().unwrap_or_else(|| l.harness());
                        h.start(p.clone(), &harness);
                    }
                }
                _ => {}
            }
        }
    });
}

fn clipboard() -> gdk::Clipboard {
    gdk::Display::default().unwrap().clipboard()
}

fn activate(item: &Item, mode: Mode, harness: &str, hud: &Rc<hud::Hud>, terminal: &[String]) {
    match (&item.action, mode) {
        (Action::App(id), Mode::Copy) => clipboard().set_text(id),
        (Action::App(id), _) => {
            if let Some(info) = gio_unix::DesktopAppInfo::new(id) {
                let ctx = gdk::Display::default().unwrap().app_launch_context();
                if let Err(e) = info.launch(&[], Some(&ctx)) {
                    eprintln!("flint: launch {id}: {e}");
                }
            }
        }
        (Action::Open(p), Mode::Copy) => clipboard().set_text(&p.display().to_string()),
        (Action::Open(p), Mode::Alt) => {
            let dir = if p.is_dir() { p.clone() } else { p.parent().map(|x| x.to_path_buf()).unwrap_or_default() };
            open_path(&dir, terminal);
        }
        (Action::Open(p), Mode::Primary) => open_path(p, terminal),
        (Action::Exec(cmd), Mode::Copy) => clipboard().set_text(cmd),
        (Action::Exec(cmd), _) => hud::spawn_detached(&["sh".into(), "-c".into(), cmd.clone()]),
        (Action::Ask(p), Mode::Copy) => clipboard().set_text(p),
        (Action::Ask(p), _) => hud.start(p.clone(), harness),
        (Action::Recent(e), Mode::Copy) => clipboard().set_text(&e.prompt),
        // Ctrl+Enter on a past task resumes it in a terminal; Enter re-runs it
        // in the folder it ran in.
        (Action::Recent(e), Mode::Alt | Mode::Primary) => {
            if mode == Mode::Primary || !hud.resume_entry(e) {
                hud.start_in(e.prompt.clone(), &e.harness, Some(e.cwd.clone().into()));
            }
        }
    }
}

/// The non-item actions from the Ctrl+K menu.
fn run_command(cmd: Cmd, terminal: &[String]) {
    match cmd {
        Cmd::Open(p) => open_path(&p, terminal),
        Cmd::OpenWith(id, p) => match gio_unix::DesktopAppInfo::new(&id) {
            Some(app) if open_with(app.upcast_ref(), &p, terminal) => {}
            _ => eprintln!("flint: open {} with {id} failed", p.display()),
        },
        Cmd::OpenTerminal(dir) => hud::spawn_detached(&terminal_here(terminal, &dir)),
        Cmd::Copy(text) => clipboard().set_text(&text),
        // Handled inside the launcher.
        Cmd::Activate(_) | Cmd::OpenWithMenu(_) | Cmd::Prefill(_) => {}
    }
}

/// The configured terminal opened on `dir` with its default shell. The config
/// ends in "-e" (a command follows when resuming), which must go here.
fn terminal_here(terminal: &[String], dir: &std::path::Path) -> Vec<String> {
    let cwd = dir.display().to_string();
    let mut argv: Vec<String> = terminal.iter().map(|a| a.replace("{cwd}", &cwd)).collect();
    if argv.len() > 1 && matches!(argv.last().map(String::as_str), Some("-e" | "-x" | "--" | "--command" | "--execute")) {
        argv.pop();
    }
    argv
}

pub fn content_type(p: &std::path::Path) -> String {
    if p.is_dir() {
        "inode/directory".to_string()
    } else {
        gio::content_type_guess(Some(p), None::<&[u8]>).0.to_string()
    }
}

/// Open a file or folder with its default app. xdg-open on a bare compositor
/// runs terminal apps (micro, nvim, ...) with no terminal, so they exit at
/// once; Flint starts those inside the configured terminal instead.
fn open_path(p: &std::path::Path, terminal: &[String]) {
    if let Some(app) = gio::AppInfo::default_for_type(&content_type(p), false) {
        if open_with(&app, p, terminal) {
            return;
        }
    }
    hud::spawn_detached(&["xdg-open".into(), p.display().to_string()]);
}

/// Launch `app` on `p`, inside the terminal if it's a terminal app.
fn open_with(app: &gio::AppInfo, p: &std::path::Path, terminal: &[String]) -> bool {
    let wants_terminal = app
        .downcast_ref::<gio_unix::DesktopAppInfo>()
        .map(|d| d.boolean("Terminal"))
        .unwrap_or(false);
    if wants_terminal {
        if let Some(cmdline) = app.commandline() {
            let cwd = if p.is_dir() { p.to_path_buf() } else { p.parent().map(|x| x.to_path_buf()).unwrap_or_default() };
            let cwd = cwd.display().to_string();
            let mut argv: Vec<String> = terminal.iter().map(|a| a.replace("{cwd}", &cwd)).collect();
            argv.extend(
                cmdline
                    .to_string_lossy()
                    .split_whitespace()
                    .filter(|t| !t.starts_with('%'))
                    .map(String::from),
            );
            argv.push(p.display().to_string());
            hud::spawn_detached(&argv);
            return true;
        }
    }
    let ctx = gdk::Display::default().unwrap().app_launch_context();
    app.launch(&[gio::File::for_path(p)], Some(&ctx)).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_here_drops_exec_flag() {
        let dir = std::path::Path::new("/tmp/x y");
        let t = |v: &[&str]| terminal_here(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>(), dir);
        assert_eq!(t(&["ghostty", "--working-directory={cwd}", "-e"]), ["ghostty", "--working-directory=/tmp/x y"]);
        assert_eq!(t(&["foot", "-D", "{cwd}"]), ["foot", "-D", "/tmp/x y"]);
        assert_eq!(t(&["kitty", "--directory", "{cwd}", "--"]), ["kitty", "--directory", "/tmp/x y"]);
    }
}
