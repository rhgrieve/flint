mod agent;
mod card;
mod config;
mod history;
mod hud;
mod ipc;
mod launcher;
mod md;
mod menu;
mod search;
mod sys;
mod theme;

use config::Config;
use gtk::prelude::*;
use gtk::{gdk, gio, glib};
use launcher::{Cmd, Launcher, Mode};
use search::{Action, Frecency, Item, Kind, Searcher};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use sys::{clipboard, open_path, open_with, spawn_detached, terminal_here};

const USAGE: &str = "usage: flint [daemon | toggle | show [query] | hide | focus-hud | ask [--harness NAME] <prompt>]";

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None | Some("daemon") => run_daemon(),
        Some("show") if args.len() > 1 => ipc::send(&["show".into(), args[1..].join(" ")]),
        Some(c @ ("toggle" | "show" | "hide" | "focus-hud")) => ipc::send(&[c.to_string()]),
        Some("ask") => {
            // flint ask [--harness NAME] <prompt>
            let (harness, rest) = match args.get(1).map(String::as_str) {
                Some("--harness" | "-H") => (args.get(2).cloned().unwrap_or_else(|| usage()), args.get(3..).unwrap_or_default()),
                _ => (String::new(), &args[1..]),
            };
            let prompt = rest.join(" ");
            if prompt.trim().is_empty() {
                usage();
            }
            ipc::send(&["ask".into(), prompt, harness])
        }
        _ => usage(),
    }
}

fn usage() -> ! {
    eprintln!("{USAGE}");
    std::process::exit(2)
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
                    hay.push_str(k);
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
                icon: sys::app_icon(&a),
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
    history::mark_daemon_start();
    // Agent stderr logs pile up one per run; keep the newest.
    std::thread::spawn(|| sys::prune_dir(&config::state_dir().join("logs"), 200));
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
    let apps = Arc::new(std::sync::RwLock::new(load_apps()));
    // Pick up apps installed or removed while the daemon runs. GIO only
    // reports changes after the app list has been read once, as above.
    let monitor = gio::AppInfoMonitor::get();
    {
        let apps = apps.clone();
        monitor.connect_changed(move |_| *apps.write().unwrap() = load_apps());
    }
    // The monitor stops reporting once dropped.
    std::mem::forget(monitor);
    let search_tx = search::spawn_worker(
        Searcher {
            apps: apps.clone(),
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
    // A broken config falls back to defaults; say why instead of failing silently.
    if let Some(err) = &cfg_error {
        hud.error_card("Flint config", "config", &format!("Couldn't read config.toml, using defaults: {err}"), false);
    }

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
            // Ask and recent-task keys never repeat, so they'd only grow the file.
            if !matches!(item.kind, Kind::Ask | Kind::Recent) {
                frecency.lock().unwrap().record(&item.key);
            }
            // Ctrl+Enter on a task with nothing to resume: say so rather than
            // quietly re-running it.
            if let (Action::Recent(e), Mode::Alt) = (&item.action, mode) {
                if h.resume_entry(e) {
                    l.hide();
                } else if e.session.is_none() {
                    l.flash("No session to resume");
                } else {
                    l.flash("This harness can't resume in a terminal");
                }
                return;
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
        (Action::Open(p), Mode::Alt) => open_path(&sys::dir_of(p), terminal),
        (Action::Open(p), Mode::Primary) => open_path(p, terminal),
        (Action::Exec(cmd), Mode::Copy) => clipboard().set_text(cmd),
        (Action::Exec(cmd), _) => spawn_detached(&["sh".into(), "-c".into(), cmd.clone()]),
        (Action::Ask(p), Mode::Copy) => clipboard().set_text(p),
        (Action::Ask(p), _) => hud.start(p.clone(), harness),
        (Action::Url(u), Mode::Copy) => clipboard().set_text(u),
        (Action::Url(u), _) => sys::open_url(u),
        (Action::Recent(e), Mode::Copy) => clipboard().set_text(&e.prompt),
        // Enter re-runs a past task in the folder it ran in. (Ctrl+Enter
        // resumes it; set_on_activate handles that before getting here.)
        (Action::Recent(e), _) => hud.start_in(e.prompt.clone(), &e.harness, Some(e.cwd.clone().into())),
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
        Cmd::OpenTerminal(dir) => spawn_detached(&terminal_here(terminal, &dir)),
        Cmd::Copy(text) => clipboard().set_text(&text),
    }
}
