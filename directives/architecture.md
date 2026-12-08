# Architettura — Iris Core Engine (Fase 1)

## Obiettivo
Fornire un motore Rust ad alte prestazioni (headless e verificabile da CLI) per la scansione di cartelle fotografiche, raggruppamento `RAW+JPG`, estrazione istantanea delle anteprime, decodifica SIMD, rotazione EXIF, calcolo istogramma RGB, caching LRU con pre-fetching predittivo multi-thread e auto-aggiornamento via GitHub Releases.

## Moduli (`src/core/`)
- **`types.rs`**: Modello dati condiviso (`AssetKind`, `PhotoAsset`, `ExifInfo`, `RgbHistogram`, `DecodedImage`) e tipi di errore (`IrisError`) tramite `thiserror`.
- **`scanner.rs`**: Scansione directory (o singolo file -> directory padre), supporto RAW (`raf`, `dng`, `arw`, `nef`, `cr2`, `cr3`, `orf`, `rw2`, `pef`, `srw`, `rwl`, `3fr`) e standard (`jpg`, `jpeg`, `png`, `webp`), raggruppamento case-insensitive per stem in `PhotoAsset` con associazione sidecar `.xmp`, ordinamento naturale (`IMG_2` < `IMG_10`) e per data modifica.
- **`raf_fastpath.rs`**: Lettura diretta dei primi 92 byte dei file Fujifilm `.RAF` (`FUJIFILMCCD-RAW `), estrazione di `jpeg_offset` (`84..88` BE `u32`) e `jpeg_len` (`88..92` BE `u32`), validazione bounds su dimensione reale e verifica marker SOI (`0xFF, 0xD8`). Fallback automatico a `libraw_r` in caso di anomalia.
- **`libraw_ffi.rs`**: Wrapper RAII sicuro (`LibRawHandle`, `LibRawProcessedMem`) sui binding generati da `bindgen` contro `libraw_r`. Estrae il thumbnail embedded (`libraw_unpack_thumb`) se il lato lungo è `>= 800 px`; altrimenti esegue demosaic `half_size = 1`, `use_camera_wb = 1`, `output_bps = 8`.
- **`exif_reader.rs`**: Estrazione metadati EXIF via `kamadak-exif` (fotocamera, lente, focale, equivalente 35mm, tempi, diaframma, ISO, orientamento `1..8`, data scatto) con helper `extract_clean_exif_string` per sanificare i tag `Value::Ascii` a lunghezza fissa con padding `NUL` (`\0`) o byte residui post-NUL (es. lenti Viltrox/Fujifilm), e rilevazione profilo colore (`ColorSpace` tag + marker JPEG APP2 `ICC_PROFILE`).
- **`decoder.rs`**: Pipeline unificata:
  1. Priorità sorgente: `jpg_path` -> `raf_fastpath` -> `libraw_ffi`.
  2. Decodifica JPEG in `RGBA8` tramite `zune-jpeg` (o `image` per PNG/WebP/RGB raw).
  3. Rotazione/flip EXIF (`2..8`) in RAM.
  4. Calcolo `RgbHistogram` adattivo.
  5. `decode_thumbnail(asset, max_edge)` con `fast_image_resize` per miniature nitide.
- **`histogram.rs`**: Calcolo istogramma RGB + Luma (Rec.709) con campionamento adattivo (~150k pixel) in `< 1 ms` e normalizzazione `[0.0, 1.0]` per il rendering UI.
- **`cache.rs`**: Doppia cache LRU thread-safe (`FullPreview` default 768 MB, `Thumbnail` default 128 MB) con pool di worker dedicati, coda a priorità, `request_epoch: AtomicU64` per annullamento immediato dei job obsoleti durante lo scorrimento veloce, e pre-fetching predittivo di `N+1, N+2, N+3, N-1, N-2`.
- **`updater.rs`**: Controllo asincrono/non bloccante su GitHub Releases (`NewtonH725/iris`), confronto SemVer, download in directory staging nello stesso filesystem del binario target, verifica obbligatoria SHA256, sostituzione atomica con `rename` e riavvio pulito via `exec`.

## Vincoli di Sicurezza e Affidabilità
- Nessun `unwrap()` o `expect()` nei percorsi di I/O, decodifica o rete.
- `LibRawHandle` è `!Send` / `!Sync` concettualmente: ogni thread worker istanzia e distrugge il proprio handle `libraw_r` localmente.

## Architettura UI GNOME Nativa (`src/ui/` — Fase 2)
- **`app.rs` & `style.css`**: Inizializzazione `adw::Application` (`io.github.newtonh725.Iris`) con `ApplicationFlags::HANDLES_OPEN`, tema scuro forzato (`adw::ColorScheme::ForceDark`), sfondo neutro `#121212` e superfici `#1c1c1e` caricate via `gtk::CssProvider`.
  - **Design System & Accenti Gialli (Single Source of Truth)**: Palette accenti estratta dall'icona di RAW Manager (`#FFC107` accento principale, `#FFB300` stop secondario/hover, `#121212` testo/icone ad alto contrasto su giallo pieno; definiti tramite `--accent-bg-color`/`--accent-color` e `@define-color`). Superfici neutre (`#121212`, `#1c1c1e`) e colori semantici di culling (`Pick` `#22c55e`, `Rejected` `#ef4444`) restano invariati per non alterare la percezione cromatica delle foto RAW.
