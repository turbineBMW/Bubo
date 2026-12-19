use super::*;
use crate::gm::proto::client::Cursor;
use std::collections::{HashSet, VecDeque};

#[derive(Default)]
pub(super) struct MediaCache {
    data: HashMap<String, Rc<Vec<u8>>>,
    order: VecDeque<String>,
    size: usize,
}
impl MediaCache {
    pub fn get(&mut self, key: &str) -> Option<&Rc<Vec<u8>>> {
        let bytes = self.data.get(key)?;
        self.order.retain(|k| k != key);
        self.order.push_back(key.to_owned());
        Some(bytes)
    }
    pub fn insert(&mut self, key: String, bytes: Rc<Vec<u8>>) {
        self.store(key, bytes, 128 * 1024 * 1024);
    }
    fn store(&mut self, key: String, bytes: Rc<Vec<u8>>, limit: usize) {
        if let Some(old) = self.data.remove(&key) {
            self.size -= old.len();
            self.order.retain(|k| k != &key);
        }
        if bytes.len() > limit {
            return;
        }
        while self.size + bytes.len() > limit {
            let Some(old) = self.order.pop_front() else {
                break;
            };
            self.size -= self.data.remove(&old).unwrap().len();
        }
        self.size += bytes.len();
        self.order.push_back(key.clone());
        self.data.insert(key, bytes);
    }
}

pub(super) struct Navigation {
    pub title: adw::WindowTitle,
    pub filters: gtk4::Box,
    pub archive: gtk4::ToggleButton,
    pub search: gtk4::SearchEntry,
    pub find: gtk4::SearchEntry,
    pub more: gtk4::Button,
    pub updating: Cell<bool>,
    pub rendering: Cell<bool>,
    pub typing: Cell<u64>,
    cursors: RefCell<[Option<Cursor>; 2]>,
    loading: [Cell<bool>; 2],
    displayed: RefCell<HashMap<String, Conv>>,
    pub thread_rows: RefCell<HashMap<String, Rendered>>,
}

pub(super) struct Rendered {
    msg: Option<Msg>,
    quoted: Option<String>,
    row: gtk4::ListBoxRow,
}

impl Navigation {
    pub fn new() -> Self {
        let filters = gtk4::Box::builder()
            .spacing(6)
            .margin_start(8)
            .margin_end(8)
            .margin_bottom(6)
            .build();
        let search = gtk4::SearchEntry::builder()
            .placeholder_text("Search chats")
            .hexpand(true)
            .width_chars(8)
            .build();
        let archive = gtk4::ToggleButton::builder()
            .icon_name("folder-symbolic")
            .tooltip_text("Show archived conversations")
            .build();
        filters.append(&search);
        filters.append(&archive);
        Self {
            filters,
            archive,
            search,
            title: adw::WindowTitle::new("Bubo", ""),
            find: gtk4::SearchEntry::builder()
                .placeholder_text("Filter loaded messages")
                .visible(false)
                .margin_start(12)
                .margin_end(12)
                .build(),
            more: gtk4::Button::builder()
                .label("Load more chats")
                .visible(false)
                .build(),
            updating: Default::default(),
            rendering: Default::default(),
            typing: Default::default(),
            cursors: Default::default(),
            loading: Default::default(),
            displayed: Default::default(),
            thread_rows: Default::default(),
        }
    }
}

// Reuse rows in place. Removing obsolete rows first lets a prepend or deletion
// shift the following widgets naturally, without unparenting the rest of them.
fn reconcile(list: &gtk4::ListBox, desired: &[gtk4::ListBoxRow]) {
    let keep: HashSet<_> = desired.iter().collect();
    let mut child = list.first_child();
    while let Some(widget) = child {
        child = widget.next_sibling();
        if let Ok(row) = widget.downcast::<gtk4::ListBoxRow>()
            && !keep.contains(&row)
        {
            list.remove(&row);
        }
    }
    for (i, row) in desired.iter().enumerate() {
        if row.parent().is_some() {
            if row.index() == i as i32 {
                continue;
            }
            list.remove(row);
        }
        list.insert(row, i as i32);
    }
}

impl ChatsView {
    pub(super) fn restore_subtitle(&self) {
        let st = self.st.borrow();
        if let Some(c) = st.convs.iter().find(|c| Some(&c.id) == st.current.as_ref()) {
            self.thread_title
                .set_subtitle(if c.is_rcs { "RCS" } else { "SMS/MMS" });
        }
    }

