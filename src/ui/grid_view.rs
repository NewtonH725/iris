use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use gtk4 as gtk;
use gtk4::prelude::*;
use gtk4::{gdk, glib};

use crate::core::decoder::SHARED_THUMB_DECODE_EDGE;
use crate::core::thumb_pool::{ThumbResult, ThumbnailWorkerPool};
use crate::core::types::{AssetKind, DecodedImage, PhotoAsset, PickFlag, TargetSyncState};
use crate::ui::exif_panel::apply_kind_badge;
use crate::ui::photo_object::PhotoObject;

const MIN_CARD_SIZE: i32 = 140;
const MAX_CARD_SIZE: i32 = 320;
const DEFAULT_CARD_SIZE: i32 = 210;
const THUMB_CHANNEL_CAP: usize = 256;
const MAX_RX_BATCH_PER_TICK: usize = 16;
const SCROLL_RAW_DEBOUNCE_MS: u64 = 80;

type HandlerMap =
    Rc<RefCell<HashMap<usize, (PhotoObject, Vec<glib::SignalHandlerId>, Arc<AtomicBool>)>>>;
type BoundTargetMap = Rc<RefCell<HashMap<usize, Rc<Cell<(usize, bool)>>>>>;
type ActivePicturesMap = Rc<RefCell<HashMap<usize, (usize, gtk::Picture)>>>;
type DeferredRawQueue = Rc<RefCell<Vec<(usize, PhotoAsset, Arc<AtomicBool>, u64)>>>;

struct ArcRgbaBytes(Arc<Vec<u8>>);

impl AsRef<[u8]> for ArcRgbaBytes {
    fn as_ref(&self) -> &[u8] {
        self.0.as_slice()
    }
}

pub struct CardStatusWidgets<'a> {
    pub card: &'a gtk::Box,
    pub picture: &'a gtk::Picture,
    pub status_pill: &'a gtk::Box,
    pub pick_sym: &'a gtk::Label,
    pub target_sym: &'a gtk::Label,
    pub target_spin: &'a gtk::Spinner,
    pub stars_lbl: &'a gtk::Label,
}

/// Virtualized grid view backed by `gtk::GridView` and `gtk::SignalListItemFactory`.
pub struct IrisGridView {
    scrolled: gtk::ScrolledWindow,
    grid_view: gtk::GridView,
    card_size: Rc<Cell<i32>>,
    evaluation_mode: Rc<Cell<bool>>,
    cards: Rc<RefCell<Vec<glib::WeakRef<gtk::Box>>>>,
    thumb_pool: Arc<ThumbnailWorkerPool>,
    active_pictures: ActivePicturesMap,
    pending_ids: Rc<RefCell<HashSet<usize>>>,
    pending_epoch: Rc<Cell<u64>>,
    handlers: HandlerMap,
    deferred_raw: DeferredRawQueue,
    thumb_tx: async_channel::Sender<ThumbResult>,
}

