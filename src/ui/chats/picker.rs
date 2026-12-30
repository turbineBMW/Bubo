use super::*;
use crate::gif::{self, Gif};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Pages {
    generation: Cell<u64>,
    index: Cell<u32>,
    jobs: RefCell<Vec<tokio::task::AbortHandle>>,
}

impl Pages {
    fn cancel(&self) {
        self.generation.set(self.generation.get() + 1);
        for job in self.jobs.take() {
            job.abort();
        }
    }
}

impl ChatsView {
    pub(super) fn build_gif_picker(self: &Rc<Self>) {
        let pop = gtk4::Popover::builder().width_request(372).build();
        pop.set_parent(&self.gif_btn);
        let child = pop.downgrade();
        self.gif_btn.connect_destroy(move |_| {
            if let Some(child) = child.upgrade() {
                child.unparent();
            }
        });
        let search = gtk4::SearchEntry::builder()
            .placeholder_text("Search GIFs")
            .build();
        let grid = gtk4::Grid::builder()
            .row_spacing(4)
            .column_spacing(4)
            .column_homogeneous(true)
            .build();
        let scroll = gtk4::ScrolledWindow::builder()
            .child(&grid)
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .height_request(380)
            .build();
        let status = gtk4::Label::builder()
            .wrap(true)
            .css_classes(["dim-label"])
            .build();
        let favorites = gtk4::ToggleButton::with_label("★ Favorites");
        let prev = gtk4::Button::with_label("Previous");
        let next = gtk4::Button::with_label("Next");
        let bar = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        bar.append(&favorites);
        bar.append(&prev);
        bar.append(&next);
        let col = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
        col.append(&search);
        col.append(&bar);
        col.append(&status);
        col.append(&scroll);
        pop.set_child(Some(&col));
        let pages = Rc::new(Pages::default());
        let load: Rc<dyn Fn(u32)> = {
            let (me, pop, search, favorites, prev, next, scroll, pages) = (
                Rc::downgrade(self),
                pop.downgrade(),
                search.downgrade(),
                favorites.downgrade(),
                prev.downgrade(),
                next.downgrade(),
                scroll.downgrade(),
                pages.clone(),
            );
            Rc::new(move |page| {
                let (
                    Some(me),
                    Some(pop),
                    Some(search),
                    Some(favorites),
                    Some(prev),
                    Some(next),
                    Some(scroll),
                ) = (
                    me.upgrade(),
                    pop.upgrade(),
                    search.upgrade(),
                    favorites.upgrade(),
                    prev.upgrade(),
                    next.upgrade(),
                    scroll.upgrade(),
                )
                else {
                    return;
                };
                if !pop.is_visible() {
                    return;
                }
                pages.cancel();
                pages.index.set(page);
                while let Some(child) = grid.first_child() {
                    grid.remove(&child);
                }
                scroll.vadjustment().set_value(0.);
                prev.set_sensitive(page > 0);
                next.set_sensitive(false);
                let query = search.text().trim().to_owned();
                let stars = favorites.is_active();
                let key = me.settings.borrow().klipy_api_key.clone();
                let generation = pages.generation.get();
                let (pages, grid, status, pop) =
                    (pages.clone(), grid.clone(), status.clone(), pop.downgrade());
                let local = stars || query.is_empty();
                status.set_label("Loading…");
                let job = crate::rt::handle().spawn(async move {
                    let saved = gif::favorites();
                    let result = if local {
                        let mut list = if stars { saved.clone() } else { gif::history() };
                        let more = list.len() > (page as usize + 1) * 45;
                        Ok((
                            list.drain(..).skip(page as usize * 45).take(45).collect(),
                            more,
                        ))
                    } else {
                        gif::search(&key, &query, page).await
                    };
                    (saved, result)
                });
                pages.jobs.borrow_mut().push(job.abort_handle());
                glib::spawn_future_local(async move {
                    let Ok((saved, result)) = job.await else {
                        return;
                    };
                    if generation != pages.generation.get() {
                        return;
                    }
                    match result {
                        Ok((items, more)) => {
                            next.set_sensitive(more);
                            status.set_label(if items.is_empty() {
                                if local && !stars {
                                    "Type to search"
                                } else {
                                    "No GIFs found"
                                }
                            } else if local && !stars {
                                "Recently sent"
                            } else {
                                ""
                            });
                            for (i, g) in items.into_iter().enumerate() {
                                let starred = saved.iter().any(|s| s.url == g.url);
                                let tile = me.gif_tile(g, starred, &pages, pop.clone());
                                grid.attach(&tile, (i % 3) as i32, (i / 3) as i32, 1, 1);
                            }
                        }
                        Err(e) => status.set_label(&e.to_string()),
                    }
                });
            })
        };
        let (refresh, s) = (load.clone(), search.clone());
        pop.connect_show(move |_| {
            s.grab_focus();
            refresh(0);
        });
        let p = pages.clone();
        let tiles = scroll.clone();
        pop.connect_hide(move |_| {
            p.cancel();
            if let Some(grid) = tiles
                .child()
                .and_downcast::<gtk4::Viewport>()
                .and_then(|v| v.child())
                .and_downcast::<gtk4::Grid>()
            {
                while let Some(child) = grid.first_child() {
                    grid.remove(&child);
                }
            }
        });
        let p = pages.clone();
        let refresh = load.clone();
        prev.connect_clicked(move |_| refresh(p.index.get().saturating_sub(1)));
        let p = pages.clone();
        let refresh = load.clone();
        next.connect_clicked(move |_| refresh(p.index.get() + 1));
        let refresh = load.clone();
        favorites.connect_toggled(move |_| refresh(0));
        let f = favorites.downgrade();
        search.connect_search_changed(move |_| {
            if let Some(f) = f.upgrade()
                && f.is_active()
            {
                f.set_active(false);
            } else {
                load(0);
            }
        });
        search.connect_changed(move |_| pages.cancel());
        self.gif_btn.connect_clicked(move |_| pop.popup());
    }

