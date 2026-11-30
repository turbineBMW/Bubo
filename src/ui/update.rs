//! Modal dialog that pulls `main`, runs `./install.sh`, streams live output, and offers
//! Retry or Restart when done.

use crate::update::{Update, restart_binary, request_restart, strip_ansi, update_command};
use adw::prelude::*;
use gtk4::glib;
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use tokio::io::AsyncReadExt as _;

enum RunnerEvent {
    Chunk(String),
    Exited(Option<i32>),
    SpawnFailed(String),
}

struct UpdateDialog {
    dialog: adw::Dialog,
    win: adw::ApplicationWindow,
    repo: PathBuf,
    remote_name: String,
    remote_sha: String,
    buffer: gtk4::TextBuffer,
    scroll: gtk4::ScrolledWindow,
    status_box: gtk4::Box,
    actions_box: gtk4::Box,
    cancel: RefCell<Option<tokio::sync::oneshot::Sender<()>>>,
    run_id: Cell<u64>,
    on_installed: Rc<dyn Fn(String)>,
}

/// Open the update modal and immediately start pulling `main` and running `./install.sh`.
pub fn present(
    win: &adw::ApplicationWindow,
    repo: PathBuf,
    update: Update,
    on_installed: impl Fn(String) + 'static,
) {
    let dialog = adw::Dialog::builder()
        .title("Update Bubo")
        .content_width(760)
        .content_height(480)
        .can_close(false)
        .build();

    let header = adw::HeaderBar::builder()
        .show_end_title_buttons(false)
        .show_start_title_buttons(false)
        .title_widget(&adw::WindowTitle::new("Update Bubo", ""))
        .build();

    let buffer = gtk4::TextBuffer::new(None);
    let view = gtk4::TextView::builder()
        .buffer(&buffer)
        .editable(false)
        .cursor_visible(false)
        .monospace(true)
        .wrap_mode(gtk4::WrapMode::WordChar)
        .top_margin(10)
        .bottom_margin(10)
        .left_margin(12)
        .right_margin(12)
        .build();
    let scroll = gtk4::ScrolledWindow::builder()
        .child(&view)
        .vexpand(true)
        .hexpand(true)
        .css_classes(["bubo-update-log"])
        .build();

    let status_box = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(8)
        .valign(gtk4::Align::Center)
        .hexpand(true)
        .build();
    let actions_box = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(8)
        .valign(gtk4::Align::Center)
        .build();
    let footer = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(12)
        .build();
    footer.append(&status_box);
    footer.append(&actions_box);

    let body = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(12)
        .margin_start(16)
        .margin_end(16)
        .margin_top(4)
        .margin_bottom(16)
        .build();
    body.append(&scroll);
    body.append(&footer);

    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&body));
    dialog.set_child(Some(&toolbar));

    let state = Rc::new(UpdateDialog {
        dialog: dialog.clone(),
        win: win.clone(),
        repo,
        remote_name: update.remote_name,
        remote_sha: update.remote_sha,
        buffer,
        scroll,
        status_box,
        actions_box,
        cancel: RefCell::new(None),
        run_id: Cell::new(0),
        on_installed: Rc::new(on_installed),
    });

    {
        let st = state.clone();
        dialog.connect_closed(move |_| {
            st.cancel_running();
        });
    }

    state.start();
    dialog.present(Some(win));
}

impl UpdateDialog {
    fn cancel_running(&self) {
        if let Some(tx) = self.cancel.borrow_mut().take() {
            let _ = tx.send(());
        }
    }

    fn close(&self) {
        self.cancel_running();
        self.dialog.set_can_close(true);
        self.dialog.force_close();
    }

