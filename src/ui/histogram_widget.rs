use std::cell::RefCell;
use std::rc::Rc;

use gtk4 as gtk;
use gtk4::cairo;
use gtk4::prelude::*;

use crate::core::types::{NormalizedHistogram, RgbHistogram};

/// Compact live RGB + Luminance histogram widget (~110 px tall).
#[derive(Clone)]
pub struct HistogramWidget {
    container: gtk::Box,
    area: gtk::DrawingArea,
    data: Rc<RefCell<Option<NormalizedHistogram>>>,
}

impl Default for HistogramWidget {
    fn default() -> Self {
        Self::new()
    }
}

impl HistogramWidget {
    pub fn new() -> Self {
        let container = gtk::Box::new(gtk::Orientation::Vertical, 0);
        container.add_css_class("iris-histogram-frame");

        let area = gtk::DrawingArea::new();
        area.set_content_height(110);
        area.set_hexpand(true);

        let data: Rc<RefCell<Option<NormalizedHistogram>>> = Rc::new(RefCell::new(None));
        let data_draw = Rc::clone(&data);

        area.set_draw_func(move |_, cr, width, height| {
            let w = width as f64;
            let h = height as f64;
            if w <= 2.0 || h <= 2.0 {
                return;
            }

            // Subtle 4-stop vertical grid
            cr.set_source_rgba(1.0, 1.0, 1.0, 0.08);
            cr.set_line_width(1.0);
            for stop in 1..4 {
                let x = (w * stop as f64 / 4.0).round() + 0.5;
                cr.move_to(x, 0.0);
                cr.line_to(x, h);
            }
            let _ = cr.stroke();

            let borrowed = data_draw.borrow();
            let Some(hist) = borrowed.as_ref() else {
                return;
            };

            // Additive/alpha blended RGB filled curves
            draw_channel_area(cr, &hist.r, w, h, (0.937, 0.267, 0.267, 0.36)); // #ef4444
            draw_channel_area(cr, &hist.g, w, h, (0.133, 0.773, 0.369, 0.36)); // #22c55e
            draw_channel_area(cr, &hist.b, w, h, (0.231, 0.510, 0.965, 0.36)); // #3b82f6

            // Thin crisp white Luminance curve
            draw_luma_line(cr, &hist.luma, w, h);
        });

        container.append(&area);

        Self {
            container,
            area,
            data,
        }
    }

    pub fn widget(&self) -> &gtk::Box {
        &self.container
    }

    pub fn set_histogram(&self, hist: &RgbHistogram) {
        *self.data.borrow_mut() = Some(hist.normalized());
        self.area.queue_draw();
    }

    pub fn clear(&self) {
        *self.data.borrow_mut() = None;
        self.area.queue_draw();
    }
}

fn draw_channel_area(
    cr: &cairo::Context,
    bins: &[f32; 256],
    w: f64,
    h: f64,
    (r, g, b, a): (f64, f64, f64, f64),
) {
    cr.set_source_rgba(r, g, b, a);
    cr.move_to(0.0, h);
    for (i, &val) in bins.iter().enumerate() {
        let x = (i as f64 / 255.0) * w;
        let y = h - (val as f64 * (h - 4.0));
        cr.line_to(x, y);
    }
    cr.line_to(w, h);
    cr.close_path();
    let _ = cr.fill();
}

fn draw_luma_line(cr: &cairo::Context, bins: &[f32; 256], w: f64, h: f64) {
    cr.set_source_rgba(1.0, 1.0, 1.0, 0.78);
    cr.set_line_width(1.25);
    for (i, &val) in bins.iter().enumerate() {
        let x = (i as f64 / 255.0) * w;
        let y = h - (val as f64 * (h - 4.0));
        if i == 0 {
            cr.move_to(x, y);
        } else {
            cr.line_to(x, y);
        }
    }
    let _ = cr.stroke();
}
