use std::cell::RefCell;
use std::collections::HashSet;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use adw::prelude::*;
use adw::subclass::prelude::*;
use gtk4 as gtk;
use gtk4::{gdk, gio, glib};
use libadwaita as adw;

use crate::core::cache::ImageCache;
use crate::core::config::{
    is_local_selected_sentinel, resolve_configured_target_dir, resolve_selected_target_dir,
    AppConfig, LOCAL_SELEZIONATE_SENTINEL,
};
use crate::core::culling::{copy_to_target_dir, move_to_target_dir, UndoAction, UndoManager};
use crate::core::decoder::{
    decode_full_preview_with_index, populate_histogram_and_extended_exif,
    scale_thumbnail_from_decoded, SHARED_THUMB_DECODE_EDGE,
};
use crate::core::disk_cache::ClearCacheStats;
use crate::core::scanner::{read_xmp_batch_stream, scan_path_fast, SortOrder};
use crate::core::sync_queue::{IoSyncQueue, SyncQueueEvent};
use crate::core::target_matcher::{list_target_entries, match_assets_against_target};
use crate::core::thumb_pool::ThumbnailWorkerPool;
use crate::core::types::{
    CullingMetadata, DecodedImage, IrisError, IrisResult, PhotoAsset, PickFlag, TargetAssetStatus,
    TargetFileRef, TargetSyncState,
};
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
struct FilterCounts {
    all: usize,
    picked_only: usize,
    hide_rejected: usize,
    min_rating_1: usize,
    min_rating_3: usize,
    rating_5: usize,
}

impl FilterCounts {
    fn from_assets(assets: &[PhotoAsset]) -> Self {
        let mut counts = Self::default();
        for a in assets {
            counts.update_for_asset_change(None, Some(a.culling));
        }
        counts
    }

    fn from_store(store: &gio::ListStore) -> Self {
        let mut counts = Self::default();
        for i in 0..store.n_items() {
            if let Some(po) = store.item(i).and_then(|o| o.downcast::<PhotoObject>().ok()) {
                counts.update_for_asset_change(None, Some(po.culling()));
            }
        }
        counts
    }

    fn update_for_asset_change(
        &mut self,
        old_meta: Option<CullingMetadata>,
        new_meta: Option<CullingMetadata>,
    ) {
        if let Some(m) = old_meta {
            self.all = self.all.saturating_sub(1);
            if m.pick == PickFlag::Picked {
                self.picked_only = self.picked_only.saturating_sub(1);
            }
            if m.pick != PickFlag::Rejected {
                self.hide_rejected = self.hide_rejected.saturating_sub(1);
            }
            if m.rating >= 1 {
                self.min_rating_1 = self.min_rating_1.saturating_sub(1);
            }
            if m.rating >= 3 {
                self.min_rating_3 = self.min_rating_3.saturating_sub(1);
            }
            if m.rating == 5 {
                self.rating_5 = self.rating_5.saturating_sub(1);
            }
        }
        if let Some(m) = new_meta {
            self.all += 1;
            if m.pick == PickFlag::Picked {
                self.picked_only += 1;
            }
            if m.pick != PickFlag::Rejected {
                self.hide_rejected += 1;
            }
            if m.rating >= 1 {
                self.min_rating_1 += 1;
            }
            if m.rating >= 3 {
                self.min_rating_3 += 1;
            }
            if m.rating == 5 {
                self.rating_5 += 1;
            }
        }
    }

    fn count_for(&self, mode: FilterMode) -> usize {
        match mode {
            FilterMode::All => self.all,
            FilterMode::PickedOnly => self.picked_only,
            FilterMode::HideRejected => self.hide_rejected,
            FilterMode::MinRating(1) => self.min_rating_1,
            FilterMode::MinRating(3) => self.min_rating_3,
            FilterMode::MinRating(5) => self.rating_5,
            FilterMode::MinRating(_) => self.all,
        }
    }
}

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
    is_placeholder: bool,
    result: IrisResult<Arc<DecodedImage>>,
}

struct ExtendedMetaMsg {
    asset_id: usize,
    epoch: u64,
    enriched: Arc<DecodedImage>,
}