impl IrisGridView {
    pub fn new<F, R, L>(
        selection: &gtk::SingleSelection,
        thumb_pool: Arc<ThumbnailWorkerPool>,
        on_activate: F,
        on_request_remove_target: R,
        on_long_press_toggle_backup: L,
    ) -> Self
    where
        F: Fn(u32) + 'static,
        R: Fn(usize) + 'static,
        L: Fn(usize) + 'static,
    {
        let card_size = Rc::new(Cell::new(DEFAULT_CARD_SIZE));
        let evaluation_mode = Rc::new(Cell::new(false));
        let cards: Rc<RefCell<Vec<glib::WeakRef<gtk::Box>>>> = Rc::new(RefCell::new(Vec::new()));
        let active_pictures: ActivePicturesMap = Rc::new(RefCell::new(HashMap::new()));
        let pending_ids: Rc<RefCell<HashSet<usize>>> = Rc::new(RefCell::new(HashSet::new()));
        let pending_epoch = Rc::new(Cell::new(thumb_pool.current_folder_epoch()));
        let handlers: HandlerMap = Rc::new(RefCell::new(HashMap::new()));
        let bound_status_targets: BoundTargetMap = Rc::new(RefCell::new(HashMap::new()));
        let is_scrolling = Rc::new(Cell::new(false));
        let scroll_debounce_timer: Rc<RefCell<Option<glib::SourceId>>> =
            Rc::new(RefCell::new(None));
        let deferred_raw: DeferredRawQueue = Rc::new(RefCell::new(Vec::new()));
        let on_remove_cb: Rc<dyn Fn(usize)> = Rc::new(on_request_remove_target);
        let on_long_press_cb: Rc<dyn Fn(usize)> = Rc::new(on_long_press_toggle_backup);

        let (thumb_tx, thumb_rx) = async_channel::bounded::<ThumbResult>(THUMB_CHANNEL_CAP);
        let pictures_for_rx = Rc::clone(&active_pictures);
        let pending_for_rx = Rc::clone(&pending_ids);
        let pending_epoch_rx = Rc::clone(&pending_epoch);
        let pool_for_rx = Arc::clone(&thumb_pool);

        glib::spawn_future_local(async move {
            let apply_msg = |msg: ThumbResult| {
                let current_epoch = pool_for_rx.current_folder_epoch();
                if pending_epoch_rx.get() != current_epoch {
                    pending_epoch_rx.set(current_epoch);
                    pending_for_rx.borrow_mut().clear();
                } else {
                    pending_for_rx.borrow_mut().remove(&msg.asset_id);
                }

                if msg.epoch != current_epoch {
                    return;
                }
                let Some(decoded) = msg.decoded else {
                    return;
                };
                let Some(tex) = texture_from_decoded(&decoded) else {
                    return;
                };
                let bound: Vec<gtk::Picture> = pictures_for_rx
                    .borrow()
                    .values()
                    .filter(|(id, _)| *id == msg.asset_id)
                    .map(|(_, pic)| pic.clone())
                    .collect();
                for pic in bound {
                    pic.set_paintable(Some(&tex));
                }
            };

            while let Ok(first) = thumb_rx.recv().await {
                apply_msg(first);
                for _ in 1..MAX_RX_BATCH_PER_TICK {
                    match thumb_rx.try_recv() {
                        Ok(msg) => apply_msg(msg),
                        Err(_) => break,
                    }
                }
            }
        });

        let factory = gtk::SignalListItemFactory::new();

        let card_size_setup = Rc::clone(&card_size);
        let cards_setup = Rc::clone(&cards);
        let status_targets_setup = Rc::clone(&bound_status_targets);
        let remove_cb_setup = Rc::clone(&on_remove_cb);
        let long_press_cb_setup = Rc::clone(&on_long_press_cb);
        factory.connect_setup(move |_, item| {
            let Some(list_item) = item.downcast_ref::<gtk::ListItem>() else {
                return;
            };
            let sz = card_size_setup.get();

            let card = gtk::Box::new(gtk::Orientation::Vertical, 4);
            card.add_css_class("iris-grid-card");
            card.set_size_request(sz, sz + 26);

            let overlay = gtk::Overlay::new();
            overlay.set_vexpand(true);
            overlay.set_hexpand(true);

            let picture = gtk::Picture::new();
            picture.set_content_fit(gtk::ContentFit::Contain);
            picture.set_can_shrink(true);
            picture.set_hexpand(true);
            picture.set_vexpand(true);
            overlay.set_child(Some(&picture));

            let status_pill = gtk::Box::new(gtk::Orientation::Horizontal, 4);
            status_pill.add_css_class("iris-card-status-pill");
            status_pill.set_halign(gtk::Align::Start);
            status_pill.set_valign(gtk::Align::Start);
            status_pill.set_margin_top(6);
            status_pill.set_margin_start(6);
            status_pill.set_visible(false);

            let pick_sym = gtk::Label::new(None);
            pick_sym.set_visible(false);

            let target_sym = gtk::Label::new(None);
            target_sym.set_visible(false);

            let target_spin = gtk::Spinner::new();
            target_spin.set_size_request(12, 12);
            target_spin.set_visible(false);

            status_pill.append(&pick_sym);
            status_pill.append(&target_sym);
            status_pill.append(&target_spin);

            let target_state_cell = Rc::new(Cell::new((0usize, false)));
            status_targets_setup
                .borrow_mut()
                .insert(list_item.as_ptr() as usize, Rc::clone(&target_state_cell));

            let click = gtk::GestureClick::new();
            click.set_button(1);
            let remove_cb = Rc::clone(&remove_cb_setup);
            let cell_for_click = Rc::clone(&target_state_cell);
            click.connect_released(move |gesture, _, _, _| {
                let (asset_id, is_backed_up) = cell_for_click.get();
                if is_backed_up && asset_id != 0 {
                    gesture.set_state(gtk::EventSequenceState::Claimed);
                    remove_cb(asset_id);
                }
            });
            status_pill.add_controller(click);

            overlay.add_overlay(&status_pill);

            let kind_badge = gtk::Label::new(None);
            kind_badge.add_css_class("iris-badge");
            kind_badge.set_halign(gtk::Align::End);
            kind_badge.set_valign(gtk::Align::Start);
            kind_badge.set_margin_top(6);
            kind_badge.set_margin_end(6);
            overlay.add_overlay(&kind_badge);

            let footer = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            footer.set_margin_start(6);
            footer.set_margin_end(6);
            footer.set_margin_bottom(4);

            let stem_lbl = gtk::Label::new(None);
            stem_lbl.set_ellipsize(gtk::pango::EllipsizeMode::End);
            stem_lbl.set_xalign(0.0);
            stem_lbl.set_hexpand(true);
            stem_lbl.add_css_class("caption");

            let stars_lbl = gtk::Label::new(None);
            stars_lbl.add_css_class("iris-stars-label");
            stars_lbl.set_xalign(1.0);

            footer.append(&stem_lbl);
            footer.append(&stars_lbl);

            card.append(&overlay);
            card.append(&footer);

            let long_press = gtk::GestureLongPress::new();
            let lp_cb = Rc::clone(&long_press_cb_setup);
            let cell_for_lp = Rc::clone(&target_state_cell);
            long_press.connect_pressed(move |gesture, _, _| {
                let (asset_id, _) = cell_for_lp.get();
                if asset_id != 0 {
                    gesture.set_state(gtk::EventSequenceState::Claimed);
                    lp_cb(asset_id);
                }
            });
            card.add_controller(long_press);

            cards_setup.borrow_mut().push(card.downgrade());
            list_item.set_child(Some(&card));
        });

        let pool_bind = Arc::clone(&thumb_pool);
        let pictures_bind = Rc::clone(&active_pictures);
        let pending_bind = Rc::clone(&pending_ids);
        let pending_epoch_bind = Rc::clone(&pending_epoch);
        let handlers_bind = Rc::clone(&handlers);
        let status_targets_bind = Rc::clone(&bound_status_targets);
        let is_scrolling_bind = Rc::clone(&is_scrolling);
        let deferred_bind = Rc::clone(&deferred_raw);
        let eval_mode_bind = Rc::clone(&evaluation_mode);
        let tx_bind = thumb_tx.clone();

        factory.connect_bind(move |_, item| {
            let Some(list_item) = item.downcast_ref::<gtk::ListItem>() else {
                return;
            };
            let Some(card) = list_item.child().and_downcast::<gtk::Box>() else {
                return;
            };
            let Some(photo_obj) = list_item.item().and_downcast::<PhotoObject>() else {
                return;
            };

            let asset_id = photo_obj.asset_id() as usize;

            let Some(overlay) = card.first_child().and_downcast::<gtk::Overlay>() else {
                return;
            };
            let Some(picture) = overlay.child().and_downcast::<gtk::Picture>() else {
                return;
            };
            let Some(status_pill) = picture.next_sibling().and_downcast::<gtk::Box>() else {
                return;
            };
            let Some(pick_sym) = status_pill.first_child().and_downcast::<gtk::Label>() else {
                return;
            };
            let Some(target_sym) = pick_sym.next_sibling().and_downcast::<gtk::Label>() else {
                return;
            };
            let Some(target_spin) = target_sym.next_sibling().and_downcast::<gtk::Spinner>() else {
                return;
            };
            let Some(kind_badge) = status_pill.next_sibling().and_downcast::<gtk::Label>() else {
                return;
            };
            let Some(footer) = overlay.next_sibling().and_downcast::<gtk::Box>() else {
                return;
            };
            let Some(stem_lbl) = footer.first_child().and_downcast::<gtk::Label>() else {
                return;
            };
            let Some(stars_lbl) = stem_lbl.next_sibling().and_downcast::<gtk::Label>() else {
                return;
            };

            let key = list_item.as_ptr() as usize;
            pictures_bind
                .borrow_mut()
                .insert(key, (asset_id, picture.clone()));

            stem_lbl.set_text(&photo_obj.stem());
            if let Some(asset) = photo_obj.asset() {
                apply_kind_badge(&kind_badge, asset.kind);
            } else {
                apply_kind_badge(&kind_badge, AssetKind::RawOnly);
            }

            let status_cell_opt = status_targets_bind.borrow().get(&key).cloned();

            let refresh_visuals = {
                let status_cell = status_cell_opt.clone();
                let eval_mode = Rc::clone(&eval_mode_bind);
                move |po: &PhotoObject,
                      c: &gtk::Box,
                      pic: &gtk::Picture,
                      pill: &gtk::Box,
                      ps: &gtk::Label,
                      ts: &gtk::Label,
                      tsp: &gtk::Spinner,
                      sl: &gtk::Label| {
                    let backed =
                        TargetSyncState::from_u8(po.target_sync_state()) == TargetSyncState::Copied;
                    if let Some(ref cell) = status_cell {
                        cell.set((po.asset_id() as usize, backed));
                    }
                    apply_culling_visuals(
                        CardStatusWidgets {
                            card: c,
                            picture: pic,
                            status_pill: pill,
                            pick_sym: ps,
                            target_sym: ts,
                            target_spin: tsp,
                            stars_lbl: sl,
                        },
                        po,
                        eval_mode.get(),
                    );
                }
            };

            refresh_visuals(
                &photo_obj,
                &card,
                &picture,
                &status_pill,
                &pick_sym,
                &target_sym,
                &target_spin,
                &stars_lbl,
            );

            let cancel = Arc::new(AtomicBool::new(false));
            let current_epoch = pool_bind.current_folder_epoch();
            if pending_epoch_bind.get() != current_epoch {
                pending_epoch_bind.set(current_epoch);
                pending_bind.borrow_mut().clear();
            }

            if let Some(cached) = pool_bind
                .cache()
                .peek_or_scale_thumbnail(asset_id, SHARED_THUMB_DECODE_EDGE)
            {
                if let Some(tex) = texture_from_decoded(&cached) {
                    picture.set_paintable(Some(&tex));
                } else {
                    picture.set_paintable(gdk::Paintable::NONE);
                }
            } else {
                picture.set_paintable(gdk::Paintable::NONE);
                if let Some(asset) = photo_obj.asset() {
                    if is_scrolling_bind.get() {
                        // During fast scroll: serve DiskThumbnailCache immediately without decoding
                        // RAW/JPEG files, and defer raw decode until the ~80 ms scroll pause.
                        pool_bind.enqueue_cache_only(
                            asset.clone(),
                            SHARED_THUMB_DECODE_EDGE,
                            current_epoch,
                            Arc::clone(&cancel),
                            tx_bind.clone(),
                        );
                        let mut def = deferred_bind.borrow_mut();
                        if !def.iter().any(|(id, _, _, _)| *id == asset_id) {
                            def.push((asset_id, asset, Arc::clone(&cancel), current_epoch));
                        }
                    } else {
                        let should_enqueue = pending_bind.borrow_mut().insert(asset_id);
                        if should_enqueue {
                            pool_bind.enqueue(
                                asset,
                                SHARED_THUMB_DECODE_EDGE,
                                current_epoch,
                                Arc::clone(&cancel),
                                tx_bind.clone(),
                            );
                        }
                    }
                }
            }

            let make_visual_cb = || {
                let c = card.clone();
                let pic = picture.clone();
                let pill = status_pill.clone();
                let ps = pick_sym.clone();
                let ts = target_sym.clone();
                let tsp = target_spin.clone();
                let sl = stars_lbl.clone();
                let cell = status_cell_opt.clone();
                let eval_mode = Rc::clone(&eval_mode_bind);
                move |p: &PhotoObject, _: &glib::ParamSpec| {
                    let backed =
                        TargetSyncState::from_u8(p.target_sync_state()) == TargetSyncState::Copied;
                    if let Some(ref cell) = cell {
                        cell.set((p.asset_id() as usize, backed));
                    }
                    apply_culling_visuals(
                        CardStatusWidgets {
                            card: &c,
                            picture: &pic,
                            status_pill: &pill,
                            pick_sym: &ps,
                            target_sym: &ts,
                            target_spin: &tsp,
                            stars_lbl: &sl,
                        },
                        p,
                        eval_mode.get(),
                    );
                }
            };

            let h1 = photo_obj.connect_notify_local(Some("rating"), make_visual_cb());
            let h2 = photo_obj.connect_notify_local(Some("pick-flag"), make_visual_cb());
            let h3 = photo_obj.connect_notify_local(Some("target-sync-state"), make_visual_cb());

            handlers_bind
                .borrow_mut()
                .insert(key, (photo_obj, vec![h1, h2, h3], cancel));
        });

        let pictures_unbind = Rc::clone(&active_pictures);
        let pending_unbind = Rc::clone(&pending_ids);
        let handlers_unbind = Rc::clone(&handlers);
        let status_targets_unbind = Rc::clone(&bound_status_targets);
        factory.connect_unbind(move |_, item| {
            let Some(list_item) = item.downcast_ref::<gtk::ListItem>() else {
                return;
            };
            let key = list_item.as_ptr() as usize;
            if let Some(cell) = status_targets_unbind.borrow().get(&key) {
                cell.set((0, false));
            }
            if let Some((asset_id, picture)) = pictures_unbind.borrow_mut().remove(&key) {
                picture.set_paintable(gdk::Paintable::NONE);
                pending_unbind.borrow_mut().remove(&asset_id);
            }
            if let Some((po, ids, cancel)) = handlers_unbind.borrow_mut().remove(&key) {
                cancel.store(true, Ordering::Relaxed);
                for id in ids {
                    po.disconnect(id);
                }
            }
        });

        let status_targets_teardown = Rc::clone(&bound_status_targets);
        factory.connect_teardown(move |_, item| {
            if let Some(list_item) = item.downcast_ref::<gtk::ListItem>() {
                status_targets_teardown
                    .borrow_mut()
                    .remove(&(list_item.as_ptr() as usize));
            }
        });

        let grid_view = gtk::GridView::new(Some(selection.clone()), Some(factory));
        grid_view.set_min_columns(2);
        grid_view.set_max_columns(12);
        grid_view.set_single_click_activate(false);
        grid_view.add_css_class("iris-canvas-bg");
        grid_view.add_css_class("iris-grid-view");

        grid_view.connect_activate(move |_, pos| {
            on_activate(pos);
        });

        let scrolled = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vscrollbar_policy(gtk::PolicyType::Automatic)
            .child(&grid_view)
            .build();
        scrolled.set_hexpand(true);
        scrolled.set_vexpand(true);
        scrolled.add_css_class("iris-canvas-bg");

        // Debounce new RAW decodes (~80 ms) while rapidly scrolling the viewport;
        // RAM and DiskThumbnailCache hits still render immediately.
        let vadj = scrolled.vadjustment();
        let is_scrolling_adj = Rc::clone(&is_scrolling);
        let timer_adj = Rc::clone(&scroll_debounce_timer);
        let deferred_adj = Rc::clone(&deferred_raw);
        let pictures_adj = Rc::clone(&active_pictures);
        let pending_adj = Rc::clone(&pending_ids);
        let pending_epoch_adj = Rc::clone(&pending_epoch);
        let pool_adj = Arc::clone(&thumb_pool);
        let tx_adj = thumb_tx.clone();
        vadj.connect_value_changed(move |_| {
            is_scrolling_adj.set(true);
            if let Some(id) = timer_adj.borrow_mut().take() {
                id.remove();
            }

            let is_scrolling_cb = Rc::clone(&is_scrolling_adj);
            let timer_cb = Rc::clone(&timer_adj);
            let deferred_cb = Rc::clone(&deferred_adj);
            let pictures_cb = Rc::clone(&pictures_adj);
            let pending_cb = Rc::clone(&pending_adj);
            let pending_epoch_cb = Rc::clone(&pending_epoch_adj);
            let pool_cb = Arc::clone(&pool_adj);
            let tx_cb = tx_adj.clone();

            let id = glib::timeout_add_local_once(
                Duration::from_millis(SCROLL_RAW_DEBOUNCE_MS),
                move || {
                    timer_cb.borrow_mut().take();
                    is_scrolling_cb.set(false);

                    let current_epoch = pool_cb.current_folder_epoch();
                    if pending_epoch_cb.get() != current_epoch {
                        pending_epoch_cb.set(current_epoch);
                        pending_cb.borrow_mut().clear();
                    }

                    let batch: Vec<_> = deferred_cb.borrow_mut().drain(..).collect();
                    for (asset_id, asset, cancel, job_epoch) in batch {
                        if job_epoch != current_epoch || cancel.load(Ordering::Relaxed) {
                            continue;
                        }
                        let unpainted_pics: Vec<gtk::Picture> = pictures_cb
                            .borrow()
                            .values()
                            .filter(|(id, pic)| *id == asset_id && pic.paintable().is_none())
                            .map(|(_, pic)| pic.clone())
                            .collect();
                        if unpainted_pics.is_empty() {
                            continue;
                        }

                        if let Some(cached) = pool_cb
                            .cache()
                            .peek_or_scale_thumbnail(asset_id, SHARED_THUMB_DECODE_EDGE)
                        {
                            if let Some(tex) = texture_from_decoded(&cached) {
                                for pic in unpainted_pics {
                                    pic.set_paintable(Some(&tex));
                                }
                                continue;
                            }
                        }

                        if pending_cb.borrow_mut().insert(asset_id) {
                            pool_cb.enqueue(
                                asset,
                                SHARED_THUMB_DECODE_EDGE,
                                current_epoch,
                                cancel,
                                tx_cb.clone(),
                            );
                        }
                    }
                },
            );
            *timer_adj.borrow_mut() = Some(id);
        });

        Self {
            scrolled,
            grid_view,
            card_size,
            evaluation_mode,
            cards,
            thumb_pool,
            active_pictures,
            pending_ids,
            pending_epoch,
            handlers,
            deferred_raw,
            thumb_tx,
        }
    }

