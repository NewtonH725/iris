# Installazione Locale Ubuntu — SOP

## Obiettivo
Installare `iris` in spazio utente (`~/.local/`) senza richiedere `sudo`, registrando l'icona Adwaita, la voce nel menu applicazioni GNOME e l'apertura diretta dei file RAW da Nautilus.

## Installazione (`execution/install_local.py`)
```bash
python3 execution/install_local.py
```

Opzioni disponibili:
- `--skip-build`: salta `cargo build --release` e usa `target/release/iris` già compilato.
- `--no-default-raw`: installa il file `.desktop` ("Apri con") senza impostare Iris come visualizzatore predefinito per i file RAW (di default `--set-default-raw` è attivo e registra solo i MIME RAW, lasciando invariato il visualizzatore di sistema per JPEG/PNG).

Percorsi installati:
- Binario: `~/.local/bin/iris`
- Icone: `~/.local/share/icons/hicolor/scalable/apps/io.github.newtonh725.Iris.svg` e `~/.local/share/icons/hicolor/symbolic/apps/io.github.newtonh725.Iris-symbolic.svg`
- Desktop entry: `~/.local/share/applications/io.github.newtonh725.Iris.desktop`

## Disinstallazione (`execution/uninstall_local.py`)
```bash
python3 execution/uninstall_local.py
```
Aggiungere `--purge-config` per rimuovere anche `~/.config/iris/config.json`.
