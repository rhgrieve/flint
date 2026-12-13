//! The floating top-right window that shows running agent tasks.

use crate::agent::{self, Cmd, Event, PermOption};
use crate::config::Config;
use crate::history::{self, Entry};
use gtk::prelude::*;
use gtk::{gdk, glib};
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use serde_json::Value;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Instant;

#[derive(Clone, Copy, PartialEq, Debug)]
enum State {
    Running,
    NeedsYou,
    Done,
    Failed,
    /// Cancelled by you (Ctrl+C); the session can still take follow-ups.
    Stopped,
}

struct Pending {
    req: Value,
    options: Vec<PermOption>,
    widget: gtk::Box,
}

struct Card {
    root: gtk::Box,
    dot: gtk::Box,
    meta: gtk::Label,
    log: gtk::Box,
    scroller: gtk::ScrolledWindow,
    reply: gtk::Entry,
    state: Cell<State>,
    /// Shown inside the launcher rather than in the HUD window.
    inline: Cell<bool>,
    /// Harness label shown in the meta line.
    label: String,
    /// When the current turn started, and how long it took once it ended.
    started: Cell<Instant>,
    took: Cell<u64>,
    /// Ticks the meta line once a second while Running or NeedsYou.
    ticker: RefCell<Option<glib::SourceId>>,
    /// Pending auto-dismissal after the card turns Done.
    dismiss_timer: RefCell<Option<glib::SourceId>>,
    hovered: Cell<bool>,
    text: RefCell<Option<(gtk::Label, String)>>,
    tools: RefCell<HashMap<String, gtk::Label>>,
    perms: RefCell<Vec<Pending>>,
    cmd: agent::Cmds,
    entry: RefCell<Entry>,
    title: String,
    expanded: Cell<bool>,
    /// Set once the user toggles size by hand, so auto-expand leaves it alone.
    manual_size: Cell<bool>,
    expand_btn: gtk::Button,
}

pub struct Hud {
    window: gtk::Window,
    stack: gtk::Box,
    cards: RefCell<Vec<Rc<Card>>>,
    cfg: Config,
    focused: Cell<bool>,
    /// (width, max output height) for normal and expanded cards.
    sizes: [(i32, i32); 2],
    relayout_pending: Cell<bool>,
    /// Called when the run history changes (so the launcher can show it).
    on_history: RefCell<Option<Box<dyn Fn()>>>,
    /// The launcher's inline area, and what to call when it empties.
    inline_host: RefCell<Option<gtk::Box>>,
    on_inline_empty: RefCell<Option<Box<dyn Fn()>>>,
}

fn notify(cfg: &Config, title: &str, body: &str) {
    if !cfg.agent.notify {
        return;
    }
    let (t, b) = (title.to_string(), body.to_string());
    std::thread::spawn(move || {
        let _ = std::process::Command::new("notify-send")
            .args(["-a", "Flint", "-i", "starred-symbolic", &t, &b])
            .status();
    });
}

pub fn spawn_detached(argv: &[String]) {
    if argv.is_empty() {
        return;
    }
    let argv = argv.to_vec();
    std::thread::spawn(move || {
        let _ = std::process::Command::new("setsid")
            .arg("-f")
            .args(&argv)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    });
}

impl Hud {
    pub fn new(app: &gtk::Application, cfg: Config) -> Rc<Self> {
        let window = gtk::Window::builder().application(app).css_classes(["flint"]).build();
        window.init_layer_shell();
        window.set_namespace(Some("flint-hud"));
        window.set_layer(Layer::Overlay);
        window.set_keyboard_mode(KeyboardMode::OnDemand);
        window.set_anchor(Edge::Top, true);
        window.set_anchor(Edge::Right, true);
        window.set_margin(Edge::Top, cfg.ui.hud_margin_top);
        window.set_margin(Edge::Right, cfg.ui.hud_margin_right);

        let stack = gtk::Box::new(gtk::Orientation::Vertical, 10);
        window.set_child(Some(&stack));

        let screen_h = gdk::Display::default()
            .and_then(|d| d.monitors().item(0))
            .and_downcast::<gdk::Monitor>()
            .map(|m| m.geometry().height())
            .unwrap_or(1080);
        let (normal_h, wide_h) = if cfg.ui.hud_max_height > 0 {
            (cfg.ui.hud_max_height, cfg.ui.hud_max_height.max(screen_h * 8 / 10))
        } else {
            (screen_h * 45 / 100, screen_h * 80 / 100 - cfg.ui.hud_margin_top)
        };
        let sizes = [(cfg.ui.hud_width, normal_h), (cfg.ui.hud_expanded_width, wide_h)];

        let this = Rc::new(Self {
            window,
            stack,
            cards: RefCell::new(vec![]),
            cfg,
            focused: Cell::new(false),
            sizes,
            relayout_pending: Cell::new(false),
            on_history: RefCell::new(None),
            inline_host: RefCell::new(None),
            on_inline_empty: RefCell::new(None),
        });

        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let w = Rc::downgrade(&this);
        keys.connect_key_pressed(move |_, key, _, state| {
            let Some(t) = w.upgrade() else { return glib::Propagation::Proceed };
            t.on_key(key, state)
        });
        this.window.add_controller(keys);
        this
    }

