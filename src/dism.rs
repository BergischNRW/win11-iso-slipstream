//! Aufrufe von dism.exe (Befehle wie auf woshub.com/add-updates-into-windows-image).

use crate::job::JobCtx;
use crate::system;
use anyhow::{Result, bail};
use std::path::Path;

/// Paket ist für das Image nicht zutreffend (CBS_E_NOT_APPLICABLE).
const E_NOT_APPLICABLE: i32 = 0x800f081e_u32 as i32;
/// Neuerer Servicing Stack nötig (CBS_E_NEW_SERVICING_STACK_REQUIRED).
const E_NEED_SSU: i32 = 0x800f0823_u32 as i32;
/// Quelldateien nicht gefunden (CBS_E_SOURCE_MISSING).
const E_SOURCE_MISSING: i32 = 0x800f081f_u32 as i32;
/// Ausstehende Vorgänge im Image (CBS_E_PENDING) – z. B. ResetBase nach bestimmten Paketen.
const E_PENDING: i32 = 0x800f0806_u32 as i32;
/// Neustart erforderlich – bei Offline-Images ohne Bedeutung.
const REBOOT_REQUIRED: i32 = 3010;

#[derive(Clone, Debug)]
pub struct Edition {
    pub index: u32,
    pub name: String,
    pub description: String,
    pub size: String,
}

/// Ein Paket im eingebundenen Image (`/Get-Packages`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Package {
    pub identity: String,
    pub state: String,
}

pub enum PackageResult {
    Installed,
    NotApplicable,
}

fn arg(key: &str, path: &Path) -> String {
    format!("/{key}:\"{}\"", path.display())
}

fn dism(ctx: &JobCtx, args: Vec<String>, log_dir: &Path) -> Result<system::Output> {
    dism_run(ctx, args, log_dir, true)
}

fn dism_run(
    ctx: &JobCtx,
    args: Vec<String>,
    log_dir: &Path,
    log_output: bool,
) -> Result<system::Output> {
    let mut all = vec![
        "/English".to_string(),
        arg("LogPath", &log_dir.join("dism.log")),
    ];
    all.extend(args);
    system::run(ctx, &system::system_exe("dism.exe"), &all, log_output)
}

fn check(out: &system::Output, what: &str) -> Result<()> {
    match out.code {
        0 | REBOOT_REQUIRED => Ok(()),
        c => bail!(
            "{what} fehlgeschlagen (DISM-Code 0x{:08X}){}",
            c as u32,
            hint(c)
        ),
    }
}

fn hint(code: i32) -> &'static str {
    match code {
        E_NEED_SSU => " – zuerst das Servicing-Stack-Update (SSU) integrieren",
        E_SOURCE_MISSING => " – Quelldateien fehlen (bei .NET 3.5: sources\\sxs prüfen)",
        E_PENDING => {
            " – im Image stehen noch ausstehende Vorgänge an (Reihenfolge der Schritte prüfen)"
        }
        740 => " – Administratorrechte erforderlich",
        _ => "",
    }
}

/// Liest die Editionen (Indexe) einer install.wim/install.esd.
pub fn get_wim_info(ctx: &JobCtx, image: &Path, log_dir: &Path) -> Result<Vec<Edition>> {
    let out = dism(
        ctx,
        vec!["/Get-WimInfo".into(), arg("WimFile", image)],
        log_dir,
    )?;
    check(&out, "Editionen lesen")?;
    let editions = parse_wim_info(&out.lines);
    if editions.is_empty() {
        bail!("Keine Editionen in {} gefunden", image.display());
    }
    Ok(editions)
}

pub fn parse_wim_info(lines: &[String]) -> Vec<Edition> {
    let mut list: Vec<Edition> = Vec::new();
    for line in lines {
        let Some((key, value)) = line.split_once(" : ") else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim().to_string());
        match key {
            "Index" => {
                if let Ok(index) = value.parse() {
                    list.push(Edition {
                        index,
                        name: String::new(),
                        description: String::new(),
                        size: String::new(),
                    });
                }
            }
            "Name" => {
                if let Some(e) = list.last_mut() {
                    e.name = value;
                }
            }
            "Description" => {
                if let Some(e) = list.last_mut() {
                    e.description = value;
                }
            }
            "Size" => {
                if let Some(e) = list.last_mut() {
                    e.size = value;
                }
            }
            _ => {}
        }
    }
    list
}

