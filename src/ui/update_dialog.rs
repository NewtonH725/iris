use adw::prelude::*;
use gtk4 as gtk;
use gtk4::glib;
use libadwaita as adw;

#[cfg(not(target_os = "windows"))]
use crate::core::updater::restart_current_app;
use crate::core::updater::{
    check_for_updates, download_and_install_update_with_progress, ReleaseInfo,
};

enum ProgressMsg {
    Step(f64, String),
    Done(Result<(), String>),
}

/// Spawns a background check against GitHub Releases and presents an `adw::AlertDialog`
/// if a newer version is available. Network errors are logged silently via `tracing::debug!`.
pub fn spawn_update_check(window: &adw::ApplicationWindow, toast_overlay: &adw::ToastOverlay) {
    let (tx, rx) = async_channel::bounded::<Option<ReleaseInfo>>(1);

    std::thread::spawn(move || {
        let result = match check_for_updates() {
            Ok(opt) => opt,
            Err(e) => {
                tracing::debug!("Background update check skipped/failed: {e}");
                None
            }
        };
        let _ = tx.send_blocking(result);
    });

    let win_weak = window.downgrade();
    let toast_weak = toast_overlay.downgrade();

    glib::spawn_future_local(async move {
        if let Ok(Some(info)) = rx.recv().await {
            if let (Some(win), Some(toasts)) = (win_weak.upgrade(), toast_weak.upgrade()) {
                show_update_available_dialog(&win, &toasts, info);
            }
        }
    });
}

/// Interactive update check triggered from the application menu; always reports status via Toast or Dialog.
pub fn spawn_manual_update_check(
    window: &adw::ApplicationWindow,
    toast_overlay: &adw::ToastOverlay,
) {
    let (tx, rx) = async_channel::bounded::<Result<Option<ReleaseInfo>, String>>(1);

    std::thread::spawn(move || {
        let res = check_for_updates().map_err(|e| e.to_string());
        let _ = tx.send_blocking(res);
    });

    let win_weak = window.downgrade();
    let toast_weak = toast_overlay.downgrade();

    glib::spawn_future_local(async move {
        match rx.recv().await {
            Ok(Ok(Some(info))) => {
                if let (Some(win), Some(toasts)) = (win_weak.upgrade(), toast_weak.upgrade()) {
                    show_update_available_dialog(&win, &toasts, info);
                }
            }
            Ok(Ok(None)) => {
                if let Some(toasts) = toast_weak.upgrade() {
                    let toast = adw::Toast::new(&format!(
                        "Iris è aggiornato (v{})",
                        env!("CARGO_PKG_VERSION")
                    ));
                    toast.set_use_markup(false);
                    toast.set_timeout(4);
                    toasts.add_toast(toast);
                }
            }
            Ok(Err(err)) => {
                if let Some(toasts) = toast_weak.upgrade() {
                    let toast = adw::Toast::new(&format!("Controllo aggiornamenti fallito: {err}"));
                    toast.set_use_markup(false);
                    toast.set_timeout(5);
                    toasts.add_toast(toast);
                }
            }
            Err(_) => {}
        }
    });
}

fn show_update_available_dialog(
    window: &adw::ApplicationWindow,
    toast_overlay: &adw::ToastOverlay,
    info: ReleaseInfo,
) {
    let heading = format!("Aggiornamento disponibile — v{}", info.version);
    let current = env!("CARGO_PKG_VERSION");
    let body = format!(
        "Versione installata: v{current}  →  Nuova versione: v{}",
        info.version
    );

    let dialog = adw::AlertDialog::builder()
        .heading(&heading)
        .body(&body)
        .build();

    if !info.release_notes.trim().is_empty() {
        let notes_text = if info.release_notes.chars().count() > 1200 {
            let truncated: String = info.release_notes.chars().take(1200).collect();
            format!("{truncated}…")
        } else {
            info.release_notes.clone()
        };

        let notes_label = gtk::Label::builder()
            .label(&notes_text)
            .wrap(true)
            .xalign(0.0)
            .selectable(true)
            .margin_top(6)
            .margin_bottom(6)
            .margin_start(6)
            .margin_end(6)
            .build();

        let scrolled = gtk::ScrolledWindow::builder()
            .min_content_height(90)
            .max_content_height(200)
            .propagate_natural_height(true)
            .child(&notes_label)
            .build();
        dialog.set_extra_child(Some(&scrolled));
    }

    dialog.add_response("later", "Più tardi");
    dialog.add_response("install", "Installa ora");
    dialog.set_response_appearance("install", adw::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("install"));
    dialog.set_close_response("later");

    let win_weak = window.downgrade();
    let toast_weak = toast_overlay.downgrade();

    dialog.connect_response(None, move |_, response| {
        if response == "install" {
            if let (Some(win), Some(toasts)) = (win_weak.upgrade(), toast_weak.upgrade()) {
                start_install_with_progress(&win, &toasts, info.clone());
            }
        }
    });

    dialog.present(Some(window));
}