    pub fn set_on_history(&self, f: impl Fn() + 'static) {
        *self.on_history.borrow_mut() = Some(Box::new(f));
    }

    fn history_changed(&self) {
        if let Some(f) = self.on_history.borrow().as_ref() {
            f();
        }
    }

    pub fn start(self: &Rc<Self>, prompt: String, harness: &str) {
        self.start_in(prompt, harness, None);
    }

    /// Start a task in `cwd` (falls back to the agent workspace). A
    /// "~/proj: ..." prefix on the prompt wins over both.
    pub fn start_in(self: &Rc<Self>, prompt: String, harness: &str, cwd: Option<std::path::PathBuf>) {
        self.launch(prompt, harness, cwd, false);
    }

    /// Start a task in the launcher's inline area (display = "inline").
    pub fn start_inline(self: &Rc<Self>, prompt: String, harness: &str) {
        self.launch(prompt, harness, None, true);
    }

    pub fn set_inline_host(&self, host: gtk::Box, on_empty: impl Fn() + 'static) {
        *self.inline_host.borrow_mut() = Some(host);
        *self.on_inline_empty.borrow_mut() = Some(Box::new(on_empty));
    }

    fn launch(self: &Rc<Self>, prompt: String, harness: &str, cwd: Option<std::path::PathBuf>, inline: bool) {
        let Some(h) = self.cfg.harness.get(harness).cloned() else {
            notify(&self.cfg, "Flint", &format!("No harness named {harness}"));
            return;
        };
        let default = self.cfg.agent_cwd();
        let (cwd, prompt) = match crate::search::split_dir_prefix(&prompt) {
            Some((dir, rest)) => (dir, rest),
            None => (cwd.filter(|d| d.is_dir()).unwrap_or_else(|| default.clone()), prompt),
        };
        let (cmd, events) = agent::start(&h, &cwd, prompt.clone());
        let entry = Entry {
            id: history::now_ms(),
            prompt: prompt.clone(),
            harness: harness.to_string(),
            session: None,
            cwd: cwd.display().to_string(),
            status: Some("running".into()),
        };
        history::append(&entry);
        self.history_changed();
        let label = if cwd == default {
            h.label().to_string()
        } else {
            // Just the folder's name; the full path is in the tooltip.
            let name = cwd.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "/".into());
            format!("{} · {name}", h.label())
        };
        let card = self.build_card(prompt, label, cmd, entry);
        self.cards.borrow_mut().push(card.clone());
        let host = self.inline_host.borrow().clone().filter(|_| inline);
        if let Some(host) = host {
            // Previous inline answers make way for this one.
            let old: Vec<_> = self.cards.borrow().iter().filter(|c| c.inline.get()).cloned().collect();
            for c in old {
                self.release(&c);
            }
            card.inline.set(true);
            card.root.set_size_request(-1, -1);
            card.root.add_css_class("inline");
            // The launcher's footer has the keys; the card's HUD hints don't apply.
            if let Some(foot) = card.root.last_child() {
                foot.set_visible(false);
            }
            host.append(&card.root);
            // Typing goes straight to a follow-up.
            card.reply.grab_focus();
        } else {
            self.stack.append(&card.root);
            self.window.present();
            self.relayout();
            // Don't keep focus: the user keeps working while it runs.
            self.unfocus();
        }

