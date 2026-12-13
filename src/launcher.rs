use crate::menu::{self, Menu, MenuCmd};
use crate::search::{tilde, Action, Item, Kind, Request, Section};
use crate::sys;
use gtk::pango::EllipsizeMode;
use gtk::prelude::*;
use gtk::{gdk, glib};
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mode {
    Primary,
    /// Ctrl+Enter: open the containing folder / run in terminal.
    Alt,
    /// Ctrl+Y: copy path or command.
    Copy,
}

/// Ctrl+K menu actions the daemon carries out (the rest stay in the launcher).
#[derive(Clone, Debug)]
pub enum Cmd {
    Open(PathBuf),
    /// (desktop app id, path)
    OpenWith(String, PathBuf),
    OpenTerminal(PathBuf),
    Copy(String),
}

/// What the stack shows; each has its own footer.
#[derive(Clone, Copy, Debug, PartialEq)]
enum View {
    Results,
    Menu,
    Inline,
}

impl View {
    fn name(self) -> &'static str {
        match self {
            View::Results => "results",
            View::Menu => "menu",
            View::Inline => "inline",
        }
    }

    fn footer(self) -> &'static str {
        match self {
            View::Results => FOOTER,
            View::Menu => MENU_FOOTER,
            View::Inline => INLINE_FOOTER,
        }
    }
}

type ActivateFn = Box<dyn Fn(Item, Mode, String)>;
type CommandFn = Box<dyn Fn(Cmd)>;
type KeyFn = Box<dyn Fn(gdk::Key, gdk::ModifierType) -> glib::Propagation>;

const FOOTER: &str = "↵ open   ⇥ ask / complete   ctrl+↵ folder / terminal   ctrl+y copy   ctrl+k actions   ctrl+h harness   esc close";
const MENU_FOOTER: &str = "type to filter   ↵ run   ↑↓ move   esc back";
const INLINE_FOOTER: &str = "type to follow up   y/a/n answer   ctrl+c stop   ctrl+t terminal   esc close";

pub struct Launcher {
    window: gtk::Window,
    entry: gtk::Entry,
    list: gtk::ListBox,
    scroller: gtk::ScrolledWindow,
    stack: gtk::Stack,
    view: Cell<View>,
    menu_list: gtk::ListBox,
    menu_scroller: gtk::ScrolledWindow,
    /// Set exactly while the view is View::Menu.
    menu: RefCell<Option<Menu>>,
    /// Where inline answers (display = "inline") are shown.
    inline_box: gtk::Box,
    footer: gtk::Label,
    /// Set by "Ask agent about this" / "Run agent in this folder": Enter and
    /// Tab send the query to the agent even though it looks like a path.
    force_ask: Cell<bool>,
    pill: gtk::Label,
    /// "app:", "file:", ... typed at the start become a pill that limits the search.
    scope: Cell<Option<Kind>>,
    scope_pill: gtk::Label,
    /// The query before the last edit, to tell a freshly typed "file:" from
    /// one you just backspaced into.
    prev_text: RefCell<String>,
    /// Set while unscope() rewrites the text: set_text reports an empty
    /// intermediate state, which mustn't count as typing "file:" afresh.
    rewriting: Cell<bool>,
    /// Invisible full-screen layer under the launcher that closes it on click.
    catcher: gtk::Window,
    items: RefCell<Vec<Item>>,
    /// list row index -> item index (None for section headers)
    rows: RefCell<Vec<Option<usize>>>,
    selected: Cell<Option<usize>>,
    seq: Cell<u64>,
    harnesses: Vec<(String, String)>, // (name, label)
    harness_idx: Cell<usize>,
    search_tx: mpsc::Sender<Request>,
    on_activate: RefCell<Option<ActivateFn>>,
    on_command: RefCell<Option<CommandFn>>,
    on_inline_key: RefCell<Option<KeyFn>>,
    on_hide: RefCell<Option<Box<dyn Fn()>>>,
}

