//! Smooth cursor glide and cursor trail for the message composer.
//!
//! Mirrors Vmux's libvte cursor animation: when the focused composer cursor moves,
//! its four corners travel from where they were drawn to the new position on GTK's
//! frame clock using an ease-out cubic curve.
//!
//! - With `cursor_smooth`, the corners glide together and GTK's real cursor is
//!   hidden until they arrive.
//! - With `cursor_trail`, the corners facing the direction of travel arrive faster
//!   and the trailing corners lag behind, stretching the cursor into a smear.
//!   Single-character steps along a line skip the trail so ordinary typing stays
//!   crisp.
//! - Moves snap instead of animating when the composer is unfocused, hidden, has an
//!   active text selection or IME preedit, changes width or line height, or when
//!   GTK's `gtk-enable-animations` setting is off.

use crate::settings::Settings;
use adw::prelude::*;
use gtk4::{self as gtk, glib};
use std::cell::{Cell, RefCell};
use std::f64::consts::FRAC_1_SQRT_2;
use std::rc::Rc;

/// Maximum configurable animation duration, matching Vmux.
pub const MAX_DURATION_MS: u32 = 1000;

/// Unit corner directions (TL, TR, BR, BL). Using unit signs rather than the raw
/// rectangle aspect ratio ensures a thin I-beam caret stretches noticeably on
/// horizontal jumps as well as vertical and diagonal ones.
const CORNER_DIRS: [(f64, f64); 4] = [
    (-FRAC_1_SQRT_2, -FRAC_1_SQRT_2),
    (FRAC_1_SQRT_2, -FRAC_1_SQRT_2),
    (FRAC_1_SQRT_2, FRAC_1_SQRT_2),
    (-FRAC_1_SQRT_2, FRAC_1_SQRT_2),
];

/// User-facing cursor animation settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CursorConfig {
    pub smooth: bool,
    pub trail: bool,
    pub duration_ms: u32,
}

impl CursorConfig {
    pub fn from_settings(s: &Settings) -> Self {
        Self {
            smooth: s.cursor_smooth,
            trail: s.cursor_trail,
            duration_ms: s.cursor_animation_ms.min(MAX_DURATION_MS),
        }
    }

    pub fn enabled(self) -> bool {
        (self.smooth || self.trail) && self.duration_ms > 0
    }
}

/// Cursor rectangle in composer widget coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Rect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

impl Rect {
    fn corners(self) -> [f64; 8] {
        [
            self.x,
            self.y,
            self.x + self.w,
            self.y,
            self.x + self.w,
            self.y + self.h,
            self.x,
            self.y + self.h,
        ]
    }
}

/// Layout context: a change in any field means the text moved underneath the
/// cursor (resize, font change, internal scroll), so the cursor snaps instead
/// of animating across unrelated geometry.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Context {
    view_width: i32,
    line_height: i32,
    scroll_x: i32,
    scroll_y: i32,
}

/// Pure, display-independent cursor animation state machine.
#[derive(Debug)]
struct AnimState {
    config: CursorConfig,
    /// Corners TL, TR, BR, BL as `(x, y)` pairs.
    from: [f64; 8],
    to: [f64; 8],
    duration_us: [f64; 4],
    start_us: i64,
    /// `to` holds the last known resting/target cursor geometry.
    valid: bool,
    /// Corners are currently travelling toward `to`.
    active: bool,
    /// Hide GTK's real cursor until the animated shape lands.
    hide_cursor: bool,
    alpha: f64,
    ctx: Context,
    last_offset: i32,
}

impl AnimState {
    fn new(config: CursorConfig) -> Self {
        Self {
            config,
            from: [0.0; 8],
            to: [0.0; 8],
            duration_us: [0.0; 4],
            start_us: 0,
            valid: false,
            active: false,
            hide_cursor: false,
            alpha: 1.0,
            ctx: Context::default(),
            last_offset: 0,
        }
    }

    fn reset(&mut self) {
        self.valid = false;
        self.active = false;
        self.hide_cursor = false;
    }

