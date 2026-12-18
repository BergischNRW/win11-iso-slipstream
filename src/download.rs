//! Herunterladen der Update-Dateien – mit aria2 (mehrere Verbindungen), sonst mit curl.exe aus Windows.
//!
//! aria2 wird beim ersten Bedarf vom offiziellen GitHub-Release des aria2-Projekts geladen und nur
//! verwendet, wenn die SHA-256-Prüfsumme der ZIP-Datei stimmt.

use crate::catalog::RemoteFile;
use crate::job::JobCtx;
use crate::system::{self, ps_quote};
use anyhow::{Context, Result, bail};
use std::fs;
use std::path::{Path, PathBuf};

const ARIA2_VERSION: &str = "1.37.0";
const ARIA2_URL: &str = "https://github.com/aria2/aria2/releases/download/release-1.37.0/aria2-1.37.0-win-64bit-build1.zip";
/// SHA-256 der ZIP-Datei; identisch mit dem winget-Manifest `aria2.aria2` 1.37.0 (x64).
const ARIA2_SHA256: &str = "67d015301eef0b612191212d564c5bb0a14b5b9c4796b76454276a4d28d9b288";
/// SHA-256 von aria2c.exe aus dieser ZIP-Datei – wird vor jedem Auftrag geprüft, weil der Ordner
/// `tools` bei der einzelnen exe im Arbeitsordner liegt, den auch Benutzer ohne
/// Administratorrechte beschreiben können. Gestartet wird nur eine ebenso geprüfte Kopie in einem
/// eigenen Ordner (siehe [`Aria2`]).
const ARIA2C_EXE_SHA256: &str = "be2099c214f63a3cb4954b09a0becd6e2e34660b886d4c898d260febfe9d70c2";
/// Erlaubte Download-Server (Endungen der Hostnamen)
const ALLOWED_HOSTS: [&str; 3] = [
    ".microsoft.com",
    ".windowsupdate.com",
    ".download.windowsupdate.com",
];

/// Geprüfte Kopie von aria2c.exe in einem eigenen Ordner unter `%SystemRoot%\Temp`, den nur
/// SYSTEM und Administratoren ändern dürfen (`system::private_temp_dir`). So lässt sich die Datei
/// zwischen Prüfung und Start nicht austauschen, und neben ihr liegen keine fremden DLLs – auch
/// wenn `tools` in einem Arbeitsordner liegt, den Benutzer beschreiben können. Der Ordner wird
/// beim Verwerfen gelöscht.
pub struct Aria2 {
    exe: PathBuf,
    dir: PathBuf,
}

impl Aria2 {
    pub fn exe(&self) -> &Path {
        &self.exe
    }
}

impl Drop for Aria2 {
    fn drop(&mut self) {
        let _ = system::remove_dir_force(&self.dir);
    }
}

/// Liefert eine geprüfte, startbereite Kopie von aria2c.exe ([`Aria2`]); lädt aria2 bei Bedarf in
/// den Ordner `tools` (siehe `paths::dirs`). `None`, wenn das nicht gelingt.
pub fn ensure_aria2(ctx: &JobCtx, tools: &Path) -> Option<Aria2> {
    let src = verified_aria2(ctx, tools)?;
    match private_copy(ctx, &src) {
        Ok(a) => Some(a),
        Err(e) => {
            ctx.log(format!(
                "Warnung: aria2 nicht nutzbar ({e:#}) – Download mit curl.exe (eine Verbindung)"
            ));
            None
        }
    }
}

/// Kopiert aria2c.exe in einen eigenen Ordner und prüft die Kopie.
fn private_copy(ctx: &JobCtx, src: &Path) -> Result<Aria2> {
    let dir = system::private_temp_dir("win11-iso-slipstream-aria2")?;
    // Ab hier löscht `Drop` den Ordner auch bei einem Fehler
    let aria2 = Aria2 {
        exe: dir.join("aria2c.exe"),
        dir,
    };
    fs::copy(src, &aria2.exe).with_context(|| format!("Kann {} nicht kopieren", src.display()))?;
    let h = sha256_of(ctx, &aria2.exe)?;
    if h != ARIA2C_EXE_SHA256 {
        bail!("Kopie von aria2c.exe weicht ab (SHA-256 {h})");
    }
    Ok(aria2)
}

