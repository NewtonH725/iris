use std::rc::Rc;
use std::sync::Arc;

use adw::prelude::*;
use gtk4 as gtk;
use gtk4::glib;
use libadwaita as adw;

use crate::core::config::AppConfig;
use crate::core::disk_cache::DiskThumbnailCache;

pub struct SettingsDialogCallbacks {
    pub on_evaluation_mode_changed: Box<dyn Fn(bool)>,
    pub on_auto_advance_changed: Box<dyn Fn(bool)>,
    pub on_copy_include_jpg_changed: Box<dyn Fn(bool)>,
    pub on_auto_hide_topbar_changed: Box<dyn Fn(bool)>,
    pub on_check_updates_changed: Box<dyn Fn(bool)>,
    pub on_clear_cache: Box<dyn Fn()>,
}

/// Presents the structured Preferences & Maintenance dialog (`adw::PreferencesDialog`).
pub fn show_settings_dialog(
    parent: &adw::ApplicationWindow,
    cfg: &AppConfig,
    disk_cache: Arc<DiskThumbnailCache>,
    callbacks: SettingsDialogCallbacks,
) {
    let page = adw::PreferencesPage::new();

    // 1. Flusso Backup & Target
    let backup_group = adw::PreferencesGroup::builder()
        .title("Flusso Backup &amp; Target")
        .build();

    let eval_row = adw::SwitchRow::builder()
        .title("Modalità valutativa")
        .subtitle("Abilita stelle 0–5, filtri rating e sidecar .xmp")
        .active(cfg.evaluation_mode)
        .build();
    let eval_cb = Rc::new(callbacks.on_evaluation_mode_changed);
    eval_row.connect_active_notify(move |row| {
        eval_cb(row.is_active());
    });
    backup_group.add(&eval_row);

    let auto_adv_row = adw::SwitchRow::builder()
        .title("Auto-Advance dopo Backup (Shift+A)")
        .subtitle("Passa automaticamente alla foto successiva dopo il backup")
        .active(cfg.auto_advance_on_pick)
        .build();
    let auto_adv_cb = Rc::new(callbacks.on_auto_advance_changed);
    auto_adv_row.connect_active_notify(move |row| {
        auto_adv_cb(row.is_active());
    });
    backup_group.add(&auto_adv_row);

    let include_jpg_row = adw::SwitchRow::builder()
        .title("Copia anche JPG abbinato")
        .subtitle("Include il file JPG nelle copie/spostamenti verso Target")
        .active(cfg.copy_include_jpg)
        .build();
    let include_jpg_cb = Rc::new(callbacks.on_copy_include_jpg_changed);
    include_jpg_row.connect_active_notify(move |row| {
        include_jpg_cb(row.is_active());
    });
    backup_group.add(&include_jpg_row);

    page.add(&backup_group);

    // 2. Schermo & Aggiornamenti
    let display_group = adw::PreferencesGroup::builder()
        .title("Schermo &amp; Aggiornamenti")
        .build();

    let autohide_row = adw::SwitchRow::builder()
        .title("Nascondi barra superiore in Fullscreen")
        .subtitle("Nasconde automaticamente la barra dopo 5 secondi di inattività")
        .active(cfg.auto_hide_headerbar_fullscreen)
        .build();
    let autohide_cb = Rc::new(callbacks.on_auto_hide_topbar_changed);
    autohide_row.connect_active_notify(move |row| {
        autohide_cb(row.is_active());
    });
    display_group.add(&autohide_row);

    let updates_row = adw::SwitchRow::builder()
        .title("Controlla aggiornamenti all'avvio")
        .subtitle("Verifica nuove release su GitHub all'apertura dell'app")
        .active(cfg.check_updates_on_startup)
        .build();
    let updates_cb = Rc::new(callbacks.on_check_updates_changed);
    updates_row.connect_active_notify(move |row| {
        updates_cb(row.is_active());
    });
    display_group.add(&updates_row);

    page.add(&display_group);

    // 3. Archiviazione & Manutenzione
    let storage_group = adw::PreferencesGroup::builder()
        .title("Archiviazione &amp; Manutenzione")
        .build();

    let cache_row = adw::ActionRow::builder()
        .title("Cache miniature su disco")
        .subtitle("Calcolo dimensione…")
        .build();
    let clear_btn = gtk::Button::with_label("Pulisci cache");
    clear_btn.add_css_class("flat");
    clear_btn.set_valign(gtk::Align::Center);
    let clear_cb = Rc::new(callbacks.on_clear_cache);
    let cache_row_weak = cache_row.downgrade();
    clear_btn.connect_clicked(move |_| {
        clear_cb();
        if let Some(row) = cache_row_weak.upgrade() {
            row.set_subtitle("0.0 MB / 512 MB");
        }
    });
    cache_row.add_suffix(&clear_btn);
    storage_group.add(&cache_row);

    let (tx, rx) = async_channel::bounded::<u64>(1);
    std::thread::spawn(move || {
        let bytes = disk_cache.total_size_bytes();
        let _ = tx.send_blocking(bytes);
    });
    let cache_row_weak = cache_row.downgrade();
    glib::spawn_future_local(async move {
        if let Ok(bytes) = rx.recv().await {
            if let Some(row) = cache_row_weak.upgrade() {
                let mb = bytes as f64 / (1024.0 * 1024.0);
                row.set_subtitle(&format!("{mb:.1} MB / 512 MB"));
            }
        }
    });

    let trash_row = adw::ActionRow::builder()
        .title("Cestino di sistema")
        .subtitle(
            "I file eliminati con Canc vengono spostati nel Cestino di sistema (reversibile con Ctrl+Z)",
        )
        .build();
    storage_group.add(&trash_row);

    page.add(&storage_group);

    let dialog = adw::PreferencesDialog::builder()
        .title("Impostazioni & Manutenzione")
        .content_width(520)
        .content_height(560)
        .build();
    dialog.add(&page);
    dialog.present(Some(parent));
}
