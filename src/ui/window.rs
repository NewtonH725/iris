use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use adw::prelude::*;
use adw::subclass::prelude::*;
use gtk4 as gtk;
use gtk4::{gdk, gio, glib};
use libadwaita as adw;

use crate::core::cache::ImageCache;
use crate::core::decoder::decode_full_preview;
use crate::core::scanner::{scan_path, SortOrder};
use crate::core::types::{DecodedImage, IrisResult, PhotoAsset};
use crate::ui::canvas::IrisCanvas;
use crate::ui::exif_panel::{apply_kind_badge, format_exif_pill, ExifPanel};
use crate::ui::update_dialog::spawn_update_check;

const SPINNER_DELAY_MS: u64 = 120;
const FULLSCREEN_HIDE_MS: u64 = 2000;

struct DecodeMsg {
    asset_id: usize,
    epoch: u64,
    result: IrisResult<Arc<DecodedImage>>,
}

struct WindowState {
    assets: Vec<PhotoAsset>,
    current_idx: usize,
    cache: Arc<ImageCache>,
    decode_tx: async_channel::Sender<DecodeMsg>,
    spinner_timer: Option<glib::SourceId>,
    fullscreen_timer: Option<glib::SourceId>,
    pill_enabled: bool,
    is_fullscreen: bool,
    toast_overlay: Option<adw::ToastOverlay>,
    split_view: Option<adw::OverlaySplitView>,
    stack: Option<gtk::Stack>,
    canvas: Option<IrisCanvas>,
    exif_panel: Option<Rc<ExifPanel>>,
    header_bar: Option<adw::HeaderBar>,
    title_label: Option<gtk::Label>,
    counter_label: Option<gtk::Label>,
    kind_badge: Option<gtk::Label>,
    zoom_pill: Option<gtk::Label>,
    exif_pill: Option<gtk::Label>,
    prev_btn: Option<gtk::Button>,
    next_btn: Option<gtk::Button>,
    spinner_box: Option<gtk::Box>,
    spinner: Option<gtk::Spinner>,
    content_overlay: Option<gtk::Overlay>,
}

impl Default for WindowState {
    fn default() -> Self {
        let (decode_tx, _) = async_channel::unbounded();
        Self {
            assets: Vec::new(),
            current_idx: 0,
            cache: Arc::new(ImageCache::with_defaults()),
            decode_tx,
            spinner_timer: None,
            fullscreen_timer: None,
            pill_enabled: true,
            is_fullscreen: false,
            toast_overlay: None,
            split_view: None,
            stack: None,
            canvas: None,
            exif_panel: None,
            header_bar: None,
            title_label: None,
            counter_label: None,
            kind_badge: None,
            zoom_pill: None,
            exif_pill: None,
            prev_btn: None,
            next_btn: None,
            spinner_box: None,
            spinner: None,
            content_overlay: None,
        }
    }
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct IrisWindow {
        pub(super) state: RefCell<WindowState>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for IrisWindow {
        const NAME: &'static str = "IrisWindow";
        type Type = super::IrisWindow;
        type ParentType = adw::ApplicationWindow;
    }

    impl ObjectImpl for IrisWindow {
        fn constructed(&self) {
            self.parent_constructed();
            let obj = self.obj();
            obj.set_title(Some("Iris"));
            obj.set_default_size(1360, 860);
            obj.build_ui();
        }
    }

    impl WidgetImpl for IrisWindow {}
    impl WindowImpl for IrisWindow {}
    impl ApplicationWindowImpl for IrisWindow {}
    impl AdwApplicationWindowImpl for IrisWindow {}
}

glib::wrapper! {
    pub struct IrisWindow(ObjectSubclass<imp::IrisWindow>)
        @extends adw::ApplicationWindow, gtk::ApplicationWindow, gtk::Window, gtk::Widget,
        @implements gio::ActionGroup, gio::ActionMap, gtk::Accessible, gtk::Buildable,
                    gtk::ConstraintTarget, gtk::Native, gtk::Root, gtk::ShortcutManager;
}

impl IrisWindow {
    pub fn new(app: &adw::Application, initial_path: Option<PathBuf>) -> Self {
        let win: Self = glib::Object::builder().property("application", app).build();

        if let Some(path) = initial_path {
            win.open_path(path);
        }

        if let Some(toasts) = win.imp().state.borrow().toast_overlay.clone() {
            spawn_update_check(win.upcast_ref::<adw::ApplicationWindow>(), &toasts);
        }

        win
    }

