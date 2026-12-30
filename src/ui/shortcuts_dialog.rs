use adw::prelude::*;
use gtk4 as gtk;
use libadwaita as adw;

/// Presents the GNOME-native keyboard shortcuts & gestures dialog (`adw::Dialog` + `adw::PreferencesPage`).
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
    add_shortcut_row(&nav_group, "Apri foto selezionata (in Griglia)", "Return");
    page.add(&nav_group);

    // 2. Zoom & View
    let view_group = adw::PreferencesGroup::builder()
        .title("Zoom &amp; Vista")
        .build();
    add_shortcut_row(&view_group, "Alterna Vista Griglia / Singola", "g");
    add_shortcut_row(&view_group, "Mostra / nascondi Filmstrip", "b");
    add_shortcut_row(&view_group, "Inverti ordine A–Z / Z–A", "s");
    add_shortcut_row(&view_group, "Alterna Adatta / 100%", "z");
    add_shortcut_row(&view_group, "Pannello EXIF & Istogramma", "i");
    add_shortcut_row(&view_group, "Mostra / nascondi controlli flottanti", "Tab");
    add_shortcut_row(&view_group, "Schermo intero", "F11");
    add_shortcut_row(
        &view_group,
        "Dimensione miniature (Griglia)",
        "<Control>plus",
    );
    page.add(&view_group);

    // 3. Backup-First & Valutazione
    let cull_group = adw::PreferencesGroup::builder()
        .title("Backup &amp; Valutazione")
        .build();
    add_shortcut_row(
        &cull_group,
        "Copia foto corrente nella cartella Backup",
        "space",
    );
    add_shortcut_row(
        &cull_group,
        "Rimuovi backup dalla cartella Backup",
        "BackSpace",
    );
    add_shortcut_row(
        &cull_group,
        "Assegna stelle 1–5 o azzera 0 (Modalità valutativa)",
        "1",
    );
    add_shortcut_row(&cull_group, "Sposta coppia RAW+JPG nel Cestino", "Delete");
    add_shortcut_row(
        &cull_group,
        "Rimuovi copia da Backup (con conferma)",
        "<Shift>Delete",
    );
    add_shortcut_row(&cull_group, "Copia corrente in Backup/", "<Shift>c");
    add_shortcut_row(&cull_group, "Sposta corrente in Backup/", "<Shift>m");
    add_shortcut_row(&cull_group, "Auto-Advance dopo Backup", "<Shift>a");
    add_shortcut_row(&cull_group, "Annulla ultima azione", "<Control>z");
    add_shortcut_row(&cull_group, "Guida interattiva", "F1");
    add_shortcut_row(&cull_group, "Scorciatoie & Gesti", "question");
    page.add(&cull_group);

    // 4. Touch & Mouse Gestures
    let gesture_group = adw::PreferencesGroup::builder()
        .title("Gesti Mouse &amp; Touch")
        .build();
    add_text_row(
        &gesture_group,
        "Doppio click / Doppio tap",
        "Alterna Adatta (Fit) ↔ 100%",
    );
    add_text_row(
        &gesture_group,
        "Pressione prolungata (160 ms) in Fit",
        "Loupe temporanea al 100% con pan",
    );
    add_text_row(
        &gesture_group,
        "Rotella mouse / Pinch",
        "Zoom continuo con snap magnetico a Fit e 100%",
    );
    add_text_row(
        &gesture_group,
        "Swipe Su / Giù (Touch in Fit)",
        "Copia in Backup / Rimuovi da Backup",
    );
    add_text_row(
        &gesture_group,
        "Swipe Sinistra / Destra (Touch in Fit)",
        "Foto successiva / precedente",
    );
    add_text_row(
        &gesture_group,
        "Pressione lunga su card (Griglia)",
        "Toggle diretto copia / rimozione Backup",
    );
    page.add(&gesture_group);

    let header = adw::HeaderBar::new();
    let toolbar_view = adw::ToolbarView::new();
    toolbar_view.add_top_bar(&header);
    toolbar_view.set_content(Some(&page));

    let dialog = adw::Dialog::builder()
        .title("Scorciatoie & Gesti")
        .content_width(520)
        .content_height(660)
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

fn add_text_row(group: &adw::PreferencesGroup, title: &str, detail: &str) {
    let row = adw::ActionRow::builder()
        .title(title)
        .subtitle(detail)
        .use_markup(false)
        .build();
    group.add(&row);
}
