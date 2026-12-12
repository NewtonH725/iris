# Build & Test — SOP

## Prerequisiti di Sistema (Ubuntu / Debian)
Prima di compilare il progetto o eseguire i test, assicurarsi che siano installati i pacchetti di sviluppo necessari:

```bash
sudo apt update
sudo apt install -y build-essential pkg-config libgtk-4-dev libadwaita-1-dev libraw-dev libclang-dev
```

Verifica rapida tramite `pkg-config`:
```bash
pkg-config --modversion libraw_r gtk4 libadwaita-1
```

Componenti Rust richiesti:
```bash
rustup component add rustfmt clippy
```

## Verifica Deterministica (Livello 3)
Eseguire sempre lo script di verifica prima di ogni commit o release:

```bash
python3 execution/verify_build.py
```

Lo script esegue in sequenza e fallisce al primo errore:
1. `cargo fmt --check`
2. `cargo clippy --all-targets -- -D warnings`
3. `cargo test`
4. `cargo build --release`

## Benchmark & Test CLI
- Benchmark core su una cartella di immagini (RAW/JPG):
  ```bash
  ./target/release/iris --bench /percorso/cartella/foto
  ```
- Verifica controllo aggiornamenti GitHub Releases:
  ```bash
  ./target/release/iris --check-update
  ```

## Casi Limite Noti
- Se `cargo` / `rustc` sono installati in `~/.cargo/bin` e non presenti nel `PATH` non interattivo, `execution/verify_build.py` aggiunge automaticamente `~/.cargo/bin` al `PATH` di esecuzione.
- `bindgen` richiede `libclang-dev` e `libraw-dev` installati per trovare `libraw/libraw.h`.
- La GUI richiede `gtk4 >= 4.14` (`v4_14`) e `libadwaita-1 >= 1.5` (`v1_5`); i flag CLI (`--bench`, `--check-update`, `--help`, `--version`) vengono gestiti prima di inizializzare GTK e funzionano anche in ambienti headless senza display X11/Wayland (su Windows in release il binario usa `windows_subsystem = "windows"` e aggancia la console padre via `AttachConsole(0xFFFFFFFF)` solo per questi flag).
- I test unitari di `culling`, `xmp`, `disk_cache` e `cache` creano directory temporanee isolate in `std::env::temp_dir()` e le rimuovono al termine; il cestinamento di sistema reale e la directory cache utente (`~/.cache/iris/thumbs` / `%LOCALAPPDATA%\iris\cache\thumbs`) non vengono mai modificati nei test automatici.
- I test di `tiff_fastpath` costruiscono container TIFF sintetici in memoria (`Cursor<Vec<u8>>`) sia Little-Endian (`II`) che Big-Endian (`MM`) con doppia preview e verifica `zune_jpeg::JpegDecoder::decode_headers`.

## Prerequisiti di Sistema (Windows 11 x86_64 — MSYS2 UCRT64)
La build Windows utilizza esclusivamente l'ambiente **MSYS2 `UCRT64`** (mai mischiare ABI `msvc` o `mingw64`):

```bash
pacman -Syu --noconfirm
pacman -S --needed --noconfirm \
  mingw-w64-ucrt-x86_64-rust \
  mingw-w64-ucrt-x86_64-toolchain \
  mingw-w64-ucrt-x86_64-gtk4 \
  mingw-w64-ucrt-x86_64-libadwaita \
  mingw-w64-ucrt-x86_64-libraw \
  mingw-w64-ucrt-x86_64-pkgconf \
  mingw-w64-ucrt-x86_64-clang \
  mingw-w64-ucrt-x86_64-librsvg \
  mingw-w64-ucrt-x86_64-adwaita-icon-theme \
  mingw-w64-ucrt-x86_64-imagemagick \
  mingw-w64-ucrt-x86_64-ntldd
```

Note Windows:
- `build.rs` compila l'icona e i metadati in `iris.exe` tramite `winresource` se `packaging/io.github.newtonh725.Iris.ico` esiste (generata in CI da `packaging/io.github.newtonh725.Iris.svg` via `rsvg-convert` + `magick`).
- `bindgen` richiede `LIBCLANG_PATH=/ucrt64/bin` e include `libraw_open_wfile` per l'apertura Unicode UTF-16 su Windows.
