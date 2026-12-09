//! Programm-Update über GitHub-Releases.
//!
//! Beim Start fragt das Programm `releases/latest` ab (GitHub leitet auf das neueste Release ohne
//! Vorabversionen und Entwürfe weiter) und bietet eine neuere Version an. Auf Wunsch wird die exe
//! samt `.sha256` aus dem Release geladen, die Prüfsumme kontrolliert, die laufende exe in
//! `<Name>.old` umbenannt (das erlaubt Windows auch bei laufenden Programmen), die neue an ihre
//! Stelle gesetzt und gestartet. Die neue Version löscht beim Start die `.old`.
//!
//! Die `.sha256` liegt im selben Release wie die exe: Sie schützt gegen beschädigte Downloads,
//! nicht gegen ein manipuliertes Release.

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

pub const REPO: &str = "BergischNRW/win11-iso-slipstream";
pub const CURRENT: &str = env!("CARGO_PKG_VERSION");

/// Seite eines Releases (für den Link „Was ist neu?“).
pub fn release_page(version: &str) -> String {
    format!("https://github.com/{REPO}/releases/tag/v{version}")
}

/// Name der exe im Release (so legt sie die CI an).
fn asset_name(version: &str) -> String {
    format!("win11-iso-slipstream-v{version}-x64.exe")
}

pub enum Msg {
    /// Neuere Version gefunden
    Available(String),
    /// Kein Update oder Prüfung nicht möglich (Text fürs Protokoll)
    Info(String),
    /// Neue exe liegt an der Stelle der alten
    Installed(PathBuf),
    /// Laden/Prüfen/Ersetzen fehlgeschlagen
    Failed(String),
}

/// Prüft im Hintergrund auf eine neuere Version.
pub fn spawn_check() -> Receiver<Msg> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let msg = match latest_version() {
            Ok(v) if is_newer(&v, CURRENT) => Msg::Available(v),
            Ok(v) => Msg::Info(format!(
                "Programm-Update: aktuell (installiert {CURRENT}, neuestes Release {v})"
            )),
            Err(e) => Msg::Info(format!("Programm-Update: Prüfung nicht möglich ({e:#})")),
        };
        let _ = tx.send(msg);
    });
    rx
}

/// Lädt, prüft und installiert die angegebene Version im Hintergrund.
pub fn spawn_install(version: String) -> Receiver<Msg> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let msg = match install(&version, &tx) {
            Ok(exe) => Msg::Installed(exe),
            Err(e) => Msg::Failed(format!("{e:#}")),
        };
        let _ = tx.send(msg);
    });
    rx
}

/// Startet die (neue) exe. Der Aufrufer schließt danach das eigene Fenster.
pub fn restart(exe: &Path) -> Result<()> {
    Command::new(exe)
        .spawn()
        .with_context(|| format!("{} konnte nicht gestartet werden", exe.display()))?;
    Ok(())
}

/// Entfernt Reste eines früheren Updates (`.old`, abgebrochene `.new`). Die alte Version kann
/// beim Start der neuen noch kurz laufen, daher mehrere Versuche im Hintergrund.
pub fn spawn_cleanup() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    std::thread::spawn(move || {
        for leftover in [with_suffix(&exe, ".old"), with_suffix(&exe, ".new")] {
            for _ in 0..20 {
                if !leftover.exists() || std::fs::remove_file(&leftover).is_ok() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        }
    });
}

fn latest_version() -> Result<String> {
    let script = format!(
        "$r = [Net.WebRequest]::Create('https://github.com/{REPO}/releases/latest')\n\
         $r.Method = 'HEAD'\n\
         $r.AllowAutoRedirect = $false\n\
         $r.Timeout = 20000\n\
         $resp = $r.GetResponse()\n\
         try {{ $resp.Headers['Location'] }} finally {{ $resp.Close() }}\n"
    );
    let out = powershell(&script)?;
    version_from_location(out.trim())
        .with_context(|| format!("unerwartete Antwort von GitHub: {}", out.trim()))
}