/// Version und Architektur eines Images (aus `/Get-WimInfo /Index:n`).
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

pub fn get_image_info(ctx: &JobCtx, image: &Path, index: u32, log_dir: &Path) -> Result<ImageInfo> {
    let out = dism(
        ctx,
        vec![
            "/Get-WimInfo".into(),
            arg("WimFile", image),
            format!("/Index:{index}"),
        ],
        log_dir,
    )?;
    check(&out, "Image-Version lesen")?;
    parse_image_info(&out.lines).ok_or_else(|| anyhow::anyhow!("Version/Architektur nicht erkannt"))
}

pub fn parse_image_info(lines: &[String]) -> Option<ImageInfo> {
    let (mut arch, mut build, mut revision) = (None, None, None);
    for line in lines {
        let Some((key, value)) = line.split_once(" : ") else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "Architecture" => arch = Some(value.to_lowercase()),
            // "10.0.26300"
            "Version" => build = value.rsplit('.').next().and_then(|b| b.parse().ok()),
            "ServicePack Build" => revision = value.parse().ok(),
            _ => {}
        }
    }
    Some(ImageInfo {
        arch: arch?,
        build: build?,
        revision: revision.unwrap_or(0),
    })
}

/// Exportiert einen Index in eine (neue oder bestehende) WIM. Funktioniert auch für ESD → WIM.
pub fn export(ctx: &JobCtx, src: &Path, index: u32, dst: &Path, log_dir: &Path) -> Result<()> {
    let mut args = vec![
        "/Export-Image".into(),
        arg("SourceImageFile", src),
        format!("/SourceIndex:{index}"),
        arg("DestinationImageFile", dst),
    ];
    // Kompression nur beim Anlegen angeben; beim Anhängen gilt die der bestehenden Datei.
    if !dst.exists() {
        args.push("/Compress:max".into());
    }
    args.push("/CheckIntegrity".into());
    let out = dism(ctx, args, log_dir)?;
    check(&out, &format!("Export von Index {index}"))
}

pub fn mount(ctx: &JobCtx, wim: &Path, index: u32, dir: &Path, log_dir: &Path) -> Result<()> {
    let out = dism(
        ctx,
        vec![
            "/Mount-Image".into(),
            arg("ImageFile", wim),
            format!("/Index:{index}"),
            arg("MountDir", dir),
        ],
        log_dir,
    )?;
    check(&out, &format!("Einbinden von Index {index}"))
}

pub fn unmount(ctx: &JobCtx, dir: &Path, commit: bool, log_dir: &Path) -> Result<()> {
    let mode = if commit { "/Commit" } else { "/Discard" };
    let out = dism(
        ctx,
        vec!["/Unmount-Image".into(), arg("MountDir", dir), mode.into()],
        log_dir,
    )?;
    check(&out, "Aushängen des Images")
}

pub fn enable_netfx3(ctx: &JobCtx, dir: &Path, sxs: &Path, log_dir: &Path) -> Result<()> {
    let out = dism(
        ctx,
        vec![
            arg("Image", dir),
            "/Enable-Feature".into(),
            "/FeatureName:NetFx3".into(),
            "/All".into(),
            "/LimitAccess".into(),
            arg("Source", sxs),
        ],
        log_dir,
    )?;
    check(&out, ".NET Framework 3.5 aktivieren")
}

pub fn add_package(ctx: &JobCtx, dir: &Path, pkg: &Path, log_dir: &Path) -> Result<PackageResult> {
    let out = dism(
        ctx,
        vec![
            arg("Image", dir),
            "/Add-Package".into(),
            arg("PackagePath", pkg),
        ],
        log_dir,
    )?;
    if out.code == E_NOT_APPLICABLE {
        return Ok(PackageResult::NotApplicable);
    }
    let name = pkg
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    check(&out, &format!("Update {name}"))?;
    Ok(PackageResult::Installed)
}

