//! Programm-Update über GitHub-Releases.
//!
//! Beim Start fragt das Programm `releases/latest` ab (GitHub leitet auf das neueste Release ohne
//! Vorabversionen und Entwürfe weiter) und bietet eine neuere Version an. Auf Wunsch wird die exe
//! samt `.sha256` aus dem Release geladen, die Prüfsumme kontrolliert, die laufende exe in
//! `<Name>.old` umbenannt (das erlaubt Windows auch bei laufenden Programmen), die neue an ihre
//! Stelle gesetzt und gestartet. Die neue Version löscht beim Start die `.old`.
//!
//! Per MSI installiert (siehe `paths.rs`) lädt das Programm stattdessen das MSI samt `.sha256` in
//! den Ordner `programm` unter `%ProgramData%`, prüft es und startet einen unsichtbaren
//! PowerShell-Hilfsprozess. Der wartet, bis sich das Programm beendet hat, installiert das MSI mit
//! `msiexec /passive` und startet danach die neue Version aus dem Programmordner.
//!
//! Die `.sha256` liegt im selben Release wie exe bzw. MSI: Sie schützt gegen beschädigte Downloads,
//! nicht gegen ein manipuliertes Release.
//!
//! Die Richtlinie `DisableSelfUpdate = 1` (siehe `paths::self_update_disabled`) schaltet die
//! Abfrage ganz ab, z. B. wenn eine Softwareverteilung die Updates übernimmt.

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

/// Art des Programm-Updates je Betriebsart.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Package {
    /// Einzelne exe: Selbsttausch
    Exe,
    /// Per MSI installiert: neues MSI über msiexec
    Msi,
}

impl Package {
    pub fn current() -> Package {
        if crate::paths::installed() {
            Package::Msi
        } else {
            Package::Exe
        }
    }
}

/// Name der Datei im Release (so legt sie die CI an).
fn asset_name(version: &str, package: Package) -> String {
    let ext = match package {
        Package::Exe => "exe",
        Package::Msi => "msi",
    };
    format!("win11-iso-slipstream-v{version}-x64.{ext}")
}