        let w = Rc::downgrade(self);
        let c = Rc::downgrade(&card);
        glib::spawn_future_local(async move {
            while let Ok(ev) = events.recv().await {
                let (Some(hud), Some(card)) = (w.upgrade(), c.upgrade()) else { break };
                hud.handle(&card, ev);
            }
        });
    }

    fn build_card(self: &Rc<Self>, prompt: String, label: String, cmd: agent::Cmds, entry: Entry) -> Rc<Card> {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.add_css_class("panel");
        root.add_css_class("card");

        let head = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        head.add_css_class("card-head");
        let dot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        dot.add_css_class("dot");
        dot.set_valign(gtk::Align::Center);
        let title_text = prompt.lines().next().unwrap_or("").to_string();
        let title = gtk::Label::new(Some(&title_text));
        title.add_css_class("card-title");
        title.set_xalign(0.0);
        title.set_hexpand(true);
        title.set_ellipsize(gtk::pango::EllipsizeMode::End);
        title.set_max_width_chars(36);
        title.set_tooltip_text(Some(&prompt));
        let meta = gtk::Label::new(Some(&label));
        meta.add_css_class("card-meta");
        // A long folder in the meta shouldn't push the buttons off the card.
        meta.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        meta.set_max_width_chars(34);
        meta.set_tooltip_text(Some(&entry.cwd.replace(&dirs::home_dir().unwrap_or_default().display().to_string(), "~")));
        let expand_btn = gtk::Button::from_icon_name("view-fullscreen-symbolic");
        expand_btn.add_css_class("flat-icon");
        expand_btn.add_css_class("small-icon");
        expand_btn.set_tooltip_text(Some("Expand (ctrl+e)"));
        let term = gtk::Button::from_icon_name("utilities-terminal-symbolic");
        term.add_css_class("flat-icon");
        term.add_css_class("small-icon");
        term.set_tooltip_text(Some("Open in terminal (ctrl+t)"));
        let close = gtk::Button::from_icon_name("window-close-symbolic");
        close.add_css_class("flat-icon");
        close.set_tooltip_text(Some("Stop and dismiss (esc)"));
        head.append(&dot);
        head.append(&title);
        head.append(&meta);
        // Icons sit closer together than the title and meta do.
        let tools = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        tools.append(&expand_btn);
        tools.append(&term);
        tools.append(&close);
        head.append(&tools);

        let log = gtk::Box::new(gtk::Orientation::Vertical, 4);
        log.add_css_class("log");
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .max_content_height(self.sizes[0].1)
            .propagate_natural_height(true)
            .child(&log)
            .build();
        scroller.add_css_class("log-scroll");

        let reply = gtk::Entry::builder()
            .placeholder_text("Reply or follow up")
            .css_classes(["reply"])
            .build();
        let foot = gtk::Label::new(Some("mod+shift+space focus · ctrl+c stop · ctrl+e expand · ctrl+t terminal · esc dismiss"));
        foot.add_css_class("card-foot");
        foot.set_xalign(0.0);

        root.append(&head);
        root.append(&scroller);
        root.append(&reply);
        root.append(&foot);

        let card = Rc::new(Card {
            root,
            dot,
            meta,
            log,
            scroller,
            reply,
            state: Cell::new(State::Running),
            inline: Cell::new(false),
            label,
            started: Cell::new(Instant::now()),
            took: Cell::new(0),
            ticker: RefCell::new(None),
            dismiss_timer: RefCell::new(None),
            hovered: Cell::new(false),
            text: RefCell::new(None),
            tools: RefCell::new(HashMap::new()),
            perms: RefCell::new(vec![]),
            cmd,
            entry: RefCell::new(entry),
            title: title_text,
            expanded: Cell::new(false),
            manual_size: Cell::new(false),
            expand_btn,
        });
        card.root.set_size_request(self.sizes[0].0, -1);
        card.set_state(State::Running);

        // Hovering a finished card keeps it from auto-dismissing.
        let motion = gtk::EventControllerMotion::new();
        let c = Rc::downgrade(&card);
        motion.connect_enter(move |_, _, _| {
            if let Some(c) = c.upgrade() { c.hovered.set(true) }
        });
        let c = Rc::downgrade(&card);
        motion.connect_leave(move |_| {
            if let Some(c) = c.upgrade() { c.hovered.set(false) }
        });
        card.root.add_controller(motion);
        // So does starting to type a reply.
        let c = Rc::downgrade(&card);
        card.reply.connect_changed(move |e| {
            if let Some(c) = c.upgrade().filter(|_| !e.text().is_empty()) {
                c.cancel_dismiss();
            }
        });

        let (w, c) = (Rc::downgrade(self), Rc::downgrade(&card));
        close.connect_clicked(move |_| {
            if let (Some(h), Some(c)) = (w.upgrade(), c.upgrade()) {
                h.dismiss(&c);
            }
        });
        let (w, c) = (Rc::downgrade(self), Rc::downgrade(&card));
        card.expand_btn.connect_clicked(move |_| {
            if let (Some(h), Some(c)) = (w.upgrade(), c.upgrade()) {
                c.manual_size.set(true);
                h.set_expanded(&c, !c.expanded.get());
            }
        });
        let (w, c) = (Rc::downgrade(self), Rc::downgrade(&card));
        term.connect_clicked(move |_| {
            if let (Some(h), Some(c)) = (w.upgrade(), c.upgrade()) {
                h.open_terminal(&c);
            }
        });
        let (w, c) = (Rc::downgrade(self), Rc::downgrade(&card));
        card.reply.connect_activate(move |e| {
            let text = e.text().trim().to_string();
            if text.is_empty() {
                return;
            }
            let (Some(h), Some(c)) = (w.upgrade(), c.upgrade()) else { return };
            e.set_text("");
            c.push_label(&format!("› {text}"), "user-msg");
            h.relayout();
            *c.text.borrow_mut() = None;
            // A follow-up is a new turn: restart the clock.
            c.started.set(Instant::now());
            c.set_state(State::Running);
            let _ = c.cmd.send_blocking(Cmd::Prompt(text));
            h.unfocus();
        });
        card
    }

    fn handle(self: &Rc<Self>, c: &Rc<Card>, ev: Event) {
        // New activity cancels a pending auto-dismissal.
        if !matches!(ev, Event::Session(_) | Event::Exited) {
            c.cancel_dismiss();
        }
        match ev {
            Event::Session(s) => {
                let mut e = c.entry.borrow_mut();
                e.session = Some(s);
                history::append(&e);
            }
            Event::Text(t) => {
                let table = c.append_text(&t);
                if table && self.cfg.ui.hud_auto_expand && !c.manual_size.get() && !c.expanded.get() {
                    self.set_expanded(c, true);
                }
            }
            Event::Thought(t) => {
                if !t.trim().is_empty() && c.text.borrow().is_none() {
                    // Only show a short hint of thinking, not the full stream.
                    let last = c.log.last_child().and_then(|w| w.downcast::<gtk::Label>().ok());
                    match last.filter(|l| l.has_css_class("thought")) {
                        Some(l) => l.set_text("thinking…"),
                        None => { c.push_label("thinking…", "thought"); }
                    }
                }
            }
            Event::Tool { id, title, status } => {
                *c.text.borrow_mut() = None;
                let l = c.push_label(&format!("▸ {title}"), "tool");
                l.add_css_class(&status);
                c.tools.borrow_mut().insert(id, l);
            }
            Event::ToolUpdate { id, title, status } => {
                if let Some(l) = c.tools.borrow().get(&id) {
                    if let Some(t) = title {
                        l.set_text(&format!("▸ {t}"));
                    }
                    if let Some(s) = status {
                        for k in ["pending", "in_progress", "completed", "failed"] {
                            l.remove_css_class(k);
                        }
                        l.add_css_class(&s);
                    }
                }
            }
            Event::Permission { req, title, options } => {
                *c.text.borrow_mut() = None;
                self.add_permission(c, req, title, options);
                c.set_state(State::NeedsYou);
                notify(&self.cfg, "Flint needs your OK", &c.title);
            }
            Event::TurnEnd(reason) if reason == "cancelled" => {
                *c.text.borrow_mut() = None;
                // Any approval still showing is moot now.
                for p in c.perms.borrow_mut().drain(..) {
                    c.root.remove(&p.widget);
                }
                c.push_label("stopped", "card-meta");
                c.set_state(State::Stopped);
                self.record_status(c, "stopped");
            }
            Event::TurnEnd(reason) => {
                if c.state.get() != State::Failed {
                    c.set_state(State::Done);
                }
                *c.text.borrow_mut() = None;
                if reason != "end_turn" && reason != "success" {
                    c.push_label(&format!("ended: {reason}"), "card-meta");
                }
                self.record_status(c, "done");
                notify(&self.cfg, "Flint task finished", &c.title);
                if c.state.get() == State::Done {
                    self.schedule_dismiss(c);
                }
            }
            Event::Notice(n) => {
                *c.text.borrow_mut() = None;
                c.push_label(&n, "card-meta");
            }
            Event::Error(e) => {
                *c.text.borrow_mut() = None;
                c.push_label(&e, "error");
                c.set_state(State::Failed);
                self.record_status(c, "failed");
            }
            Event::Crashed(msg) => {
                *c.text.borrow_mut() = None;
                for p in c.perms.borrow_mut().drain(..) {
                    c.root.remove(&p.widget);
                }
                c.push_label(&msg, "error");
                c.set_state(State::Failed);
                self.record_status(c, "failed");
                notify(&self.cfg, "Flint task failed", &c.title);
            }
            Event::Exited => {
                if matches!(c.state.get(), State::Running | State::NeedsYou) {
                    c.push_label("agent process exited", "error");
                    c.set_state(State::Failed);
                    self.record_status(c, "failed");
                }
            }
        }
        self.relayout();
        c.scroll_to_end();
    }

    fn record_status(&self, c: &Card, status: &str) {
        let mut e = c.entry.borrow_mut();
        e.status = Some(status.into());
        history::append(&e);
        drop(e);
        self.history_changed();
    }

    fn add_permission(self: &Rc<Self>, c: &Rc<Card>, req: Value, title: String, options: Vec<PermOption>) {
        let b = gtk::Box::new(gtk::Orientation::Vertical, 8);
        b.add_css_class("perm");
        let l = gtk::Label::new(Some(&title));
        l.add_css_class("perm-title");
        l.set_xalign(0.0);
        l.set_wrap(true);
        l.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        b.append(&l);
        // Options flow onto new lines, and long ones (codex quotes the whole
        // command) wrap inside their button, so the card never widens.
        let row = gtk::FlowBox::new();
        row.set_selection_mode(gtk::SelectionMode::None);
        row.set_max_children_per_line(8);
        row.set_column_spacing(6);
        row.set_row_spacing(6);
        for o in &options {
            let key = match o.kind.as_str() {
                "allow_once" => "y ",
                "allow_always" => "a ",
                "reject_once" => "n ",
                _ => "",
            };
            let bl = gtk::Label::new(Some(&format!("{key}{}", o.name)));
            bl.set_wrap(true);
            bl.set_wrap_mode(gtk::pango::WrapMode::WordChar);
            bl.set_max_width_chars(48);
            bl.set_xalign(0.0);
            let btn = gtk::Button::new();
            btn.set_child(Some(&bl));
            let (w, cc, oid, rq) = (Rc::downgrade(self), Rc::downgrade(c), o.id.clone(), req.clone());
            btn.connect_clicked(move |_| {
                if let (Some(h), Some(c)) = (w.upgrade(), cc.upgrade()) {
                    h.answer(&c, &rq, Some(oid.clone()));
                }
            });
            let child = gtk::FlowBoxChild::new();
            child.set_focusable(false);
            child.set_child(Some(&btn));
            row.append(&child);
        }
        b.append(&row);
        // The prompt sits between the log and the reply box.
        c.root.insert_child_after(&b, Some(&c.scroller));
        c.perms.borrow_mut().push(Pending { req, options, widget: b });
    }

    fn answer(self: &Rc<Self>, c: &Rc<Card>, req: &Value, option: Option<String>) {
        let mut perms = c.perms.borrow_mut();
        if let Some(pos) = perms.iter().position(|p| &p.req == req) {
            let p = perms.remove(pos);
            c.root.remove(&p.widget);
            let chosen = option
                .as_ref()
                .and_then(|id| p.options.iter().find(|o| &o.id == id))
                .map(|o| o.name.clone())
                .unwrap_or_else(|| "cancelled".into());
            *c.text.borrow_mut() = None;
            c.push_label(&format!("  ↳ {chosen}"), "tool");
        }
        let empty = perms.is_empty();
        drop(perms);
        let _ = c.cmd.send_blocking(Cmd::Permission { req: req.clone(), option });
        self.relayout();
        if empty {
            c.set_state(State::Running);
            self.unfocus();
        }
    }

    fn set_expanded(self: &Rc<Self>, c: &Card, on: bool) {
        if c.inline.get() {
            return; // the launcher sets the width
        }
        c.expanded.set(on);
        let (w, h) = self.sizes[on as usize];
        c.root.set_size_request(w, -1);
        c.scroller.set_max_content_height(h);
        c.expand_btn.set_icon_name(if on { "view-restore-symbolic" } else { "view-fullscreen-symbolic" });
        c.expand_btn.set_tooltip_text(Some(if on { "Shrink (ctrl+e)" } else { "Expand (ctrl+e)" }));
        self.relayout();
        c.scroll_to_end();
    }

    /// Dismiss a Done card after `agent.auto_dismiss_secs`, unless you're
    /// using the HUD, pointing at the card, or typing a reply.
    fn schedule_dismiss(self: &Rc<Self>, c: &Rc<Card>) {
        let secs = self.cfg.agent.auto_dismiss_secs;
        if secs == 0 {
            return;
        }
        c.cancel_dismiss();
        let (w, cc) = (Rc::downgrade(self), Rc::downgrade(c));
        let id = glib::timeout_add_seconds_local_once(secs.min(u32::MAX as u64) as u32, move || {
            let (Some(h), Some(c)) = (w.upgrade(), cc.upgrade()) else { return };
            // The source is done; forget its id so it isn't removed twice.
            c.dismiss_timer.take();
            if c.state.get() != State::Done || !c.reply.text().is_empty() {
                return;
            }
            // Not window.is_active(): the HUD's layer reports active even when
            // you haven't focused it. `focused` is set by Mod+Shift+Space.
            if c.hovered.get() || h.focused.get() {
                h.schedule_dismiss(&c); // try again later
            } else {
                h.dismiss(&c);
            }
        });
        *c.dismiss_timer.borrow_mut() = Some(id);
    }

    fn dismiss(self: &Rc<Self>, c: &Rc<Card>) {
        if matches!(c.state.get(), State::Running | State::NeedsYou) {
            self.record_status(c, "stopped");
        }
        c.cancel_dismiss();
        if let Some(id) = c.ticker.take() {
            id.remove();
        }
        let _ = c.cmd.send_blocking(Cmd::Kill);
        self.cards.borrow_mut().retain(|x| !Rc::ptr_eq(x, c));
        if c.inline.get() {
            if let Some(host) = self.inline_host.borrow().as_ref() {
                host.remove(&c.root);
            }
            if let Some(f) = self.on_inline_empty.borrow().as_ref() {
                f();
            }
            return;
        }
        self.stack.remove(&c.root);
        self.unfocus();
        if self.cards.borrow().iter().all(|c| c.inline.get()) {
            self.window.set_visible(false);
        } else {
            self.relayout();
        }
    }

    /// The launcher is closing: finished inline answers go with it, running
    /// ones move to the HUD so they aren't lost.
    pub fn release_inline(self: &Rc<Self>) {
        let inline: Vec<_> = self.cards.borrow().iter().filter(|c| c.inline.get()).cloned().collect();
        for c in inline {
            self.release(&c);
        }
    }

    fn release(self: &Rc<Self>, c: &Rc<Card>) {
        if matches!(c.state.get(), State::Done | State::Failed | State::Stopped) {
            self.dismiss(c);
            return;
        }
        if let Some(host) = self.inline_host.borrow().as_ref() {
            host.remove(&c.root);
        }
        c.inline.set(false);
        c.root.remove_css_class("inline");
        if let Some(foot) = c.root.last_child() {
            foot.set_visible(true);
        }
        c.root.set_size_request(self.sizes[0].0, -1);
        self.stack.append(&c.root);
        GtkWindowExt::set_focus(&self.window, None::<&gtk::Widget>);
        self.window.present();
        self.relayout();
        self.unfocus();
    }

    /// Keys pressed in the launcher while an inline answer is showing.
    pub fn inline_key(self: &Rc<Self>, key: gdk::Key, state: gdk::ModifierType) -> glib::Propagation {
        let c = self.cards.borrow().iter().rev().find(|c| c.inline.get()).cloned();
        match c {
            Some(c) => self.card_key(&c, key, state),
            None => glib::Propagation::Proceed,
        }
    }

    /// A GTK window keeps its size once mapped. Size the layer surface to
    /// the cards' natural size so it grows with streamed output and shrinks
    /// when cards collapse or go away.
    fn relayout(self: &Rc<Self>) {
        if self.relayout_pending.replace(true) {
            return;
        }
        let w = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            let Some(h) = w.upgrade() else { return };
            h.relayout_pending.set(false);
            // Width = the cards' set width (their minimum), so content like an
            // approval box can't nudge the HUD sideways.
            let (width, _, _, _) = h.stack.measure(gtk::Orientation::Horizontal, -1);
            let (_, height, _, _) = h.stack.measure(gtk::Orientation::Vertical, width);
            h.window.set_default_size(width, height);
        });
    }

    /// Hand the task to a terminal: the card goes away, the terminal takes over.
    fn open_terminal(self: &Rc<Self>, c: &Rc<Card>) {
        let e = c.entry.borrow();
        let Some(h) = self.cfg.harness.get(&e.harness) else { return };
        let Some(sid) = e.session.clone() else {
            notify(&self.cfg, "Flint", "No session to resume yet");
            return;
        };
        let cwd = std::path::PathBuf::from(&e.cwd);
        match agent::terminal_argv(&self.cfg.terminal, h, &sid, &cwd) {
            Some(argv) => {
                drop(e);
                // dismiss() stops our copy first, so two processes don't
                // drive one session.
                self.dismiss(c);
                self.unfocus();
                spawn_detached(&argv);
            }
            None => notify(&self.cfg, "Flint", "This harness has no terminal_resume command"),
        }
    }

    /// Resume a past task in a terminal (from the launcher's Recent tasks).
    pub fn resume_entry(&self, e: &Entry) -> bool {
        let (Some(h), Some(sid)) = (self.cfg.harness.get(&e.harness), e.session.as_ref()) else {
            return false;
        };
        match agent::terminal_argv(&self.cfg.terminal, h, sid, &std::path::PathBuf::from(&e.cwd)) {
            Some(argv) => {
                spawn_detached(&argv);
                true
            }
            None => false,
        }
    }

    /// Mod+Shift+Space: grab the keyboard so you can answer.
    pub fn focus(&self) {
        let cards: Vec<_> = self.cards.borrow().iter().filter(|c| !c.inline.get()).cloned().collect();
        if cards.is_empty() {
            return;
        }
        self.window.set_keyboard_mode(KeyboardMode::Exclusive);
        self.window.present();
        self.focused.set(true);
        let target = cards
            .iter()
            .find(|c| c.state.get() == State::NeedsYou)
            .or_else(|| cards.last())
            .unwrap();
        target.reply.grab_focus();
    }

    fn unfocus(&self) {
        if self.focused.replace(false) {
            self.window.set_keyboard_mode(KeyboardMode::OnDemand);
        }
    }

    fn on_key(self: &Rc<Self>, key: gdk::Key, state: gdk::ModifierType) -> glib::Propagation {
        // Which card has keyboard focus (or the first one that needs you)?
        let cards: Vec<_> = self.cards.borrow().iter().filter(|c| !c.inline.get()).cloned().collect();
        let focus_card = cards
            .iter()
            .find(|c| c.reply.has_focus() || c.reply.is_focus())
            .or_else(|| cards.iter().find(|c| c.state.get() == State::NeedsYou))
            .or_else(|| cards.last())
            .cloned();
        let Some(c) = focus_card else { return glib::Propagation::Proceed };
        self.card_key(&c, key, state)
    }

    fn card_key(self: &Rc<Self>, c: &Rc<Card>, key: gdk::Key, state: gdk::ModifierType) -> glib::Propagation {
        let ctrl = state.contains(gdk::ModifierType::CONTROL_MASK);
        let c = c.clone();
        match key {
            gdk::Key::Escape => {
                if self.focused.get() && !c.reply.text().is_empty() {
                    c.reply.set_text("");
                } else if matches!(c.state.get(), State::Done | State::Failed | State::Stopped) {
                    self.dismiss(&c);
                } else {
                    self.unfocus();
                }
            }
            gdk::Key::t if ctrl => self.open_terminal(&c),
            gdk::Key::e if ctrl => {
                c.manual_size.set(true);
                self.set_expanded(&c, !c.expanded.get());
            }
            gdk::Key::c if ctrl && c.reply.text().is_empty() => {
                let _ = c.cmd.send_blocking(Cmd::Cancel);
            }
            gdk::Key::y | gdk::Key::a | gdk::Key::n if !ctrl && c.reply.text().is_empty() => {
                let want = match key {
                    gdk::Key::y => "allow_once",
                    gdk::Key::a => "allow_always",
                    _ => "reject_once",
                };
                let pick = c.perms.borrow().first().map(|p| {
                    let opt = p.options.iter().find(|o| o.kind == want).map(|o| o.id.clone());
                    (p.req.clone(), opt)
                });
                match pick {
                    Some((req, Some(opt))) => self.answer(&c, &req, Some(opt)),
                    _ => return glib::Propagation::Proceed,
                }
            }
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    }
}