    pub(super) fn connect_navigation(self: &Rc<Self>, group: &gtk4::gio::SimpleActionGroup) {
        let weak = Rc::downgrade(self);
        self.nav.archive.connect_toggled(move |b| {
            if let Some(me) = weak.upgrade() {
                me.rebuild_list();
                me.load_page(b.is_active(), false);
            }
        });
        let weak = Rc::downgrade(self);
        self.nav.more.connect_clicked(move |_| {
            if let Some(me) = weak.upgrade() {
                me.load_page(me.nav.archive.is_active(), true);
            }
        });
        let weak = Rc::downgrade(self);
        self.nav.search.connect_changed(move |_| {
            if let Some(me) = weak.upgrade() {
                me.rebuild_list();
            }
        });
        let weak = Rc::downgrade(self);
        self.nav.find.connect_search_changed(move |_| {
            if let Some(me) = weak.upgrade() {
                me.render_thread(ScrollTarget::Bottom);
            }
        });
        let archive = gtk4::gio::SimpleAction::new("archive", Some(glib::VariantTy::STRING));
        let weak = Rc::downgrade(self);
        archive.connect_activate(move |_, v| {
            let (Some(me), Some(id)) = (weak.upgrade(), v.and_then(|v| v.get::<String>())) else {
                return;
            };
            let Some(target) = me
                .st
                .borrow()
                .convs
                .iter()
                .find(|c| c.id == id)
                .map(|c| !c.archived)
            else {
                return;
            };
            let (client, cid) = (me.client.clone(), id.clone());
            glib::spawn_future_local(async move {
                match crate::rt::handle()
                    .spawn(async move { client.set_archived(&cid, target).await })
                    .await
                {
                    Ok(Ok(())) => {
                        if let Some(c) = me.st.borrow_mut().convs.iter_mut().find(|c| c.id == id) {
                            c.archived = target;
                        }
                        me.rebuild_list();
                    }
                    _ => me
                        .toast
                        .add_toast(adw::Toast::new("Could not update archive")),
                }
            });
        });
        group.add_action(&archive);
        let keys = gtk4::EventControllerKey::builder()
            .propagation_phase(gtk4::PropagationPhase::Capture)
            .build();
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, mods| {
            use gtk4::gdk::{Key, ModifierType as Mod};
            let Some(me) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            match key {
                Key::k if mods.contains(Mod::CONTROL_MASK) => {
                    me.widget.set_show_content(false);
                    me.nav.search.grab_focus();
                }
                Key::f if mods.contains(Mod::CONTROL_MASK) && me.st.borrow().current.is_some() => {
                    me.widget.set_show_content(true);
                    me.nav.find.set_visible(true);
                    me.nav.find.grab_focus();
                }
                Key::n if mods.contains(Mod::CONTROL_MASK) => me.show_new_chat(),
                Key::Escape if me.nav.find.is_visible() => {
                    me.nav.find.set_text("");
                    me.nav.find.set_visible(false);
                    me.entry.grab_focus();
                }
                Key::Escape if !me.nav.search.text().is_empty() => me.nav.search.set_text(""),
                Key::Up | Key::Down if mods.contains(Mod::ALT_MASK) => {
                    let i = me.list.selected_row().map_or(-1, |r| r.index());
                    if let Some(row) = me
                        .list
                        .row_at_index((i + if key == Key::Up { -1 } else { 1 }).max(0))
                    {
                        me.list.select_row(Some(&row));
                    }
                }
                _ => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        });
        self.widget.add_controller(keys);
    }

    pub(super) fn load_page(self: &Rc<Self>, archived: bool, more: bool) {
        let i = archived as usize;
        if self.nav.loading[i].replace(true) {
            return;
        }
        let cursor = if more {
            self.nav.cursors.borrow()[i].clone()
        } else {
            None
        };
        let folder = if archived {
            Folder::Archive
        } else {
            Folder::Inbox
        };
        let c = self.client.clone();
        let me = self.clone();
        self.nav.more.set_sensitive(false);
        glib::spawn_future_local(async move {
            let previous = cursor.clone();
            let result = crate::rt::handle()
                .spawn(async move { c.conversation_page(PAGE, folder, cursor).await })
                .await;
            me.nav.loading[i].set(false);
            match result {
                Ok(Ok(r)) => {
                    me.nav.cursors.borrow_mut()[i] = r.cursor.filter(|cur| {
                        Some(cur) != previous.as_ref() && !r.conversations.is_empty()
                    });
                    for proto in &r.conversations {
                        let mut conv = Conv::from_proto(proto);
                        conv.archived |= archived;
                        me.upsert_conv(conv);
                    }
                    me.fetch_avatars();
                    if !archived {
                        for c in &r.conversations {
                            me.screen_backlog(&c.conversation_id);
                        }
                    }
                }
                _ => me
                    .toast
                    .add_toast(adw::Toast::new("Could not load conversations")),
            }
            me.rebuild_list();
        });
    }

