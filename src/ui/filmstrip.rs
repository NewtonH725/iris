use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use gtk4 as gtk;
use gtk4::prelude::*;
use gtk4::{gdk, glib};

use crate::core::cache::ImageCache;
use crate::core::decoder::decode_thumbnail;
use crate::core::types::{AssetKind, DecodedImage};
use crate::ui::exif_panel::apply_kind_badge;
use crate::ui::grid_view::{apply_culling_visuals, texture_from_decoded};
use crate::ui::photo_object::PhotoObject;

const FILMSTRIP_THUMB_EDGE: u32 = 220;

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
                        FILMSTRIP_THUMB_EDGE,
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

            let pick_dot = gtk::Label::new(None);
            pick_dot.add_css_class("iris-pick-dot");
            pick_dot.set_halign(gtk::Align::Start);
            pick_dot.set_valign(gtk::Align::Start);
            pick_dot.set_margin_top(4);
            pick_dot.set_margin_start(4);
            overlay.add_overlay(&pick_dot);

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
            let Some(pick_dot) = picture.next_sibling().and_downcast::<gtk::Label>() else {
                return;
            };
            let Some(kind_badge) = pick_dot.next_sibling().and_downcast::<gtk::Label>() else {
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
            apply_culling_visuals(&card, &picture, &pick_dot, &stars_lbl, &po);

            let cancel = Arc::new(AtomicBool::new(false));
            if let Some(tex) = po.thumbnail() {
                picture.set_paintable(Some(&tex));
            } else if let Some(cached) = cache_bind.peek_thumbnail(asset_id, FILMSTRIP_THUMB_EDGE) {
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
                            let decoded = decode_thumbnail(&asset, FILMSTRIP_THUMB_EDGE)
                                .ok()
                                .map(Arc::new);
                            let _ = tx.send_blocking(FilmstripThumbMsg { asset_id, decoded });
                        });
                    } else {
                        pending_bind.borrow_mut().remove(&asset_id);
                    }
                }
            }

            let card_c = card.clone();
            let pic_c = picture.clone();
            let dot_c = pick_dot.clone();
            let stars_c = stars_lbl.clone();
            let h1 = po.connect_notify_local(Some("rating"), move |p, _| {
                apply_culling_visuals(&card_c, &pic_c, &dot_c, &stars_c, p);
            });

            let card_c2 = card.clone();
            let pic_c2 = picture.clone();
            let dot_c2 = pick_dot.clone();
            let stars_c2 = stars_lbl.clone();
            let h2 = po.connect_notify_local(Some("pick-flag"), move |p, _| {
                apply_culling_visuals(&card_c2, &pic_c2, &dot_c2, &stars_c2, p);
            });

            let pic_c3 = picture.clone();
            let h3 = po.connect_notify_local(Some("thumbnail"), move |p, _| {
                if let Some(tex) = p.thumbnail() {
                    pic_c3.set_paintable(Some(&tex));
                }
            });

            let key = list_item.as_ptr() as usize;
            handlers_bind
                .borrow_mut()
                .insert(key, (po, vec![h1, h2, h3], cancel));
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