    fn snap(&mut self, rect: Rect, ctx: Context, offset: i32) {
        self.to = rect.corners();
        self.valid = true;
        self.active = false;
        self.hide_cursor = false;
        self.ctx = ctx;
        self.last_offset = offset;
    }

    /// Evaluate the four corners at `now_us`, returning `(xy, all_arrived)`.
    fn corners_at(&self, now_us: i64) -> ([f64; 8], bool) {
        let mut xy = [0.0; 8];
        let mut arrived = true;
        for i in 0..4 {
            let dur = self.duration_us[i];
            let raw_t = if dur > 0.0 {
                (now_us - self.start_us) as f64 / dur
            } else {
                1.0
            };
            if raw_t < 1.0 {
                arrived = false;
            }
            let t = raw_t.clamp(0.0, 1.0);
            let u = 1.0 - t;
            let eased = 1.0 - u * u * u; // ease-out cubic
            xy[2 * i] = self.from[2 * i] + (self.to[2 * i] - self.from[2 * i]) * eased;
            xy[2 * i + 1] =
                self.from[2 * i + 1] + (self.to[2 * i + 1] - self.from[2 * i + 1]) * eased;
        }
        (xy, arrived)
    }

    /// Polygon and opacity to paint at `now_us`, or `None` once landed/inactive.
    fn frame_at(&self, now_us: i64) -> Option<([f64; 8], f64)> {
        if !self.active {
            return None;
        }
        let (xy, done) = self.corners_at(now_us);
        if done {
            return None;
        }
        let mut alpha = self.alpha;
        if !self.hide_cursor {
            let base_us = self.config.duration_ms as f64 * 1000.0;
            let t = if base_us > 0.0 {
                ((now_us - self.start_us) as f64 / base_us).clamp(0.0, 1.0)
            } else {
                1.0
            };
            alpha *= 1.0 - t;
        }
        Some((xy, alpha))
    }

    /// Advance to a new cursor rectangle at `now_us`. Returns whether an
    /// animation is active after this update.
    fn move_to(
        &mut self,
        rect: Rect,
        ctx: Context,
        offset: i32,
        char_width: f64,
        now_us: i64,
    ) -> bool {
        if !self.config.enabled() {
            self.reset();
            return false;
        }

        let to = rect.corners();
        if !self.valid || self.ctx != ctx {
            self.snap(rect, ctx, offset);
            return false;
        }

        if to == self.to {
            self.last_offset = offset;
            return self.active;
        }

        // Start from wherever the corners are right now so mid-flight moves
        // redirect seamlessly instead of jumping.
        let from = if self.active {
            self.corners_at(now_us).0
        } else {
            self.to
        };

        let fx = (from[0] + from[2] + from[4] + from[6]) / 4.0;
        let fy = (from[1] + from[3] + from[5] + from[7]) / 4.0;
        let tx = (to[0] + to[2] + to[4] + to[6]) / 4.0;
        let ty = (to[1] + to[3] + to[5] + to[7]) / 4.0;
        let dx = tx - fx;
        let dy = ty - fy;
        let distance = dx.hypot(dy);

        // Ordinary typing moves one character along the current line; skip the
        // trail there so only the smooth glide applies.
        let offset_delta = (offset - self.last_offset).abs();
        let same_line = dy.abs() < rect.h * 0.5;
        let single_step = same_line
            && (dx.abs() <= char_width * 1.5
                || (offset_delta <= 1 && dx.abs() <= rect.h * 1.5));
        let trail = self.config.trail && !single_step;

        if (!self.config.smooth && !trail) || distance < 0.5 {
            self.snap(rect, ctx, offset);
            return false;
        }

        self.from = from;
        self.to = to;
        self.start_us = now_us;
        self.last_offset = offset;

        let base_us = self.config.duration_ms.min(MAX_DURATION_MS) as f64 * 1000.0;
        for i in 0..4 {
            let factor = if trail {
                let (sx, sy) = CORNER_DIRS[i];
                let dot = (sx * dx + sy * dy) / distance;
                1.0 - 0.65 * (dot + 1.0) / 2.0
            } else {
                1.0
            };
            self.duration_us[i] = base_us * factor;
        }

        self.hide_cursor = self.config.smooth;
        self.alpha = if self.config.smooth { 1.0 } else { 0.8 };
        self.active = true;
        true
    }
}

