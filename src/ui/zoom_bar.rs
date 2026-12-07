use std::cell::Cell;
use std::rc::Rc;

use gtk4 as gtk;
use gtk4::prelude::*;

use crate::ui::canvas::{IrisCanvas, ZoomState};

const SLIDER_STEP: f64 = 0.01;
const SLIDER_PAGE: f64 = 0.1;
const BUTTON_ZOOM_FACTOR: f64 = 1.25;

/// Converts a normalized slider value `t` in `0.0..=1.0` to an absolute zoom factor
/// using a logarithmic curve between `min_zoom` (`Fit`) and `max_zoom`.
pub fn zoom_from_slider(t: f64, min_zoom: f64, max_zoom: f64) -> f64 {
    if min_zoom <= 0.0 || max_zoom <= min_zoom * 1.0001 {
        return min_zoom.max(0.01);
    }
    let ratio = max_zoom / min_zoom;
    min_zoom * ratio.powf(t.clamp(0.0, 1.0))
}

/// Converts an absolute zoom factor to the normalized logarithmic slider position `0.0..=1.0`.
pub fn slider_from_zoom(zoom: f64, min_zoom: f64, max_zoom: f64) -> f64 {
    if min_zoom <= 0.0 || max_zoom <= min_zoom * 1.0001 {
        return 0.0;
    }
    let ratio = max_zoom / min_zoom;
    ((zoom.max(min_zoom) / min_zoom).ln() / ratio.ln()).clamp(0.0, 1.0)
}

/// Compact floating zoom bar with logarithmic `gtk::Scale`, `-`/`+` step buttons,
/// and clickable `Fit`/`%` toggle button, bidirectionally synced with `IrisCanvas`.
pub struct IrisZoomBar {
    container: gtk::Box,
    adjustment: gtk::Adjustment,
    scale: gtk::Scale,
    value_btn: gtk::Button,
    value_label: gtk::Label,
    zoom_out_btn: gtk::Button,
    zoom_in_btn: gtk::Button,
    latest_state: Rc<Cell<ZoomState>>,
    is_syncing_from_canvas: Rc<Cell<bool>>,
    is_updating_from_slider: Rc<Cell<bool>>,
}

impl IrisZoomBar {
    pub fn new(canvas: &IrisCanvas) -> Self {
        let container = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        container.add_css_class("iris-zoom-bar");
        container.set_halign(gtk::Align::End);
        container.set_valign(gtk::Align::End);
        container.set_margin_end(18);
        container.set_margin_bottom(18);
        container.set_sensitive(false);

        let zoom_out_btn = gtk::Button::from_icon_name("zoom-out-symbolic");
        zoom_out_btn.add_css_class("flat");
        zoom_out_btn.add_css_class("circular");
        zoom_out_btn.add_css_class("iris-zoom-step-btn");
        zoom_out_btn.set_focusable(false);
        zoom_out_btn.set_tooltip_text(Some("Riduci zoom"));

        let adjustment = gtk::Adjustment::new(0.0, 0.0, 1.0, SLIDER_STEP, SLIDER_PAGE, 0.0);
        let scale = gtk::Scale::new(gtk::Orientation::Horizontal, Some(&adjustment));
        scale.set_draw_value(false);
        scale.set_width_request(124);
        scale.set_focusable(false);
        scale.add_css_class("iris-zoom-scale");
        scale.set_tooltip_text(Some("Regola zoom immagine"));

        let zoom_in_btn = gtk::Button::from_icon_name("zoom-in-symbolic");
        zoom_in_btn.add_css_class("flat");
        zoom_in_btn.add_css_class("circular");
        zoom_in_btn.add_css_class("iris-zoom-step-btn");
        zoom_in_btn.set_focusable(false);
        zoom_in_btn.set_tooltip_text(Some("Aumenta zoom"));

        let value_label = gtk::Label::new(Some("Fit"));
        value_label.add_css_class("numeric");
        value_label.add_css_class("iris-zoom-value-label");
        value_label.set_width_chars(5);
        value_label.set_xalign(0.5);

        let value_btn = gtk::Button::new();
        value_btn.set_child(Some(&value_label));
        value_btn.add_css_class("flat");
        value_btn.add_css_class("iris-zoom-value-btn");
        value_btn.set_focusable(false);
        value_btn.set_tooltip_text(Some("Alterna Adatta (Fit) / 100% (Z)"));

        container.append(&zoom_out_btn);
        container.append(&scale);
        container.append(&zoom_in_btn);
        container.append(&value_btn);

        let latest_state = Rc::new(Cell::new(canvas.zoom_state()));
        let is_syncing_from_canvas = Rc::new(Cell::new(false));
        let is_updating_from_slider = Rc::new(Cell::new(false));

        // Slider -> Canvas
        let canvas_weak = canvas.downgrade();
        let state_ref = Rc::clone(&latest_state);
        let syncing_guard = Rc::clone(&is_syncing_from_canvas);
        let slider_guard = Rc::clone(&is_updating_from_slider);
        adjustment.connect_value_changed(move |adj| {
            if syncing_guard.get() {
                return;
            }
            let Some(c) = canvas_weak.upgrade() else {
                return;
            };
            let zs = state_ref.get();
            if !zs.has_image {
                return;
            }
            let target_zoom = zoom_from_slider(adj.value(), zs.min_zoom, zs.max_zoom);
            slider_guard.set(true);
            c.set_zoom_from_ui(target_zoom);
            slider_guard.set(false);
        });

        // `-` button -> Canvas
        let canvas_weak = canvas.downgrade();
        zoom_out_btn.connect_clicked(move |_| {
            let Some(c) = canvas_weak.upgrade() else {
                return;
            };
            let zs = c.zoom_state();
            if !zs.has_image || zs.is_fit {
                return;
            }
            let next = zs.zoom_factor / BUTTON_ZOOM_FACTOR;
            c.set_zoom_from_ui(next);
        });

        // `+` button -> Canvas
        let canvas_weak = canvas.downgrade();
        zoom_in_btn.connect_clicked(move |_| {
            let Some(c) = canvas_weak.upgrade() else {
                return;
            };
            let zs = c.zoom_state();
            if !zs.has_image {
                return;
            }
            let base = if zs.is_fit {
                zs.fit_scale
            } else {
                zs.zoom_factor
            };
            c.set_zoom_from_ui(base * BUTTON_ZOOM_FACTOR);
        });

        // Clickable Fit / 100% label -> Canvas
        let canvas_weak = canvas.downgrade();
        value_btn.connect_clicked(move |_| {
            if let Some(c) = canvas_weak.upgrade() {
                c.toggle_fit_100_centered();
            }
        });

        Self {
            container,
            adjustment,
            scale,
            value_btn,
            value_label,
            zoom_out_btn,
            zoom_in_btn,
            latest_state,
            is_syncing_from_canvas,
            is_updating_from_slider,
        }
    }

