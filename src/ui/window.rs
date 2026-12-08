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
use crate::core::config::{resolve_selected_target_dir, AppConfig};
use crate::core::culling::{
    copy_to_target_dir, move_to_target_dir, restore_from_trash, trash_asset,
    undo_selected_transfer, UndoAction, UndoManager,
};
use crate::core::decoder::decode_full_preview;
use crate::core::scanner::{scan_path, SortOrder};
use crate::core::types::{CullingMetadata, DecodedImage, IrisResult, PhotoAsset, PickFlag};
use crate::core::xmp::write_xmp_atomic;
use crate::ui::canvas::IrisCanvas;
use crate::ui::exif_panel::{apply_kind_badge, format_exif_pill, ExifPanel};
use crate::ui::filmstrip::IrisFilmstrip;
use crate::ui::grid_view::IrisGridView;
use crate::ui::guide_dialog::create_and_present_guide_dialog;
use crate::ui::photo_object::PhotoObject;
use crate::ui::shortcuts_dialog::show_shortcuts_dialog;
use crate::ui::update_dialog::{spawn_manual_update_check, spawn_update_check};
use crate::ui::zoom_bar::IrisZoomBar;

const SPINNER_DELAY_MS: u64 = 120;
const FULLSCREEN_HIDE_MS: u64 = 2000;
const FULLSCREEN_AUTOHIDE_DELAY: Duration = Duration::from_secs(5);
const TOP_EDGE_TRIGGER_PX: f64 = 6.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum FilterMode {
    #[default]
    All,
    PickedOnly,
    HideRejected,
    MinRating(u8),
}

impl FilterMode {
    fn label(self) -> &'static str {
        match self {
            Self::All => "Tutte",
            Self::PickedOnly => "Solo Picked",
            Self::HideRejected => "Nascondi Scartate",
            Self::MinRating(1) => "★ ≥ 1",
            Self::MinRating(2) => "★ ≥ 2",
            Self::MinRating(3) => "★ ≥ 3",
            Self::MinRating(4) => "★ ≥ 4",
            Self::MinRating(_) => "★ = 5",
        }
    }
}

struct DecodeMsg {
    asset_id: usize,
    epoch: u64,
    result: IrisResult<Arc<DecodedImage>>,
}

struct WindowState {
    folder: Option<PathBuf>,
    selected_target_dir: Option<PathBuf>,
    store: gio::ListStore,
    filter: gtk::CustomFilter,
    filter_model: gtk::FilterListModel,
    selection: gtk::SingleSelection,
    filter_mode: FilterMode,
    undo: UndoManager,
    cache: Arc<ImageCache>,
    decode_tx: async_channel::Sender<DecodeMsg>,
    active_decode_asset_id: Option<usize>,
    spinner_timer: Option<glib::SourceId>,
    fullscreen_timer: Option<glib::SourceId>,
    headerbar_hide_timer: Option<glib::SourceId>,
    is_pointer_in_header: bool,
    auto_hide_headerbar_fullscreen: bool,
    pill_enabled: bool,
    is_fullscreen: bool,
    entered_single_from_grid: bool,
    toast_overlay: Option<adw::ToastOverlay>,
    split_view: Option<adw::OverlaySplitView>,
    stack: Option<gtk::Stack>,
    canvas: Option<IrisCanvas>,
    grid_view: Option<Rc<IrisGridView>>,
    filmstrip: Option<Rc<IrisFilmstrip>>,
    exif_panel: Option<Rc<ExifPanel>>,
    header_bar: Option<adw::HeaderBar>,
    title_label: Option<gtk::Label>,
    counter_label: Option<gtk::Label>,
    kind_badge: Option<gtk::Label>,
    zoom_pill: Option<gtk::Label>,
    app_menu_btn: Option<gtk::MenuButton>,
    filter_menu_btn: Option<gtk::MenuButton>,
    filter_btn_label: Option<gtk::Label>,
    batch_menu_btn: Option<gtk::MenuButton>,
    batch_dest_label: Option<gtk::Label>,
    batch_reset_btn: Option<gtk::Button>,
    thumb_scale: Option<gtk::Scale>,
    zoom_bar: Option<Rc<IrisZoomBar>>,
    grid_toggle_btn: Option<gtk::ToggleButton>,
    filmstrip_toggle_btn: Option<gtk::ToggleButton>,
    pill_box: Option<gtk::Box>,
    pill_pick_badge: Option<gtk::Label>,
    pill_star_btns: Vec<gtk::Button>,
    exif_pill: Option<gtk::Label>,
    prev_btn: Option<gtk::Button>,
    next_btn: Option<gtk::Button>,
    spinner_box: Option<gtk::Box>,
    spinner: Option<gtk::Spinner>,
    root_toolbar_view: Option<adw::ToolbarView>,
    guide_dialog: Option<glib::WeakRef<adw::Dialog>>,
}