/// Smooth cursor overlay attached to the composer's `sourceview5::View` and its
/// enclosing `gtk4::Overlay`.
pub struct SmoothCursor {
    entry: sourceview5::View,
    area: gtk::DrawingArea,
    anim: RefCell<AnimState>,
    tick_id: RefCell<Option<gtk::TickCallbackId>>,
    preedit_active: Cell<bool>,
}

impl SmoothCursor {
    pub fn new(
        entry: &sourceview5::View,
        overlay: &gtk::Overlay,
        settings: &Settings,
    ) -> Rc<Self> {
        let area = gtk::DrawingArea::builder()
            .can_target(false)
            .focusable(false)
            .build();
        overlay.add_overlay(&area);
        overlay.set_measure_overlay(&area, false);

        let me = Rc::new(Self {
            entry: entry.clone(),
            area: area.clone(),
            anim: RefCell::new(AnimState::new(CursorConfig::from_settings(settings))),
            tick_id: RefCell::new(None),
            preedit_active: Cell::new(false),
        });

        {
            let weak = Rc::downgrade(&me);
            area.set_draw_func(move |_area, cr, _w, _h| {
                let Some(me) = weak.upgrade() else { return };
                me.draw(cr);
            });
        }

        let buffer = entry.buffer();
        {
            let weak = Rc::downgrade(&me);
            buffer.connect_cursor_position_notify(move |_| {
                if let Some(me) = weak.upgrade() {
                    me.on_cursor_moved();
                }
            });
        }
        {
            let weak = Rc::downgrade(&me);
            buffer.connect_changed(move |_| {
                if let Some(me) = weak.upgrade() {
                    me.on_cursor_moved();
                }
            });
        }
        {
            let weak = Rc::downgrade(&me);
            buffer.connect_has_selection_notify(move |b| {
                if let Some(me) = weak.upgrade() {
                    if b.has_selection() {
                        me.reset();
                    } else {
                        me.snap();
                    }
                }
            });
        }
        {
            let weak = Rc::downgrade(&me);
            entry.connect_has_focus_notify(move |e| {
                let Some(me) = weak.upgrade() else { return };
                if !e.has_focus() {
                    me.reset();
                } else {
                    // Defer snapping until layout is ready and the current focus
                    // event settles: if the user clicked into the composer, the
                    // click's own cursor-position update snaps straight to where
                    // they clicked instead of flying from the previous unfocused
                    // position; if focus arrived via Tab or grab_focus() (even
                    // before first allocation when the composer first appears),
                    // this waits until the entry has a width and records its
                    // resting position so even the first keystroke glides.
                    me.reset();
                    let weak2 = Rc::downgrade(&me);
                    e.add_tick_callback(move |entry, _| {
                        let Some(me) = weak2.upgrade() else {
                            return glib::ControlFlow::Break;
                        };
                        if !entry.has_focus() || me.anim.borrow().valid || !me.animations_allowed() {
                            return glib::ControlFlow::Break;
                        }
                        if !entry.is_mapped() || entry.width() <= 0 {
                            return glib::ControlFlow::Continue;
                        }
                        me.snap();
                        glib::ControlFlow::Break
                    });
                }
            });
        }
        {
            let weak = Rc::downgrade(&me);
            entry.connect_unmap(move |_| {
                if let Some(me) = weak.upgrade() {
                    me.reset();
                }
            });
        }
        {
            let weak = Rc::downgrade(&me);
            entry.connect_preedit_changed(move |_, preedit| {
                if let Some(me) = weak.upgrade() {
                    let active = !preedit.is_empty();
                    me.preedit_active.set(active);
                    if active {
                        me.reset();
                    } else {
                        me.snap();
                    }
                }
            });
        }

        me
    }