    pub(super) fn rebuild_list(&self) {
        let st = self.st.borrow();
        let archived = self.nav.archive.is_active();
        let i = archived as usize;
        self.nav
            .more
            .set_visible(self.nav.cursors.borrow()[i].is_some());
        self.nav.more.set_sensitive(!self.nav.loading[i].get());
        let unread = st.convs.iter().filter(|c| !c.archived && c.unread).count();
        self.nav
            .title
            .set_title(if archived { "Archived" } else { "Bubo" });
        self.nav.title.set_subtitle(&if unread > 0 {
            format!("{unread} unread chats")
        } else {
            String::new()
        });
        self.win.set_title(Some(&if unread > 0 {
            format!("({unread}) Bubo")
        } else {
            "Bubo".into()
        }));
        let query = self.nav.search.text().trim().to_lowercase();
        let mut rows = HashMap::new();
        let mut ordered = Vec::new();
        let mut displayed = self.nav.displayed.take();
        for c in &st.convs {
            if c.archived != archived
                || !(query.is_empty()
                    || c.name.to_lowercase().contains(&query)
                    || c.snippet.to_lowercase().contains(&query)
                    || c.members
                        .iter()
                        .any(|m| m.name.to_lowercase().contains(&query)))
            {
                continue;
            }
            let row = st
                .rows
                .get(&c.id)
                .filter(|_| displayed.get(&c.id) == Some(c))
                .cloned()
                .unwrap_or_else(|| conv_row(c, &self.avatars.borrow()));
            displayed.insert(c.id.clone(), c.clone());
            ordered.push(row.clone());
            rows.insert(c.id.clone(), row);
        }
        displayed.retain(|k, _| rows.contains_key(k));
        self.nav.displayed.replace(displayed);
        let selected = st.current.as_ref().and_then(|id| rows.get(id)).cloned();
        drop(st);
        self.nav.updating.set(true);
        reconcile(&self.list, &ordered);
        self.st.borrow_mut().rows = rows;
        if let Some(row) = selected {
            self.list.select_row(Some(&row));
        }
        self.nav.updating.set(false);
        self.side_stack
            .set_visible_child_name(if ordered.is_empty() { "empty" } else { "list" });
    }

    pub(super) fn render_thread(self: &Rc<Self>, target: ScrollTarget) {
        let st = self.st.borrow();
        let Some(cur) = &st.current else { return };
        let Some(msgs) = st.messages.get(cur) else {
            return;
        };
        self.scroll_target.set(target);
        self.nav.rendering.set(true);
        let conv = st.convs.iter().find(|c| &c.id == cur);
        let group = conv.is_some_and(|c| c.is_group);
        let ids = conv.map(|c| c.self_ids.as_slice()).unwrap_or_default();
        let query = self.nav.find.text().trim().to_lowercase();
        let mut old = self.nav.thread_rows.take();
        let mut rows = HashMap::new();
        let mut ordered = Vec::new();
        if query.is_empty() && st.cursors.get(cur).is_some_and(Option::is_some) {
            let row = old.remove("spinner").map(|r| r.row).unwrap_or_else(|| {
                let spinner = adw::Spinner::builder()
                    .width_request(24)
                    .height_request(24)
                    .margin_top(8)
                    .margin_bottom(8)
                    .halign(gtk4::Align::Center)
                    .build();
                gtk4::ListBoxRow::builder()
                    .child(&spinner)
                    .activatable(false)
                    .selectable(false)
                    .build()
            });
            ordered.push(row.clone());
            rows.insert(
                "spinner".into(),
                Rendered {
                    msg: None,
                    quoted: None,
                    row,
                },
            );
        }
        let originals: HashMap<_, _> = msgs
            .iter()
            .map(|m| (m.id.as_str(), m.text.as_str()))
            .collect();
        let mut day = String::new();
        for m in msgs {
            if !query.is_empty() && !m.text.to_lowercase().contains(&query) {
                continue;
            }
            let date = glib::DateTime::from_unix_local(m.ts / 1_000_000)
                .ok()
                .and_then(|d| d.format("%a, %e %b %Y").ok())
                .unwrap_or_default()
                .to_string();
            if date != day {
                day = date;
                let key = format!("date-{day}");
                let row = old.remove(&key).map(|r| r.row).unwrap_or_else(|| {
                    let label = gtk4::Label::builder()
                        .label(&day)
                        .css_classes(["caption", "dim-label"])
                        .margin_top(8)
                        .build();
                    gtk4::ListBoxRow::builder()
                        .child(&label)
                        .activatable(false)
                        .selectable(false)
                        .build()
                });
                ordered.push(row.clone());
                rows.insert(
                    key,
                    Rendered {
                        msg: None,
                        quoted: None,
                        row,
                    },
                );
            }
            let key = format!("msg-{}", m.id);
            let quoted = m
                .reply_to
                .as_deref()
                .and_then(|id| originals.get(id))
                .copied();
            let rendered = old
                .remove(&key)
                .filter(|r| r.msg.as_ref() == Some(m) && r.quoted.as_deref() == quoted)
                .unwrap_or_else(|| Rendered {
                    msg: Some(m.clone()),
                    quoted: quoted.map(str::to_owned),
                    row: self.bubble(m, group, ids, quoted),
                });
            ordered.push(rendered.row.clone());
            rows.insert(key, rendered);
        }
        drop(st);
        self.nav.thread_rows.replace(rows);
        reconcile(&self.thread, &ordered);
        self.nav.rendering.set(false);
        self.content_stack.set_visible_child_name("thread");
        self.apply_scroll_target();
    }
}

