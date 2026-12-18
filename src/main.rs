#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
//! Win11 ISO Slipstream
//!
//! Ohne Argumente startet die Oberfläche; sie prüft beim Start, ob es auf GitHub eine neuere
//! Version gibt. `--no-update-check` schaltet das ab. Für Tests und Automatisierung gibt es zusätzlich:
//!
//! ```text
//! win11-iso-slipstream build-iso <Quellordner> <Ziel.iso> [--label NAME] [--efi-noprompt]
//! win11-iso-slipstream run --iso <Quell.iso> --work <Arbeitsordner> [--out <Ziel.iso> --keep 1,6
//!                     [--update <Datei>]... [--netfx3] [--cleanup] [--efi-noprompt] [--label NAME]
//!                     [--media-update [--safe-os <cab>]... [--setup-du <cab>]...] [--boot-2011]]
//! win11-iso-slipstream search --iso <Quell.iso> --work <Arbeitsordner> [--media-update] [--download]
//! ```
//!
//! `run` ohne `--keep` liest die ISO nur ein und listet die Editionen. `--media-update` aktualisiert
//! zusätzlich WinRE, boot.wim und die Setup-Dateien (wie der Schalter „Setup und Wiederherstellung
//! aktualisieren“); `--safe-os` und `--setup-du` nehmen die Dynamic Updates dafür auf. Standard sind
//! wie in der Oberfläche die UEFI-Bootdateien mit 2023-Zertifikat; `--boot-2011` lässt die
//! Bootdateien der Quell-ISO unverändert. Unter Windows ist die
//! Konsolenausgabe des GUI-Programms nicht sichtbar; das Protokoll steht in `protokoll.log`.

mod catalog;
mod dism;
mod dismapi;
mod download;
mod gui;
mod iso;
mod job;
mod paths;
mod secureboot;
mod store;
mod system;
mod update;

use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("build-iso") => cli_build_iso(&args[1..]),
        Some("run") => cli_run(&args[1..]),
        Some("search") => cli_search(&args[1..]),
        // interner Hilfsprozess für die DISM API (siehe dismapi.rs)
        Some(dismapi::HELPER_CMD) => return dismapi::helper_main(&args[1..]),
        Some("--no-update-check") if args.len() == 1 => gui_start(false),
        Some(other) => Err(anyhow::anyhow!("Unbekannter Befehl: {other}")),
        None => gui_start(true),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Fehler: {e:#}");
            ExitCode::FAILURE
        }
    }
}

/// Startvorbereitung für die Oberfläche (Datenordner prüfen, Update-Speicher aufräumen). Ein Fehler
/// erscheint als Meldungsfenster, weil die GUI-exe keine Konsole hat.
fn gui_start(update_check: bool) -> anyhow::Result<()> {
    match paths::startup(&[]) {
        Ok(log) => gui::run(update_check, log),
        Err(e) => {
            gui::show_error(&format!("{e:#}"));
            Err(e)
        }
    }
}

/// Startvorbereitung für `run` und `search` – dieselbe wie in der Oberfläche. `in_use`: die
/// Update-Dateien des Auftrags; sie gelten vor dem Aufräumen des Update-Speichers als genutzt.
fn cli_startup(in_use: &[PathBuf]) -> anyhow::Result<()> {
    for l in paths::startup(in_use)? {
        println!("{l}");
    }
    Ok(())
}

fn cli_build_iso(args: &[String]) -> anyhow::Result<()> {
    let mut positional = Vec::new();
    let mut label = None;
    let mut efi_noprompt = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--label" => label = it.next().cloned(),
            "--efi-noprompt" => efi_noprompt = true,
            _ => positional.push(PathBuf::from(a)),
        }
    }
    let [src, out] = positional.as_slice() else {
        anyhow::bail!("Aufruf: build-iso <Quellordner> <Ziel.iso> [--label NAME] [--efi-noprompt]");
    };
    let opts = iso::IsoOptions {
        volume_label: label.unwrap_or_else(|| "WINDOWS".into()),
        efi_noprompt,
    };
    let mut last = 0u64;
    iso::build_iso(src, out, &opts, &mut |done, total| {
        let pct = done * 100 / total.max(1);
        if pct != last {
            eprint!("\r{pct:3} %");
            last = pct;
        }
        Ok(())
    })?;
    eprintln!("\rFertig: {}", out.display());
    Ok(())
}