    fn start(self: &Rc<Self>) {
        self.cancel_running();
        let id = self.run_id.get().wrapping_add(1);
        self.run_id.set(id);
        self.buffer.set_text("");
        self.dialog.set_can_close(false);
        self.set_running_ui();

        let (tx, rx) = async_channel::unbounded::<RunnerEvent>();
        let (cancel_tx, mut cancel_rx) = tokio::sync::oneshot::channel::<()>();
        *self.cancel.borrow_mut() = Some(cancel_tx);

        let repo = self.repo.clone();
        let remote = self.remote_name.clone();
        crate::rt::spawn(async move {
            let mut child = match update_command(&repo, &remote).spawn() {
                Ok(child) => child,
                Err(err) => {
                    let _ = tx.send(RunnerEvent::SpawnFailed(format!("{err:#}"))).await;
                    return;
                }
            };

            let stdout_task = child.stdout.take().map(|mut out| {
                let tx = tx.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    while let Ok(n) = out.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let chunk = String::from_utf8_lossy(&buf[..n]).into_owned();
                        if tx.send(RunnerEvent::Chunk(chunk)).await.is_err() {
                            break;
                        }
                    }
                })
            });
            let stderr_task = child.stderr.take().map(|mut err| {
                let tx = tx.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    while let Ok(n) = err.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let chunk = String::from_utf8_lossy(&buf[..n]).into_owned();
                        if tx.send(RunnerEvent::Chunk(chunk)).await.is_err() {
                            break;
                        }
                    }
                })
            });

            let status = tokio::select! {
                res = child.wait() => Some(res),
                _ = &mut cancel_rx => {
                    let _ = child.start_kill();
                    let _ = child.wait().await;
                    None
                }
            };

            if let Some(t) = stdout_task {
                let _ = t.await;
            }
            if let Some(t) = stderr_task {
                let _ = t.await;
            }

            if let Some(res) = status {
                match res {
                    Ok(s) => {
                        let _ = tx.send(RunnerEvent::Exited(s.code())).await;
                    }
                    Err(err) => {
                        let _ = tx.send(RunnerEvent::SpawnFailed(format!("{err:#}"))).await;
                    }
                }
            }
        });

        let me = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Ok(ev) = rx.recv().await {
                let Some(me) = me.upgrade() else { return };
                if me.run_id.get() != id {
                    return;
                }
                match ev {
                    RunnerEvent::Chunk(text) => me.append_output(&text),
                    RunnerEvent::Exited(Some(0)) => {
                        me.cancel.borrow_mut().take();
                        me.dialog.set_can_close(true);
                        (me.on_installed)(me.remote_sha.clone());
                        me.set_succeeded_ui();
                        return;
                    }
                    RunnerEvent::Exited(code) => {
                        me.cancel.borrow_mut().take();
                        me.dialog.set_can_close(true);
                        me.set_failed_ui(code);
                        return;
                    }
                    RunnerEvent::SpawnFailed(msg) => {
                        me.cancel.borrow_mut().take();
                        me.dialog.set_can_close(true);
                        me.append_output(&format!("Could not start update: {msg}\n"));
                        me.set_spawn_failed_ui();
                        return;
                    }
                }
            }
        });
    }

    fn append_output(&self, raw: &str) {
        let adj = self.scroll.vadjustment();
        let stick = adj.upper() - adj.page_size() - adj.value() <= 40.0;

        let clean = strip_ansi(raw);
        append_terminal_text(&self.buffer, &clean);

        if stick {
            let adj = self.scroll.vadjustment();
            glib::idle_add_local_once(move || {
                adj.set_value((adj.upper() - adj.page_size()).max(0.0));
            });
        }
    }

    fn clear_footer(&self) {
        while let Some(child) = self.status_box.first_child() {
            self.status_box.remove(&child);
        }
        while let Some(child) = self.actions_box.first_child() {
            self.actions_box.remove(&child);
        }
    }

    fn set_running_ui(self: &Rc<Self>) {
        self.clear_footer();
        let spinner = adw::Spinner::new();
        spinner.set_size_request(16, 16);
        let label = gtk4::Label::builder()
            .label("Pulling main and running install.sh…")
            .css_classes(["dim-label"])
            .xalign(0.0)
            .build();
        self.status_box.append(&spinner);
        self.status_box.append(&label);

        let close = gtk4::Button::builder().label("Close").build();
        let me = self.clone();
        close.connect_clicked(move |_| me.close());
        self.actions_box.append(&close);
    }

    fn set_succeeded_ui(self: &Rc<Self>) {
        self.clear_footer();
        let icon = gtk4::Image::builder()
            .icon_name("emblem-ok-symbolic")
            .css_classes(["success"])
            .build();
        let label = gtk4::Label::builder()
            .label("Update installed. Restart Bubo to use the new version.")
            .css_classes(["success"])
            .xalign(0.0)
            .wrap(true)
            .build();
        self.status_box.append(&icon);
        self.status_box.append(&label);

        let later = gtk4::Button::builder().label("Later").css_classes(["flat"]).build();
        {
            let me = self.clone();
            later.connect_clicked(move |_| me.close());
        }
        let restart = gtk4::Button::builder()
            .label("Restart Bubo")
            .css_classes(["suggested-action"])
            .build();
        {
            let me = self.clone();
            restart.connect_clicked(move |_| me.restart());
        }
        self.actions_box.append(&later);
        self.actions_box.append(&restart);
    }

    fn set_failed_ui(self: &Rc<Self>, code: Option<i32>) {
        self.clear_footer();
        let text = match code {
            Some(code) => format!("Update failed (exit code {code})."),
            None => "Update failed.".into(),
        };
        let icon = gtk4::Image::builder()
            .icon_name("dialog-warning-symbolic")
            .css_classes(["error"])
            .build();
        let label = gtk4::Label::builder()
            .label(&text)
            .css_classes(["error"])
            .xalign(0.0)
            .build();
        self.status_box.append(&icon);
        self.status_box.append(&label);

        let retry = gtk4::Button::builder().label("Retry").build();
        {
            let me = self.clone();
            retry.connect_clicked(move |_| me.start());
        }
        let close = gtk4::Button::builder().label("Close").css_classes(["flat"]).build();
        {
            let me = self.clone();
            close.connect_clicked(move |_| me.close());
        }
        self.actions_box.append(&retry);
        self.actions_box.append(&close);
    }

    fn set_spawn_failed_ui(self: &Rc<Self>) {
        self.clear_footer();
        let icon = gtk4::Image::builder()
            .icon_name("dialog-warning-symbolic")
            .css_classes(["error"])
            .build();
        let label = gtk4::Label::builder()
            .label("Could not start the update.")
            .css_classes(["error"])
            .xalign(0.0)
            .build();
        self.status_box.append(&icon);
        self.status_box.append(&label);

        let retry = gtk4::Button::builder().label("Retry").build();
        {
            let me = self.clone();
            retry.connect_clicked(move |_| me.start());
        }
        let close = gtk4::Button::builder().label("Close").css_classes(["flat"]).build();
        {
            let me = self.clone();
            close.connect_clicked(move |_| me.close());
        }
        self.actions_box.append(&retry);
        self.actions_box.append(&close);
    }

    fn restart(&self) {
        let Some(binary) = restart_binary() else {
            self.append_output("\nCould not find the Bubo binary to restart.\n");
            return;
        };
        let Some(app) = self.win.application() else { return };
        request_restart(binary);
        self.dialog.set_can_close(true);
        self.dialog.force_close();
        app.quit();
    }
}

/// Append `text` to `buffer`, normalizing `\r\n` and letting bare `\r` overwrite the current
/// line so git/cargo progress output stays readable.
fn append_terminal_text(buffer: &gtk4::TextBuffer, text: &str) {
    let normalized = text.replace("\r\n", "\n");
    let mut parts = normalized.split('\r');
    if let Some(first) = parts.next()
        && !first.is_empty()
    {
        let mut end = buffer.end_iter();
        buffer.insert(&mut end, first);
    }
    for part in parts {
        let mut line_start = buffer.end_iter();
        line_start.set_line_offset(0);
        let mut end = buffer.end_iter();
        buffer.delete(&mut line_start, &mut end);
        if !part.is_empty() {
            buffer.insert(&mut end, part);
        }
    }
}
