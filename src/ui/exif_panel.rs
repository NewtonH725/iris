use adw::prelude::*;
use gtk4 as gtk;
use libadwaita as adw;

use crate::core::types::{AssetKind, DecodedImage, ExifInfo, PhotoAsset};
use crate::ui::histogram_widget::HistogramWidget;

/// Collapsible GNOME sidebar displaying live RGB histogram, exposure/optics, and file metadata.
pub struct ExifPanel {
    root: gtk::ScrolledWindow,
    histogram: HistogramWidget,
    row_camera: adw::ActionRow,
    row_lens: adw::ActionRow,
    row_focal: adw::ActionRow,
    row_shutter: adw::ActionRow,
    row_aperture: adw::ActionRow,
    row_iso: adw::ActionRow,
    row_filename: adw::ActionRow,
    kind_badge: gtk::Label,
    row_color: adw::ActionRow,
    row_resolution: adw::ActionRow,
    row_size: adw::ActionRow,
    row_date: adw::ActionRow,
    row_source: adw::ActionRow,
}

impl Default for ExifPanel {
    fn default() -> Self {
        Self::new()
    }
}

impl ExifPanel {
    pub fn new() -> Self {
        let content = gtk::Box::new(gtk::Orientation::Vertical, 16);
        content.set_margin_top(16);
        content.set_margin_bottom(20);
        content.set_margin_start(14);
        content.set_margin_end(14);

        // 1. Histogram section
        let hist_group = adw::PreferencesGroup::builder()
            .title("Istogramma RGB")
            .build();
        let histogram = HistogramWidget::new();
        hist_group.add(histogram.widget());
        content.append(&hist_group);

        // 2. Exposure & Optics
        let optics_group = adw::PreferencesGroup::builder()
            .title("Esposizione &amp; Ottica")
            .build();
        let row_camera = make_kv_row("Fotocamera");
        let row_lens = make_kv_row("Obiettivo");
        let row_focal = make_kv_row("Lunghezza focale");
        let row_shutter = make_kv_row("Tempo di scatto");
        let row_aperture = make_kv_row("Diaframma");
        let row_iso = make_kv_row("ISO");
        optics_group.add(&row_camera);
        optics_group.add(&row_lens);
        optics_group.add(&row_focal);
        optics_group.add(&row_shutter);
        optics_group.add(&row_aperture);
        optics_group.add(&row_iso);
        content.append(&optics_group);

        // 3. File & Color
        let file_group = adw::PreferencesGroup::builder()
            .title("File &amp; Colore")
            .build();
        let row_filename = make_kv_row("File");
        let kind_badge = gtk::Label::new(Some("—"));
        kind_badge.set_valign(gtk::Align::Center);
        kind_badge.add_css_class("iris-badge");
        row_filename.add_suffix(&kind_badge);

        let row_color = make_kv_row("Profilo colore");
        let row_resolution = make_kv_row("Risoluzione");
        let row_size = make_kv_row("Dimensione");
        let row_date = make_kv_row("Data scatto");
        let row_source = make_kv_row("Sorgente decodifica");

        file_group.add(&row_filename);
        file_group.add(&row_color);
        file_group.add(&row_resolution);
        file_group.add(&row_size);
        file_group.add(&row_date);
        file_group.add(&row_source);
        content.append(&file_group);

        let root = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vscrollbar_policy(gtk::PolicyType::Automatic)
            .child(&content)
            .build();
        root.set_size_request(310, -1);
        root.add_css_class("iris-sidebar");

        Self {
            root,
            histogram,
            row_camera,
            row_lens,
            row_focal,
            row_shutter,
            row_aperture,
            row_iso,
            row_filename,
            kind_badge,
            row_color,
            row_resolution,
            row_size,
            row_date,
            row_source,
        }
    }

    pub fn widget(&self) -> &gtk::ScrolledWindow {
        &self.root
    }

