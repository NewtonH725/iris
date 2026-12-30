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
use crate::core::types::{AssetKind, PhotoAsset};
use crate::ui::exif_panel::apply_kind_badge;
use crate::ui::grid_view::{apply_culling_visuals, texture_from_decoded, CardStatusWidgets};
use crate::ui::photo_object::PhotoObject;

const THUMB_CHANNEL_CAP: usize = 256;
const MAX_RX_BATCH_PER_TICK: usize = 16;
const SCROLL_RAW_DEBOUNCE_MS: u64 = 80;

type HandlerMap =
    Rc<RefCell<HashMap<usize, (PhotoObject, Vec<glib::SignalHandlerId>, Arc<AtomicBool>)>>>;
type ActivePicturesMap = Rc<RefCell<HashMap<usize, (usize, gtk::Picture)>>>;
type DeferredRawQueue = Rc<RefCell<Vec<(usize, PhotoAsset, Arc<AtomicBool>, u64)>>>;

type ToggleCallback = Rc<RefCell<Option<Rc<dyn Fn(bool)>>>>;
type ToggleSortCallback = Rc<RefCell<Option<Rc<dyn Fn()>>>>;

/// Collapsible full-bleed Filmstrip overlay with A-Z / Z-A sort toggle and centered floating tab.
pub struct IrisFilmstrip {
    root_box: gtk::Box,
    collapsed_tab: gtk::Box,
    revealer: gtk::Revealer,
    list_view: gtk::ListView,
    sort_btn: gtk::Button,
    sort_lbl: gtk::Label,
    sort_descending: Rc<Cell<bool>>,
    evaluation_mode: Rc<Cell<bool>>,
    has_multiple_photos: Rc<Cell<bool>>,
    on_toggle_requested: ToggleCallback,
    on_toggle_sort_direction: ToggleSortCallback,
    thumb_pool: Arc<ThumbnailWorkerPool>,
    active_pictures: ActivePicturesMap,
    pending_ids: Rc<RefCell<HashSet<usize>>>,
    pending_epoch: Rc<Cell<u64>>,
    handlers: HandlerMap,
    deferred_raw: DeferredRawQueue,
    thumb_tx: async_channel::Sender<ThumbResult>,
}

