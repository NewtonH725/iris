use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use gtk4 as gtk;
use gtk4::glib;
use gtk4::prelude::*;

use crate::core::types::{TargetAssetStatus, TargetSyncState};

const DOCK_AUTO_COLLAPSE_MS: u64 = 3500;

pub struct CullingDockCallbacks {
    pub on_set_rating: Box<dyn Fn(u8)>,
    pub on_target_action: Box<dyn Fn()>,
    pub on_trash: Box<dyn Fn()>,
}

/// Floating expandable Culling Dock matching `FloatingCullingDock.kt` in Iris Mobile:
/// - Compact yellow-bordered pill (`★` / `★ 3` + Target status + `^`)
/// - Expanded circular capsule (Star trigger, circular Target action, circular Trash, Collapse `v`)
/// - Floating `CompactStarStrip` (`0`..`5` circular pills) above the capsule
/// - Auto-collapses after 3.5s of inactivity or on photo change.
pub struct FloatingCullingDock {
    root: gtk::Box,
    star_strip: gtk::Box,
    star_pill_btns: Vec<gtk::Button>,
    compact_btn: gtk::Button,
    compact_star_icon: gtk::Image,
    compact_star_num: gtk::Label,
    compact_target_icon: gtk::Image,
    compact_spinner: gtk::Spinner,
    expanded_box: gtk::Box,
    star_trigger_btn: gtk::Button,
    star_trigger_icon: gtk::Image,
    star_trigger_num: gtk::Label,
    target_btn: gtk::Button,
    target_icon: gtk::Image,
    target_spinner: gtk::Spinner,
    is_expanded: Rc<Cell<bool>>,
    star_strip_open: Rc<Cell<bool>>,
    collapse_timer: Rc<RefCell<Option<glib::SourceId>>>,
    current_rating: Rc<Cell<u8>>,
}

