use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use gtk4 as gtk;
use gtk4::prelude::*;
use gtk4::{gdk, glib};

use crate::core::cache::ImageCache;
use crate::core::decoder::decode_thumbnail;
use crate::core::types::{AssetKind, DecodedImage, PickFlag};
use crate::ui::exif_panel::apply_kind_badge;
use crate::ui::photo_object::PhotoObject;

const THUMB_DECODE_EDGE: u32 = 360;
const MIN_CARD_SIZE: i32 = 140;
const MAX_CARD_SIZE: i32 = 320;
const DEFAULT_CARD_SIZE: i32 = 210;

type HandlerMap =
    Rc<RefCell<HashMap<usize, (PhotoObject, Vec<glib::SignalHandlerId>, Arc<AtomicBool>)>>>;

struct ThumbMsg {
    asset_id: usize,
    decoded: Option<Arc<DecodedImage>>,
}

/// Virtualized grid view backed by `gtk::GridView` and `gtk::SignalListItemFactory`.
pub struct IrisGridView {
    scrolled: gtk::ScrolledWindow,
    grid_view: gtk::GridView,
    card_size: Rc<Cell<i32>>,
    cards: Rc<RefCell<Vec<glib::WeakRef<gtk::Box>>>>,
}

impl IrisGridView {
    pub fn new<F: Fn(u32) + 'static>(
        selection: &gtk::SingleSelection,
        cache: Arc<ImageCache>,
        on_activate: F,
    ) -> Self {
        let card_size = Rc::new(Cell::new(DEFAULT_CARD_SIZE));
        let cards: Rc<RefCell<Vec<glib::WeakRef<gtk::Box>>>> = Rc::new(RefCell::new(Vec::new()));
        let active_objects: Rc<RefCell<HashMap<usize, PhotoObject>>> =
            Rc::new(RefCell::new(HashMap::new()));
        let pending_ids: Rc<RefCell<std::collections::HashSet<usize>>> =
            Rc::new(RefCell::new(std::collections::HashSet::new()));
        let handlers: HandlerMap = Rc::new(RefCell::new(HashMap::new()));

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
                        THUMB_DECODE_EDGE,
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

            let pick_dot = gtk::Label::new(None);
            pick_dot.add_css_class("iris-pick-dot");
            pick_dot.set_halign(gtk::Align::Start);
            pick_dot.set_valign(gtk::Align::Start);
            pick_dot.set_margin_top(6);
            pick_dot.set_margin_start(6);
            overlay.add_overlay(&pick_dot);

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
            let Some(pick_dot) = overlay
                .first_child()
                .and_then(|_| picture.next_sibling())
                .and_downcast::<gtk::Label>()
            else {
                return;
            };
            let Some(kind_badge) = pick_dot.next_sibling().and_downcast::<gtk::Label>() else {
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

            apply_culling_visuals(&card, &picture, &pick_dot, &stars_lbl, &photo_obj);

            let cancel = Arc::new(AtomicBool::new(false));
            if let Some(tex) = photo_obj.thumbnail() {
                picture.set_paintable(Some(&tex));
            } else if let Some(cached) = cache_bind.peek_thumbnail(asset_id, THUMB_DECODE_EDGE) {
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
                            let decoded = decode_thumbnail(&asset, THUMB_DECODE_EDGE)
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
            let card_c = card.clone();
            let pic_c = picture.clone();
            let dot_c = pick_dot.clone();
            let stars_c = stars_lbl.clone();
            let h1 = photo_obj.connect_notify_local(Some("rating"), move |po, _| {
                apply_culling_visuals(&card_c, &pic_c, &dot_c, &stars_c, po);
            });

            let card_c2 = card.clone();
            let pic_c2 = picture.clone();
            let dot_c2 = pick_dot.clone();
            let stars_c2 = stars_lbl.clone();
            let h2 = photo_obj.connect_notify_local(Some("pick-flag"), move |po, _| {
                apply_culling_visuals(&card_c2, &pic_c2, &dot_c2, &stars_c2, po);
            });

            let pic_c3 = picture.clone();
            let h3 = photo_obj.connect_notify_local(Some("thumbnail"), move |po, _| {
                if let Some(tex) = po.thumbnail() {
                    pic_c3.set_paintable(Some(&tex));
                }
            });

            let key = list_item.as_ptr() as usize;
            handlers_bind
                .borrow_mut()
                .insert(key, (photo_obj, vec![h1, h2, h3], cancel));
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

pub fn apply_culling_visuals(
    card: &gtk::Box,
    picture: &gtk::Picture,
    pick_dot: &gtk::Label,
    stars_lbl: &gtk::Label,
    photo_obj: &PhotoObject,
) {
    card.remove_css_class("iris-card-picked");
    card.remove_css_class("iris-card-rejected");
    pick_dot.remove_css_class("iris-pick-dot-picked");
    pick_dot.remove_css_class("iris-pick-dot-rejected");

    match PickFlag::from_u8(photo_obj.pick_flag()) {
        PickFlag::Picked => {
            card.add_css_class("iris-card-picked");
            pick_dot.add_css_class("iris-pick-dot-picked");
            pick_dot.set_text("●");
            pick_dot.set_visible(true);
            picture.set_opacity(1.0);
        }
        PickFlag::Rejected => {
            card.add_css_class("iris-card-rejected");
            pick_dot.add_css_class("iris-pick-dot-rejected");
            pick_dot.set_text("✕");
            pick_dot.set_visible(true);
            picture.set_opacity(0.45);
        }
        PickFlag::None => {
            pick_dot.set_visible(false);
            picture.set_opacity(1.0);
        }
    }

    let r = photo_obj.rating().min(5);
    if r > 0 {
        stars_lbl.set_text(&"★".repeat(r as usize));
        stars_lbl.set_visible(true);
    } else {
        stars_lbl.set_text("");
        stars_lbl.set_visible(false);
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
