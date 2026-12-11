//! DISM-Schritte. Einbinden, Aushängen, Updates, .NET 3.5, Bereinigung, Paketliste und
//! Image-Informationen laufen über die DISM API im Hilfsprozess ([`crate::dismapi`]); nur der
//! Export (ESD → WIM, Editionen, Verkleinern) bleibt bei dism.exe – dafür hat die API keine Funktion.

use crate::dismapi::{self, ImageRec, Msg};
use crate::job::JobCtx;
use crate::system::{self, human};
use anyhow::{Result, bail};
use std::ffi::OsString;
use std::path::Path;

/// Paket ist für das Image nicht zutreffend (CBS_E_NOT_APPLICABLE).
const E_NOT_APPLICABLE: i32 = 0x800f081e_u32 as i32;
/// Neuerer Servicing Stack nötig (CBS_E_NEW_SERVICING_STACK_REQUIRED).
const E_NEED_SSU: i32 = 0x800f0823_u32 as i32;
/// Quelldateien nicht gefunden (CBS_E_SOURCE_MISSING).
const E_SOURCE_MISSING: i32 = 0x800f081f_u32 as i32;
/// Ausstehende Vorgänge im Image (CBS_E_PENDING) – z. B. ResetBase nach bestimmten Paketen.
const E_PENDING: i32 = 0x800f0806_u32 as i32;
/// Vom Benutzer abgebrochen (HRESULT_FROM_WIN32(ERROR_CANCELLED)).
const E_CANCELLED: i32 = 0x800704C7_u32 as i32;
/// Abgebrochen (HRESULT_FROM_WIN32(ERROR_REQUEST_ABORTED)) – so meldet DismMountImage den Abbruch.
const E_ABORTED: i32 = 0x800704D3_u32 as i32;
/// Datenträger voll (HRESULT_FROM_WIN32(ERROR_DISK_FULL)).
const E_DISK_FULL: i32 = 0x80070070_u32 as i32;
/// Element nicht gefunden – beim LCU im Test auch die Folge eines vollen Datenträgers.
const E_NOT_FOUND: i32 = 0x80070490_u32 as i32;
/// Modul nicht gefunden (HRESULT_FROM_WIN32(ERROR_MOD_NOT_FOUND)). Laut Microsoft bekannt, wenn das
/// kumulative Update (als Träger des Servicing Stack) in WinRE bzw. boot.wim eingespielt wird.
pub const E_MOD_NOT_FOUND: i32 = 0x8007007E_u32 as i32;
/// Neustart erforderlich – bei Offline-Images ohne Bedeutung (Exit-Code von dism.exe bzw. HRESULT).
const REBOOT_REQUIRED: i32 = 3010;
const REBOOT_REQUIRED_HR: i32 = 0x80070BC2_u32 as i32;

/// Freier Platz, unter dem vor dem Einspielen von Updates gewarnt wird. Gemessen (VM-Test, eine
/// Edition, LCU 4,7 GB): Einbinden und LCU belegten bis zu 26 GB; dazu etwas Reserve.
pub const UPDATE_SPACE: u64 = 30 * 1024 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct Edition {
    pub index: u32,
    pub name: String,
}

/// Ein Paket im eingebundenen Image (Zustand in der Schreibweise von dism.exe).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Package {
    pub identity: String,
    pub state: String,
}

pub enum PackageResult {
    Installed,
    NotApplicable,
    /// 0x8007007E, nur wenn beim Aufruf ausdrücklich toleriert (WinRE, boot.wim)
    ModNotFound,
}

fn arg(key: &str, path: &Path) -> String {
    format!("/{key}:\"{}\"", path.display())
}

/// dism.exe (nur noch für den Export). Protokoll und Arbeitsdateien wie bei der API im Arbeitsordner.
fn dism(ctx: &JobCtx, args: Vec<String>, log_dir: &Path) -> Result<system::Output> {
    let scratch = log_dir.join("scratch");
    std::fs::create_dir_all(&scratch)?;
    let mut all = vec![
        "/English".to_string(),
        arg("LogPath", &log_dir.join("dism.log")),
        arg("ScratchDir", &scratch),
    ];
    all.extend(args);
    system::run(ctx, &system::system_exe("dism.exe"), &all, true)
}

fn check(out: &system::Output, what: &str) -> Result<()> {
    match out.code {
        0 | REBOOT_REQUIRED => Ok(()),
        c => fail(what, c, "", None),
    }
}

