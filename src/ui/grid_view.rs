use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use gtk4 as gtk;
use gtk4::prelude::*;
use gtk4::{gdk, glib};

use crate::core::cache::ImageCache;
use crate::core::decoder::{decode_thumbnail_cancellable, SHARED_THUMB_DECODE_EDGE};
use crate::core::types::{AssetKind, DecodedImage, PickFlag, TargetSyncState};
use crate::ui::exif_panel::apply_kind_badge;
use crate::ui::photo_object::PhotoObject;

const MIN_CARD_SIZE: i32 = 140;
const MAX_CARD_SIZE: i32 = 320;
const DEFAULT_CARD_SIZE: i32 = 210;

type HandlerMap =
    Rc<RefCell<HashMap<usize, (PhotoObject, Vec<glib::SignalHandlerId>, Arc<AtomicBool>)>>>;
type BoundTargetMap = Rc<RefCell<HashMap<usize, Rc<Cell<(usize, bool)>>>>>;

struct ThumbMsg {
    asset_id: usize,
    decoded: Option<Arc<DecodedImage>>,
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
    cards: Rc<RefCell<Vec<glib::WeakRef<gtk::Box>>>>,
}

impl IrisGridView {
    pub fn new<F, R>(
        selection: &gtk::SingleSelection,
        cache: Arc<ImageCache>,
        on_activate: F,
        on_request_remove_target: R,
    ) -> Self
    where
        F: Fn(u32) + 'static,
        R: Fn(usize) + 'static,
    {
        let card_size = Rc::new(Cell::new(DEFAULT_CARD_SIZE));
        let cards: Rc<RefCell<Vec<glib::WeakRef<gtk::Box>>>> = Rc::new(RefCell::new(Vec::new()));
        let active_objects: Rc<RefCell<HashMap<usize, PhotoObject>>> =
            Rc::new(RefCell::new(HashMap::new()));
        let pending_ids: Rc<RefCell<std::collections::HashSet<usize>>> =
            Rc::new(RefCell::new(std::collections::HashSet::new()));
        let handlers: HandlerMap = Rc::new(RefCell::new(HashMap::new()));
        let bound_status_targets: BoundTargetMap = Rc::new(RefCell::new(HashMap::new()));
        let on_remove_cb: Rc<dyn Fn(usize)> = Rc::new(on_request_remove_target);

        let (thumb_tx, thumb_rx) = async_channel::unbounded::<ThumbMsg>();
        let active_for_rx = Rc::clone(&active_objects);
        let pending_for_rx = Rc::clone(&pending_ids);
        let cache_for_rx = Arc::clone(&cache);

        glib::spawn_future_local(async move {
            while let Ok(msg) = thumb_rx.recv().await {
                pending_for_rx.borrow_mut().remove(&msg.asset_id);
                if let Some(decoded) = msg.decoded {
                    cache_for_rx.insert_thumbnail(
                        msg.asset_id,
                        SHARED_THUMB_DECODE_EDGE,
                        Arc::clone(&decoded),
                    );
                    if let Some(photo_obj) = active_for_rx.borrow().get(&msg.asset_id) {
                        let tex = texture_from_decoded(&decoded);
                        photo_obj.set_thumbnail(&tex);
                    }
                }
            }
        });

        let factory = gtk::SignalListItemFactory::new();

        let card_size_setup = Rc::clone(&card_size);
        let cards_setup = Rc::clone(&cards);
        let status_targets_setup = Rc::clone(&bound_status_targets);
        let remove_cb_setup = Rc::clone(&on_remove_cb);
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

            cards_setup.borrow_mut().push(card.downgrade());
            list_item.set_child(Some(&card));
        });

        let cache_bind = Arc::clone(&cache);
        let active_bind = Rc::clone(&active_objects);
        let pending_bind = Rc::clone(&pending_ids);
        let handlers_bind = Rc::clone(&handlers);
        let status_targets_bind = Rc::clone(&bound_status_targets);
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
            active_bind.borrow_mut().insert(asset_id, photo_obj.clone());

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

            stem_lbl.set_text(&photo_obj.stem());
            if let Some(asset) = photo_obj.asset() {
                apply_kind_badge(&kind_badge, asset.kind);
            } else {
                apply_kind_badge(&kind_badge, AssetKind::RawOnly);
            }

            let key = list_item.as_ptr() as usize;
            let status_cell_opt = status_targets_bind.borrow().get(&key).cloned();

            let refresh_visuals = {
                let status_cell = status_cell_opt.clone();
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
            if let Some(tex) = photo_obj.thumbnail() {
                picture.set_paintable(Some(&tex));
            } else if let Some(cached) =
                cache_bind.peek_or_scale_thumbnail(asset_id, SHARED_THUMB_DECODE_EDGE)
            {
                let tex = texture_from_decoded(&cached);
                photo_obj.set_thumbnail(&tex);
                picture.set_paintable(Some(&tex));
            } else {
                picture.set_paintable(gdk::Paintable::NONE);
                if pending_bind.borrow_mut().insert(asset_id) {
                    if let Some(asset) = photo_obj.asset() {
                        let tx = tx_bind.clone();
                        let cancel_bg = Arc::clone(&cancel);
                        rayon::spawn(move || {
                            if cancel_bg.load(Ordering::Relaxed) {
                                let _ = tx.send_blocking(ThumbMsg {
                                    asset_id,
                                    decoded: None,
                                });
                                return;
                            }
                            let decoded = decode_thumbnail_cancellable(
                                &asset,
                                SHARED_THUMB_DECODE_EDGE,
                                &|| cancel_bg.load(Ordering::Relaxed),
                            )
                            .ok()
                            .map(Arc::new);
                            let _ = tx.send_blocking(ThumbMsg { asset_id, decoded });
                        });
                    } else {
                        pending_bind.borrow_mut().remove(&asset_id);
                    }
                }
            }

            // Reactive bindings cleaned up on unbind
            let make_visual_cb = |po: &PhotoObject| {
                let c = card.clone();
                let pic = picture.clone();
                let pill = status_pill.clone();
                let ps = pick_sym.clone();
                let ts = target_sym.clone();
                let tsp = target_spin.clone();
                let sl = stars_lbl.clone();
                let cell = status_cell_opt.clone();
                let _ = po;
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
                    );
                }
            };

            let h1 = photo_obj.connect_notify_local(Some("rating"), make_visual_cb(&photo_obj));
            let h2 = photo_obj.connect_notify_local(Some("pick-flag"), make_visual_cb(&photo_obj));
            let h3 = photo_obj
                .connect_notify_local(Some("target-sync-state"), make_visual_cb(&photo_obj));

            let pic_c3 = picture.clone();
            let h4 = photo_obj.connect_notify_local(Some("thumbnail"), move |po, _| {
                if let Some(tex) = po.thumbnail() {
                    pic_c3.set_paintable(Some(&tex));
                }
            });

            handlers_bind
                .borrow_mut()
                .insert(key, (photo_obj, vec![h1, h2, h3, h4], cancel));
        });

        let active_unbind = Rc::clone(&active_objects);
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
            if let Some((po, ids, cancel)) = handlers_unbind.borrow_mut().remove(&key) {
                cancel.store(true, Ordering::Relaxed);
                for id in ids {
                    po.disconnect(id);
                }
                active_unbind.borrow_mut().remove(&(po.asset_id() as usize));
            }
            if let Some(card) = list_item.child().and_downcast::<gtk::Box>() {
                if let Some(overlay) = card.first_child().and_downcast::<gtk::Overlay>() {
                    if let Some(picture) = overlay.child().and_downcast::<gtk::Picture>() {
                        picture.set_paintable(gdk::Paintable::NONE);
                    }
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

        Self {
            scrolled,
            grid_view,
            card_size,
            cards,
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

pub fn apply_culling_visuals(w: CardStatusWidgets<'_>, photo_obj: &PhotoObject) {
    w.card.remove_css_class("iris-card-picked");
    w.card.remove_css_class("iris-card-rejected");
    w.pick_sym.remove_css_class("iris-status-sym-picked");
    w.pick_sym.remove_css_class("iris-status-sym-rejected");
    w.target_sym.remove_css_class("iris-status-sym-picked");
    w.target_sym.remove_css_class("iris-status-sym-error");

    let pick = PickFlag::from_u8(photo_obj.pick_flag());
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

    let r = photo_obj.rating().min(5);
    if r > 0 {
        w.stars_lbl.set_text(&"★".repeat(r as usize));
        w.stars_lbl.set_visible(true);
    } else {
        w.stars_lbl.set_text("");
        w.stars_lbl.set_visible(false);
    }
}

pub fn texture_from_decoded(decoded: &DecodedImage) -> gdk::Texture {
    let stride = (decoded.width as usize) * 4;
    let bytes = glib::Bytes::from(&*decoded.rgba_bytes);
    gdk::MemoryTexture::new(
        decoded.width as i32,
        decoded.height as i32,
        gdk::MemoryFormat::R8g8b8a8,
        &bytes,
        stride,
    )
    .upcast()
}