#[test]
fn cache_evicts_least_recently_used() {
    let mut cache = MediaCache::default();
    for k in ["a", "b"] {
        cache.store(k.into(), Rc::new(vec![1; 4]), 8);
    }
    cache.get("a");
    cache.store("c".into(), Rc::new(vec![0; 4]), 8);
    assert!(cache.get("b").is_none());
    assert_eq!(cache.size, 8);
}

#[test]
#[ignore = "requires an isolated GTK display and temporary XDG directories"]
fn synthetic_chat_switch_and_updates() {
    adw::init().unwrap();
    let win = adw::ApplicationWindow::builder().build();
    let (client, events) = Client::new(crate::gm::auth::AuthData::new()).unwrap();
    let view = Rc::new(ChatsView::new(&win, client, events));
    let actions = gtk4::gio::SimpleActionGroup::new();
    view.connect_navigation(&actions);
    view.build_gif_picker();
    for id in ["first", "second", "archive"] {
        let mut c = Conv::from_proto(&Default::default());
        c.id = id.into();
        c.name = id.into();
        c.pinned = id == "second";
        c.archived = id == "archive";
        view.upsert_conv(c);
        let mut st = view.st.borrow_mut();
        st.cursors.insert(id.into(), None);
        st.messages.insert(id.into(), vec![]);
    }
    view.rebuild_list();
    let row = view.st.borrow().rows["second"].clone();
    assert_eq!(row.index(), 0);
    assert_eq!(view.st.borrow().rows.len(), 2);
    view.open("first");
    view.entry.buffer().set_text("private");
    view.stage_attachment("first", vec![1], "file".into(), "text/plain".into(), None);
    let loading = view.begin_staging("first");
    view.send_current();
    assert_eq!(view.entry_text(), "private");
    drop(loading);
    view.open("second");
    assert!(view.entry_text().is_empty());
    assert!(view.pending.borrow().is_empty());
    view.stage_attachment("first", vec![2], "late".into(), "text/plain".into(), None);
    assert!(view.pending.borrow().is_empty());
    view.open("first");
    assert_eq!(view.entry_text(), "private");
    assert_eq!(view.pending.borrow().len(), 2);
    let mut m = Msg::from_proto(&Default::default());
    m.conversation_id = "first".into();
    m.ts = glib::real_time();
    m.id = "one".into();
    m.text = "🔥".into();
    view.push_message(m.clone(), false);
    let original = view.thread.row_at_index(1).unwrap();
    m.id = "two".into();
    m.text = "https://example.com".into();
    m.reply_to = Some("one".into());
    m.tmp_id = "tmp".into();
    m.local = Some(Delivery::Unknown);
    view.push_message(m.clone(), false);
    m.id = "echo".into();
    m.local = None;
    view.push_message(m, false);
    assert_eq!(view.st.borrow().messages["first"].len(), 2);
    assert_eq!(view.thread.row_at_index(1).unwrap(), original);
    view.nav.find.set_text("example");
    view.render_thread(ScrollTarget::Bottom);
    assert!(view.thread.row_at_index(2).is_none());
    view.nav.search.set_text("second");
    assert_eq!(view.st.borrow().rows["second"], row);
    assert_eq!(view.st.borrow().rows.len(), 1);
    let weak = Rc::downgrade(&view);
    drop(view);
    assert!(weak.upgrade().is_none());
}