    /// Scans a file or directory and displays its photos.
    pub fn open_path(&self, path: PathBuf) {
        let (tx, rx) = async_channel::bounded::<IrisResult<crate::core::scanner::ScanResult>>(1);
        std::thread::spawn(move || {
            let res = scan_path(&path, SortOrder::NaturalName);
            let _ = tx.send_blocking(res);
        });

        let win_weak = self.downgrade();
        glib::spawn_future_local(async move {
            let Some(win) = win_weak.upgrade() else {
                return;
            };
            match rx.recv().await {
                Ok(Ok(scan)) => {
                    if scan.assets.is_empty() {
                        win.show_toast("Nessuna foto RAW o JPG trovata nella cartella.");
                        return;
                    }
                    let start_idx = scan.selected_index.unwrap_or(0);
                    {
                        let mut st = win.imp().state.borrow_mut();
                        st.assets = scan.assets;
                        st.current_idx = start_idx;
                    }
                    if let Some(stack) = win.imp().state.borrow().stack.clone() {
                        stack.set_visible_child_name("viewer");
                    }
                    win.display_current_asset();
                }
                Ok(Err(e)) => {
                    win.show_toast(&format!("Impossibile aprire il percorso: {e}"));
                }
                Err(_) => {}
            }
        });
    }