    fn gif_tile(
        self: &Rc<Self>,
        gif: Gif,
        starred: bool,
        pages: &Pages,
        pop: glib::WeakRef<gtk4::Popover>,
    ) -> gtk4::Overlay {
        let pic = gtk4::Picture::builder()
            .content_fit(gtk4::ContentFit::Cover)
            .can_shrink(true)
            .overflow(gtk4::Overflow::Hidden)
            .build();
        pic.set_size_request(106, 106);
        let btn = gtk4::Button::builder()
            .child(&pic)
            .css_classes(["flat", "bubo-gif-tile"])
            .tooltip_text("Attach GIF")
            .build();
        let tile = gtk4::Overlay::builder().child(&btn).build();
        let star = gtk4::ToggleButton::builder()
            .label("★")
            .active(starred)
            .halign(gtk4::Align::End)
            .valign(gtk4::Align::Start)
            .css_classes(["osd", "circular"])
            .tooltip_text("Toggle favorite")
            .build();
        tile.add_overlay(&star);
        let g = gif.clone();
        star.connect_toggled(move |b| {
            if let Err(e) = gif::favorite(&g, b.is_active()) {
                tracing::warn!("Saving favorite: {e}");
            }
        });
        let (still, preview) = (gif.still.clone(), gif.preview.clone());
        let me = Rc::downgrade(self);
        btn.connect_clicked(move |_| {
            if let Some(pop) = pop.upgrade() {
                pop.popdown();
            }
            if let Some(me) = me.upgrade() {
                me.send_gif(gif.clone());
            }
        });
        let (tx, rx) = async_channel::bounded(2);
        let job = crate::rt::handle().spawn(async move {
            for (animated, url) in [(false, still), (true, preview)] {
                if !url.is_empty()
                    && let Ok(bytes) = gif::thumbnail(&url).await
                {
                    let _ = tx.send((animated, bytes)).await;
                }
            }
        });
        pages.jobs.borrow_mut().push(job.abort_handle());
        let weak = pic.downgrade();
        glib::spawn_future_local(async move {
            while let Ok((animated, bytes)) = rx.recv().await {
                let Some(pic) = weak.upgrade() else { return };
                if animated && Self::play_gif(&pic, &bytes).is_ok() {
                    continue;
                }
                if let Ok(tex) = gtk4::gdk::Texture::from_bytes(&glib::Bytes::from(&bytes)) {
                    pic.set_paintable(Some(&tex));
                }
            }
        });
        tile
    }
}

