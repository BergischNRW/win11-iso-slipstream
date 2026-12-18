//! Betriebsart und Ordner.
//!
//! - **installiert** (per MSI): Das MSI trägt den Programmordner in
//!   `HKLM\SOFTWARE\BergischNRW\win11-iso-slipstream`, Wert `InstallDir`, ein. Läuft die exe aus
//!   genau diesem Ordner, liegen Hilfsprogramme, Update-Speicher, Programm-Updates und der
//!   Standard-Arbeitsordner zentral unter `%ProgramData%\win11-iso-slipstream` (nur SYSTEM und
//!   Administratoren, siehe [`system::secure_data_dir`]).
//! - **einzelne exe**: alles im gewählten Arbeitsordner (`tools`, `downloads`).

use crate::store;
use crate::system;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Name des Ordners unter `%ProgramData%` (und früher unter `%LOCALAPPDATA%`)
pub const APP_DIR: &str = "win11-iso-slipstream";
/// Registry-Schlüssel des MSI (unter HKLM)
pub const REG_KEY: &str = r"SOFTWARE\BergischNRW\win11-iso-slipstream";
/// Richtlinien-Schlüssel (unter HKLM), Wert `DisableSelfUpdate` (DWORD, 1 = keine Programm-Updates)
pub const POLICY_KEY: &str = r"SOFTWARE\Policies\BergischNRW\win11-iso-slipstream";
/// Dateiname der exe im Programmordner (so installiert sie das MSI)
pub const EXE_NAME: &str = "win11-iso-slipstream.exe";

/// Unterordner des Datenordners (installiert)
const TOOLS: &str = "tools";
const UPDATES: &str = "updates";
const PROGRAM: &str = "programm";
const WORK: &str = "arbeit";
/// Unterordner des Arbeitsordners (einzelne exe)
const WORK_DOWNLOADS: &str = "downloads";

#[derive(Clone, Debug, PartialEq)]
pub enum Mode {
    /// Per MSI installiert: Programmordner und Datenordner unter `%ProgramData%`
    Installed {
        install_dir: PathBuf,
        data_dir: PathBuf,
    },
    /// Einzelne exe ohne Installation
    Portable,
}

static MODE: OnceLock<Mode> = OnceLock::new();

/// Betriebsart dieses Programmlaufs (einmal ermittelt).
pub fn mode() -> &'static Mode {
    MODE.get_or_init(detect)
}

fn detect() -> Mode {
    let Some(install_dir) = system::reg_string_hklm(REG_KEY, "InstallDir") else {
        return Mode::Portable;
    };
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(Path::to_path_buf));
    match exe_dir {
        Some(dir) if is_installed(&dir, &install_dir) => Mode::Installed {
            install_dir: PathBuf::from(install_dir),
            data_dir: system::program_data_dir().join(APP_DIR),
        },
        _ => Mode::Portable,
    }
}

/// Läuft die exe aus dem Programmordner des MSI? Vergleich ohne Groß-/Kleinschreibung, mit `/`
/// oder `\`, mit oder ohne abschließenden Backslash und `\\?\`-Vorsatz.
pub fn is_installed(exe_dir: &Path, install_dir: &str) -> bool {
    let norm = |s: &str| {
        let s = s.trim().replace('/', "\\");
        let s = s.strip_prefix(r"\\?\").unwrap_or(&s);
        s.trim_end_matches('\\').to_lowercase()
    };
    let wanted = norm(install_dir);
    !wanted.is_empty() && norm(&exe_dir.to_string_lossy()) == wanted
}

/// Datenordner unter `%ProgramData%` (nur installiert).
pub fn data_dir() -> Option<&'static Path> {
    match mode() {
        Mode::Installed { data_dir, .. } => Some(data_dir),
        Mode::Portable => None,
    }
}

/// Programmordner des MSI (nur installiert).
pub fn install_dir() -> Option<&'static Path> {
    match mode() {
        Mode::Installed { install_dir, .. } => Some(install_dir),
        Mode::Portable => None,
    }
}