/// Führt Einlesen und (optional) Aktualisieren ohne Oberfläche aus – derselbe Ablauf wie in der GUI.
fn cli_run(args: &[String]) -> anyhow::Result<()> {
    let (mut iso_path, mut work, mut out, mut label) = (None, None, None, None);
    let mut keep: Option<Vec<u32>> = None;
    let (mut updates, mut safe_os, mut setup_du) = (Vec::new(), Vec::new(), Vec::new());
    let (mut netfx3, mut cleanup, mut efi_noprompt) = (false, false, false);
    let (mut media_update, mut boot_2023) = (false, true);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut value = || {
            it.next()
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("Wert für {a} fehlt"))
        };
        match a.as_str() {
            "--iso" => iso_path = Some(PathBuf::from(value()?)),
            "--work" => work = Some(PathBuf::from(value()?)),
            "--out" => out = Some(PathBuf::from(value()?)),
            "--label" => label = Some(value()?),
            "--update" => updates.push(PathBuf::from(value()?)),
            "--safe-os" => safe_os.push(PathBuf::from(value()?)),
            "--setup-du" => setup_du.push(PathBuf::from(value()?)),
            "--media-update" => media_update = true,
            "--boot-2011" => boot_2023 = false,
            "--keep" => {
                let list = value()?
                    .split(',')
                    .map(|s| s.trim().parse::<u32>())
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|_| anyhow::anyhow!("--keep erwartet Indexe, z. B. 1,6"))?;
                keep = Some(list);
            }
            "--netfx3" => netfx3 = true,
            "--cleanup" => cleanup = true,
            "--efi-noprompt" => efi_noprompt = true,
            other => anyhow::bail!("Unbekannte Option: {other}"),
        }
    }
    let (Some(source_iso), Some(work_dir)) = (iso_path, work) else {
        anyhow::bail!("--iso und --work sind erforderlich");
    };
    if !media_update && (!safe_os.is_empty() || !setup_du.is_empty()) {
        anyhow::bail!("--safe-os und --setup-du erfordern --media-update");
    }
    // Erst nach der Auswertung: Das Aufräumen des Update-Speichers muss die Dateien des Auftrags
    // kennen (installiert beim Start, einzelne exe beim Einlesen).
    let in_use: Vec<PathBuf> = updates
        .iter()
        .chain(&safe_os)
        .chain(&setup_du)
        .cloned()
        .collect();
    cli_startup(&in_use)?;

    let analysis = run_job(|tx, cancel| {
        job::spawn_analyze(
            job::AnalyzeConfig {
                source_iso: source_iso.clone(),
                work_dir: work_dir.clone(),
                in_use,
            },
            tx,
            cancel,
            Box::new(|| {}),
        )
    })?
    .0
    .ok_or_else(|| anyhow::anyhow!("Einlesen lieferte keine Editionen"))?;
    println!("Editionen in {}:", analysis.image_file);
    for e in &analysis.editions {
        println!("  {:>2}  {}", e.index, e.name);
    }

    let Some(keep_indexes) = keep else {
        return Ok(());
    };
    let Some(output_iso) = out else {
        anyhow::bail!("--out fehlt")
    };
    run_job(|tx, cancel| {
        job::spawn_build(
            job::BuildConfig {
                source_iso,
                work_dir,
                output_iso,
                label: label.unwrap_or(analysis.label.clone()),
                keep_indexes,
                updates,
                netfx3,
                cleanup,
                efi_noprompt,
                media_update,
                boot_2023,
                safe_os,
                setup_du,
            },
            tx,
            cancel,
            Box::new(|| {}),
        )
    })?;
    Ok(())
}

/// Liest die ISO ein, sucht passende Updates im Katalog und lädt sie optional herunter.
fn cli_search(args: &[String]) -> anyhow::Result<()> {
    let (mut iso_path, mut work, mut download, mut media_update) = (None, None, false, false);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--iso" => iso_path = it.next().map(PathBuf::from),
            "--work" => work = it.next().map(PathBuf::from),
            "--download" => download = true,
            "--media-update" => media_update = true,
            other => anyhow::bail!("Unbekannte Option: {other}"),
        }
    }
    let (Some(source_iso), Some(work_dir)) = (iso_path, work) else {
        anyhow::bail!("--iso und --work sind erforderlich");
    };
    cli_startup(&[])?;
    let (analysis, _) = run_job(|tx, cancel| {
        job::spawn_analyze(
            job::AnalyzeConfig {
                source_iso,
                work_dir: work_dir.clone(),
                in_use: Vec::new(),
            },
            tx,
            cancel,
            Box::new(|| {}),
        )
    })?;
    let image = analysis
        .and_then(|a| a.image)
        .ok_or_else(|| anyhow::anyhow!("Windows-Build der ISO unbekannt"))?;
    let (_, offers) = run_job(|tx, cancel| {
        job::spawn_search(
            job::SearchConfig {
                work_dir: work_dir.clone(),
                image,
                media_update,
            },
            tx,
            cancel,
            Box::new(|| {}),
        )
    })?;
    let wanted: Vec<_> = offers
        .into_iter()
        .filter(|o| o.newer != Some(false))
        .collect();
    if download && !wanted.is_empty() {
        run_job(|tx, cancel| {
            job::spawn_download(
                job::DownloadConfig {
                    work_dir,
                    offers: wanted,
                },
                tx,
                cancel,
                Box::new(|| {}),
            )
        })?;
    }
    Ok(())
}

/// Startet einen Job, gibt das Protokoll aus und wartet auf das Ende.
fn run_job(
    start: impl FnOnce(
        std::sync::mpsc::Sender<job::Event>,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
    ),
) -> anyhow::Result<(Option<job::Analysis>, Vec<catalog::Offer>)> {
    let (tx, rx) = std::sync::mpsc::channel();
    start(tx, Default::default());
    let mut analysis = None;
    let mut found = Vec::new();
    for ev in rx {
        match ev {
            job::Event::Log(l) => println!("{l}"),
            job::Event::Analyzed(a) => analysis = Some(a),
            job::Event::Finished(Ok(msg)) => {
                println!("{msg}");
                return Ok((analysis, found));
            }
            job::Event::Finished(Err(e)) => anyhow::bail!(e),
            job::Event::Searched(offers) => {
                for o in &offers {
                    println!("ANGEBOT {} | {} | {}", o.kb, o.title, o.size);
                }
                found = offers;
            }
            job::Event::Downloaded { files, .. } => {
                for f in &files {
                    println!("DATEI {}", f.display());
                }
            }
            job::Event::Step(_) | job::Event::Progress(_) | job::Event::WorkDirChanged => {}
        }
    }
    anyhow::bail!("Job endete ohne Ergebnis")
}