- **`canvas.rs` (`IrisCanvas`)**: Custom `gtk::Widget` (subclass `WidgetImpl`) che carica `DecodedImage` in `gdk::MemoryTexture` (`R8g8b8a8`) e disegna direttamente su GPU in `snapshot()` tramite `append_scaled_texture` (`Trilinear` in riduzione, `Linear` ≤ 200%, `Nearest` > 200%). Gestisce zoom pixel-accurate (`scale == 1.0` = 100% nativo HiDPI-aware), press-and-hold (`160 ms`) per verifica fuoco al 100% centrata sul cursore, click toggle `Fit`/`100%`, pan con clamping, scroll wheel, pinch touchpad (`GestureZoom`) e ri-clamping/notifica su resize (`size_allocate`). Espone `ZoomState`, `zoom_factor()`, `fit_scale()`, `min_zoom()`, `max_zoom()`, `set_zoom_centered()`, `set_zoom_from_ui()`, `toggle_fit_100_centered()` e `connect_zoom_changed()`.
- **`zoom_bar.rs` (`IrisZoomBar`)**: Barra dello zoom compatta in overlay nell'angolo inferiore destro (`gtk::Box` orizzontale con `-`, `gtk::Scale` normalizzato `0.0..=1.0`, `+` e bottone percentuale `tabular-nums` con larghezza fissa `width-chars = 5` che alterna `Fit` / `100%`). Usa mappatura logaritmica `zoom = min_zoom * (max_zoom / min_zoom)^t` tra `Fit` (`fit_scale`) e `max_zoom` (`800%`), sincronizzazione bidirezionale protetta dai guard `is_syncing_from_canvas` e `is_updating_from_slider`, e `set_focusable(false)` su tutti i controlli per non sottrarre focus alle scorciatoie di culling. In `window.rs`, `connect_get_child_position` evita sovrapposizioni tra pillola EXIF centrata e barra zoom su finestre strette.
- **`histogram_widget.rs` (`HistogramWidget`)**: `gtk::DrawingArea` (~110 px) con griglia a 4 stop e curve RGB semitrasparenti + luminanza bianca scalate sul picco normalizzato.
- **`exif_panel.rs` (`ExifPanel`)**: Sidebar destra in `adw::OverlaySplitView` con Istogramma RGB, Esposizione & Ottica, File & Colore, più formatters per i badge (`RAW+JPG`, `RAW`, `JPG`) e la pillola floating inferiore.
- **`window.rs` (`IrisWindow`)**: `adw::ApplicationWindow` con `ToastOverlay` -> `adw::ToolbarView` (`root_toolbar_view`, `extend_content_to_top_edge = true`, `top_bar`: `adw::HeaderBar` unica con `WindowControls` sempre visibili e cliccabili al di sopra di entrambi i pannelli) -> `OverlaySplitView` (`content`: `gtk::Stack` con `empty`, `single` + `gtk::Overlay` inferiore/frecce/spinner, `grid`; `sidebar`: `ExifPanel` con margine superiore `58 px` sotto la `HeaderBar`). Tutta la decodifica e scansione gira su thread worker (`rayon` / `std::thread`) comunicando con il `MainContext` GTK via `async-channel` e `request_epoch`. Supporta Drag & Drop (`gio::File`), `gtk::FileDialog`, scorciatoie (`Destra`/`Sinistra`, `Z`/`1`, `I`, `Tab`, `F11`/`F`/`Esc`, `Ctrl+O`) e fullscreen borderless con auto-hide chrome/cursore dopo 2.0 s di inattività.
- **`update_dialog.rs`**: Controllo asincrono all'avvio su GitHub Releases; se presente una nuova versione mostra `adw::AlertDialog` con note di rilascio, dialogo di avanzamento (`gtk::ProgressBar`) e riavvio automatico via `restart_current_app()`.

## Culling, Sidecar `.xmp` & Griglia Virtualizzata (Fase 3)
- **Schema `.xmp` (`src/core/xmp.rs`)**: Compatibile con Lightroom, Darktable e digiKam:
  - `xmp:Rating` (`0..5`) per le stelle.
  - `digiKam:PickLabel` (`0` = None, `1` = Rejected, `3` = Picked) per i flag, indipendenti dalle stelle.
  - Scrittura **non distruttiva** (preserva `crs:*`, `darktable:*`, ecc.) e **atomica** (file temporaneo nella stessa directory + `std::fs::rename`).
