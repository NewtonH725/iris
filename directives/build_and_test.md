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
- La GUI richiede `gtk4 >= 4.14` (`v4_14`) e `libadwaita-1 >= 1.5` (`v1_5`); i flag CLI (`--bench`, `--check-update`, `--help`, `--version`) vengono gestiti prima di inizializzare GTK e funzionano anche in ambienti headless senza display X11/Wayland.
- I test unitari di `culling` e `xmp` creano directory temporanee in `std::env::temp_dir()` e le rimuovono al termine; il cestinamento FreeDesktop reale non viene invocato nei test automatici per non sporcare il Cestino dell'utente.
