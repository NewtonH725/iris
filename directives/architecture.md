# Architettura — Iris Core Engine (Fase 1)

## Obiettivo
Fornire un motore Rust ad alte prestazioni (headless e verificabile da CLI) per la scansione di cartelle fotografiche, raggruppamento `RAW+JPG`, estrazione istantanea delle anteprime, decodifica SIMD, rotazione EXIF, calcolo istogramma RGB, caching LRU con pre-fetching predittivo multi-thread e auto-aggiornamento via GitHub Releases.

## Moduli (`src/core/`)
- **`types.rs`**: Modello dati condiviso (`AssetKind`, `PhotoAsset`, `ExifInfo`, `RgbHistogram`, `DecodedImage`) e tipi di errore (`IrisError`) tramite `thiserror`.
- **`scanner.rs`**: Scansione directory (o singolo file -> directory padre), supporto RAW (`raf`, `dng`, `arw`, `nef`, `cr2`, `cr3`, `orf`, `rw2`, `pef`, `srw`, `rwl`, `3fr`) e standard (`jpg`, `jpeg`, `png`, `webp`), raggruppamento case-insensitive per stem in `PhotoAsset` con associazione sidecar `.xmp`, ordinamento naturale (`IMG_2` < `IMG_10`) e per data modifica.
- **`raf_fastpath.rs`**: Lettura diretta dei primi 92 byte dei file Fujifilm `.RAF` (`FUJIFILMCCD-RAW `), estrazione di `jpeg_offset` (`84..88` BE `u32`) e `jpeg_len` (`88..92` BE `u32`), validazione bounds su dimensione reale e verifica marker SOI (`0xFF, 0xD8`). Fallback automatico a `libraw_r` in caso di anomalia.
- **`libraw_ffi.rs`**: Wrapper RAII sicuro (`LibRawHandle`, `LibRawProcessedMem`) sui binding generati da `bindgen` contro `libraw_r`. Estrae il thumbnail embedded (`libraw_unpack_thumb`) se il lato lungo è `>= 800 px`; altrimenti esegue demosaic `half_size = 1`, `use_camera_wb = 1`, `output_bps = 8`.
- **`exif_reader.rs`**: Estrazione metadati EXIF via `kamadak-exif` (fotocamera, lente, focale, equivalente 35mm, tempi, diaframma, ISO, orientamento `1..8`, data scatto) e rilevazione profilo colore (`ColorSpace` tag + marker JPEG APP2 `ICC_PROFILE`).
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
