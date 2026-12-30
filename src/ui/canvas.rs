use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use gtk4 as gtk;
use gtk4::glib;
use gtk4::prelude::*;
use gtk4::subclass::prelude::*;
use gtk4::{gdk, graphene, gsk};

use crate::core::types::DecodedImage;

const HOLD_DELAY_MS: u64 = 160;
const MIN_ZOOM_SCALE: f64 = 0.1;
const MAX_ZOOM_SCALE: f64 = 8.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ZoomMode {
    Fit,
    Custom { scale: f64, pan_x: f64, pan_y: f64 },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ZoomState {
    pub has_image: bool,
    pub is_fit: bool,
    pub zoom_factor: f64,
    pub fit_scale: f64,
    pub min_zoom: f64,
    pub max_zoom: f64,
}

impl ZoomState {
    pub fn label(self) -> String {
        if !self.has_image || self.is_fit {
            "Fit".to_string()
        } else {
            format!("{}%", (self.zoom_factor * 100.0).round() as u32)
        }
    }
}

type ZoomCallback = Rc<dyn Fn(ZoomState)>;
type ActionCallback = Rc<dyn Fn()>;

#[derive(Default)]
struct CanvasState {
    texture: Option<gdk::MemoryTexture>,
    img_width: u32,
    img_height: u32,
    is_placeholder: bool,
    zoom_mode: Option<ZoomMode>,
    hold_prev_mode: Option<ZoomMode>,
    hold_timer: Option<glib::SourceId>,
    resize_notify_source: Option<glib::SourceId>,
    last_allocated: (i32, i32),
    press_start: Option<(f64, f64)>,
    is_dragging: bool,
    suppress_next_click: bool,
    drag_start_pan: (f64, f64),
    cursor_pos: (f64, f64),
    pinch_base_scale: f64,
    swipe_offset_y: f64,
    on_zoom_changed: Option<ZoomCallback>,
    on_swipe_prev: Option<ActionCallback>,
    on_swipe_next: Option<ActionCallback>,
    on_swipe_backup: Option<ActionCallback>,
    on_swipe_remove_backup: Option<ActionCallback>,
    on_single_tap: Option<ActionCallback>,
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct IrisCanvas {
        pub(super) state: RefCell<CanvasState>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for IrisCanvas {
        const NAME: &'static str = "IrisCanvas";
        type Type = super::IrisCanvas;
        type ParentType = gtk::Widget;
    }

    impl ObjectImpl for IrisCanvas {
        fn constructed(&self) {
            self.parent_constructed();
            let obj = self.obj();
            obj.set_hexpand(true);
            obj.set_vexpand(true);
            obj.set_focusable(true);
            obj.add_css_class("iris-canvas-bg");
            obj.setup_controllers();
        }
    }

    impl WidgetImpl for IrisCanvas {
        fn size_allocate(&self, width: i32, height: i32, baseline: i32) {
            self.parent_size_allocate(width, height, baseline);
            let obj = self.obj();
            let should_schedule = {
                let mut st = self.state.borrow_mut();
                let changed = st.last_allocated != (width, height);
                st.last_allocated = (width, height);
                if !changed || st.texture.is_none() || width <= 0 || height <= 0 {
                    false
                } else {
                    if let Some(ZoomMode::Custom {
                        scale,
                        pan_x,
                        pan_y,
                    }) = st.zoom_mode
                    {
                        let sf = obj.scale_factor().max(1) as f64;
                        let lscale = scale / sf;
                        let (nx, ny) = clamp_pan(
                            pan_x,
                            pan_y,
                            width as f64,
                            height as f64,
                            st.img_width as f64 * lscale,
                            st.img_height as f64 * lscale,
                        );
                        st.zoom_mode = Some(ZoomMode::Custom {
                            scale,
                            pan_x: nx,
                            pan_y: ny,
                        });
                    }
                    st.resize_notify_source.is_none()
                }
            };
            if should_schedule {
                let c_weak = obj.downgrade();
                let src = glib::idle_add_local_once(move || {
                    if let Some(c) = c_weak.upgrade() {
                        c.imp().state.borrow_mut().resize_notify_source = None;
                        c.notify_zoom_changed();
                    }
                });
                self.state.borrow_mut().resize_notify_source = Some(src);
            }
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let obj = self.obj();
            let w = obj.width() as f64;
            let h = obj.height() as f64;
            if w <= 0.0 || h <= 0.0 {
                return;
            }

            let state = self.state.borrow();
            let Some(texture) = &state.texture else {
                return;
            };
            if state.img_width == 0 || state.img_height == 0 {
                return;
            }

            let sf = obj.scale_factor().max(1) as f64;
            let img_w = state.img_width as f64;
            let img_h = state.img_height as f64;
            let mode = state.zoom_mode.unwrap_or(ZoomMode::Fit);

            let (scale, pan_x, pan_y) = match mode {
                ZoomMode::Fit => {
                    let fit_lscale = (w / img_w).min(h / img_h);
                    (fit_lscale * sf, 0.0, 0.0)
                }
                ZoomMode::Custom {
                    scale,
                    pan_x,
                    pan_y,
                } => (scale, pan_x, pan_y),
            };

            let lscale = scale / sf;
            let draw_w = img_w * lscale;
            let draw_h = img_h * lscale;
            let origin_x = (w - draw_w) * 0.5 + pan_x;
            let origin_y = (h - draw_h) * 0.5
                + pan_y
                + if matches!(mode, ZoomMode::Fit) {
                    state.swipe_offset_y
                } else {
                    0.0
                };

            let filter = if scale < 1.0 {
                gsk::ScalingFilter::Trilinear
            } else if scale <= 2.0 {
                gsk::ScalingFilter::Linear
            } else {
                gsk::ScalingFilter::Nearest
            };

            let bounds = graphene::Rect::new(
                origin_x as f32,
                origin_y as f32,
                draw_w as f32,
                draw_h as f32,
            );
            snapshot.append_scaled_texture(texture, filter, &bounds);
        }
    }
}

glib::wrapper! {
    pub struct IrisCanvas(ObjectSubclass<imp::IrisCanvas>)
        @extends gtk::Widget;
}

impl Default for IrisCanvas {
    fn default() -> Self {
        Self::new()
    }
}

impl IrisCanvas {
    pub fn new() -> Self {
        glib::Object::new()
    }

    /// Uploads a `DecodedImage` into a GPU-backed `gdk::MemoryTexture` and resets zoom to `Fit`.
    pub fn set_image(&self, decoded: &DecodedImage) {
        self.set_image_internal(decoded, false, false);
    }

    /// Replaces an active placeholder with the full-resolution preview, preserving any zoom/pan
    /// the user already applied while viewing the placeholder.
    pub fn replace_placeholder_with_full(&self, decoded: &DecodedImage) {
        self.set_image_internal(decoded, false, true);
    }

    /// Uploads a fast thumbnail placeholder into a GPU-backed `gdk::MemoryTexture` in `ZoomMode::Fit`
    /// while the full-resolution preview decodes in the background.
    pub fn set_placeholder_image(&self, decoded: &DecodedImage) {
        self.set_image_internal(decoded, true, false);
    }

    fn set_image_internal(
        &self,
        decoded: &DecodedImage,
        is_placeholder: bool,
        preserve_zoom: bool,
    ) {
        let Some(tex) = crate::ui::grid_view::texture_from_decoded(decoded)
            .and_then(|t| t.downcast::<gdk::MemoryTexture>().ok())
        else {
            if !is_placeholder {
                self.clear();
            }
            return;
        };

        let w = self.width() as f64;
        let h = self.height() as f64;
        let sf = self.scale_factor().max(1) as f64;

        {
            let mut st = self.imp().state.borrow_mut();
            if let Some(id) = st.hold_timer.take() {
                id.remove();
            }
            let next_zoom_mode = if preserve_zoom && st.is_placeholder && st.img_width > 0 {
                match st.zoom_mode {
                    Some(ZoomMode::Custom {
                        scale,
                        pan_x,
                        pan_y,
                    }) if decoded.width > 0 && decoded.height > 0 && w > 0.0 && h > 0.0 => {
                        let ratio = st.img_width as f64 / decoded.width as f64;
                        let new_scale = (scale * ratio).clamp(MIN_ZOOM_SCALE, MAX_ZOOM_SCALE);
                        let lscale = new_scale / sf;
                        let (nx, ny) = clamp_pan(
                            pan_x,
                            pan_y,
                            w,
                            h,
                            decoded.width as f64 * lscale,
                            decoded.height as f64 * lscale,
                        );
                        Some(ZoomMode::Custom {
                            scale: new_scale,
                            pan_x: nx,
                            pan_y: ny,
                        })
                    }
                    _ => Some(ZoomMode::Fit),
                }
            } else {
                Some(ZoomMode::Fit)
            };

            st.texture = Some(tex);
            st.img_width = decoded.width;
            st.img_height = decoded.height;
            st.is_placeholder = is_placeholder;
            st.zoom_mode = next_zoom_mode;
            st.hold_prev_mode = None;
            st.is_dragging = false;
            st.swipe_offset_y = 0.0;
        }

        self.notify_zoom_changed();
        self.queue_draw();
    }

    /// Returns true if the currently displayed texture is a fast thumbnail placeholder.
    pub fn is_showing_placeholder(&self) -> bool {
        self.imp().state.borrow().is_placeholder
    }

    pub fn clear(&self) {
        {
            let mut st = self.imp().state.borrow_mut();
            if let Some(id) = st.hold_timer.take() {
                id.remove();
            }
            if let Some(id) = st.resize_notify_source.take() {
                id.remove();
            }
            st.texture = None;
            st.img_width = 0;
            st.img_height = 0;
            st.is_placeholder = false;
            st.zoom_mode = Some(ZoomMode::Fit);
            st.hold_prev_mode = None;
            st.is_dragging = false;
        }
        self.notify_zoom_changed();
        self.queue_draw();
    }

    pub fn connect_zoom_changed<F: Fn(ZoomState) + 'static>(&self, cb: F) {
        self.imp().state.borrow_mut().on_zoom_changed = Some(Rc::new(cb));
    }

    pub fn connect_swipe_prev<F: Fn() + 'static>(&self, cb: F) {
        self.imp().state.borrow_mut().on_swipe_prev = Some(Rc::new(cb));
    }

    pub fn connect_swipe_next<F: Fn() + 'static>(&self, cb: F) {
        self.imp().state.borrow_mut().on_swipe_next = Some(Rc::new(cb));
    }

    pub fn connect_swipe_backup<F: Fn() + 'static>(&self, cb: F) {
        self.imp().state.borrow_mut().on_swipe_backup = Some(Rc::new(cb));
    }

    pub fn connect_swipe_remove_backup<F: Fn() + 'static>(&self, cb: F) {
        self.imp().state.borrow_mut().on_swipe_remove_backup = Some(Rc::new(cb));
    }

    pub fn connect_single_tap<F: Fn() + 'static>(&self, cb: F) {
        self.imp().state.borrow_mut().on_single_tap = Some(Rc::new(cb));
    }

    pub fn zoom_state(&self) -> ZoomState {
        let st = self.imp().state.borrow();
        let has_image = st.texture.is_some() && st.img_width > 0 && st.img_height > 0;
        let fit_s = self.compute_fit_scale(&st);
        let min_zoom = fit_s.min(MAX_ZOOM_SCALE);
        let max_zoom = MAX_ZOOM_SCALE.max(min_zoom * 2.0);
        let mode = st.zoom_mode.unwrap_or(ZoomMode::Fit);
        match mode {
            ZoomMode::Fit => ZoomState {
                has_image,
                is_fit: true,
                zoom_factor: fit_s,
                fit_scale: fit_s,
                min_zoom,
                max_zoom,
            },
            ZoomMode::Custom { scale, .. } => ZoomState {
                has_image,
                is_fit: false,
                zoom_factor: scale,
                fit_scale: fit_s,
                min_zoom,
                max_zoom,
            },
        }
    }

    pub fn zoom_factor(&self) -> f64 {
        self.zoom_state().zoom_factor
    }

    pub fn min_zoom(&self) -> f64 {
        self.zoom_state().min_zoom
    }

    pub fn max_zoom(&self) -> f64 {
        self.zoom_state().max_zoom
    }

    /// Sets zoom programmatically centered on the viewport center, clamping pan and redrawing.
    pub fn set_zoom_centered(&self, target_zoom: f64) {
        let w = self.width() as f64;
        let h = self.height() as f64;
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        self.zoom_to_scale_at(target_zoom, w * 0.5, h * 0.5);
    }

    /// Sets zoom from the UI zoom slider, clamping between `Fit` and `max_zoom` and snapping to
    /// `Fit` at the lower bound while keeping the viewport center anchored.
    pub fn set_zoom_from_ui(&self, target_zoom: f64) {
        let zs = self.zoom_state();
        if !zs.has_image {
            return;
        }
        let clamped = target_zoom.clamp(zs.min_zoom, zs.max_zoom);
        if clamped <= zs.min_zoom * 1.002 {
            let already_fit = matches!(
                self.imp().state.borrow().zoom_mode.unwrap_or(ZoomMode::Fit),
                ZoomMode::Fit
            );
            if !already_fit {
                self.set_fit();
            } else {
                self.notify_zoom_changed();
            }
            return;
        }
        self.set_zoom_centered(clamped);
    }

    /// Toggles between `Fit` and `100%` (1:1 native pixels) centered on widget center or cursor.
    pub fn toggle_fit_100(&self) {
        let cursor = self.imp().state.borrow().cursor_pos;
        let w = self.width() as f64;
        let h = self.height() as f64;
        let anchor = if cursor.0 > 0.0 && cursor.1 > 0.0 && cursor.0 <= w && cursor.1 <= h {
            cursor
        } else {
            (w * 0.5, h * 0.5)
        };

        let is_fit = matches!(
            self.imp().state.borrow().zoom_mode.unwrap_or(ZoomMode::Fit),
            ZoomMode::Fit
        );
        if is_fit {
            self.zoom_to_scale_at(1.0, anchor.0, anchor.1);
        } else {
            self.set_fit();
        }
    }

    /// Toggles between `Fit` and `100%` anchored at the viewport center.
    pub fn toggle_fit_100_centered(&self) {
        let is_fit = matches!(
            self.imp().state.borrow().zoom_mode.unwrap_or(ZoomMode::Fit),
            ZoomMode::Fit
        );
        if is_fit {
            self.set_zoom_centered(1.0);
        } else {
            self.set_fit();
        }
    }

    pub fn set_fit(&self) {
        {
            let mut st = self.imp().state.borrow_mut();
            st.zoom_mode = Some(ZoomMode::Fit);
            st.hold_prev_mode = None;
        }
        self.notify_zoom_changed();
        self.queue_draw();
    }

    pub fn fit_scale(&self) -> f64 {
        let st = self.imp().state.borrow();
        self.compute_fit_scale(&st)
    }

    fn compute_fit_scale(&self, st: &CanvasState) -> f64 {
        let w = self.width() as f64;
        let h = self.height() as f64;
        if w <= 0.0 || h <= 0.0 || st.img_width == 0 || st.img_height == 0 {
            return 1.0;
        }
        let sf = self.scale_factor().max(1) as f64;
        (w / st.img_width as f64).min(h / st.img_height as f64) * sf
    }

    fn zoom_to_scale_at(&self, target_scale: f64, cx: f64, cy: f64) {
        let w = self.width() as f64;
        let h = self.height() as f64;
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let sf = self.scale_factor().max(1) as f64;
        let fit_s = self.fit_scale();
        let max_z = MAX_ZOOM_SCALE.max(fit_s * 2.0);
        let clamped_scale = target_scale.clamp(MIN_ZOOM_SCALE.min(fit_s), max_z);

        {
            let mut st = self.imp().state.borrow_mut();
            if st.img_width == 0 || st.img_height == 0 {
                return;
            }
            let (old_scale, old_pan_x, old_pan_y) = match st.zoom_mode.unwrap_or(ZoomMode::Fit) {
                ZoomMode::Fit => (fit_s, 0.0, 0.0),
                ZoomMode::Custom {
                    scale,
                    pan_x,
                    pan_y,
                } => (scale, pan_x, pan_y),
            };

            let old_lscale = old_scale / sf;
            let new_lscale = clamped_scale / sf;
            let dx = cx - w * 0.5;
            let dy = cy - h * 0.5;

            let raw_pan_x = dx - ((dx - old_pan_x) / old_lscale) * new_lscale;
            let raw_pan_y = dy - ((dy - old_pan_y) / old_lscale) * new_lscale;

            let (pan_x, pan_y) = clamp_pan(
                raw_pan_x,
                raw_pan_y,
                w,
                h,
                st.img_width as f64 * new_lscale,
                st.img_height as f64 * new_lscale,
            );

            st.zoom_mode = Some(ZoomMode::Custom {
                scale: clamped_scale,
                pan_x,
                pan_y,
            });
        }

        self.notify_zoom_changed();
        self.queue_draw();
    }

    fn notify_zoom_changed(&self) {
        let (zoom_state, cb_opt) = {
            let st = self.imp().state.borrow();
            let has_image = st.texture.is_some() && st.img_width > 0 && st.img_height > 0;
            let fit_s = self.compute_fit_scale(&st);
            let min_zoom = fit_s.min(MAX_ZOOM_SCALE);
            let max_zoom = MAX_ZOOM_SCALE.max(min_zoom * 2.0);
            let zs = match st.zoom_mode.unwrap_or(ZoomMode::Fit) {
                ZoomMode::Fit => ZoomState {
                    has_image,
                    is_fit: true,
                    zoom_factor: fit_s,
                    fit_scale: fit_s,
                    min_zoom,
                    max_zoom,
                },
                ZoomMode::Custom { scale, .. } => ZoomState {
                    has_image,
                    is_fit: false,
                    zoom_factor: scale,
                    fit_scale: fit_s,
                    min_zoom,
                    max_zoom,
                },
            };
            (zs, st.on_zoom_changed.clone())
        };
        if let Some(cb) = cb_opt {
            cb(zoom_state);
        }
    }

    fn setup_controllers(&self) {
        // Motion tracking for cursor-centered scroll zoom
        let motion = gtk::EventControllerMotion::new();
        let canvas_weak = self.downgrade();
        motion.connect_motion(move |_, x, y| {
            if let Some(c) = canvas_weak.upgrade() {
                c.imp().state.borrow_mut().cursor_pos = (x, y);
            }
        });
        self.add_controller(motion);

        // Unified Drag + Click + Press-and-Hold (160ms -> 100% focus check)
        let drag = gtk::GestureDrag::new();
        drag.set_button(1);

        let canvas_weak = self.downgrade();
        drag.connect_drag_begin(move |_, x, y| {
            let Some(c) = canvas_weak.upgrade() else {
                return;
            };
            {
                let mut st = c.imp().state.borrow_mut();
                if st.texture.is_none() {
                    return;
                }
                if let Some(id) = st.hold_timer.take() {
                    id.remove();
                }
                st.press_start = Some((x, y));
                st.is_dragging = false;
                st.suppress_next_click = false;
                st.drag_start_pan = match st.zoom_mode.unwrap_or(ZoomMode::Fit) {
                    ZoomMode::Fit => (0.0, 0.0),
                    ZoomMode::Custom { pan_x, pan_y, .. } => (pan_x, pan_y),
                };
            }

            let is_fit = matches!(
                c.imp().state.borrow().zoom_mode.unwrap_or(ZoomMode::Fit),
                ZoomMode::Fit
            );
            if is_fit {
                let c_weak = c.downgrade();
                let timer_id =
                    glib::timeout_add_local_once(Duration::from_millis(HOLD_DELAY_MS), move || {
                        let Some(c) = c_weak.upgrade() else {
                            return;
                        };
                        let should_enter_hold = {
                            let mut st = c.imp().state.borrow_mut();
                            st.hold_timer = None;
                            !st.is_dragging
                                && matches!(st.zoom_mode.unwrap_or(ZoomMode::Fit), ZoomMode::Fit)
                        };
                        if should_enter_hold {
                            {
                                let mut st = c.imp().state.borrow_mut();
                                st.hold_prev_mode = Some(ZoomMode::Fit);
                                st.suppress_next_click = true;
                            }
                            c.zoom_to_scale_at(1.0, x, y);
                            let mut st = c.imp().state.borrow_mut();
                            if let Some(ZoomMode::Custom { pan_x, pan_y, .. }) = st.zoom_mode {
                                st.drag_start_pan = (pan_x, pan_y);
                            }
                        }
                    });
                c.imp().state.borrow_mut().hold_timer = Some(timer_id);
            }
        });

        let canvas_weak = self.downgrade();
        drag.connect_drag_update(move |_, ox, oy| {
            let Some(c) = canvas_weak.upgrade() else {
                return;
            };
            let w = c.width() as f64;
            let h = c.height() as f64;
            let sf = c.scale_factor().max(1) as f64;

            let mut redraw = false;
            {
                let mut st = c.imp().state.borrow_mut();
                if ox.hypot(oy) > 4.0 {
                    st.is_dragging = true;
                    st.suppress_next_click = true;
                }
                let img_w = st.img_width as f64;
                let img_h = st.img_height as f64;
                let start_pan = st.drag_start_pan;
                if let Some(ZoomMode::Custom {
                    scale,
                    ref mut pan_x,
                    ref mut pan_y,
                }) = st.zoom_mode
                {
                    let lscale = scale / sf;
                    let (nx, ny) = clamp_pan(
                        start_pan.0 + ox,
                        start_pan.1 + oy,
                        w,
                        h,
                        img_w * lscale,
                        img_h * lscale,
                    );
                    *pan_x = nx;
                    *pan_y = ny;
                    redraw = true;
                }
            }
            if redraw {
                c.queue_draw();
            }
        });

        let canvas_weak = self.downgrade();
        drag.connect_drag_end(move |_, _, _| {
            let Some(c) = canvas_weak.upgrade() else {
                return;
            };
            let prev_hold = {
                let mut st = c.imp().state.borrow_mut();
                if let Some(id) = st.hold_timer.take() {
                    id.remove();
                }
                let _ = st.press_start.take();
                st.hold_prev_mode.take()
            };

            if let Some(prev) = prev_hold {
                {
                    c.imp().state.borrow_mut().zoom_mode = Some(prev);
                }
                c.notify_zoom_changed();
                c.queue_draw();
            }
        });

        self.add_controller(drag);

        // Single tap (toggle overlays in fullscreen) + Double tap/click (Fit <-> 100%)
        let click = gtk::GestureClick::new();
        click.set_button(1);
        let canvas_weak = self.downgrade();
        click.connect_released(move |_, n_press, x, y| {
            let Some(c) = canvas_weak.upgrade() else {
                return;
            };
            let (has_tex, suppressed, single_cb) = {
                let mut st = c.imp().state.borrow_mut();
                let sup = st.suppress_next_click;
                st.suppress_next_click = false;
                (st.texture.is_some(), sup, st.on_single_tap.clone())
            };
            if !has_tex || suppressed {
                return;
            }
            if n_press == 2 {
                let is_fit = matches!(
                    c.imp().state.borrow().zoom_mode.unwrap_or(ZoomMode::Fit),
                    ZoomMode::Fit
                );
                if is_fit {
                    c.zoom_to_scale_at(1.0, x, y);
                } else {
                    c.set_fit();
                }
            } else if n_press == 1 {
                if let Some(cb) = single_cb {
                    cb();
                }
            }
        });
        self.add_controller(click);

        // Touchscreen-only swipe gestures in Fit mode (vertical: backup/remove, horizontal: prev/next)
        let touch_swipe = gtk::GestureDrag::new();
        touch_swipe.set_touch_only(true);
        let canvas_weak = self.downgrade();
        touch_swipe.connect_drag_update(move |_, ox, oy| {
            let Some(c) = canvas_weak.upgrade() else {
                return;
            };
            let mut redraw = false;
            {
                let mut st = c.imp().state.borrow_mut();
                if matches!(st.zoom_mode.unwrap_or(ZoomMode::Fit), ZoomMode::Fit)
                    && oy.abs() > ox.abs() * 1.5
                {
                    st.swipe_offset_y = (oy * 0.22).clamp(-32.0, 32.0);
                    redraw = true;
                } else if st.swipe_offset_y != 0.0 {
                    st.swipe_offset_y = 0.0;
                    redraw = true;
                }
            }
            if redraw {
                c.queue_draw();
            }
        });
        let canvas_weak = self.downgrade();
        touch_swipe.connect_drag_end(move |_, ox, oy| {
            let Some(c) = canvas_weak.upgrade() else {
                return;
            };
            let (is_fit, cb_backup, cb_remove, cb_next, cb_prev) = {
                let mut st = c.imp().state.borrow_mut();
                st.swipe_offset_y = 0.0;
                (
                    matches!(st.zoom_mode.unwrap_or(ZoomMode::Fit), ZoomMode::Fit),
                    st.on_swipe_backup.clone(),
                    st.on_swipe_remove_backup.clone(),
                    st.on_swipe_next.clone(),
                    st.on_swipe_prev.clone(),
                )
            };
            c.queue_draw();
            if !is_fit {
                return;
            }
            if oy < -56.0 && oy.abs() > ox.abs() * 1.5 {
                if let Some(cb) = cb_backup {
                    cb();
                }
            } else if oy > 56.0 && oy.abs() > ox.abs() * 1.5 {
                if let Some(cb) = cb_remove {
                    cb();
                }
            } else if ox < -56.0 && ox.abs() > oy.abs() * 1.25 {
                if let Some(cb) = cb_next {
                    cb();
                }
            } else if ox > 56.0 && ox.abs() > oy.abs() * 1.25 {
                if let Some(cb) = cb_prev {
                    cb();
                }
            }
        });
        self.add_controller(touch_swipe);

        // Mouse wheel zoom centered on cursor
        let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
        let canvas_weak = self.downgrade();
        scroll.connect_scroll(move |_, _, dy| {
            let Some(c) = canvas_weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if c.imp().state.borrow().texture.is_none() {
                return glib::Propagation::Proceed;
            }
            let fit_s = c.fit_scale();
            let cur_scale = match c.imp().state.borrow().zoom_mode.unwrap_or(ZoomMode::Fit) {
                ZoomMode::Fit => fit_s,
                ZoomMode::Custom { scale, .. } => scale,
            };
            let factor = if dy < 0.0 { 1.15 } else { 1.0 / 1.15 };
            let mut next_scale = cur_scale * factor;

            // Snap cleanly to Fit or 100%
            if (next_scale - fit_s).abs() / fit_s.max(0.01) < 0.05
                && dy > 0.0
                && next_scale <= fit_s * 1.05
            {
                c.set_fit();
                return glib::Propagation::Stop;
            }
            if (next_scale - 1.0).abs() < 0.04 {
                next_scale = 1.0;
            }

            let (cx, cy) = c.imp().state.borrow().cursor_pos;
            let anchor = if cx > 0.0 && cy > 0.0 {
                (cx, cy)
            } else {
                (c.width() as f64 * 0.5, c.height() as f64 * 0.5)
            };
            c.zoom_to_scale_at(next_scale, anchor.0, anchor.1);
            glib::Propagation::Stop
        });
        self.add_controller(scroll);

        // Touchpad pinch-to-zoom
        let pinch = gtk::GestureZoom::new();
        let canvas_weak = self.downgrade();
        pinch.connect_begin(move |_, _| {
            if let Some(c) = canvas_weak.upgrade() {
                let fit_s = c.fit_scale();
                let cur = match c.imp().state.borrow().zoom_mode.unwrap_or(ZoomMode::Fit) {
                    ZoomMode::Fit => fit_s,
                    ZoomMode::Custom { scale, .. } => scale,
                };
                c.imp().state.borrow_mut().pinch_base_scale = cur;
            }
        });
        let canvas_weak = self.downgrade();
        pinch.connect_scale_changed(move |gesture, delta| {
            if let Some(c) = canvas_weak.upgrade() {
                let base = c.imp().state.borrow().pinch_base_scale;
                let fit_s = c.fit_scale();
                let mut next_scale = base * delta;
                if next_scale <= fit_s * 1.05 && delta < 1.0 {
                    c.set_fit();
                    return;
                }
                if (next_scale - 1.0).abs() < 0.04 {
                    next_scale = 1.0;
                }
                let (cx, cy) = gesture
                    .bounding_box_center()
                    .unwrap_or((c.width() as f64 * 0.5, c.height() as f64 * 0.5));
                c.zoom_to_scale_at(next_scale, cx, cy);
            }
        });
        self.add_controller(pinch);
    }
}

fn clamp_pan(
    pan_x: f64,
    pan_y: f64,
    widget_w: f64,
    widget_h: f64,
    draw_w: f64,
    draw_h: f64,
) -> (f64, f64) {
    let max_x = ((draw_w - widget_w) * 0.5).max(0.0);
    let max_y = ((draw_h - widget_h) * 0.5).max(0.0);
    (pan_x.clamp(-max_x, max_x), pan_y.clamp(-max_y, max_y))
}