fn fail(what: &str, code: i32, msg: &str, dir: Option<&Path>) -> Result<()> {
    if code == E_CANCELLED || code == E_ABORTED {
        bail!("Vom Benutzer abgebrochen");
    }
    let mut text = format!(
        "{what} fehlgeschlagen (DISM-Code 0x{:08X}){}",
        code as u32,
        hint(code)
    );
    if !msg.trim().is_empty() {
        text.push_str(&format!(": {}", msg.trim()));
    }
    // Ein voller Datenträger zeigt sich beim LCU auch als 0x80070490 – freien Platz nennen.
    if (code == E_DISK_FULL || code == E_NOT_FOUND)
        && let Some(free) = dir.and_then(system::free_space)
        && free < UPDATE_SPACE
    {
        text.push_str(&format!(
            ". Auf dem Laufwerk des Arbeitsordners sind nur noch {} frei – ein großes kumulatives \
             Update hat im Test beim Einspielen bis zu 26 GB belegt.",
            human(free)
        ));
    }
    bail!(text)
}

fn hint(code: i32) -> &'static str {
    match code {
        E_NEED_SSU => " – zuerst das Servicing-Stack-Update (SSU) integrieren",
        E_SOURCE_MISSING => " – Quelldateien fehlen (bei .NET 3.5: sources\\sxs prüfen)",
        E_PENDING => {
            " – im Image stehen noch ausstehende Vorgänge an (Reihenfolge der Schritte prüfen)"
        }
        E_DISK_FULL => " – Datenträger voll",
        740 => " – Administratorrechte erforderlich",
        _ => "",
    }
}

/// Ergebnis eines Aufrufs im Hilfsprozess.
#[derive(Default)]
struct ApiOut {
    hr: i32,
    msg: String,
    packages: Vec<Package>,
    images: Vec<ImageRec>,
}

impl ApiOut {
    fn check(&self, what: &str, dir: Option<&Path>) -> Result<()> {
        if self.hr >= 0 || self.hr == REBOOT_REQUIRED_HR {
            Ok(())
        } else {
            fail(what, self.hr, &self.msg, dir)
        }
    }
}

/// Führt einen DISM-API-Befehl im Hilfsprozess aus (Protokoll in `log_dir\\dism.log`,
/// DISM-Arbeitsdateien in `log_dir\\scratch`). Aushängen und Aufräumen sind nicht abbrechbar,
/// damit sie auch nach einem Abbruch zu Ende laufen.
fn api(ctx: &JobCtx, log_dir: &Path, cmd: &str, args: Vec<OsString>) -> Result<ApiOut> {
    let cancellable = !matches!(cmd, "unmount" | "cleanup-mountpoints");
    let scratch = log_dir.join("scratch");
    std::fs::create_dir_all(&scratch)?;
    let shown: Vec<String> = args
        .iter()
        .map(|a| format!("\"{}\"", a.to_string_lossy()))
        .collect();
    ctx.log(format!("> DISM API {cmd} {}", shown.join(" ")));
    let mut all: Vec<OsString> = vec![
        dismapi::HELPER_CMD.into(),
        log_dir.join("dism.log").into(),
        scratch.into(),
        cmd.into(),
    ];
    all.extend(args);
    let mut out = ApiOut::default();
    let mut result = None;
    let code = system::run_helper(ctx, &all, cancellable, &mut |line| match Msg::parse(line) {
        Some(Msg::Progress(p)) => ctx.progress(Some(p)),
        Some(Msg::Log(t)) => ctx.log(format!("  {t}")),
        Some(Msg::Package(p)) => out.packages.push(p),
        Some(Msg::Image(i)) => out.images.push(i),
        Some(Msg::Result { hr, msg }) => result = Some((hr, msg)),
        None => ctx.log(format!("  {line}")),
    })?;
    let Some((hr, msg)) = result else {
        bail!("DISM-Hilfsprozess ohne Ergebnis beendet (Exit-Code {code})");
    };
    out.hr = hr;
    out.msg = msg;
    Ok(out)
}

/// Version und Architektur eines Images.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageInfo {
    /// z. B. `x64` oder `arm64` (klein geschrieben)
    pub arch: String,
    /// Build, z. B. 26300
    pub build: u32,
    /// Update-Stand (ServicePack Build), z. B. 9457
    pub revision: u32,
}

impl ImageInfo {
    pub fn display(&self) -> String {
        format!("{}.{} ({})", self.build, self.revision, self.arch)
    }
}