impl Launcher {
    pub fn new(
        app: &gtk::Application,
        margin_top: i32,
        harnesses: Vec<(String, String)>,
        search_tx: mpsc::Sender<Request>,
    ) -> Rc<Self> {
        let window = gtk::Window::builder().application(app).css_classes(["flint"]).build();
        window.init_layer_shell();
        window.set_namespace(Some("flint-launcher"));
        window.set_layer(Layer::Overlay);
        // Exclusive, so focus-follows-mouse can't move focus away on hover.
        // Clicks outside close it via the catcher below.
        window.set_keyboard_mode(KeyboardMode::Exclusive);
        window.set_anchor(Edge::Top, true);
        window.set_margin(Edge::Top, margin_top);

        let panel = gtk::Box::new(gtk::Orientation::Vertical, 0);
        panel.add_css_class("panel");
        panel.set_size_request(720, -1);

        let input_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let icon = gtk::Image::from_icon_name("system-search-symbolic");
        icon.add_css_class("query-icon");
        icon.set_pixel_size(18);
        let entry = gtk::Entry::builder()
            .placeholder_text("Search apps, files and settings, or ask an agent")
            .hexpand(true)
            .css_classes(["query"])
            .build();
        let pill = gtk::Label::new(None);
        pill.add_css_class("harness-pill");
        pill.set_margin_end(16);
        pill.set_valign(gtk::Align::Center);
        let scope_pill = gtk::Label::new(None);
        scope_pill.add_css_class("scope-pill");
        scope_pill.set_valign(gtk::Align::Center);
        scope_pill.set_visible(false);
        input_row.append(&icon);
        input_row.append(&scope_pill);
        input_row.append(&entry);
        input_row.append(&pill);

        let list = gtk::ListBox::new();
        list.add_css_class("results");
        list.set_selection_mode(gtk::SelectionMode::None);
        // Fixed height (like Raycast): layer surfaces don't shrink reliably.
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&list)
            .build();
        scroller.set_size_request(-1, 430);