pub fn installed() -> bool {
    data_dir().is_some()
}

/// Ordner, die ein Lauf außerhalb des eigentlichen Arbeitsordners braucht.
#[derive(Debug, PartialEq)]
pub struct Dirs {
    /// Hilfsprogramme (aria2)
    pub tools: PathBuf,
    /// Update-Speicher (geladene .msu/.cab, bleiben über Läufe erhalten)
    pub store: PathBuf,
}

/// Ordnerwahl je Betriebsart: installiert zentral im Datenordner, sonst im Arbeitsordner.
pub fn dirs_for(data_dir: Option<&Path>, work_dir: &Path) -> Dirs {
    match data_dir {
        Some(d) => Dirs {
            tools: d.join(TOOLS),
            store: d.join(UPDATES),
        },
        None => Dirs {
            tools: work_dir.join(TOOLS),
            store: work_dir.join(WORK_DOWNLOADS),
        },
    }
}

pub fn dirs(work_dir: &Path) -> Dirs {
    dirs_for(data_dir(), work_dir)
}

/// Standard-Arbeitsordner je Betriebsart (`None` = wie bisher neben der ISO).
pub fn default_work_dir_for(data_dir: Option<&Path>) -> Option<PathBuf> {
    data_dir.map(|d| d.join(WORK))
}

pub fn default_work_dir() -> Option<PathBuf> {
    default_work_dir_for(data_dir())
}

/// Vorschlag, wenn der gewählte Arbeitsordner nicht taugt.
pub fn suggested_work_dir() -> PathBuf {
    default_work_dir().unwrap_or_else(system::default_work_dir)
}

/// Ordner für Programm-Updates (MSI, Prüfsumme, msiexec-Protokoll) je Betriebsart.
pub fn program_update_dir_for(data_dir: Option<&Path>) -> Option<PathBuf> {
    data_dir.map(|d| d.join(PROGRAM))
}

/// Programm-Updates per Richtlinie abgeschaltet (`DisableSelfUpdate = 1`)?
pub fn self_update_disabled() -> bool {
    system::reg_dword_hklm(POLICY_KEY, "DisableSelfUpdate") == Some(1)
}

/// Unterordner des Datenordners für [`system::secure_data_dir`]: Name und ob bei einer Abweichung
/// der Rechte auch der Inhalt zurückgesetzt wird (nicht im Arbeitsordner, dort kann ein Abbild
/// eingebunden sein).
const SUBDIRS: [(&str, bool); 4] = [
    (TOOLS, true),
    (UPDATES, true),
    (PROGRAM, true),
    (WORK, false),
];

/// Registry-Wert (REG_SZ `1`) unter [`REG_KEY`]: Das Programm hat den Datenordner seit der letzten
/// Installation geprüft und abgesichert. Nur dann entfernt die Deinstallation ihn (siehe .wxs);
/// einen von einem Benutzer vorab angelegten Ordner löscht sie so nicht.
pub const VERIFIED_VALUE: &str = "DataDirVerified";

/// Vorbereitung beim Start von Oberfläche und CLI. `in_use`: Update-Dateien, die der folgende
/// Auftrag verwenden soll – sie gelten vor dem 90-Tage-Aufräumen als genutzt. Liefert
/// Protokollzeilen; ein Fehler heißt: Der Datenordner ist nicht vertrauenswürdig, das Programm darf
/// ihn nicht benutzen.
pub fn startup(in_use: &[PathBuf]) -> Result<Vec<String>> {
    let mut log = Vec::new();
    remove_legacy_tools(&mut log);
    if let Some(data) = data_dir() {
        match system::secure_data_dir(data, &SUBDIRS) {
            Ok(lines) => log.extend(lines),
            Err(e) => {
                // Ungeprüfter Ordner: Die Deinstallation soll ihn nicht löschen
                let _ = system::reg_delete_value_hklm(REG_KEY, VERIFIED_VALUE);
                return Err(e);
            }
        }
        if let Err(e) = system::reg_set_string_hklm(REG_KEY, VERIFIED_VALUE, "1") {
            log.push(format!("Warnung: {e:#}"));
        }
        log.push(format!(
            "Installierte Version: Hilfsprogramme, Update-Speicher und Standard-Arbeitsordner unter {}",
            data.display()
        ));
        let store_dir = data.join(UPDATES);
        log.extend(store::touch_all(&store_dir, in_use));
        log.extend(store::expire(&store_dir, store::today()));
    }
    Ok(log)
}

