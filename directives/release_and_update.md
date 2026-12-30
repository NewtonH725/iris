# Release & Auto-Update — SOP

## Convenzioni GitHub Releases
- **Repository**: `NewtonH725/iris`
- **Asset Linux**:
  - `iris-linux-x86_64.tar.gz` (contiene `iris` alla radice dell'archivio, `VERSION`, più `io.github.newtonh725.Iris.svg` e `io.github.newtonh725.Iris-symbolic.svg`)
  - `iris-linux-x86_64.tar.gz.sha256` (formato standard `<hex>  iris-linux-x86_64.tar.gz`)
  - `iris-linux-x86_64.tar.gz.minisig` (firma crittografica Ed25519 Minisign generata in CI quando `MINISIGN_SECRET_KEY` è configurato)
- **Asset Windows 11 (nessuna versione portable `.zip`)**:
  - `Iris-Setup-x86_64.exe` (installer nativo Inno Setup 6 con runtime GTK4/Libadwaita/LibRaw UCRT64 completo)
  - `Iris-Setup-x86_64.exe.sha256` (formato standard `<hex>  Iris-Setup-x86_64.exe`)
  - `Iris-Setup-x86_64.exe.minisig` (firma crittografica Ed25519 Minisign generata in CI quando `MINISIGN_SECRET_KEY` è configurato)
- **Tag**: `vX.Y.Z` corrispondente a `version = "X.Y.Z"` in `Cargo.toml`.

## Procedura di Release Multi-Piattaforma (`execution/prepare_release.py` + GitHub Actions)
1. Assicurarsi che il working tree Git sia pulito, la versione in `Cargo.toml` sia aggiornata e che `CHANGELOG.md` contenga la sezione `## vX.Y.Z` (3–5 punti elenco sintetici in italiano, testo semplice senza Markdown rumoroso, usati sia su GitHub Releases sia nel dialogo di aggiornamento in-app).
2. Eseguire:
   ```bash
   python3 execution/prepare_release.py
   ```
3. Lo script:
   - Esegue `python3 execution/verify_build.py` in locale.
   - Legge `version` da `Cargo.toml`.
   - Crea il tag annotato `vX.Y.Z` e fa push di `origin main` e `origin vX.Y.Z`.
4. Il workflow `.github/workflows/release.yml`:
   - **`build-linux` (`ubuntu-24.04`)**: verifica e compila `iris-linux-x86_64.tar.gz` + `.sha256`.
   - **`build-windows` (`windows-latest`, MSYS2 `UCRT64`)**: genera `packaging/io.github.newtonh725.Iris.ico`, esegue `cargo test` e `cargo build --release`, raccoglie le DLL UCRT64 con `ntldd -R` (su `iris.exe`, helper e loader `gdk-pixbuf`), rigenera `loaders.cache`, compila schemi GLib e icone in `.tmp/win-staging/` e compila `packaging/iris.iss` con `ISCC.exe` generando `.tmp/Iris-Setup-x86_64.exe` + `.sha256`.
   - **`publish-release`**: allega alla GitHub Release esclusivamente i 4 asset ufficiali (2 Linux + 2 Windows).
5. Per la vecchia modalità di rilascio locale solo Linux, è disponibile il flag `python3 execution/prepare_release.py --local-only`.

## Flusso di Auto-Update in Spazio Utente (`src/core/updater.rs`)
1. All'avvio della GUI (`src/ui/app.rs`), `cleanup_old_update_files()` rimuove eventuali installer residui in `%TEMP%\iris-update*` (Windows).
2. Se `config.check_updates_on_startup == true` (default `true` su Linux e Windows), `check_for_updates()` interroga in background `https://api.github.com/repos/NewtonH725/iris/releases/latest` con `User-Agent: iris/<version>` e timeout di 5 secondi, confrontando i tag SemVer, validando che tutti gli URL siano `https://` su host GitHub ufficiali (`github.com` / `*.githubusercontent.com`) e selezionando l'asset OS-specifico.
3. `download_and_install_update_with_progress()` gira su thread worker senza bloccare il Main Thread GTK (con cap massimo 200 MiB sui binari e 16 KiB sui checksum/firme, ri-validazione URL post-redirect, e verifica `entry_type().is_file()` sull'archivio `.tar.gz`):
   - **Verifica crittografica**: verifica obbligatoriamente SHA256; quando `RELEASE_SIGNING_PUBLIC_KEY` è configurata in `src/core/updater.rs`, verifica obbligatoriamente anche la firma Ed25519 `.minisig` tramite `minisign-verify` (eliminando il file scaricato in caso di mismatch).
   - **Linux**: scarica `.tar.gz` + `.sha256` (+ `.minisig`) in `<exe_dir>/.iris-update-staging-<pid>` (`0700`), verifica SHA256/Ed25519, estrae `iris` (`0755`), sostituisce atomicamente con `std::fs::rename`, aggiorna `X-Iris-Version` nel `.desktop` locale se presente e riavvia via `CommandExt::exec`.
   - **Windows**: scarica `Iris-Setup-x86_64.exe` + `.sha256` (+ `.minisig`) in `%TEMP%\iris-update-<pid>\`, verifica SHA256/Ed25519 (cancellando il file scaricato in caso di mismatch), avvia `Iris-Setup-x86_64.exe` con processo distaccato (`DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP`) e parametri `/SILENT /NOCANCEL /SP- /CLOSEAPPLICATIONS /FORCECLOSEAPPLICATIONS /NORESTART /AUTOUPDATE=1 /LOG=%TEMP%\iris-update.log`, quindi chiude l'istanza corrente (`app.quit()` / `std::process::exit(0)`) così l'installer aggiorna i file e rilancia automaticamente la nuova versione di `iris.exe`.

## Hardening CI/CD (`.github/workflows/release.yml`)
- Tutte le GitHub Actions sono pinnate al commit SHA completo (40 caratteri).
- Il workflow usa `permissions: contents: read` a livello globale e concede `permissions: contents: write` esclusivamente al job `publish-release`.