impl FloatingCullingDock {
    pub fn new(callbacks: CullingDockCallbacks) -> Self {
        let on_rating = Rc::new(callbacks.on_set_rating);
        let on_target = Rc::new(callbacks.on_target_action);
        let on_trash = Rc::new(callbacks.on_trash);

        let is_expanded = Rc::new(Cell::new(false));
        let star_strip_open = Rc::new(Cell::new(false));
        let collapse_timer: Rc<RefCell<Option<glib::SourceId>>> = Rc::new(RefCell::new(None));
        let current_rating = Rc::new(Cell::new(0u8));

        let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
        root.set_halign(gtk::Align::End);
        root.set_valign(gtk::Align::End);
        root.set_margin_end(18);
        root.set_margin_bottom(186);
        root.set_visible(false);

        // 1. Floating CompactStarStrip (0..5) above expanded capsule
        let star_strip = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        star_strip.add_css_class("iris-star-strip");
        star_strip.set_halign(gtk::Align::End);
        star_strip.set_visible(false);

        let mut star_pill_btns = Vec::with_capacity(6);
        for val in 0u8..=5 {
            let btn = gtk::Button::new();
            btn.add_css_class("flat");
            btn.add_css_class("iris-star-pill");
            btn.set_focusable(false);
            btn.set_tooltip_text(Some(&if val == 0 {
                "Azzera stelle (0)".to_string()
            } else {
                format!("Assegna {val} stelle ({val})")
            }));

            let inner = gtk::Box::new(gtk::Orientation::Horizontal, 2);
            inner.set_halign(gtk::Align::Center);
            inner.set_valign(gtk::Align::Center);
            if val > 0 {
                let ic = gtk::Image::from_icon_name("starred-symbolic");
                ic.set_pixel_size(12);
                inner.append(&ic);
            }
            let lbl = gtk::Label::new(Some(&val.to_string()));
            lbl.add_css_class("numeric");
            inner.append(&lbl);
            btn.set_child(Some(&inner));
            star_strip.append(&btn);
            star_pill_btns.push(btn);
        }

        // 2. Compact pill
        let compact_btn = gtk::Button::new();
        compact_btn.add_css_class("flat");
        compact_btn.add_css_class("iris-dock-compact");
        compact_btn.set_halign(gtk::Align::End);
        compact_btn.set_focusable(false);
        compact_btn.set_tooltip_text(Some("Apri barra valutazione"));

        let compact_inner = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        compact_inner.set_valign(gtk::Align::Center);
        let compact_star_icon = gtk::Image::from_icon_name("non-starred-symbolic");
        compact_star_icon.set_pixel_size(16);
        let compact_star_num = gtk::Label::new(None);
        compact_star_num.add_css_class("iris-dock-rating-num");
        compact_star_num.set_visible(false);
        let compact_target_icon = gtk::Image::from_icon_name("object-select-symbolic");
        compact_target_icon.set_pixel_size(14);
        compact_target_icon.set_visible(false);
        let compact_spinner = gtk::Spinner::new();
        compact_spinner.set_size_request(12, 12);
        compact_spinner.set_visible(false);
        let expand_chevron = gtk::Image::from_icon_name("go-up-symbolic");
        expand_chevron.set_pixel_size(15);

        compact_inner.append(&compact_star_icon);
        compact_inner.append(&compact_star_num);
        compact_inner.append(&compact_target_icon);
        compact_inner.append(&compact_spinner);
        compact_inner.append(&expand_chevron);
        compact_btn.set_child(Some(&compact_inner));

        // 3. Expanded capsule
        let expanded_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        expanded_box.add_css_class("iris-dock-expanded");
        expanded_box.set_halign(gtk::Align::End);
        expanded_box.set_visible(false);

        let star_trigger_btn = gtk::Button::new();
        star_trigger_btn.add_css_class("flat");
        star_trigger_btn.add_css_class("iris-dock-star-trigger");
        star_trigger_btn.set_focusable(false);
        star_trigger_btn.set_tooltip_text(Some("Valutazione stelle (0–5)"));
        let trig_inner = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        trig_inner.set_halign(gtk::Align::Center);
        trig_inner.set_valign(gtk::Align::Center);
        let star_trigger_icon = gtk::Image::from_icon_name("non-starred-symbolic");
        star_trigger_icon.set_pixel_size(18);
        let star_trigger_num = gtk::Label::new(None);
        star_trigger_num.add_css_class("iris-dock-rating-num");
        star_trigger_num.set_visible(false);
        trig_inner.append(&star_trigger_icon);
        trig_inner.append(&star_trigger_num);
        star_trigger_btn.set_child(Some(&trig_inner));
        expanded_box.append(&star_trigger_btn);

        let target_btn = gtk::Button::new();
        target_btn.add_css_class("flat");
        target_btn.add_css_class("iris-dock-circle-btn");
        target_btn.add_css_class("iris-dock-target-idle");
        target_btn.set_focusable(false);
        target_btn.set_tooltip_text(Some("Copia nella cartella Backup (Spazio)"));
        let target_stack = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        target_stack.set_halign(gtk::Align::Center);
        target_stack.set_valign(gtk::Align::Center);
        let target_icon = gtk::Image::from_icon_name("document-send-symbolic");
        target_icon.set_pixel_size(18);
        let target_spinner = gtk::Spinner::new();
        target_spinner.set_size_request(18, 18);
        target_spinner.set_visible(false);
        target_stack.append(&target_icon);
        target_stack.append(&target_spinner);
        target_btn.set_child(Some(&target_stack));
        expanded_box.append(&target_btn);

        let trash_btn = gtk::Button::from_icon_name("user-trash-symbolic");
        trash_btn.add_css_class("flat");
        trash_btn.add_css_class("iris-dock-circle-btn");
        trash_btn.add_css_class("iris-dock-trash-btn");
        trash_btn.set_focusable(false);
        trash_btn.set_tooltip_text(Some("Sposta nel cestino (Canc)"));
        expanded_box.append(&trash_btn);

        let collapse_btn = gtk::Button::from_icon_name("go-down-symbolic");
        collapse_btn.add_css_class("flat");
        collapse_btn.add_css_class("iris-dock-circle-btn");
        collapse_btn.add_css_class("iris-dock-collapse-btn");
        collapse_btn.set_focusable(false);
        collapse_btn.set_tooltip_text(Some("Comprimi barra"));
        expanded_box.append(&collapse_btn);

        root.append(&star_strip);
        root.append(&compact_btn);
        root.append(&expanded_box);

        let dock = Self {
            root,
            star_strip,
            star_pill_btns,
            compact_btn,
            compact_star_icon,
            compact_star_num,
            compact_target_icon,
            compact_spinner,
            expanded_box,
            star_trigger_btn,
            star_trigger_icon,
            star_trigger_num,
            target_btn,
            target_icon,
            target_spinner,
            is_expanded,
            star_strip_open,
            collapse_timer,
            current_rating,
        };

        let set_expanded_fn = {
            let compact = dock.compact_btn.clone();
            let expanded = dock.expanded_box.clone();
            let strip = dock.star_strip.clone();
            let trig = dock.star_trigger_btn.clone();
            let exp_flag = Rc::clone(&dock.is_expanded);
            let strip_flag = Rc::clone(&dock.star_strip_open);
            let timer = Rc::clone(&dock.collapse_timer);
            Rc::new(move |expand: bool| {
                if let Some(id) = timer.borrow_mut().take() {
                    id.remove();
                }
                exp_flag.set(expand);
                compact.set_visible(!expand);
                expanded.set_visible(expand);
                if !expand {
                    strip_flag.set(false);
                    strip.set_visible(false);
                    trig.remove_css_class("iris-dock-star-open");
                } else {
                    let compact_t = compact.clone();
                    let expanded_t = expanded.clone();
                    let strip_t = strip.clone();
                    let trig_t = trig.clone();
                    let exp_flag_t = Rc::clone(&exp_flag);
                    let strip_flag_t = Rc::clone(&strip_flag);
                    let timer_t = Rc::clone(&timer);
                    let id = glib::timeout_add_local_once(
                        Duration::from_millis(DOCK_AUTO_COLLAPSE_MS),
                        move || {
                            *timer_t.borrow_mut() = None;
                            exp_flag_t.set(false);
                            strip_flag_t.set(false);
                            strip_t.set_visible(false);
                            trig_t.remove_css_class("iris-dock-star-open");
                            compact_t.set_visible(true);
                            expanded_t.set_visible(false);
                        },
                    );
                    *timer.borrow_mut() = Some(id);
                }
            })
        };

        let exp_cb = Rc::clone(&set_expanded_fn);
        dock.compact_btn.connect_clicked(move |_| {
            exp_cb(true);
        });

        let col_cb = Rc::clone(&set_expanded_fn);
        collapse_btn.connect_clicked(move |_| {
            col_cb(false);
        });

        let strip_toggle = dock.star_strip.clone();
        let strip_flag_toggle = Rc::clone(&dock.star_strip_open);
        let trig_toggle = dock.star_trigger_btn.clone();
        let timer_trig = Rc::clone(&set_expanded_fn);
        dock.star_trigger_btn.connect_clicked(move |_| {
            let next = !strip_flag_toggle.get();
            strip_flag_toggle.set(next);
            strip_toggle.set_visible(next);
            if next {
                trig_toggle.add_css_class("iris-dock-star-open");
            } else {
                trig_toggle.remove_css_class("iris-dock-star-open");
            }
            timer_trig(true);
        });

        for (val, btn) in dock.star_pill_btns.iter().enumerate() {
            let rating_val = val as u8;
            let r_cb = Rc::clone(&on_rating);
            let strip_hide = dock.star_strip.clone();
            let strip_flag_hide = Rc::clone(&dock.star_strip_open);
            let trig_hide = dock.star_trigger_btn.clone();
            let timer_r = Rc::clone(&set_expanded_fn);
            btn.connect_clicked(move |_| {
                r_cb(rating_val);
                strip_flag_hide.set(false);
                strip_hide.set_visible(false);
                trig_hide.remove_css_class("iris-dock-star-open");
                timer_r(true);
            });
        }

        let t_cb = Rc::clone(&on_target);
        let timer_t = Rc::clone(&set_expanded_fn);
        dock.target_btn.connect_clicked(move |_| {
            t_cb();
            timer_t(true);
        });

        let tr_cb = Rc::clone(&on_trash);
        let timer_tr = Rc::clone(&set_expanded_fn);
        trash_btn.connect_clicked(move |_| {
            tr_cb();
            timer_tr(false);
        });

        dock
    }

