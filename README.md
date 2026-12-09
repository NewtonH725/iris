# Iris

**Visualizzatore RAW nativo e strumento di culling ultra-veloce per Ubuntu (GNOME) e Windows 11.**

Progettato in Rust + GTK4 + Libadwaita per sfogliare cartelle da centinaia di file `RAW+JPG`, verificare la messa a fuoco al 100% con latenza zero e fare culling non distruttivo con sidecar `.xmp` standard.

## Funzionalità principali
- **Aperture istantanee**: fast-path diretto su header Fujifilm `.RAF` + FFI thread-safe su `libraw_r` (con supporto path Unicode UTF-16 su Windows) + decodifica JPEG SIMD (`zune-jpeg`).
- **Canvas GPU**: rendering diretto via `gdk::MemoryTexture`, zoom pixel-accurate HiDPI-aware, **Press-and-Hold** al 100% centrato sul cursore, rotellina e pinch-to-zoom.
- **Coppie `RAW + JPG + XMP` sincronizzate**: raggruppamento automatico, ispezione EXIF + istogramma RGB live, pillola dati di scatto e stelle cliccabili.
- **Griglia virtualizzata & Filmstrip**: `gtk::GridView` + `gtk::ListView` con cache LRU multi-thread e pre-fetching predittivo.
- **Culling non distruttivo**: flag Pick/Reject (`digiKam:PickLabel`), stelle (`xmp:Rating`) compatibili con Lightroom/Darktable/digiKam, Cestino di sistema (FreeDesktop / Windows Recycle Bin), copia/spostamento in `Selezionate/` e Undo (`Ctrl+Z`).
- **Auto-updater integrato**: controllo silenzioso all'avvio su GitHub Releases con verifica obbligatoria SHA256 e installazione in-place (sostituzione atomica su Ubuntu, installer silenzioso `Iris-Setup-x86_64.exe` su Windows 11).

## Installazione Windows 11 (x86_64)
Scarica ed esegui **`Iris-Setup-x86_64.exe`** dalla pagina [GitHub Releases](https://github.com/NewtonH725/iris/releases/latest):
- Installazione in spazio utente (`%LOCALAPPDATA%\Programs\Iris`) senza popup UAC.
- Registrazione in *Impostazioni -> App installate*, collegamento nel Menu Start e associazioni file RAW (`.raf`, `.dng`, `.arw`, `.nef`, `.cr2`, `.cr3`, `.orf`, `.rw2`, `.pef`, `.srw`) senza modificare i predefiniti JPEG/PNG.
- Aggiornamenti automatici in-place e disinstallatore nativo inclusi.

## Prerequisiti Ubuntu 24.04+
```bash
sudo apt update
sudo apt install -y build-essential pkg-config libgtk-4-dev libadwaita-1-dev libraw-dev libclang-dev
```

## Installazione locale Ubuntu (senza `sudo`)
```bash
python3 execution/install_local.py
```
L'installer compila in `--release`, installa binario, icone Adwaita e `.desktop` in `~/.local/` e registra Iris come visualizzatore predefinito per i file RAW in Nautilus (usa `--no-default-raw` per saltare l'associazione MIME).

Per disinstallare:
```bash
python3 execution/uninstall_local.py
```

## Scorciatoie principali
| Tasto | Azione |
| --- | --- |
| `Destra` / `Sinistra` | Foto successiva / precedente |
| `G` | Alterna Vista Griglia / Singola |
| `B` | Mostra / nascondi Filmstrip |
| `Z` / Click | Alterna Adatta / Zoom 100% |
| Hold click sinistro | Anteprima 100% temporanea sul cursore |
| `I` / `Tab` | Pannello EXIF+Istogramma / Pillola dati |
| `F11` / `F` | Schermo intero borderless |
| `P` / `X` / `U` | Picked (+ copia Target) / Scartata / Rimuovi flag |
| `0`–`5` | Stelle (`0` azzera) |
| `Canc` / `Shift+Canc` | Sposta coppia nel Cestino / Rimuovi copia dal Target |
| `Q` / `Shift+A` | Modalità Quick Cull / Auto-Advance dopo Pick |
| `Shift+C` / `Shift+M` | Copia / Sposta coppia in `Selezionate/` o Target |
| `Ctrl+Z` | Annulla ultima azione |
| `?` | Finestra completa scorciatoie |
