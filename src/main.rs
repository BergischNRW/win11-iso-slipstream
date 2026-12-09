#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
//! Win11 ISO Slipstream
//!
//! Ohne Argumente startet die Oberfläche. Für Tests und Automatisierung gibt es zusätzlich:
//!
//! ```text
//! win11-iso-slipstream build-iso <Quellordner> <Ziel.iso> [--label NAME] [--efi-noprompt]
//! win11-iso-slipstream run --iso <Quell.iso> --work <Arbeitsordner> [--out <Ziel.iso> --keep 1,6
//!                     [--update <Datei>]... [--netfx3] [--cleanup] [--efi-noprompt] [--label NAME]]
//! ```
//!
//! `run` ohne `--keep` liest die ISO nur ein und listet die Editionen. Unter Windows ist die
//! Konsolenausgabe des GUI-Programms nicht sichtbar; das Protokoll steht in `protokoll.log`.

mod dism;
mod gui;
mod iso;
mod job;
mod system;

use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("build-iso") => cli_build_iso(&args[1..]),
        Some("run") => cli_run(&args[1..]),
        Some(other) => Err(anyhow::anyhow!("Unbekannter Befehl: {other}")),
        None => gui::run(),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Fehler: {e:#}");
            ExitCode::FAILURE
        }
    }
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
    let mut updates = Vec::new();
    let (mut netfx3, mut cleanup, mut efi_noprompt) = (false, false, false);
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

    let analysis = run_job(|tx, cancel| {
        job::spawn_analyze(
            job::AnalyzeConfig {
                source_iso: source_iso.clone(),
                work_dir: work_dir.clone(),
            },
            tx,
            cancel,
            Box::new(|| {}),
        )
    })?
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
            },
            tx,
            cancel,
            Box::new(|| {}),
        )
    })?;
    Ok(())
}

/// Startet einen Job, gibt das Protokoll aus und wartet auf das Ende.
fn run_job(
    start: impl FnOnce(
        std::sync::mpsc::Sender<job::Event>,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
    ),
) -> anyhow::Result<Option<job::Analysis>> {
    let (tx, rx) = std::sync::mpsc::channel();
    start(tx, Default::default());
    let mut analysis = None;
    for ev in rx {
        match ev {
            job::Event::Log(l) => println!("{l}"),
            job::Event::Analyzed(a) => analysis = Some(a),
            job::Event::Finished(Ok(msg)) => {
                println!("{msg}");
                return Ok(analysis);
            }
            job::Event::Finished(Err(e)) => anyhow::bail!(e),
            job::Event::Step(_) | job::Event::Progress(_) => {}
        }
    }
    anyhow::bail!("Job endete ohne Ergebnis")
}
