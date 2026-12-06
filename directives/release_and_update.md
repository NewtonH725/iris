# Release & Auto-Update — SOP

## Convenzioni GitHub Releases
- **Repository**: `NewtonH725/iris`
- **Asset binario**: `iris-linux-x86_64.tar.gz` (contiene `iris` alla radice dell'archivio, più `io.github.newtonh725.Iris.svg` e `io.github.newtonh725.Iris-symbolic.svg`)
- **Checksum**: `iris-linux-x86_64.tar.gz.sha256` (formato standard `sha256sum`: `<hex>  iris-linux-x86_64.tar.gz`)
- **Tag**: `vX.Y.Z` corrispondente a `version = "X.Y.Z"` in `Cargo.toml`.

## Procedura di Release (`execution/prepare_release.py`)
1. Assicurarsi che il working tree Git sia pulito e la versione in `Cargo.toml` sia aggiornata.
2. Eseguire:
   ```bash
   python3 execution/prepare_release.py
   ```
3. Lo script:
   - Esegue `python3 execution/verify_build.py`.
   - Legge `version` da `Cargo.toml`.
   - Impacchetta `target/release/iris` in `.tmp/iris-linux-x86_64.tar.gz`.
   - Calcola `.tmp/iris-linux-x86_64.tar.gz.sha256`.
   - Crea il tag annotato `vX.Y.Z` e lo pubblica con `gh release create`.

## Flusso di Auto-Update in Spazio Utente (`src/core/updater.rs`)
1. `check_for_updates()` interroga `https://api.github.com/repos/NewtonH725/iris/releases/latest` con `User-Agent: iris/<version>` e timeout di 5 secondi.
2. Confronta il tag remoto (`vX.Y.Z` -> `X.Y.Z`) con `env!("CARGO_PKG_VERSION")` tramite `semver::Version`.
3. `download_and_install_update()`:
   - Crea la directory temporanea di staging **nella stessa directory del binario target** (es. `<exe_dir>/.iris-update-staging`) per garantire che `std::fs::rename` avvenga sullo stesso filesystem (evitando errori `EXDEV`).
   - Scarica `iris-linux-x86_64.tar.gz` e `iris-linux-x86_64.tar.gz.sha256`.
   - Verifica lo SHA256 dell'archivio prima di estrarre qualsiasi file; in caso di mismatch elimina lo staging e ritorna errore.
   - Estrae `iris`, imposta permessi `0755` e sostituisce atomicamente il binario corrente via `std::fs::rename`.
4. `restart_current_app()` rilancia il nuovo binario con gli stessi argomenti tramite `std::os::unix::process::CommandExt::exec`.