    pub fn set_evaluation_mode(&self, enabled: bool) {
        self.evaluation_mode.set(enabled);
        let bound_pos: Vec<PhotoObject> = self
            .handlers
            .borrow()
            .values()
            .map(|(po, _, _)| po.clone())
            .collect();
        for po in bound_pos {
            po.notify("target-sync-state");
        }
    }

    /// Clears paintables on currently bound cards and re-enqueues them at the latest folder epoch.
    pub fn reload_visible_thumbnails(&self) {
        let current_epoch = self.thumb_pool.current_folder_epoch();
        self.pending_epoch.set(current_epoch);
        self.pending_ids.borrow_mut().clear();
        self.deferred_raw.borrow_mut().clear();

        let bound: Vec<(usize, usize, gtk::Picture)> = self
            .active_pictures
            .borrow()
            .iter()
            .map(|(&key, (asset_id, pic))| (key, *asset_id, pic.clone()))
            .collect();

        for (key, asset_id, pic) in bound {
            pic.set_paintable(gdk::Paintable::NONE);
            let job_info = self
                .handlers
                .borrow()
                .get(&key)
                .and_then(|(po, _, cancel)| {
                    if cancel.load(Ordering::Relaxed) {
                        None
                    } else {
                        po.asset().map(|a| (a, Arc::clone(cancel)))
                    }
                });
            if let Some((asset, cancel)) = job_info {
                if self.pending_ids.borrow_mut().insert(asset_id) {
                    self.thumb_pool.enqueue(
                        asset,
                        SHARED_THUMB_DECODE_EDGE,
                        current_epoch,
                        cancel,
                        self.thumb_tx.clone(),
                    );
                }
            }
        }
    }

