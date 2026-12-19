use super::*;

#[derive(Default)]
pub(super) struct Draft {
    pub text: String,
    pub items: Vec<Pending>,
}

#[derive(Clone)]
pub(super) struct Part {
    pub cid: String,
    pid: String,
    body: Arc<Body>,
}

enum Body {
    Text(String),
    File(Vec<u8>, String, String, Option<crate::gif::Gif>),
}

pub(super) struct Staging(std::rc::Weak<ChatsView>, String);
impl Drop for Staging {
    fn drop(&mut self) {
        if let Some(view) = self.0.upgrade() {
            let mut counts = view.staging.borrow_mut();
            if let Some(count) = counts.get_mut(&self.1) {
                *count -= 1;
                if *count == 0 {
                    counts.remove(&self.1);
                }
            }
        }
    }
}

impl ChatsView {
    pub(super) fn begin_staging(self: &Rc<Self>, cid: &str) -> Staging {
        *self.staging.borrow_mut().entry(cid.into()).or_default() += 1;
        Staging(Rc::downgrade(self), cid.into())
    }

    pub(super) fn take_tray(&self) -> Vec<Pending> {
        let items = self.pending.take();
        for item in &items {
            self.pending_box.remove(&item.tile);
        }
        self.pending_box.set_visible(false);
        items
    }

    pub(super) fn switch_draft(&self, id: &str) {
        let current = self.st.borrow().current.clone();
        if current.as_deref() == Some(id) {
            return;
        }
        if let Some(old) = current {
            let draft = Draft {
                text: self.entry_text(),
                items: self.take_tray(),
            };
            if !draft.text.is_empty() && self.widget.parent().is_some() {
                self.stop_typing(old.clone());
            }
            if !draft.text.is_empty() || !draft.items.is_empty() {
                self.drafts.borrow_mut().insert(old, draft);
            }
        }
        let draft = self.drafts.borrow_mut().remove(id).unwrap_or_default();
        self.restoring.set(true);
        self.entry.buffer().set_text(&draft.text);
        self.cursor.snap();
        self.restoring.set(false);
        for item in &draft.items {
            self.pending_box.append(&item.tile);
        }
        self.pending_box.set_visible(!draft.items.is_empty());
        self.pending.replace(draft.items);
    }

    pub(super) fn pick_and_send(self: &Rc<Self>) {
        let Some(cid) = self.st.borrow().current.clone() else {
            return;
        };
        let me = self.clone();
        glib::spawn_future_local(async move {
            let dialog = gtk4::FileDialog::builder().title("Attach a file").build();
            let Ok(file) = dialog.open_future(Some(&me.win)).await else {
                return;
            };
            let Some(path) = file.path() else { return };
            let _staging = me.begin_staging(&cid);
            let name = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            match file.load_bytes_future().await {
                Ok((bytes, _)) => {
                    let mime = gtk4::gio::content_type_guess(Some(&name), Some(bytes.as_ref()))
                        .0
                        .to_string();
                    me.stage_attachment(&cid, bytes.to_vec(), name, mime, None);
                }
                Err(e) => me
                    .toast
                    .add_toast(adw::Toast::new(&format!("Could not read file: {e}"))),
            }
        });
    }

    pub(super) fn send_gif(self: &Rc<Self>, gif: crate::gif::Gif) {
        let Some(cid) = self.st.borrow().current.clone() else {
            return;
        };
        let me = self.clone();
        let staging = self.begin_staging(&cid);
        me.toast.add_toast(adw::Toast::new("Loading GIF…"));
        glib::spawn_future_local(async move {
            let _staging = staging;
            let result = crate::rt::handle()
                .spawn(async move {
                    crate::gif::download(&gif.url)
                        .await
                        .map(|bytes| (bytes, gif))
                })
                .await;
            match result {
                Ok(Ok((bytes, gif))) => me.stage_attachment(
                    &cid,
                    bytes,
                    "animation.gif".into(),
                    "image/gif".into(),
                    Some(gif),
                ),
                _ => me.toast.add_toast(adw::Toast::new("Could not load GIF")),
            }
        });
    }