/// Liest die Editionen einer install.wim/install.esd und Version/Architektur der ersten Edition.
pub fn read_image(ctx: &JobCtx, image: &Path, log_dir: &Path) -> Result<(Vec<Edition>, ImageInfo)> {
    let out = api(ctx, log_dir, "image-info", vec![image.into()])?;
    out.check("Editionen lesen", None)?;
    let Some(first) = out.images.first() else {
        bail!("Keine Editionen in {} gefunden", image.display());
    };
    Ok((out.images.iter().map(edition).collect(), image_info(first)))
}

fn edition(r: &ImageRec) -> Edition {
    Edition {
        index: r.index,
        name: r.name.clone(),
    }
}

fn image_info(r: &ImageRec) -> ImageInfo {
    ImageInfo {
        arch: r.arch.to_lowercase(),
        build: r.build,
        revision: r.revision,
    }
}

/// Exportiert einen Index in eine (neue oder bestehende) WIM. Funktioniert auch für ESD → WIM.
/// `bootable` markiert den exportierten Index in der Ziel-WIM als bootfähig (`/Bootable`, nur für
/// Windows-PE-Images: boot.wim, WinRE). Das Boot-Flag gehört zum WIM-Header und wird beim Export
/// sonst nicht übernommen.
pub fn export(
    ctx: &JobCtx,
    src: &Path,
    index: u32,
    dst: &Path,
    bootable: bool,
    log_dir: &Path,
) -> Result<()> {
    let args = export_args(src, index, dst, !dst.exists(), bootable);
    let out = dism(ctx, args, log_dir)?;
    check(&out, &format!("Export von Index {index}"))
}

fn export_args(src: &Path, index: u32, dst: &Path, create: bool, bootable: bool) -> Vec<String> {
    let mut args = vec![
        "/Export-Image".into(),
        arg("SourceImageFile", src),
        format!("/SourceIndex:{index}"),
        arg("DestinationImageFile", dst),
    ];
    // Kompression nur beim Anlegen angeben; beim Anhängen gilt die der bestehenden Datei.
    if create {
        args.push("/Compress:max".into());
    }
    if bootable {
        args.push("/Bootable".into());
    }
    args.push("/CheckIntegrity".into());
    args
}

/// Liest den bootfähigen Index aus dem WIM-Header (0 = keiner markiert).
pub fn boot_index(wim: &Path) -> Result<u32> {
    use std::io::Read;
    let mut header = [0u8; WIM_HEADER_LEN];
    std::fs::File::open(wim)
        .and_then(|mut f| f.read_exact(&mut header))
        .map_err(|e| {
            anyhow::anyhow!("Kann den WIM-Header von {} nicht lesen: {e}", wim.display())
        })?;
    parse_boot_index(&header)
        .ok_or_else(|| anyhow::anyhow!("{} ist keine gültige WIM-Datei", wim.display()))
}

/// Länge des WIM-Headers; darin liegt der Boot-Index (u32, little endian) bei Offset 0x78.
const WIM_HEADER_LEN: usize = 208;
const WIM_BOOT_INDEX_OFFSET: usize = 0x78;

fn parse_boot_index(header: &[u8]) -> Option<u32> {
    if header.len() < WIM_HEADER_LEN || &header[..8] != b"MSWIM\0\0\0" {
        return None;
    }
    let raw = &header[WIM_BOOT_INDEX_OFFSET..WIM_BOOT_INDEX_OFFSET + 4];
    Some(u32::from_le_bytes(raw.try_into().ok()?))
}

pub fn mount(ctx: &JobCtx, wim: &Path, index: u32, dir: &Path, log_dir: &Path) -> Result<()> {
    let args = vec![wim.into(), index.to_string().into(), dir.into()];
    let out = api(ctx, log_dir, "mount", args)?;
    out.check(&format!("Einbinden von Index {index}"), Some(log_dir))
}

/// Bindet einen Index schreibgeschützt ein (nur zum Lesen von Dateien; danach mit Verwerfen aushängen).
pub fn mount_readonly(
    ctx: &JobCtx,
    wim: &Path,
    index: u32,
    dir: &Path,
    log_dir: &Path,
) -> Result<()> {
    let args = vec![
        wim.into(),
        index.to_string().into(),
        dir.into(),
        "ro".into(),
    ];
    let out = api(ctx, log_dir, "mount", args)?;
    out.check(
        &format!("Schreibgeschütztes Einbinden von Index {index}"),
        Some(log_dir),
    )
}