    fn build_ui(&self) {
        let (decode_tx, decode_rx) = async_channel::unbounded::<DecodeMsg>();
        self.imp().state.borrow_mut().decode_tx = decode_tx;

        // Async decode receiver loop on GTK MainContext
        let win_weak = self.downgrade();
        glib::spawn_future_local(async move {
            while let Ok(msg) = decode_rx.recv().await {
                if let Some(win) = win_weak.upgrade() {
                    win.on_decode_finished(msg);
                }
            }
        });

        // Empty state (adw::StatusPage)
        let open_empty_btn = gtk::Button::builder()
            .label("Apri cartella o foto")
            .halign(gtk::Align::Center)
            .build();
        open_empty_btn.add_css_class("suggested-action");
        open_empty_btn.add_css_class("pill");
        let win_weak = self.downgrade();
        open_empty_btn.connect_clicked(move |_| {
            if let Some(win) = win_weak.upgrade() {
                win.show_open_dialog();
            }
        });

        let status_page = adw::StatusPage::builder()
            .title("Iris")
            .description("Visualizzatore RAW nativo ad alte prestazioni.\nTrascina qui una foto o apri una cartella.")
            .icon_name("camera-photo-symbolic")
            .child(&open_empty_btn)
            .build();
        status_page.add_css_class("iris-canvas-bg");

        // GPU Canvas
        let canvas = IrisCanvas::new();
        let win_weak = self.downgrade();
        canvas.set_on_zoom_changed(move |label| {
            if let Some(win) = win_weak.upgrade() {
                if let Some(zp) = win.imp().state.borrow().zoom_pill.as_ref() {
                    zp.set_text(label);
                }
            }
        });

        let stack = gtk::Stack::new();
        stack.set_transition_type(gtk::StackTransitionType::Crossfade);
        stack.set_transition_duration(120);
        stack.add_named(&status_page, Some("empty"));
        stack.add_named(&canvas, Some("viewer"));
        stack.set_visible_child_name("empty");

        // HeaderBar Overlay
        let header_bar = adw::HeaderBar::new();
        header_bar.add_css_class("iris-header-overlay");
        header_bar.set_valign(gtk::Align::Start);
        header_bar.set_show_title(false);

        let open_btn = gtk::Button::from_icon_name("document-open-symbolic");
        open_btn.set_tooltip_text(Some("Apri foto o cartella (Ctrl+O)"));
        let win_weak = self.downgrade();
        open_btn.connect_clicked(move |_| {
            if let Some(win) = win_weak.upgrade() {
                win.show_open_dialog();
            }
        });

        let title_label = gtk::Label::new(Some("Iris"));
        title_label.add_css_class("heading");
        title_label.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        title_label.set_max_width_chars(32);

        let counter_label = gtk::Label::new(None);
        counter_label.add_css_class("dim-label");
        counter_label.add_css_class("numeric");

        let kind_badge = gtk::Label::new(None);
        kind_badge.add_css_class("iris-badge");
        kind_badge.set_visible(false);

        let zoom_pill = gtk::Label::new(Some("Fit"));
        zoom_pill.add_css_class("iris-zoom-pill");
        zoom_pill.set_visible(false);

        let left_box = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        left_box.append(&open_btn);
        left_box.append(&title_label);
        left_box.append(&counter_label);
        left_box.append(&kind_badge);
        left_box.append(&zoom_pill);
        header_bar.pack_start(&left_box);

        let fullscreen_btn = gtk::Button::from_icon_name("view-fullscreen-symbolic");
        fullscreen_btn.set_tooltip_text(Some("Schermo intero (F11)"));
        let win_weak = self.downgrade();
        fullscreen_btn.connect_clicked(move |_| {
            if let Some(win) = win_weak.upgrade() {
                win.toggle_fullscreen();
            }
        });

        let sidebar_btn = gtk::ToggleButton::new();
        sidebar_btn.set_icon_name("info-symbolic");
        sidebar_btn.set_tooltip_text(Some("Pannello EXIF & Istogramma (I)"));

        let pill_btn = gtk::ToggleButton::new();
        pill_btn.set_icon_name("view-reveal-symbolic");
        pill_btn.set_active(true);
        pill_btn.set_tooltip_text(Some("Pillola dati di scatto (Tab)"));
        let win_weak = self.downgrade();
        pill_btn.connect_toggled(move |btn| {
            if let Some(win) = win_weak.upgrade() {
                win.set_pill_enabled(btn.is_active());
            }
        });

        header_bar.pack_end(&fullscreen_btn);
        header_bar.pack_end(&sidebar_btn);
        header_bar.pack_end(&pill_btn);

        // Edge navigation arrows
        let prev_btn = gtk::Button::from_icon_name("go-previous-symbolic");
        prev_btn.add_css_class("iris-nav-btn");
        prev_btn.set_halign(gtk::Align::Start);
        prev_btn.set_valign(gtk::Align::Center);
        prev_btn.set_margin_start(16);
        prev_btn.set_visible(false);
        let win_weak = self.downgrade();
        prev_btn.connect_clicked(move |_| {
            if let Some(win) = win_weak.upgrade() {
                win.step_asset(-1);
            }
        });

        let next_btn = gtk::Button::from_icon_name("go-next-symbolic");
        next_btn.add_css_class("iris-nav-btn");
        next_btn.set_halign(gtk::Align::End);
        next_btn.set_valign(gtk::Align::Center);
        next_btn.set_margin_end(16);
        next_btn.set_visible(false);
        let win_weak = self.downgrade();
        next_btn.connect_clicked(move |_| {
            if let Some(win) = win_weak.upgrade() {
                win.step_asset(1);
            }
        });

        // Floating EXIF pill
        let exif_pill = gtk::Label::new(None);
        exif_pill.add_css_class("iris-exif-pill");
        exif_pill.set_halign(gtk::Align::Center);
        exif_pill.set_valign(gtk::Align::End);
        exif_pill.set_margin_bottom(18);
        exif_pill.set_visible(false);

        // Delayed loading spinner pill (only shown after 120ms on cache miss)
        let spinner = gtk::Spinner::new();
        let spinner_lbl = gtk::Label::new(Some("Decodifica…"));
        let spinner_box = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        spinner_box.add_css_class("iris-spinner-pill");
        spinner_box.set_halign(gtk::Align::Center);
        spinner_box.set_valign(gtk::Align::Center);
        spinner_box.append(&spinner);
        spinner_box.append(&spinner_lbl);
        spinner_box.set_visible(false);

        // Content Overlay
        let content_overlay = gtk::Overlay::new();
        content_overlay.set_child(Some(&stack));
        content_overlay.add_overlay(&header_bar);
        content_overlay.add_overlay(&prev_btn);
        content_overlay.add_overlay(&next_btn);
        content_overlay.add_overlay(&exif_pill);
        content_overlay.add_overlay(&spinner_box);

        // Right EXIF Sidebar via adw::OverlaySplitView
        let exif_panel = Rc::new(ExifPanel::new());
        let split_view = adw::OverlaySplitView::builder()
            .sidebar_position(gtk::PackType::End)
            .show_sidebar(false)
            .content(&content_overlay)
            .sidebar(exif_panel.widget())
            .build();
        split_view
            .bind_property("show-sidebar", &sidebar_btn, "active")
            .bidirectional()
            .sync_create()
            .build();

        let toast_overlay = adw::ToastOverlay::new();
        toast_overlay.set_child(Some(&split_view));
        self.set_content(Some(&toast_overlay));

        {
            let mut st = self.imp().state.borrow_mut();
            st.toast_overlay = Some(toast_overlay);
            st.split_view = Some(split_view);
            st.stack = Some(stack);
            st.canvas = Some(canvas);
            st.exif_panel = Some(exif_panel);
            st.header_bar = Some(header_bar);
            st.title_label = Some(title_label);
            st.counter_label = Some(counter_label);
            st.kind_badge = Some(kind_badge);
            st.zoom_pill = Some(zoom_pill);
            st.exif_pill = Some(exif_pill);
            st.prev_btn = Some(prev_btn);
            st.next_btn = Some(next_btn);
            st.spinner_box = Some(spinner_box);
            st.spinner = Some(spinner);
            st.content_overlay = Some(content_overlay);
        }

        self.setup_shortcuts();
        self.setup_drop_target();
        self.setup_fullscreen_motion();
    }