struct Playback {
    pic: glib::WeakRef<gtk4::Picture>,
    frame: RefCell<Option<gtk4::gdk::Paintable>>,
    iter: gtk4::gdk_pixbuf::PixbufAnimationIter,
    started: Cell<Option<Instant>>,
    timer: RefCell<Option<glib::SourceId>>,
}

impl Playback {
    fn check(self: &Rc<Self>) {
        let Some(pic) = self.pic.upgrade() else {
            return;
        };
        if pic.paintable() != *self.frame.borrow() {
            return;
        }
        let focused = pic
            .root()
            .and_downcast::<gtk4::Window>()
            .is_some_and(|win| win.is_active());
        let visible = pic.is_mapped()
            && pic
                .ancestor(gtk4::ScrolledWindow::static_type())
                .is_none_or(|sw| {
                    pic.compute_bounds(&sw)
                        .is_some_and(|b| b.y() < sw.height() as f32 && b.y() + b.height() > 0.)
                });
        if !focused || !visible {
            self.started.set(None);
            if let Some(timer) = self.timer.take() {
                timer.remove();
            }
            return;
        }
        if self.timer.borrow().is_some() {
            return;
        }
        let start = self.started.get().unwrap_or_else(Instant::now);
        self.started.set(Some(start));
        if start.elapsed() >= Duration::from_secs(10) {
            return;
        }
        if self.iter.advance(std::time::SystemTime::now()) {
            pic.set_paintable(Some(&gtk4::gdk::Texture::for_pixbuf(&self.iter.pixbuf())));
            self.frame.replace(pic.paintable());
        }
        let delay = self
            .iter
            .delay_time()
            .unwrap_or(Duration::from_millis(100))
            .max(Duration::from_millis(20));
        let weak = Rc::downgrade(self);
        self.timer
            .replace(Some(glib::timeout_add_local_once(delay, move || {
                if let Some(player) = weak.upgrade() {
                    player.timer.take();
                    player.check();
                }
            })));
    }
}

pub(super) fn animate(pic: &gtk4::Picture, iter: gtk4::gdk_pixbuf::PixbufAnimationIter) {
    let player = Rc::new(Playback {
        pic: pic.downgrade(),
        frame: RefCell::new(pic.paintable()),
        iter,
        started: Cell::new(None),
        timer: Default::default(),
    });
    let p = player.clone();
    pic.connect_unmap(move |_| {
        p.started.set(None);
        if let Some(timer) = p.timer.take() {
            timer.remove();
        }
    });
    let watched = Cell::new(false);
    let setup = move |pic: &gtk4::Picture| {
        if !watched.replace(true) {
            if let Some(win) = pic.root().and_downcast::<gtk4::Window>() {
                let p = player.clone();
                win.connect_closure(
                    "notify::is-active",
                    false,
                    glib::closure_local!(
                        #[watch]
                        pic,
                        move |_: gtk4::Window, _: glib::ParamSpec| {
                            let _ = &pic;
                            p.check();
                        }
                    ),
                );
            }
            if let Some(sw) = pic
                .ancestor(gtk4::ScrolledWindow::static_type())
                .and_downcast::<gtk4::ScrolledWindow>()
            {
                for signal in ["value-changed", "changed"] {
                    let p = player.clone();
                    sw.vadjustment().connect_closure(
                        signal,
                        false,
                        glib::closure_local!(
                            #[watch]
                            pic,
                            move |_: gtk4::Adjustment| {
                                let _ = &pic;
                                p.check();
                            }
                        ),
                    );
                }
            }
        }
        let p = player.clone();
        glib::idle_add_local_once(move || p.check());
    };
    if pic.is_mapped() {
        setup(pic);
    }
    pic.connect_map(setup);
}
