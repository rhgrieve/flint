//! One agent task's card: header, streamed log, approval prompts, reply box.

use crate::agent::{self, Cmd, PermOption};
use crate::history::{self, Entry};
use crate::hud::{Hud, notify_event};
use gtk::glib;
use gtk::prelude::*;
use serde_json::Value;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

/// Claude Code bookkeeping calls (tool discovery, sub-agent messaging, todo
/// lists, the desktop app's own MCP tools). They say nothing about the task,
/// so they don't get a log line; real sub-agent work still shows.
const HOUSEKEEPING: &[&str] = &["ToolSearch", "SendMessage", "SubagentHandback", "TaskOutput", "TodoWrite"];
const HOUSEKEEPING_PREFIX: &str = "mcp__ccd_";

pub fn is_housekeeping(title: &str) -> bool {
    HOUSEKEEPING.contains(&title) || title.starts_with(HOUSEKEEPING_PREFIX)
}

/// Streamed text is re-rendered at most this often (markdown → pango is
/// done on the whole message, so per-chunk renders go quadratic).
const RENDER_MS: u64 = 50;

const FOOTER: &str = "mod+shift+space focus · ctrl+c stop · ctrl+e expand · ctrl+t terminal · esc dismiss";

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum State {
    Running,
    NeedsYou,
    Done,
    Failed,
    /// Cancelled by you (Ctrl+C); the session can still take follow-ups.
    Stopped,
}

impl State {
    pub fn finished(self) -> bool {
        matches!(self, State::Done | State::Failed | State::Stopped)
    }
}

/// How a turn (or the whole task) ended.
#[derive(Clone, PartialEq, Debug)]
pub enum Outcome {
    Done,
    Failed(String),
    Stopped,
    /// The agent process died; no more follow-ups.
    Crashed(String),
}

impl Outcome {
    fn state(&self) -> State {
        match self {
            Outcome::Done => State::Done,
            Outcome::Failed(_) | Outcome::Crashed(_) => State::Failed,
            Outcome::Stopped => State::Stopped,
        }
    }

    /// The status written to history.
    fn status(&self) -> &'static str {
        match self {
            Outcome::Done => "done",
            Outcome::Failed(_) | Outcome::Crashed(_) => "failed",
            Outcome::Stopped => "stopped",
        }
    }

    /// Desktop notification title (if notifications are on). You stopped it
    /// yourself, so that one needs none.
    fn notice(&self) -> Option<&'static str> {
        match self {
            Outcome::Done => Some("Flint task finished"),
            Outcome::Failed(_) | Outcome::Crashed(_) => Some("Flint task failed"),
            Outcome::Stopped => None,
        }
    }
}

pub struct Pending {
    pub req: Value,
    pub options: Vec<PermOption>,
    widget: gtk::Box,
}

/// The agent message being streamed into the log.
struct Streamed {
    label: gtk::Label,
    src: String,
}

pub struct Card {
    pub root: gtk::Box,
    dot: gtk::Box,
    meta: gtk::Label,
    pub log: gtk::Box,
    pub scroller: gtk::ScrolledWindow,
    pub reply: gtk::Entry,
    /// Key hints; hidden inline, where the launcher's footer has them.
    pub foot: gtk::Label,
    pub state: Cell<State>,
    /// Shown inside the launcher rather than in the HUD window.
    pub inline: Cell<bool>,
    /// Harness label shown in the meta line.
    label: String,
    /// When the current turn started, and how long it took once it ended.
    started: Cell<Instant>,
    took: Cell<u64>,
    /// Ticks the meta line once a second while Running or NeedsYou.
    pub ticker: RefCell<Option<glib::SourceId>>,
    /// Pending auto-dismissal after the card turns Done.
    dismiss_timer: RefCell<Option<glib::SourceId>>,
    /// Pending render of streamed text.
    render_timer: RefCell<Option<glib::SourceId>>,
    hovered: Cell<bool>,
    text: RefCell<Option<Streamed>>,
    pub tools: RefCell<HashMap<String, gtk::Label>>,
    pub perms: RefCell<Vec<Pending>>,
    pub cmd: agent::Cmds,
    pub entry: RefCell<Entry>,
    pub title: String,
    pub expanded: Cell<bool>,
    /// Set once the user toggles size by hand, so auto-expand leaves it alone.
    pub manual_size: Cell<bool>,
    pub expand_btn: gtk::Button,
    /// False once the agent process is gone: replies would go nowhere.
    pub alive: Cell<bool>,
    /// Prompts sent but not answered yet; the agent queues follow-ups, so a
    /// turn only finishes the card when this reaches 0.
    turns_in_flight: Cell<u32>,
}