impl Default for WindowState {
    fn default() -> Self {
        let store = gio::ListStore::new::<PhotoObject>();
        let filter = gtk::CustomFilter::new(|_| true);
        let filter_model = gtk::FilterListModel::new(Some(store.clone()), Some(filter.clone()));
        let selection = gtk::SingleSelection::new(Some(filter_model.clone()));
        let (decode_tx, _) = async_channel::unbounded();
        Self {
            folder: None,
            selected_target_dir: None,
            store,
            filter,
            filter_model,
            selection,
            filter_mode: FilterMode::All,
            undo: UndoManager::new(),
            cache: Arc::new(ImageCache::with_defaults()),
            decode_tx,
            active_decode_asset_id: None,
            spinner_timer: None,
            fullscreen_timer: None,
            headerbar_hide_timer: None,
            is_pointer_in_header: false,
            auto_hide_headerbar_fullscreen: false,
            pill_enabled: true,
            is_fullscreen: false,
            entered_single_from_grid: false,
            toast_overlay: None,
            split_view: None,
            stack: None,
            canvas: None,
            grid_view: None,
            filmstrip: None,
            exif_panel: None,
            header_bar: None,
            title_label: None,
            counter_label: None,
            kind_badge: None,
            zoom_pill: None,
            app_menu_btn: None,
            filter_menu_btn: None,
            filter_btn_label: None,
            batch_menu_btn: None,
            batch_dest_label: None,
            batch_reset_btn: None,
            thumb_scale: None,
            zoom_bar: None,
            grid_toggle_btn: None,
            filmstrip_toggle_btn: None,
            pill_box: None,
            pill_pick_badge: None,
            pill_star_btns: Vec::new(),
            exif_pill: None,
            prev_btn: None,
            next_btn: None,
            spinner_box: None,
            spinner: None,
            root_toolbar_view: None,
            guide_dialog: None,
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
            let cfg = AppConfig::load_or_default();
            obj.set_default_size(cfg.window_width.max(640), cfg.window_height.max(480));
            if cfg.is_maximized {
                obj.maximize();
            }
            obj.build_ui(&cfg);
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

        let cfg = AppConfig::load_or_default();
        if cfg.check_updates_on_startup {
            if let Some(toasts) = win.imp().state.borrow().toast_overlay.clone() {
                spawn_update_check(win.upcast_ref::<adw::ApplicationWindow>(), &toasts);
            }
        }

        win
    }

    /// Scans a file or directory and populates the shared reactive `ListStore`.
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
                    let start_idx = scan.selected_index.unwrap_or(0) as u32;
                    let objects: Vec<PhotoObject> =
                        scan.assets.iter().map(PhotoObject::from_asset).collect();

                    let (store, selection, stack, canvas) = {
                        let mut st = win.imp().state.borrow_mut();
                        st.folder = Some(scan.directory);
                        st.undo.clear();
                        st.cache.clear();
                        st.active_decode_asset_id = None;
                        (
                            st.store.clone(),
                            st.selection.clone(),
                            st.stack.clone(),
                            st.canvas.clone(),
                        )
                    };

                    store.remove_all();
                    store.extend_from_slice(&objects);

                    if let Some(st_widget) = stack {
                        st_widget.set_visible_child_name("single");
                    }
                    if selection.selected() != start_idx {
                        selection.set_selected(start_idx);
                    } else {
                        win.display_selected_asset();
                    }
                    if let Some(c) = canvas {
                        c.grab_focus();
                    }
                }
                Ok(Err(e)) => {
                    win.show_toast(&format!("Impossibile aprire il percorso: {e}"));
                }
                Err(_) => {}
            }
        });
    }

    fn build_ui(&self, cfg: &AppConfig) {
        self.register_window_actions(cfg);

        let (decode_tx, decode_rx) = async_channel::unbounded::<DecodeMsg>();
        let (selection, cache) = {
            let mut st = self.imp().state.borrow_mut();
            st.decode_tx = decode_tx;
            st.selected_target_dir = cfg.selected_target_dir.clone();
            st.auto_hide_headerbar_fullscreen = cfg.auto_hide_headerbar_fullscreen;
            (st.selection.clone(), Arc::clone(&st.cache))
        };

        let win_weak = self.downgrade();
        glib::spawn_future_local(async move {
            while let Ok(msg) = decode_rx.recv().await {
                if let Some(win) = win_weak.upgrade() {
                    win.on_decode_finished(msg);
                }
            }
        });

        // Empty state
        let open_file_empty_btn = gtk::Button::builder().label("Apri foto").build();
        open_file_empty_btn.add_css_class("suggested-action");
        open_file_empty_btn.add_css_class("pill");
        let win_weak = self.downgrade();
        open_file_empty_btn.connect_clicked(move |_| {
            if let Some(win) = win_weak.upgrade() {
                win.show_open_dialog();
            }
        });

        let open_folder_empty_btn = gtk::Button::builder().label("Apri cartella").build();
        open_folder_empty_btn.add_css_class("pill");
        let win_weak = self.downgrade();
        open_folder_empty_btn.connect_clicked(move |_| {
            if let Some(win) = win_weak.upgrade() {
                win.show_open_folder_dialog();
            }
        });

        let empty_actions = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        empty_actions.set_halign(gtk::Align::Center);
        empty_actions.append(&open_file_empty_btn);
        empty_actions.append(&open_folder_empty_btn);

        let status_page = adw::StatusPage::builder()
            .title("Iris")
            .description("Visualizzatore RAW nativo ad alte prestazioni.\nTrascina qui una foto o apri un file o una cartella.")
            .icon_name("camera-photo-symbolic")
            .child(&empty_actions)
            .build();
        status_page.add_css_class("iris-canvas-bg");

        // GPU Canvas + Filmstrip container for Single View
        let canvas = IrisCanvas::new();
        let zoom_bar = Rc::new(IrisZoomBar::new(&canvas));
        let win_weak = self.downgrade();
        let zoom_bar_cb = Rc::clone(&zoom_bar);
        canvas.connect_zoom_changed(move |zs| {
            zoom_bar_cb.sync_from_canvas(zs);
            if let Some(win) = win_weak.upgrade() {
                if let Some(zp) = win.imp().state.borrow().zoom_pill.as_ref() {
                    zp.set_text(&zs.label());
                    if zs.has_image && !zs.is_fit {
                        zp.add_css_class("iris-zoom-pill-active");
                    } else {
                        zp.remove_css_class("iris-zoom-pill-active");
                    }
                }
            }
        });

        let filmstrip = Rc::new(IrisFilmstrip::new(&selection, Arc::clone(&cache)));

        let single_overlay = gtk::Overlay::new();
        single_overlay.set_child(Some(&canvas));

        // Edge arrows inside single view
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

        // Bottom floating pill: Pick badge + clickable 5 stars + EXIF summary
        let pill_box = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        pill_box.add_css_class("iris-pill-box");
        pill_box.set_halign(gtk::Align::Center);
        pill_box.set_valign(gtk::Align::End);
        pill_box.set_margin_bottom(18);
        pill_box.set_visible(false);

        let pill_pick_badge = gtk::Label::new(None);
        pill_pick_badge.add_css_class("iris-pick-dot");
        pill_pick_badge.set_visible(false);
        pill_box.append(&pill_pick_badge);

        let mut pill_star_btns = Vec::with_capacity(5);
        let stars_box = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        for star_val in 1u8..=5 {
            let btn = gtk::Button::with_label("★");
            btn.add_css_class("iris-star-btn");
            let win_weak = self.downgrade();
            btn.connect_clicked(move |_| {
                if let Some(win) = win_weak.upgrade() {
                    win.set_rating_toggle(star_val);
                }
            });
            stars_box.append(&btn);
            pill_star_btns.push(btn);
        }
        pill_box.append(&stars_box);

        let exif_pill = gtk::Label::new(None);
        pill_box.append(&exif_pill);

        // Spinner pill
        let spinner = gtk::Spinner::new();
        let spinner_lbl = gtk::Label::new(Some("Decodifica…"));
        let spinner_box = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        spinner_box.add_css_class("iris-spinner-pill");
        spinner_box.set_halign(gtk::Align::Center);
        spinner_box.set_valign(gtk::Align::Center);
        spinner_box.append(&spinner);
        spinner_box.append(&spinner_lbl);
        spinner_box.set_visible(false);

        single_overlay.add_overlay(&prev_btn);
        single_overlay.add_overlay(&next_btn);
        single_overlay.add_overlay(&pill_box);
        single_overlay.add_overlay(zoom_bar.widget());
        single_overlay.add_overlay(&spinner_box);

        // Keep centered EXIF/culling pill from overlapping the bottom-right zoom bar on narrow windows.
        let pill_for_pos = pill_box.clone();
        let zoom_for_pos = zoom_bar.widget().clone();
        single_overlay.connect_get_child_position(move |overlay, widget| {
            if widget != pill_for_pos.upcast_ref::<gtk::Widget>() || !zoom_for_pos.is_visible() {
                return None;
            }
            let ow = overlay.width();
            let oh = overlay.height();
            if ow <= 0 || oh <= 0 {
                return None;
            }
            let (_, pill_nat) = pill_for_pos.preferred_size();
            let (_, zoom_nat) = zoom_for_pos.preferred_size();
            let pw = pill_nat.width();
            let ph = pill_nat.height();
            let zw = zoom_nat.width();
            let margin = 18;
            let gap = 12;
            let centered_x = (ow - pw) / 2;
            let max_right = ow - margin - zw - gap;
            if centered_x + pw > max_right {
                let shifted_x = (max_right - pw).max(margin);
                let y = (oh - margin - ph).max(0);
                let alloc_w = pw.min((max_right - shifted_x).max(0));
                Some(gdk::Rectangle::new(shifted_x, y, alloc_w, ph))
            } else {
                None
            }
        });

        let single_container = gtk::Box::new(gtk::Orientation::Vertical, 0);
        single_overlay.set_vexpand(true);
        single_container.append(&single_overlay);
        single_container.append(filmstrip.widget());

        // Grid View
        let win_weak = self.downgrade();
        let grid_view = Rc::new(IrisGridView::new(
            &selection,
            Arc::clone(&cache),
            move |pos| {
                if let Some(win) = win_weak.upgrade() {
                    win.open_single_at(pos, true);
                }
            },
        ));
        grid_view.set_thumb_size(cfg.grid_thumb_size as i32);
        if cfg.filmstrip_open {
            filmstrip.set_revealed(true);
        }

        let stack = gtk::Stack::new();
        stack.set_transition_type(gtk::StackTransitionType::Crossfade);
        stack.set_transition_duration(120);
        stack.add_named(&status_page, Some("empty"));
        stack.add_named(&single_container, Some("single"));
        stack.add_named(grid_view.widget(), Some("grid"));
        stack.set_visible_child_name("empty");

        // HeaderBar (placed at root above OverlaySplitView so WindowControls are never hidden by sidebar)
        let header_bar = adw::HeaderBar::new();
        header_bar.add_css_class("iris-header-overlay");
        header_bar.set_show_start_title_buttons(true);
        header_bar.set_show_end_title_buttons(true);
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
        title_label.set_max_width_chars(24);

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

        // Right HeaderBar controls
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

        let filmstrip_toggle_btn = gtk::ToggleButton::new();
        filmstrip_toggle_btn.set_icon_name("view-continuous-symbolic");
        filmstrip_toggle_btn.set_active(cfg.filmstrip_open);
        filmstrip_toggle_btn.set_tooltip_text(Some("Filmstrip in basso (B)"));
        let win_weak = self.downgrade();
        filmstrip_toggle_btn.connect_toggled(move |btn| {
            if let Some(win) = win_weak.upgrade() {
                if let Some(fs) = win.imp().state.borrow().filmstrip.as_ref() {
                    fs.set_revealed(btn.is_active());
                }
            }
        });

        let grid_toggle_btn = gtk::ToggleButton::new();
        grid_toggle_btn.set_icon_name("view-grid-symbolic");
        grid_toggle_btn.set_tooltip_text(Some("Vista Griglia / Singola (G)"));
        let win_weak = self.downgrade();
        grid_toggle_btn.connect_toggled(move |btn| {
            if let Some(win) = win_weak.upgrade() {
                win.set_grid_mode(btn.is_active());
            }
        });

        let thumb_scale = gtk::Scale::with_range(gtk::Orientation::Horizontal, 140.0, 320.0, 10.0);
        thumb_scale.set_value((cfg.grid_thumb_size as f64).clamp(140.0, 320.0));
        thumb_scale.set_width_request(95);
        thumb_scale.set_draw_value(false);
        thumb_scale.set_tooltip_text(Some("Dimensione miniature (Ctrl +/-)"));
        thumb_scale.set_visible(false);
        let win_weak = self.downgrade();
        thumb_scale.connect_value_changed(move |sc| {
            if let Some(win) = win_weak.upgrade() {
                if let Some(gv) = win.imp().state.borrow().grid_view.as_ref() {
                    gv.set_thumb_size(sc.value() as i32);
                }
            }
        });

        let (filter_menu_btn, filter_btn_label) = self.build_filter_menu();
        let (batch_menu_btn, batch_dest_label, batch_reset_btn) = self.build_batch_menu();
        let app_menu_btn = self.build_app_menu();

        header_bar.pack_end(&app_menu_btn);
        header_bar.pack_end(&fullscreen_btn);
        header_bar.pack_end(&sidebar_btn);
        header_bar.pack_end(&batch_menu_btn);
        header_bar.pack_end(&filter_menu_btn);
        header_bar.pack_end(&filmstrip_toggle_btn);
        header_bar.pack_end(&grid_toggle_btn);
        header_bar.pack_end(&thumb_scale);

        let exif_panel = Rc::new(ExifPanel::new());
        let split_view = adw::OverlaySplitView::builder()
            .sidebar_position(gtk::PackType::End)
            .show_sidebar(cfg.exif_panel_open)
            .content(&stack)
            .sidebar(exif_panel.widget())
            .build();
        split_view
            .bind_property("show-sidebar", &sidebar_btn, "active")
            .bidirectional()
            .sync_create()
            .build();

        let root_toolbar_view = adw::ToolbarView::new();
        root_toolbar_view.set_top_bar_style(adw::ToolbarStyle::Flat);
        root_toolbar_view.set_extend_content_to_top_edge(true);
        root_toolbar_view.add_top_bar(&header_bar);
        root_toolbar_view.set_content(Some(&split_view));

        let toast_overlay = adw::ToastOverlay::new();
        toast_overlay.set_child(Some(&root_toolbar_view));
        self.set_content(Some(&toast_overlay));

        {
            let mut st = self.imp().state.borrow_mut();
            st.toast_overlay = Some(toast_overlay);
            st.split_view = Some(split_view);
            st.stack = Some(stack);
            st.canvas = Some(canvas);
            st.grid_view = Some(grid_view);
            st.filmstrip = Some(filmstrip);
            st.exif_panel = Some(exif_panel);
            st.header_bar = Some(header_bar);
            st.title_label = Some(title_label);
            st.counter_label = Some(counter_label);
            st.kind_badge = Some(kind_badge);
            st.zoom_pill = Some(zoom_pill);
            st.app_menu_btn = Some(app_menu_btn);
            st.filter_menu_btn = Some(filter_menu_btn);
            st.filter_btn_label = Some(filter_btn_label);
            st.batch_menu_btn = Some(batch_menu_btn);
            st.batch_dest_label = Some(batch_dest_label);
            st.batch_reset_btn = Some(batch_reset_btn);
            st.thumb_scale = Some(thumb_scale);
            st.zoom_bar = Some(zoom_bar);
            st.grid_toggle_btn = Some(grid_toggle_btn);
            st.filmstrip_toggle_btn = Some(filmstrip_toggle_btn);
            st.pill_box = Some(pill_box);
            st.pill_pick_badge = Some(pill_pick_badge);
            st.pill_star_btns = pill_star_btns;
            st.exif_pill = Some(exif_pill);
            st.prev_btn = Some(prev_btn);
            st.next_btn = Some(next_btn);
            st.spinner_box = Some(spinner_box);
            st.spinner = Some(spinner);
            st.root_toolbar_view = Some(root_toolbar_view);
        }

        // Sync selection changes across Single View, Filmstrip, and Grid View
        let win_weak = self.downgrade();
        selection.connect_selected_notify(move |_| {
            if let Some(win) = win_weak.upgrade() {
                win.display_selected_asset();
            }
        });

        self.refresh_batch_dest_ui();
        self.setup_shortcuts();
        self.setup_drop_target();
        self.setup_fullscreen_motion();
        self.setup_close_persistence();
    }

    fn register_window_actions(&self, cfg: &AppConfig) {
        let open_folder_action = gio::SimpleAction::new("open-folder", None);
        let win_weak = self.downgrade();
        open_folder_action.connect_activate(move |_, _| {
            if let Some(win) = win_weak.upgrade() {
                win.show_open_folder_dialog();
            }
        });
        self.add_action(&open_folder_action);

        let select_folder_action = gio::SimpleAction::new("select-selected-folder", None);
        let win_weak = self.downgrade();
        select_folder_action.connect_activate(move |_, _| {
            if let Some(win) = win_weak.upgrade() {
                win.show_select_selected_folder_dialog();
            }
        });
        self.add_action(&select_folder_action);

        let auto_hide_action = gio::SimpleAction::new_stateful(
            "auto-hide-headerbar-fullscreen",
            None,
            &cfg.auto_hide_headerbar_fullscreen.to_variant(),
        );
        let win_weak = self.downgrade();
        auto_hide_action.connect_activate(move |action, _| {
            let current = action
                .state()
                .and_then(|v| v.get::<bool>())
                .unwrap_or(false);
            let next = !current;
            action.set_state(&next.to_variant());

            let Some(win) = win_weak.upgrade() else {
                return;
            };
            win.imp().state.borrow_mut().auto_hide_headerbar_fullscreen = next;

            let mut updated = AppConfig::load_or_default();
            updated.auto_hide_headerbar_fullscreen = next;
            if let Err(e) = updated.save() {
                win.show_toast(&format!("Errore salvataggio preferenza: {e}"));
            }

            if win.is_fullscreen() {
                if next {
                    win.schedule_headerbar_hide_timer();
                } else {
                    win.cancel_headerbar_hide_timer();
                    win.set_headerbar_revealed(true);
                }
            }
        });
        self.add_action(&auto_hide_action);

        let guide_action = gio::SimpleAction::new("show-guide", None);
        let win_weak = self.downgrade();
        guide_action.connect_activate(move |_, _| {
            if let Some(win) = win_weak.upgrade() {
                win.show_guide_dialog();
            }
        });
        self.add_action(&guide_action);

        let shortcuts_action = gio::SimpleAction::new("show-shortcuts", None);
        let win_weak = self.downgrade();
        shortcuts_action.connect_activate(move |_, _| {
            if let Some(win) = win_weak.upgrade() {
                show_shortcuts_dialog(win.upcast_ref::<adw::ApplicationWindow>());
            }
        });
        self.add_action(&shortcuts_action);

        let updates_action = gio::SimpleAction::new("check-updates", None);
        let win_weak = self.downgrade();
        updates_action.connect_activate(move |_, _| {
            if let Some(win) = win_weak.upgrade() {
                if let Some(toasts) = win.imp().state.borrow().toast_overlay.clone() {
                    spawn_manual_update_check(win.upcast_ref::<adw::ApplicationWindow>(), &toasts);
                }
            }
        });
        self.add_action(&updates_action);

        let about_action = gio::SimpleAction::new("show-about", None);
        let win_weak = self.downgrade();
        about_action.connect_activate(move |_, _| {
            if let Some(win) = win_weak.upgrade() {
                win.show_about_dialog();
            }
        });
        self.add_action(&about_action);
    }

    fn show_guide_dialog(&self) {
        if let Some(existing) = self
            .imp()
            .state
            .borrow()
            .guide_dialog
            .as_ref()
            .and_then(|w| w.upgrade())
        {
            let _ = existing;
            return;
        }
        let dialog = create_and_present_guide_dialog(self.upcast_ref::<adw::ApplicationWindow>());
        self.imp().state.borrow_mut().guide_dialog = Some(dialog.downgrade());
    }

    fn build_app_menu(&self) -> gtk::MenuButton {
        let menu = gio::Menu::new();

        let files_section = gio::Menu::new();
        files_section.append(Some("Apri cartella…"), Some("win.open-folder"));
        files_section.append(
            Some("Seleziona cartella SELEZIONATE…"),
            Some("win.select-selected-folder"),
        );
        menu.append_section(None, &files_section);

        let view_section = gio::Menu::new();
        view_section.append(
            Some("Nascondi automaticamente barra dei menù se a schermo intero"),
            Some("win.auto-hide-headerbar-fullscreen"),
        );
        menu.append_section(None, &view_section);

        let help_section = gio::Menu::new();
        help_section.append(Some("Guida"), Some("win.show-guide"));
        help_section.append(Some("Scorciatoie da tastiera"), Some("win.show-shortcuts"));
        help_section.append(Some("Controlla aggiornamenti"), Some("win.check-updates"));
        menu.append_section(None, &help_section);

        let about_section = gio::Menu::new();
        about_section.append(Some("Informazioni su Iris"), Some("win.show-about"));
        menu.append_section(None, &about_section);

        gtk::MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .menu_model(&menu)
            .tooltip_text("Menu applicazione")
            .build()
    }

    fn show_about_dialog(&self) {
        let about = adw::AboutDialog::builder()
            .application_name("Iris")
            .application_icon("io.github.newtonh725.Iris")
            .version(env!("CARGO_PKG_VERSION"))
            .website("https://github.com/NewtonH725/iris")
            .issue_url("https://github.com/NewtonH725/iris/issues")
            .license_type(gtk::License::Gpl30)
            .comments("Visualizzatore RAW nativo GNOME e strumento di culling ad alte prestazioni.")
            .build();
        about.present(Some(self));
    }

    fn setup_close_persistence(&self) {
        self.connect_close_request(|win| {
            win.cancel_headerbar_hide_timer();
            if let Some(id) = win.imp().state.borrow_mut().fullscreen_timer.take() {
                id.remove();
            }

            let mut cfg = AppConfig::load_or_default();
            cfg.is_maximized = win.is_maximized();
            if !cfg.is_maximized && !win.is_fullscreen() {
                let (w, h) = (win.width(), win.height());
                if w > 0 && h > 0 {
                    cfg.window_width = w;
                    cfg.window_height = h;
                }
            }
            let st = win.imp().state.borrow();
            cfg.exif_panel_open = st
                .split_view
                .as_ref()
                .map(|s| s.shows_sidebar())
                .unwrap_or(false);
            cfg.filmstrip_open = st
                .filmstrip
                .as_ref()
                .map(|f| f.is_revealed())
                .unwrap_or(false);
            cfg.grid_thumb_size = st
                .grid_view
                .as_ref()
                .map(|g| g.thumb_size() as u32)
                .unwrap_or(210);
            cfg.selected_target_dir = st.selected_target_dir.clone();
            cfg.auto_hide_headerbar_fullscreen = st.auto_hide_headerbar_fullscreen;
            let _ = cfg.save();
            glib::Propagation::Proceed
        });
    }

    fn build_filter_menu(&self) -> (gtk::MenuButton, gtk::Label) {
        let lbl = gtk::Label::new(Some("Tutte"));
        let box_inner = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let icon = gtk::Image::from_icon_name("funnel-symbolic");
        box_inner.append(&icon);
        box_inner.append(&lbl);

        let popover = gtk::Popover::new();
        let vbox = gtk::Box::new(gtk::Orientation::Vertical, 4);
        vbox.set_margin_top(6);
        vbox.set_margin_bottom(6);
        vbox.set_margin_start(6);
        vbox.set_margin_end(6);

        let modes = [
            FilterMode::All,
            FilterMode::PickedOnly,
            FilterMode::HideRejected,
            FilterMode::MinRating(1),
            FilterMode::MinRating(3),
            FilterMode::MinRating(5),
        ];

        for mode in modes {
            let btn = gtk::Button::with_label(mode.label());
            btn.add_css_class("flat");
            let win_weak = self.downgrade();
            let pop_weak = popover.downgrade();
            btn.connect_clicked(move |_| {
                if let Some(pop) = pop_weak.upgrade() {
                    pop.popdown();
                }
                if let Some(win) = win_weak.upgrade() {
                    win.set_filter_mode(mode);
                }
            });
            vbox.append(&btn);
        }

        popover.set_child(Some(&vbox));
        let menu_btn = gtk::MenuButton::builder()
            .child(&box_inner)
            .popover(&popover)
            .tooltip_text("Filtra foto")
            .build();
        (menu_btn, lbl)
    }

    fn build_batch_menu(&self) -> (gtk::MenuButton, gtk::Label, gtk::Button) {
        let popover = gtk::Popover::new();
        let vbox = gtk::Box::new(gtk::Orientation::Vertical, 4);
        vbox.set_margin_top(6);
        vbox.set_margin_bottom(6);
        vbox.set_margin_start(6);
        vbox.set_margin_end(6);

        type BatchMenuItem = (&'static str, fn(&IrisWindow));
        let items: &[BatchMenuItem] = &[
            ("Copia tutte le Picked in Selezionate/", |w| {
                w.batch_selected(true, false)
            }),
            ("Sposta tutte le Picked in Selezionate/", |w| {
                w.batch_selected(true, true)
            }),
            ("Copia foto con ≥ 3 stelle in Selezionate/", |w| {
                w.batch_selected(false, false)
            }),
        ];

        for &(title, action) in items {
            let btn = gtk::Button::with_label(title);
            btn.add_css_class("flat");
            let win_weak = self.downgrade();
            let pop_weak = popover.downgrade();
            btn.connect_clicked(move |_| {
                if let Some(pop) = pop_weak.upgrade() {
                    pop.popdown();
                }
                if let Some(win) = win_weak.upgrade() {
                    action(&win);
                }
            });
            vbox.append(&btn);
        }

        vbox.append(&gtk::Separator::new(gtk::Orientation::Horizontal));

        let dest_lbl = gtk::Label::new(Some("Destinazione: ./Selezionate"));
        dest_lbl.add_css_class("dim-label");
        dest_lbl.add_css_class("caption");
        dest_lbl.set_xalign(0.0);
        dest_lbl.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        dest_lbl.set_max_width_chars(34);
        dest_lbl.set_margin_start(8);
        dest_lbl.set_margin_end(8);
        dest_lbl.set_margin_top(2);
        vbox.append(&dest_lbl);

        let reset_btn = gtk::Button::with_label("Ripristina predefinita (Selezionate/)");
        reset_btn.add_css_class("flat");
        reset_btn.set_visible(false);
        let win_weak = self.downgrade();
        let pop_weak = popover.downgrade();
        reset_btn.connect_clicked(move |_| {
            if let Some(pop) = pop_weak.upgrade() {
                pop.popdown();
            }
            if let Some(win) = win_weak.upgrade() {
                win.reset_selected_target_dir();
            }
        });
        vbox.append(&reset_btn);

        popover.set_child(Some(&vbox));
        let menu_btn = gtk::MenuButton::builder()
            .icon_name("edit-copy-symbolic")
            .popover(&popover)
            .tooltip_text("Azioni Selezionate/")
            .build();
        (menu_btn, dest_lbl, reset_btn)
    }

    fn refresh_batch_dest_ui(&self) {
        let st = self.imp().state.borrow();
        let (text, has_custom) = match st.selected_target_dir.as_ref() {
            Some(path) if !path.as_os_str().is_empty() => {
                (format!("Destinazione: {}", path.display()), true)
            }
            _ => ("Destinazione: ./Selezionate".to_string(), false),
        };
        if let Some(lbl) = &st.batch_dest_label {
            lbl.set_text(&text);
        }
        if let Some(btn) = &st.batch_reset_btn {
            btn.set_visible(has_custom);
        }
    }

    fn set_filter_mode(&self, mode: FilterMode) {
        let (filter, label_opt, btn_opt) = {
            let mut st = self.imp().state.borrow_mut();
            st.filter_mode = mode;
            (
                st.filter.clone(),
                st.filter_btn_label.clone(),
                st.filter_menu_btn.clone(),
            )
        };
        if let Some(lbl) = label_opt {
            lbl.set_text(mode.label());
        }
        if let Some(btn) = btn_opt {
            if mode == FilterMode::All {
                btn.remove_css_class("iris-filter-active");
            } else {
                btn.add_css_class("iris-filter-active");
            }
        }
        filter.set_filter_func(move |obj| {
            let Some(po) = obj.downcast_ref::<PhotoObject>() else {
                return false;
            };
            match mode {
                FilterMode::All => true,
                FilterMode::PickedOnly => PickFlag::from_u8(po.pick_flag()) == PickFlag::Picked,
                FilterMode::HideRejected => PickFlag::from_u8(po.pick_flag()) != PickFlag::Rejected,
                FilterMode::MinRating(min_r) => po.rating() >= min_r,
            }
        });
        filter.changed(gtk::FilterChange::Different);
        self.display_selected_asset();
    }

    fn current_photo_object(&self) -> Option<(u32, PhotoObject)> {
        let st = self.imp().state.borrow();
        let pos = st.selection.selected();
        if pos == gtk::INVALID_LIST_POSITION {
            return None;
        }
        let item = st
            .selection
            .selected_item()?
            .downcast::<PhotoObject>()
            .ok()?;
        Some((pos, item))
    }

    fn display_selected_asset(&self) {
        let (pos, total, total_all, cache, decode_tx, filmstrip, grid_view) = {
            let mut st = self.imp().state.borrow_mut();
            if let Some(id) = st.spinner_timer.take() {
                id.remove();
            }
            let pos = st.selection.selected();
            let total = st.filter_model.n_items();
            let total_all = st.store.n_items();
            (
                pos,
                total,
                total_all,
                Arc::clone(&st.cache),
                st.decode_tx.clone(),
                st.filmstrip.clone(),
                st.grid_view.clone(),
            )
        };

        if pos == gtk::INVALID_LIST_POSITION || total == 0 {
            self.hide_spinner();
            let mut st = self.imp().state.borrow_mut();
            st.active_decode_asset_id = None;
            if let Some(lbl) = &st.title_label {
                lbl.set_text(if total_all == 0 {
                    "Iris"
                } else {
                    "Nessuna foto per il filtro"
                });
            }
            if let Some(cnt) = &st.counter_label {
                cnt.set_text(&format!("0 / {total_all}"));
            }
            if let Some(badge) = &st.kind_badge {
                badge.set_visible(false);
            }
            if let Some(prev) = &st.prev_btn {
                prev.set_visible(false);
            }
            if let Some(next) = &st.next_btn {
                next.set_visible(false);
            }
            if let Some(zp) = &st.zoom_pill {
                zp.set_visible(false);
            }
            if let Some(canvas) = &st.canvas {
                canvas.clear();
            }
            if let Some(panel) = &st.exif_panel {
                panel.clear();
            }
            if let Some(pb) = &st.pill_box {
                pb.set_visible(false);
            }
            return;
        }

        let Some((_, photo_obj)) = self.current_photo_object() else {
            return;
        };
        let Some(asset) = photo_obj.asset() else {
            return;
        };

        if let Some(fs) = filmstrip {
            if fs.is_revealed() {
                fs.scroll_to_index(pos);
            }
        }
        if let Some(gv) = grid_view {
            if self.is_grid_mode() {
                gv.scroll_to_index(pos);
            }
        }

        self.update_header_meta(&asset, pos as usize, total as usize, total_all as usize);
        self.update_pill_culling(&photo_obj);

        if let Some(decoded) = cache.peek_full(asset.id) {
            self.imp().state.borrow_mut().active_decode_asset_id = None;
            self.hide_spinner();
            self.apply_decoded(&asset, &decoded);
            self.prefetch_neighbors(pos, total);
            return;
        }

        {
            let mut st = self.imp().state.borrow_mut();
            if st.active_decode_asset_id == Some(asset.id) {
                return;
            }
            st.active_decode_asset_id = Some(asset.id);
        }

        let epoch = cache.advance_epoch();
        let win_weak = self.downgrade();
        let cache_timer = Arc::clone(&cache);
        let timer_id =
            glib::timeout_add_local_once(Duration::from_millis(SPINNER_DELAY_MS), move || {
                let Some(win) = win_weak.upgrade() else {
                    return;
                };
                win.imp().state.borrow_mut().spinner_timer = None;
                if cache_timer.current_epoch() == epoch {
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

    fn prefetch_neighbors(&self, pos: u32, total: u32) {
        let st = self.imp().state.borrow();
        let mut slice_assets = Vec::new();
        let mut local_idx = 0usize;
        let start = pos.saturating_sub(2);
        let end = (pos + 4).min(total);
        for p in start..end {
            if let Some(obj) = st
                .filter_model
                .item(p)
                .and_then(|o| o.downcast::<PhotoObject>().ok())
            {
                if let Some(a) = obj.asset() {
                    if p == pos {
                        local_idx = slice_assets.len();
                    }
                    slice_assets.push(a);
                }
            }
        }
        if !slice_assets.is_empty() {
            st.cache.prefetch_around(&slice_assets, local_idx);
        }
    }

    fn on_decode_finished(&self, msg: DecodeMsg) {
        let Some((_, photo_obj)) = self.current_photo_object() else {
            return;
        };
        let Some(asset) = photo_obj.asset() else {
            return;
        };

        let (current_epoch, pos, total) = {
            let st = self.imp().state.borrow();
            (
                st.cache.current_epoch(),
                st.selection.selected(),
                st.filter_model.n_items(),
            )
        };

        if msg.epoch != current_epoch || msg.asset_id != asset.id {
            return;
        }

        self.imp().state.borrow_mut().active_decode_asset_id = None;
        self.hide_spinner();

        match msg.result {
            Ok(decoded) => {
                self.apply_decoded(&asset, &decoded);
                self.prefetch_neighbors(pos, total);
            }
            Err(e) => {
                self.show_toast(&format!("Errore decodifica {}: {e}", asset.stem));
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
        }
        if let Some(pb) = &st.pill_box {
            pb.set_visible(st.pill_enabled);
        }
    }

    fn update_pill_culling(&self, po: &PhotoObject) {
        let st = self.imp().state.borrow();
        if let Some(badge) = &st.pill_pick_badge {
            badge.remove_css_class("iris-pick-dot-picked");
            badge.remove_css_class("iris-pick-dot-rejected");
            match PickFlag::from_u8(po.pick_flag()) {
                PickFlag::Picked => {
                    badge.add_css_class("iris-pick-dot-picked");
                    badge.set_text("PICK");
                    badge.set_visible(true);
                }
                PickFlag::Rejected => {
                    badge.add_css_class("iris-pick-dot-rejected");
                    badge.set_text("SCARTATA");
                    badge.set_visible(true);
                }
                PickFlag::None => badge.set_visible(false),
            }
        }
        let r = po.rating();
        for (i, btn) in st.pill_star_btns.iter().enumerate() {
            if (i as u8) < r {
                btn.add_css_class("iris-star-btn-active");
            } else {
                btn.remove_css_class("iris-star-btn-active");
            }
        }
    }

    fn update_header_meta(
        &self,
        asset: &PhotoAsset,
        idx: usize,
        total_filtered: usize,
        total_all: usize,
    ) {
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
            if total_filtered == total_all {
                cnt.set_text(&format!("{} / {}", idx + 1, total_filtered));
            } else {
                cnt.set_text(&format!(
                    "{} / {} (su {})",
                    idx + 1,
                    total_filtered,
                    total_all
                ));
            }
        }
        if let Some(badge) = &st.kind_badge {
            apply_kind_badge(badge, asset.kind);
            badge.set_visible(true);
        }
        if let Some(zp) = &st.zoom_pill {
            zp.set_visible(!self.is_grid_mode());
        }
        if let Some(prev) = &st.prev_btn {
            prev.set_visible(total_filtered > 1);
            prev.set_sensitive(idx > 0);
        }
        if let Some(next) = &st.next_btn {
            next.set_visible(total_filtered > 1);
            next.set_sensitive(idx + 1 < total_filtered);
        }
    }

    fn is_grid_mode(&self) -> bool {
        self.imp()
            .state
            .borrow()
            .stack
            .as_ref()
            .and_then(|s| s.visible_child_name())
            .map(|n| n == "grid")
            .unwrap_or(false)
    }

    fn set_grid_mode(&self, grid: bool) {
        let (stack, thumb_scale, grid_btn, zoom_pill, grid_view, canvas) = {
            let mut st = self.imp().state.borrow_mut();
            if st.store.n_items() == 0 {
                return;
            }
            if !grid {
                st.entered_single_from_grid = false;
            }
            (
                st.stack.clone(),
                st.thumb_scale.clone(),
                st.grid_toggle_btn.clone(),
                st.zoom_pill.clone(),
                st.grid_view.clone(),
                st.canvas.clone(),
            )
        };
        if let Some(s) = stack {
            s.set_visible_child_name(if grid { "grid" } else { "single" });
        }
        if let Some(sc) = thumb_scale {
            sc.set_visible(grid);
        }
        if let Some(zp) = zoom_pill {
            zp.set_visible(!grid);
        }
        if let Some(btn) = grid_btn {
            if btn.is_active() != grid {
                btn.set_active(grid);
            }
        }
        if grid {
            if let Some(gv) = grid_view {
                gv.grid().grab_focus();
            }
        } else if let Some(c) = canvas {
            c.grab_focus();
        }
    }

    fn open_single_at(&self, pos: u32, from_grid: bool) {
        let (selection, changed) = {
            let mut st = self.imp().state.borrow_mut();
            st.entered_single_from_grid = from_grid;
            let changed = st.selection.selected() != pos;
            (st.selection.clone(), changed)
        };
        self.set_grid_mode(false);
        if changed {
            selection.set_selected(pos);
        } else {
            self.display_selected_asset();
        }
    }

    fn apply_culling_change(&self, mutator: impl FnOnce(CullingMetadata) -> CullingMetadata) {
        let Some((_, po)) = self.current_photo_object() else {
            return;
        };
        let Some(asset) = po.asset() else {
            return;
        };

        let previous = po.culling();
        let next = mutator(previous);
        if next == previous {
            return;
        }

        {
            let mut st = self.imp().state.borrow_mut();
            st.undo.push(UndoAction::MetadataChange {
                asset_id: asset.id,
                previous,
            });
        }

        po.update_culling(next, None);
        self.update_pill_culling(&po);
        let filter = self.imp().state.borrow().filter.clone();
        filter.changed(gtk::FilterChange::Different);

        self.persist_xmp_async(po, asset, next);
    }

    fn persist_xmp_async(&self, po: PhotoObject, asset: PhotoAsset, meta: CullingMetadata) {
        let (tx, rx) = async_channel::bounded::<IrisResult<PathBuf>>(1);
        rayon::spawn(move || {
            let res = write_xmp_atomic(&asset, meta);
            let _ = tx.send_blocking(res);
        });

        let win_weak = self.downgrade();
        glib::spawn_future_local(async move {
            match rx.recv().await {
                Ok(Ok(xmp_path)) => {
                    po.update_culling(meta, Some(xmp_path));
                }
                Ok(Err(e)) => {
                    if let Some(win) = win_weak.upgrade() {
                        win.show_toast(&format!("Errore scrittura .xmp: {e}"));
                    }
                }
                Err(_) => {}
            }
        });
    }

    fn set_rating_toggle(&self, star: u8) {
        self.apply_culling_change(|mut m| {
            m.rating = if m.rating == star { 0 } else { star.min(5) };
            m
        });
    }

    fn toggle_pick(&self, target: PickFlag) {
        self.apply_culling_change(|mut m| {
            m.pick = if m.pick == target {
                PickFlag::None
            } else {
                target
            };
            m
        });
    }

    fn trash_current_asset(&self) {
        let Some((pos, po)) = self.current_photo_object() else {
            return;
        };
        let Some(asset) = po.asset() else {
            return;
        };

        let store_idx = self.find_store_index(asset.id);
        let Some(store_idx) = store_idx else {
            return;
        };

        // Remove immediately from ListStore for instant UI response
        let (store, filter_model, selection) = {
            let st = self.imp().state.borrow();
            (
                st.store.clone(),
                st.filter_model.clone(),
                st.selection.clone(),
            )
        };
        store.remove(store_idx);
        let new_count = filter_model.n_items();
        if new_count > 0 {
            let target = pos.min(new_count - 1);
            if selection.selected() != target {
                selection.set_selected(target);
            } else {
                self.display_selected_asset();
            }
        } else {
            self.display_selected_asset();
        }

        let (tx, rx) = async_channel::bounded(1);
        let asset_clone = asset.clone();
        std::thread::spawn(move || {
            let res = trash_asset(&asset_clone);
            let _ = tx.send_blocking(res);
        });

        let win_weak = self.downgrade();
        glib::spawn_future_local(async move {
            let Some(win) = win_weak.upgrade() else {
                return;
            };
            match rx.recv().await {
                Ok(Ok(rec)) => {
                    win.imp().state.borrow_mut().undo.push(UndoAction::Trashed {
                        index: store_idx as usize,
                        asset: asset.clone(),
                        trashed_paths: rec.trashed_paths,
                    });
                    win.show_undo_toast(&format!("{} spostato nel Cestino", asset.stem));
                }
                Ok(Err(e)) => {
                    // Restore in store on failure
                    let store = win.imp().state.borrow().store.clone();
                    store.insert(store_idx, &PhotoObject::from_asset(&asset));
                    win.show_toast(&format!("Cestinamento fallito: {e}"));
                }
                Err(_) => {}
            }
        });
    }

    fn transfer_current_to_selected(&self, move_files: bool) {
        let Some((_, po)) = self.current_photo_object() else {
            return;
        };
        let Some(asset) = po.asset() else {
            return;
        };
        let Some(folder) = self.imp().state.borrow().folder.clone() else {
            return;
        };
        self.run_selected_transfer(vec![asset], folder, move_files);
    }

    fn batch_selected(&self, picked_only: bool, move_files: bool) {
        let (folder, assets) = {
            let st = self.imp().state.borrow();
            let Some(folder) = st.folder.clone() else {
                return;
            };
            let mut list = Vec::new();
            for i in 0..st.store.n_items() {
                if let Some(po) = st
                    .store
                    .item(i)
                    .and_then(|o| o.downcast::<PhotoObject>().ok())
                {
                    let matches = if picked_only {
                        PickFlag::from_u8(po.pick_flag()) == PickFlag::Picked
                    } else {
                        po.rating() >= 3
                    };
                    if matches {
                        if let Some(a) = po.asset() {
                            list.push(a);
                        }
                    }
                }
            }
            (folder, list)
        };

        if assets.is_empty() {
            self.show_toast("Nessuna foto corrisponde al criterio selezionato.");
            return;
        }
        self.run_selected_transfer(assets, folder, move_files);
    }

    fn run_selected_transfer(&self, assets: Vec<PhotoAsset>, folder: PathBuf, move_files: bool) {
        let custom_dir = self.imp().state.borrow().selected_target_dir.clone();
        let dest_dir = resolve_selected_target_dir(&folder, custom_dir.as_deref());
        let dest_label = dest_dir
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.to_string())
            .unwrap_or_else(|| dest_dir.display().to_string());

        let (tx, rx) = async_channel::bounded(1);
        let assets_bg = assets.clone();
        std::thread::spawn(move || {
            let res = if move_files {
                move_to_target_dir(&assets_bg, &dest_dir)
            } else {
                copy_to_target_dir(&assets_bg, &dest_dir)
            };
            let _ = tx.send_blocking(res);
        });

        let win_weak = self.downgrade();
        glib::spawn_future_local(async move {
            let Some(win) = win_weak.upgrade() else {
                return;
            };
            match rx.recv().await {
                Ok(Ok(report)) => {
                    if move_files && !report.moved_asset_ids.is_empty() {
                        let mut moved_entries = Vec::new();
                        let store = win.imp().state.borrow().store.clone();
                        for id in &report.moved_asset_ids {
                            if let Some(idx) = win.find_store_index(*id) {
                                if let Some(po) = store
                                    .item(idx)
                                    .and_then(|o| o.downcast::<PhotoObject>().ok())
                                {
                                    if let Some(a) = po.asset() {
                                        moved_entries.push((idx as usize, a));
                                    }
                                }
                            }
                        }
                        // Remove in descending index order
                        moved_entries.sort_by_key(|a| std::cmp::Reverse(a.0));
                        for (idx, _) in &moved_entries {
                            store.remove(*idx as u32);
                        }
                        moved_entries.reverse();
                        win.imp()
                            .state
                            .borrow_mut()
                            .undo
                            .push(UndoAction::MovedToSelected {
                                entries: moved_entries,
                                moved_pairs: report.file_pairs,
                            });
                        win.display_selected_asset();
                    } else if !move_files && !report.file_pairs.is_empty() {
                        let created_paths =
                            report.file_pairs.into_iter().map(|(_, dst)| dst).collect();
                        win.imp()
                            .state
                            .borrow_mut()
                            .undo
                            .push(UndoAction::CopiedToSelected { created_paths });
                    }

                    let verb = if move_files { "Spostate" } else { "Copiate" };
                    win.show_toast(&format!(
                        "{verb} {} foto ({} file) in {dest_label}",
                        report.transferred_assets, report.transferred_files
                    ));
                }
                Ok(Err(e)) => {
                    win.show_toast(&format!("Errore operazione {dest_label}: {e}"));
                }
                Err(_) => {}
            }
        });
    }

    fn perform_undo(&self) {
        let action = self.imp().state.borrow_mut().undo.pop();
        let Some(action) = action else {
            self.show_toast("Nulla da annullare.");
            return;
        };

        match action {
            UndoAction::MetadataChange { asset_id, previous } => {
                if let Some(idx) = self.find_store_index(asset_id) {
                    let (store, filter) = {
                        let st = self.imp().state.borrow();
                        (st.store.clone(), st.filter.clone())
                    };
                    if let Some(po) = store
                        .item(idx)
                        .and_then(|o| o.downcast::<PhotoObject>().ok())
                    {
                        if let Some(asset) = po.asset() {
                            po.update_culling(previous, None);
                            self.update_pill_culling(&po);
                            filter.changed(gtk::FilterChange::Different);
                            self.persist_xmp_async(po, asset, previous);
                            self.show_toast("Modifica metadati annullata.");
                        }
                    }
                }
            }
            UndoAction::Trashed {
                index,
                asset,
                trashed_paths,
            } => {
                let (tx, rx) = async_channel::bounded(1);
                std::thread::spawn(move || {
                    let _ = tx.send_blocking(restore_from_trash(&trashed_paths));
                });
                let win_weak = self.downgrade();
                glib::spawn_future_local(async move {
                    let Some(win) = win_weak.upgrade() else {
                        return;
                    };
                    match rx.recv().await {
                        Ok(Ok(())) => {
                            let store = win.imp().state.borrow().store.clone();
                            let pos = (index as u32).min(store.n_items());
                            store.insert(pos, &PhotoObject::from_asset(&asset));
                            win.display_selected_asset();
                            win.show_toast(&format!("{} ripristinato dal Cestino.", asset.stem));
                        }
                        Ok(Err(e)) => win.show_toast(&format!("Ripristino fallito: {e}")),
                        Err(_) => {}
                    }
                });
            }
            UndoAction::CopiedToSelected { created_paths } => {
                let pairs: Vec<(PathBuf, PathBuf)> = created_paths
                    .into_iter()
                    .map(|p| (PathBuf::new(), p))
                    .collect();
                let (tx, rx) = async_channel::bounded(1);
                std::thread::spawn(move || {
                    let _ = tx.send_blocking(undo_selected_transfer(&pairs, false));
                });
                let win_weak = self.downgrade();
                glib::spawn_future_local(async move {
                    if let Some(win) = win_weak.upgrade() {
                        match rx.recv().await {
                            Ok(Ok(())) => win.show_toast("Copia in Selezionate/ annullata."),
                            Ok(Err(e)) => win.show_toast(&format!("Undo fallito: {e}")),
                            Err(_) => {}
                        }
                    }
                });
            }
            UndoAction::MovedToSelected {
                entries,
                moved_pairs,
            } => {
                let (tx, rx) = async_channel::bounded(1);
                std::thread::spawn(move || {
                    let _ = tx.send_blocking(undo_selected_transfer(&moved_pairs, true));
                });
                let win_weak = self.downgrade();
                glib::spawn_future_local(async move {
                    if let Some(win) = win_weak.upgrade() {
                        match rx.recv().await {
                            Ok(Ok(())) => {
                                let store = win.imp().state.borrow().store.clone();
                                for (idx, asset) in entries {
                                    let pos = (idx as u32).min(store.n_items());
                                    store.insert(pos, &PhotoObject::from_asset(&asset));
                                }
                                win.display_selected_asset();
                                win.show_toast("Spostamento in Selezionate/ annullato.");
                            }
                            Ok(Err(e)) => win.show_toast(&format!("Undo fallito: {e}")),
                            Err(_) => {}
                        }
                    }
                });
            }
        }
    }

    fn find_store_index(&self, asset_id: usize) -> Option<u32> {
        let store = &self.imp().state.borrow().store;
        for i in 0..store.n_items() {
            if let Some(po) = store.item(i).and_then(|o| o.downcast::<PhotoObject>().ok()) {
                if po.asset_id() as usize == asset_id {
                    return Some(i);
                }
            }
        }
        None
    }

    fn step_asset(&self, delta: isize) {
        let (filter_model, selection) = {
            let st = self.imp().state.borrow();
            (st.filter_model.clone(), st.selection.clone())
        };
        let total = filter_model.n_items();
        if total == 0 {
            return;
        }
        let cur = selection.selected();
        if cur == gtk::INVALID_LIST_POSITION {
            selection.set_selected(0);
            return;
        }
        let next = (cur as isize + delta).clamp(0, (total - 1) as isize) as u32;
        if next != cur {
            selection.set_selected(next);
        }
    }

    fn jump_to(&self, idx: u32) {
        let (filter_model, selection) = {
            let st = self.imp().state.borrow();
            (st.filter_model.clone(), st.selection.clone())
        };
        let total = filter_model.n_items();
        if total > 0 {
            selection.set_selected(idx.min(total - 1));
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
        if let Some(pb) = &st.pill_box {
            pb.set_visible(enabled && st.filter_model.n_items() > 0);
        }
    }

    fn toggle_fullscreen(&self) {
        if self.is_fullscreen() || self.imp().state.borrow().is_fullscreen {
            self.exit_fullscreen();
        } else {
            self.imp().state.borrow_mut().is_fullscreen = true;
            self.fullscreen();
            self.arm_fullscreen_hide_timer();
            if self.imp().state.borrow().auto_hide_headerbar_fullscreen {
                self.schedule_headerbar_hide_timer();
            }
        }
    }

    fn exit_fullscreen(&self) {
        self.cancel_headerbar_hide_timer();
        {
            let mut st = self.imp().state.borrow_mut();
            st.is_fullscreen = false;
            if let Some(id) = st.fullscreen_timer.take() {
                id.remove();
            }
        }
        self.unfullscreen();
        self.set_headerbar_revealed(true);
        self.set_chrome_visible(true);
    }

    fn set_headerbar_revealed(&self, revealed: bool) {
        let toolbar_opt = self.imp().state.borrow().root_toolbar_view.clone();
        if let Some(toolbar) = toolbar_opt {
            toolbar.set_reveal_top_bars(revealed);
        }
    }

    fn cancel_headerbar_hide_timer(&self) {
        if let Some(id) = self.imp().state.borrow_mut().headerbar_hide_timer.take() {
            id.remove();
        }
    }

    fn has_open_headerbar_popover(&self) -> bool {
        let st = self.imp().state.borrow();
        st.app_menu_btn.as_ref().is_some_and(|b| b.is_active())
            || st.filter_menu_btn.as_ref().is_some_and(|b| b.is_active())
            || st.batch_menu_btn.as_ref().is_some_and(|b| b.is_active())
    }

    fn schedule_headerbar_hide_timer(&self) {
        self.cancel_headerbar_hide_timer();
        let eligible = {
            let st = self.imp().state.borrow();
            self.is_fullscreen() && st.auto_hide_headerbar_fullscreen && !st.is_pointer_in_header
        } && !self.has_open_headerbar_popover();

        if !eligible {
            return;
        }

        let win_weak = self.downgrade();
        let timer_id = glib::timeout_add_local_once(FULLSCREEN_AUTOHIDE_DELAY, move || {
            let Some(win) = win_weak.upgrade() else {
                return;
            };
            let should_hide = {
                let mut st = win.imp().state.borrow_mut();
                st.headerbar_hide_timer = None;
                win.is_fullscreen() && st.auto_hide_headerbar_fullscreen && !st.is_pointer_in_header
            } && !win.has_open_headerbar_popover();

            if should_hide {
                win.set_headerbar_revealed(false);
            }
        });
        self.imp().state.borrow_mut().headerbar_hide_timer = Some(timer_id);
    }

    fn set_chrome_visible(&self, visible: bool) {
        let st = self.imp().state.borrow();
        for w in [
            st.prev_btn.as_ref().map(|w| w.upcast_ref::<gtk::Widget>()),
            st.next_btn.as_ref().map(|w| w.upcast_ref::<gtk::Widget>()),
            st.pill_box.as_ref().map(|w| w.upcast_ref::<gtk::Widget>()),
            st.zoom_bar
                .as_ref()
                .map(|z| z.widget().upcast_ref::<gtk::Widget>()),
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

        if let Some(toolbar) = &st.root_toolbar_view {
            if visible {
                toolbar.set_cursor(None);
            } else if let Some(none_cursor) = gdk::Cursor::from_name("none", None) {
                toolbar.set_cursor(Some(&none_cursor));
            }
        }
    }

    fn arm_fullscreen_hide_timer(&self) {
        if !self.is_fullscreen() && !self.imp().state.borrow().is_fullscreen {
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
                    win.is_fullscreen() || st.is_fullscreen
                };
                if still_fs {
                    win.set_chrome_visible(false);
                }
            });
        self.imp().state.borrow_mut().fullscreen_timer = Some(timer_id);
    }

    fn setup_fullscreen_motion(&self) {
        // 1. Track pointer inside HeaderBar to pause auto-hide while interacting
        if let Some(hb) = self.imp().state.borrow().header_bar.clone() {
            let hb_motion = gtk::EventControllerMotion::new();
            let win_weak = self.downgrade();
            hb_motion.connect_enter(move |_, _, _| {
                if let Some(win) = win_weak.upgrade() {
                    win.imp().state.borrow_mut().is_pointer_in_header = true;
                    win.cancel_headerbar_hide_timer();
                }
            });
            let win_weak = self.downgrade();
            hb_motion.connect_motion(move |_, _, _| {
                if let Some(win) = win_weak.upgrade() {
                    win.imp().state.borrow_mut().is_pointer_in_header = true;
                    win.cancel_headerbar_hide_timer();
                }
            });
            let win_weak = self.downgrade();
            hb_motion.connect_leave(move |_| {
                if let Some(win) = win_weak.upgrade() {
                    win.imp().state.borrow_mut().is_pointer_in_header = false;
                    win.schedule_headerbar_hide_timer();
                }
            });
            hb.add_controller(hb_motion);
        }

        // 2. Pause HeaderBar auto-hide while any HeaderBar popover/menu is open
        let menu_btns = {
            let st = self.imp().state.borrow();
            [
                st.app_menu_btn.clone(),
                st.filter_menu_btn.clone(),
                st.batch_menu_btn.clone(),
            ]
        };
        for btn in menu_btns.into_iter().flatten() {
            let win_weak = self.downgrade();
            btn.connect_active_notify(move |b| {
                if let Some(win) = win_weak.upgrade() {
                    if b.is_active() {
                        win.cancel_headerbar_hide_timer();
                    } else {
                        win.schedule_headerbar_hide_timer();
                    }
                }
            });
        }

        // 3. Capture pointer motion across the entire window for top-edge HeaderBar trigger
        let motion = gtk::EventControllerMotion::new();
        motion.set_propagation_phase(gtk::PropagationPhase::Capture);
        let handle_motion = {
            let win_weak = self.downgrade();
            move |y: f64| {
                let Some(win) = win_weak.upgrade() else {
                    return;
                };
                if !win.is_fullscreen() && !win.imp().state.borrow().is_fullscreen {
                    return;
                }
                win.arm_fullscreen_hide_timer();

                let (auto_hide, toolbar_opt) = {
                    let st = win.imp().state.borrow();
                    (
                        st.auto_hide_headerbar_fullscreen,
                        st.root_toolbar_view.clone(),
                    )
                };
                if auto_hide && y <= TOP_EDGE_TRIGGER_PX {
                    if let Some(toolbar) = toolbar_opt {
                        if !toolbar.reveals_top_bars() {
                            toolbar.set_reveal_top_bars(true);
                        }
                    }
                    win.schedule_headerbar_hide_timer();
                }
            }
        };
        let hm_enter = handle_motion.clone();
        motion.connect_enter(move |_, _, y| hm_enter(y));
        motion.connect_motion(move |_, _, y| handle_motion(y));
        if let Some(toolbar) = self.imp().state.borrow().root_toolbar_view.as_ref() {
            toolbar.add_controller(motion);
        }

        // 4. Sync with external/WM fullscreen transitions
        self.connect_fullscreened_notify(|win| {
            let is_fs = win.is_fullscreen();
            let auto_hide = {
                let mut st = win.imp().state.borrow_mut();
                st.is_fullscreen = is_fs;
                st.auto_hide_headerbar_fullscreen
            };
            if is_fs {
                if let Some(toolbar) = win.imp().state.borrow().root_toolbar_view.as_ref() {
                    toolbar.set_extend_content_to_top_edge(true);
                }
                win.arm_fullscreen_hide_timer();
                if auto_hide {
                    win.schedule_headerbar_hide_timer();
                } else {
                    win.set_headerbar_revealed(true);
                }
            } else {
                win.cancel_headerbar_hide_timer();
                if let Some(id) = win.imp().state.borrow_mut().fullscreen_timer.take() {
                    id.remove();
                }
                win.set_headerbar_revealed(true);
                win.set_chrome_visible(true);
            }
        });
    }

    fn setup_shortcuts(&self) {
        let key_ctrl = gtk::EventControllerKey::new();
        let win_weak = self.downgrade();
        key_ctrl.connect_key_pressed(move |_, key, _, mods| {
            let Some(win) = win_weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if win.visible_dialog().is_some() {
                return glib::Propagation::Proceed;
            }

            let ctrl = mods.contains(gdk::ModifierType::CONTROL_MASK);
            let shift = mods.contains(gdk::ModifierType::SHIFT_MASK);
            if mods.contains(gdk::ModifierType::ALT_MASK) {
                return glib::Propagation::Proceed;
            }

            if ctrl {
                match key {
                    gdk::Key::O | gdk::Key::o if shift => {
                        win.show_open_folder_dialog();
                        return glib::Propagation::Stop;
                    }
                    gdk::Key::o => {
                        win.show_open_dialog();
                        return glib::Propagation::Stop;
                    }
                    gdk::Key::question => {
                        show_shortcuts_dialog(win.upcast_ref::<adw::ApplicationWindow>());
                        return glib::Propagation::Stop;
                    }
                    gdk::Key::z => {
                        win.perform_undo();
                        return glib::Propagation::Stop;
                    }
                    gdk::Key::plus | gdk::Key::equal | gdk::Key::KP_Add if win.is_grid_mode() => {
                        if let (Some(gv), Some(sc)) = (
                            win.imp().state.borrow().grid_view.as_ref(),
                            win.imp().state.borrow().thumb_scale.as_ref(),
                        ) {
                            let sz = gv.adjust_thumb_size(24);
                            sc.set_value(sz as f64);
                        }
                        return glib::Propagation::Stop;
                    }
                    gdk::Key::minus | gdk::Key::KP_Subtract if win.is_grid_mode() => {
                        if let (Some(gv), Some(sc)) = (
                            win.imp().state.borrow().grid_view.as_ref(),
                            win.imp().state.borrow().thumb_scale.as_ref(),
                        ) {
                            let sz = gv.adjust_thumb_size(-24);
                            sc.set_value(sz as f64);
                        }
                        return glib::Propagation::Stop;
                    }
                    _ => return glib::Propagation::Proceed,
                }
            }

            if shift {
                match key {
                    gdk::Key::C => {
                        win.transfer_current_to_selected(false);
                        return glib::Propagation::Stop;
                    }
                    gdk::Key::M => {
                        win.transfer_current_to_selected(true);
                        return glib::Propagation::Stop;
                    }
                    _ => {}
                }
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
                    let last = win
                        .imp()
                        .state
                        .borrow()
                        .filter_model
                        .n_items()
                        .saturating_sub(1);
                    win.jump_to(last);
                    glib::Propagation::Stop
                }
                gdk::Key::g | gdk::Key::G => {
                    let next = !win.is_grid_mode();
                    win.set_grid_mode(next);
                    glib::Propagation::Stop
                }
                gdk::Key::b | gdk::Key::B => {
                    if let Some(btn) = win.imp().state.borrow().filmstrip_toggle_btn.as_ref() {
                        btn.set_active(!btn.is_active());
                    }
                    glib::Propagation::Stop
                }
                gdk::Key::p | gdk::Key::P => {
                    win.toggle_pick(PickFlag::Picked);
                    glib::Propagation::Stop
                }
                gdk::Key::x | gdk::Key::X => {
                    win.toggle_pick(PickFlag::Rejected);
                    glib::Propagation::Stop
                }
                gdk::Key::u | gdk::Key::U => {
                    win.apply_culling_change(|mut m| {
                        m.pick = PickFlag::None;
                        m
                    });
                    glib::Propagation::Stop
                }
                gdk::Key::_0 | gdk::Key::KP_0 => {
                    win.apply_culling_change(|mut m| {
                        m.rating = 0;
                        m
                    });
                    glib::Propagation::Stop
                }
                gdk::Key::_1 | gdk::Key::KP_1 => {
                    win.set_rating_toggle(1);
                    glib::Propagation::Stop
                }
                gdk::Key::_2 | gdk::Key::KP_2 => {
                    win.set_rating_toggle(2);
                    glib::Propagation::Stop
                }
                gdk::Key::_3 | gdk::Key::KP_3 => {
                    win.set_rating_toggle(3);
                    glib::Propagation::Stop
                }
                gdk::Key::_4 | gdk::Key::KP_4 => {
                    win.set_rating_toggle(4);
                    glib::Propagation::Stop
                }
                gdk::Key::_5 | gdk::Key::KP_5 => {
                    win.set_rating_toggle(5);
                    glib::Propagation::Stop
                }
                gdk::Key::Delete | gdk::Key::KP_Delete => {
                    win.trash_current_asset();
                    glib::Propagation::Stop
                }
                gdk::Key::z | gdk::Key::Z => {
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
                gdk::Key::question => {
                    show_shortcuts_dialog(win.upcast_ref::<adw::ApplicationWindow>());
                    glib::Propagation::Stop
                }
                gdk::Key::Escape => {
                    if win.imp().state.borrow().is_fullscreen {
                        win.exit_fullscreen();
                        glib::Propagation::Stop
                    } else if win.imp().state.borrow().entered_single_from_grid
                        && !win.is_grid_mode()
                    {
                        win.set_grid_mode(true);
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
        let filter = gtk::FileFilter::new();
        filter.set_name(Some("Foto RAW e Immagini"));
        for ext in [
            "raf", "RAF", "dng", "DNG", "arw", "ARW", "nef", "NEF", "cr2", "CR2", "cr3", "CR3",
            "orf", "ORF", "rw2", "RW2", "pef", "PEF", "srw", "SRW", "rwl", "RWL", "3fr", "3FR",
            "jpg", "JPG", "jpeg", "JPEG", "png", "PNG", "webp", "WEBP",
        ] {
            filter.add_suffix(ext);
        }

        let filters = gio::ListStore::new::<gtk::FileFilter>();
        filters.append(&filter);

        let dialog = gtk::FileDialog::builder()
            .title("Apri foto")
            .modal(true)
            .filters(&filters)
            .default_filter(&filter)
            .build();

        let win_weak = self.downgrade();
        dialog.open(Some(self), gio::Cancellable::NONE, move |res| {
            if let (Ok(file), Some(win)) = (res, win_weak.upgrade()) {
                if let Some(path) = file.path() {
                    win.open_path(path);
                }
            }
        });
    }

    fn show_open_folder_dialog(&self) {
        let dialog = gtk::FileDialog::builder()
            .title("Apri cartella")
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

    fn show_select_selected_folder_dialog(&self) {
        let mut builder = gtk::FileDialog::builder()
            .title("Seleziona cartella SELEZIONATE")
            .modal(true);

        let initial_dir = {
            let st = self.imp().state.borrow();
            st.selected_target_dir
                .as_ref()
                .filter(|p| p.is_dir())
                .cloned()
                .or_else(|| st.folder.as_ref().filter(|p| p.is_dir()).cloned())
        };
        if let Some(dir) = initial_dir {
            builder = builder.initial_folder(&gio::File::for_path(dir));
        }

        let dialog = builder.build();
        let win_weak = self.downgrade();
        dialog.select_folder(Some(self), gio::Cancellable::NONE, move |res| {
            let Some(win) = win_weak.upgrade() else {
                return;
            };
            match res {
                Ok(file) => {
                    if let Some(path) = file.path() {
                        win.imp().state.borrow_mut().selected_target_dir = Some(path.clone());
                        let mut cfg = AppConfig::load_or_default();
                        cfg.selected_target_dir = Some(path.clone());
                        if let Err(e) = cfg.save() {
                            win.show_toast(&format!(
                                "Impossibile salvare la cartella SELEZIONATE: {e}"
                            ));
                        } else {
                            win.refresh_batch_dest_ui();
                            win.show_toast(&format!("Cartella SELEZIONATE: {}", path.display()));
                        }
                    }
                }
                Err(err) => {
                    if !err.matches(gtk::DialogError::Dismissed) {
                        win.show_toast(&format!("Impossibile selezionare la cartella: {err}"));
                    }
                }
            }
        });
    }

    fn reset_selected_target_dir(&self) {
        self.imp().state.borrow_mut().selected_target_dir = None;
        let mut cfg = AppConfig::load_or_default();
        cfg.selected_target_dir = None;
        if let Err(e) = cfg.save() {
            self.show_toast(&format!("Errore salvataggio configurazione: {e}"));
        } else {
            self.refresh_batch_dest_ui();
            self.show_toast("Ripristinata cartella predefinita Selezionate/");
        }
    }

    fn show_toast(&self, message: &str) {
        if let Some(toasts) = self.imp().state.borrow().toast_overlay.as_ref() {
            let toast = adw::Toast::new(message);
            toast.set_use_markup(false);
            toast.set_timeout(4);
            toasts.add_toast(toast);
        }
    }

    fn show_undo_toast(&self, message: &str) {
        if let Some(toasts) = self.imp().state.borrow().toast_overlay.as_ref() {
            let toast = adw::Toast::builder()
                .title(message)
                .button_label("Annulla")
                .use_markup(false)
                .timeout(5)
                .build();
            let win_weak = self.downgrade();
            toast.connect_button_clicked(move |_| {
                if let Some(win) = win_weak.upgrade() {
                    win.perform_undo();
                }
            });
            toasts.add_toast(toast);
        }
    }
}