    pub(super) fn send_current(self: &Rc<Self>) {
        let conv = {
            let st = self.st.borrow();
            st.convs
                .iter()
                .find(|c| Some(&c.id) == st.current.as_ref() && !c.read_only)
                .cloned()
        };
        let Some(conv) = conv else { return };
        if self.staging.borrow().contains_key(&conv.id) {
            self.toast.add_toast(adw::Toast::new(
                "Wait for the attachment to finish loading, then send.",
            ));
            return;
        }
        if !self.nav.find.text().is_empty() {
            self.nav.find.set_text("");
        }
        let text = self.entry_text();
        let mut bodies: Vec<_> = self
            .take_tray()
            .into_iter()
            .map(|p| Body::File(p.data, p.name, p.mime, p.gif))
            .collect();
        if !text.trim().is_empty() {
            bodies.push(Body::Text(text));
        }
        if bodies.is_empty() {
            return;
        }
        self.clear_entry();
        let mut queue = Vec::new();
        for body in bodies {
            let tmp = uuid::Uuid::new_v4().to_string();
            let mut msg = Msg::from_proto(&Default::default());
            msg.id = format!("local-{tmp}");
            msg.tmp_id = tmp.clone();
            msg.conversation_id = conv.id.clone();
            msg.from_me = true;
            msg.ts = glib::real_time();
            msg.local = Some(Delivery::Queued);
            msg.text = match &body {
                Body::Text(text) => text.clone(),
                Body::File(_, name, ..) => format!("📎 {name}"),
            };
            self.outgoing.borrow_mut().insert(
                tmp.clone(),
                Part {
                    cid: conv.id.clone(),
                    pid: conv.default_outgoing_id.clone(),
                    body: Arc::new(body),
                },
            );
            self.push_message(msg, false);
            queue.push(tmp);
        }
        self.run_queue(queue);
    }

    fn update_delivery(self: &Rc<Self>, cid: &str, tmp: &str, state: Delivery) {
        let mut st = self.st.borrow_mut();
        let Some(m) = st
            .messages
            .get_mut(cid)
            .and_then(|ms| ms.iter_mut().find(|m| m.tmp_id == tmp && m.local.is_some()))
        else {
            return;
        };
        m.local = Some(state);
        let visible = st.current.as_deref() == Some(cid);
        drop(st);
        if visible {
            self.render_thread(self.scroll_target.get());
        }
    }

    fn run_queue(self: &Rc<Self>, queue: Vec<String>) {
        let me = self.clone();
        glib::spawn_future_local(async move {
            let mut stopped = false;
            for tmp in queue {
                let Some(part) = me.outgoing.borrow().get(&tmp).cloned() else {
                    continue;
                };
                let cid = &part.cid;
                if me.events.is_closed() {
                    return;
                }
                if stopped
                    || !me
                        .st
                        .borrow()
                        .convs
                        .iter()
                        .any(|c| &c.id == cid && !c.read_only)
                {
                    me.update_delivery(cid, &tmp, Delivery::Failed);
                    continue;
                }
                let client = me.client.clone();
                let id = tmp.clone();
                let p = part.clone();
                me.update_delivery(
                    cid,
                    &tmp,
                    match &*p.body {
                        Body::File(..) => Delivery::Uploading,
                        _ => Delivery::Sending,
                    },
                );
                let result = crate::rt::handle()
                    .spawn(async move {
                        match &*p.body {
                            Body::Text(t) => client.send_text_id(&p.cid, &p.pid, t, None, id).await,
                            Body::File(bytes, name, mime, _) => {
                                let media = match client.upload_media(bytes, name, mime).await {
                                    Ok(media) => media,
                                    Err(_) => return Delivery::Failed,
                                };
                                client.send_media(&p.cid, &p.pid, media, id).await
                            }
                        }
                        .map_or_else(
                            |e| {
                                if e.is::<crate::gm::client::Rejected>() {
                                    Delivery::Failed
                                } else {
                                    Delivery::Unknown
                                }
                            },
                            |_| Delivery::Accepted,
                        )
                    })
                    .await
                    .unwrap_or(Delivery::Unknown);
                if result == Delivery::Accepted {
                    if let Body::File(_, _, _, Some(gif)) = &*part.body {
                        crate::gif::remember(gif);
                    }
                    me.outgoing.borrow_mut().remove(&tmp);
                } else if me.outgoing.borrow().contains_key(&tmp) {
                    stopped = true;
                }
                me.update_delivery(cid, &tmp, result);
            }
        });
    }