impl Card {
    pub fn new(hud: &Rc<Hud>, prompt: &str, label: String, cmd: agent::Cmds, entry: Entry) -> Rc<Card> {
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
        title.set_tooltip_text(Some(prompt));
        let meta = gtk::Label::new(Some(&label));
        meta.add_css_class("card-meta");
        // A long folder in the meta shouldn't push the buttons off the card.
        meta.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        meta.set_max_width_chars(34);
        meta.set_tooltip_text(Some(&crate::search::tilde(std::path::Path::new(&entry.cwd))));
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
            .max_content_height(hud.sizes[0].1)
            .propagate_natural_height(true)
            .child(&log)
            .build();
        scroller.add_css_class("log-scroll");

        let reply = gtk::Entry::builder()
            .placeholder_text("Reply or follow up")
            .css_classes(["reply"])
            .build();
        let foot = gtk::Label::new(Some(FOOTER));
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
            foot,
            state: Cell::new(State::Running),
            inline: Cell::new(false),
            label,
            started: Cell::new(Instant::now()),
            took: Cell::new(0),
            ticker: RefCell::new(None),
            dismiss_timer: RefCell::new(None),
            render_timer: RefCell::new(None),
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
            alive: Cell::new(true),
            turns_in_flight: Cell::new(1),
        });
        card.root.set_size_request(hud.sizes[0].0, -1);
        card.set_state(State::Running);

        // Hovering a finished card keeps it from auto-dismissing.
        let motion = gtk::EventControllerMotion::new();
        let c = Rc::downgrade(&card);
        motion.connect_enter(move |_, _, _| {
            if let Some(c) = c.upgrade() {
                c.hovered.set(true)
            }
        });
        let c = Rc::downgrade(&card);
        motion.connect_leave(move |_| {
            if let Some(c) = c.upgrade() {
                c.hovered.set(false)
            }
        });
        card.root.add_controller(motion);
        // So does starting to type a reply.
        let c = Rc::downgrade(&card);
        card.reply.connect_changed(move |e| {
            if let Some(c) = c.upgrade().filter(|_| !e.text().is_empty()) {
                c.cancel_dismiss();
            }
        });

        let (w, c) = (Rc::downgrade(hud), Rc::downgrade(&card));
        close.connect_clicked(move |_| {
            if let (Some(h), Some(c)) = (w.upgrade(), c.upgrade()) {
                h.dismiss(&c);
            }
        });
        let (w, c) = (Rc::downgrade(hud), Rc::downgrade(&card));
        card.expand_btn.connect_clicked(move |_| {
            if let (Some(h), Some(c)) = (w.upgrade(), c.upgrade()) {
                c.manual_size.set(true);
                h.set_expanded(&c, !c.expanded.get());
            }
        });
        let (w, c) = (Rc::downgrade(hud), Rc::downgrade(&card));
        term.connect_clicked(move |_| {
            if let (Some(h), Some(c)) = (w.upgrade(), c.upgrade()) {
                h.open_terminal(&c);
            }
        });
        let (w, c) = (Rc::downgrade(hud), Rc::downgrade(&card));
        card.reply.connect_activate(move |e| {
            let text = e.text().trim().to_string();
            let (Some(h), Some(c)) = (w.upgrade(), c.upgrade()) else { return };
            if text.is_empty() || !c.alive.get() {
                return;
            }
            e.set_text("");
            c.send_reply(&h, text);
        });
        card
    }

    /// A follow-up prompt. Sent while a turn runs, it queues behind it.
    fn send_reply(self: &Rc<Self>, hud: &Rc<Hud>, text: String) {
        self.end_text(hud);
        self.push_label(&format!("› {text}"), "user-msg");
        if self.turns_in_flight.get() == 0 {
            // A new turn: restart the clock.
            self.started.set(Instant::now());
            self.set_state(State::Running);
        }
        self.turns_in_flight.set(self.turns_in_flight.get() + 1);
        let _ = self.cmd.send_blocking(Cmd::Prompt(text));
        hud.relayout();
        hud.unfocus();
    }

    /// The agent process is gone: the reply box can't reach it any more.
    pub fn mark_dead(&self) {
        self.alive.set(false);
        self.reply.set_sensitive(false);
        self.reply.set_placeholder_text(Some("Agent has exited · ctrl+t to resume in a terminal"));
    }

    /// The agent answered a prompt.
    pub fn turn_ended(self: &Rc<Self>, hud: &Rc<Hud>, reason: &str) {
        let n = self.turns_in_flight.get();
        if n == 0 {
            return; // an error already ended this turn
        }
        self.end_text(hud);
        let cancelled = reason == "cancelled";
        if !cancelled && reason != "end_turn" && reason != "success" {
            self.push_label(&format!("ended: {reason}"), "card-meta");
        }
        if n > 1 {
            // A queued follow-up is still running.
            self.turns_in_flight.set(n - 1);
            if cancelled {
                self.push_label("stopped", "card-meta");
            }
            return;
        }
        self.finish_turn(hud, if cancelled { Outcome::Stopped } else { Outcome::Done });
    }

    /// An error from the agent. It ends the current prompt (agents don't
    /// send a stop reason after one).
    pub fn turn_error(self: &Rc<Self>, hud: &Rc<Hud>, msg: String) {
        let n = self.turns_in_flight.get();
        if n > 1 {
            self.end_text(hud);
            self.push_label(&msg, "error");
            self.turns_in_flight.set(n - 1);
            return;
        }
        self.finish_turn(hud, Outcome::Failed(msg));
    }

    /// The one way a turn ends: tidies the log, sets the state, records and
    /// announces the outcome.
    pub fn finish_turn(self: &Rc<Self>, hud: &Rc<Hud>, outcome: Outcome) {
        self.end_text(hud);
        // Any approval still showing is moot now.
        self.drain_perms();
        match &outcome {
            Outcome::Done => {}
            Outcome::Stopped => {
                self.push_label("stopped", "card-meta");
            }
            Outcome::Failed(m) | Outcome::Crashed(m) => {
                self.push_label(m, "error");
            }
        }
        if matches!(outcome, Outcome::Crashed(_)) {
            self.mark_dead();
        }
        self.turns_in_flight.set(0);
        self.set_state(outcome.state());
        self.record_status(hud, outcome.status());
        if let Some(t) = outcome.notice() {
            notify_event(&hud.cfg, t, &self.title);
        }
        if outcome == Outcome::Done {
            self.schedule_dismiss(hud);
        }
    }

    pub fn drain_perms(&self) {
        for p in self.perms.borrow_mut().drain(..) {
            self.root.remove(&p.widget);
        }
    }

    pub fn record_status(&self, hud: &Hud, status: &str) {
        let mut e = self.entry.borrow_mut();
        e.status = Some(status.into());
        history::append(&e);
        drop(e);
        hud.history_changed();
    }

    pub fn set_state(self: &Rc<Self>, s: State) {
        self.state.set(s);
        let active = !s.finished();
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
        } else if !active && let Some(id) = self.ticker.take() {
            id.remove();
            self.took.set(self.started.get().elapsed().as_secs());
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

    pub fn cancel_dismiss(&self) {
        if let Some(id) = self.dismiss_timer.take() {
            id.remove();
        }
    }

    /// Dismiss a Done card after `agent.auto_dismiss_secs`, unless you're
    /// using the HUD, pointing at the card, or typing a reply. Inline answers
    /// stay while the launcher is open: you're reading them.
    pub fn schedule_dismiss(self: &Rc<Self>, hud: &Rc<Hud>) {
        let secs = hud.cfg.agent.auto_dismiss_secs;
        if secs == 0 || self.inline.get() {
            return;
        }
        self.cancel_dismiss();
        let (w, cc) = (Rc::downgrade(hud), Rc::downgrade(self));
        let id = glib::timeout_add_seconds_local_once(secs.min(u32::MAX as u64) as u32, move || {
            let (Some(h), Some(c)) = (w.upgrade(), cc.upgrade()) else { return };
            // The source is done; forget its id so it isn't removed twice.
            c.dismiss_timer.take();
            if c.state.get() != State::Done || !c.reply.text().is_empty() || c.inline.get() {
                return;
            }
            // Not window.is_active(): the HUD's layer reports active even when
            // you haven't focused it. `focused` is set by Mod+Shift+Space.
            if c.hovered.get() || h.focused.get() {
                c.schedule_dismiss(&h); // try again later
            } else {
                h.dismiss(&c);
            }
        });
        *self.dismiss_timer.borrow_mut() = Some(id);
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

    pub fn push_label(&self, text: &str, class: &str) -> gtk::Label {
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

    /// An error you need to see whatever `agent.notify` says.
    pub fn push_error(&self, hud: &Rc<Hud>, msg: &str) {
        self.end_text(hud);
        self.push_label(msg, "error");
        hud.relayout();
        self.scroll_to_end();
    }

    /// Show a "thinking…" hint (not the full stream) unless text is streaming.
    pub fn thinking(&self) {
        if self.text.borrow().is_some() {
            return;
        }
        let last = self.log.last_child().and_then(|w| w.downcast::<gtk::Label>().ok());
        match last.filter(|l| l.has_css_class("thought")) {
            Some(l) => l.set_text("thinking…"),
            None => {
                self.push_label("thinking…", "thought");
            }
        }
    }

    /// Buffers streamed text; it's rendered on a short timer.
    pub fn append_text(self: &Rc<Self>, hud: &Rc<Hud>, chunk: &str) {
        {
            let mut cur = self.text.borrow_mut();
            if cur.is_none() {
                // Replace a "thinking…" placeholder if it's the last line.
                if let Some(last) = self.log.last_child().and_then(|w| w.downcast::<gtk::Label>().ok())
                    && last.has_css_class("thought")
                {
                    self.log.remove(&last);
                }
                let label = self.push_label("", "msg");
                label.set_visible(false); // until there's something to show
                *cur = Some(Streamed { label, src: String::new() });
            }
            cur.as_mut().unwrap().src.push_str(chunk);
        }
        if self.render_timer.borrow().is_some() {
            return;
        }
        let (w, c) = (Rc::downgrade(hud), Rc::downgrade(self));
        let id = glib::timeout_add_local_once(Duration::from_millis(RENDER_MS), move || {
            let (Some(h), Some(c)) = (w.upgrade(), c.upgrade()) else { return };
            c.render_timer.take();
            c.render_text(&h);
        });
        *self.render_timer.borrow_mut() = Some(id);
    }

    fn render_text(&self, hud: &Rc<Hud>) {
        let table = {
            let cur = self.text.borrow();
            let Some(t) = cur.as_ref() else { return };
            let src = t.src.trim_end();
            // A whitespace-only chunk (common before a tool call) shouldn't leave a gap.
            t.label.set_visible(!src.trim().is_empty());
            let markup = crate::md::to_pango(src);
            if gtk::pango::parse_markup(&markup, '\0').is_ok() {
                t.label.set_markup(&markup);
            } else {
                t.label.set_text(src);
            }
            crate::md::has_table(src)
        };
        if table && hud.cfg.ui.hud_auto_expand && !self.manual_size.get() && !self.expanded.get() {
            hud.set_expanded(self, true);
        }
        hud.relayout();
        self.scroll_to_end();
    }

    /// Close the streamed message (rendering what's pending), so the next
    /// text starts a new one below whatever comes next.
    pub fn end_text(&self, hud: &Rc<Hud>) {
        if let Some(id) = self.render_timer.take() {
            id.remove();
            self.render_text(hud);
        }
        *self.text.borrow_mut() = None;
    }

    pub fn add_permission(self: &Rc<Self>, hud: &Rc<Hud>, req: Value, title: String, options: Vec<PermOption>) {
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
            let (w, cc, oid, rq) = (Rc::downgrade(hud), Rc::downgrade(self), o.id.clone(), req.clone());
            btn.connect_clicked(move |_| {
                if let (Some(h), Some(c)) = (w.upgrade(), cc.upgrade()) {
                    c.answer(&h, &rq, Some(oid.clone()));
                }
            });
            let child = gtk::FlowBoxChild::new();
            child.set_focusable(false);
            child.set_child(Some(&btn));
            row.append(&child);
        }
        b.append(&row);
        // The prompt sits between the log and the reply box.
        self.root.insert_child_after(&b, Some(&self.scroller));
        self.perms.borrow_mut().push(Pending { req, options, widget: b });
    }

    /// Answer an approval; `None` cancels it.
    pub fn answer(self: &Rc<Self>, hud: &Rc<Hud>, req: &Value, option: Option<String>) {
        let mut perms = self.perms.borrow_mut();
        if let Some(pos) = perms.iter().position(|p| &p.req == req) {
            let p = perms.remove(pos);
            self.root.remove(&p.widget);
            let chosen = option
                .as_ref()
                .and_then(|id| p.options.iter().find(|o| &o.id == id))
                .map(|o| o.name.clone())
                .unwrap_or_else(|| "cancelled".into());
            self.end_text(hud);
            self.push_label(&format!("  ↳ {chosen}"), "tool");
        }
        let empty = perms.is_empty();
        drop(perms);
        let _ = self.cmd.send_blocking(Cmd::Permission { req: req.clone(), option });
        hud.relayout();
        if empty {
            self.set_state(State::Running);
            hud.unfocus();
        }
    }

    /// Ctrl+C: cancel any approvals still waiting (an agent blocked on one
    /// wouldn't see the cancel), then the turn.
    pub fn stop(self: &Rc<Self>, hud: &Rc<Hud>) {
        let reqs: Vec<Value> = self.perms.borrow().iter().map(|p| p.req.clone()).collect();
        for r in reqs {
            self.answer(hud, &r, None);
        }
        let _ = self.cmd.send_blocking(Cmd::Cancel);
    }

    pub fn scroll_to_end(&self) {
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
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(fmt_duration(0), "0:00");
        assert_eq!(fmt_duration(42), "0:42");
        assert_eq!(fmt_duration(73), "1:13");
        assert_eq!(fmt_duration(600), "10:00");
        assert_eq!(fmt_duration(3723), "1:02:03");
    }

    #[test]
    fn housekeeping_tools_are_hidden() {
        for t in ["ToolSearch", "SendMessage", "SubagentHandback", "TaskOutput", "TodoWrite"] {
            assert!(is_housekeeping(t), "{t}");
        }
        assert!(is_housekeeping("mcp__ccd_session__mark_chapter"));
        // Exact titles only: real work that mentions them still shows.
        for t in ["Read src/main.rs", "Task", "Agent", "todowrite", "ToolSearch foo", "mcp__github__search", ""] {
            assert!(!is_housekeeping(t), "{t}");
        }
    }

    #[test]
    fn outcomes() {
        let fail = Outcome::Failed("x".into());
        let crash = Outcome::Crashed("x".into());
        assert_eq!(Outcome::Done.status(), "done");
        assert_eq!(fail.status(), "failed");
        assert_eq!(crash.status(), "failed");
        assert_eq!(Outcome::Stopped.status(), "stopped");
        assert_eq!(Outcome::Done.state(), State::Done);
        assert_eq!(fail.state(), State::Failed);
        assert_eq!(crash.state(), State::Failed);
        assert_eq!(Outcome::Stopped.state(), State::Stopped);
        assert_eq!(Outcome::Done.notice(), Some("Flint task finished"));
        assert_eq!(fail.notice(), Some("Flint task failed"));
        assert_eq!(crash.notice(), Some("Flint task failed"));
        assert_eq!(Outcome::Stopped.notice(), None);
    }
}
