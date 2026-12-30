use std::path::PathBuf;
use std::process::ExitCode;

use adw::prelude::*;
use gtk4 as gtk;
use gtk4::{gdk, gio};
use libadwaita as adw;

use crate::ui::window::IrisWindow;

pub const APP_ID: &str = "io.github.newtonh725.Iris";
const STYLE_CSS: &str = include_str!("style.css");
const DEV_ICON_SCALABLE: &[u8] = include_bytes!("../../packaging/io.github.newtonh725.Iris.svg");
const DEV_ICON_SYMBOLIC: &[u8] =
    include_bytes!("../../packaging/io.github.newtonh725.Iris-symbolic.svg");
const FUNNEL_ICON_SYMBOLIC: &[u8] = include_bytes!("../../packaging/funnel-symbolic.svg");

/// Launches the native GNOME Libadwaita GUI application.
pub fn run_gui(initial_paths: Vec<PathBuf>) -> ExitCode {
    let app = adw::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::HANDLES_OPEN)
        .build();

    app.connect_startup(|app| {
        crate::core::updater::cleanup_old_update_files();
        adw::StyleManager::default().set_color_scheme(adw::ColorScheme::ForceDark);
        gtk::Window::set_default_icon_name(APP_ID);
        app.set_accels_for_action("win.open-folder", &["<Primary>o"]);
        app.set_accels_for_action("win.open-file", &["<Primary><Shift>o"]);
        app.set_accels_for_action("win.show-guide", &["F1"]);
        ensure_dev_icon_theme();
        load_css();
    });

    app.connect_activate(move |app| {
        present_window(app, None);
    });

    app.connect_open(move |app, files, _| {
        let target = files.first().and_then(|f| f.path());
        present_window(app, target);
    });

    // Pass program name + file/folder arguments so GApplication HANDLES_OPEN forwards
    // paths to any existing single-instance window over D-Bus.
    let program_arg = std::env::args()
        .next()
        .unwrap_or_else(|| "iris".to_string());
    let mut gtk_args = Vec::with_capacity(1 + initial_paths.len());
    gtk_args.push(program_arg);
    for p in &initial_paths {
        gtk_args.push(p.to_string_lossy().into_owned());
    }
    let exit_code = app.run_with_args(&gtk_args);
    if exit_code == gtk::glib::ExitCode::SUCCESS {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn present_window(app: &adw::Application, initial_path: Option<PathBuf>) {
    if let Some(existing) = app
        .active_window()
        .or_else(|| app.windows().into_iter().next())
    {
        if let Some(path) = initial_path {
            if let Some(win) = existing.downcast_ref::<IrisWindow>() {
                win.open_path(path);
            }
        }
        existing.present();
        return;
    }

    let win = IrisWindow::new(app, initial_path);
    win.present();
}

fn load_css() {
    let provider = gtk::CssProvider::new();
    provider.load_from_string(STYLE_CSS);
    if let Some(display) = gdk::Display::default() {
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}

fn ensure_dev_icon_theme() {
    let Some(display) = gdk::Display::default() else {
        return;
    };
    let theme = gtk::IconTheme::for_display(&display);
    let need_app_icon = !theme.has_icon(APP_ID);
    let need_funnel_icon = !theme.has_icon("funnel-symbolic");
    if !need_app_icon && !need_funnel_icon {
        return;
    }

    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("XDG_CACHE_HOME")
                .filter(|v| !v.is_empty())
                .map(|p| PathBuf::from(p).join("iris"))
        })
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".cache").join("iris"))
        })
        .or_else(|| {
            std::env::var_os("LOCALAPPDATA")
                .filter(|v| !v.is_empty())
                .map(|p| PathBuf::from(p).join("iris"))
        })
        .map(|d| d.join("iris-dev-icons"));

    let Some(base) = base else {
        return;
    };

    let scalable_dir = base.join("hicolor/scalable/apps");
    let symbolic_dir = base.join("hicolor/symbolic/apps");
    let actions_dir = base.join("hicolor/scalable/actions");
    if std::fs::create_dir_all(&scalable_dir).is_ok()
        && std::fs::create_dir_all(&symbolic_dir).is_ok()
        && std::fs::create_dir_all(&actions_dir).is_ok()
    {
        if need_app_icon {
            let _ = std::fs::write(
                scalable_dir.join("io.github.newtonh725.Iris.svg"),
                DEV_ICON_SCALABLE,
            );
            let _ = std::fs::write(
                symbolic_dir.join("io.github.newtonh725.Iris-symbolic.svg"),
                DEV_ICON_SYMBOLIC,
            );
        }
        if need_funnel_icon {
            let _ = std::fs::write(
                actions_dir.join("funnel-symbolic.svg"),
                FUNNEL_ICON_SYMBOLIC,
            );
        }
        theme.add_search_path(&base);
    }
}