    /// Apply updated cursor preferences immediately.
    pub fn apply_settings(&self, settings: &Settings) {
        let cfg = CursorConfig::from_settings(settings);
        {
            let mut anim = self.anim.borrow_mut();
            anim.config = cfg;
        }
        if !self.animations_allowed() {
            self.reset();
        } else if self.entry.has_focus() && !self.anim.borrow().valid {
            self.snap();
        }
    }

    /// Snap to the current cursor position without animating (for programmatic
    /// resets such as clearing the composer after sending a message).
    pub fn snap(&self) {
        self.stop_ticking();
        if self.can_track() {
            if let Some((rect, ctx, offset)) = self.measure_cursor() {
                self.anim.borrow_mut().snap(rect, ctx, offset);
            } else {
                self.anim.borrow_mut().reset();
            }
        } else {
            self.anim.borrow_mut().reset();
        }
        self.sync_cursor_visibility();
        self.area.queue_draw();
    }

    fn reset(&self) {
        self.stop_ticking();
        self.anim.borrow_mut().reset();
        self.sync_cursor_visibility();
        self.area.queue_draw();
    }

    fn animations_allowed(&self) -> bool {
        self.anim.borrow().config.enabled() && self.entry.settings().is_gtk_enable_animations()
    }

    fn can_track(&self) -> bool {
        self.animations_allowed()
            && self.entry.is_mapped()
            && self.entry.has_focus()
            && !self.entry.buffer().has_selection()
            && !self.preedit_active.get()
    }

    fn on_cursor_moved(self: &Rc<Self>) {
        if !self.can_track() {
            self.reset();
            return;
        }
        let Some((rect, ctx, offset)) = self.measure_cursor() else {
            self.reset();
            return;
        };
        let char_w = approx_char_width(&self.entry, rect.h);
        let now_us = glib::monotonic_time();
        let active = self
            .anim
            .borrow_mut()
            .move_to(rect, ctx, offset, char_w, now_us);
        self.sync_cursor_visibility();
        if active {
            self.ensure_ticking();
            self.area.queue_draw();
        } else {
            self.stop_ticking();
        }
    }

    fn on_tick(&self) -> bool {
        if !self.can_track() {
            self.anim.borrow_mut().reset();
            self.sync_cursor_visibility();
            return false;
        }

        let now_us = glib::monotonic_time();
        // Re-read geometry in case GTK's layout pass shifted the cursor after
        // the buffer signal fired (for example, wrapping or height changes).
        if let Some((rect, ctx, offset)) = self.measure_cursor() {
            let char_w = approx_char_width(&self.entry, rect.h);
            self.anim
                .borrow_mut()
                .move_to(rect, ctx, offset, char_w, now_us);
        }

        let still_active = {
            let mut anim = self.anim.borrow_mut();
            if !anim.active {
                false
            } else {
                let (_, done) = anim.corners_at(now_us);
                if done {
                    anim.active = false;
                    anim.hide_cursor = false;
                    false
                } else {
                    true
                }
            }
        };
        self.sync_cursor_visibility();
        still_active
    }

    fn draw(&self, cr: &gtk::cairo::Context) {
        let now_us = glib::monotonic_time();
        let Some((xy, alpha)) = self.anim.borrow().frame_at(now_us) else {
            return;
        };
        if alpha <= 0.0 {
            return;
        }
        let color = self.entry.color();
        cr.new_path();
        cr.move_to(xy[0], xy[1]);
        cr.line_to(xy[2], xy[3]);
        cr.line_to(xy[4], xy[5]);
        cr.line_to(xy[6], xy[7]);
        cr.close_path();
        cr.set_source_rgba(
            color.red() as f64,
            color.green() as f64,
            color.blue() as f64,
            color.alpha() as f64 * alpha,
        );
        let _ = cr.fill();
    }

