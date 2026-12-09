use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use gtk4 as gtk;
use gtk4::prelude::*;
use gtk4::{gdk, glib};

use crate::core::cache::ImageCache;
use crate::core::decoder::{decode_thumbnail_cancellable, SHARED_THUMB_DECODE_EDGE};
use crate::core::types::{AssetKind, DecodedImage};
use crate::ui::exif_panel::apply_kind_badge;
use crate::ui::grid_view::{apply_culling_visuals, texture_from_decoded, CardStatusWidgets};
use crate::ui::photo_object::PhotoObject;

type HandlerMap =
    Rc<RefCell<HashMap<usize, (PhotoObject, Vec<glib::SignalHandlerId>, Arc<AtomicBool>)>>>;

struct FilmstripThumbMsg {
    asset_id: usize,
    decoded: Option<Arc<DecodedImage>>,
}

/// Collapsible bottom filmstrip (`gtk::Revealer` + horizontal `gtk::ListView`).
pub struct IrisFilmstrip {
    revealer: gtk::Revealer,
    list_view: gtk::ListView,
}

impl IrisFilmstrip {
    pub fn new(selection: &gtk::SingleSelection, cache: Arc<ImageCache>) -> Self {
        let active_objects: Rc<RefCell<HashMap<usize, PhotoObject>>> =
            Rc::new(RefCell::new(HashMap::new()));
        let pending_ids: Rc<RefCell<HashSet<usize>>> = Rc::new(RefCell::new(HashSet::new()));
        let handlers: HandlerMap = Rc::new(RefCell::new(HashMap::new()));

        let (tx, rx) = async_channel::unbounded::<FilmstripThumbMsg>();
        let active_rx = Rc::clone(&active_objects);
        let pending_rx = Rc::clone(&pending_ids);
        let cache_rx = Arc::clone(&cache);

        glib::spawn_future_local(async move {
            while let Ok(msg) = rx.recv().await {
                pending_rx.borrow_mut().remove(&msg.asset_id);
                if let Some(decoded) = msg.decoded {
                    cache_rx.insert_thumbnail(
                        msg.asset_id,
                        SHARED_THUMB_DECODE_EDGE,
                        Arc::clone(&decoded),
                    );
                    if let Some(po) = active_rx.borrow().get(&msg.asset_id) {
                        po.set_thumbnail(texture_from_decoded(&decoded));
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

        let cache_bind = Arc::clone(&cache);
        let active_bind = Rc::clone(&active_objects);
        let pending_bind = Rc::clone(&pending_ids);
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
            active_bind.borrow_mut().insert(asset_id, po.clone());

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
            if let Some(tex) = po.thumbnail() {
                picture.set_paintable(Some(&tex));
            } else if let Some(cached) =
                cache_bind.peek_or_scale_thumbnail(asset_id, SHARED_THUMB_DECODE_EDGE)
            {
                let tex = texture_from_decoded(&cached);
                po.set_thumbnail(&tex);
                picture.set_paintable(Some(&tex));
            } else {
                picture.set_paintable(gdk::Paintable::NONE);
                if pending_bind.borrow_mut().insert(asset_id) {
                    if let Some(asset) = po.asset() {
                        let tx = tx_bind.clone();
                        let cancel_bg = Arc::clone(&cancel);
                        rayon::spawn(move || {
                            if cancel_bg.load(Ordering::Relaxed) {
                                let _ = tx.send_blocking(FilmstripThumbMsg {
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
                            let _ = tx.send_blocking(FilmstripThumbMsg { asset_id, decoded });
                        });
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

            let pic_c3 = picture.clone();
            let h4 = po.connect_notify_local(Some("thumbnail"), move |p, _| {
                if let Some(tex) = p.thumbnail() {
                    pic_c3.set_paintable(Some(&tex));
                }
            });

            let key = list_item.as_ptr() as usize;
            handlers_bind
                .borrow_mut()
                .insert(key, (po, vec![h1, h2, h3, h4], cancel));
        });

        let active_unbind = Rc::clone(&active_objects);
        let handlers_unbind = Rc::clone(&handlers);
        factory.connect_unbind(move |_, item| {
            let Some(list_item) = item.downcast_ref::<gtk::ListItem>() else {
                return;
            };
            let key = list_item.as_ptr() as usize;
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
            .valign(gtk::Align::End)
            .child(&scrolled)
            .build();

        Self {
            revealer,
            list_view,
        }
    }

    pub fn widget(&self) -> &gtk::Revealer {
        &self.revealer
    }

    pub fn set_revealed(&self, revealed: bool) {
        self.revealer.set_reveal_child(revealed);
    }

    pub fn is_revealed(&self) -> bool {
        self.revealer.reveals_child()
    }

    pub fn scroll_to_index(&self, idx: u32) {
        self.list_view
            .scroll_to(idx, gtk::ListScrollFlags::NONE, None);
    }
}