    pub fn widget(&self) -> &gtk::Box {
        &self.root
    }

    pub fn is_expanded(&self) -> bool {
        self.is_expanded.get()
    }

    pub fn set_bottom_margin(&self, px: i32) {
        self.root.set_margin_bottom(px);
    }

    pub fn set_visible(&self, visible: bool) {
        self.root.set_visible(visible);
        if !visible {
            self.collapse_immediately();
        }
    }

    pub fn collapse_immediately(&self) {
        if let Some(id) = self.collapse_timer.borrow_mut().take() {
            id.remove();
        }
        self.is_expanded.set(false);
        self.star_strip_open.set(false);
        self.star_strip.set_visible(false);
        self.star_trigger_btn
            .remove_css_class("iris-dock-star-open");
        self.compact_btn.set_visible(true);
        self.expanded_box.set_visible(false);
    }

    pub fn update_state(&self, rating: u8, status: &TargetAssetStatus) {
        let r = rating.min(5);
        self.current_rating.set(r);

        if r > 0 {
            self.compact_star_icon
                .set_icon_name(Some("starred-symbolic"));
            self.compact_star_icon
                .add_css_class("iris-dock-star-active-icon");
            self.compact_star_num.set_text(&r.to_string());
            self.compact_star_num.set_visible(true);

            self.star_trigger_icon
                .set_icon_name(Some("starred-symbolic"));
            self.star_trigger_btn
                .add_css_class("iris-dock-star-has-rating");
            self.star_trigger_num.set_text(&r.to_string());
            self.star_trigger_num.set_visible(true);
        } else {
            self.compact_star_icon
                .set_icon_name(Some("non-starred-symbolic"));
            self.compact_star_icon
                .remove_css_class("iris-dock-star-active-icon");
            self.compact_star_num.set_visible(false);

            self.star_trigger_icon
                .set_icon_name(Some("non-starred-symbolic"));
            self.star_trigger_btn
                .remove_css_class("iris-dock-star-has-rating");
            self.star_trigger_num.set_visible(false);
        }

        for (idx, btn) in self.star_pill_btns.iter().enumerate() {
            if idx as u8 == r {
                btn.add_css_class("iris-star-pill-active");
            } else {
                btn.remove_css_class("iris-star-pill-active");
            }
        }

        self.compact_target_icon
            .remove_css_class("iris-status-sym-picked");
        self.compact_target_icon
            .remove_css_class("iris-status-sym-error");

        self.target_btn.remove_css_class("iris-dock-target-copied");
        self.target_btn.remove_css_class("iris-dock-target-pending");
        self.target_btn.remove_css_class("iris-dock-target-error");
        self.target_btn.remove_css_class("iris-dock-target-idle");

        match status.state {
            TargetSyncState::Copied => {
                self.compact_target_icon
                    .set_icon_name(Some("object-select-symbolic"));
                self.compact_target_icon
                    .add_css_class("iris-status-sym-picked");
                self.compact_target_icon.set_visible(true);
                self.compact_spinner.stop();
                self.compact_spinner.set_visible(false);

                self.target_btn.add_css_class("iris-dock-target-copied");
                self.target_icon
                    .set_icon_name(Some("object-select-symbolic"));
                self.target_icon.set_visible(true);
                self.target_spinner.stop();
                self.target_spinner.set_visible(false);
                self.target_btn
                    .set_tooltip_text(Some("Nella cartella Backup (clicca per rimuovere)"));
            }
            TargetSyncState::Queued | TargetSyncState::Copying => {
                self.compact_target_icon.set_visible(false);
                self.compact_spinner.set_visible(true);
                self.compact_spinner.start();

                self.target_btn.add_css_class("iris-dock-target-pending");
                self.target_icon.set_visible(false);
                self.target_spinner.set_visible(true);
                self.target_spinner.start();
                self.target_btn
                    .set_tooltip_text(Some("Backup in corso (clicca per annullare)"));
            }
            TargetSyncState::Error => {
                self.compact_target_icon
                    .set_icon_name(Some("dialog-warning-symbolic"));
                self.compact_target_icon
                    .add_css_class("iris-status-sym-error");
                self.compact_target_icon.set_visible(true);
                self.compact_spinner.stop();
                self.compact_spinner.set_visible(false);

                self.target_btn.add_css_class("iris-dock-target-error");
                self.target_icon
                    .set_icon_name(Some("dialog-warning-symbolic"));
                self.target_icon.set_visible(true);
                self.target_spinner.stop();
                self.target_spinner.set_visible(false);
                self.target_btn
                    .set_tooltip_text(Some("Errore copia Backup (clicca per riprovare)"));
            }
            TargetSyncState::NotCopied => {
                self.compact_target_icon.set_visible(false);
                self.compact_spinner.stop();
                self.compact_spinner.set_visible(false);

                self.target_btn.add_css_class("iris-dock-target-idle");
                self.target_icon
                    .set_icon_name(Some("document-send-symbolic"));
                self.target_icon.set_visible(true);
                self.target_spinner.stop();
                self.target_spinner.set_visible(false);
                self.target_btn
                    .set_tooltip_text(Some("Copia nella cartella Backup (Spazio)"));
            }
        }
    }
}