    pub(super) fn recovery_actions(self: &Rc<Self>, msg: &Msg, col: &gtk4::Box) {
        if msg.local.is_none()
            && msg.from_me
            && !msg.id.is_empty()
            && presentation::retryable(msg.status)
        {
            let retry = gtk4::Button::with_label("Retry on phone");
            let (weak, id, cid) = (
                Rc::downgrade(self),
                msg.id.clone(),
                msg.conversation_id.clone(),
            );
            retry.connect_clicked(move |button| {
                let Some(me) = weak.upgrade() else { return };
                if !me
                    .st
                    .borrow()
                    .convs
                    .iter()
                    .any(|c| c.id == cid && !c.read_only)
                {
                    return;
                }
                button.set_sensitive(false);
                let (client, id) = (me.client.clone(), id.clone());
                glib::spawn_future_local(async move {
                    let result = crate::rt::handle()
                        .spawn(async move { client.resend(id).await })
                        .await;
                    let text = if matches!(result, Ok(Ok(()))) {
                        "Retry requested. Check the phone for delivery status."
                    } else {
                        "Retry could not be confirmed. Check the phone before sending again."
                    };
                    me.toast.add_toast(adw::Toast::new(text));
                });
            });
            col.append(&retry);
            return;
        }
        if !matches!(msg.local, Some(Delivery::Failed | Delivery::Unknown)) {
            return;
        }
        let bar = gtk4::Box::new(gtk4::Orientation::Horizontal, 4);
        for retry in [true, false] {
            let button = gtk4::Button::with_label(if retry { "Retry" } else { "Discard" });
            let weak = Rc::downgrade(self);
            let (tmp, cid, unknown) = (
                msg.tmp_id.clone(),
                msg.conversation_id.clone(),
                msg.local == Some(Delivery::Unknown),
            );
            button.connect_clicked(move |_| {
                let Some(me) = weak.upgrade() else { return };
                if !retry {
                    me.outgoing.borrow_mut().remove(&tmp);
                    if let Some(ms) = me.st.borrow_mut().messages.get_mut(&cid) {
                        ms.retain(|m| m.tmp_id != tmp || m.local.is_none());
                    }
                    me.render_thread(me.scroll_target.get());
                    return;
                }
                let tmp = tmp.clone();
                let cid = cid.clone();
                glib::spawn_future_local(async move {
                    if unknown {
                        let dlg = adw::AlertDialog::new(
                            Some("Send again?"),
                            Some("Delivery is unknown. Sending again could create a duplicate."),
                        );
                        dlg.add_responses(&[("cancel", "Cancel"), ("retry", "Send again")]);
                        dlg.set_close_response("cancel");
                        if dlg.choose_future(Some(&me.win)).await != "retry" {
                            return;
                        }
                    }
                    let ready = me.st.borrow().messages.get(&cid).is_some_and(|ms| {
                        ms.iter().any(|m| {
                            m.tmp_id == tmp
                                && matches!(m.local, Some(Delivery::Failed | Delivery::Unknown))
                        })
                    });
                    if ready {
                        me.update_delivery(&cid, &tmp, Delivery::Queued);
                        me.run_queue(vec![tmp]);
                    }
                });
            });
            bar.append(&button);
        }
        col.append(&bar);
    }
}
