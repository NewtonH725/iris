# AGENTS.md — Regole Operative DOE a 3 Livelli (`iris`)

Questo repository segue il framework operativo **DOE (Directives, Orchestration, Execution)** a 3 livelli.

## Livello 1: Directives (`directives/`)
- Le direttive in `directives/` sono **SOP (Standard Operating Procedures) vive** in Markdown.
- Definiscono obiettivi, input, script di esecuzione da utilizzare, output attesi e casi limite.
- **Regola di aggiornamento**: ogni volta che si scoprono nuovi vincoli, errori ricorrenti, dipendenze di sistema o flussi migliori, la direttiva pertinente va aggiornata in modo incrementale. Non sovrascrivere o eliminare arbitrariamente direttive esistenti.

## Livello 2: Orchestration (Agente)
- Prima di eseguire qualsiasi operazione o scrivere nuovi script:
  1. Leggere la direttiva corrispondente in `directives/`.
  2. Verificare gli script già disponibili in `execution/` prima di crearne di nuovi.
- **Loop di Auto-correzione**:
  1. Leggi l'errore o lo stack trace completo.
  2. Correggi lo script o il codice sorgente responsabile.
  3. Riesegui la verifica deterministica (`execution/verify_build.py`).
  4. Aggiorna la direttiva corrispondente con quanto appreso (casi limite, workaround, requisiti).

## Livello 3: Execution (`execution/`)
- Script Python deterministici, ben commentati e testabili per build, verifica, packaging e release.
- Ogni script deve uscire con codice `!= 0` al primo fallimento, senza mascherare errori.

## File Intermedi vs Deliverable
- **File intermedi (`.tmp/`)**: qualsiasi file temporaneo, archivio di staging, log o artefatto rigenerabile deve risiedere in `.tmp/` e **non deve mai essere committato**.
- **Deliverable finali**: il codice sorgente versionato in `src/`, le configurazioni (`Cargo.toml`, `build.rs`), le direttive (`directives/`), gli script (`execution/`) e gli asset pubblicati su GitHub Releases (`NewtonH725/iris`).

## Vincoli Tecnici di Progetto
- **Zero `unwrap()` / `expect()`** nei percorsi di I/O file, decodifica immagine, FFI e rete/auto-updater: propagare sempre gli errori tramite `thiserror`.
- **Thread-safety LibRaw**: usare esclusivamente `libraw_r` (versione reentrant) e non condividere mai `LibRawHandle` tra thread.
- **Auto-update senza `sudo`**: l'aggiornamento automatico opera in spazio utente nella directory del binario corrente con verifica SHA256 obbligatoria e sostituzione atomica (`rename` sullo stesso filesystem).
- **Changelog sintetico obbligatorio**: prima di ogni release, aggiornare `CHANGELOG.md` con una sezione `## vX.Y.Z` contenente 3–5 punti elenco sintetici in italiano (testo semplice, senza link o formattazione Markdown rumorosa).