pub enum Msg {
    /// Neuere Version gefunden
    Available(String),
    /// Kein Update oder Prüfung nicht möglich (Text fürs Protokoll)
    Info(String),
    /// Neue exe liegt an der Stelle der alten
    Installed(PathBuf),
    /// Der Hilfsprozess für msiexec läuft; das Programm muss sich jetzt beenden
    MsiStarted,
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
        let msg = match Package::current() {
            Package::Exe => match install(&version, &tx) {
                Ok(exe) => Msg::Installed(exe),
                Err(e) => Msg::Failed(format!("{e:#}")),
            },
            Package::Msi => match install_msi(&version, &tx) {
                Ok(()) => Msg::MsiStarted,
                Err(e) => Msg::Failed(format!("{e:#}")),
            },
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
    let asset = asset_name(&version, Package::Exe);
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
    let checked =
        powershell(&script).and_then(|out| check_download(&out, &asset, &new, Package::Exe));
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

/// Lädt das MSI der angegebenen Version nach `programm`, prüft es und übergibt an den
/// Hilfsprozess (siehe [`msi_script`]).
fn install_msi(version: &str, tx: &Sender<Msg>) -> Result<()> {
    let parsed = parse_version(version).context("ungültige Versionsnummer")?;
    let version = format!("{}.{}.{}", parsed.0, parsed.1, parsed.2);
    let install_dir = crate::paths::install_dir().context("Programmordner unbekannt")?;
    // Ordner unmittelbar vor dem Download erneut prüfen: msiexec installiert das MSI von dort
    // mit Administratorrechten.
    let dir = crate::paths::secure_program_dir()?;
    // Ältere Pakete werden nicht mehr gebraucht (Windows Installer hält eine eigene Kopie vor)
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_lowercase();
            if name.starts_with("win11-iso-slipstream-v")
                && (name.ends_with(".msi") || name.ends_with(".msi.sha256"))
            {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    let base = format!("https://github.com/{REPO}/releases/download/v{version}/");
    let asset = asset_name(&version, Package::Msi);
    let msi = dir.join(&asset);
    let sum = dir.join(format!("{asset}.sha256"));
    let log = dir.join(format!("{asset}.log"));
    let _ = tx.send(Msg::Info(format!(
        "Programm-Update: lade {base}{asset} (+ .sha256) nach {}",
        dir.display()
    )));
    let script = format!(
        "Invoke-WebRequest -UseBasicParsing -TimeoutSec 600 -Uri '{base}{asset}' -OutFile {msi}\n\
         Invoke-WebRequest -UseBasicParsing -TimeoutSec 60 -Uri '{base}{asset}.sha256' -OutFile {sum}\n\
         'SUMFILE ' + (Get-Content -LiteralPath {sum} -TotalCount 1).Trim()\n\
         'ACTUAL ' + (Get-FileHash -Algorithm SHA256 -LiteralPath {msi}).Hash.ToLower()\n",
        msi = crate::system::ps_quote(&msi),
        sum = crate::system::ps_quote(&sum),
    );
    let checked =
        powershell(&script).and_then(|out| check_download(&out, &asset, &msi, Package::Msi));
    if let Err(e) = checked {
        let _ = std::fs::remove_file(&msi);
        return Err(e);
    }
    let _ = tx.send(Msg::Info(
        "Programm-Update: SHA-256 stimmt mit dem Release überein".into(),
    ));
    let script = msi_script(
        std::process::id(),
        &crate::system::system_exe("msiexec.exe"),
        &msi,
        &log,
        &install_dir.join(crate::paths::EXE_NAME),
    );
    start_hidden_powershell(&script)?;
    let _ = tx.send(Msg::Info(format!(
        "Programm-Update: msiexec startet nach dem Beenden (Protokoll: {})",
        log.display()
    )));
    Ok(())
}

/// Skript des Hilfsprozesses: warten, bis das Programm (`pid`) beendet ist, damit keine Datei
/// gesperrt ist; MSI mit Fortschrittsanzeige ohne Rückfragen installieren; bei Erfolg (0) oder
/// Erfolg mit ausstehendem Neustart (3010) die neue Version starten.
fn msi_script(pid: u32, msiexec: &str, msi: &Path, log: &Path, exe: &Path) -> String {
    // Windows-Pfade enthalten nie `"`; die Anführungszeichen gehören zur msiexec-Befehlszeile.
    let args = format!(
        "/i \"{}\" /passive /norestart /l*v \"{}\"",
        msi.display(),
        log.display()
    );
    format!(
        "Wait-Process -Id {pid} -Timeout 120 -ErrorAction SilentlyContinue\n\
         $p = Start-Process -FilePath {msiexec} -ArgumentList {args} -Wait -PassThru\n\
         if ($p.ExitCode -eq 0 -or $p.ExitCode -eq 3010) {{ Start-Process -FilePath {exe} }}\n",
        msiexec = crate::system::ps_literal(msiexec),
        args = crate::system::ps_literal(&args),
        exe = crate::system::ps_quote(exe),
    )
}

/// Startet PowerShell unsichtbar und wartet nicht: Der Prozess läuft weiter, wenn sich das
/// Programm beendet.
fn start_hidden_powershell(script: &str) -> Result<()> {
    if !cfg!(windows) {
        bail!("nur unter Windows");
    }
    let ps = crate::system::powershell_exe();
    let full = format!("$ErrorActionPreference = 'Stop'\n{script}");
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
            "-WindowStyle",
            "Hidden",
            "-Command",
        ] {
            cmd.raw_arg(a);
        }
        cmd.raw_arg(crate::system::win_quote(&full));
    }
    #[cfg(not(windows))]
    drop(full);
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .with_context(|| format!("{ps} nicht startbar"))?;
    Ok(())
}

/// Prüft die Ausgabe des Download-Skripts: Prüfsumme aus der `.sha256` des Releases gegen die
/// geladene Datei, dazu eine Mindestprüfung, dass es eine Windows-exe bzw. ein MSI ist.
fn check_download(out: &str, asset: &str, file: &Path, package: Package) -> Result<()> {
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
    let mut head = [0u8; 8];
    let len = std::fs::File::open(file)
        .and_then(|mut f| {
            use std::io::Read;
            f.read_exact(&mut head)?;
            f.metadata().map(|m| m.len())
        })
        .with_context(|| format!("{} nicht lesbar", file.display()))?;
    // MSI = OLE-Verbunddatei (Signatur D0 CF 11 E0 A1 B1 1A E1)
    let valid = match package {
        Package::Exe => head.starts_with(b"MZ"),
        Package::Msi => head == [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1],
    };
    if len < 1_000_000 || !valid {
        bail!(match package {
            Package::Exe => "geladene Datei ist keine gültige Programmdatei",
            Package::Msi => "geladene Datei ist kein gültiges MSI-Paket",
        });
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
        let a = asset_name("0.2.0", Package::Exe);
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
        for package in [Package::Exe, Package::Msi] {
            let a = asset_name("0.2.0", package);
            let h = "0".repeat(64);
            let out = format!("SUMFILE {h}  {a}\nACTUAL {}\n", "1".repeat(64));
            let err = check_download(&out, &a, Path::new("gibt-es-nicht"), package).unwrap_err();
            assert!(err.to_string().contains("Prüfsumme falsch"), "{err}");
            // fehlende Ausgabe darf nicht als Erfolg durchgehen
            assert!(check_download("", &a, Path::new("gibt-es-nicht"), package).is_err());
        }
    }

    #[test]
    fn asset_names() {
        assert_eq!(
            asset_name("0.6.0", Package::Exe),
            "win11-iso-slipstream-v0.6.0-x64.exe"
        );
        assert_eq!(
            asset_name("0.6.0", Package::Msi),
            "win11-iso-slipstream-v0.6.0-x64.msi"
        );
        // MSI-Prüfsumme gehört zum MSI, nicht zur exe
        let h = "a".repeat(64);
        let msi = asset_name("0.6.0", Package::Msi);
        assert!(expected_hash(&format!("{h}  {msi}"), &msi).is_ok());
        assert!(
            expected_hash(&format!("{h}  {}", asset_name("0.6.0", Package::Exe)), &msi).is_err()
        );
    }

    #[test]
    fn file_type_is_checked() {
        let dir = std::env::temp_dir().join(format!("w11s-update-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let h = "0".repeat(64);
        let mut ole = vec![0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
        ole.resize(1_000_000, 0);
        let mut mz = b"MZ".to_vec();
        mz.resize(1_000_000, 0);
        for (data, package, ok) in [
            (&ole, Package::Msi, true),
            (&mz, Package::Msi, false),
            (&mz, Package::Exe, true),
            (&ole, Package::Exe, false),
        ] {
            let a = asset_name("0.6.0", package);
            let f = dir.join(&a);
            std::fs::write(&f, data).unwrap();
            let out = format!("SUMFILE {h}  {a}\nACTUAL {h}\n");
            assert_eq!(check_download(&out, &a, &f, package).is_ok(), ok, "{a}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn msi_helper_script() {
        let s = msi_script(
            4711,
            r"C:\Windows\System32\msiexec.exe",
            Path::new(r"C:\ProgramData\win11-iso-slipstream\programm\a.msi"),
            Path::new(r"C:\ProgramData\win11-iso-slipstream\programm\a.msi.log"),
            Path::new(r"C:\Program Files\win11-iso-slipstream\win11-iso-slipstream.exe"),
        );
        assert!(s.contains("Wait-Process -Id 4711 "), "{s}");
        assert!(
            s.contains(
                r#"-ArgumentList '/i "C:\ProgramData\win11-iso-slipstream\programm\a.msi" /passive /norestart /l*v "C:\ProgramData\win11-iso-slipstream\programm\a.msi.log"' -Wait -PassThru"#
            ),
            "{s}"
        );
        assert!(
            s.contains(r"-FilePath 'C:\Windows\System32\msiexec.exe'"),
            "{s}"
        );
        assert!(
            s.contains("$p.ExitCode -eq 0 -or $p.ExitCode -eq 3010"),
            "{s}"
        );
        assert!(
            s.contains(
                r"Start-Process -FilePath 'C:\Program Files\win11-iso-slipstream\win11-iso-slipstream.exe'"
            ),
            "{s}"
        );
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