pub fn unmount(ctx: &JobCtx, dir: &Path, commit: bool, log_dir: &Path) -> Result<()> {
    let mode = if commit { "commit" } else { "discard" };
    let out = api(ctx, log_dir, "unmount", vec![dir.into(), mode.into()])?;
    out.check("Aushängen des Images", Some(log_dir))
}

/// Räumt verwaiste Einbindungen auf (wie `dism /Cleanup-Mountpoints`).
pub fn cleanup_mountpoints(ctx: &JobCtx, log_dir: &Path) -> Result<()> {
    let out = api(ctx, log_dir, "cleanup-mountpoints", Vec::new())?;
    out.check("Einbindungen aufräumen", None)
}

pub fn enable_netfx3(ctx: &JobCtx, dir: &Path, sxs: &Path, log_dir: &Path) -> Result<()> {
    let out = api(ctx, log_dir, "netfx3", vec![dir.into(), sxs.into()])?;
    out.check(".NET Framework 3.5 aktivieren", Some(log_dir))
}

/// Spielt ein Paket ein. `tolerate_mod_not_found`: 0x8007007E nicht als Fehler werten (nur WinRE
/// und boot.wim, siehe [`E_MOD_NOT_FOUND`]).
pub fn add_package(
    ctx: &JobCtx,
    dir: &Path,
    pkg: &Path,
    log_dir: &Path,
    tolerate_mod_not_found: bool,
) -> Result<PackageResult> {
    let out = api(ctx, log_dir, "add", vec![dir.into(), pkg.into()])?;
    if out.hr == E_NOT_APPLICABLE {
        return Ok(PackageResult::NotApplicable);
    }
    if tolerate_mod_not_found && out.hr == E_MOD_NOT_FOUND {
        return Ok(PackageResult::ModNotFound);
    }
    let name = pkg
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    out.check(&format!("Update {name}"), Some(log_dir))?;
    Ok(PackageResult::Installed)
}

/// Liest die Paketliste des eingebundenen Images (sortiert). Die API listet auch die
/// Features-on-Demand-Pakete, die `dism /Get-Packages` ausblendet. Die Liste kommt nicht ins Protokoll.
pub fn get_packages(ctx: &JobCtx, dir: &Path, log_dir: &Path) -> Result<Vec<Package>> {
    let mut out = api(ctx, log_dir, "packages", vec![dir.into()])?;
    out.check("Paketliste lesen", None)?;
    if out.packages.is_empty() {
        bail!("Paketliste des Images ist leer oder nicht lesbar");
    }
    out.packages.sort();
    Ok(std::mem::take(&mut out.packages))
}

/// Unterschied zweier Paketlisten als lesbare Zeilen; leer = keine Änderung.
pub fn diff_packages(before: &[Package], after: &[Package]) -> Vec<String> {
    let mut out = Vec::new();
    for a in after {
        match before.iter().find(|b| b.identity == a.identity) {
            None => out.push(format!("neu: {} ({})", a.identity, a.state)),
            Some(b) if b.state != a.state => out.push(format!(
                "geändert: {} ({} → {})",
                a.identity, b.state, a.state
            )),
            _ => {}
        }
    }
    for b in before {
        if !after.iter().any(|a| a.identity == b.identity) {
            out.push(format!("entfernt: {} ({})", b.identity, b.state));
        }
    }
    out
}

/// .NET-Framework-Updates erkennt man am Dateinamen, z. B. `windows11.0-kb5127694-x64-ndp481_….msu`.
/// Sie gehören laut Microsoft hinter die Bereinigung und die .NET-3.5-Aktivierung.
pub fn is_dotnet_update(path: &Path) -> bool {
    path.file_name()
        .map(|n| n.to_string_lossy().to_lowercase().contains("-ndp"))
        .unwrap_or(false)
}