        // The Ctrl+K action menu takes the results' place.
        let menu_list = gtk::ListBox::new();
        menu_list.add_css_class("results");
        menu_list.set_selection_mode(gtk::SelectionMode::None);
        let menu_scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&menu_list)
            .build();
        let stack = gtk::Stack::new();
        stack.add_named(&scroller, Some(View::Results.name()));
        stack.add_named(&menu_scroller, Some(View::Menu.name()));
        let inline_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let inline_scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&inline_box)
            .build();
        stack.add_named(&inline_scroller, Some(View::Inline.name()));

        let div1 = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        div1.add_css_class("divider");
        let div2 = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        div2.add_css_class("divider");
        let footer = gtk::Label::new(Some(FOOTER));
        footer.add_css_class("footer");
        footer.set_xalign(0.0);

        panel.append(&input_row);
        panel.append(&div1);
        panel.append(&stack);
        panel.append(&div2);
        panel.append(&footer);
        window.set_child(Some(&panel));

        // Not "flint-…": that namespace gets the blur layer-rule, which would
        // blur the whole screen behind this transparent layer.
        let catcher = gtk::Window::builder().application(app).css_classes(["flint", "catcher"]).build();
        catcher.init_layer_shell();
        catcher.set_namespace(Some("flintcatcher"));
        catcher.set_layer(Layer::Overlay);
        catcher.set_keyboard_mode(KeyboardMode::None);
        catcher.set_exclusive_zone(-1);
        for e in [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right] {
            catcher.set_anchor(e, true);
        }
        catcher.set_child(Some(&gtk::Box::new(gtk::Orientation::Vertical, 0)));

        let this = Rc::new(Self {
            window,
            entry,
            list,
            scroller,
            stack,
            view: Cell::new(View::Results),
            menu_list,
            menu_scroller,
            menu: RefCell::new(None),
            inline_box,
            footer,
            force_ask: Cell::new(false),
            pill,
            scope: Cell::new(None),
            scope_pill,
            prev_text: RefCell::new(String::new()),
            rewriting: Cell::new(false),
            catcher,
            items: RefCell::new(vec![]),
            rows: RefCell::new(vec![]),
            selected: Cell::new(None),
            seq: Cell::new(0),
            harnesses,
            harness_idx: Cell::new(0),
            search_tx,
            on_activate: RefCell::new(None),
            on_command: RefCell::new(None),
            on_inline_key: RefCell::new(None),
            on_hide: RefCell::new(None),
        });
        this.update_pill();

        // A click anywhere outside the panel closes the launcher. The catcher
        // is mapped before the launcher on the same layer, so it sits below.
        {
            let w = Rc::downgrade(&this);
            let click = gtk::GestureClick::new();
            click.set_button(0);
            click.connect_pressed(move |_, _, _, _| {
                if let Some(t) = w.upgrade() {
                    t.hide();
                }
            });
            this.catcher.add_controller(click);
        }

        {
            let w = Rc::downgrade(&this);
            this.entry.connect_changed(move |e| {
                if let Some(t) = w.upgrade() {
                    if t.try_scope(&e.text()) {
                        return; // set_text above already re-ran this handler
                    }
                    *t.prev_text.borrow_mut() = e.text().to_string();
                    // An edit (a paste, a prefill) shows the results again.
                    t.close_menu();
                    if !e.text().is_empty() {
                        t.show_results();
                    }
                    if e.text().is_empty() {
                        t.force_ask.set(false);
                    }
                    t.query();
                }
            });
        }
        {
            let w = Rc::downgrade(&this);
            this.list.connect_row_activated(move |_, row| {
                if let Some(t) = w.upgrade() {
                    t.select_row(row.index() as usize);
                    t.activate(Mode::Primary);
                }
            });
        }
        {
            let w = Rc::downgrade(&this);
            this.menu_list.connect_row_activated(move |_, row| {
                let Some(t) = w.upgrade() else { return };
                // Row 0 is the header.
                if let Some(m) = t.menu.borrow_mut().as_mut() {
                    m.sel = (row.index() as usize).saturating_sub(1);
                }
                t.run_menu();
            });
        }
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        {
            let w = Rc::downgrade(&this);
            keys.connect_key_pressed(move |_, key, _, state| {
                let Some(t) = w.upgrade() else { return glib::Propagation::Proceed };
                t.on_key(key, state)
            });
        }
        this.window.add_controller(keys);
        this
    }

    pub fn set_on_activate(&self, f: impl Fn(Item, Mode, String) + 'static) {
        *self.on_activate.borrow_mut() = Some(Box::new(f));
    }

    pub fn set_on_command(&self, f: impl Fn(Cmd) + 'static) {
        *self.on_command.borrow_mut() = Some(Box::new(f));
    }

    pub fn harness(&self) -> String {
        self.harnesses[self.harness_idx.get()].0.clone()
    }

    fn harness_label(&self) -> String {
        self.harnesses[self.harness_idx.get()].1.clone()
    }

    fn update_pill(&self) {
        self.pill.set_text(&self.harness_label());
    }

    pub fn is_visible(&self) -> bool {
        self.window.is_visible()
    }

    pub fn show(&self, initial: Option<&str>) {
        self.harness_idx.set(0);
        self.update_pill();
        self.close_menu();
        self.force_ask.set(false);
        self.set_scope(None);
        self.prev_text.borrow_mut().clear();
        self.entry.set_text(initial.unwrap_or(""));
        self.query();
        self.catcher.present();
        self.window.present();
        self.entry.grab_focus();
        self.entry.select_region(-1, -1);
        self.entry.set_position(-1);
    }

    /// One view at a time, each with its own footer.
    fn set_view(&self, v: View) {
        self.view.set(v);
        self.stack.set_visible_child_name(v.name());
        self.footer.set_text(v.footer());
    }

    /// A short note in the footer, until the view changes or a few seconds pass.
    pub fn flash(&self, msg: &str) {
        self.footer.set_text(msg);
        let (footer, msg) = (self.footer.clone(), msg.to_string());
        glib::timeout_add_seconds_local_once(3, move || {
            if footer.text() == msg {
                footer.set_text(FOOTER);
            }
        });
    }

    pub fn hide(&self) {
        self.window.set_visible(false);
        self.catcher.set_visible(false);
        self.show_results();
        if let Some(f) = self.on_hide.borrow().as_ref() {
            f();
        }
    }

    fn set_scope(&self, k: Option<Kind>) {
        self.scope.set(k);
        self.scope_pill.set_visible(k.is_some());
        if let Some(k) = k {
            self.scope_pill.set_text(k.prefix());
        }
    }

    /// A just-typed "file:" (etc.) at the start becomes the scope pill.
    /// Returns true if it did (the entry text was replaced).
    fn try_scope(&self, text: &str) -> bool {
        if self.rewriting.get() {
            return false;
        }
        // A newly typed prefix replaces any current pill.
        let Some((word, rest)) = text.split_once(':') else { return false };
        let Some(kind) = Kind::from_prefix(word) else { return false };
        if self.prev_text.borrow().starts_with(&format!("{word}:")) {
            return false; // you backspaced into the pill: leave it as text
        }
        self.set_scope(Some(kind));
        let rest = rest.trim_start().to_string();
        *self.prev_text.borrow_mut() = rest.clone();
        self.entry.set_text(&rest);
        self.entry.set_position(-1);
        true
    }

    /// Backspace at the start of the query turns the pill back into text.
    fn unscope(&self) -> bool {
        let Some(k) = self.scope.get() else { return false };
        if self.entry.position() != 0 || self.entry.selection_bounds().is_some() {
            return false;
        }
        let text = format!("{}:{}", k.prefix(), self.entry.text());
        self.set_scope(None);
        self.rewriting.set(true);
        self.entry.set_text(&text);
        self.rewriting.set(false);
        *self.prev_text.borrow_mut() = text.clone();
        self.entry.set_position(k.prefix().len() as i32 + 1);
        true
    }

    pub fn inline_host(&self) -> gtk::Box {
        self.inline_box.clone()
    }

    /// Swap the results for the inline answer area.
    pub fn show_inline(&self) {
        self.close_menu();
        self.entry.set_text("");
        self.set_view(View::Inline);
    }

    /// Leave the inline answer (the menu closes via close_menu()).
    pub fn show_results(&self) {
        if self.view.get() == View::Inline {
            self.set_view(View::Results);
        }
    }

    pub fn set_on_inline_key(&self, f: impl Fn(gdk::Key, gdk::ModifierType) -> glib::Propagation + 'static) {
        *self.on_inline_key.borrow_mut() = Some(Box::new(f));
    }

    pub fn set_on_hide(&self, f: impl Fn() + 'static) {
        *self.on_hide.borrow_mut() = Some(Box::new(f));
    }

    fn query(&self) {
        let g = self.seq.get() + 1;
        self.seq.set(g);
        let text = self.entry.text().to_string();
        let _ = self.search_tx.send(Request {
            seq: g,
            // ">" makes the search show just the Ask row.
            query: if self.force_ask.get() { format!(">{text}") } else { text },
            harness_label: self.harness_label(),
            scope: self.scope.get(),
        });
    }

    pub fn set_results(&self, seq: u64, sections: Vec<Section>) {
        if seq != self.seq.get() {
            return;
        }
        self.list.remove_all();
        let mut items = vec![];
        let mut rows = vec![];
        let multiple = sections.len() > 1;
        for sec in sections {
            if multiple || sec.kind != Kind::Ask {
                self.list.append(&header_row(sec.kind.label()));
                rows.push(None);
            }
            for it in sec.items {
                let row = gtk::ListBoxRow::new();
                row.set_focusable(false);
                // Paths keep their end (the folder name) visible.
                let ellipsize = if it.kind == Kind::File { EllipsizeMode::Start } else { EllipsizeMode::End };
                let size = if it.kind == Kind::App { 24 } else { 18 };
                row.set_child(Some(&row_widget(&it.icon, size, &it.title, Some((&it.subtitle, ellipsize)), it.kind.tag())));
                if it.kind == Kind::Ask {
                    row.add_css_class("ask");
                }
                self.list.append(&row);
                rows.push(Some(items.len()));
                items.push(it);
            }
        }
        *self.items.borrow_mut() = items;
        *self.rows.borrow_mut() = rows;
        let first = self.rows.borrow().iter().position(|r| r.is_some());
        self.selected.set(None);
        if let Some(f) = first {
            self.select_row(f);
        }
        self.scroller.vadjustment().set_value(0.0);
    }

    fn select_row(&self, idx: usize) {
        mark_row(&self.list, &self.scroller, self.selected.get(), idx);
        self.selected.set(Some(idx));
    }

    fn move_sel(&self, delta: i32) {
        let rows = self.rows.borrow();
        let n = rows.len() as i32;
        if n == 0 {
            return;
        }
        let mut i = self.selected.get().map(|s| s as i32).unwrap_or(-1);
        for _ in 0..n {
            i = (i + delta).rem_euclid(n);
            if rows[i as usize].is_some() {
                drop(rows);
                self.select_row(i as usize);
                return;
            }
        }
    }

    fn selected_item(&self) -> Option<Item> {
        let row = self.selected.get()?;
        let idx = (*self.rows.borrow().get(row)?)?;
        self.items.borrow().get(idx).cloned()
    }

    fn activate(&self, mode: Mode) {
        if let Some(it) = self.selected_item() {
            self.fire(it, mode);
        }
    }

    fn fire(&self, it: Item, mode: Mode) {
        let harness = self.harness();
        if let Some(f) = self.on_activate.borrow().as_ref() {
            f(it, mode, harness);
        }
    }

    fn ask_now(&self) {
        let text = self.entry.text().to_string();
        let text = text.trim().trim_start_matches('>').trim().to_string();
        if text.is_empty() {
            return;
        }
        self.fire(Item::ask(&text, &self.harness_label()), Mode::Primary);
    }

    /// Tab completes to the selected file or folder: always in path mode, and
    /// from a one-word search when a file or folder is selected (which then
    /// switches to path mode). Anything else goes to the agent.
    fn complete_path(&self) -> bool {
        let text = self.entry.text();
        if crate::search::split_dir_prefix(&text).is_some() {
            return false;
        }
        let path_mode = text.starts_with('/') || text.starts_with("~/");
        let one_word = !text.trim().is_empty() && !text.trim().contains(char::is_whitespace);
        let selected = self.selected_item();
        let is_path = matches!(selected.as_ref().map(|i| &i.action), Some(Action::Open(_)));
        if !path_mode && !(one_word && is_path) {
            return false;
        }
        let Some(it) = selected else { return true };
        if let Action::Open(p) = &it.action {
            // Keep an absolute path you typed; otherwise use the shorter ~ form.
            let mut s = if text.starts_with('/') { p.display().to_string() } else { tilde(p) };
            if p.is_dir() {
                s.push('/');
            }
            self.entry.set_text(&s);
            self.entry.set_position(-1);
        }
        true
    }

    // ---------- Ctrl+K action menu ----------

    fn open_menu(&self) {
        let Some(item) = self.selected_item() else { return };
        let entries = menu::menu_entries(&item, &self.harness_label());
        let title = format!("Actions · {}", if item.title.is_empty() { &item.subtitle } else { &item.title });
        self.show_menu(Menu::new(item, title, entries, None));
    }

    fn show_menu(&self, m: Menu) {
        self.menu_list.remove_all();
        self.menu_list.append(&header_row(&m.header()));
        for e in &m.entries {
            let row = gtk::ListBoxRow::new();
            row.set_focusable(false);
            row.set_child(Some(&row_widget(&e.icon, 18, &e.label, None, e.hint)));
            self.menu_list.append(&row);
        }
        let sel = m.sel;
        *self.menu.borrow_mut() = Some(m);
        self.set_view(View::Menu);
        self.menu_scroller.vadjustment().set_value(0.0);
        mark_row(&self.menu_list, &self.menu_scroller, None, sel + 1);
    }

    fn close_menu(&self) {
        if self.view.get() == View::Menu {
            self.menu.borrow_mut().take();
            self.set_view(View::Results);
        }
    }

    fn menu_back(&self) {
        let parent = self.menu.borrow_mut().as_mut().and_then(|m| m.parent.take());
        match parent {
            Some(p) => self.show_menu(*p),
            None => self.close_menu(),
        }
    }

    fn menu_move(&self, delta: i32) {
        let mut menu = self.menu.borrow_mut();
        let Some(m) = menu.as_mut() else { return };
        let n = m.entries.len() as i32;
        if n == 0 {
            return;
        }
        let old = m.sel;
        m.sel = (m.sel as i32 + delta).rem_euclid(n) as usize;
        mark_row(&self.menu_list, &self.menu_scroller, Some(old + 1), m.sel + 1);
    }

    fn run_menu(&self) {
        let (item, cmd) = {
            let menu = self.menu.borrow();
            let Some(m) = menu.as_ref() else { return };
            let Some(e) = m.entries.get(m.sel) else { return };
            (m.item.clone(), e.cmd.clone())
        };
        match cmd {
            MenuCmd::OpenWithMenu(p) => {
                let entries = menu::open_with_entries(&p);
                if entries.is_empty() {
                    return;
                }
                let parent = self.menu.borrow_mut().take().map(Box::new);
                let title = format!("Open {} with", p.file_name().map(|n| n.to_string_lossy()).unwrap_or_default());
                self.show_menu(Menu::new(item, title, entries, parent));
            }
            MenuCmd::Prefill(text) => {
                self.close_menu();
                // set_text on a non-empty entry first reports "" to the
                // changed handler, which clears force_ask: set it after, then
                // re-query so the search sees the ">" too.
                self.entry.set_text(&text);
                self.force_ask.set(true);
                self.query();
                self.entry.grab_focus();
                self.entry.select_region(-1, -1);
                self.entry.set_position(-1);
            }
            MenuCmd::Activate(mode) => {
                self.close_menu();
                self.fire(item, mode);
            }
            MenuCmd::Run(cmd) => {
                self.close_menu();
                if let Some(f) = self.on_command.borrow().as_ref() {
                    f(cmd);
                }
            }
        }
    }

    fn on_key(&self, key: gdk::Key, state: gdk::ModifierType) -> glib::Propagation {
        let ctrl = state.contains(gdk::ModifierType::CONTROL_MASK);
        if self.view.get() == View::Inline {
            if key == gdk::Key::Escape {
                self.hide();
                return glib::Propagation::Stop;
            }
            if let Some(f) = self.on_inline_key.borrow().as_ref() {
                return f(key, state);
            }
            return glib::Propagation::Proceed;
        }
        if self.view.get() == View::Menu {
            // Typing filters the actions.
            let typed = key.to_unicode().filter(|c| !ctrl && !c.is_control());
            if typed.is_some() || (key == gdk::Key::BackSpace && !ctrl) {
                let m = self.menu.borrow_mut().take();
                if let Some(mut m) = m {
                    match typed {
                        Some(c) => m.filter.push(c),
                        None => {
                            m.filter.pop();
                        }
                    }
                    m.refilter();
                    self.show_menu(m);
                }
                return glib::Propagation::Stop;
            }
            // Shortcuts match with Caps Lock on too.
            match key.to_lower() {
                // Esc clears the filter first, then goes back a level.
                gdk::Key::Escape if self.menu.borrow().as_ref().is_some_and(|m| !m.filter.is_empty()) => {
                    let m = self.menu.borrow_mut().take();
                    if let Some(mut m) = m {
                        m.filter.clear();
                        m.refilter();
                        self.show_menu(m);
                    }
                }
                gdk::Key::Escape => self.menu_back(),
                gdk::Key::k if ctrl => self.close_menu(),
                gdk::Key::Down => self.menu_move(1),
                gdk::Key::Up => self.menu_move(-1),
                gdk::Key::n | gdk::Key::j if ctrl => self.menu_move(1),
                gdk::Key::p if ctrl => self.menu_move(-1),
                gdk::Key::Return | gdk::Key::KP_Enter => self.run_menu(),
                // Other keys (Tab, ...) would act on the hidden results.
                _ => {}
            }
            return glib::Propagation::Stop;
        }
        match key.to_lower() {
            gdk::Key::Escape => {
                if !self.entry.text().is_empty() {
                    self.entry.set_text("");
                } else if self.scope.get().is_some() {
                    self.set_scope(None);
                    self.query();
                } else {
                    self.hide();
                }
            }
            gdk::Key::BackSpace if self.unscope() => {}
            gdk::Key::Down => self.move_sel(1),
            gdk::Key::Up => self.move_sel(-1),
            gdk::Key::n | gdk::Key::j if ctrl => self.move_sel(1),
            gdk::Key::p if ctrl => self.move_sel(-1),
            gdk::Key::k if ctrl => self.open_menu(),
            gdk::Key::Tab | gdk::Key::ISO_Left_Tab => {
                if self.force_ask.get() || !self.complete_path() {
                    self.ask_now();
                }
            }
            gdk::Key::Return | gdk::Key::KP_Enter if self.force_ask.get() => self.ask_now(),
            gdk::Key::Return | gdk::Key::KP_Enter => {
                self.activate(if ctrl { Mode::Alt } else { Mode::Primary })
            }
            gdk::Key::y if ctrl => self.activate(Mode::Copy),
            gdk::Key::h if ctrl => {
                let n = self.harnesses.len().max(1);
                self.harness_idx.set((self.harness_idx.get() + 1) % n);
                self.update_pill();
                self.query();
            }
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    }
}

