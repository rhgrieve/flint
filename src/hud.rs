//! The floating top-right window that shows running agent tasks.

use crate::agent::{self, Cmd, Event};
use crate::card::{self, Card, Outcome, State};
use crate::config::Config;
use crate::history::{self, Entry};
use gtk::prelude::*;
use gtk::{gdk, glib};
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

pub struct Hud {
    window: gtk::Window,
    stack: gtk::Box,
    cards: RefCell<Vec<Rc<Card>>>,
    pub cfg: Config,
    pub focused: Cell<bool>,
    /// (width, max output height) for normal and expanded cards.
    pub sizes: [(i32, i32); 2],
    relayout_pending: Cell<bool>,
    /// Called when the run history changes (so the launcher can show it).
    on_history: RefCell<Option<Box<dyn Fn()>>>,
    /// The launcher's inline area, and what to call when it empties.
    inline_host: RefCell<Option<gtk::Box>>,
    on_inline_empty: RefCell<Option<Box<dyn Fn()>>>,
}

/// Desktop notification for a task event (finished, needs you, failed).
/// Opt-in via `agent.notify`; errors show in a card instead.
pub fn notify_event(cfg: &Config, title: &str, body: &str) {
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

    pub fn history_changed(&self) {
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
            self.error_card(&prompt, harness, &format!("No harness named {harness}"), inline);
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
        let card = Card::new(self, &prompt, label, cmd, entry);
        self.place(&card, inline);

        let w = Rc::downgrade(self);
        let c = Rc::downgrade(&card);
        glib::spawn_future_local(async move {
            while let Ok(ev) = events.recv().await {
                let (Some(hud), Some(card)) = (w.upgrade(), c.upgrade()) else { break };
                hud.handle(&card, ev);
            }
        });
    }

    /// Show a new card in the launcher's inline area or the HUD.
    fn place(self: &Rc<Self>, card: &Rc<Card>, inline: bool) {
        self.cards.borrow_mut().push(card.clone());
        let host = self.inline_host.borrow().clone().filter(|_| inline);
        if let Some(host) = host {
            // Previous inline answers make way for this one.
            let old: Vec<_> =
                self.cards.borrow().iter().filter(|c| c.inline.get() && !Rc::ptr_eq(c, card)).cloned().collect();
            for c in old {
                self.release(&c, true);
            }
            card.inline.set(true);
            card.root.set_size_request(-1, -1);
            card.root.add_css_class("inline");
            // The launcher's footer has the keys; the card's HUD hints don't apply.
            card.foot.set_visible(false);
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
    }

    /// A task that couldn't start: a Failed card saying why, so the error is
    /// seen even with notifications off.
    fn error_card(self: &Rc<Self>, prompt: &str, harness: &str, msg: &str, inline: bool) {
        let entry = Entry {
            id: history::now_ms(),
            prompt: prompt.to_string(),
            harness: harness.to_string(),
            session: None,
            cwd: self.cfg.agent_cwd().display().to_string(),
            status: None,
        };
        // Nothing listens: commands to it go nowhere.
        let (cmd, _) = async_channel::unbounded();
        let card = Card::new(self, prompt, harness.to_string(), cmd, entry);
        card.push_label(msg, "error");
        card.mark_dead();
        card.reply.set_visible(false);
        card.set_state(State::Failed);
        self.place(&card, inline);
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
            // Rendered (and laid out) on the card's own timer.
            Event::Text(t) => return c.append_text(self, &t),
            Event::Thought(t) => {
                if !t.trim().is_empty() {
                    c.thinking();
                }
            }
            Event::Tool { id, title, status } => {
                c.end_text(self);
                if !card::is_housekeeping(&title) {
                    let l = c.push_label(&format!("▸ {title}"), "tool");
                    l.add_css_class(&status);
                    c.tools.borrow_mut().insert(id, l);
                }
            }
            Event::ToolUpdate { id, title, status } => {
                if let Some(l) = c.tools.borrow().get(&id) {
                    if let Some(t) = title {
                        l.set_text(&format!("▸ {t}"));
                        l.set_visible(!card::is_housekeeping(&t));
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
                c.end_text(self);
                c.add_permission(self, req, title, options);
                c.set_state(State::NeedsYou);
                notify_event(&self.cfg, "Flint needs your OK", &c.title);
            }
            Event::TurnEnd(reason) => c.turn_ended(self, &reason),
            Event::Notice(n) => {
                c.end_text(self);
                c.push_label(&n, "card-meta");
            }
            Event::Error(e) => c.turn_error(self, e),
            Event::Crashed(msg) => {
                if c.state.get() == State::Failed {
                    // Already failed (e.g. a startup error): just say why it died.
                    c.mark_dead();
                    c.drain_perms();
                    c.push_error(self, &msg);
                } else {
                    c.finish_turn(self, Outcome::Crashed(msg));
                }
            }
            Event::Exited => {
                c.mark_dead();
                if !c.state.get().finished() {
                    c.finish_turn(self, Outcome::Failed("agent process exited".into()));
                }
            }
        }
        self.relayout();
        c.scroll_to_end();
    }

    pub fn set_expanded(self: &Rc<Self>, c: &Card, on: bool) {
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

    pub fn dismiss(self: &Rc<Self>, c: &Rc<Card>) {
        self.remove(c, false);
    }

    /// Stop and remove a card. `replaced`: a new inline answer is taking its
    /// place, so the launcher shouldn't flip back to results.
    fn remove(self: &Rc<Self>, c: &Rc<Card>, replaced: bool) {
        if !c.state.get().finished() {
            c.record_status(self, "stopped");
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
            if !replaced && let Some(f) = self.on_inline_empty.borrow().as_ref() {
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
            self.release(&c, false);
        }
    }

    fn release(self: &Rc<Self>, c: &Rc<Card>, replaced: bool) {
        if c.state.get().finished() {
            self.remove(c, replaced);
            return;
        }
        if let Some(host) = self.inline_host.borrow().as_ref() {
            host.remove(&c.root);
        }
        c.inline.set(false);
        c.root.remove_css_class("inline");
        c.foot.set_visible(true);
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
    pub fn relayout(self: &Rc<Self>) {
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
    pub fn open_terminal(self: &Rc<Self>, c: &Rc<Card>) {
        let e = c.entry.borrow();
        let Some(h) = self.cfg.harness.get(&e.harness) else { return };
        let Some(sid) = e.session.clone() else {
            drop(e);
            c.push_error(self, "No session to resume yet");
            return;
        };
        let cwd = std::path::PathBuf::from(&e.cwd);
        let argv = agent::terminal_argv(&self.cfg.terminal, h, &sid, &cwd);
        drop(e);
        match argv {
            Some(argv) => {
                // dismiss() stops our copy first, so two processes don't
                // drive one session.
                self.dismiss(c);
                self.unfocus();
                spawn_detached(&argv);
            }
            None => c.push_error(self, "This harness has no terminal_resume command"),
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

    pub fn unfocus(&self) {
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
        // Caps Lock (or Shift) sends uppercase keysyms.
        let key = key.to_lower();
        match key {
            gdk::Key::Escape => {
                if self.focused.get() && !c.reply.text().is_empty() {
                    c.reply.set_text("");
                } else if c.state.get().finished() {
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
            gdk::Key::c if ctrl && c.reply.text().is_empty() => c.stop(self),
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
                    Some((req, Some(opt))) => c.answer(self, &req, Some(opt)),
                    _ => return glib::Propagation::Proceed,
                }
            }
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    }
}