/// Ordner für Programm-Updates, unmittelbar vor der Nutzung erneut geprüft (wie beim Start; dort
/// startet msiexec mit Administratorrechten das geladene MSI).
pub fn secure_program_dir() -> Result<PathBuf> {
    let data = data_dir().context("Ordner für Programm-Updates unbekannt")?;
    system::secure_data_dir(data, &[(PROGRAM, true)])?;
    program_update_dir_for(Some(data)).context("Ordner für Programm-Updates unbekannt")
}

/// Bis Version 0.5 lag aria2 unter `%LOCALAPPDATA%\win11-iso-slipstream\tools`. Der Ordner wird
/// nicht mehr genutzt und einmalig gelöscht; ein Fehler wird nur protokolliert.
fn remove_legacy_tools(log: &mut Vec<String>) {
    let Some(base) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) else {
        return;
    };
    let app = PathBuf::from(base).join(APP_DIR);
    let tools = app.join(TOOLS);
    if !tools.exists() {
        return;
    }
    match system::remove_dir_force(&tools) {
        Ok(()) => {
            log.push(format!(
                "Alter Hilfsprogramm-Ordner {} gelöscht (wird nicht mehr genutzt)",
                tools.display()
            ));
            // Den übergeordneten Ordner nur entfernen, wenn er jetzt leer ist
            let _ = std::fs::remove_dir(&app);
        }
        Err(e) => log.push(format!(
            "Warnung: Alter Hilfsprogramm-Ordner {} nicht gelöscht ({e:#})",
            tools.display()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installed_detection() {
        let dir = Path::new(r"C:\Program Files\win11-iso-slipstream");
        assert!(is_installed(dir, r"C:\Program Files\win11-iso-slipstream\"));
        assert!(is_installed(dir, r"c:\program files\WIN11-ISO-SLIPSTREAM"));
        assert!(is_installed(dir, "C:/Program Files/win11-iso-slipstream/"));
        assert!(is_installed(
            Path::new(r"\\?\C:\Program Files\win11-iso-slipstream"),
            r"C:\Program Files\win11-iso-slipstream\"
        ));
        assert!(!is_installed(dir, ""));
        assert!(!is_installed(dir, r"\"));
        assert!(!is_installed(
            Path::new(r"C:\Users\x\Downloads"),
            r"C:\Program Files\win11-iso-slipstream\"
        ));
        assert!(!is_installed(
            Path::new(r"C:\Program Files\win11-iso-slipstream\alt"),
            r"C:\Program Files\win11-iso-slipstream\"
        ));
    }

    #[test]
    fn folders_per_mode() {
        let data = PathBuf::from(r"C:\ProgramData").join(APP_DIR);
        let work = PathBuf::from(r"D:\ISO-Arbeitsordner");
        assert_eq!(
            dirs_for(Some(&data), &work),
            Dirs {
                tools: data.join("tools"),
                store: data.join("updates"),
            }
        );
        assert_eq!(
            dirs_for(None, &work),
            Dirs {
                tools: work.join("tools"),
                store: work.join("downloads"),
            }
        );
        assert_eq!(default_work_dir_for(Some(&data)), Some(data.join("arbeit")));
        assert_eq!(default_work_dir_for(None), None);
        assert_eq!(
            program_update_dir_for(Some(&data)),
            Some(data.join("programm"))
        );
        assert_eq!(program_update_dir_for(None), None);
    }

    #[test]
    fn tests_run_as_single_exe() {
        // Ohne Windows-Registry gibt es keine Installation
        if !cfg!(windows) {
            assert_eq!(mode(), &Mode::Portable);
            assert!(!self_update_disabled());
        }
    }
}
