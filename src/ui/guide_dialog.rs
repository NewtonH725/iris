use std::cell::Cell;
use std::rc::Rc;

use adw::prelude::*;
use gtk4 as gtk;
use gtk4::{gdk, glib};
use libadwaita as adw;

struct CalloutItem {
    num: &'static str,
    title: &'static str,
    detail: &'static str,
}

struct StepItem {
    text: &'static str,
    keys: &'static [&'static str],
}

struct GuideSection {
    id: &'static str,
    nav_title: &'static str,
    icon_name: &'static str,
    heading: &'static str,
    intro: &'static str,
    image_bytes: Option<&'static [u8]>,
    callouts: &'static [CalloutItem],
    steps: &'static [StepItem],
}

const GUIDE_SECTIONS: &[GuideSection] = &[
    GuideSection {
        id: "overview",
        nav_title: "Panoramica & Navigazione",
        icon_name: "camera-photo-symbolic",
        heading: "Panoramica & Navigazione Veloce",
        intro: "Iris è un visualizzatore RAW nativo per Ubuntu GNOME con motore \"Zero-Demosaic\": legge istantaneamente le anteprime integrate nei file RAW e pre-carica le foto adiacenti in background.",
        image_bytes: Some(include_bytes!("../../assets/guide/01_overview_navigazione.svg")),
        callouts: &[
            CalloutItem {
                num: "1",
                title: "HeaderBar & Info File",
                detail: "Mostra nome file, contatore, badge tipo (RAW+JPG, RAW, JPG) e fattore zoom corrente.",
            },
            CalloutItem {
                num: "2",
                title: "Vista Singola / Griglia",
                detail: "Alterna rapidamente tra la foto singola e la griglia virtualizzata con miniature ridimensionabili.",
            },
            CalloutItem {
                num: "3",
                title: "Filmstrip inferiore",
                detail: "Barra orizzontale sincronizzata per saltare istantaneamente tra gli scatti della sessione.",
            },
        ],
        steps: &[
            StepItem {
                text: "Apri una cartella fotografica o ispeziona un singolo file (oppure trascina file/cartelle nella finestra)",
                keys: &["Ctrl+O", "Ctrl+Shift+O"],
            },
            StepItem {
                text: "Scorri le immagini in avanti/indietro o salta all'inizio/fine",
                keys: &["←", "→", "Spazio", "Home", "Fine"],
            },
            StepItem {
                text: "Attiva/disattiva la Vista Griglia e la Filmstrip inferiore",
                keys: &["G", "B"],
            },
        ],
    },
    GuideSection {
        id: "zoom",
        nav_title: "Zoom, Pan & Fuoco 100%",
        icon_name: "zoom-in-symbolic",
        heading: "Zoom, Pan & Verifica Fuoco 100%",
        intro: "Il canvas GPU renderizza l'immagine a 60+ fps con zoom pixel-accurate (100% = 1:1 sui pixel fisici del display HiDPI) senza ri-decodificare il file dal disco.",
        image_bytes: Some(include_bytes!("../../assets/guide/02_zoom_focus_check.svg")),
        callouts: &[
            CalloutItem {
                num: "1",
                title: "Barra dello Zoom",
                detail: "Cursore logaritmico fluido tra Adatta (Fit) e 800%, pulsanti − / + e badge cliccabile per alternare Fit / 100%.",
            },
            CalloutItem {
                num: "2",
                title: "Focus check 100% al volo",
                detail: "Tieni premuto il tasto sinistro sul punto da ispezionare (160 ms) per zoomare al 100%; rilascia per tornare a Fit.",
            },
            CalloutItem {
                num: "3",
                title: "Readout zoom in HeaderBar",
                detail: "Mostra in tempo reale la percentuale attuale o \"Fit\" accanto al badge del formato.",
            },
        ],
        steps: &[
            StepItem {
                text: "Alterna tra Adatta (Fit) e 100% pixel-accurate sul cursore",
                keys: &["Z", "Doppio click/tap"],
            },
            StepItem {
                text: "Verifica temporanea al 100% sul punto del cursore",
                keys: &["Click/Tap lungo"],
            },
            StepItem {
                text: "Zoom continuo o spostamento (pan) dell'immagine ingrandita",
                keys: &["Rotella", "Pinch", "Trascina"],
            },
        ],
    },
    GuideSection {
        id: "culling",
        nav_title: "Backup-First & Valutazione",
        icon_name: "starred-symbolic",
        heading: "Workflow Backup-First & Modalità Valutativa (.xmp)",
        intro: "Di default Iris adotta il flusso Backup-First: nessuna scrittura .xmp finché non attivi la Modalità valutativa. Premi Spazio (o Swipe Su su touch) per copiare subito nella cartella Target, oppure Backspace (Swipe Giù) per rimuovere il backup.",
        image_bytes: Some(include_bytes!("../../assets/guide/03_culling_xmp.svg")),
        callouts: &[
            CalloutItem {
                num: "1",
                title: "Backup diretto in Target (Spazio / Backspace)",
                detail: "Bordo verde e badge Backup sulle foto copiate in Target; in Griglia la pressione lunga esegue il toggle diretto.",
            },
            CalloutItem {
                num: "2",
                title: "Modalità valutativa opzionale",
                detail: "Attivabile dal menu o da Impostazioni: abilita stelle 0–5, FloatingCullingDock, filtri rating e sidecar .xmp non distruttivi.",
            },
            CalloutItem {
                num: "3",
                title: "Coppie RAW + JPG",
                detail: "Le operazioni di backup e cestinamento agiscono in modo sincronizzato su RAW e JPG abbinato.",
            },
        ],
        steps: &[
            StepItem {
                text: "Copia in Target o rimuovi il backup dalla destinazione Target",
                keys: &["Spazio", "Backspace"],
            },
            StepItem {
                text: "Assegna stelle (1–5) o azzera (0) in Modalità valutativa",
                keys: &["1–5", "0"],
            },
            StepItem {
                text: "Sposta l'asset associato nel Cestino di sistema o annulla l'ultima azione",
                keys: &["Canc", "Ctrl+Z"],
            },
        ],
    },
    GuideSection {
        id: "filter-batch",
        nav_title: "Filtra & Azioni Target",
        icon_name: "funnel-symbolic",
        heading: "Filtra Foto & Azioni Target / Selezionate",
        intro: "In Modalità valutativa puoi filtrare per stelle (Tutte, ★ ≥ 1, ★ ≥ 3, ★ = 5) e copiare in blocco le foto con ★ ≥ 3, mantenendo sempre unite le coppie RAW + JPG + XMP.",
        image_bytes: Some(include_bytes!("../../assets/guide/04_filtri_e_azioni_batch.svg")),
        callouts: &[
            CalloutItem {
                num: "1",
                title: "Filtra foto (icona imbuto)",
                detail: "Disponibile in Modalità valutativa: filtra per Tutte, ★ ≥ 1, ★ ≥ 3 o ★ = 5. Si illumina in giallo quando attivo.",
            },
            CalloutItem {
                num: "2",
                title: "Azioni Target / Selezionate/ (icona copia)",
                detail: "Mostra la cartella Target attiva, gestisce l'inclusione JPG, l'Auto-Advance, il retry delle copie fallite e la copia batch ★ ≥ 3.",
            },
            CalloutItem {
                num: "3",
                title: "Protezione collisioni",
                detail: "Confronto case-insensitive (FAT32/exFAT): salta i file identici già presenti ed evita sovrascritture usando suffissi _1, _2…",
            },
        ],
        steps: &[
            StepItem {
                text: "Copia o sposta la foto corrente nella cartella di destinazione",
                keys: &["Shift+C", "Shift+M"],
            },
            StepItem {
                text: "Annulla l'ultimo trasferimento o cestinamento (fino a 30 azioni)",
                keys: &["Ctrl+Z"],
            },
        ],
    },
    GuideSection {
        id: "menu-settings",
        nav_title: "Impostazioni & Schermo Intero",
        icon_name: "open-menu-symbolic",
        heading: "Impostazioni & Manutenzione e Schermo Intero",
        intro: "Dal menu ad hamburger puoi aprire Impostazioni & Manutenzione per configurare Modalità valutativa, Auto-Advance, copia JPG, auto-hide della barra superiore e pulizia della cache su disco.",
        image_bytes: Some(include_bytes!("../../assets/guide/05_menu_cartella_fullscreen.svg")),
        callouts: &[
            CalloutItem {
                num: "1",
                title: "Impostazioni & Manutenzione…",
                detail: "Gestisci flusso Backup & Target, aggiornamenti automatici e verifica/pulizia della cache miniature su disco.",
            },
            CalloutItem {
                num: "2",
                title: "Auto-hide barra in Fullscreen",
                detail: "Se attivo, in schermo intero la HeaderBar scompare dopo 5 secondi di inutilizzo senza ridimensionare l'immagine.",
            },
            CalloutItem {
                num: "3",
                title: "Richiamo dal bordo superiore",
                detail: "Porta il cursore contro il bordo superiore dello schermo (o fai tap singolo) per far riapparire i controlli.",
            },
        ],
        steps: &[
            StepItem {
                text: "Attiva o esci dalla modalità Schermo intero",
                keys: &["F11", "F", "Esc"],
            },
            StepItem {
                text: "Mostra o nascondi i controlli flottanti inferiori",
                keys: &["Tab"],
            },
            StepItem {
                text: "Controlla aggiornamenti da GitHub Releases dal menu ad hamburger",
                keys: &["Menu"],
            },
        ],
    },
    GuideSection {
        id: "exif",
        nav_title: "Pannello EXIF & Istogramma",
        icon_name: "info-symbolic",
        heading: "Pannello EXIF & Istogramma RGB Live",
        intro: "Il pannello laterale destro mostra in tempo reale l'istogramma RGB + Luminanza e i metadati ottici completi letti direttamente dal file.",
        image_bytes: Some(include_bytes!("../../assets/guide/06_exif_istogramma.svg")),
        callouts: &[
            CalloutItem {
                num: "1",
                title: "Controlli finestra sempre visibili",
                detail: "La HeaderBar resta ancorata sopra il pannello laterale: riduci a icona, tutto schermo e chiudi restano sempre cliccabili.",
            },
            CalloutItem {
                num: "2",
                title: "Istogramma RGB + Luma",
                detail: "Calcolato su griglia a 4 stop con campionamento adattivo ad alte prestazioni.",
            },
            CalloutItem {
                num: "3",
                title: "Metadati ottica & colore",
                detail: "Mostra fotocamera, nome obiettivo pulito, focale eq. 35mm, profilo colore (sRGB, Display P3, Adobe RGB) e sorgente decodifica.",
            },
        ],
        steps: &[
            StepItem {
                text: "Apri o chiudi il pannello EXIF & Istogramma",
                keys: &["I"],
            },
        ],
    },
    GuideSection {
        id: "shortcuts",
        nav_title: "Scorciatoie da Tastiera",
        icon_name: "preferences-desktop-keyboard-shortcuts-symbolic",
        heading: "Riepilogo Completo Scorciatoie",
        intro: "Tutte le scorciatoie da tastiera attive in Iris per lavorare rapidamente su grandi sessioni fotografiche.",
        image_bytes: None,
        callouts: &[],
        steps: &[
            StepItem {
                text: "Apri cartella / Ispeziona singolo file",
                keys: &["Ctrl+O", "Ctrl+Shift+O"],
            },
            StepItem {
                text: "Foto successiva / precedente / prima / ultima",
                keys: &["→", "←", "Home", "Fine"],
            },
            StepItem {
                text: "Alterna Griglia-Singola / Filmstrip / Ordine A–Z↔Z–A / EXIF / Controlli",
                keys: &["G", "B", "S", "I", "Tab"],
            },
            StepItem {
                text: "Dimensione miniature in Vista Griglia",
                keys: &["Ctrl++", "Ctrl+-"],
            },
            StepItem {
                text: "Alterna Adatta (Fit) / 100% pixel-accurate",
                keys: &["Z"],
            },
            StepItem {
                text: "Schermo intero / Esci",
                keys: &["F11 / F", "Esc"],
            },
            StepItem {
                text: "Backup in Target / Rimuovi backup da Target",
                keys: &["Spazio", "Backspace"],
            },
            StepItem {
                text: "Valutazione stelle (1–5) / Azzera (0) in Modalità valutativa",
                keys: &["1–5", "0"],
            },
            StepItem {
                text: "Auto-Advance dopo Backup",
                keys: &["Shift+A"],
            },
            StepItem {
                text: "Copia / Sposta coppia nella cartella Target",
                keys: &["Shift+C", "Shift+M"],
            },
            StepItem {
                text: "Rimuovi copia da Target (con conferma)",
                keys: &["Shift+Canc"],
            },
            StepItem {
                text: "Sposta coppia nel Cestino / Annulla ultima azione",
                keys: &["Canc", "Ctrl+Z"],
            },
            StepItem {
                text: "Apri Guida / Scorciatoie da tastiera",
                keys: &["F1", "? / Ctrl+?"],
            },
        ],
    },
];

