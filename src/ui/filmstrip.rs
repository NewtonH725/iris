use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use gtk4 as gtk;
use gtk4::prelude::*;
use gtk4::{gdk, glib};

use crate::core::decoder::SHARED_THUMB_DECODE_EDGE;
use crate::core::thumb_pool::{ThumbResult, ThumbnailWorkerPool};
use crate::core::types::AssetKind;
use crate::ui::exif_panel::apply_kind_badge;
use crate::ui::grid_view::{apply_culling_visuals, texture_from_decoded, CardStatusWidgets};
use crate::ui::photo_object::PhotoObject;

const THUMB_CHANNEL_CAP: usize = 256;
const MAX_RX_BATCH_PER_TICK: usize = 16;

type HandlerMap =
    Rc<RefCell<HashMap<usize, (PhotoObject, Vec<glib::SignalHandlerId>, Arc<AtomicBool>)>>>;
type ActivePicturesMap = Rc<RefCell<HashMap<usize, (usize, gtk::Picture)>>>;

/// Collapsible bottom filmstrip (`gtk::Revealer` + horizontal `gtk::ListView`).
pub struct IrisFilmstrip {
    revealer: gtk::Revealer,
    list_view: gtk::ListView,
    thumb_pool: Arc<ThumbnailWorkerPool>,
    active_pictures: ActivePicturesMap,
    pending_ids: Rc<RefCell<HashSet<usize>>>,
    pending_epoch: Rc<Cell<u64>>,
    handlers: HandlerMap,
    thumb_tx: async_channel::Sender<ThumbResult>,
}

impl IrisFilmstrip {
    pub fn new(selection: &gtk::SingleSelection, thumb_pool: Arc<ThumbnailWorkerPool>) -> Self {
        let active_pictures: ActivePicturesMap = Rc::new(RefCell::new(HashMap::new()));
        let pending_ids: Rc<RefCell<HashSet<usize>>> = Rc::new(RefCell::new(HashSet::new()));
        let pending_epoch = Rc::new(Cell::new(thumb_pool.current_folder_epoch()));
        let handlers: HandlerMap = Rc::new(RefCell::new(HashMap::new()));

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
                let should_enqueue = pending_bind.borrow_mut().insert(asset_id);
                if should_enqueue {
                    if let Some(asset) = po.asset() {
                        pool_bind.enqueue(
                            asset,
                            SHARED_THUMB_DECODE_EDGE,
                            current_epoch,
                            Arc::clone(&cancel),
                            tx_bind.clone(),
                        );
                    } else {
                        pending_bind.borrow_mut().remove(&asset_id);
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
            .child(&list_view)
            .build();
        scrolled.add_css_class("iris-filmstrip-bar");

        let revealer = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::SlideUp)
            .transition_duration(180)
            .reveal_child(false)
            .child(&scrolled)
            .build();

        Self {
            revealer,
            list_view,
            thumb_pool,
            active_pictures,
            pending_ids,
            pending_epoch,
            handlers,
            thumb_tx: tx,
        }
    }

    /// Clears paintables on currently bound filmstrip cards and re-enqueues them at the latest folder epoch.
    pub fn reload_visible_thumbnails(&self) {
        let current_epoch = self.thumb_pool.current_folder_epoch();
        self.pending_epoch.set(current_epoch);
        self.pending_ids.borrow_mut().clear();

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

    pub fn widget(&self) -> &gtk::Revealer {
        &self.revealer
    }

    pub fn is_revealed(&self) -> bool {
        self.revealer.reveals_child()
    }

    pub fn set_revealed(&self, revealed: bool) {
        self.revealer.set_reveal_child(revealed);
    }

    pub fn scroll_to_index(&self, idx: u32) {
        self.list_view
            .scroll_to(idx, gtk::ListScrollFlags::NONE, None);
    }
}
