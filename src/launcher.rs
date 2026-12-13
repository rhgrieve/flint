use crate::search::{Item, Kind, Request, Section};
use gtk::prelude::*;
use gtk::{gdk, gio, glib};
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use std::cell::{Cell, RefCell};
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

pub struct Launcher {
    pub window: gtk::Window,
    entry: gtk::Entry,
    list: gtk::ListBox,
    scroller: gtk::ScrolledWindow,
    pill: gtk::Label,
    items: RefCell<Vec<Item>>,
    /// list row index -> item index (None for section headers)
    rows: RefCell<Vec<Option<usize>>>,
    selected: Cell<Option<usize>>,
    seq: Cell<u64>,
    harnesses: Vec<(String, String)>, // (name, label)
    harness_idx: Cell<usize>,
    search_tx: mpsc::Sender<Request>,
    on_activate: RefCell<Option<Box<dyn Fn(Item, Mode, String)>>>,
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
        input_row.append(&icon);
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

        let div1 = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        div1.add_css_class("divider");
        let div2 = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        div2.add_css_class("divider");
        let footer = gtk::Label::new(Some(
            "↵ open   ⇥ ask agent / complete path   ctrl+↵ folder / terminal   ctrl+y copy   ctrl+h harness   esc close",
        ));
        footer.add_css_class("footer");
        footer.set_xalign(0.0);

        panel.append(&input_row);
        panel.append(&div1);
        panel.append(&scroller);
        panel.append(&div2);
        panel.append(&footer);
        window.set_child(Some(&panel));

        let this = Rc::new(Self {
            window,
            entry,
            list,
            scroller,
            pill,
            items: RefCell::new(vec![]),
            rows: RefCell::new(vec![]),
            selected: Cell::new(None),
            seq: Cell::new(0),
            harnesses,
            harness_idx: Cell::new(0),
            search_tx,
            on_activate: RefCell::new(None),
        });
        this.update_pill();

        {
            let w = Rc::downgrade(&this);
            this.entry.connect_changed(move |_| {
                if let Some(t) = w.upgrade() {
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
        self.entry.set_text(initial.unwrap_or(""));
        self.query();
        self.window.present();
        self.entry.grab_focus();
        self.entry.select_region(-1, -1);
        self.entry.set_position(-1);
    }

    pub fn hide(&self) {
        self.window.set_visible(false);
    }

    fn query(&self) {
        let g = self.seq.get() + 1;
        self.seq.set(g);
        let _ = self.search_tx.send(Request {
            seq: g,
            query: self.entry.text().to_string(),
            harness_label: self.harness_label(),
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
                let h = gtk::Label::new(Some(sec.kind.label()));
                h.add_css_class("section-header");
                h.set_xalign(0.0);
                let row = gtk::ListBoxRow::new();
                row.set_child(Some(&h));
                row.set_activatable(false);
                row.set_selectable(false);
                row.set_focusable(false);
                self.list.append(&row);
                rows.push(None);
            }
            for it in sec.items {
                let row = gtk::ListBoxRow::new();
                row.set_focusable(false);
                row.set_child(Some(&result_widget(&it)));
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
        if let Some(old) = self.selected.get() {
            if let Some(r) = self.list.row_at_index(old as i32) {
                r.remove_css_class("selected-row");
            }
        }
        if let Some(r) = self.list.row_at_index(idx as i32) {
            r.add_css_class("selected-row");
            // Keep it in view.
            if let Some(b) = r.compute_bounds(&self.list) {
                let adj = self.scroller.vadjustment();
                let (top, bottom) = (b.y() as f64, (b.y() + b.height()) as f64);
                if top < adj.value() {
                    adj.set_value(top);
                } else if bottom > adj.value() + adj.page_size() {
                    adj.set_value(bottom - adj.page_size());
                }
            }
        }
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
        let it = Item {
            kind: Kind::Ask,
            title: String::new(),
            subtitle: text.clone(),
            icon: String::new(),
            action: crate::search::Action::Ask(text),
            key: "ask".into(),
            haystack: String::new(),
            score: 0,
        };
        self.fire(it, Mode::Primary);
    }

    /// In path mode, Tab completes to the selected file or folder.
    fn complete_path(&self) -> bool {
        let text = self.entry.text();
        if !(text.starts_with('/') || text.starts_with("~/")) {
            return false;
        }
        let Some(it) = self.selected_item() else { return true };
        if let crate::search::Action::Open(p) = &it.action {
            let mut s = if text.starts_with('~') { crate::search::tilde(p) } else { p.display().to_string() };
            if p.is_dir() {
                s.push('/');
            }
            self.entry.set_text(&s);
            self.entry.set_position(-1);
        }
        true
    }

    fn on_key(&self, key: gdk::Key, state: gdk::ModifierType) -> glib::Propagation {
        let ctrl = state.contains(gdk::ModifierType::CONTROL_MASK);
        match key {
            gdk::Key::Escape => {
                if self.entry.text().is_empty() {
                    self.hide();
                } else {
                    self.entry.set_text("");
                }
            }
            gdk::Key::Down => self.move_sel(1),
            gdk::Key::Up => self.move_sel(-1),
            gdk::Key::n | gdk::Key::j if ctrl => self.move_sel(1),
            gdk::Key::p | gdk::Key::k if ctrl => self.move_sel(-1),
            gdk::Key::Tab | gdk::Key::ISO_Left_Tab => {
                if !self.complete_path() {
                    self.ask_now();
                }
            }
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

fn result_widget(it: &Item) -> gtk::Widget {
    let b = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    b.add_css_class("result");
    let img = if let Some(s) = it.icon.strip_prefix("gicon:") {
        gio::Icon::for_string(s)
            .map(|i| gtk::Image::from_gicon(&i))
            .unwrap_or_else(|_| gtk::Image::from_icon_name("application-x-executable"))
    } else {
        gtk::Image::from_icon_name(&it.icon)
    };
    img.set_pixel_size(if it.kind == Kind::App { 24 } else { 18 });
    img.set_size_request(24, 24);
    b.append(&img);

    let title = gtk::Label::new(Some(&it.title));
    title.add_css_class("result-title");
    title.set_xalign(0.0);
    title.set_ellipsize(gtk::pango::EllipsizeMode::End);
    b.append(&title);

    let sub = gtk::Label::new(Some(&it.subtitle));
    sub.add_css_class("result-sub");
    sub.set_xalign(0.0);
    sub.set_hexpand(true);
    sub.set_ellipsize(if it.kind == Kind::File {
        gtk::pango::EllipsizeMode::Start
    } else {
        gtk::pango::EllipsizeMode::End
    });
    b.append(&sub);

    let tag = gtk::Label::new(Some(match it.kind {
        Kind::Ask => "↵ run",
        Kind::App => "App",
        Kind::Setting => "Setting",
        Kind::Recent => "Task",
        Kind::File => "File",
    }));
    tag.add_css_class("result-tag");
    b.append(&tag);
    b.upcast()
}