/// Presents the interactive multi-section Guide dialog (`adw::Dialog`).
pub fn create_and_present_guide_dialog(parent: &adw::ApplicationWindow) -> adw::Dialog {
    let stack = gtk::Stack::new();
    stack.set_transition_type(gtk::StackTransitionType::Crossfade);
    stack.set_transition_duration(140);
    stack.set_hexpand(true);
    stack.set_vexpand(true);

    let sidebar_list = gtk::ListBox::new();
    sidebar_list.add_css_class("navigation-sidebar");
    sidebar_list.set_selection_mode(gtk::SelectionMode::Single);

    for section in GUIDE_SECTIONS {
        let row_box = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        row_box.set_margin_top(8);
        row_box.set_margin_bottom(8);
        row_box.set_margin_start(8);
        row_box.set_margin_end(8);

        let icon = gtk::Image::from_icon_name(section.icon_name);
        icon.set_pixel_size(16);
        let lbl = gtk::Label::new(Some(section.nav_title));
        lbl.set_xalign(0.0);
        lbl.set_wrap(true);
        lbl.set_wrap_mode(gtk::pango::WrapMode::WordChar);

        row_box.append(&icon);
        row_box.append(&lbl);

        let row = gtk::ListBoxRow::new();
        row.set_child(Some(&row_box));
        sidebar_list.append(&row);

        let page = build_section_page(section);
        stack.add_named(&page, Some(section.id));
    }

    let sidebar_scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .width_request(235)
        .child(&sidebar_list)
        .build();
    sidebar_scroll.add_css_class("iris-guide-sidebar");

    // Footer navigation ("Precedente" / "1 / 7" / "Successiva")
    let prev_btn = gtk::Button::with_label("Precedente");
    prev_btn.add_css_class("flat");
    let next_btn = gtk::Button::with_label("Successiva");
    next_btn.add_css_class("suggested-action");
    let page_indicator = gtk::Label::new(Some("1 / 7"));
    page_indicator.add_css_class("dim-label");
    page_indicator.add_css_class("numeric");

    let footer = gtk::CenterBox::new();
    footer.add_css_class("iris-guide-footer");
    footer.set_margin_top(8);
    footer.set_margin_bottom(10);
    footer.set_margin_start(16);
    footer.set_margin_end(16);
    footer.set_start_widget(Some(&prev_btn));
    footer.set_center_widget(Some(&page_indicator));
    footer.set_end_widget(Some(&next_btn));

    let right_col = gtk::Box::new(gtk::Orientation::Vertical, 0);
    right_col.set_hexpand(true);
    right_col.set_vexpand(true);
    right_col.append(&stack);
    right_col.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    right_col.append(&footer);

    let split_body = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    split_body.set_hexpand(true);
    split_body.set_vexpand(true);
    split_body.append(&sidebar_scroll);
    split_body.append(&gtk::Separator::new(gtk::Orientation::Vertical));
    split_body.append(&right_col);

    let current_idx = Rc::new(Cell::new(0usize));

    let sync_ui = {
        let stack_c = stack.clone();
        let list_c = sidebar_list.clone();
        let prev_c = prev_btn.clone();
        let next_c = next_btn.clone();
        let ind_c = page_indicator.clone();
        let idx_c = Rc::clone(&current_idx);
        move |target: usize| {
            let clamped = target.min(GUIDE_SECTIONS.len().saturating_sub(1));
            idx_c.set(clamped);
            let sec = &GUIDE_SECTIONS[clamped];
            stack_c.set_visible_child_name(sec.id);
            if let Some(row) = list_c.row_at_index(clamped as i32) {
                if list_c.selected_row().as_ref() != Some(&row) {
                    list_c.select_row(Some(&row));
                }
            }
            prev_c.set_sensitive(clamped > 0);
            next_c.set_sensitive(clamped + 1 < GUIDE_SECTIONS.len());
            ind_c.set_text(&format!("{} / {}", clamped + 1, GUIDE_SECTIONS.len()));
        }
    };

    let sync_row = sync_ui.clone();
    sidebar_list.connect_row_selected(move |_, row_opt| {
        if let Some(row) = row_opt {
            let idx = row.index().max(0) as usize;
            sync_row(idx);
        }
    });

    let sync_prev = sync_ui.clone();
    let idx_prev = Rc::clone(&current_idx);
    prev_btn.connect_clicked(move |_| {
        let cur = idx_prev.get();
        if cur > 0 {
            sync_prev(cur - 1);
        }
    });

    let sync_next = sync_ui.clone();
    let idx_next = Rc::clone(&current_idx);
    next_btn.connect_clicked(move |_| {
        let cur = idx_next.get();
        if cur + 1 < GUIDE_SECTIONS.len() {
            sync_next(cur + 1);
        }
    });

    sync_ui(0);

    let header = adw::HeaderBar::new();
    let toolbar_view = adw::ToolbarView::new();
    toolbar_view.add_top_bar(&header);
    toolbar_view.set_content(Some(&split_body));

    let dialog = adw::Dialog::builder()
        .title("Guida a Iris")
        .content_width(900)
        .content_height(650)
        .child(&toolbar_view)
        .build();
    dialog.present(Some(parent));
    dialog
}