/// Komponentenbereinigung. `Ok(false)`: DISM meldet ausstehende Vorgänge (0x800f0806) –
/// wie in Microsofts Beispielskript nur eine Warnung, das Image bleibt gültig.
pub fn cleanup(ctx: &JobCtx, dir: &Path, log_dir: &Path) -> Result<bool> {
    let out = api(ctx, log_dir, "clean", vec![dir.into()])?;
    if out.hr == E_PENDING {
        return Ok(false);
    }
    out.check("Komponentenbereinigung", Some(log_dir))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_dotnet_updates() {
        assert!(is_dotnet_update(Path::new(
            "C:/u/windows11.0-kb5127694-x64-ndp481_a1a6f6d3c61e46a77278881fc5f7245bcf09ce3f.msu"
        )));
        assert!(!is_dotnet_update(Path::new(
            "C:/u/windows11.0-kb5043080-x64_953449672073f8fb99badb4cc6d5d7849b9c83e8.msu"
        )));
        assert!(!is_dotnet_update(Path::new("C:/u/ssu-26100.1.cab")));
    }

    #[test]
    fn parses_and_diffs_packages() {
        let pkg = |identity: &str, state: &str| Package {
            identity: identity.into(),
            state: state.into(),
        };
        let mut after = vec![
            pkg(
                "Package_for_RollupFix~31bf3856ad364e35~amd64~~26100.9974.1.23",
                "Installed",
            ),
            pkg(
                "Microsoft-Windows-NetFx3-OnDemand-Package~31bf3856ad364e35~amd64~~10.0.26100.1",
                "Install Pending",
            ),
        ];
        after.sort();
        assert_eq!(after.len(), 2);
        assert_eq!(
            after[0].identity,
            "Microsoft-Windows-NetFx3-OnDemand-Package~31bf3856ad364e35~amd64~~10.0.26100.1"
        );
        assert_eq!(after[0].state, "Install Pending");
        assert!(diff_packages(&after, &after).is_empty());

        let mut before = vec![after[1].clone()];
        before.push(Package {
            identity: "Package_for_KB1~x".into(),
            state: "Staged".into(),
        });
        before.sort();
        let d = diff_packages(&before, &after);
        assert_eq!(d.len(), 2);
        assert!(d[0].starts_with("neu: Microsoft-Windows-NetFx3"));
        assert!(d[1].starts_with("entfernt: Package_for_KB1~x (Staged)"));

        let mut changed = after.clone();
        changed[1].state = "Superseded".into();
        assert_eq!(
            diff_packages(&after, &changed),
            vec![
                "geändert: Package_for_RollupFix~31bf3856ad364e35~amd64~~26100.9974.1.23 (Installed → Superseded)"
                    .to_string()
            ]
        );
    }

    #[test]
    fn maps_image_records() {
        let r = ImageRec {
            index: 6,
            name: "Windows 11 Pro".into(),
            arch: "x64".into(),
            build: 26300,
            revision: 9457,
        };
        let e = edition(&r);
        assert_eq!((e.index, e.name.as_str()), (6, "Windows 11 Pro"));
        assert_eq!(image_info(&r).display(), "26300.9457 (x64)");
    }

    #[test]
    fn export_marks_bootable_index() {
        let a = export_args(Path::new("a.wim"), 2, Path::new("b.wim"), true, true);
        assert_eq!(
            a,
            vec![
                "/Export-Image",
                "/SourceImageFile:\"a.wim\"",
                "/SourceIndex:2",
                "/DestinationImageFile:\"b.wim\"",
                "/Compress:max",
                "/Bootable",
                "/CheckIntegrity",
            ]
        );
        let a = export_args(Path::new("a.wim"), 1, Path::new("b.wim"), false, false);
        assert!(!a.iter().any(|x| x == "/Bootable" || x == "/Compress:max"));
    }

    #[test]
    fn reads_boot_index_from_header() {
        let mut h = vec![0u8; WIM_HEADER_LEN];
        h[..8].copy_from_slice(b"MSWIM\0\0\0");
        h[WIM_BOOT_INDEX_OFFSET..WIM_BOOT_INDEX_OFFSET + 4].copy_from_slice(&2u32.to_le_bytes());
        assert_eq!(parse_boot_index(&h), Some(2));
        h[0] = b'X';
        assert_eq!(parse_boot_index(&h), None);
        assert_eq!(parse_boot_index(&[0u8; 16]), None);
    }

    #[test]
    fn cancel_and_reboot_codes() {
        let out = |hr| ApiOut {
            hr,
            ..ApiOut::default()
        };
        assert!(out(1).check("x", None).is_ok());
        assert!(out(REBOOT_REQUIRED_HR).check("x", None).is_ok());
        let e = out(E_ABORTED).check("x", None).unwrap_err().to_string();
        assert_eq!(e, "Vom Benutzer abgebrochen");
        let e = out(E_NEED_SSU)
            .check("Update a.msu", None)
            .unwrap_err()
            .to_string();
        assert!(e.starts_with("Update a.msu fehlgeschlagen (DISM-Code 0x800F0823) – zuerst"));
    }
}