    fn sync_cursor_visibility(&self) {
        let should_hide = {
            let anim = self.anim.borrow();
            anim.active && anim.hide_cursor
        };
        let want_visible = !should_hide;
        if self.entry.is_cursor_visible() != want_visible {
            self.entry.set_cursor_visible(want_visible);
        }
    }

    fn ensure_ticking(self: &Rc<Self>) {
        if self.tick_id.borrow().is_some() {
            return;
        }
        let weak = Rc::downgrade(self);
        let id = self.area.add_tick_callback(move |area, _clock| {
            let Some(me) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let keep = me.on_tick();
            area.queue_draw();
            if !keep {
                me.tick_id.borrow_mut().take();
                return glib::ControlFlow::Break;
            }
            glib::ControlFlow::Continue
        });
        *self.tick_id.borrow_mut() = Some(id);
    }

    fn stop_ticking(&self) {
        if let Some(id) = self.tick_id.borrow_mut().take() {
            id.remove();
        }
    }

    fn measure_cursor(&self) -> Option<(Rect, Context, i32)> {
        let view_width = self.entry.width();
        if view_width <= 0 {
            return None;
        }
        let buffer = self.entry.buffer();
        let iter = buffer.iter_at_mark(&buffer.get_insert());
        let (strong, _) = self.entry.cursor_locations(Some(&iter));
        let (wx, wy) = self.entry.buffer_to_window_coords(
            gtk::TextWindowType::Widget,
            strong.x(),
            strong.y(),
        );
        let (x, y) = self
            .entry
            .compute_point(&self.area, &gtk::graphene::Point::new(wx as f32, wy as f32))
            .map(|p| (p.x() as f64, p.y() as f64))
            .unwrap_or((wx as f64, wy as f64));
        let line_height = strong.height().max(1);
        let height = line_height as f64;
        let aspect_ratio = self.entry.settings().gtk_cursor_aspect_ratio();
        let stem_width = (height * aspect_ratio).round().max(1.0);
        let width = if self.entry.overwrites() {
            let loc = self.entry.iter_location(&iter);
            (loc.width() as f64).max(stem_width)
        } else {
            stem_width
        };
        let scroll_x = self
            .entry
            .hadjustment()
            .map(|a| a.value().round() as i32)
            .unwrap_or(0);
        let scroll_y = self
            .entry
            .vadjustment()
            .map(|a| a.value().round() as i32)
            .unwrap_or(0);
        let rect = Rect {
            x,
            y,
            w: width,
            h: height,
        };
        let ctx = Context {
            view_width,
            line_height,
            scroll_x,
            scroll_y,
        };
        Some((rect, ctx, buffer.cursor_position()))
    }
}

impl Drop for SmoothCursor {
    fn drop(&mut self) {
        self.stop_ticking();
        if !self.entry.is_cursor_visible() {
            self.entry.set_cursor_visible(true);
        }
    }
}