/// Highlight row `idx` of `list` (un-highlighting `old`) and keep it in view.
fn mark_row(list: &gtk::ListBox, scroller: &gtk::ScrolledWindow, old: Option<usize>, idx: usize) {
    if let Some(r) = old.and_then(|o| list.row_at_index(o as i32)) {
        r.remove_css_class("selected-row");
    }
    if let Some(r) = list.row_at_index(idx as i32) {
        r.add_css_class("selected-row");
        if let Some(b) = r.compute_bounds(list) {
            let adj = scroller.vadjustment();
            let (top, bottom) = (b.y() as f64, (b.y() + b.height()) as f64);
            if top < adj.value() {
                adj.set_value(top);
            } else if bottom > adj.value() + adj.page_size() {
                adj.set_value(bottom - adj.page_size());
            }
        }
    }
}

/// A non-selectable section title row.
fn header_row(text: &str) -> gtk::ListBoxRow {
    let h = gtk::Label::new(Some(text));
    h.add_css_class("section-header");
    h.set_xalign(0.0);
    h.set_ellipsize(EllipsizeMode::End);
    let row = gtk::ListBoxRow::new();
    row.set_child(Some(&h));
    row.set_activatable(false);
    row.set_selectable(false);
    row.set_focusable(false);
    row
}

/// Icon, title, optional subtitle (which then takes the spare width) and a
/// tag on the right. Used for results and menu entries alike.
fn row_widget(icon: &str, size: i32, title: &str, subtitle: Option<(&str, EllipsizeMode)>, tag: &str) -> gtk::Widget {
    let b = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    b.add_css_class("result");
    let img = sys::icon_image(icon);
    // Row text sits a little above its box's centre; raise the icon 1px to match.
    img.set_margin_bottom(2);
    img.set_pixel_size(size);
    img.set_size_request(24, 24);
    b.append(&img);

    let t = gtk::Label::new(Some(title));
    t.add_css_class("result-title");
    t.set_xalign(0.0);
    t.set_ellipsize(EllipsizeMode::End);
    t.set_hexpand(subtitle.is_none());
    b.append(&t);

    if let Some((text, ellipsize)) = subtitle {
        let sub = gtk::Label::new(Some(text));
        sub.add_css_class("result-sub");
        sub.set_xalign(0.0);
        sub.set_hexpand(true);
        sub.set_ellipsize(ellipsize);
        b.append(&sub);
    }

    let tag = gtk::Label::new(Some(tag));
    tag.add_css_class("result-tag");
    b.append(&tag);
    b.upcast()
}