    pub fn widget(&self) -> &gtk::ScrolledWindow {
        &self.scrolled
    }

    pub fn grid(&self) -> &gtk::GridView {
        &self.grid_view
    }

    pub fn set_thumb_size(&self, px: i32) {
        let clamped = px.clamp(MIN_CARD_SIZE, MAX_CARD_SIZE);
        self.card_size.set(clamped);
        self.cards.borrow_mut().retain(|weak| {
            if let Some(card) = weak.upgrade() {
                card.set_size_request(clamped, clamped + 26);
                true
            } else {
                false
            }
        });
    }

    pub fn thumb_size(&self) -> i32 {
        self.card_size.get()
    }

    pub fn adjust_thumb_size(&self, delta: i32) -> i32 {
        let next = (self.card_size.get() + delta).clamp(MIN_CARD_SIZE, MAX_CARD_SIZE);
        self.set_thumb_size(next);
        next
    }

    pub fn scroll_to_index(&self, idx: u32) {
        self.grid_view
            .scroll_to(idx, gtk::ListScrollFlags::NONE, None);
    }
}

pub fn apply_culling_visuals(
    w: CardStatusWidgets<'_>,
    photo_obj: &PhotoObject,
    evaluation_mode: bool,
) {
    w.card.remove_css_class("iris-card-picked");
    w.card.remove_css_class("iris-card-rejected");
    w.pick_sym.remove_css_class("iris-status-sym-picked");
    w.pick_sym.remove_css_class("iris-status-sym-rejected");
    w.target_sym.remove_css_class("iris-status-sym-picked");
    w.target_sym.remove_css_class("iris-status-sym-error");

    let pick = if evaluation_mode {
        PickFlag::from_u8(photo_obj.pick_flag())
    } else {
        PickFlag::None
    };
    let sync = TargetSyncState::from_u8(photo_obj.target_sync_state());

    match pick {
        PickFlag::Rejected => {
            w.card.add_css_class("iris-card-rejected");
            w.picture.set_opacity(0.45);
            w.pick_sym.add_css_class("iris-status-sym-rejected");
            w.pick_sym.set_text("✕");
            w.pick_sym.set_visible(true);
        }
        PickFlag::Picked => {
            w.card.add_css_class("iris-card-picked");
            w.picture.set_opacity(1.0);
            w.pick_sym.add_css_class("iris-status-sym-picked");
            w.pick_sym.set_text("●");
            w.pick_sym.set_visible(true);
        }
        PickFlag::None => {
            if sync == TargetSyncState::Copied {
                w.card.add_css_class("iris-card-picked");
            }
            w.picture.set_opacity(1.0);
            w.pick_sym.set_visible(false);
        }
    }

    match sync {
        TargetSyncState::Copied => {
            w.target_sym.add_css_class("iris-status-sym-picked");
            w.target_sym.set_text("✓");
            w.target_sym.set_visible(true);
            w.target_spin.stop();
            w.target_spin.set_visible(false);
        }
        TargetSyncState::Queued | TargetSyncState::Copying => {
            w.target_sym.set_visible(false);
            w.target_spin.set_visible(true);
            w.target_spin.start();
        }
        TargetSyncState::Error => {
            w.target_sym.add_css_class("iris-status-sym-error");
            w.target_sym.set_text("!");
            w.target_sym.set_visible(true);
            w.target_spin.stop();
            w.target_spin.set_visible(false);
        }
        TargetSyncState::NotCopied => {
            w.target_sym.set_visible(false);
            w.target_spin.stop();
            w.target_spin.set_visible(false);
        }
    }

    w.status_pill
        .set_visible(pick != PickFlag::None || sync != TargetSyncState::NotCopied);

    let r = if evaluation_mode {
        photo_obj.rating().min(5)
    } else {
        0
    };
    if r > 0 {
        w.stars_lbl.set_text(&"★".repeat(r as usize));
        w.stars_lbl.set_visible(true);
    } else {
        w.stars_lbl.set_text("");
        w.stars_lbl.set_visible(false);
    }
}

/// Builds a `gdk::Texture` zero-copy from `decoded`, returning `None` if dimensions or byte size are invalid.
pub fn texture_from_decoded(decoded: &DecodedImage) -> Option<gdk::Texture> {
    if decoded.width == 0
        || decoded.height == 0
        || decoded.width > i32::MAX as u32
        || decoded.height > i32::MAX as u32
    {
        return None;
    }
    let stride = (decoded.width as usize).checked_mul(4)?;
    let required = stride.checked_mul(decoded.height as usize)?;
    if decoded.rgba_bytes.len() < required {
        return None;
    }
    let bytes = glib::Bytes::from_owned(ArcRgbaBytes(Arc::clone(&decoded.rgba_bytes)));
    Some(
        gdk::MemoryTexture::new(
            decoded.width as i32,
            decoded.height as i32,
            gdk::MemoryFormat::R8g8b8a8,
            &bytes,
            stride,
        )
        .upcast(),
    )
}