impl IrisFilmstrip {
    pub fn new(selection: &gtk::SingleSelection, thumb_pool: Arc<ThumbnailWorkerPool>) -> Self {
        let active_pictures: ActivePicturesMap = Rc::new(RefCell::new(HashMap::new()));
        let pending_ids: Rc<RefCell<HashSet<usize>>> = Rc::new(RefCell::new(HashSet::new()));
        let pending_epoch = Rc::new(Cell::new(thumb_pool.current_folder_epoch()));
        let handlers: HandlerMap = Rc::new(RefCell::new(HashMap::new()));
        let is_scrolling = Rc::new(Cell::new(false));
        let scroll_debounce_timer: Rc<RefCell<Option<glib::SourceId>>> =
            Rc::new(RefCell::new(None));
        let deferred_raw: DeferredRawQueue = Rc::new(RefCell::new(Vec::new()));
        let sort_descending = Rc::new(Cell::new(false));
        let evaluation_mode = Rc::new(Cell::new(false));
        let has_multiple_photos = Rc::new(Cell::new(false));
        let on_toggle_requested: ToggleCallback = Rc::new(RefCell::new(None));
        let on_toggle_sort_direction: ToggleSortCallback = Rc::new(RefCell::new(None));

        let (tx, rx) = async_channel::bounded::<ThumbResult>(THUMB_CHANNEL_CAP);
        let pictures_rx = Rc::clone(&active_pictures);
        let pending_rx = Rc::clone(&pending_ids);
        let pending_epoch_rx = Rc::clone(&pending_epoch);
        let pool_rx = Arc::clone(&thumb_pool);

        glib::spawn_future_local(async move {
            let apply_msg = |msg: ThumbResult| {
                let current_epoch = pool_rx.current_folder_epoch();
                if pending_epoch_rx.get() != current_epoch {
                    pending_epoch_rx.set(current_epoch);
                    pending_rx.borrow_mut().clear();
                } else {
                    pending_rx.borrow_mut().remove(&msg.asset_id);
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
                let bound: Vec<gtk::Picture> = pictures_rx
                    .borrow()
                    .values()
                    .filter(|(id, _)| *id == msg.asset_id)
                    .map(|(_, pic)| pic.clone())
                    .collect();
                for pic in bound {
                    pic.set_paintable(Some(&tex));
                }
            };

            while let Ok(first) = rx.recv().await {
                apply_msg(first);
                for _ in 1..MAX_RX_BATCH_PER_TICK {
                    match rx.try_recv() {
                        Ok(msg) => apply_msg(msg),
                        Err(_) => break,
                    }
                }
            }
        });

        let factory = gtk::SignalListItemFactory::new();

        factory.connect_setup(move |_, item| {
            let Some(list_item) = item.downcast_ref::<gtk::ListItem>() else {
                return;
            };
            let card = gtk::Box::new(gtk::Orientation::Vertical, 2);
            card.add_css_class("iris-filmstrip-card");
            card.set_size_request(116, 86);

            let overlay = gtk::Overlay::new();
            overlay.set_vexpand(true);
            overlay.set_hexpand(true);

            let picture = gtk::Picture::new();
            picture.set_content_fit(gtk::ContentFit::Contain);
            picture.set_can_shrink(true);
            picture.set_hexpand(true);
            picture.set_vexpand(true);
            overlay.set_child(Some(&picture));

            let status_pill = gtk::Box::new(gtk::Orientation::Horizontal, 3);
            status_pill.add_css_class("iris-card-status-pill");
            status_pill.set_halign(gtk::Align::Start);
            status_pill.set_valign(gtk::Align::Start);
            status_pill.set_margin_top(4);
            status_pill.set_margin_start(4);
            status_pill.set_visible(false);

            let pick_sym = gtk::Label::new(None);
            pick_sym.set_visible(false);

            let target_sym = gtk::Label::new(None);
            target_sym.set_visible(false);

            let target_spin = gtk::Spinner::new();
            target_spin.set_size_request(10, 10);
            target_spin.set_visible(false);

            status_pill.append(&pick_sym);
            status_pill.append(&target_sym);
            status_pill.append(&target_spin);
            overlay.add_overlay(&status_pill);

            let kind_badge = gtk::Label::new(None);
            kind_badge.add_css_class("iris-badge");
            kind_badge.set_halign(gtk::Align::End);
            kind_badge.set_valign(gtk::Align::Start);
            kind_badge.set_margin_top(4);
            kind_badge.set_margin_end(4);
            overlay.add_overlay(&kind_badge);

            let stars_lbl = gtk::Label::new(None);
            stars_lbl.add_css_class("iris-stars-label");
            stars_lbl.set_halign(gtk::Align::Center);
            stars_lbl.set_valign(gtk::Align::End);
            stars_lbl.set_margin_bottom(2);
            overlay.add_overlay(&stars_lbl);

            card.append(&overlay);
            list_item.set_child(Some(&card));
        });

        let pool_bind = Arc::clone(&thumb_pool);
        let pictures_bind = Rc::clone(&active_pictures);
        let pending_bind = Rc::clone(&pending_ids);
        let pending_epoch_bind = Rc::clone(&pending_epoch);
        let handlers_bind = Rc::clone(&handlers);
        let is_scrolling_bind = Rc::clone(&is_scrolling);
        let deferred_bind = Rc::clone(&deferred_raw);
        let eval_mode_bind = Rc::clone(&evaluation_mode);
        let tx_bind = tx.clone();

        factory.connect_bind(move |_, item| {
            let Some(list_item) = item.downcast_ref::<gtk::ListItem>() else {
                return;
            };
            let Some(card) = list_item.child().and_downcast::<gtk::Box>() else {
                return;
            };
            let Some(po) = list_item.item().and_downcast::<PhotoObject>() else {
                return;
            };

            let asset_id = po.asset_id() as usize;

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
            let Some(stars_lbl) = kind_badge.next_sibling().and_downcast::<gtk::Label>() else {
                return;
            };

            let key = list_item.as_ptr() as usize;
            pictures_bind
                .borrow_mut()
                .insert(key, (asset_id, picture.clone()));

            if let Some(asset) = po.asset() {
                apply_kind_badge(&kind_badge, asset.kind);
            } else {
                apply_kind_badge(&kind_badge, AssetKind::RawOnly);
            }
            apply_culling_visuals(
                CardStatusWidgets {
                    card: &card,
                    picture: &picture,
                    status_pill: &status_pill,
                    pick_sym: &pick_sym,
                    target_sym: &target_sym,
                    target_spin: &target_spin,
                    stars_lbl: &stars_lbl,
                },
                &po,
                eval_mode_bind.get(),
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
                if let Some(asset) = po.asset() {
                    if is_scrolling_bind.get() {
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
                let eval_mode = Rc::clone(&eval_mode_bind);
                move |p: &PhotoObject, _: &glib::ParamSpec| {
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

            let h1 = po.connect_notify_local(Some("rating"), make_visual_cb());
            let h2 = po.connect_notify_local(Some("pick-flag"), make_visual_cb());
            let h3 = po.connect_notify_local(Some("target-sync-state"), make_visual_cb());

            handlers_bind
                .borrow_mut()
                .insert(key, (po, vec![h1, h2, h3], cancel));
        });

        let pictures_unbind = Rc::clone(&active_pictures);
        let pending_unbind = Rc::clone(&pending_ids);
        let handlers_unbind = Rc::clone(&handlers);
        factory.connect_unbind(move |_, item| {
            let Some(list_item) = item.downcast_ref::<gtk::ListItem>() else {
                return;
            };
            let key = list_item.as_ptr() as usize;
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

        let list_view = gtk::ListView::new(Some(selection.clone()), Some(factory));
        list_view.set_orientation(gtk::Orientation::Horizontal);
        list_view.add_css_class("iris-filmstrip-list");

        let scrolled = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Automatic)
            .vscrollbar_policy(gtk::PolicyType::Never)
            .height_request(104)
            .hexpand(true)
            .child(&list_view)
            .build();

        // Debounce new RAW decodes (~80 ms) while rapidly scrolling the filmstrip;
        // RAM and DiskThumbnailCache hits still render immediately.
        let hadj = scrolled.hadjustment();
        let is_scrolling_adj = Rc::clone(&is_scrolling);
        let timer_adj = Rc::clone(&scroll_debounce_timer);
        let deferred_adj = Rc::clone(&deferred_raw);
        let pictures_adj = Rc::clone(&active_pictures);
        let pending_adj = Rc::clone(&pending_ids);
        let pending_epoch_adj = Rc::clone(&pending_epoch);
        let pool_adj = Arc::clone(&thumb_pool);
        let tx_adj = tx.clone();
        hadj.connect_value_changed(move |_| {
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

        // v1.6.1: A-Z / Z-A sort toggle button on the left side of the filmstrip carousel
        let sort_icon_name = gdk::Display::default()
            .map(|d| gtk::IconTheme::for_display(&d))
            .filter(|t| t.has_icon("view-sort-descending-symbolic"))
            .map(|_| "view-sort-descending-symbolic")
            .unwrap_or("object-flip-vertical-symbolic");
        let sort_icon = gtk::Image::from_icon_name(sort_icon_name);
        sort_icon.set_pixel_size(18);
        let sort_lbl = gtk::Label::new(Some("A-Z"));
        sort_lbl.add_css_class("iris-filmstrip-sort-label");

        let sort_inner = gtk::Box::new(gtk::Orientation::Vertical, 3);
        sort_inner.set_valign(gtk::Align::Center);
        sort_inner.set_halign(gtk::Align::Center);
        sort_inner.append(&sort_icon);
        sort_inner.append(&sort_lbl);

        let sort_btn = gtk::Button::new();
        sort_btn.add_css_class("flat");
        sort_btn.add_css_class("iris-filmstrip-sort-btn");
        sort_btn.set_size_request(44, 104);
        sort_btn.set_focusable(false);
        sort_btn.set_child(Some(&sort_inner));
        sort_btn.set_tooltip_text(Some("Inverti ordine A–Z / Z–A (S)"));
        let sort_cb = Rc::clone(&on_toggle_sort_direction);
        sort_btn.connect_clicked(move |_| {
            if let Some(cb) = sort_cb.borrow().clone() {
                cb();
            }
        });

        let strip_row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        strip_row.set_size_request(-1, 104);
        strip_row.append(&sort_btn);
        strip_row.append(&gtk::Separator::new(gtk::Orientation::Vertical));
        strip_row.append(&scrolled);

        let handle_grab = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        handle_grab.add_css_class("iris-filmstrip-grab");
        handle_grab.set_size_request(36, 4);
        handle_grab.set_halign(gtk::Align::Center);
        handle_grab.set_valign(gtk::Align::Center);

        let handle_bar = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        handle_bar.add_css_class("iris-filmstrip-handle");
        handle_bar.set_size_request(-1, 20);
        handle_bar.set_halign(gtk::Align::Fill);
        handle_bar.set_hexpand(true);
        handle_bar.set_tooltip_text(Some("Nascondi Filmstrip (B)"));
        handle_grab.set_hexpand(true);
        handle_bar.append(&handle_grab);

        let toggle_cb_handle = Rc::clone(&on_toggle_requested);
        let handle_click = gtk::GestureClick::new();
        handle_click.set_button(1);
        handle_click.connect_released(move |_, _, _, _| {
            if let Some(cb) = toggle_cb_handle.borrow().clone() {
                cb(false);
            }
        });
        handle_bar.add_controller(handle_click);

        let toggle_cb_swipe_down = Rc::clone(&on_toggle_requested);
        let handle_swipe = gtk::GestureDrag::new();
        handle_swipe.set_touch_only(true);
        handle_swipe.connect_drag_end(move |_, _, oy| {
            if oy > 18.0 {
                if let Some(cb) = toggle_cb_swipe_down.borrow().clone() {
                    cb(false);
                }
            }
        });
        handle_bar.add_controller(handle_swipe);

        let panel_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
        panel_box.add_css_class("iris-filmstrip-panel");
        panel_box.append(&handle_bar);
        panel_box.append(&strip_row);

        let revealer = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::SlideUp)
            .transition_duration(180)
            .reveal_child(false)
            .child(&panel_box)
            .build();

        // Discrete centered floating tab when Filmstrip is collapsed
        let tab_icon = gtk::Image::from_icon_name("go-up-symbolic");
        tab_icon.set_pixel_size(16);
        let collapsed_tab = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        collapsed_tab.add_css_class("iris-filmstrip-tab");
        collapsed_tab.set_size_request(64, 22);
        collapsed_tab.set_halign(gtk::Align::Center);
        collapsed_tab.set_valign(gtk::Align::End);
        collapsed_tab.set_visible(false);
        collapsed_tab.set_tooltip_text(Some("Mostra Filmstrip (B)"));
        tab_icon.set_hexpand(true);
        collapsed_tab.append(&tab_icon);

        let toggle_cb_tab = Rc::clone(&on_toggle_requested);
        let tab_click = gtk::GestureClick::new();
        tab_click.set_button(1);
        tab_click.connect_released(move |_, _, _, _| {
            if let Some(cb) = toggle_cb_tab.borrow().clone() {
                cb(true);
            }
        });
        collapsed_tab.add_controller(tab_click);

        let toggle_cb_swipe_up = Rc::clone(&on_toggle_requested);
        let tab_swipe = gtk::GestureDrag::new();
        tab_swipe.set_touch_only(true);
        tab_swipe.connect_drag_end(move |_, _, oy| {
            if oy < -18.0 {
                if let Some(cb) = toggle_cb_swipe_up.borrow().clone() {
                    cb(true);
                }
            }
        });
        collapsed_tab.add_controller(tab_swipe);

        let root_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root_box.set_valign(gtk::Align::End);
        root_box.set_halign(gtk::Align::Fill);
        root_box.set_hexpand(true);
        root_box.set_vexpand(false);
        root_box.append(&revealer);
        root_box.append(&collapsed_tab);

        Self {
            root_box,
            collapsed_tab,
            revealer,
            list_view,
            sort_btn,
            sort_lbl,
            sort_descending,
            evaluation_mode,
            has_multiple_photos,
            on_toggle_requested,
            on_toggle_sort_direction,
            thumb_pool,
            active_pictures,
            pending_ids,
            pending_epoch,
            handlers,
            deferred_raw,
            thumb_tx: tx,
        }
    }

    /// Clears paintables on currently bound filmstrip cards and re-enqueues them at the latest folder epoch.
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

    pub fn widget(&self) -> &gtk::Box {
        &self.root_box
    }

    pub fn is_revealed(&self) -> bool {
        self.revealer.reveals_child() && self.has_multiple_photos.get()
    }

    pub fn set_revealed(&self, revealed: bool) {
        let multi = self.has_multiple_photos.get();
        let show_strip = multi && revealed;
        self.revealer.set_reveal_child(show_strip);
        self.collapsed_tab.set_visible(multi && !revealed);
    }

    pub fn set_has_multiple_photos(&self, multiple: bool) {
        self.has_multiple_photos.set(multiple);
        let desired_open = self.revealer.reveals_child();
        if !multiple {
            self.revealer.set_reveal_child(false);
            self.collapsed_tab.set_visible(false);
        } else {
            self.set_revealed(desired_open);
        }
    }

    pub fn has_multiple_photos(&self) -> bool {
        self.has_multiple_photos.get()
    }

    pub fn set_sort_descending(&self, descending: bool) {
        self.sort_descending.set(descending);
        if descending {
            self.sort_btn.add_css_class("iris-filmstrip-sort-desc");
            self.sort_lbl.set_text("Z-A");
            self.sort_btn
                .set_tooltip_text(Some("Inverti ordine (Z–A attivo, premi S)"));
        } else {
            self.sort_btn.remove_css_class("iris-filmstrip-sort-desc");
            self.sort_lbl.set_text("A-Z");
            self.sort_btn
                .set_tooltip_text(Some("Inverti ordine (A–Z attivo, premi S)"));
        }
    }

    pub fn connect_toggle_sort_direction<F: Fn() + 'static>(&self, cb: F) {
        *self.on_toggle_sort_direction.borrow_mut() = Some(Rc::new(cb));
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

    pub fn connect_toggle_requested<F: Fn(bool) + 'static>(&self, cb: F) {
        *self.on_toggle_requested.borrow_mut() = Some(Rc::new(cb));
    }

    pub fn scroll_to_index(&self, idx: u32) {
        self.list_view
            .scroll_to(idx, gtk::ListScrollFlags::NONE, None);
    }
}
