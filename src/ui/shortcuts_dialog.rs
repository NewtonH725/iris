use adw::prelude::*;
use gtk4 as gtk;
use libadwaita as adw;

/// Presents the GNOME-native keyboard shortcuts dialog (`adw::Dialog` + `adw::PreferencesPage`).
pub fn show_shortcuts_dialog(parent: &adw::ApplicationWindow) {
    let page = adw::PreferencesPage::new();

    // 1. Navigation
    let nav_group = adw::PreferencesGroup::builder()
        .title("Navigazione")
        .build();
    add_shortcut_row(&nav_group, "Foto successiva", "Right");
    add_shortcut_row(&nav_group, "Foto precedente", "Left");
    add_shortcut_row(&nav_group, "Prima foto", "Home");
    add_shortcut_row(&nav_group, "Ultima foto", "End");
    add_shortcut_row(&nav_group, "Apri cartella", "<Control>o");
    add_shortcut_row(&nav_group, "Ispeziona singolo file", "<Control><Shift>o");
    page.add(&nav_group);

    // 2. Zoom & View
    let view_group = adw::PreferencesGroup::builder()
        .title("Zoom &amp; Vista")
        .build();
    add_shortcut_row(&view_group, "Alterna Vista Griglia / Singola", "g");
    add_shortcut_row(&view_group, "Mostra / nascondi Filmstrip", "b");
    add_shortcut_row(&view_group, "Alterna Adatta / 100%", "z");
    add_shortcut_row(&view_group, "Pannello EXIF & Istogramma", "i");
    add_shortcut_row(&view_group, "Pillola dati di scatto", "Tab");
    add_shortcut_row(&view_group, "Schermo intero", "F11");
    add_shortcut_row(
        &view_group,
        "Dimensione miniature (Griglia)",
        "<Control>plus",
    );
    page.add(&view_group);

    // 3. Culling & Target / Selezionate
    let cull_group = adw::PreferencesGroup::builder()
        .title("Culling &amp; Target / Selezionate")
        .build();
    add_shortcut_row(&cull_group, "Segna come Picked (+ copia Target)", "p");
    add_shortcut_row(&cull_group, "Segna come Scartata", "x");
    add_shortcut_row(&cull_group, "Rimuovi flag", "u");
    add_shortcut_row(&cull_group, "Assegna stelle (1–5) o azzera (0)", "1");
    add_shortcut_row(&cull_group, "Sposta coppia RAW+JPG nel Cestino", "Delete");
    add_shortcut_row(
        &cull_group,
        "Rimuovi copia da Target (con conferma)",
        "<Shift>Delete",
    );
    add_shortcut_row(&cull_group, "Copia coppia in Selezionate/", "<Shift>c");
    add_shortcut_row(&cull_group, "Sposta coppia in Selezionate/", "<Shift>m");
    add_shortcut_row(&cull_group, "Modalità Quick Cull", "q");
    add_shortcut_row(&cull_group, "Auto-Advance dopo Pick", "<Shift>a");
    add_shortcut_row(&cull_group, "Annulla ultima azione", "<Control>z");
    add_shortcut_row(&cull_group, "Guida interattiva", "F1");
    add_shortcut_row(&cull_group, "Scorciatoie da tastiera", "question");
    page.add(&cull_group);

    let header = adw::HeaderBar::new();
    let toolbar_view = adw::ToolbarView::new();
    toolbar_view.add_top_bar(&header);
    toolbar_view.set_content(Some(&page));

    let dialog = adw::Dialog::builder()
        .title("Scorciatoie da tastiera")
        .content_width(500)
        .content_height(620)
        .child(&toolbar_view)
        .build();
    dialog.present(Some(parent));
}

fn add_shortcut_row(group: &adw::PreferencesGroup, title: &str, accel: &str) {
    let row = adw::ActionRow::builder()
        .title(title)
        .use_markup(false)
        .build();
    let shortcut = gtk::ShortcutLabel::new(accel);
    shortcut.set_valign(gtk::Align::Center);
    row.add_suffix(&shortcut);
    group.add(&row);
}
