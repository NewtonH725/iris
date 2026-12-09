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
- Desktop entry: `~/.local/share/applications/io.github.newtonh725.Iris.desktop` (include `X-Iris-Version=<versione>` estratta da `Cargo.toml` e aggiornata anche dall'auto-updater Linux)

## Disinstallazione (`execution/uninstall_local.py`)
```bash
python3 execution/uninstall_local.py
```
Aggiungere `--purge-config` per rimuovere anche `~/.config/iris/config.json`.

---

# Installazione Windows 11 (x86_64) — SOP

## Installer Nativo (`Iris-Setup-x86_64.exe`)
Su Windows non esiste alcuna distribuzione portable (`.zip`): l'unico pacchetto ufficiale è l'installer Inno Setup 6 `Iris-Setup-x86_64.exe` scaricabile dalle GitHub Releases (`NewtonH725/iris`).

- **Installazione in spazio utente (nessun UAC)**: `PrivilegesRequired=lowest` installa in `%LOCALAPPDATA%\Programs\Iris`.
- **Integrazione Windows**:
  - Registrazione in *Impostazioni -> App installate* con disinstallatore nativo `unins000.exe`.
  - Voce nel Menu Start (`Iris`) e collegamento Desktop opzionale (non selezionato di default).
  - Associazioni file RAW opzionali (selezionate di default) in `HKCU\Software\Classes` per `.raf`, `.dng`, `.arw`, `.nef`, `.cr2`, `.cr3`, `.orf`, `.rw2`, `.pef`, `.srw` (`Iris.RawPhoto` + `SupportedTypes` per *"Apri con"*), senza alterare i visualizzatori predefiniti di JPEG/PNG.
- **Preferenze**: salvate in `%APPDATA%\iris\config.json`.