    fn display_current_asset(&self) {
        let (asset, total, idx, cache, decode_tx) = {
            let mut st = self.imp().state.borrow_mut();
            if let Some(id) = st.spinner_timer.take() {
                id.remove();
            }
            if st.assets.is_empty() {
                return;
            }
            let idx = st.current_idx.min(st.assets.len() - 1);
            st.current_idx = idx;
            (
                st.assets[idx].clone(),
                st.assets.len(),
                idx,
                Arc::clone(&st.cache),
                st.decode_tx.clone(),
            )
        };

        self.update_header_meta(&asset, idx, total);

        // Cache hit: zero-flicker swap in the exact same frame
        if let Some(decoded) = cache.peek_full(asset.id) {
            self.hide_spinner();
            self.apply_decoded(&asset, &decoded);
            let assets = self.imp().state.borrow().assets.clone();
            cache.prefetch_around(&assets, idx);
            return;
        }

        // Cache miss: advance epoch, arm 120ms spinner timer, decode in background thread
        let epoch = cache.advance_epoch();
        let win_weak = self.downgrade();
        let cache_for_timer = Arc::clone(&cache);
        let timer_id =
            glib::timeout_add_local_once(Duration::from_millis(SPINNER_DELAY_MS), move || {
                let Some(win) = win_weak.upgrade() else {
                    return;
                };
                win.imp().state.borrow_mut().spinner_timer = None;
                if cache_for_timer.current_epoch() == epoch {
                    win.show_spinner();
                }
            });
        self.imp().state.borrow_mut().spinner_timer = Some(timer_id);

        let asset_id = asset.id;
        rayon::spawn(move || {
            let res = decode_full_preview(&asset).map(Arc::new);
            if let Ok(ref img) = res {
                if cache.current_epoch() == epoch {
                    cache.insert_full(asset_id, Arc::clone(img));
                }
            }
            let _ = decode_tx.send_blocking(DecodeMsg {
                asset_id,
                epoch,
                result: res,
            });
        });
    }

    fn on_decode_finished(&self, msg: DecodeMsg) {
        let (current_epoch, current_asset, idx, cache) = {
            let st = self.imp().state.borrow();
            let Some(asset) = st.assets.get(st.current_idx).cloned() else {
                return;
            };
            (
                st.cache.current_epoch(),
                asset,
                st.current_idx,
                Arc::clone(&st.cache),
            )
        };

        if msg.epoch != current_epoch || msg.asset_id != current_asset.id {
            return;
        }

        self.hide_spinner();

        match msg.result {
            Ok(decoded) => {
                self.apply_decoded(&current_asset, &decoded);
                let assets = self.imp().state.borrow().assets.clone();
                cache.prefetch_around(&assets, idx);
            }
            Err(e) => {
                self.show_toast(&format!("Errore decodifica {}: {e}", current_asset.stem));
            }
        }
    }

    fn apply_decoded(&self, asset: &PhotoAsset, decoded: &DecodedImage) {
        let st = self.imp().state.borrow();
        if let Some(canvas) = &st.canvas {
            canvas.set_image(decoded);
        }
        if let Some(panel) = &st.exif_panel {
            panel.update(asset, decoded);
        }
        if let Some(pill) = &st.exif_pill {
            let text = format_exif_pill(&decoded.exif);
            pill.set_text(&text);
            pill.set_visible(st.pill_enabled && !text.is_empty());
        }
    }