/// aria2c.exe im Ordner `tools`, per SHA-256 geprüft; lädt aria2 bei Bedarf.
fn verified_aria2(ctx: &JobCtx, tools: &Path) -> Option<PathBuf> {
    let dir = tools.join(format!("aria2-{ARIA2_VERSION}"));
    let exe = dir.join("aria2c.exe");
    if exe.is_file() {
        match sha256_of(ctx, &exe) {
            Ok(h) if h == ARIA2C_EXE_SHA256 => return Some(exe),
            Ok(h) => {
                ctx.log(format!(
                    "Warnung: aria2c.exe wurde verändert (SHA-256 {h}) – wird neu geladen"
                ));
                let _ = system::remove_dir_force(&dir);
            }
            Err(e) => {
                ctx.log(format!(
                    "Warnung: aria2c.exe nicht prüfbar ({e:#}) – Download ohne aria2"
                ));
                return None;
            }
        }
    }
    ctx.step(format!("aria2 {ARIA2_VERSION} einmalig herunterladen"));
    match install_aria2(ctx, &dir) {
        Ok(())
            if exe.is_file() && sha256_of(ctx, &exe).ok().as_deref() == Some(ARIA2C_EXE_SHA256) =>
        {
            Some(exe)
        }
        Ok(()) => {
            ctx.log("Warnung: aria2c.exe fehlt im Archiv – Download ohne aria2");
            None
        }
        Err(e) => {
            ctx.log(format!(
                "Warnung: aria2 nicht verfügbar ({e:#}) – Download mit curl.exe (eine Verbindung)"
            ));
            None
        }
    }
}

fn install_aria2(ctx: &JobCtx, dir: &Path) -> Result<()> {
    let parent = dir.parent().unwrap_or(dir);
    fs::create_dir_all(parent)?;
    let zip = parent.join(format!("aria2-{ARIA2_VERSION}.zip"));
    let staging = parent.join(format!("aria2-{ARIA2_VERSION}.tmp"));
    let _ = fs::remove_file(&zip);
    let _ = system::remove_dir_force(&staging);
    let script = format!(
        "[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12\n\
         Invoke-WebRequest -UseBasicParsing -TimeoutSec 300 -Uri '{ARIA2_URL}' -OutFile {zip}\n\
         $h = (Get-FileHash -Algorithm SHA256 -LiteralPath {zip}).Hash.ToLower()\n\
         if ($h -ne '{ARIA2_SHA256}') {{ Remove-Item -LiteralPath {zip}; throw \"Prüfsumme falsch: $h\" }}\n\
         Expand-Archive -LiteralPath {zip} -DestinationPath {staging} -Force\n\
         $src = Get-ChildItem -LiteralPath {staging} -Directory | Select-Object -First 1\n\
         New-Item -ItemType Directory -Force -Path {dir} | Out-Null\n\
         Copy-Item -Path (Join-Path $src.FullName '*') -Destination {dir} -Recurse -Force\n\
         Remove-Item -LiteralPath {staging} -Recurse -Force\n\
         Remove-Item -LiteralPath {zip}\n",
        zip = ps_quote(&zip),
        staging = ps_quote(&staging),
        dir = ps_quote(dir),
    );
    let out = system::powershell_killable(ctx, &script)?;
    if out.code != 0 {
        bail!("PowerShell-Code {}", out.code);
    }
    ctx.log(format!(
        "aria2 {ARIA2_VERSION} installiert (SHA-256 geprüft): {}",
        dir.display()
    ));
    Ok(())
}

/// Hash einer Datei (klein geschrieben, hex) über Get-FileHash.
fn hash_of(ctx: &JobCtx, file: &Path, algo: &str, hex_len: usize) -> Result<String> {
    let out = system::powershell_killable(
        ctx,
        &format!(
            "(Get-FileHash -Algorithm {algo} -LiteralPath {}).Hash.ToLower()\n",
            ps_quote(file)
        ),
    )?;
    let hash = out
        .lines
        .iter()
        .map(|l| l.trim())
        .find(|l| l.len() == hex_len && l.bytes().all(|c| c.is_ascii_hexdigit()))
        .map(str::to_string);
    match (out.code, hash) {
        (0, Some(h)) => Ok(h),
        _ => bail!("Prüfsumme von {} nicht ermittelbar", file.display()),
    }
}

fn sha1_of(ctx: &JobCtx, file: &Path) -> Result<String> {
    hash_of(ctx, file, "SHA1", 40)
}

fn sha256_of(ctx: &JobCtx, file: &Path) -> Result<String> {
    hash_of(ctx, file, "SHA256", 64)
}

/// Dateiname aus dem Katalog: nur einfache Zeichen, Endung .msu oder .cab.
pub fn safe_file_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    !name.is_empty()
        && name.len() <= 200
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
        && (lower.ends_with(".msu") || lower.ends_with(".cab"))
}

/// Download-Adresse aus dem Katalog: nur https zu Microsoft-Servern, ohne Sonderzeichen.
pub fn safe_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let host = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    !host.contains(['@', ':'])
        && ALLOWED_HOSTS.iter().any(|h| host.ends_with(h))
        && url.bytes().all(|c| {
            c.is_ascii_graphic() && !matches!(c, b'"' | b'\\' | b'<' | b'>' | b'`' | b'^' | b'|')
        })
}