impl Card {
    fn set_state(self: &Rc<Self>, s: State) {
        self.state.set(s);
        let active = matches!(s, State::Running | State::NeedsYou);
        if active && self.ticker.borrow().is_none() {
            let c = Rc::downgrade(self);
            let id = glib::timeout_add_seconds_local(1, move || match c.upgrade() {
                Some(c) => {
                    c.update_meta();
                    glib::ControlFlow::Continue
                }
                None => glib::ControlFlow::Break,
            });
            *self.ticker.borrow_mut() = Some(id);
        } else if !active {
            if let Some(id) = self.ticker.take() {
                id.remove();
                self.took.set(self.started.get().elapsed().as_secs());
            }
        }
        for k in ["needs-you", "done", "failed", "stopped"] {
            self.dot.remove_css_class(k);
        }
        match s {
            State::NeedsYou => self.dot.add_css_class("needs-you"),
            State::Done => self.dot.add_css_class("done"),
            State::Failed => self.dot.add_css_class("failed"),
            State::Stopped => self.dot.add_css_class("stopped"),
            State::Running => {}
        }
        self.update_meta();
    }

    fn cancel_dismiss(&self) {
        if let Some(id) = self.dismiss_timer.take() {
            id.remove();
        }
    }

    fn update_meta(&self) {
        let now = fmt_duration(self.started.get().elapsed().as_secs());
        let took = fmt_duration(self.took.get());
        let state = match self.state.get() {
            State::Running => format!("running · {now}"),
            State::NeedsYou => format!("needs you · {now}"),
            State::Done => format!("done in {took}"),
            State::Failed => format!("failed after {took}"),
            State::Stopped => format!("stopped after {took}"),
        };
        self.meta.set_text(&format!("{} · {state}", self.label));
    }