struct WindowState {
    folder: Option<PathBuf>,
    selected_target_dir: Option<PathBuf>,
    copy_include_jpg: bool,
    auto_advance_on_pick: bool,
    quick_cull_mode: bool,
    store: gio::ListStore,
    filter: gtk::CustomFilter,
    filter_model: gtk::FilterListModel,
    selection: gtk::SingleSelection,
    filter_mode: FilterMode,
    filter_counts: FilterCounts,
    undo: UndoManager,
    cache: Arc<ImageCache>,
    thumb_pool: Arc<ThumbnailWorkerPool>,
    decode_tx: async_channel::Sender<DecodeMsg>,
    extended_tx: async_channel::Sender<ExtendedMetaMsg>,
    io_queue: Option<IoSyncQueue>,
    user_modified_asset_ids: HashSet<usize>,
    open_folder_epoch: u64,
    xmp_hydration_epoch: u64,
    target_scan_epoch: u64,
    extended_meta_epoch: Arc<AtomicU64>,
    pending_direct_copy_asset_id: Option<usize>,
    pending_direct_copy_auto_advance: bool,
    target_queue_pending_count: usize,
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
    quick_target_btn: Option<gtk::Button>,
    quick_target_label: Option<gtk::Label>,
    queue_pill: Option<gtk::Box>,
    queue_spinner: Option<gtk::Spinner>,
    queue_label: Option<gtk::Label>,
    auto_advance_btn: Option<gtk::Button>,
    quick_exit_btn: Option<gtk::Button>,
    sidebar_btn: Option<gtk::ToggleButton>,
    app_menu_btn: Option<gtk::MenuButton>,
    filter_menu_btn: Option<gtk::MenuButton>,
    filter_btn_label: Option<gtk::Label>,
    filter_mode_btns: Vec<(FilterMode, gtk::Button)>,
    batch_menu_btn: Option<gtk::MenuButton>,
    batch_dest_label: Option<gtk::Label>,
    batch_reset_btn: Option<gtk::Button>,
    batch_include_jpg_btn: Option<gtk::Button>,
    batch_auto_advance_btn: Option<gtk::Button>,
    batch_remove_target_btn: Option<gtk::Button>,
    batch_retry_btn: Option<gtk::Button>,
    thumb_scale: Option<gtk::Scale>,
    zoom_bar: Option<Rc<IrisZoomBar>>,
    grid_toggle_btn: Option<gtk::ToggleButton>,
    filmstrip_toggle_btn: Option<gtk::ToggleButton>,
    pill_box: Option<gtk::Box>,
    pill_pick_btn: Option<gtk::Button>,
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
        let cache = Arc::new(ImageCache::with_defaults());
        let thumb_pool = Arc::new(ThumbnailWorkerPool::new(Arc::clone(&cache)));
        let (decode_tx, _) = async_channel::unbounded();
        let (extended_tx, _) = async_channel::unbounded();
        Self {
            folder: None,
            selected_target_dir: None,
            copy_include_jpg: true,
            auto_advance_on_pick: false,
            quick_cull_mode: false,
            store,
            filter,
            filter_model,
            selection,
            filter_mode: FilterMode::All,
            filter_counts: FilterCounts::default(),
            undo: UndoManager::new(),
            cache,
            thumb_pool,
            decode_tx,
            extended_tx,
            io_queue: None,
            user_modified_asset_ids: HashSet::new(),
            open_folder_epoch: 0,
            xmp_hydration_epoch: 0,
            target_scan_epoch: 0,
            extended_meta_epoch: Arc::new(AtomicU64::new(0)),
            pending_direct_copy_asset_id: None,
            pending_direct_copy_auto_advance: false,
            target_queue_pending_count: 0,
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
            quick_target_btn: None,
            quick_target_label: None,
            queue_pill: None,
            queue_spinner: None,
            queue_label: None,
            auto_advance_btn: None,
            quick_exit_btn: None,
            sidebar_btn: None,
            app_menu_btn: None,
            filter_menu_btn: None,
            filter_btn_label: None,
            filter_mode_btns: Vec::new(),
            batch_menu_btn: None,
            batch_dest_label: None,
            batch_reset_btn: None,
            batch_include_jpg_btn: None,
            batch_auto_advance_btn: None,
            batch_remove_target_btn: None,
            batch_retry_btn: None,
            thumb_scale: None,
            zoom_bar: None,
            grid_toggle_btn: None,
            filmstrip_toggle_btn: None,
            pill_box: None,
            pill_pick_btn: None,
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

    /// Scans a file or directory (recursively) and populates the shared reactive `ListStore`.
    pub fn open_path(&self, path: PathBuf) {
        let (selected_target_dir, open_epoch) = {
            let mut st = self.imp().state.borrow_mut();
            st.open_folder_epoch = st.open_folder_epoch.wrapping_add(1);
            (st.selected_target_dir.clone(), st.open_folder_epoch)
        };
        let excluded_target_dir = if path.is_dir() {
            resolve_configured_target_dir(Some(&path), selected_target_dir.as_deref())
        } else {
            None
        };
        let (tx, rx) = async_channel::bounded::<IrisResult<crate::core::scanner::ScanResult>>(1);
        std::thread::spawn(move || {
            let res = scan_path_fast(
                &path,
                SortOrder::NaturalName,
                excluded_target_dir.as_deref(),
            );
            let _ = tx.send_blocking(res);
        });

        let win_weak = self.downgrade();
        glib::spawn_future_local(async move {
            let Some(win) = win_weak.upgrade() else {
                return;
            };
            match rx.recv().await {
                Ok(Ok(scan)) => {
                    if win.imp().state.borrow().open_folder_epoch != open_epoch {
                        return;
                    }
                    if scan.assets.is_empty() {
                        win.show_toast(
                            "Nessuna foto RAW o JPG trovata nella cartella o nelle sottocartelle.",
                        );
                        return;
                    }
                    let start_idx = scan.selected_index.unwrap_or(0) as u32;
                    let counts = FilterCounts::from_assets(&scan.assets);
                    let objects: Vec<PhotoObject> =
                        scan.assets.iter().map(PhotoObject::from_asset).collect();

                    let (store, selection, stack, canvas, hydration_epoch) = {
                        let mut st = win.imp().state.borrow_mut();
                        if let Some(ref q) = st.io_queue {
                            q.clear_all_pending();
                        }
                        st.xmp_hydration_epoch = st.xmp_hydration_epoch.wrapping_add(1);
                        st.target_scan_epoch = st.target_scan_epoch.wrapping_add(1);
                        st.extended_meta_epoch.fetch_add(1, Ordering::AcqRel);
                        st.pending_direct_copy_asset_id = None;
                        st.pending_direct_copy_auto_advance = false;
                        st.user_modified_asset_ids.clear();
                        st.folder = Some(scan.directory);
                        st.filter_counts = counts;
                        st.undo.clear();
                        st.thumb_pool.advance_folder_epoch();
                        st.cache.clear();
                        let _ = st.cache.advance_epoch();
                        st.active_decode_asset_id = None;
                        (
                            st.store.clone(),
                            st.selection.clone(),
                            st.stack.clone(),
                            st.canvas.clone(),
                            st.xmp_hydration_epoch,
                        )
                    };

                    // Atomic splice emits a single items-changed notification instead of two resets.
                    store.splice(0, store.n_items(), &objects);
                    win.refresh_filter_menu_counts();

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

                    if scan.needs_background_xmp_hydration {
                        win.hydrate_xmp_in_background(scan.assets, hydration_epoch);
                    }
                    win.refresh_target_backup_statuses();
                }
                Ok(Err(e)) => {
                    if win.imp().state.borrow().open_folder_epoch == open_epoch {
                        win.show_toast(&format!("Impossibile aprire il percorso: {e}"));
                    }
                }
                Err(_) => {}
            }
        });
    }

    fn hydrate_xmp_in_background(&self, assets: Vec<PhotoAsset>, hydration_epoch: u64) {
        const XMP_BATCH_SIZE: usize = 50;
        let (tx, rx) = async_channel::unbounded::<Vec<(usize, CullingMetadata)>>();
        std::thread::spawn(move || {
            read_xmp_batch_stream(&assets, XMP_BATCH_SIZE, |batch| {
                tx.send_blocking(batch).is_ok()
            });
        });

        let win_weak = self.downgrade();
        glib::spawn_future_local(async move {
            let Some(win) = win_weak.upgrade() else {
                return;
            };
            let (store, filter) = {
                let st = win.imp().state.borrow();
                (st.store.clone(), st.filter.clone())
            };

            let mut id_to_po: std::collections::HashMap<usize, PhotoObject> =
                std::collections::HashMap::with_capacity(store.n_items() as usize);
            for i in 0..store.n_items() {
                if let Some(po) = store.item(i).and_then(|o| o.downcast::<PhotoObject>().ok()) {
                    id_to_po.insert(po.asset_id() as usize, po);
                }
            }

            while let Ok(batch) = rx.recv().await {
                if batch.is_empty() {
                    continue;
                }
                let (modified_ids, current_epoch) = {
                    let st = win.imp().state.borrow();
                    (st.user_modified_asset_ids.clone(), st.xmp_hydration_epoch)
                };
                if current_epoch != hydration_epoch {
                    return;
                }

                let mut any_changed = false;
                for (id, meta) in batch {
                    if modified_ids.contains(&id) {
                        continue;
                    }
                    if let Some(po) = id_to_po.get(&id) {
                        if po.culling() != meta {
                            po.update_culling(meta, None);
                            any_changed = true;
                        }
                    }
                }

                if any_changed {
                    let updated_counts = FilterCounts::from_store(&store);
                    win.imp().state.borrow_mut().filter_counts = updated_counts;
                    win.refresh_filter_menu_counts();
                    filter.changed(gtk::FilterChange::Different);
                    if let Some((_, po)) = win.current_photo_object() {
                        win.update_pill_culling(&po);
                    }
                }
            }
        });
    }

    fn build_ui(&self, cfg: &AppConfig) {
        self.register_window_actions(cfg);

        let (decode_tx, decode_rx) = async_channel::unbounded::<DecodeMsg>();
        let (extended_tx, extended_rx) = async_channel::unbounded::<ExtendedMetaMsg>();
        let (sync_tx, sync_rx) = async_channel::unbounded::<SyncQueueEvent>();
        let io_queue = IoSyncQueue::new(sync_tx);

        let (selection, thumb_pool) = {
            let mut st = self.imp().state.borrow_mut();
            st.decode_tx = decode_tx;
            st.extended_tx = extended_tx;
            st.io_queue = Some(io_queue);
            st.selected_target_dir = cfg.selected_target_dir.clone();
            st.copy_include_jpg = cfg.copy_include_jpg;
            st.auto_advance_on_pick = cfg.auto_advance_on_pick;
            st.quick_cull_mode = cfg.quick_cull_mode;
            st.auto_hide_headerbar_fullscreen = cfg.auto_hide_headerbar_fullscreen;
            st.cache
                .set_extended_metadata_enabled(cfg.exif_panel_open && !cfg.quick_cull_mode);
            (st.selection.clone(), Arc::clone(&st.thumb_pool))
        };

        let win_weak = self.downgrade();
        glib::spawn_future_local(async move {
            while let Ok(msg) = decode_rx.recv().await {
                if let Some(win) = win_weak.upgrade() {
                    win.on_decode_finished(msg);
                }
            }
        });

        let win_weak = self.downgrade();
        glib::spawn_future_local(async move {
            while let Ok(msg) = extended_rx.recv().await {
                if let Some(win) = win_weak.upgrade() {
                    win.on_extended_metadata_ready(msg);
                }
            }
        });

        let win_weak = self.downgrade();
        glib::spawn_future_local(async move {
            while let Ok(ev) = sync_rx.recv().await {
                if let Some(win) = win_weak.upgrade() {
                    win.on_sync_queue_event(ev);
                }
            }
        });

        // Empty state
        let open_folder_empty_btn = gtk::Button::builder().label("Apri cartella").build();
        open_folder_empty_btn.add_css_class("pill");
        open_folder_empty_btn.add_css_class("suggested-action");
        open_folder_empty_btn.set_action_name(Some("win.open-folder"));

        let open_file_link_btn = gtk::Button::builder()
            .label("Ispeziona singolo file")
            .build();
        open_file_link_btn.add_css_class("flat");
        open_file_link_btn.add_css_class("iris-text-link");
        open_file_link_btn.set_halign(gtk::Align::Center);
        open_file_link_btn.set_action_name(Some("win.open-file"));
        open_file_link_btn.set_cursor(gdk::Cursor::from_name("pointer", None).as_ref());

        let empty_actions = gtk::Box::new(gtk::Orientation::Vertical, 12);
        empty_actions.set_halign(gtk::Align::Center);
        empty_actions.append(&open_folder_empty_btn);
        empty_actions.append(&open_file_link_btn);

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

        let filmstrip = Rc::new(IrisFilmstrip::new(&selection, Arc::clone(&thumb_pool)));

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

        // Bottom floating pill: Pick/Target badge + clickable 5 stars + EXIF summary
        let pill_box = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        pill_box.add_css_class("iris-pill-box");
        pill_box.set_halign(gtk::Align::Center);
        pill_box.set_valign(gtk::Align::End);
        pill_box.set_margin_bottom(18);
        pill_box.set_visible(false);

        let pill_pick_badge = gtk::Label::new(None);
        let pill_pick_btn = gtk::Button::new();
        pill_pick_btn.set_child(Some(&pill_pick_badge));
        pill_pick_btn.add_css_class("flat");
        pill_pick_btn.add_css_class("iris-pill-badge-btn");
        pill_pick_btn.set_focusable(false);
        pill_pick_btn.set_visible(false);
        let win_weak = self.downgrade();
        pill_pick_btn.connect_clicked(move |_| {
            if let Some(win) = win_weak.upgrade() {
                win.on_pill_badge_clicked();
            }
        });
        pill_box.append(&pill_pick_btn);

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
        let win_weak_act = self.downgrade();
        let win_weak_rm = self.downgrade();
        let grid_view = Rc::new(IrisGridView::new(
            &selection,
            thumb_pool,
            move |pos| {
                if let Some(win) = win_weak_act.upgrade() {
                    win.open_single_at(pos, true);
                }
            },
            move |asset_id| {
                if let Some(win) = win_weak_rm.upgrade() {
                    win.request_remove_target_copy(asset_id);
                }
            },
        ));
        grid_view.set_thumb_size(cfg.grid_thumb_size as i32);
        if cfg.filmstrip_open && !cfg.quick_cull_mode {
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

        let open_icon_name = gdk::Display::default()
            .map(|display| gtk::IconTheme::for_display(&display))
            .filter(|theme| theme.has_icon("folder-open-symbolic"))
            .map(|_| "folder-open-symbolic")
            .unwrap_or("document-open-symbolic");
        let open_btn = gtk::Button::from_icon_name(open_icon_name);
        open_btn.set_tooltip_text(Some("Apri cartella (Ctrl+O)"));
        open_btn.set_action_name(Some("win.open-folder"));

        let quick_target_label = gtk::Label::new(Some("Target…"));
        quick_target_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        quick_target_label.set_max_width_chars(20);
        let quick_target_btn = gtk::Button::new();
        quick_target_btn.set_child(Some(&quick_target_label));
        quick_target_btn.add_css_class("flat");
        quick_target_btn.add_css_class("iris-quick-target-prompt");
        quick_target_btn.set_focusable(false);
        quick_target_btn.set_visible(false);
        quick_target_btn.set_tooltip_text(Some("Seleziona cartella Target"));
        let win_weak = self.downgrade();
        quick_target_btn.connect_clicked(move |_| {
            if let Some(win) = win_weak.upgrade() {
                win.show_select_selected_folder_dialog();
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

        let queue_spinner = gtk::Spinner::new();
        queue_spinner.set_size_request(12, 12);
        let queue_label = gtk::Label::new(Some("Coda: 0"));
        let queue_pill = gtk::Box::new(gtk::Orientation::Horizontal, 5);
        queue_pill.add_css_class("iris-queue-pill");
        queue_pill.append(&queue_spinner);
        queue_pill.append(&queue_label);
        queue_pill.set_visible(false);

        let left_box = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        left_box.append(&open_btn);
        left_box.append(&quick_target_btn);
        left_box.append(&title_label);
        left_box.append(&counter_label);
        left_box.append(&kind_badge);
        left_box.append(&zoom_pill);
        left_box.append(&queue_pill);
        header_bar.pack_start(&left_box);

        // Right HeaderBar controls
        let auto_advance_btn = gtk::Button::with_label("Auto");
        auto_advance_btn.add_css_class("flat");
        auto_advance_btn.add_css_class("iris-quick-pill-idle");
        auto_advance_btn.set_focusable(false);
        auto_advance_btn.set_tooltip_text(Some("Auto-Advance dopo Pick (Shift+A)"));
        let win_weak = self.downgrade();
        auto_advance_btn.connect_clicked(move |_| {
            if let Some(win) = win_weak.upgrade() {
                win.toggle_auto_advance_on_pick();
            }
        });

        let quick_exit_btn = gtk::Button::with_label("Quick");
        quick_exit_btn.add_css_class("flat");
        quick_exit_btn.add_css_class("iris-quick-pill");
        quick_exit_btn.set_focusable(false);
        quick_exit_btn.set_visible(cfg.quick_cull_mode);
        quick_exit_btn.set_tooltip_text(Some("Esci da Modalità Quick Cull (Q)"));
        let win_weak = self.downgrade();
        quick_exit_btn.connect_clicked(move |_| {
            if let Some(win) = win_weak.upgrade() {
                win.toggle_quick_cull_mode();
            }
        });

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
            let Some(win) = win_weak.upgrade() else {
                return;
            };
            let active = btn.is_active();
            let (fs_opt, quick) = {
                let st = win.imp().state.borrow();
                (st.filmstrip.clone(), st.quick_cull_mode)
            };
            if let Some(fs) = fs_opt {
                fs.set_revealed(!quick && active);
            }
            let mut cfg = AppConfig::load_or_default();
            if cfg.filmstrip_open != active {
                cfg.filmstrip_open = active;
                let _ = cfg.save();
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

        let (filter_menu_btn, filter_btn_label, filter_mode_btns) = self.build_filter_menu();
        let (
            batch_menu_btn,
            batch_dest_label,
            batch_reset_btn,
            batch_include_jpg_btn,
            batch_auto_advance_btn,
            batch_remove_target_btn,
            batch_retry_btn,
        ) = self.build_batch_menu();
        let app_menu_btn = self.build_app_menu();

        header_bar.pack_end(&app_menu_btn);
        header_bar.pack_end(&fullscreen_btn);
        header_bar.pack_end(&sidebar_btn);
        header_bar.pack_end(&batch_menu_btn);
        header_bar.pack_end(&filter_menu_btn);
        header_bar.pack_end(&filmstrip_toggle_btn);
        header_bar.pack_end(&grid_toggle_btn);
        header_bar.pack_end(&thumb_scale);
        header_bar.pack_end(&quick_exit_btn);
        header_bar.pack_end(&auto_advance_btn);

        let exif_panel = Rc::new(ExifPanel::new());
        let split_view = adw::OverlaySplitView::builder()
            .sidebar_position(gtk::PackType::End)
            .show_sidebar(cfg.exif_panel_open && !cfg.quick_cull_mode)
            .content(&stack)
            .sidebar(exif_panel.widget())
            .build();
        split_view
            .bind_property("show-sidebar", &sidebar_btn, "active")
            .bidirectional()
            .sync_create()
            .build();
        let win_weak = self.downgrade();
        split_view.connect_show_sidebar_notify(move |_| {
            if let Some(win) = win_weak.upgrade() {
                win.on_exif_visibility_changed();
            }
        });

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
            st.quick_target_btn = Some(quick_target_btn);
            st.quick_target_label = Some(quick_target_label);
            st.queue_pill = Some(queue_pill);
            st.queue_spinner = Some(queue_spinner);
            st.queue_label = Some(queue_label);
            st.auto_advance_btn = Some(auto_advance_btn);
            st.quick_exit_btn = Some(quick_exit_btn);
            st.sidebar_btn = Some(sidebar_btn);
            st.app_menu_btn = Some(app_menu_btn);
            st.filter_menu_btn = Some(filter_menu_btn);
            st.filter_btn_label = Some(filter_btn_label);
            st.filter_mode_btns = filter_mode_btns;
            st.batch_menu_btn = Some(batch_menu_btn);
            st.batch_dest_label = Some(batch_dest_label);
            st.batch_reset_btn = Some(batch_reset_btn);
            st.batch_include_jpg_btn = Some(batch_include_jpg_btn);
            st.batch_auto_advance_btn = Some(batch_auto_advance_btn);
            st.batch_remove_target_btn = Some(batch_remove_target_btn);
            st.batch_retry_btn = Some(batch_retry_btn);
            st.thumb_scale = Some(thumb_scale);
            st.zoom_bar = Some(zoom_bar);
            st.grid_toggle_btn = Some(grid_toggle_btn);
            st.filmstrip_toggle_btn = Some(filmstrip_toggle_btn);
            st.pill_box = Some(pill_box);
            st.pill_pick_btn = Some(pill_pick_btn);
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
        self.apply_quick_cull_and_auto_ui();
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

        let open_file_action = gio::SimpleAction::new("open-file", None);
        let win_weak = self.downgrade();
        open_file_action.connect_activate(move |_, _| {
            if let Some(win) = win_weak.upgrade() {
                win.show_open_dialog();
            }
        });
        self.add_action(&open_file_action);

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

        let quick_cull_action = gio::SimpleAction::new_stateful(
            "quick-cull-mode",
            None,
            &cfg.quick_cull_mode.to_variant(),
        );
        let win_weak = self.downgrade();
        quick_cull_action.connect_activate(move |_, _| {
            if let Some(win) = win_weak.upgrade() {
                win.toggle_quick_cull_mode();
            }
        });
        self.add_action(&quick_cull_action);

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

        let clear_cache_action = gio::SimpleAction::new("clear-cache", None);
        let win_weak = self.downgrade();
        clear_cache_action.connect_activate(move |_, _| {
            if let Some(win) = win_weak.upgrade() {
                win.clear_all_caches_in_background();
            }
        });
        self.add_action(&clear_cache_action);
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
        files_section.append(Some("Ispeziona singolo file…"), Some("win.open-file"));
        files_section.append(
            Some("Seleziona cartella SELEZIONATE…"),
            Some("win.select-selected-folder"),
        );
        menu.append_section(None, &files_section);

        let view_section = gio::Menu::new();
        view_section.append(Some("Modalità Quick Cull (Q)"), Some("win.quick-cull-mode"));
        view_section.append(
            Some("Nascondi automaticamente barra dei menù se a schermo intero"),
            Some("win.auto-hide-headerbar-fullscreen"),
        );
        menu.append_section(None, &view_section);

        let maintenance_section = gio::Menu::new();
        maintenance_section.append(Some("Pulisci cache"), Some("win.clear-cache"));
        menu.append_section(None, &maintenance_section);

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
                .filmstrip_toggle_btn
                .as_ref()
                .map(|b| b.is_active())
                .unwrap_or_else(|| {
                    st.filmstrip
                        .as_ref()
                        .map(|f| f.is_revealed())
                        .unwrap_or(true)
                });
            cfg.grid_thumb_size = st
                .grid_view
                .as_ref()
                .map(|g| g.thumb_size() as u32)
                .unwrap_or(210);
            cfg.selected_target_dir = st.selected_target_dir.clone();
            cfg.auto_hide_headerbar_fullscreen = st.auto_hide_headerbar_fullscreen;
            cfg.copy_include_jpg = st.copy_include_jpg;
            cfg.auto_advance_on_pick = st.auto_advance_on_pick;
            cfg.quick_cull_mode = st.quick_cull_mode;
            let _ = cfg.save();
            glib::Propagation::Proceed
        });
    }

    fn build_filter_menu(&self) -> (gtk::MenuButton, gtk::Label, Vec<(FilterMode, gtk::Button)>) {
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

        let mut mode_btns = Vec::with_capacity(modes.len());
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
            mode_btns.push((mode, btn));
        }

        popover.set_child(Some(&vbox));
        let menu_btn = gtk::MenuButton::builder()
            .child(&box_inner)
            .popover(&popover)
            .tooltip_text("Filtra foto")
            .build();
        (menu_btn, lbl, mode_btns)
    }

    fn refresh_filter_menu_counts(&self) {
        let (counts, btns) = {
            let st = self.imp().state.borrow();
            (st.filter_counts, st.filter_mode_btns.clone())
        };
        for (mode, btn) in btns {
            let cnt = counts.count_for(mode);
            btn.set_label(&format!("{} ({cnt})", mode.label()));
        }
    }

    fn make_popover_btn(
        &self,
        popover: &gtk::Popover,
        title: &str,
        close_on_click: bool,
        on_click: impl Fn(&IrisWindow) + 'static,
    ) -> gtk::Button {
        let btn = gtk::Button::with_label(title);
        btn.add_css_class("flat");
        if let Some(child_lbl) = btn.child().and_downcast::<gtk::Label>() {
            child_lbl.set_xalign(0.0);
        }
        let win_weak = self.downgrade();
        let pop_weak = popover.downgrade();
        btn.connect_clicked(move |_| {
            if close_on_click {
                if let Some(pop) = pop_weak.upgrade() {
                    pop.popdown();
                }
            }
            if let Some(win) = win_weak.upgrade() {
                on_click(&win);
            }
        });
        btn
    }

    #[allow(clippy::type_complexity)]
    fn build_batch_menu(
        &self,
    ) -> (
        gtk::MenuButton,
        gtk::Label,
        gtk::Button,
        gtk::Button,
        gtk::Button,
        gtk::Button,
        gtk::Button,
    ) {
        let popover = gtk::Popover::new();
        let vbox = gtk::Box::new(gtk::Orientation::Vertical, 4);
        vbox.set_margin_top(6);
        vbox.set_margin_bottom(6);
        vbox.set_margin_start(6);
        vbox.set_margin_end(6);

        let dest_lbl = gtk::Label::new(Some("Target: Scegli Target…"));
        dest_lbl.add_css_class("dim-label");
        dest_lbl.add_css_class("caption");
        dest_lbl.set_xalign(0.0);
        dest_lbl.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        dest_lbl.set_max_width_chars(34);
        dest_lbl.set_margin_start(8);
        dest_lbl.set_margin_end(8);
        dest_lbl.set_margin_top(2);
        vbox.append(&dest_lbl);

        vbox.append(
            &self.make_popover_btn(&popover, "Scegli cartella Target…", true, |w| {
                w.show_select_selected_folder_dialog()
            }),
        );
        vbox.append(&self.make_popover_btn(
            &popover,
            "Usa Selezionate/ in cartella corrente",
            true,
            |w| w.use_local_selected_folder(),
        ));

        let reset_btn = self.make_popover_btn(
            &popover,
            "Chiedi Target alla prossima selezione",
            true,
            |w| w.reset_selected_target_dir(),
        );
        reset_btn.set_visible(false);
        vbox.append(&reset_btn);

        vbox.append(&gtk::Separator::new(gtk::Orientation::Horizontal));

        let include_jpg_btn =
            self.make_popover_btn(&popover, "[✓] Copia anche JPG abbinato", false, |w| {
                w.toggle_copy_include_jpg()
            });
        vbox.append(&include_jpg_btn);

        let auto_advance_btn = self.make_popover_btn(
            &popover,
            "[ ] Auto-Advance dopo Pick (Shift+A)",
            false,
            |w| w.toggle_auto_advance_on_pick(),
        );
        vbox.append(&auto_advance_btn);

        vbox.append(&gtk::Separator::new(gtk::Orientation::Horizontal));

        let remove_target_btn = self.make_popover_btn(
            &popover,
            "Rimuovi copia da Target (Shift+Canc)",
            true,
            |w| {
                if let Some((_, po)) = w.current_photo_object() {
                    w.request_remove_target_copy(po.asset_id() as usize);
                }
            },
        );
        remove_target_btn.add_css_class("destructive-action");
        remove_target_btn.set_visible(false);
        vbox.append(&remove_target_btn);

        let retry_btn = self.make_popover_btn(&popover, "Riprova copie fallite", true, |w| {
            w.retry_failed_target_copies()
        });
        retry_btn.set_visible(false);
        vbox.append(&retry_btn);

        vbox.append(
            &self.make_popover_btn(&popover, "Copia corrente (Shift+C)", true, |w| {
                w.transfer_current_to_selected(false)
            }),
        );
        vbox.append(
            &self.make_popover_btn(&popover, "Sposta corrente (Shift+M)", true, |w| {
                w.transfer_current_to_selected(true)
            }),
        );

        vbox.append(&gtk::Separator::new(gtk::Orientation::Horizontal));

        vbox.append(&self.make_popover_btn(
            &popover,
            "Copia tutte le Picked in Selezionate/",
            true,
            |w| w.batch_selected(true, false),
        ));
        vbox.append(&self.make_popover_btn(
            &popover,
            "Sposta tutte le Picked in Selezionate/",
            true,
            |w| w.batch_selected(true, true),
        ));
        vbox.append(&self.make_popover_btn(
            &popover,
            "Copia foto con ≥ 3 stelle in Selezionate/",
            true,
            |w| w.batch_selected(false, false),
        ));

        popover.set_child(Some(&vbox));
        let menu_btn = gtk::MenuButton::builder()
            .icon_name("edit-copy-symbolic")
            .popover(&popover)
            .tooltip_text("Azioni Target / Selezionate")
            .build();
        (
            menu_btn,
            dest_lbl,
            reset_btn,
            include_jpg_btn,
            auto_advance_btn,
            remove_target_btn,
            retry_btn,
        )
    }

    fn target_display_name(&self) -> (String, bool) {
        let st = self.imp().state.borrow();
        match st.selected_target_dir.as_ref() {
            None => ("Scegli Target…".to_string(), false),
            Some(p) if p.as_os_str().is_empty() => ("Scegli Target…".to_string(), false),
            Some(p) if is_local_selected_sentinel(Some(p)) => {
                ("Selezionate (cartella corrente)".to_string(), true)
            }
            Some(p) => {
                let name = p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| p.display().to_string());
                (name, true)
            }
        }
    }

    fn refresh_batch_dest_ui(&self) {
        let (display, has_target) = self.target_display_name();
        let current_backed_up = self
            .current_photo_object()
            .is_some_and(|(_, po)| po.target_status().is_backed_up());
        let (failed_count, include_jpg, auto_advance) = {
            let st = self.imp().state.borrow();
            let mut failed = 0usize;
            for i in 0..st.store.n_items() {
                if let Some(po) = st
                    .store
                    .item(i)
                    .and_then(|o| o.downcast::<PhotoObject>().ok())
                {
                    if po.target_status().state == TargetSyncState::Error {
                        failed += 1;
                    }
                }
            }
            (failed, st.copy_include_jpg, st.auto_advance_on_pick)
        };

        let st = self.imp().state.borrow();
        if let Some(lbl) = &st.batch_dest_label {
            lbl.set_text(&format!("Cartella Target: {display}"));
        }
        if let Some(btn) = &st.batch_reset_btn {
            btn.set_visible(has_target);
        }
        if let Some(btn) = &st.batch_include_jpg_btn {
            let mark = if include_jpg { "✓" } else { " " };
            btn.set_label(&format!("[{mark}] Copia anche JPG abbinato"));
        }
        if let Some(btn) = &st.batch_auto_advance_btn {
            let mark = if auto_advance { "✓" } else { " " };
            btn.set_label(&format!("[{mark}] Auto-Advance dopo Pick (Shift+A)"));
        }
        if let Some(btn) = &st.batch_remove_target_btn {
            btn.set_visible(current_backed_up);
        }
        if let Some(btn) = &st.batch_retry_btn {
            btn.set_visible(failed_count > 0);
            btn.set_label(&format!("Riprova copie fallite ({failed_count})"));
        }
        if let (Some(qbtn), Some(qlbl)) = (&st.quick_target_btn, &st.quick_target_label) {
            qbtn.remove_css_class("iris-quick-target-ready");
            qbtn.remove_css_class("iris-quick-target-prompt");
            if has_target {
                qbtn.add_css_class("iris-quick-target-ready");
                qlbl.set_text(&format!("Target: {display}"));
            } else {
                qbtn.add_css_class("iris-quick-target-prompt");
                qlbl.set_text("Target…");
            }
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
        let (old_timer, pos, total, total_all, cache, decode_tx, filmstrip, grid_view) = {
            let mut st = self.imp().state.borrow_mut();
            st.extended_meta_epoch.fetch_add(1, Ordering::AcqRel);
            let old_timer = st.spinner_timer.take();
            let pos = st.selection.selected();
            let total = st.filter_model.n_items();
            let total_all = st.store.n_items();
            (
                old_timer,
                pos,
                total,
                total_all,
                Arc::clone(&st.cache),
                st.decode_tx.clone(),
                st.filmstrip.clone(),
                st.grid_view.clone(),
            )
        };
        if let Some(id) = old_timer {
            id.remove();
        }

        if pos == gtk::INVALID_LIST_POSITION || total == 0 {
            self.hide_spinner();
            // Extract widget handles BEFORE releasing borrow_mut: `canvas.clear()`
            // synchronously fires `on_zoom_changed`, which borrows `self.imp().state`.
            let (
                title_lbl,
                counter_lbl,
                kind_badge,
                prev_btn,
                next_btn,
                zoom_pill,
                canvas,
                panel,
                pill_box,
            ) = {
                let mut st = self.imp().state.borrow_mut();
                st.active_decode_asset_id = None;
                (
                    st.title_label.clone(),
                    st.counter_label.clone(),
                    st.kind_badge.clone(),
                    st.prev_btn.clone(),
                    st.next_btn.clone(),
                    st.zoom_pill.clone(),
                    st.canvas.clone(),
                    st.exif_panel.clone(),
                    st.pill_box.clone(),
                )
            };
            if let Some(lbl) = title_lbl {
                lbl.set_text(if total_all == 0 {
                    "Iris"
                } else {
                    "Nessuna foto per il filtro"
                });
            }
            if let Some(cnt) = counter_lbl {
                cnt.set_text(&format!("0 / {total_all}"));
            }
            if let Some(badge) = kind_badge {
                badge.set_visible(false);
            }
            if let Some(prev) = prev_btn {
                prev.set_visible(false);
            }
            if let Some(next) = next_btn {
                next.set_visible(false);
            }
            if let Some(zp) = zoom_pill {
                zp.set_visible(false);
            }
            if let Some(canvas) = canvas {
                canvas.clear();
            }
            if let Some(panel) = panel {
                panel.clear();
            }
            if let Some(pb) = pill_box {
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
        self.refresh_batch_dest_ui();

        if let Some(decoded) = cache.peek_full(asset.id) {
            self.imp().state.borrow_mut().active_decode_asset_id = None;
            self.hide_spinner();
            self.apply_decoded(&asset, &decoded);
            self.maybe_enrich_extended_metadata(&asset, &decoded);
            self.prefetch_neighbors(pos, total);
            return;
        }

        let (extended_enabled, canvas_opt) = {
            let mut st = self.imp().state.borrow_mut();
            if st.active_decode_asset_id == Some(asset.id) {
                return;
            }
            st.active_decode_asset_id = Some(asset.id);
            (st.cache.extended_metadata_enabled(), st.canvas.clone())
        };

        // Stage 1 (RAM Thumbnail): display immediately in ZoomMode::Fit with zero flicker/spinner.
        let ram_thumb = cache.peek_or_scale_thumbnail(asset.id, SHARED_THUMB_DECODE_EDGE);
        if let Some(ref thumb) = ram_thumb {
            self.hide_spinner();
            if let Some(canvas) = canvas_opt {
                canvas.set_placeholder_image(thumb);
            }
        }

        let epoch = cache.advance_epoch();
        if ram_thumb.is_none() {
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
        }

        let has_ram_thumb = ram_thumb.is_some();
        let asset_id = asset.id;
        let cache_for_bg = Arc::clone(&cache);
        rayon::spawn(move || {
            if cache_for_bg.current_epoch() != epoch {
                return;
            }

            // Stage 1 (DiskThumbnailCache): emit placeholder immediately (2-10 ms) if cached on disk.
            if !has_ram_thumb {
                if let Some(disk_thumb) =
                    cache_for_bg.get_disk_thumbnail(&asset, SHARED_THUMB_DECODE_EDGE)
                {
                    if cache_for_bg.current_epoch() == epoch {
                        let _ = decode_tx.send_blocking(DecodeMsg {
                            asset_id,
                            epoch,
                            is_placeholder: true,
                            result: Ok(disk_thumb),
                        });
                    }
                }
            }

            let cached_index = cache_for_bg.get_raw_index(asset_id);
            let res = decode_full_preview_with_index(
                &asset,
                extended_enabled,
                cached_index.as_ref(),
                &|| cache_for_bg.current_epoch() != epoch,
            )
            .map(|(img, new_idx)| {
                if let Some(idx) = new_idx {
                    cache_for_bg.insert_raw_index(asset_id, idx);
                }
                Arc::new(img)
            });

            let full_for_thumb = res.as_ref().ok().map(Arc::clone);
            if let Some(ref img) = full_for_thumb {
                if cache_for_bg.current_epoch() == epoch {
                    cache_for_bg.insert_full(asset_id, Arc::clone(img));
                }
            }
            let _ = decode_tx.send_blocking(DecodeMsg {
                asset_id,
                epoch,
                is_placeholder: false,
                result: res,
            });

            // Warm thumbnail cache asynchronously if not yet populated.
            if !has_ram_thumb {
                if let Some(ref full_img) = full_for_thumb {
                    if cache_for_bg.current_epoch() == epoch
                        && cache_for_bg
                            .peek_thumbnail(asset_id, SHARED_THUMB_DECODE_EDGE)
                            .is_none()
                    {
                        if let Ok(thumb) =
                            scale_thumbnail_from_decoded(full_img, SHARED_THUMB_DECODE_EDGE)
                        {
                            let arc_thumb = Arc::new(thumb);
                            if cache_for_bg.current_epoch() == epoch {
                                cache_for_bg.insert_thumbnail(
                                    asset_id,
                                    SHARED_THUMB_DECODE_EDGE,
                                    Arc::clone(&arc_thumb),
                                );
                                cache_for_bg.save_disk_thumbnail_async(&asset, &arc_thumb, epoch);
                            }
                        }
                    }
                }
            }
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

        if msg.is_placeholder {
            self.hide_spinner();
            if let Ok(thumb) = msg.result {
                let canvas_opt = {
                    let st = self.imp().state.borrow();
                    if st.active_decode_asset_id == Some(asset.id) {
                        st.canvas.clone()
                    } else {
                        None
                    }
                };
                if let Some(canvas) = canvas_opt {
                    canvas.set_placeholder_image(&thumb);
                }
            }
            return;
        }

        self.imp().state.borrow_mut().active_decode_asset_id = None;
        self.hide_spinner();

        match msg.result {
            Ok(decoded) => {
                self.apply_decoded(&asset, &decoded);
                self.maybe_enrich_extended_metadata(&asset, &decoded);
                self.prefetch_neighbors(pos, total);
            }
            Err(IrisError::Cancelled) => {}
            Err(e) => {
                self.show_toast(&format!("Errore decodifica {}: {e}", asset.stem));
            }
        }
    }

    fn clear_all_caches_in_background(&self) {
        let (cache, thumb_pool) = {
            let mut st = self.imp().state.borrow_mut();
            st.active_decode_asset_id = None;
            st.extended_meta_epoch.fetch_add(1, Ordering::AcqRel);
            st.thumb_pool.advance_folder_epoch();
            (Arc::clone(&st.cache), Arc::clone(&st.thumb_pool))
        };
        let _ = thumb_pool;

        let (tx, rx) = async_channel::bounded::<IrisResult<ClearCacheStats>>(1);
        std::thread::spawn(move || {
            let res = cache.clear_all_caches();
            let _ = tx.send_blocking(res);
        });

        let win_weak = self.downgrade();
        glib::spawn_future_local(async move {
            let Some(win) = win_weak.upgrade() else {
                return;
            };
            match rx.recv().await {
                Ok(Ok(stats)) => {
                    let (grid_view, filmstrip, has_selection) = {
                        let st = win.imp().state.borrow();
                        let has_sel = st.selection.selected() != gtk::INVALID_LIST_POSITION
                            && st.filter_model.n_items() > 0;
                        (st.grid_view.clone(), st.filmstrip.clone(), has_sel)
                    };
                    if let Some(gv) = grid_view {
                        gv.reload_visible_thumbnails();
                    }
                    if let Some(fs) = filmstrip {
                        fs.reload_visible_thumbnails();
                    }
                    if has_selection {
                        win.display_selected_asset();
                    }

                    let msg = if stats.deleted_files == 0 && stats.freed_bytes == 0 {
                        "Cache già vuota".to_string()
                    } else if stats.freed_bytes >= 1024 * 1024 {
                        format!(
                            "Cache svuotata ({:.1} MB liberati)",
                            stats.freed_bytes as f64 / (1024.0 * 1024.0)
                        )
                    } else if stats.freed_bytes >= 1024 {
                        format!(
                            "Cache svuotata ({:.1} KB liberati)",
                            stats.freed_bytes as f64 / 1024.0
                        )
                    } else {
                        format!("Cache svuotata ({} B liberati)", stats.freed_bytes)
                    };
                    win.show_toast(&msg);
                }
                Ok(Err(e)) => {
                    win.show_toast(&format!("Errore pulizia cache: {e}"));
                }
                Err(_) => {}
            }
        });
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
            pb.set_visible(st.pill_enabled && !st.quick_cull_mode);
        }
    }

    fn maybe_enrich_extended_metadata(&self, asset: &PhotoAsset, decoded: &Arc<DecodedImage>) {
        if decoded.is_extended_metadata_ready {
            return;
        }
        let (should_enrich, cache, extended_tx, meta_epoch, meta_epoch_ref) = {
            let st = self.imp().state.borrow();
            let exif_open = st.split_view.as_ref().is_some_and(|s| s.shows_sidebar());
            (
                exif_open && !st.quick_cull_mode,
                Arc::clone(&st.cache),
                st.extended_tx.clone(),
                st.extended_meta_epoch.load(Ordering::Acquire),
                Arc::clone(&st.extended_meta_epoch),
            )
        };
        if !should_enrich {
            return;
        }
        let asset_bg = asset.clone();
        let decoded_bg = Arc::clone(decoded);
        rayon::spawn(move || {
            if meta_epoch_ref.load(Ordering::Acquire) != meta_epoch {
                return;
            }
            let enriched = Arc::new(populate_histogram_and_extended_exif(&asset_bg, &decoded_bg));
            if meta_epoch_ref.load(Ordering::Acquire) != meta_epoch {
                return;
            }
            cache.insert_full(asset_bg.id, Arc::clone(&enriched));
            let _ = extended_tx.send_blocking(ExtendedMetaMsg {
                asset_id: asset_bg.id,
                epoch: meta_epoch,
                enriched,
            });
        });
    }

    fn on_extended_metadata_ready(&self, msg: ExtendedMetaMsg) {
        let Some((_, photo_obj)) = self.current_photo_object() else {
            return;
        };
        let Some(asset) = photo_obj.asset() else {
            return;
        };
        let current_meta_epoch = self
            .imp()
            .state
            .borrow()
            .extended_meta_epoch
            .load(Ordering::Acquire);
        if msg.epoch != current_meta_epoch || msg.asset_id != asset.id {
            return;
        }
        let st = self.imp().state.borrow();
        if let Some(panel) = &st.exif_panel {
            panel.update(&asset, &msg.enriched);
        }
        if let Some(pill) = &st.exif_pill {
            pill.set_text(&format_exif_pill(&msg.enriched.exif));
        }
    }

    fn on_exif_visibility_changed(&self) {
        let (exif_open, quick_cull, cache) = {
            let st = self.imp().state.borrow();
            let exif_open = st.split_view.as_ref().is_some_and(|s| s.shows_sidebar());
            (exif_open, st.quick_cull_mode, Arc::clone(&st.cache))
        };
        let enabled = exif_open && !quick_cull;
        cache.set_extended_metadata_enabled(enabled);
        if enabled {
            if let Some((_, po)) = self.current_photo_object() {
                if let Some(asset) = po.asset() {
                    if let Some(decoded) = cache.peek_full(asset.id) {
                        if !decoded.is_extended_metadata_ready {
                            self.maybe_enrich_extended_metadata(&asset, &decoded);
                        } else {
                            let st = self.imp().state.borrow();
                            if let Some(panel) = &st.exif_panel {
                                panel.update(&asset, &decoded);
                            }
                            if let Some(pill) = &st.exif_pill {
                                pill.set_text(&format_exif_pill(&decoded.exif));
                            }
                        }
                    }
                }
            }
        }
    }

    fn update_pill_culling(&self, po: &PhotoObject) {
        let status = po.target_status();
        let pick = PickFlag::from_u8(po.pick_flag());
        let st = self.imp().state.borrow();
        if let (Some(btn), Some(badge)) = (&st.pill_pick_btn, &st.pill_pick_badge) {
            btn.remove_css_class("iris-pick-dot-picked");
            btn.remove_css_class("iris-pick-dot-rejected");
            match pick {
                PickFlag::Picked => {
                    let label = if status.is_backed_up() {
                        "PICK ✓"
                    } else if status.is_pending() {
                        "PICK ⋯"
                    } else if status.state == TargetSyncState::Error {
                        "PICK !"
                    } else {
                        "PICK"
                    };
                    btn.add_css_class("iris-pick-dot-picked");
                    badge.set_text(label);
                    btn.set_tooltip_text(Some("Rimuovi flag Pick (P)"));
                    btn.set_visible(true);
                }
                PickFlag::Rejected => {
                    btn.add_css_class("iris-pick-dot-rejected");
                    badge.set_text("SCARTATA");
                    btn.set_tooltip_text(Some("Rimuovi flag Scartata (X)"));
                    btn.set_visible(true);
                }
                PickFlag::None => {
                    if status.is_backed_up() {
                        btn.add_css_class("iris-pick-dot-picked");
                        badge.set_text("TARGET ✓");
                        btn.set_tooltip_text(Some("Rimuovi copia da Target (Shift+Canc)"));
                        btn.set_visible(true);
                    } else {
                        btn.set_visible(false);
                    }
                }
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

    fn on_pill_badge_clicked(&self) {
        let Some((_, po)) = self.current_photo_object() else {
            return;
        };
        match PickFlag::from_u8(po.pick_flag()) {
            PickFlag::Picked => self.toggle_pick(PickFlag::Picked),
            PickFlag::Rejected => self.toggle_pick(PickFlag::Rejected),
            PickFlag::None => {
                if po.target_status().is_backed_up() {
                    self.request_remove_target_copy(po.asset_id() as usize);
                }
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
            zp.set_visible(!self.is_grid_mode() && !st.quick_cull_mode);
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
        let (stack, thumb_scale, grid_btn, zoom_pill, grid_view, canvas, quick_cull) = {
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
                st.quick_cull_mode,
            )
        };
        if let Some(s) = stack {
            s.set_visible_child_name(if grid { "grid" } else { "single" });
        }
        if let Some(sc) = thumb_scale {
            sc.set_visible(grid);
        }
        if let Some(zp) = zoom_pill {
            zp.set_visible(!grid && !quick_cull);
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

    fn apply_culling_change(
        &self,
        mutator: impl FnOnce(CullingMetadata) -> CullingMetadata,
        record_undo: bool,
    ) -> Option<(PhotoAsset, CullingMetadata, CullingMetadata)> {
        let (_, po) = self.current_photo_object()?;
        let asset = po.asset()?;
        self.apply_culling_to_object(&po, &asset, mutator, record_undo)
    }

    fn apply_culling_to_object(
        &self,
        po: &PhotoObject,
        asset: &PhotoAsset,
        mutator: impl FnOnce(CullingMetadata) -> CullingMetadata,
        record_undo: bool,
    ) -> Option<(PhotoAsset, CullingMetadata, CullingMetadata)> {
        let previous = po.culling();
        let next = mutator(previous);
        if next == previous {
            return None;
        }

        let (filter, target_dir, io_queue_tx) = {
            let mut st = self.imp().state.borrow_mut();
            st.user_modified_asset_ids.insert(asset.id);
            if record_undo {
                st.undo.push(UndoAction::MetadataChange {
                    asset_id: asset.id,
                    previous,
                });
            }
            st.filter_counts
                .update_for_asset_change(Some(previous), Some(next));
            let target_dir = resolve_configured_target_dir(
                st.folder.as_deref(),
                st.selected_target_dir.as_deref(),
            );
            (st.filter.clone(), target_dir, st.io_queue.is_some())
        };

        po.update_culling(next, None);
        self.refresh_filter_menu_counts();
        self.update_pill_culling(po);
        filter.changed(gtk::FilterChange::Different);

        let updated_asset = po.asset().unwrap_or_else(|| asset.clone());
        let status = po.target_status();
        let target_refs_for_sync = if status.is_backed_up() && !status.target_refs.is_empty() {
            Some(status.target_refs)
        } else {
            None
        };

        if io_queue_tx {
            let st = self.imp().state.borrow();
            if let Some(ref q) = st.io_queue {
                q.enqueue_xmp_write(asset.clone(), next, target_dir, target_refs_for_sync);
            }
        }

        Some((updated_asset, previous, next))
    }

    fn set_rating_toggle(&self, star: u8) {
        self.apply_culling_change(
            |mut m| {
                m.rating = if m.rating == star { 0 } else { star.min(5) };
                m
            },
            true,
        );
    }

    fn toggle_pick(&self, target: PickFlag) {
        let Some((_, po)) = self.current_photo_object() else {
            return;
        };
        let Some(asset) = po.asset() else {
            return;
        };

        let previous = po.culling();
        let next_pick = if target == PickFlag::None || previous.pick == target {
            PickFlag::None
        } else {
            target
        };

        if target == PickFlag::Picked && next_pick == PickFlag::Picked {
            let (target_dir_opt, auto_advance, is_single) = {
                let st = self.imp().state.borrow();
                (
                    resolve_configured_target_dir(
                        st.folder.as_deref(),
                        st.selected_target_dir.as_deref(),
                    ),
                    st.auto_advance_on_pick,
                    !self.is_grid_mode(),
                )
            };

            let target_status = po.target_status();
            let Some(dest_dir) = target_dir_opt else {
                self.apply_culling_to_object(
                    &po,
                    &asset,
                    |mut m| {
                        m.pick = PickFlag::Picked;
                        m
                    },
                    true,
                );
                {
                    let mut st = self.imp().state.borrow_mut();
                    st.pending_direct_copy_asset_id = Some(asset.id);
                    st.pending_direct_copy_auto_advance = auto_advance;
                }
                self.show_select_selected_folder_dialog();
                return;
            };

            if target_status.state != TargetSyncState::Copied && !target_status.is_pending() {
                if let Some((updated_asset, prev_meta, new_meta)) = self.apply_culling_to_object(
                    &po,
                    &asset,
                    |mut m| {
                        m.pick = PickFlag::Picked;
                        m
                    },
                    false,
                ) {
                    self.enqueue_direct_copy_to_target(
                        &po,
                        &updated_asset,
                        dest_dir,
                        prev_meta,
                        new_meta,
                        true,
                    );
                }
            } else {
                self.apply_culling_to_object(
                    &po,
                    &asset,
                    |mut m| {
                        m.pick = PickFlag::Picked;
                        m
                    },
                    true,
                );
            }

            if auto_advance && is_single {
                self.step_asset(1);
            }
            return;
        }

        if target == PickFlag::Picked
            && next_pick == PickFlag::None
            && po.target_status().is_pending()
        {
            self.cancel_pending_copy_for(&po, asset.id);
        }

        self.apply_culling_to_object(
            &po,
            &asset,
            |mut m| {
                m.pick = next_pick;
                m
            },
            true,
        );
    }

    fn clear_pick_flag(&self) {
        let Some((_, po)) = self.current_photo_object() else {
            return;
        };
        let Some(asset) = po.asset() else {
            return;
        };
        if po.culling().pick == PickFlag::None {
            return;
        }
        if po.target_status().is_pending() {
            self.cancel_pending_copy_for(&po, asset.id);
        }
        self.apply_culling_to_object(
            &po,
            &asset,
            |mut m| {
                m.pick = PickFlag::None;
                m
            },
            true,
        );
    }

    fn cancel_pending_copy_for(&self, po: &PhotoObject, asset_id: usize) {
        {
            let st = self.imp().state.borrow();
            if let Some(ref q) = st.io_queue {
                let _ = q.cancel_pending_or_running_copy(asset_id);
            }
        }
        po.set_target_status(TargetAssetStatus::default());
        self.update_pill_culling(po);
        self.refresh_batch_dest_ui();
    }

    fn enqueue_direct_copy_to_target(
        &self,
        po: &PhotoObject,
        asset: &PhotoAsset,
        dest_dir: PathBuf,
        previous_meta: CullingMetadata,
        updated_meta: CullingMetadata,
        record_combined_undo: bool,
    ) {
        po.set_target_status(TargetAssetStatus {
            state: TargetSyncState::Queued,
            target_refs: Vec::new(),
            error_message: None,
        });
        self.update_pill_culling(po);

        let include_jpg = self.imp().state.borrow().copy_include_jpg;
        let st = self.imp().state.borrow();
        if let Some(ref q) = st.io_queue {
            q.enqueue_copy(
                asset.clone(),
                include_jpg,
                previous_meta,
                updated_meta,
                record_combined_undo,
                dest_dir,
            );
        }
    }

    fn request_remove_target_copy(&self, asset_id: usize) {
        let Some(idx) = self.find_store_index(asset_id) else {
            return;
        };
        let po = {
            let st = self.imp().state.borrow();
            st.store
                .item(idx)
                .and_then(|o| o.downcast::<PhotoObject>().ok())
        };
        let Some(po) = po else {
            return;
        };
        let Some(asset) = po.asset() else {
            return;
        };
        let status = po.target_status();
        if !status.is_backed_up() || status.target_refs.is_empty() {
            self.show_toast("Nessuna copia verificata trovata in Target");
            return;
        }

        let refs = status.target_refs.clone();
        let file_bullets: String = refs
            .iter()
            .map(|r| format!("• {}", r.name))
            .collect::<Vec<_>>()
            .join("\n");
        let body = format!(
            "Verranno rimossi dalla cartella Target i seguenti file di {}:\n\n{}\n\nI file originali nella cartella sorgente resteranno intatti.",
            asset.stem, file_bullets
        );

        let dialog = adw::AlertDialog::builder()
            .heading("Rimuovere la copia da Target?")
            .body(&body)
            .build();
        dialog.add_response("cancel", "Annulla");
        dialog.add_response("remove", "Rimuovi copia");
        dialog.set_response_appearance("remove", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");

        let win_weak = self.downgrade();
        let stem = asset.stem.clone();
        dialog.connect_response(None, move |_, resp| {
            if resp == "remove" {
                if let Some(win) = win_weak.upgrade() {
                    win.confirm_remove_target_copy(asset_id, &stem, refs.clone());
                }
            }
        });
        dialog.present(Some(self));
    }

    fn confirm_remove_target_copy(&self, asset_id: usize, stem: &str, refs: Vec<TargetFileRef>) {
        if refs.is_empty() {
            return;
        }
        if let Some(idx) = self.find_store_index(asset_id) {
            let po = self
                .imp()
                .state
                .borrow()
                .store
                .item(idx)
                .and_then(|o| o.downcast::<PhotoObject>().ok());
            if let Some(po) = po {
                po.set_target_status(TargetAssetStatus::default());
                if self
                    .current_photo_object()
                    .is_some_and(|(_, cur)| cur.asset_id() as usize == asset_id)
                {
                    self.update_pill_culling(&po);
                }
            }
        }

        {
            let mut st = self.imp().state.borrow_mut();
            st.undo.push(UndoAction::RemovedFromTarget {
                asset_id,
                stem: stem.to_string(),
                removed_refs: refs.clone(),
            });
            if let Some(ref q) = st.io_queue {
                q.enqueue_remove_from_target(refs);
            }
        }

        self.refresh_batch_dest_ui();
        self.show_undo_toast(&format!("Rimossa copia da Target ({stem})"));
    }

    fn retry_failed_target_copies(&self) {
        let (dest_dir_opt, failed_assets) = {
            let st = self.imp().state.borrow();
            let dest = resolve_configured_target_dir(
                st.folder.as_deref(),
                st.selected_target_dir.as_deref(),
            );
            let mut list = Vec::new();
            for i in 0..st.store.n_items() {
                if let Some(po) = st
                    .store
                    .item(i)
                    .and_then(|o| o.downcast::<PhotoObject>().ok())
                {
                    if po.target_status().state == TargetSyncState::Error {
                        if let Some(asset) = po.asset() {
                            list.push((po, asset));
                        }
                    }
                }
            }
            (dest, list)
        };

        let Some(dest_dir) = dest_dir_opt else {
            self.show_select_selected_folder_dialog();
            return;
        };
        if failed_assets.is_empty() {
            return;
        }

        for (po, asset) in failed_assets {
            let meta = po.culling();
            self.enqueue_direct_copy_to_target(&po, &asset, dest_dir.clone(), meta, meta, false);
        }
        self.refresh_batch_dest_ui();
    }

    fn refresh_target_backup_statuses(&self) {
        let (dest_dir_opt, assets, scan_epoch, store) = {
            let mut st = self.imp().state.borrow_mut();
            st.target_scan_epoch = st.target_scan_epoch.wrapping_add(1);
            let dest = resolve_configured_target_dir(
                st.folder.as_deref(),
                st.selected_target_dir.as_deref(),
            );
            let mut assets = Vec::new();
            for i in 0..st.store.n_items() {
                if let Some(po) = st
                    .store
                    .item(i)
                    .and_then(|o| o.downcast::<PhotoObject>().ok())
                {
                    if let Some(a) = po.asset() {
                        assets.push(a);
                    }
                }
            }
            (dest, assets, st.target_scan_epoch, st.store.clone())
        };

        if assets.is_empty() || dest_dir_opt.is_none() {
            for i in 0..store.n_items() {
                if let Some(po) = store.item(i).and_then(|o| o.downcast::<PhotoObject>().ok()) {
                    if !po.target_status().is_pending() {
                        po.set_target_status(TargetAssetStatus::default());
                    }
                }
            }
            if let Some((_, cur)) = self.current_photo_object() {
                self.update_pill_culling(&cur);
            }
            self.refresh_batch_dest_ui();
            return;
        }

        let Some(dest_dir) = dest_dir_opt else {
            return;
        };

        let (tx, rx) =
            async_channel::bounded::<std::collections::HashMap<usize, TargetAssetStatus>>(1);
        std::thread::spawn(move || {
            let entries = list_target_entries(&dest_dir);
            let matched = match_assets_against_target(&assets, &entries);
            let _ = tx.send_blocking(matched);
        });

        let win_weak = self.downgrade();
        glib::spawn_future_local(async move {
            let Some(win) = win_weak.upgrade() else {
                return;
            };
            let Ok(matched) = rx.recv().await else {
                return;
            };
            let (current_epoch, store) = {
                let st = win.imp().state.borrow();
                (st.target_scan_epoch, st.store.clone())
            };
            if current_epoch != scan_epoch {
                return;
            }
            for i in 0..store.n_items() {
                if let Some(po) = store.item(i).and_then(|o| o.downcast::<PhotoObject>().ok()) {
                    if po.target_status().is_pending() {
                        continue;
                    }
                    let id = po.asset_id() as usize;
                    if let Some(status) = matched.get(&id) {
                        po.set_target_status(status.clone());
                    } else {
                        po.set_target_status(TargetAssetStatus::default());
                    }
                }
            }
            if let Some((_, cur)) = win.current_photo_object() {
                win.update_pill_culling(&cur);
            }
            win.refresh_batch_dest_ui();
        });
    }

    fn on_sync_queue_event(&self, event: SyncQueueEvent) {
        match event {
            SyncQueueEvent::PendingCopyCountChanged(count) => {
                let (pill, spin, lbl) = {
                    let mut st = self.imp().state.borrow_mut();
                    st.target_queue_pending_count = count;
                    (
                        st.queue_pill.clone(),
                        st.queue_spinner.clone(),
                        st.queue_label.clone(),
                    )
                };
                if let (Some(p), Some(s), Some(l)) = (pill, spin, lbl) {
                    if count > 0 {
                        l.set_text(&format!("Coda: {count}"));
                        p.set_visible(true);
                        s.start();
                    } else {
                        s.stop();
                        p.set_visible(false);
                    }
                }
            }
            SyncQueueEvent::SourceXmpWritten { asset_id, xmp_path } => {
                if let Some(idx) = self.find_store_index(asset_id) {
                    let po = self
                        .imp()
                        .state
                        .borrow()
                        .store
                        .item(idx)
                        .and_then(|o| o.downcast::<PhotoObject>().ok());
                    if let Some(po) = po {
                        let meta = po.culling();
                        po.update_culling(meta, Some(xmp_path));
                    }
                }
            }
            SyncQueueEvent::SourceXmpFailed { error, .. } => {
                self.show_toast(&format!("Errore scrittura .xmp: {error}"));
            }
            SyncQueueEvent::TargetXmpSynced { asset_id, xmp_ref } => {
                if let Some(idx) = self.find_store_index(asset_id) {
                    let po = self
                        .imp()
                        .state
                        .borrow()
                        .store
                        .item(idx)
                        .and_then(|o| o.downcast::<PhotoObject>().ok());
                    if let Some(po) = po {
                        let mut status = po.target_status();
                        if status.is_backed_up() {
                            status
                                .target_refs
                                .retain(|r| !r.name.to_ascii_lowercase().ends_with(".xmp"));
                            status.target_refs.push(xmp_ref);
                            po.set_target_status(status);
                        }
                    }
                }
            }
            SyncQueueEvent::CopyStarted { asset_id } => {
                if let Some(idx) = self.find_store_index(asset_id) {
                    let po = self
                        .imp()
                        .state
                        .borrow()
                        .store
                        .item(idx)
                        .and_then(|o| o.downcast::<PhotoObject>().ok());
                    if let Some(po) = po {
                        po.set_target_status(TargetAssetStatus {
                            state: TargetSyncState::Copying,
                            target_refs: Vec::new(),
                            error_message: None,
                        });
                        if self
                            .current_photo_object()
                            .is_some_and(|(_, cur)| cur.asset_id() as usize == asset_id)
                        {
                            self.update_pill_culling(&po);
                        }
                    }
                }
            }
            SyncQueueEvent::CopySucceeded {
                asset_id,
                stem,
                previous_meta,
                updated_meta,
                record_combined_undo,
                target_refs,
            } => {
                if let Some(idx) = self.find_store_index(asset_id) {
                    let po = self
                        .imp()
                        .state
                        .borrow()
                        .store
                        .item(idx)
                        .and_then(|o| o.downcast::<PhotoObject>().ok());
                    if let Some(po) = po {
                        po.set_target_status(TargetAssetStatus {
                            state: TargetSyncState::Copied,
                            target_refs: target_refs.clone(),
                            error_message: None,
                        });
                        if self
                            .current_photo_object()
                            .is_some_and(|(_, cur)| cur.asset_id() as usize == asset_id)
                        {
                            self.update_pill_culling(&po);
                        }
                    }
                }

                {
                    let mut st = self.imp().state.borrow_mut();
                    if record_combined_undo {
                        st.undo.push(UndoAction::DirectPickAndCopy {
                            asset_id,
                            stem,
                            previous: previous_meta,
                            updated: updated_meta,
                            copied_refs: target_refs,
                        });
                    } else {
                        let created_paths = target_refs.into_iter().map(|r| r.path).collect();
                        st.undo.push(UndoAction::CopiedToSelected {
                            asset_ids: vec![asset_id],
                            created_paths,
                        });
                    }
                }
                self.refresh_batch_dest_ui();
            }
            SyncQueueEvent::CopyFailed {
                asset_id,
                stem,
                error,
            } => {
                if let Some(idx) = self.find_store_index(asset_id) {
                    let po = self
                        .imp()
                        .state
                        .borrow()
                        .store
                        .item(idx)
                        .and_then(|o| o.downcast::<PhotoObject>().ok());
                    if let Some(po) = po {
                        po.set_target_status(TargetAssetStatus {
                            state: TargetSyncState::Error,
                            target_refs: Vec::new(),
                            error_message: Some(error.clone()),
                        });
                        if self
                            .current_photo_object()
                            .is_some_and(|(_, cur)| cur.asset_id() as usize == asset_id)
                        {
                            self.update_pill_culling(&po);
                        }
                    }
                }
                self.refresh_batch_dest_ui();
                self.show_retry_toast(&format!("Errore copia {stem}: {error}"));
            }
            SyncQueueEvent::RemoveTargetFinished { result } => {
                if let Err(e) = result {
                    self.show_toast(&format!("Impossibile rimuovere copia da Target: {e}"));
                }
            }
            SyncQueueEvent::TrashFinished {
                index,
                asset,
                result,
            } => match result {
                Ok(rec) => {
                    self.imp()
                        .state
                        .borrow_mut()
                        .undo
                        .push(UndoAction::Trashed {
                            index,
                            asset: asset.clone(),
                            trashed_paths: rec.trashed_paths,
                        });
                    self.show_undo_toast(&format!("{} spostato nel Cestino", asset.stem));
                }
                Err(e) => {
                    let (store, filter) = {
                        let mut st = self.imp().state.borrow_mut();
                        st.filter_counts
                            .update_for_asset_change(None, Some(asset.culling));
                        (st.store.clone(), st.filter.clone())
                    };
                    let pos = (index as u32).min(store.n_items());
                    store.insert(pos, &PhotoObject::from_asset(&asset));
                    self.refresh_filter_menu_counts();
                    filter.changed(gtk::FilterChange::Different);
                    self.display_selected_asset();
                    self.show_toast(&format!("Cestinamento fallito: {e}"));
                }
            },
            SyncQueueEvent::UndoFileOpFinished { action, result } => match action {
                UndoAction::DirectPickAndCopy { stem, .. } => match result {
                    Ok(()) => {
                        self.refresh_batch_dest_ui();
                        self.show_toast(&format!("Annullata selezione e copia Target: {stem}"));
                    }
                    Err(e) => self.show_toast(&format!("Errore annullamento copia Target: {e}")),
                },
                UndoAction::Trashed { index, asset, .. } => match result {
                    Ok(()) => {
                        let (store, filter) = {
                            let mut st = self.imp().state.borrow_mut();
                            st.filter_counts
                                .update_for_asset_change(None, Some(asset.culling));
                            (st.store.clone(), st.filter.clone())
                        };
                        let pos = (index as u32).min(store.n_items());
                        store.insert(pos, &PhotoObject::from_asset(&asset));
                        self.refresh_filter_menu_counts();
                        filter.changed(gtk::FilterChange::Different);
                        self.display_selected_asset();
                        self.refresh_target_backup_statuses();
                        self.show_toast(&format!("{} ripristinato dal Cestino.", asset.stem));
                    }
                    Err(e) => self.show_toast(&format!("Ripristino fallito: {e}")),
                },
                UndoAction::CopiedToSelected { asset_ids, .. } => match result {
                    Ok(()) => {
                        for id in asset_ids {
                            if let Some(idx) = self.find_store_index(id) {
                                let po = self
                                    .imp()
                                    .state
                                    .borrow()
                                    .store
                                    .item(idx)
                                    .and_then(|o| o.downcast::<PhotoObject>().ok());
                                if let Some(po) = po {
                                    po.set_target_status(TargetAssetStatus::default());
                                }
                            }
                        }
                        if let Some((_, cur)) = self.current_photo_object() {
                            self.update_pill_culling(&cur);
                        }
                        self.refresh_batch_dest_ui();
                        self.show_toast("Copia in Selezionate/ annullata.");
                    }
                    Err(e) => self.show_toast(&format!("Undo fallito: {e}")),
                },
                UndoAction::MovedToSelected { entries, .. } => match result {
                    Ok(()) => {
                        let (store, filter) = {
                            let mut st = self.imp().state.borrow_mut();
                            for (_, asset) in &entries {
                                st.filter_counts
                                    .update_for_asset_change(None, Some(asset.culling));
                            }
                            (st.store.clone(), st.filter.clone())
                        };
                        for (idx, asset) in entries {
                            let pos = (idx as u32).min(store.n_items());
                            store.insert(pos, &PhotoObject::from_asset(&asset));
                        }
                        self.refresh_filter_menu_counts();
                        filter.changed(gtk::FilterChange::Different);
                        self.display_selected_asset();
                        self.show_toast("Spostamento in Selezionate/ annullato.");
                    }
                    Err(e) => self.show_toast(&format!("Undo fallito: {e}")),
                },
                UndoAction::MetadataChange { .. } | UndoAction::RemovedFromTarget { .. } => {}
            },
        }
    }

    fn trash_current_asset(&self) {
        let Some((pos, po)) = self.current_photo_object() else {
            return;
        };
        let Some(asset) = po.asset() else {
            return;
        };

        let Some(store_idx) = self.find_store_index(asset.id) else {
            return;
        };

        if po.target_status().is_pending() {
            po.set_target_status(TargetAssetStatus::default());
        }

        // Remove immediately from ListStore for instant UI response
        let (store, filter_model, selection) = {
            let mut st = self.imp().state.borrow_mut();
            st.filter_counts
                .update_for_asset_change(Some(po.culling()), None);
            if let Some(ref q) = st.io_queue {
                q.enqueue_trash(store_idx as usize, asset);
            }
            (
                st.store.clone(),
                st.filter_model.clone(),
                st.selection.clone(),
            )
        };
        store.remove(store_idx);
        self.refresh_filter_menu_counts();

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
                        {
                            let mut st = win.imp().state.borrow_mut();
                            for (_, asset) in &moved_entries {
                                st.filter_counts
                                    .update_for_asset_change(Some(asset.culling), None);
                            }
                            st.undo.push(UndoAction::MovedToSelected {
                                entries: moved_entries,
                                moved_pairs: report.file_pairs,
                            });
                        }
                        win.refresh_filter_menu_counts();
                        win.display_selected_asset();
                    } else if !move_files && !report.asset_target_refs.is_empty() {
                        let mut asset_ids = Vec::with_capacity(report.asset_target_refs.len());
                        for (id, refs) in report.asset_target_refs {
                            asset_ids.push(id);
                            if let Some(idx) = win.find_store_index(id) {
                                let po = win
                                    .imp()
                                    .state
                                    .borrow()
                                    .store
                                    .item(idx)
                                    .and_then(|o| o.downcast::<PhotoObject>().ok());
                                if let Some(po) = po {
                                    po.set_target_status(TargetAssetStatus {
                                        state: TargetSyncState::Copied,
                                        target_refs: refs,
                                        error_message: None,
                                    });
                                }
                            }
                        }
                        if let Some((_, cur)) = win.current_photo_object() {
                            win.update_pill_culling(&cur);
                        }
                        if !report.file_pairs.is_empty() {
                            let created_paths =
                                report.file_pairs.into_iter().map(|(_, dst)| dst).collect();
                            win.imp()
                                .state
                                .borrow_mut()
                                .undo
                                .push(UndoAction::CopiedToSelected {
                                    asset_ids,
                                    created_paths,
                                });
                        }
                        win.refresh_batch_dest_ui();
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
                    let store = self.imp().state.borrow().store.clone();
                    if let Some(po) = store
                        .item(idx)
                        .and_then(|o| o.downcast::<PhotoObject>().ok())
                    {
                        if let Some(asset) = po.asset() {
                            self.apply_culling_to_object(&po, &asset, |_| previous, false);
                            self.show_toast("Modifica metadati annullata.");
                        }
                    }
                }
            }
            UndoAction::DirectPickAndCopy {
                asset_id,
                stem,
                previous,
                copied_refs,
                ..
            } => {
                if let Some(idx) = self.find_store_index(asset_id) {
                    let po = self
                        .imp()
                        .state
                        .borrow()
                        .store
                        .item(idx)
                        .and_then(|o| o.downcast::<PhotoObject>().ok());
                    if let Some(po) = po {
                        if let Some(asset) = po.asset() {
                            self.apply_culling_to_object(&po, &asset, |_| previous, false);
                        }
                        self.cancel_pending_copy_for(&po, asset_id);
                    }
                }
                if !copied_refs.is_empty() {
                    let st = self.imp().state.borrow();
                    if let Some(ref q) = st.io_queue {
                        q.enqueue_undo_file_op(UndoAction::DirectPickAndCopy {
                            asset_id,
                            stem,
                            previous,
                            updated: previous,
                            copied_refs,
                        });
                    }
                } else {
                    self.show_toast(&format!("Annullata selezione Target: {stem}"));
                }
            }
            UndoAction::RemovedFromTarget { asset_id, stem, .. } => {
                let (dest_dir_opt, po_opt) = {
                    let st = self.imp().state.borrow();
                    let dest = resolve_configured_target_dir(
                        st.folder.as_deref(),
                        st.selected_target_dir.as_deref(),
                    );
                    let po = self
                        .find_store_index_in_store(&st.store, asset_id)
                        .and_then(|idx| {
                            st.store
                                .item(idx)
                                .and_then(|o| o.downcast::<PhotoObject>().ok())
                        });
                    (dest, po)
                };
                if let (Some(dest_dir), Some(po)) = (dest_dir_opt, po_opt) {
                    if let Some(asset) = po.asset() {
                        let meta = po.culling();
                        self.enqueue_direct_copy_to_target(
                            &po, &asset, dest_dir, meta, meta, false,
                        );
                        self.show_toast(&format!("Ripristino copia in Target: {stem}"));
                        return;
                    }
                }
                self.show_toast(
                    "Impossibile ripristinare la copia: sorgente o Target non disponibile",
                );
            }
            UndoAction::Trashed { .. }
            | UndoAction::CopiedToSelected { .. }
            | UndoAction::MovedToSelected { .. } => {
                let st = self.imp().state.borrow();
                if let Some(ref q) = st.io_queue {
                    q.enqueue_undo_file_op(action);
                }
            }
        }
    }

    fn find_store_index_in_store(&self, store: &gio::ListStore, asset_id: usize) -> Option<u32> {
        for i in 0..store.n_items() {
            if let Some(po) = store.item(i).and_then(|o| o.downcast::<PhotoObject>().ok()) {
                if po.asset_id() as usize == asset_id {
                    return Some(i);
                }
            }
        }
        None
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
        let (timer, sp, bx) = {
            let mut st = self.imp().state.borrow_mut();
            (
                st.spinner_timer.take(),
                st.spinner.clone(),
                st.spinner_box.clone(),
            )
        };
        if let Some(id) = timer {
            id.remove();
        }
        if let Some(sp) = sp {
            sp.stop();
        }
        if let Some(bx) = bx {
            bx.set_visible(false);
        }
    }

    fn set_pill_enabled(&self, enabled: bool) {
        let (pb, visible) = {
            let mut st = self.imp().state.borrow_mut();
            st.pill_enabled = enabled;
            let visible = enabled && !st.quick_cull_mode && st.filter_model.n_items() > 0;
            (st.pill_box.clone(), visible)
        };
        if let Some(pb) = pb {
            pb.set_visible(visible);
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
                    gdk::Key::A => {
                        win.toggle_auto_advance_on_pick();
                        return glib::Propagation::Stop;
                    }
                    gdk::Key::Delete | gdk::Key::KP_Delete => {
                        if let Some((_, po)) = win.current_photo_object() {
                            if po.target_status().is_backed_up() {
                                win.request_remove_target_copy(po.asset_id() as usize);
                            }
                        }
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
                    let btn_opt = win.imp().state.borrow().filmstrip_toggle_btn.clone();
                    if let Some(btn) = btn_opt {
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
                    win.clear_pick_flag();
                    glib::Propagation::Stop
                }
                gdk::Key::q | gdk::Key::Q => {
                    win.toggle_quick_cull_mode();
                    glib::Propagation::Stop
                }
                gdk::Key::_0 | gdk::Key::KP_0 => {
                    win.apply_culling_change(
                        |mut m| {
                            m.rating = 0;
                            m
                        },
                        true,
                    );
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
            .title("Seleziona cartella Target")
            .modal(true);

        let initial_dir = {
            let st = self.imp().state.borrow();
            st.selected_target_dir
                .as_ref()
                .filter(|p| !is_local_selected_sentinel(Some(p.as_path())) && p.is_dir())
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
                        win.on_target_folder_picked(path);
                    } else {
                        win.on_target_folder_pick_cancelled();
                    }
                }
                Err(err) => {
                    win.on_target_folder_pick_cancelled();
                    if !err.matches(gtk::DialogError::Dismissed) {
                        win.show_toast(&format!("Impossibile selezionare la cartella: {err}"));
                    }
                }
            }
        });
    }

    fn on_target_folder_picked(&self, path: PathBuf) {
        let (pending_id, should_advance, store, is_single) = {
            let mut st = self.imp().state.borrow_mut();
            st.selected_target_dir = Some(path.clone());
            let pid = st.pending_direct_copy_asset_id.take();
            let adv = st.pending_direct_copy_auto_advance;
            st.pending_direct_copy_auto_advance = false;
            (pid, adv, st.store.clone(), !self.is_grid_mode())
        };

        let mut cfg = AppConfig::load_or_default();
        cfg.selected_target_dir = Some(path.clone());
        if let Err(e) = cfg.save() {
            self.show_toast(&format!("Impossibile salvare la cartella Target: {e}"));
        }

        self.refresh_batch_dest_ui();
        self.refresh_target_backup_statuses();

        if let Some(asset_id) = pending_id {
            if let Some(idx) = self.find_store_index_in_store(&store, asset_id) {
                if let Some(po) = store
                    .item(idx)
                    .and_then(|o| o.downcast::<PhotoObject>().ok())
                {
                    if let Some(asset) = po.asset() {
                        let mut prev = asset.culling;
                        prev.pick = PickFlag::None;
                        self.enqueue_direct_copy_to_target(
                            &po,
                            &asset,
                            path,
                            prev,
                            asset.culling,
                            true,
                        );
                        if should_advance
                            && is_single
                            && self
                                .current_photo_object()
                                .is_some_and(|(_, cur)| cur.asset_id() as usize == asset_id)
                        {
                            self.step_asset(1);
                        }
                        return;
                    }
                }
            }
        }

        let (display, _) = self.target_display_name();
        self.show_toast(&format!("Cartella Target: {display}"));
    }

    fn on_target_folder_pick_cancelled(&self) {
        let had_pending = {
            let mut st = self.imp().state.borrow_mut();
            let was = st.pending_direct_copy_asset_id.take().is_some();
            st.pending_direct_copy_auto_advance = false;
            was
        };
        if had_pending {
            self.show_toast("Seleziona una cartella Target per copiare automaticamente la foto");
        }
    }

    fn use_local_selected_folder(&self) {
        let sentinel = PathBuf::from(LOCAL_SELEZIONATE_SENTINEL);
        self.imp().state.borrow_mut().selected_target_dir = Some(sentinel.clone());
        let mut cfg = AppConfig::load_or_default();
        cfg.selected_target_dir = Some(sentinel);
        if let Err(e) = cfg.save() {
            self.show_toast(&format!("Errore salvataggio configurazione: {e}"));
        } else {
            self.refresh_batch_dest_ui();
            self.refresh_target_backup_statuses();
            self.show_toast("Cartella Target: Selezionate (cartella corrente)");
        }
    }

    fn reset_selected_target_dir(&self) {
        {
            let mut st = self.imp().state.borrow_mut();
            st.selected_target_dir = None;
            st.pending_direct_copy_asset_id = None;
            st.pending_direct_copy_auto_advance = false;
        }
        let mut cfg = AppConfig::load_or_default();
        cfg.selected_target_dir = None;
        if let Err(e) = cfg.save() {
            self.show_toast(&format!("Errore salvataggio configurazione: {e}"));
        } else {
            self.refresh_batch_dest_ui();
            self.refresh_target_backup_statuses();
            self.show_toast("Cartella Target azzerata: verrà chiesta alla prossima selezione");
        }
    }

    fn toggle_copy_include_jpg(&self) {
        let next = {
            let mut st = self.imp().state.borrow_mut();
            st.copy_include_jpg = !st.copy_include_jpg;
            st.copy_include_jpg
        };
        let mut cfg = AppConfig::load_or_default();
        cfg.copy_include_jpg = next;
        let _ = cfg.save();
        self.refresh_batch_dest_ui();
        self.show_toast(if next {
            "Copia Target: RAW + JPG + XMP"
        } else {
            "Copia Target: solo RAW + XMP"
        });
    }

    fn toggle_auto_advance_on_pick(&self) {
        let next = {
            let mut st = self.imp().state.borrow_mut();
            st.auto_advance_on_pick = !st.auto_advance_on_pick;
            st.auto_advance_on_pick
        };
        let mut cfg = AppConfig::load_or_default();
        cfg.auto_advance_on_pick = next;
        let _ = cfg.save();
        self.apply_quick_cull_and_auto_ui();
        self.refresh_batch_dest_ui();
        self.show_toast(if next {
            "Auto-Advance attivo"
        } else {
            "Auto-Advance disattivato"
        });
    }

    fn toggle_quick_cull_mode(&self) {
        let next = {
            let mut st = self.imp().state.borrow_mut();
            st.quick_cull_mode = !st.quick_cull_mode;
            st.quick_cull_mode
        };
        if let Some(action) = self
            .lookup_action("quick-cull-mode")
            .and_then(|a| a.downcast::<gio::SimpleAction>().ok())
        {
            action.set_state(&next.to_variant());
        }
        let mut cfg = AppConfig::load_or_default();
        cfg.quick_cull_mode = next;
        let _ = cfg.save();
        self.apply_quick_cull_and_auto_ui();
        self.on_exif_visibility_changed();
        self.show_toast(if next {
            "Modalità Quick Cull attiva"
        } else {
            "Modalità Quick Cull disattivata"
        });
    }

    fn apply_quick_cull_and_auto_ui(&self) {
        let (
            quick,
            auto_adv,
            is_grid,
            has_items,
            pill_enabled,
            auto_btn,
            quick_exit_btn,
            quick_target_btn,
            zoom_pill,
            filmstrip_btn,
            filmstrip,
            sidebar_btn,
            split_view,
            pill_box,
            zoom_bar,
        ) = {
            let st = self.imp().state.borrow();
            (
                st.quick_cull_mode,
                st.auto_advance_on_pick,
                self.is_grid_mode(),
                st.filter_model.n_items() > 0,
                st.pill_enabled,
                st.auto_advance_btn.clone(),
                st.quick_exit_btn.clone(),
                st.quick_target_btn.clone(),
                st.zoom_pill.clone(),
                st.filmstrip_toggle_btn.clone(),
                st.filmstrip.clone(),
                st.sidebar_btn.clone(),
                st.split_view.clone(),
                st.pill_box.clone(),
                st.zoom_bar.clone(),
            )
        };

        if let Some(btn) = auto_btn {
            btn.remove_css_class("iris-quick-pill");
            btn.remove_css_class("iris-quick-pill-idle");
            if auto_adv {
                btn.add_css_class("iris-quick-pill");
            } else {
                btn.add_css_class("iris-quick-pill-idle");
            }
        }
        if let Some(btn) = quick_exit_btn {
            btn.set_visible(quick);
        }
        if let Some(btn) = quick_target_btn {
            btn.set_visible(quick);
        }
        if let Some(zp) = zoom_pill {
            zp.set_visible(!quick && !is_grid && has_items);
        }
        if let Some(btn) = filmstrip_btn {
            btn.set_visible(!quick);
            if let Some(fs) = filmstrip {
                fs.set_revealed(!quick && btn.is_active());
            }
        }
        if let Some(btn) = sidebar_btn {
            btn.set_visible(!quick);
            if let Some(sv) = split_view {
                sv.set_show_sidebar(!quick && btn.is_active());
            }
        }
        if let Some(pb) = pill_box {
            pb.set_visible(!quick && pill_enabled && has_items);
        }
        if let Some(zb) = zoom_bar {
            zb.widget().set_visible(!quick);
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
        self.show_action_toast(message, "Annulla", |win| win.perform_undo());
    }

    fn show_retry_toast(&self, message: &str) {
        self.show_action_toast(message, "Riprova", |win| win.retry_failed_target_copies());
    }

    fn show_action_toast(
        &self,
        message: &str,
        button_label: &str,
        on_click: impl Fn(&IrisWindow) + 'static,
    ) {
        if let Some(toasts) = self.imp().state.borrow().toast_overlay.as_ref() {
            let toast = adw::Toast::builder()
                .title(message)
                .button_label(button_label)
                .use_markup(false)
                .timeout(5)
                .build();
            let win_weak = self.downgrade();
            toast.connect_button_clicked(move |_| {
                if let Some(win) = win_weak.upgrade() {
                    on_click(&win);
                }
            });
            toasts.add_toast(toast);
        }
    }
}