    pub fn widget(&self) -> &gtk::Box {
        &self.container
    }

    /// Updates the slider and readout from the canvas without triggering feedback loops.
    pub fn sync_from_canvas(&self, state: ZoomState) {
        self.latest_state.set(state);
        self.container.set_sensitive(state.has_image);
        self.value_label.set_text(&state.label());

        if state.has_image && !state.is_fit {
            self.value_btn.add_css_class("iris-zoom-value-active");
        } else {
            self.value_btn.remove_css_class("iris-zoom-value-active");
        }

        self.zoom_out_btn
            .set_sensitive(state.has_image && !state.is_fit);
        self.zoom_in_btn
            .set_sensitive(state.has_image && state.zoom_factor < state.max_zoom * 0.999);
        self.scale.set_sensitive(state.has_image);
        self.value_btn.set_sensitive(state.has_image);

        if !self.is_updating_from_slider.get() {
            let t = if !state.has_image || state.is_fit {
                0.0
            } else {
                slider_from_zoom(state.zoom_factor, state.min_zoom, state.max_zoom)
            };
            self.is_syncing_from_canvas.set(true);
            self.adjustment.set_value(t);
            self.is_syncing_from_canvas.set(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_mapping_endpoints_and_roundtrip() {
        let min_z = 0.25;
        let max_z = 8.0;

        assert!((zoom_from_slider(0.0, min_z, max_z) - min_z).abs() < 1e-9);
        assert!((zoom_from_slider(1.0, min_z, max_z) - max_z).abs() < 1e-9);
        assert_eq!(slider_from_zoom(min_z, min_z, max_z), 0.0);
        assert_eq!(slider_from_zoom(max_z, min_z, max_z), 1.0);

        for &z in &[0.3, 0.5, 1.0, 1.5, 2.0, 4.0, 6.5] {
            let t = slider_from_zoom(z, min_z, max_z);
            let rt = zoom_from_slider(t, min_z, max_z);
            assert!((rt - z).abs() < 1e-9, "roundtrip failed for {z}: {rt}");
        }
    }

    #[test]
    fn log_mapping_handles_degenerate_bounds() {
        assert_eq!(slider_from_zoom(2.0, 2.0, 2.0), 0.0);
        assert!((zoom_from_slider(0.5, 2.0, 2.0) - 2.0).abs() < 1e-9);
    }
}