/// Liest die Paketliste des eingebundenen Images (sortiert). Die lange Ausgabe kommt nicht ins Protokoll.
pub fn get_packages(ctx: &JobCtx, dir: &Path, log_dir: &Path) -> Result<Vec<Package>> {
    let out = dism_run(
        ctx,
        vec![arg("Image", dir), "/Get-Packages".into()],
        log_dir,
        false,
    )?;
    check(&out, "Paketliste lesen")?;
    let list = parse_packages(&out.lines);
    if list.is_empty() {
        bail!("Paketliste des Images ist leer oder nicht lesbar");
    }
    Ok(list)
}

pub fn parse_packages(lines: &[String]) -> Vec<Package> {
    let mut list: Vec<Package> = Vec::new();
    for line in lines {
        let Some((key, value)) = line.split_once(" : ") else {
            continue;
        };
        let value = value.trim().to_string();
        match key.trim() {
            "Package Identity" => list.push(Package {
                identity: value,
                state: String::new(),
            }),
            "State" => {
                if let Some(p) = list.last_mut() {
                    p.state = value;
                }
            }
            _ => {}
        }
    }
    list.sort();
    list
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
    let out = dism(
        ctx,
        vec![
            arg("Image", dir),
            "/Cleanup-Image".into(),
            "/StartComponentCleanup".into(),
            "/ResetBase".into(),
        ],
        log_dir,
    )?;
    if out.code == E_PENDING {
        return Ok(false);
    }
    check(&out, "Komponentenbereinigung")?;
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
    fn parses_image_info() {
        let text = "Details for image : D:\\sources\\install.wim\n\nIndex : 5\nName : Windows 11 Pro\n\
                    Architecture : x64\nHal : <undefined>\nVersion : 10.0.26300\nServicePack Build : 9457\n\
                    ServicePack Level : 0\nEdition : Professional\n";
        let lines: Vec<String> = text.lines().map(String::from).collect();
        let i = parse_image_info(&lines).unwrap();
        assert_eq!(
            i,
            ImageInfo {
                arch: "x64".into(),
                build: 26300,
                revision: 9457
            }
        );
        assert!(parse_image_info(&["Index : 1".to_string()]).is_none());
    }

    #[test]
    fn parses_and_diffs_packages() {
        let text = "Packages listing:\n\n\
                    Package Identity : Package_for_RollupFix~31bf3856ad364e35~amd64~~26100.9974.1.23\n\
                    State : Installed\nRelease Type : Security Update\nInstall Time : 09.11.2026 12:45\n\n\
                    Package Identity : Microsoft-Windows-NetFx3-OnDemand-Package~31bf3856ad364e35~amd64~~10.0.26100.1\n\
                    State : Install Pending\nRelease Type : OnDemand Pack\nInstall Time : \n\n\
                    The operation completed successfully.";
        let lines: Vec<String> = text.lines().map(String::from).collect();
        let after = parse_packages(&lines);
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
    fn parses_wim_info() {
        let text = "Deployment Image Servicing and Management tool\nVersion: 10.0.26100.1\n\n\
                    Details for image : D:\\sources\\install.wim\n\n\
                    Index : 1\nName : Windows 11 Home\nDescription : Windows 11 Home\nSize : 18,845,321,234 bytes\n\n\
                    Index : 6\nName : Windows 11 Pro\nDescription : Windows 11 Pro\nSize : 19,001 bytes\n\n\
                    The operation completed successfully.";
        let lines: Vec<String> = text.lines().map(String::from).collect();
        let e = parse_wim_info(&lines);
        assert_eq!(e.len(), 2);
        assert_eq!(e[1].index, 6);
        assert_eq!(e[1].name, "Windows 11 Pro");
        assert_eq!(e[0].size, "18,845,321,234 bytes");
    }
}