    fn update_header_meta(&self, asset: &PhotoAsset, idx: usize, total: usize) {
        let st = self.imp().state.borrow();
        let display_name = asset
            .primary_path()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or(&asset.stem);
        self.set_title(Some(&format!("{display_name} — Iris")));

        if let Some(lbl) = &st.title_label {
            lbl.set_text(display_name);
        }
        if let Some(cnt) = &st.counter_label {
            cnt.set_text(&format!("{} / {}", idx + 1, total));
        }
        if let Some(badge) = &st.kind_badge {
            apply_kind_badge(badge, asset.kind);
            badge.set_visible(true);
        }
        if let Some(zp) = &st.zoom_pill {
            zp.set_visible(true);
        }
        if let Some(prev) = &st.prev_btn {
            prev.set_visible(total > 1);
            prev.set_sensitive(idx > 0);
        }
        if let Some(next) = &st.next_btn {
            next.set_visible(total > 1);
            next.set_sensitive(idx + 1 < total);
        }
    }

    fn step_asset(&self, delta: isize) {
        let changed = {
            let mut st = self.imp().state.borrow_mut();
            if st.assets.is_empty() {
                return;
            }
            let target = (st.current_idx as isize + delta)
                .clamp(0, st.assets.len().saturating_sub(1) as isize)
                as usize;
            if target != st.current_idx {
                st.current_idx = target;
                true
            } else {
                false
            }
        };
        if changed {
            self.display_current_asset();
        }
    }

    fn jump_to(&self, idx: usize) {
        let changed = {
            let mut st = self.imp().state.borrow_mut();
            if st.assets.is_empty() {
                return;
            }
            let target = idx.min(st.assets.len() - 1);
            if target != st.current_idx {
                st.current_idx = target;
                true
            } else {
                false
            }
        };
        if changed {
            self.display_current_asset();
        }
    }

    fn show_spinner(&self) {
        let st = self.imp().state.borrow();
        if let Some(sp) = &st.spinner {
            sp.start();
        }
        if let Some(bx) = &st.spinner_box {
            bx.set_visible(true);
        }
    }

    fn hide_spinner(&self) {
        let mut st = self.imp().state.borrow_mut();
        if let Some(id) = st.spinner_timer.take() {
            id.remove();
        }
        if let Some(sp) = &st.spinner {
            sp.stop();
        }
        if let Some(bx) = &st.spinner_box {
            bx.set_visible(false);
        }
    }

    fn set_pill_enabled(&self, enabled: bool) {
        let mut st = self.imp().state.borrow_mut();
        st.pill_enabled = enabled;
        if let Some(pill) = &st.exif_pill {
            pill.set_visible(enabled && !st.assets.is_empty() && !pill.text().is_empty());
        }
    }

    fn toggle_fullscreen(&self) {
        let currently_fs = self.imp().state.borrow().is_fullscreen;
        if currently_fs {
            self.exit_fullscreen();
        } else {
            self.imp().state.borrow_mut().is_fullscreen = true;
            self.fullscreen();
            self.arm_fullscreen_hide_timer();
        }
    }

    fn exit_fullscreen(&self) {
        {
            let mut st = self.imp().state.borrow_mut();
            st.is_fullscreen = false;
            if let Some(id) = st.fullscreen_timer.take() {
                id.remove();
            }
        }
        self.unfullscreen();
        self.set_chrome_visible(true);
    }

    fn set_chrome_visible(&self, visible: bool) {
        let st = self.imp().state.borrow();
        for w in [
            st.header_bar
                .as_ref()
                .map(|w| w.upcast_ref::<gtk::Widget>()),
            st.prev_btn.as_ref().map(|w| w.upcast_ref::<gtk::Widget>()),
            st.next_btn.as_ref().map(|w| w.upcast_ref::<gtk::Widget>()),
            st.exif_pill.as_ref().map(|w| w.upcast_ref::<gtk::Widget>()),
        ]
        .into_iter()
        .flatten()
        {
            if visible {
                w.remove_css_class("iris-hidden-chrome");
            } else {
                w.add_css_class("iris-hidden-chrome");
            }
        }

        if let Some(overlay) = &st.content_overlay {
            if visible {
                overlay.set_cursor(None);
            } else if let Some(none_cursor) = gdk::Cursor::from_name("none", None) {
                overlay.set_cursor(Some(&none_cursor));
            }
        }
    }

    fn arm_fullscreen_hide_timer(&self) {
        let is_fs = self.imp().state.borrow().is_fullscreen;
        if !is_fs {
            return;
        }
        {
            let mut st = self.imp().state.borrow_mut();
            if let Some(id) = st.fullscreen_timer.take() {
                id.remove();
            }
        }
        self.set_chrome_visible(true);

        let win_weak = self.downgrade();
        let timer_id =
            glib::timeout_add_local_once(Duration::from_millis(FULLSCREEN_HIDE_MS), move || {
                let Some(win) = win_weak.upgrade() else {
                    return;
                };
                let still_fs = {
                    let mut st = win.imp().state.borrow_mut();
                    st.fullscreen_timer = None;
                    st.is_fullscreen
                };
                if still_fs {
                    win.set_chrome_visible(false);
                }
            });
        self.imp().state.borrow_mut().fullscreen_timer = Some(timer_id);
    }