fn approx_char_width(entry: &sourceview5::View, line_height: f64) -> f64 {
    let ctx = entry.pango_context();
    let metrics = ctx.metrics(None, None);
    let w = metrics.approximate_char_width() as f64 / gtk::pango::SCALE as f64;
    if w > 0.0 {
        w
    } else {
        line_height * 0.5
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> Context {
        Context {
            view_width: 400,
            line_height: 20,
            scroll_x: 0,
            scroll_y: 0,
        }
    }

    fn caret(x: f64, y: f64) -> Rect {
        Rect {
            x,
            y,
            w: 1.0,
            h: 20.0,
        }
    }

    #[test]
    fn smooth_glides_with_ease_out_cubic_and_hides_real_cursor() {
        let cfg = CursorConfig {
            smooth: true,
            trail: false,
            duration_ms: 150,
        };
        let mut anim = AnimState::new(cfg);

        // First observation snaps.
        assert!(!anim.move_to(caret(10.0, 7.0), ctx(), 0, 8.0, 0));
        assert!(anim.valid);
        assert!(!anim.active);

        // Single-character move glides smoothly and hides the real cursor.
        assert!(anim.move_to(caret(18.0, 7.0), ctx(), 1, 8.0, 1_000));
        assert!(anim.hide_cursor);
        assert_eq!(anim.duration_us, [150_000.0; 4]);

        // Halfway through: ease-out cubic(0.5) = 1 - 0.125 = 0.875.
        let (xy, alpha) = anim.frame_at(1_000 + 75_000).unwrap();
        assert!((alpha - 1.0).abs() < 1e-9);
        assert!((xy[0] - (10.0 + 8.0 * 0.875)).abs() < 1e-6);
        assert!((xy[2] - (11.0 + 8.0 * 0.875)).abs() < 1e-6);

        // Once arrived, no overlay frame is painted.
        assert!(anim.frame_at(1_000 + 150_000).is_none());
    }

    #[test]
    fn trail_only_skips_typing_steps_and_stretches_jumps() {
        let cfg = CursorConfig {
            smooth: false,
            trail: true,
            duration_ms: 150,
        };
        let mut anim = AnimState::new(cfg);
        assert!(!anim.move_to(caret(10.0, 7.0), ctx(), 0, 8.0, 0));

        // Typing a single character along the same line does not smear.
        assert!(!anim.move_to(caret(19.0, 7.0), ctx(), 1, 8.0, 1_000));
        assert!(!anim.active);

        // Even a wide single character like 'W' (14px) skips the trail.
        assert!(!anim.move_to(caret(33.0, 7.0), ctx(), 2, 8.0, 2_000));
        assert!(!anim.active);

        // Jumping across a word triggers the trail without hiding the real cursor.
        assert!(anim.move_to(caret(133.0, 7.0), ctx(), 14, 8.0, 3_000));
        assert!(!anim.hide_cursor);
        // Leading corners (TR=1, BR=2) arrive strictly faster than trailing (TL=0, BL=3)
        // even for a 1px wide I-beam cursor.
        assert!(anim.duration_us[1] < anim.duration_us[0] * 0.6);
        assert!(anim.duration_us[2] < anim.duration_us[3] * 0.6);

        // Trail fades from 0.8 toward 0.
        let (xy_mid, alpha_mid) = anim.frame_at(3_000 + 75_000).unwrap();
        assert!((alpha_mid - 0.4).abs() < 1e-6);
        // Leading edge is further right than trailing edge, stretching the caret.
        assert!(xy_mid[2] - xy_mid[0] > 5.0);
    }

    #[test]
    fn mid_flight_move_retargets_without_jumping() {
        let cfg = CursorConfig {
            smooth: true,
            trail: false,
            duration_ms: 100,
        };
        let mut anim = AnimState::new(cfg);
        anim.move_to(caret(0.0, 0.0), ctx(), 0, 8.0, 0);
        anim.move_to(caret(100.0, 0.0), ctx(), 10, 8.0, 0);

        // Retarget at 50ms when cursor is at x = 87.5.
        assert!(anim.move_to(caret(200.0, 0.0), ctx(), 20, 8.0, 50_000));
        assert!((anim.from[0] - 87.5).abs() < 1e-6);
        assert!((anim.to[0] - 200.0).abs() < 1e-6);
    }

    #[test]
    fn context_change_or_zero_duration_snaps() {
        let cfg = CursorConfig {
            smooth: true,
            trail: true,
            duration_ms: 150,
        };
        let mut anim = AnimState::new(cfg);
        anim.move_to(caret(10.0, 7.0), ctx(), 0, 8.0, 0);

        // Window resized (width changed) -> snap, don't animate.
        let resized = Context {
            view_width: 500,
            ..ctx()
        };
        assert!(!anim.move_to(caret(80.0, 27.0), resized, 0, 8.0, 10_000));
        assert!(!anim.active);

        // Duration 0 disables both effects.
        anim.config.duration_ms = 0;
        assert!(!anim.move_to(caret(200.0, 27.0), resized, 15, 8.0, 20_000));
        assert!(!anim.active);
    }
}