fn install(version: &str, tx: &Sender<Msg>) -> Result<PathBuf> {
    let parsed = parse_version(version).context("ungültige Versionsnummer")?;
    let version = format!("{}.{}.{}", parsed.0, parsed.1, parsed.2);
    let exe = std::env::current_exe().context("Pfad der laufenden exe unbekannt")?;
    let new = with_suffix(&exe, ".new");
    let old = with_suffix(&exe, ".old");
    let base = format!("https://github.com/{REPO}/releases/download/v{version}/");
    let asset = asset_name(&version);
    let _ = tx.send(Msg::Info(format!(
        "Programm-Update: lade {base}{asset} (+ .sha256)"
    )));

    let _ = std::fs::remove_file(&new);
    let script = format!(
        "Invoke-WebRequest -UseBasicParsing -TimeoutSec 600 -Uri '{base}{asset}' -OutFile {new}\n\
         $sum = (Invoke-WebRequest -UseBasicParsing -TimeoutSec 60 -Uri '{base}{asset}.sha256').Content\n\
         if ($sum -is [byte[]]) {{ $sum = [Text.Encoding]::UTF8.GetString($sum) }}\n\
         'SUMFILE ' + ($sum -split \"`n\")[0].Trim()\n\
         'ACTUAL ' + (Get-FileHash -Algorithm SHA256 -LiteralPath {new}).Hash.ToLower()\n",
        new = crate::system::ps_quote(&new),
    );
    let checked = powershell(&script).and_then(|out| check_download(&out, &asset, &new));
    if let Err(e) = checked {
        let _ = std::fs::remove_file(&new);
        return Err(e);
    }
    let _ = tx.send(Msg::Info(
        "Programm-Update: SHA-256 stimmt mit dem Release überein".into(),
    ));

    // Tauschen: laufende exe umbenennen (erlaubt), neue an ihre Stelle. Virenscanner halten
    // frisch geladene Dateien manchmal kurz offen – daher mit Wiederholung.
    if old.exists() {
        std::fs::remove_file(&old)
            .with_context(|| format!("{} lässt sich nicht löschen", old.display()))?;
    }
    retry(|| std::fs::rename(&exe, &old))
        .with_context(|| format!("{} lässt sich nicht umbenennen", exe.display()))?;
    if let Err(e) = retry(|| std::fs::rename(&new, &exe)) {
        if retry(|| std::fs::rename(&old, &exe)).is_ok() {
            let _ = std::fs::remove_file(&new);
            return Err(e).context("neue Version konnte nicht an ihren Platz gelegt werden");
        }
        // Beide Dateien bleiben liegen, damit sich der Zustand von Hand reparieren lässt.
        return Err(e).context(format!(
            "Tausch fehlgeschlagen – bitte {} oder {} von Hand in {} umbenennen",
            new.display(),
            old.display(),
            exe.display()
        ));
    }
    Ok(exe)
}

/// Prüft die Ausgabe des Download-Skripts: Prüfsumme aus der `.sha256` des Releases gegen die
/// geladene Datei, dazu eine Mindestprüfung, dass es eine Windows-exe ist.
fn check_download(out: &str, asset: &str, file: &Path) -> Result<()> {
    let field = |key: &str| {
        out.lines()
            .find_map(|l| l.trim().strip_prefix(key).map(str::trim))
            .unwrap_or("")
    };
    let expected = expected_hash(field("SUMFILE "), asset)?;
    let actual = field("ACTUAL ");
    if !actual.eq_ignore_ascii_case(&expected) {
        bail!("Prüfsumme falsch: erwartet {expected}, geladen {actual}");
    }
    let mut head = [0u8; 2];
    let len = std::fs::File::open(file)
        .and_then(|mut f| {
            use std::io::Read;
            f.read_exact(&mut head)?;
            f.metadata().map(|m| m.len())
        })
        .with_context(|| format!("{} nicht lesbar", file.display()))?;
    if len < 1_000_000 || head != *b"MZ" {
        bail!("geladene Datei ist keine gültige Programmdatei");
    }
    Ok(())
}

/// Erste Zeile der `.sha256` (Format von `sha256sum`: `<hash>  <datei>`).
fn expected_hash(line: &str, asset: &str) -> Result<String> {
    let mut parts = line.split_whitespace();
    let hash = parts.next().unwrap_or("");
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("Prüfsummendatei des Releases unlesbar");
    }
    if let Some(name) = parts.next()
        && name.trim_start_matches('*') != asset
    {
        bail!("Prüfsummendatei gehört zu {name}, nicht zu {asset}");
    }
    Ok(hash.to_ascii_lowercase())
}

fn version_from_location(location: &str) -> Option<String> {
    let tag = location.strip_prefix(&format!("https://github.com/{REPO}/releases/tag/v"))?;
    let (a, b, c) = parse_version(tag)?;
    Some(format!("{a}.{b}.{c}"))
}

/// Nur `X.Y.Z` aus Ziffern; alles andere (z. B. `1.0.0-beta`) gilt nicht als Release-Version.
fn parse_version(s: &str) -> Option<(u32, u32, u32)> {
    let mut it = s.split('.');
    let mut num = || -> Option<u32> {
        let p = it.next()?;
        if p.is_empty() || p.len() > 6 || !p.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        p.parse().ok()
    };
    let v = (num()?, num()?, num()?);
    if it.next().is_some() {
        return None;
    }
    Some(v)
}