    fn setup_fullscreen_motion(&self) {
        let motion = gtk::EventControllerMotion::new();
        let win_weak = self.downgrade();
        motion.connect_motion(move |_, _, _| {
            if let Some(win) = win_weak.upgrade() {
                if win.imp().state.borrow().is_fullscreen {
                    win.arm_fullscreen_hide_timer();
                }
            }
        });
        if let Some(overlay) = self.imp().state.borrow().content_overlay.as_ref() {
            overlay.add_controller(motion);
        }
    }

    fn setup_shortcuts(&self) {
        let key_ctrl = gtk::EventControllerKey::new();
        let win_weak = self.downgrade();
        key_ctrl.connect_key_pressed(move |_, key, _, mods| {
            let Some(win) = win_weak.upgrade() else {
                return glib::Propagation::Proceed;
            };

            if mods.contains(gdk::ModifierType::CONTROL_MASK) && key == gdk::Key::o {
                win.show_open_dialog();
                return glib::Propagation::Stop;
            }

            match key {
                gdk::Key::Right | gdk::Key::Page_Down | gdk::Key::space => {
                    win.step_asset(1);
                    glib::Propagation::Stop
                }
                gdk::Key::Left | gdk::Key::Page_Up => {
                    win.step_asset(-1);
                    glib::Propagation::Stop
                }
                gdk::Key::Home => {
                    win.jump_to(0);
                    glib::Propagation::Stop
                }
                gdk::Key::End => {
                    let last = win.imp().state.borrow().assets.len().saturating_sub(1);
                    win.jump_to(last);
                    glib::Propagation::Stop
                }
                gdk::Key::z | gdk::Key::Z | gdk::Key::_1 => {
                    if let Some(canvas) = win.imp().state.borrow().canvas.as_ref() {
                        canvas.toggle_fit_100();
                    }
                    glib::Propagation::Stop
                }
                gdk::Key::i | gdk::Key::I => {
                    if let Some(split) = win.imp().state.borrow().split_view.as_ref() {
                        split.set_show_sidebar(!split.shows_sidebar());
                    }
                    glib::Propagation::Stop
                }
                gdk::Key::Tab => {
                    let next = !win.imp().state.borrow().pill_enabled;
                    win.set_pill_enabled(next);
                    glib::Propagation::Stop
                }
                gdk::Key::F11 | gdk::Key::f | gdk::Key::F => {
                    win.toggle_fullscreen();
                    glib::Propagation::Stop
                }
                gdk::Key::Escape => {
                    if win.imp().state.borrow().is_fullscreen {
                        win.exit_fullscreen();
                        glib::Propagation::Stop
                    } else {
                        glib::Propagation::Proceed
                    }
                }
                _ => glib::Propagation::Proceed,
            }
        });
        self.add_controller(key_ctrl);
    }

    fn setup_drop_target(&self) {
        let drop_target = gtk::DropTarget::new(gio::File::static_type(), gdk::DragAction::COPY);
        let win_weak = self.downgrade();
        drop_target.connect_drop(move |_, value, _, _| {
            let Some(win) = win_weak.upgrade() else {
                return false;
            };
            if let Ok(file) = value.get::<gio::File>() {
                if let Some(path) = file.path() {
                    win.open_path(path);
                    return true;
                }
            }
            false
        });
        self.add_controller(drop_target);
    }

    fn show_open_dialog(&self) {
        let dialog = gtk::FileDialog::builder()
            .title("Apri cartella o foto")
            .modal(true)
            .build();

        let win_weak = self.downgrade();
        dialog.select_folder(Some(self), gio::Cancellable::NONE, move |res| {
            if let (Ok(file), Some(win)) = (res, win_weak.upgrade()) {
                if let Some(path) = file.path() {
                    win.open_path(path);
                }
            }
        });
    }

    fn show_toast(&self, message: &str) {
        if let Some(toasts) = self.imp().state.borrow().toast_overlay.as_ref() {
            let toast = adw::Toast::new(message);
            toast.set_timeout(4);
            toasts.add_toast(toast);
        }
    }
}