    pub fn update(&self, asset: &PhotoAsset, decoded: &DecodedImage) {
        self.histogram.set_histogram(&decoded.histogram);
        let exif = &decoded.exif;

        self.row_camera
            .set_subtitle(exif.camera_model.as_deref().unwrap_or("—"));
        self.row_lens
            .set_subtitle(exif.lens_model.as_deref().unwrap_or("—"));

        let focal_str = match (exif.focal_length_mm, exif.focal_length_35mm) {
            (Some(fl), Some(fl35)) => format!("{fl:.0} mm ({fl35} mm eq.)"),
            (Some(fl), None) => format!("{fl:.0} mm"),
            _ => "—".to_string(),
        };
        self.row_focal.set_subtitle(&focal_str);

        self.row_shutter
            .set_subtitle(exif.shutter_speed.as_deref().unwrap_or("—"));
        let ap_str = exif
            .aperture
            .map(|a| format!("f/{a:.1}"))
            .unwrap_or_else(|| "—".to_string());
        self.row_aperture.set_subtitle(&ap_str);

        let iso_str = exif
            .iso
            .map(|i| i.to_string())
            .unwrap_or_else(|| "—".to_string());
        self.row_iso.set_subtitle(&iso_str);

        let display_name = asset
            .primary_path()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or(&asset.stem);
        self.row_filename.set_subtitle(display_name);

        apply_kind_badge(&self.kind_badge, asset.kind);
        self.row_color.set_subtitle(&exif.color_profile);
        self.row_resolution
            .set_subtitle(&format!("{} × {} px", decoded.width, decoded.height));
        self.row_size
            .set_subtitle(&format_file_size(asset.file_size_bytes));
        self.row_date
            .set_subtitle(exif.date_taken.as_deref().unwrap_or("—"));
        self.row_source.set_subtitle(&decoded.source_label);
    }

    pub fn clear(&self) {
        self.histogram.clear();
        for row in [
            &self.row_camera,
            &self.row_lens,
            &self.row_focal,
            &self.row_shutter,
            &self.row_aperture,
            &self.row_iso,
            &self.row_filename,
            &self.row_color,
            &self.row_resolution,
            &self.row_size,
            &self.row_date,
            &self.row_source,
        ] {
            row.set_subtitle("—");
        }
        self.kind_badge.set_text("—");
    }
}

fn make_kv_row(title: &str) -> adw::ActionRow {
    adw::ActionRow::builder()
        .title(title)
        .subtitle("—")
        .subtitle_selectable(true)
        .use_markup(false)
        .build()
}

pub fn apply_kind_badge(label: &gtk::Label, kind: AssetKind) {
    label.remove_css_class("iris-badge-raw-jpg");
    label.remove_css_class("iris-badge-raw");
    label.remove_css_class("iris-badge-jpg");
    match kind {
        AssetKind::RawPlusJpg => {
            label.set_text("RAW+JPG");
            label.add_css_class("iris-badge-raw-jpg");
        }
        AssetKind::RawOnly => {
            label.set_text("RAW");
            label.add_css_class("iris-badge-raw");
        }
        AssetKind::JpgOnly => {
            label.set_text("JPG");
            label.add_css_class("iris-badge-jpg");
        }
    }
}

/// Formats the compact floating bottom pill string (e.g. `33mm · f/2.0 · 1/500s · ISO 400 · sRGB`).
pub fn format_exif_pill(exif: &ExifInfo) -> String {
    let mut parts = Vec::with_capacity(5);
    if let Some(fl) = exif.focal_length_mm {
        parts.push(format!("{fl:.0}mm"));
    }
    if let Some(ap) = exif.aperture {
        parts.push(format!("f/{ap:.1}"));
    }
    if let Some(ref ss) = exif.shutter_speed {
        parts.push(ss.clone());
    }
    if let Some(iso) = exif.iso {
        parts.push(format!("ISO {iso}"));
    }
    parts.push(exif.color_profile.clone());
    parts.join("  ·  ")
}

fn format_file_size(bytes: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    const KIB: f64 = 1024.0;
    if bytes as f64 >= MIB {
        format!("{:.1} MB", bytes as f64 / MIB)
    } else if bytes as f64 >= KIB {
        format!("{:.0} KB", bytes as f64 / KIB)
    } else {
        format!("{bytes} B")
    }
}