- **Azioni Culling & Undo (`src/core/culling.rs`)**:
  - Tutte le operazioni agiscono sull'intera coppia `RAW + JPG + XMP` (`PhotoAsset::all_associated_paths()`).
  - Cestinamento sicuro esclusivamente tramite specifica FreeDesktop Trash (`trash::delete_all` / `trash::os_limited::restore_all`), mai `remove_file`.
  - Copia/spostamento in `<cartella>/Selezionate/` oppure nella cartella personalizzata configurata dall'utente (`resolve_selected_target_dir` + `copy_to_target_dir`/`move_to_target_dir`) con guardia anti-sovrascrittura se la destinazione coincide con la cartella sorgente, e gestione collisioni (salto se identico per dimensione, altrimenti suffisso `_N`).
  - `UndoManager` (ultime 30 azioni): `MetadataChange`, `Trashed`, `CopiedToSelected`, `MovedToSelected`.
- **Pipeline Reattiva GTK4 (`photo_object.rs`, `grid_view.rs`, `filmstrip.rs`)**:
  - `gio::ListStore` (`PhotoObject`) → `gtk::CustomFilter` + `gtk::FilterListModel` → `gtk::SingleSelection` condiviso tra Vista Singola, Filmstrip (`gtk::Revealer` + `ListView` orizzontale) e Griglia (`gtk::GridView`).
  - Virtualizzazione reale in `SignalListItemFactory` con disconnessione dei signal handler in `unbind`.
- **Scorciatoie Culling**: `G` (Griglia/Singola), `B` (Filmstrip), `P` (Picked), `X` (Rejected), `U` (Unflag), `0`–`5` (Stelle), `Canc` (Cestino), `Shift+C` / `Shift+M` (Copia/Sposta in `Selezionate/`), `Ctrl+Z` (Undo), `Ctrl +/-` (Dimensione miniature `140..320 px`).

## Preferenze Utente & Packaging GNOME (Fase 4)
- **Preferenze (`src/core/config.rs`)**: `AppConfig` salvato atomicamente in `~/.config/iris/config.json` (`window_width`, `window_height`, `is_maximized`, `exif_panel_open`, `filmstrip_open`, `grid_thumb_size`, `check_updates_on_startup`, `selected_target_dir`, `auto_hide_headerbar_fullscreen` opzionali e retrocompatibili con `#[serde(default)]`).
- **Menu, Icone Azioni, Auto-Hide Fullscreen & Guida (`guide_dialog.rs`, `shortcuts_dialog.rs`, `window.rs`, `app.rs`)**:
  - Menu applicazione basato su `gio::Menu` e `gio::SimpleAction` (`win.open-folder`, `win.select-selected-folder`, `win.auto-hide-headerbar-fullscreen` stateful con segno di spunta, `win.show-guide` con acceleratore `F1`, `win.show-shortcuts`, `win.check-updates`, `win.show-about`).
  - **Auto-hide HeaderBar in Fullscreen**: se `auto_hide_headerbar_fullscreen` è attivo e la finestra è in fullscreen, `adw::ToolbarView::set_reveal_top_bars(false)` nasconde la `HeaderBar` dopo `5s` di inutilizzo (pausato su hover nella barra o popover aperti); avvicinando il puntatore al bordo superiore (`y <= 6.0 px`, catturato in `PropagationPhase::Capture`) la barra riappare subito sopra canvas e pannello EXIF. Con opzione disattivata o fuori dal fullscreen, la `HeaderBar` resta sempre visibile.
  - **Guida Interattiva (`guide_dialog.rs` + `assets/guide/*.svg`)**: `adw::Dialog` multi-sezione (`Panoramica & Navigazione`, `Zoom, Pan & Fuoco 100%`, `Culling & Sidecar .xmp`, `Filtra & Azioni Selezionate`, `Cartella & Schermo Intero`, `Pannello EXIF & Istogramma`, `Scorciatoie da Tastiera`) con navigazione `ListBox` + `Precedente`/`Successiva` e 6 illustrazioni SVG vettoriali `800x500` embedded via `include_bytes!` (sostituibili con screenshot reali mantenendo i nomi in `assets/guide/`).
  - Nella `HeaderBar`, **Filtra foto** usa `funnel-symbolic` (con SVG `16x16` embedded in `packaging/funnel-symbolic.svg` e fallback automatico su `IconTheme` in `hicolor/scalable/actions/` contro `image-missing` su Ubuntu, evidenziato con `.iris-filter-active` in `#FFC107` quando attivo) e **Azioni Selezionate** usa `edit-copy-symbolic`.
- **Icone & Desktop (`packaging/`)**: `io.github.newtonh725.Iris.svg` (occhio geometrico Adwaita con iride composto dal diaframma vettoriale `camera_rounded` estratto da RAW Manager in `#FFC107`/`#FFB300` su alloggiamento `#181818`), `io.github.newtonh725.Iris-symbolic.svg`, `funnel-symbolic.svg` + `.desktop.in` con `StartupWMClass=io.github.newtonh725.Iris` e fallback `IconTheme` embedded per esecuzione da sviluppo (`cargo run`).