/// Lädt eine Datei nach `dir`; vorhandene Dateien mit passender Prüfsumme werden wiederverwendet.
pub fn fetch_file(
    ctx: &JobCtx,
    file: &RemoteFile,
    dir: &Path,
    aria2: Option<&Path>,
) -> Result<PathBuf> {
    fs::create_dir_all(dir)?;
    if !safe_file_name(&file.file_name) {
        bail!("Ungültiger Dateiname aus dem Katalog: {:?}", file.file_name);
    }
    if !safe_url(&file.url) {
        bail!(
            "Unerwartete Download-Adresse aus dem Katalog: {:?}",
            file.url
        );
    }
    let Some(expected) = file.sha1.as_deref().map(str::to_ascii_lowercase) else {
        bail!(
            "Der Katalog liefert für {} keine Prüfsumme – Download abgebrochen",
            file.file_name
        );
    };
    let target = dir.join(&file.file_name);
    let control = dir.join(format!("{}.aria2", file.file_name));
    if control.is_file() && aria2.is_some() {
        // Unterbrochener aria2-Download: aria2 setzt ihn fort
        ctx.log(format!(
            "{}: unterbrochenen Download fortsetzen",
            file.file_name
        ));
    } else if target.is_file() {
        let _ = fs::remove_file(&control);
        ctx.log(format!(
            "{} ist bereits vorhanden – Prüfsumme prüfen",
            file.file_name
        ));
        if sha1_of(ctx, &target)? == expected {
            ctx.log("  Prüfsumme stimmt, Datei wird wiederverwendet");
            return Ok(target);
        }
        ctx.log("  Prüfsumme stimmt nicht – neu herunterladen");
        fs::remove_file(&target)?;
    }

    let out = match aria2 {
        Some(exe) => {
            let args = vec![
                format!("--dir=\"{}\"", dir.display()),
                format!("--out=\"{}\"", file.file_name),
                "--max-connection-per-server=8".into(),
                "--split=8".into(),
                "--min-split-size=16M".into(),
                "--file-allocation=none".into(),
                "--continue=true".into(),
                "--auto-file-renaming=false".into(),
                "--allow-overwrite=true".into(),
                "--max-tries=5".into(),
                "--retry-wait=5".into(),
                "--summary-interval=1".into(),
                "--console-log-level=warn".into(),
                "--enable-color=false".into(),
                format!("\"{}\"", file.url),
            ];
            system::run_killable(ctx, &exe.display().to_string(), &args)?
        }
        None => {
            let args = vec![
                "--location".into(),
                "--fail".into(),
                "--retry".into(),
                "5".into(),
                "--silent".into(),
                "--show-error".into(),
                "--output".into(),
                format!("\"{}\"", target.display()),
                format!("\"{}\"", file.url),
            ];
            system::run_killable(ctx, &system::system_exe("curl.exe"), &args)?
        }
    };
    if out.code != 0 {
        let tail: Vec<&String> = out.lines.iter().rev().take(5).collect();
        for l in tail.into_iter().rev() {
            ctx.log(format!("  {l}"));
        }
        // curl: halbfertige Datei löschen. aria2: Datei + .aria2 bleiben für die Fortsetzung liegen.
        if aria2.is_none() {
            let _ = fs::remove_file(&target);
        }
        bail!(
            "Download von {} fehlgeschlagen (Code {})",
            file.file_name,
            out.code
        );
    }
    if !target.is_file() {
        bail!("{} wurde nicht angelegt", target.display());
    }
    ctx.step(format!("Prüfsumme von {} prüfen", file.file_name));
    if sha1_of(ctx, &target)? != expected {
        let _ = fs::remove_file(&target);
        let _ = fs::remove_file(&control);
        bail!(
            "Prüfsumme von {} stimmt nicht – Datei gelöscht",
            file.file_name
        );
    }
    ctx.log(format!(
        "{} geladen ({}), SHA-1 geprüft",
        file.file_name,
        system::human(fs::metadata(&target)?.len())
    ));
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_catalog_values() {
        assert!(safe_file_name(
            "windows11.0-kb5135566-x64_3252a3d27b5f97cc344b68f79473bc2e82cac65d.msu"
        ));
        assert!(safe_file_name("SSU-26100.1-x64.CAB"));
        for bad in [
            "a\" --x.msu",
            "..\\x.msu",
            ".msu",
            "x.exe",
            "a b.msu",
            "x.msu:stream",
        ] {
            assert!(!safe_file_name(bad), "{bad}");
        }
        assert!(safe_url(
            "https://catalog.sf.dl.delivery.mp.microsoft.com/filestreamingservice/files/x/public/a.msu"
        ));
        assert!(safe_url(
            "https://catalog.s.download.windowsupdate.com/d/msdownload/a.msu"
        ));
        for bad in [
            "http://catalog.sf.dl.delivery.mp.microsoft.com/a.msu",
            "https://evil.example/a.msu",
            "https://microsoft.com.evil.example/a.msu",
            "https://user@x.microsoft.com/a.msu",
            "https://x.microsoft.com/a\" --on-download-complete=c:\\x.exe \".msu",
            "file://c:/x.msu",
        ] {
            assert!(!safe_url(bad), "{bad}");
        }
    }

    #[test]
    fn quotes_powershell_literals() {
        assert_eq!(system::ps_literal("a'b"), "'a''b'");
        assert_eq!(
            system::ps_literal("O\u{2019}Brien"),
            "'O\u{2019}\u{2019}Brien'"
        );
    }
}