fn start_install_with_progress(
    window: &adw::ApplicationWindow,
    toast_overlay: &adw::ToastOverlay,
    info: ReleaseInfo,
) {
    let vbox = gtk::Box::new(gtk::Orientation::Vertical, 12);
    vbox.set_margin_top(20);
    vbox.set_margin_bottom(20);
    vbox.set_margin_start(22);
    vbox.set_margin_end(22);
    vbox.set_size_request(340, -1);

    let header_row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    let spinner = gtk::Spinner::new();
    spinner.start();
    let title_lbl = gtk::Label::new(Some(&format!("Aggiornamento a v{}", info.version)));
    title_lbl.add_css_class("heading");
    header_row.append(&spinner);
    header_row.append(&title_lbl);

    let status_lbl = gtk::Label::new(Some("Download e verifica SHA256..."));
    status_lbl.set_xalign(0.0);
    status_lbl.add_css_class("dim-label");

    let progress_bar = gtk::ProgressBar::new();
    progress_bar.set_fraction(0.05);

    vbox.append(&header_row);
    vbox.append(&status_lbl);
    vbox.append(&progress_bar);

    let progress_dialog = adw::Dialog::builder()
        .title("Installazione aggiornamento")
        .can_close(false)
        .child(&vbox)
        .build();
    progress_dialog.present(Some(window));

    let (tx, rx) = async_channel::unbounded::<ProgressMsg>();
    std::thread::spawn(move || {
        let res = download_and_install_update_with_progress(&info, |frac, msg| {
            let _ = tx.send_blocking(ProgressMsg::Step(frac, msg.to_string()));
        })
        .map_err(|e| e.to_string());
        let _ = tx.send_blocking(ProgressMsg::Done(res));
    });

    let win_weak = window.downgrade();
    let toast_weak = toast_overlay.downgrade();
    let dlg_weak = progress_dialog.downgrade();

    glib::spawn_future_local(async move {
        while let Ok(msg) = rx.recv().await {
            match msg {
                ProgressMsg::Step(frac, text) => {
                    progress_bar.set_fraction(frac.clamp(0.0, 1.0));
                    status_lbl.set_text(&text);
                }
                ProgressMsg::Done(Ok(())) => {
                    if let Some(dlg) = dlg_weak.upgrade() {
                        dlg.force_close();
                    }
                    #[cfg(target_os = "windows")]
                    {
                        if let Some(win) = win_weak.upgrade() {
                            if let Some(app) = win.application() {
                                app.quit();
                            }
                            win.close();
                        }
                        std::process::exit(0);
                    }
                    #[cfg(not(target_os = "windows"))]
                    {
                        if let Some(win) = win_weak.upgrade() {
                            win.close();
                        }
                        if let Err(e) = restart_current_app() {
                            tracing::error!("Restart after update failed: {e}");
                        }
                        break;
                    }
                }
                ProgressMsg::Done(Err(err_msg)) => {
                    if let Some(dlg) = dlg_weak.upgrade() {
                        dlg.force_close();
                    }
                    if let Some(toasts) = toast_weak.upgrade() {
                        let toast = adw::Toast::new(&format!("Aggiornamento fallito: {err_msg}"));
                        toast.set_use_markup(false);
                        toast.set_timeout(6);
                        toasts.add_toast(toast);
                    }
                    break;
                }
            }
        }
    });
}