fn is_newer(remote: &str, current: &str) -> bool {
    match (parse_version(remote), parse_version(current)) {
        (Some(r), Some(c)) => r > c,
        _ => false,
    }
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

fn retry(mut f: impl FnMut() -> std::io::Result<()>) -> Result<()> {
    let mut last = None;
    for _ in 0..10 {
        match f() {
            Ok(()) => return Ok(()),
            Err(e) => last = Some(e),
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    Err(last.expect("mindestens ein Versuch").into())
}

/// PowerShell über den festen Systempfad (nicht über die Suchreihenfolge, die zuerst den Ordner
/// der laufenden exe durchsucht), ohne Fenster, mit Systemproxy wie beim Katalog.
fn powershell(script: &str) -> Result<String> {
    if !cfg!(windows) {
        bail!("nur unter Windows");
    }
    let ps = crate::system::powershell_exe();
    let full = format!(
        "$ProgressPreference = 'SilentlyContinue'\n\
         [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)\n\
         $ErrorActionPreference = 'Stop'\n\
         [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12\n\
         {script}"
    );
    let mut cmd = Command::new(&ps);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
        for a in [
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
        ] {
            cmd.raw_arg(a);
        }
        cmd.raw_arg(crate::system::win_quote(&full));
    }
    #[cfg(not(windows))]
    drop(full);
    let out = cmd
        .stdin(std::process::Stdio::null())
        .output()
        .with_context(|| format!("{ps} nicht startbar"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let first = err
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("unbekannter Fehler");
        bail!("{first}");
    }
    Ok(stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert_eq!(parse_version("0.2.0"), Some((0, 2, 0)));
        assert_eq!(parse_version("10.20.300"), Some((10, 20, 300)));
        for bad in [
            "",
            "1.2",
            "1.2.3.4",
            "1.2.x",
            "1.2.3-beta",
            " 1.2.3",
            "1..3",
            "+1.2.3",
        ] {
            assert_eq!(parse_version(bad), None, "{bad}");
        }
        assert!(is_newer("0.3.0", "0.2.0"));
        assert!(is_newer("0.10.0", "0.9.9"));
        assert!(is_newer("1.0.0", "0.99.99"));
        assert!(!is_newer("0.2.0", "0.2.0"));
        assert!(!is_newer("0.1.9", "0.2.0"));
        assert!(!is_newer("0.3.0-rc1", "0.2.0"));
    }

    #[test]
    fn location() {
        let base = format!("https://github.com/{REPO}/releases/tag/v");
        assert_eq!(
            version_from_location(&format!("{base}0.2.0")),
            Some("0.2.0".into())
        );
        assert_eq!(version_from_location(&format!("{base}0.3.0-beta")), None);
        assert_eq!(
            version_from_location("https://github.com/other/repo/releases/tag/v9.9.9"),
            None
        );
        assert_eq!(
            version_from_location(&format!("https://github.com/{REPO}/releases")),
            None
        );
        assert_eq!(version_from_location(""), None);
    }

    #[test]
    fn checksum_file() {
        let h = "61e302b73b19fc0885d441ff9ea2be396b044313df0094fd6329a43f0cc62d9f";
        let a = asset_name("0.2.0");
        assert_eq!(expected_hash(&format!("{h}  {a}"), &a).unwrap(), h);
        assert_eq!(
            expected_hash(&format!("{}  *{a}", h.to_uppercase()), &a).unwrap(),
            h
        );
        assert_eq!(expected_hash(h, &a).unwrap(), h);
        assert!(expected_hash(&format!("{h}  win11-iso-slipstream-v0.1.0-x64.exe"), &a).is_err());
        assert!(expected_hash("abc  x.exe", &a).is_err());
        assert!(expected_hash("", &a).is_err());
    }

    #[test]
    fn wrong_hash_is_rejected() {
        let a = asset_name("0.2.0");
        let h = "0".repeat(64);
        let out = format!("SUMFILE {h}  {a}\nACTUAL {}\n", "1".repeat(64));
        let err = check_download(&out, &a, Path::new("gibt-es-nicht.exe")).unwrap_err();
        assert!(err.to_string().contains("Prüfsumme falsch"), "{err}");
        // fehlende Ausgabe darf nicht als Erfolg durchgehen
        assert!(check_download("", &a, Path::new("gibt-es-nicht.exe")).is_err());
    }

    #[test]
    fn suffix_keeps_extension() {
        let p = Path::new(r"C:\Tools\win11-iso-slipstream.exe");
        assert_eq!(
            with_suffix(p, ".old"),
            PathBuf::from(r"C:\Tools\win11-iso-slipstream.exe.old")
        );
    }
}