fn build_section_page(section: &GuideSection) -> gtk::ScrolledWindow {
    let vbox = gtk::Box::new(gtk::Orientation::Vertical, 14);
    vbox.set_margin_top(20);
    vbox.set_margin_bottom(22);
    vbox.set_margin_start(24);
    vbox.set_margin_end(24);

    let title = gtk::Label::new(Some(section.heading));
    title.add_css_class("title-2");
    title.set_xalign(0.0);
    title.set_wrap(true);

    let intro = gtk::Label::new(Some(section.intro));
    intro.add_css_class("dim-label");
    intro.set_xalign(0.0);
    intro.set_wrap(true);

    vbox.append(&title);
    vbox.append(&intro);

    if let Some(svg_bytes) = section.image_bytes {
        let frame = gtk::Box::new(gtk::Orientation::Vertical, 0);
        frame.add_css_class("iris-guide-image-frame");

        let bytes = glib::Bytes::from_static(svg_bytes);
        if let Ok(texture) = gdk::Texture::from_bytes(&bytes) {
            let picture = gtk::Picture::for_paintable(&texture);
            picture.set_content_fit(gtk::ContentFit::Contain);
            picture.set_can_shrink(true);
            picture.set_hexpand(true);
            picture.set_height_request(280);
            frame.append(&picture);
            vbox.append(&frame);
        }
    }

    if !section.callouts.is_empty() {
        let callout_box = gtk::Box::new(gtk::Orientation::Vertical, 8);
        callout_box.add_css_class("iris-guide-card");
        for c in section.callouts {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);

            let badge = gtk::Label::new(Some(c.num));
            badge.add_css_class("iris-guide-callout-num");
            badge.set_valign(gtk::Align::Start);

            let text_col = gtk::Box::new(gtk::Orientation::Vertical, 2);
            let title_lbl = gtk::Label::new(Some(c.title));
            title_lbl.add_css_class("heading");
            title_lbl.set_xalign(0.0);
            title_lbl.set_wrap(true);

            let detail_lbl = gtk::Label::new(Some(c.detail));
            detail_lbl.add_css_class("dim-label");
            detail_lbl.set_xalign(0.0);
            detail_lbl.set_wrap(true);

            text_col.append(&title_lbl);
            text_col.append(&detail_lbl);

            row.append(&badge);
            row.append(&text_col);
            callout_box.append(&row);
        }
        vbox.append(&callout_box);
    }

    if !section.steps.is_empty() {
        let steps_box = gtk::Box::new(gtk::Orientation::Vertical, 8);
        steps_box.add_css_class("iris-guide-card");

        for step in section.steps {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
            row.set_margin_top(2);
            row.set_margin_bottom(2);

            let desc = gtk::Label::new(Some(step.text));
            desc.set_xalign(0.0);
            desc.set_hexpand(true);
            desc.set_wrap(true);
            row.append(&desc);

            let keys_box = gtk::Box::new(gtk::Orientation::Horizontal, 4);
            keys_box.set_valign(gtk::Align::Center);
            for &key in step.keys {
                let kbd = gtk::Label::new(Some(key));
                kbd.add_css_class("iris-kbd");
                keys_box.append(&kbd);
            }
            row.append(&keys_box);
            steps_box.append(&row);
        }
        vbox.append(&steps_box);
    }

    gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .hexpand(true)
        .vexpand(true)
        .child(&vbox)
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guide_sections_assets_are_non_empty_valid_svgs() {
        assert_eq!(GUIDE_SECTIONS.len(), 7);
        for sec in GUIDE_SECTIONS {
            assert!(!sec.nav_title.is_empty());
            assert!(!sec.heading.is_empty());
            if let Some(bytes) = sec.image_bytes {
                let text = std::str::from_utf8(bytes).expect("guide SVG should be UTF-8");
                assert!(text.contains("<svg"), "{} missing <svg>", sec.id);
                assert!(text.contains("</svg>"), "{} missing </svg>", sec.id);
            }
        }
    }
}