    fn push_label(&self, text: &str, class: &str) -> gtk::Label {
        let l = gtk::Label::new(Some(text));
        l.add_css_class(class);
        l.set_xalign(0.0);
        l.set_wrap(true);
        l.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        // Natural width close to the card's own, so a height measured without a
        // width (scrolled window) matches the wrapped height. The HUD pins its
        // width to the cards' set width, so this can't widen it.
        l.set_max_width_chars(64);
        l.set_selectable(false);
        self.log.append(&l);
        l
    }

    /// Appends streamed text; returns true if the message contains a table.
    fn append_text(&self, chunk: &str) -> bool {
        let mut cur = self.text.borrow_mut();
        if cur.is_none() {
            // Replace a "thinking…" placeholder if it's the last line.
            if let Some(last) = self.log.last_child().and_then(|w| w.downcast::<gtk::Label>().ok()) {
                if last.has_css_class("thought") {
                    self.log.remove(&last);
                }
            }
            let l = self.push_label("", "msg");
            *cur = Some((l, String::new()));
        }
        let (l, s) = cur.as_mut().unwrap();
        s.push_str(chunk);
        let src = s.trim_end();
        // A whitespace-only chunk (common before a tool call) shouldn't leave a gap.
        l.set_visible(!src.trim().is_empty());
        let markup = crate::md::to_pango(src);
        if gtk::pango::parse_markup(&markup, '\0').is_ok() {
            l.set_markup(&markup);
        } else {
            l.set_text(src);
        }
        crate::md::has_table(src)
    }

    fn scroll_to_end(&self) {
        let adj = self.scroller.vadjustment();
        glib::idle_add_local_once(move || adj.set_value(adj.upper()));
    }
}

/// "0:42", "1:13", "1:02:03".
fn fmt_duration(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

#[cfg(test)]
mod tests {
    use super::fmt_duration;

    #[test]
    fn durations() {
        assert_eq!(fmt_duration(0), "0:00");
        assert_eq!(fmt_duration(42), "0:42");
        assert_eq!(fmt_duration(73), "1:13");
        assert_eq!(fmt_duration(600), "10:00");
        assert_eq!(fmt_duration(3723), "1:02:03");
    }
}
