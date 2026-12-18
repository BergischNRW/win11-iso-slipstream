//! Ablaufsteuerung: ISO einlesen und ISO aktualisieren (läuft in einem Hintergrund-Thread).

use crate::catalog::{self, Offer};
use crate::dism::{self, Edition, ImageInfo, PackageResult};
use crate::download;
use crate::iso;
use crate::paths;
use crate::secureboot;
use crate::store;
use crate::system::{self, human};
use anyhow::{Context, Result, bail};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Markierungsdatei: Nur Arbeitsordner mit dieser Datei werden vom Tool geleert.
const MARKER: &str = ".win11-iso-slipstream";
/// Lokale Kopie der Quell-ISO, falls sie sich am Ursprungsort nicht einbinden lässt.
const LOCAL_ISO: &str = "quelle.iso";

pub enum Event {
    Log(String),
    Step(String),
    Progress(Option<f32>),
    Analyzed(Analysis),
    /// Ergebnis der Update-Suche
    Searched(Vec<Offer>),
    /// Alle Dateien eines Angebots sind geladen (in Installationsreihenfolge)
    Downloaded {
        offer_id: String,
        files: Vec<PathBuf>,
    },
    /// „ISO aktualisieren“ beginnt, den Arbeitsordner zu verändern (danach neu einlesen)
    WorkDirChanged,
    Finished(Result<String, String>),
}

pub struct Analysis {
    pub label: String,
    pub image_file: String,
    pub editions: Vec<Edition>,
    /// Version/Architektur (aus der ersten Edition); `None`, wenn nicht lesbar
    pub image: Option<ImageInfo>,
}

pub struct AnalyzeConfig {
    pub source_iso: PathBuf,
    pub work_dir: PathBuf,
    /// Update-Dateien, die der folgende Auftrag verwenden soll: Sie gelten vor dem Aufräumen des
    /// Update-Speichers als genutzt und werden deshalb nicht gelöscht.
    pub in_use: Vec<PathBuf>,
}

pub struct SearchConfig {
    pub work_dir: PathBuf,
    pub image: ImageInfo,
    /// Auch Safe OS und Setup Dynamic Updates suchen (Schalter „Setup und Wiederherstellung aktualisieren“)
    pub media_update: bool,
}

pub struct DownloadConfig {
    pub work_dir: PathBuf,
    pub offers: Vec<Offer>,
}

pub struct BuildConfig {
    pub source_iso: PathBuf,
    pub work_dir: PathBuf,
    pub output_iso: PathBuf,
    pub label: String,
    /// Indexe der Quell-Image-Datei, die erhalten bleiben
    pub keep_indexes: Vec<u32>,
    /// Updates für install.wim (in Listenreihenfolge); die Nicht-.NET-Pakete gehen bei
    /// `media_update` auch in WinRE und boot.wim
    pub updates: Vec<PathBuf>,
    pub netfx3: bool,
    pub cleanup: bool,
    pub efi_noprompt: bool,
    /// WinRE, boot.wim und Setup-Dateien des Mediums aktualisieren (Dynamic Update)
    pub media_update: bool,
    /// UEFI-Bootdateien mit „Windows UEFI CA 2023“ aus dem Image aufs Medium übernehmen
    pub boot_2023: bool,
    /// Safe OS Dynamic Updates (.cab) für WinRE
    pub safe_os: Vec<PathBuf>,
    /// Setup Dynamic Updates (.cab) für `sources` des Mediums
    pub setup_du: Vec<PathBuf>,
}

pub struct JobCtx {
    tx: Sender<Event>,
    cancel: Arc<AtomicBool>,
    repaint: Box<dyn Fn() + Send + Sync>,
    log_file: Mutex<Option<File>>,
    start: Instant,
}

impl JobCtx {
    pub fn log(&self, msg: impl Into<String>) {
        let msg = msg.into();
        let secs = self.start.elapsed().as_secs();
        let line = format!(
            "[{:02}:{:02}:{:02}] {msg}",
            secs / 3600,
            secs / 60 % 60,
            secs % 60
        );
        if let Some(f) = self
            .log_file
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_mut()
        {
            let _ = writeln!(f, "{line}");
        }
        let _ = self.tx.send(Event::Log(line));
        (self.repaint)();
    }

    pub fn step(&self, msg: impl Into<String>) {
        let msg = msg.into();
        self.log(format!("== {msg}"));
        let _ = self.tx.send(Event::Step(msg));
        (self.repaint)();
    }

    pub fn progress(&self, p: Option<f32>) {
        let _ = self.tx.send(Event::Progress(p));
        (self.repaint)();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    pub fn check_cancel(&self) -> Result<()> {
        if self.cancel.load(Ordering::Relaxed) {
            bail!("Vom Benutzer abgebrochen");
        }
        Ok(())
    }

    fn open_log(&self, path: &Path) {
        let f = OpenOptions::new().create(true).append(true).open(path).ok();
        *self
            .log_file
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = f;
    }

    fn send(&self, e: Event) {
        let _ = self.tx.send(e);
        (self.repaint)();
    }
}

fn spawn<F>(tx: Sender<Event>, cancel: Arc<AtomicBool>, repaint: Box<dyn Fn() + Send + Sync>, f: F)
where
    F: FnOnce(&JobCtx) -> Result<String> + Send + 'static,
{
    std::thread::spawn(move || {
        let ctx = JobCtx {
            tx,
            cancel,
            repaint,
            log_file: Mutex::new(None),
            start: Instant::now(),
        };
        let result = f(&ctx);
        if let Err(e) = &result {
            ctx.log(format!("FEHLER: {e:#}"));
        }
        ctx.progress(None);
        ctx.send(Event::Finished(result.map_err(|e| format!("{e:#}"))));
    });
}

struct WorkDir {
    root: PathBuf,
    iso: PathBuf,
    mount: PathBuf,
    /// Einbindung von winre.wim (gleichzeitig mit einer Edition der install.wim)
    mount_re: PathBuf,
    /// Einbindung von boot.wim
    mount_boot: PathBuf,
    /// Zwischenablage: WinRE, gesicherte setup.exe, UEFI-Bootdateien 2023
    media: PathBuf,
    updates: PathBuf,
    /// Update-Speicher: heruntergeladene Updates, bleiben über Läufe hinweg erhalten
    /// (einzelne exe: `<Arbeitsordner>\downloads`, installiert: zentral, siehe `paths::dirs`)
    downloads: PathBuf,
    /// Hilfsprogramme (aria2)
    tools: PathBuf,
}

impl WorkDir {
    fn new(root: &Path) -> WorkDir {
        let dirs = paths::dirs(root);
        WorkDir {
            root: root.to_path_buf(),
            iso: root.join("iso"),
            mount: root.join("mount"),
            mount_re: root.join("mount-re"),
            mount_boot: root.join("mount-boot"),
            media: root.join("medien"),
            updates: root.join("updates"),
            downloads: dirs.store,
            tools: dirs.tools,
        }
    }
}

// ---------------------------------------------------------------------------
// ISO einlesen
// ---------------------------------------------------------------------------

pub fn spawn_analyze(
    cfg: AnalyzeConfig,
    tx: Sender<Event>,
    cancel: Arc<AtomicBool>,
    repaint: Box<dyn Fn() + Send + Sync>,
) {
    spawn(tx, cancel, repaint, move |ctx| analyze(ctx, &cfg));
}

fn analyze(ctx: &JobCtx, cfg: &AnalyzeConfig) -> Result<String> {
    system::ensure_windows()?;
    if !cfg.source_iso.is_file() {
        bail!("Quell-ISO {} nicht gefunden", cfg.source_iso.display());
    }
    check_work_dir(&cfg.work_dir)?;
    let work = WorkDir::new(&cfg.work_dir);
    prepare_work_dir(ctx, &work, &cfg.source_iso)?;
    ctx.open_log(&work.root.join("protokoll.log"));
    // Update-Speicher aufräumen, solange noch nichts geladen wird (einzelne exe: der Speicher
    // hängt am Arbeitsordner und ist erst hier bekannt; installiert zusätzlich beim Start).
    // Zuerst die ausgewählten Dateien als genutzt vermerken – sonst verschwände eine lange nicht
    // genutzte Datei vor ihrer Verwendung.
    for l in store::touch_all(&work.downloads, &cfg.in_use) {
        ctx.log(l);
    }
    for l in store::expire(&work.downloads, store::today()) {
        ctx.log(l);
    }
    ctx.log(format!("Quell-ISO: {}", cfg.source_iso.display()));

    let label = iso::read_volume_label(&cfg.source_iso)?;
    ctx.log(format!("Datenträgerbezeichnung: {label}"));

    ctx.step("ISO einbinden");
    let (mounted_iso, local_copy, (drive, mounted_by_us)) = match system::mount_iso(
        ctx,
        &cfg.source_iso,
    ) {
        Ok(m) => (cfg.source_iso.clone(), None, m),
        Err(e) => {
            // Windows bindet Abbilder auf manchen Freigaben (z. B. Ordnerfreigaben von VMs)
            // sowie komprimierte oder verschlüsselte Dateien nicht ein – eine lokale Kopie geht.
            ctx.log(format!(
                    "Hinweis: {e:#}. Die ISO wird in den Arbeitsordner kopiert und von dort eingebunden."
                ));
            let copy = work.root.join(LOCAL_ISO);
            if same_file(&cfg.source_iso, &copy) {
                // Die Quelle ist selbst die Kopie – sie darf nicht überschrieben werden.
                return Err(e);
            }
            ctx.step("ISO in den Arbeitsordner kopieren");
            let mounted = system::copy_file(ctx, &cfg.source_iso, &copy).and_then(|()| {
                ctx.step("Kopie der ISO einbinden");
                system::mount_iso(ctx, &copy)
            });
            match mounted {
                Ok(m) => (copy.clone(), Some(copy), m),
                Err(e) => {
                    let _ = fs::remove_file(&copy);
                    return Err(e);
                }
            }
        }
    };
    ctx.step("ISO-Inhalt in den Arbeitsordner kopieren");
    ctx.log(format!("Quelle: {}", drive.display()));
    let copied = system::copy_tree(ctx, &drive, &work.iso);
    if mounted_by_us && let Err(e) = system::dismount_iso(ctx, &mounted_iso) {
        ctx.log(format!("Warnung: {e:#}"));
    }
    if let Some(copy) = local_copy {
        // Virenscanner prüfen die frisch geschriebene ISO oft minutenlang; so lange blockiert
        // das Löschen (gemessen: 25 min mit Defender). Daher im Hintergrund löschen. Bleibt die
        // Datei liegen (z. B. Programmende vorher), räumt das nächste Einlesen sie weg.
        ctx.log(format!("{} wird im Hintergrund gelöscht", copy.display()));
        std::thread::spawn(move || {
            let _ = fs::remove_file(copy);
        });
    }
    copied?;
    ctx.check_cancel()?;

    let (image, _) = find_install_image(&work.iso)?;
    let image_file = image.file_name().unwrap().to_string_lossy().to_string();
    ctx.step(format!("Editionen aus {image_file} lesen"));
    let (editions, info) = dism::read_image(ctx, &image, &work.root)?;
    for e in &editions {
        ctx.log(format!("  Index {}: {}", e.index, e.name));
    }
    ctx.log(format!("Windows-Build: {}", info.display()));
    let image_info = Some(info);
    let n = editions.len();
    ctx.check_cancel()?;
    ctx.send(Event::Analyzed(Analysis {
        label,
        image_file: image_file.clone(),
        editions,
        image: image_info,
    }));
    Ok(format!("{image_file} mit {n} Edition(en) eingelesen"))
}

fn prepare_work_dir(ctx: &JobCtx, work: &WorkDir, source_iso: &Path) -> Result<()> {
    if work.root.exists() {
        let non_empty = fs::read_dir(&work.root)?.next().is_some();
        if non_empty && !work.root.join(MARKER).exists() {
            bail!(
                "Der Arbeitsordner {} ist nicht leer und stammt nicht von diesem Tool. \
                 Bitte einen leeren oder neuen Ordner wählen.",
                work.root.display()
            );
        }
    }
    fs::create_dir_all(&work.root)
        .with_context(|| format!("Kann Arbeitsordner {} nicht anlegen", work.root.display()))?;
    fs::write(
        work.root.join(MARKER),
        "Arbeitsordner von Win11 ISO Slipstream\r\n",
    )?;

    // Reste eines abgebrochenen Laufs (WinRE zuerst: es hängt ggf. in einer eingebundenen Edition)
    for dir in [&work.mount_re, &work.mount_boot, &work.mount] {
        discard_stale_mount(ctx, dir, &work.root)?;
    }
    ctx.step("Arbeitsordner vorbereiten");
    // Liegengebliebene lokale ISO-Kopie eines früheren Laufs – außer sie ist selbst die Quelle.
    let stale = work.root.join(LOCAL_ISO);
    if stale.exists()
        && !same_file(&stale, source_iso)
        && let Err(e) = fs::remove_file(&stale)
    {
        ctx.log(format!("Warnung: {} nicht gelöscht ({e})", stale.display()));
    }
    system::remove_dir_force(&work.iso)?;
    system::remove_dir_force(&work.updates)?;
    system::remove_dir_force(&work.media)?;
    fs::create_dir_all(&work.iso)?;
    fs::create_dir_all(&work.mount)?;
    Ok(())
}

/// Verwirft ein hängendes Image aus einem früheren Lauf im Mount-Ordner `dir`.
fn discard_stale_mount(ctx: &JobCtx, dir: &Path, root: &Path) -> Result<()> {
    if !dir_has_entries(dir) {
        return Ok(());
    }
    ctx.step("Hängendes Image aus einem früheren Lauf verwerfen");
    ctx.log(format!(
        "In {} hängt noch ein Image – es wird verworfen",
        dir.display()
    ));
    let _ = dism::unmount(ctx, dir, false, root);
    if dir_has_entries(dir) {
        ctx.log("Einbindung lässt sich nicht verwerfen – verwaiste Einbindungen werden aufgeräumt");
        if let Err(e) = dism::cleanup_mountpoints(ctx, root) {
            ctx.log(format!("Warnung: {e:#}"));
        }
    }
    if dir_has_entries(dir) {
        bail!(
            "{} ist nicht leer. Bitte in einer Admin-Konsole \"dism /Cleanup-Mountpoints\" ausführen.",
            dir.display()
        );
    }
    Ok(())
}

/// Bricht ab, wenn DISM im Arbeitsordner nicht einbinden kann (OneDrive, Netzfreigabe …).
fn check_work_dir(dir: &Path) -> Result<()> {
    if let Some(why) = system::work_dir_problem(dir) {
        bail!(
            "Der Arbeitsordner {} {why}. Dort kann DISM das Abbild nicht einbinden. Bitte einen Ordner auf \
             einem lokalen Laufwerk außerhalb von OneDrive wählen, z. B. {}",
            dir.display(),
            paths::suggested_work_dir().display()
        );
    }
    Ok(())
}

/// Beide Pfade zeigen auf dieselbe vorhandene Datei.
fn same_file(a: &Path, b: &Path) -> bool {
    matches!((fs::canonicalize(a), fs::canonicalize(b)), (Ok(x), Ok(y)) if x == y)
}

fn dir_has_entries(dir: &Path) -> bool {
    fs::read_dir(dir)
        .map(|mut d| d.next().is_some())
        .unwrap_or(false)
}

fn find_install_image(iso_dir: &Path) -> Result<(PathBuf, bool)> {
    let sources = iso_dir.join("sources");
    for (name, is_esd) in [("install.wim", false), ("install.esd", true)] {
        let p = sources.join(name);
        if p.is_file() {
            return Ok((p, is_esd));
        }
    }
    if sources.join("install.swm").is_file() {
        bail!("Geteilte Images (install.swm) werden nicht unterstützt");
    }
    bail!("Weder sources\\install.wim noch sources\\install.esd gefunden")
}

// ---------------------------------------------------------------------------
// Updates suchen und herunterladen
// ---------------------------------------------------------------------------

fn prepared(work_dir: &Path) -> Result<WorkDir> {
    let work = WorkDir::new(work_dir);
    if !work.root.join(MARKER).exists() {
        bail!("Arbeitsordner ist nicht vorbereitet – bitte zuerst „ISO einlesen“");
    }
    Ok(work)
}

pub fn spawn_search(
    cfg: SearchConfig,
    tx: Sender<Event>,
    cancel: Arc<AtomicBool>,
    repaint: Box<dyn Fn() + Send + Sync>,
) {
    spawn(tx, cancel, repaint, move |ctx| search(ctx, &cfg));
}

fn search(ctx: &JobCtx, cfg: &SearchConfig) -> Result<String> {
    system::ensure_windows()?;
    let work = prepared(&cfg.work_dir)?;
    ctx.open_log(&work.root.join("protokoll.log"));
    ctx.step(format!(
        "Updates für Windows-Build {} suchen",
        cfg.image.display()
    ));
    let offers = catalog::search(
        ctx,
        &cfg.image,
        &work.downloads.join(store::CATALOG_TMP),
        cfg.media_update,
    )?;
    ctx.check_cancel()?;
    for o in &offers {
        let state = match o.newer {
            Some(true) => "neuer als die ISO",
            Some(false) => "nicht neuer als die ISO",
            None => "Stand nicht vergleichbar",
        };
        ctx.log(format!("  {} – {} ({state})", o.title, human(o.size)));
    }
    for (kind, name) in [
        (catalog::Kind::Cumulative, "kumulatives Update"),
        (catalog::Kind::DotNet, ".NET-Update"),
        (catalog::Kind::SafeOs, "Safe OS Dynamic Update"),
        (catalog::Kind::SetupDu, "Setup Dynamic Update"),
    ] {
        let wanted =
            cfg.media_update || matches!(kind, catalog::Kind::Cumulative | catalog::Kind::DotNet);
        if wanted && !offers.iter().any(|o| o.kind == kind) {
            ctx.log(format!("Hinweis: Kein passendes {name} gefunden"));
        }
    }
    let n = offers.len();
    ctx.send(Event::Searched(offers));
    Ok(if n == 0 {
        "Keine passenden Updates im Katalog gefunden".to_string()
    } else {
        format!("{n} Update(s) gefunden")
    })
}

pub fn spawn_download(
    cfg: DownloadConfig,
    tx: Sender<Event>,
    cancel: Arc<AtomicBool>,
    repaint: Box<dyn Fn() + Send + Sync>,
) {
    spawn(tx, cancel, repaint, move |ctx| download_offers(ctx, &cfg));
}

fn download_offers(ctx: &JobCtx, cfg: &DownloadConfig) -> Result<String> {
    system::ensure_windows()?;
    let work = prepared(&cfg.work_dir)?;
    ctx.open_log(&work.root.join("protokoll.log"));
    if cfg.offers.is_empty() {
        bail!("Kein Update ausgewählt");
    }
    // Erst alle Adressen holen, damit ein Fehler früh auffällt.
    let mut plan = Vec::new();
    for o in &cfg.offers {
        ctx.check_cancel()?;
        ctx.step(format!("Download-Adressen für {} abrufen", o.kb));
        let files = catalog::files_of(ctx, o, &work.downloads.join(store::CATALOG_TMP))?;
        for f in &files {
            ctx.log(format!("  {} → {}", o.kb, f.file_name));
        }
        plan.push((o, files));
    }
    let aria2 = download::ensure_aria2(ctx, &work.tools);
    let total: usize = plan.iter().map(|(_, f)| f.len()).sum();
    let mut n = 0;
    for (o, files) in &plan {
        let mut files_done = Vec::new();
        for f in files {
            ctx.check_cancel()?;
            n += 1;
            ctx.step(format!("Herunterladen {n}/{total} – {}", f.file_name));
            let file = download::fetch_file(
                ctx,
                f,
                &work.downloads,
                aria2.as_ref().map(download::Aria2::exe),
            )?;
            // Download und Wiederverwendung zählen als Nutzung (Aufräumen nach 90 Tagen)
            if let Err(e) = store::touch(&work.downloads, &f.file_name) {
                ctx.log(format!("Warnung: {e:#}"));
            }
            files_done.push(file);
        }
        // Je fertigem Angebot melden: Bei einem späteren Fehler stehen die fertigen schon in
        // der Liste, und nur dieses Angebot wird in der Oberfläche abgehakt.
        ctx.send(Event::Downloaded {
            offer_id: o.id.clone(),
            files: files_done,
        });
    }
    Ok(format!(
        "{total} Datei(en) in {} bereit und zur Update-Liste hinzugefügt",
        work.downloads.display()
    ))
}

// ---------------------------------------------------------------------------
// ISO aktualisieren
// ---------------------------------------------------------------------------

pub fn spawn_build(
    cfg: BuildConfig,
    tx: Sender<Event>,
    cancel: Arc<AtomicBool>,
    repaint: Box<dyn Fn() + Send + Sync>,
) {
    spawn(tx, cancel, repaint, move |ctx| build(ctx, &cfg));
}

/// UEFI-Bootdateien mit dem Zertifikat „Windows UEFI CA 2023“: (Datei im Image, Ziel im ISO-Inhalt).
///
/// `cdboot*.efi` und `bootmgr.efi` im Wurzelordner des Mediums bleiben unverändert: Der UEFI-Start
/// der ISO läuft über den Bootmanager in `efisys.bin` (El-Torito-Eintrag), der die BCD selbst
/// liest; für `bootmgr.efi` liefert das Image keine 2023-Fassung.
const BOOT_FILES_2023: [(&str, &str); 3] = [
    (
        r"Windows\Boot\EFI_EX\bootmgfw_EX.efi",
        r"efi\boot\bootx64.efi",
    ),
    (
        r"Windows\Boot\DVD_EX\EFI\en-US\efisys_EX.bin",
        r"efi\microsoft\boot\efisys.bin",
    ),
    (
        r"Windows\Boot\DVD_EX\EFI\en-US\efisys_noprompt_EX.bin",
        r"efi\microsoft\boot\efisys_noprompt.bin",
    ),
];

/// Lage von WinRE in jeder Edition der install.wim.
const WINRE: &str = r"Windows\System32\Recovery\winre.wim";

/// Windows-Pfad (mit `\`) unterhalb von `base`; auch auf anderen Systemen korrekt zerlegt (Tests).
fn win_path(base: &Path, rel: &str) -> PathBuf {
    rel.split('\\').fold(base.to_path_buf(), |p, c| p.join(c))
}

fn file_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default()
}

/// Vorbereitete Dateien eines Laufs.
struct Plan {
    /// Updates für install.wim (je in einem eigenen Ordner), in Listenreihenfolge
    packages: Vec<PathBuf>,
    /// Für WinRE und boot.wim nur das letzte Nicht-.NET-Paket der Liste (das Ziel-Update).
    /// Checkpoint-Updates davor werden dort nicht eingespielt – wie in Microsofts Beispielskript,
    /// das WinPE/WinRE nur das kumulative Update gibt. Ein einzeln eingespieltes Checkpoint-Update
    /// scheitert in WinPE, wenn das Image schon neuer ist (gemessen: KB5043080 in boot.wim Index 1
    /// → 0x80070057 „mismatched boot drive and win dir paths“, mit ADK- und System32-DISM).
    os_packages: Vec<PathBuf>,
    /// Safe OS Dynamic Updates (je in einem eigenen Ordner)
    safe_os: Vec<PathBuf>,
    /// Bearbeitetes WinRE, das in jede Edition kopiert wird
    new_winre: PathBuf,
    /// Gesicherte UEFI-Bootdateien 2023 aus der ersten Edition
    boot_files: PathBuf,
    /// Gesicherte setup.exe/setuphost.exe aus boot.wim
    setup_files: PathBuf,
}

fn build(ctx: &JobCtx, cfg: &BuildConfig) -> Result<String> {
    system::ensure_windows()?;
    let work = WorkDir::new(&cfg.work_dir);
    if !work.root.join(MARKER).exists() || !work.iso.join("sources").is_dir() {
        bail!("Arbeitsordner ist nicht vorbereitet – bitte zuerst „ISO einlesen“");
    }
    ctx.open_log(&work.root.join("protokoll.log"));
    validate(cfg, &work)?;
    for dir in [&work.mount_re, &work.mount_boot] {
        if dir_has_entries(dir) {
            bail!(
                "{} ist nicht leer (Image aus einem früheren Lauf?) – bitte die ISO neu einlesen",
                dir.display()
            );
        }
        fs::create_dir_all(dir)?;
    }
    system::remove_dir_force(&work.media)?;
    fs::create_dir_all(&work.media)?;

    let sources = work.iso.join("sources");
    // Mit „Setup und Wiederherstellung“ wird jede Edition eingebunden (WinRE ersetzen).
    let servicing = cfg.netfx3 || cfg.cleanup || !cfg.updates.is_empty() || cfg.media_update;
    let count = cfg.keep_indexes.len() as u32;

    // 1. Editionen übernehmen (ESD → WIM, nicht benötigte Indexe entfallen)
    let (src_image, is_esd) = find_install_image(&work.iso)?;
    ctx.check_cancel()?;
    ctx.send(Event::WorkDirChanged);
    let wim = sources.join("install.wim");
    let tmp = sources.join("install_neu.wim");
    let _ = fs::remove_file(&tmp);
    for (n, idx) in cfg.keep_indexes.iter().enumerate() {
        ctx.check_cancel()?;
        let what = if is_esd {
            "aus install.esd in install.wim umwandeln"
        } else {
            "exportieren"
        };
        ctx.step(format!("Edition (Index {idx}) {what} – {}/{count}", n + 1));
        dism::export(ctx, &src_image, *idx, &tmp, false, &work.root)?;
    }
    fs::remove_file(&src_image)
        .with_context(|| format!("Kann {} nicht löschen", src_image.display()))?;
    fs::rename(&tmp, &wim)?;
    ctx.log(format!("install.wim: {}", human(fs::metadata(&wim)?.len())));

    // 2. Jedes Update in einen eigenen Ordner kopieren. DISM durchsucht beim Einspielen einer
    //    .msu den ganzen Ordner nach Checkpoint-Updates und bricht bei MSU-Dateien > 4 GiB
    //    mit 0x80070057 („file too big“) ab. Checkpoint-Updates werden deshalb einzeln und in
    //    Listenreihenfolge eingespielt (von Microsoft als Alternative zugelassen).
    let mut packages = Vec::new();
    let mut safe_os = Vec::new();
    if !cfg.updates.is_empty() || !cfg.safe_os.is_empty() {
        ctx.step("Updates bereitstellen");
        system::remove_dir_force(&work.updates)?;
        packages = stage_updates(&cfg.updates, &work.updates, "")?;
        safe_os = stage_updates(&cfg.safe_os, &work.updates, "safeos-")?;
    }
    // Updates aus dem Update-Speicher gelten als genutzt (Aufräumen nach 90 Tagen)
    for u in cfg.updates.iter().chain(&cfg.safe_os).chain(&cfg.setup_du) {
        if let Err(e) = store::touch_if_inside(&work.downloads, u) {
            ctx.log(format!("Warnung: {e:#}"));
        }
    }
    let plan = Plan {
        os_packages: media_target(&packages).into_iter().collect(),
        packages,
        safe_os,
        new_winre: work.media.join("winre").join("winre_neu.wim"),
        boot_files: work.media.join("boot2023"),
        setup_files: work.media.join("setup"),
    };
    if cfg.media_update {
        let skipped: Vec<String> = packages_before_target(&plan.packages)
            .iter()
            .map(|p| file_name(p))
            .collect();
        if !skipped.is_empty() {
            ctx.log(format!(
                "WinRE und boot.wim erhalten nur das letzte kumulative Update der Liste (wie im \
                 Microsoft-Beispielskript); übersprungen: {}",
                skipped.join(", ")
            ));
        }
    }
    if cfg.media_update && plan.os_packages.is_empty() {
        ctx.log(
            "Hinweis: Kein kumulatives Update in der Liste – WinRE und boot.wim werden nur bereinigt \
             (WinRE zusätzlich mit einem Safe OS Dynamic Update, falls angegeben).",
        );
    }

    // 3. Jede Edition einbinden und warten
    if !plan.packages.is_empty()
        && let Some(free) = system::free_space(&work.root)
        && free < dism::UPDATE_SPACE
    {
        ctx.log(format!(
            "Warnung: Auf dem Laufwerk des Arbeitsordners sind nur {} frei. Ein großes kumulatives \
             Update hat im Test beim Einspielen bis zu 26 GB belegt – bei Platzmangel bricht DISM ab.",
            human(free)
        ));
    }
    if servicing {
        for i in 1..=count {
            ctx.check_cancel()?;
            ctx.step(format!("Edition {i}/{count} einbinden"));
            dism::mount(ctx, &wim, i, &work.mount, &work.root)?;
            match service_edition(ctx, cfg, &work, &plan, i, count) {
                Ok(()) => {
                    ctx.step(format!("Edition {i}/{count} speichern und aushängen"));
                    dism::unmount(ctx, &work.mount, true, &work.root)?;
                }
                Err(e) => {
                    ctx.step(format!(
                        "Edition {i}/{count}: Änderungen verwerfen und aushängen"
                    ));
                    let why = if ctx.is_cancelled() {
                        "Abgebrochen"
                    } else {
                        "Fehler"
                    };
                    ctx.log(format!(
                        "{why} – Änderungen an dieser Edition werden verworfen"
                    ));
                    if let Err(u) = dism::unmount(ctx, &work.mount, false, &work.root) {
                        ctx.log(format!("Warnung: {u:#}"));
                    }
                    return Err(e);
                }
            }
        }

        // 4. Neu exportieren, damit ersetzte Dateien aus der WIM verschwinden
        let final_tmp = sources.join("install_final.wim");
        let _ = fs::remove_file(&final_tmp);
        for i in 1..=count {
            ctx.check_cancel()?;
            ctx.step(format!(
                "install.wim verkleinern – Edition {i}/{count} exportieren"
            ));
            dism::export(ctx, &wim, i, &final_tmp, false, &work.root)?;
        }
        fs::remove_file(&wim)?;
        fs::rename(&final_tmp, &wim)?;
        ctx.log(format!(
            "install.wim nach Bereinigung: {}",
            human(fs::metadata(&wim)?.len())
        ));
    } else if cfg.boot_2023 {
        // Keine Edition wird bearbeitet: die erste nur zum Kopieren der Bootdateien einbinden.
        ctx.check_cancel()?;
        ctx.step(format!(
            "Edition 1/{count} schreibgeschützt einbinden (UEFI-Bootdateien 2023)"
        ));
        dism::mount_readonly(ctx, &wim, 1, &work.mount, &work.root)?;
        let staged = stage_boot_files(ctx, &work.mount, &plan.boot_files);
        ctx.step(format!("Edition 1/{count} aushängen"));
        let unmounted = dism::unmount(ctx, &work.mount, false, &work.root);
        match (staged, unmounted) {
            (Err(e), u) => {
                if let Err(u) = u {
                    ctx.log(format!("Warnung: {u:#}"));
                }
                return Err(e);
            }
            (Ok(()), Err(u)) => return Err(u),
            (Ok(()), Ok(())) => {}
        }
    }

    // 5. boot.wim und Setup-Dateien des Mediums (Dynamic Update)
    if cfg.media_update {
        update_boot_wim(ctx, &work, &plan)?;
        apply_setup_du(ctx, cfg, &work, &plan)?;
    }

    // 6. UEFI-Bootdateien 2023 einsetzen und prüfen
    if cfg.boot_2023 {
        ctx.check_cancel()?;
        ctx.step("UEFI-Bootdateien mit 2023-Zertifikat übernehmen");
        install_boot_files(ctx, &work.iso, &plan.boot_files)?;
    }
    ctx.step("UEFI-Bootdateien prüfen");
    check_boot_files(ctx, &work.iso, cfg.boot_2023)?;

    // 7. ISO bauen
    ctx.check_cancel()?;
    ctx.step("Bootfähige ISO schreiben");
    let opts = iso::IsoOptions {
        volume_label: cfg.label.clone(),
        efi_noprompt: cfg.efi_noprompt,
    };
    let mut last = Instant::now();
    iso::build_iso(&work.iso, &cfg.output_iso, &opts, &mut |done, total| {
        ctx.check_cancel()?;
        if last.elapsed().as_millis() > 200 || done == total {
            ctx.progress(Some(done as f32 / total as f32));
            last = Instant::now();
        }
        Ok(())
    })?;

    let old = fs::metadata(&cfg.source_iso).map(|m| m.len()).unwrap_or(0);
    let new = fs::metadata(&cfg.output_iso)?.len();
    ctx.log(format!(
        "Quell-ISO: {}  →  neue ISO: {}",
        human(old),
        human(new)
    ));
    ctx.log("Hinweis: Der Arbeitsordner enthält jetzt den geänderten Stand. Für einen neuen Lauf die ISO erneut einlesen.");
    Ok(format!(
        "Fertig: {} ({})",
        cfg.output_iso.display(),
        human(new)
    ))
}

/// Legt jede Datei in einen eigenen Unterordner `<prefix><Nr>` von `dir`: als Hardlink (spart bei
/// mehreren GB Zeit und Platz), sonst als Kopie. Ein Hardlink geht nur auf demselben Laufwerk –
/// liegt der Update-Speicher auf einem anderen als der Arbeitsordner, wird kopiert.
fn stage_updates(files: &[PathBuf], dir: &Path, prefix: &str) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for (n, u) in files.iter().enumerate() {
        let sub = dir.join(format!("{prefix}{:02}", n + 1));
        fs::create_dir_all(&sub)?;
        let target = sub.join(u.file_name().unwrap());
        if fs::hard_link(u, &target).is_err() {
            let _ = fs::remove_file(&target);
            fs::copy(u, &target).with_context(|| format!("Kann {} nicht kopieren", u.display()))?;
        }
        out.push(target);
    }
    Ok(out)
}

fn validate(cfg: &BuildConfig, work: &WorkDir) -> Result<()> {
    check_work_dir(&cfg.work_dir)?;
    if cfg.keep_indexes.is_empty() {
        bail!("Bitte mindestens eine Edition auswählen");
    }
    let all = || cfg.updates.iter().chain(&cfg.safe_os).chain(&cfg.setup_du);
    for u in all() {
        if !u.is_file() {
            bail!("Update {} nicht gefunden", u.display());
        }
    }
    let mut names: Vec<String> = all()
        .map(|u| u.file_name().unwrap().to_string_lossy().to_lowercase())
        .collect();
    names.sort();
    if let Some(w) = names.windows(2).find(|w| w[0] == w[1]) {
        bail!("Update-Dateiname doppelt: {}", w[0]);
    }
    for u in cfg.safe_os.iter().chain(&cfg.setup_du) {
        let cab = u.extension().is_some_and(|e| e.eq_ignore_ascii_case("cab"));
        if !cab {
            bail!(
                "{} ist keine .cab-Datei – Safe OS und Setup Dynamic Updates gibt es nur als .cab",
                u.display()
            );
        }
    }
    if !cfg.media_update && (!cfg.safe_os.is_empty() || !cfg.setup_du.is_empty()) {
        bail!(
            "Safe OS bzw. Setup Dynamic Updates angegeben, aber „Setup und Wiederherstellung \
             aktualisieren“ ist aus"
        );
    }
    if cfg.media_update && !work.iso.join("sources").join("boot.wim").is_file() {
        bail!(
            "sources\\boot.wim fehlt im ISO-Inhalt – „Setup und Wiederherstellung aktualisieren“ ausschalten"
        );
    }
    if cfg.netfx3 && !work.iso.join("sources").join("sxs").is_dir() {
        bail!("sources\\sxs fehlt im ISO-Inhalt – .NET 3.5 kann nicht aktiviert werden");
    }
    if cfg.output_iso.as_os_str().is_empty() {
        bail!("Bitte eine Ziel-ISO angeben");
    }
    if cfg.output_iso.exists() {
        bail!("Ziel-ISO {} existiert bereits", cfg.output_iso.display());
    }
    match cfg.output_iso.parent() {
        Some(p) if p.as_os_str().is_empty() || p.is_dir() => {}
        _ => bail!(
            "Der Ordner für die Ziel-ISO {} existiert nicht",
            cfg.output_iso.display()
        ),
    }
    Ok(())
}

/// Alles, was mit einer eingebundenen Edition geschieht (vor dem Speichern).
fn service_edition(
    ctx: &JobCtx,
    cfg: &BuildConfig,
    work: &WorkDir,
    plan: &Plan,
    i: u32,
    count: u32,
) -> Result<()> {
    // WinRE einmal bearbeiten (aus der ersten Edition) und danach in jede Edition kopieren.
    if cfg.media_update && i == 1 {
        update_winre(ctx, work, plan)?;
    }
    service_image(ctx, cfg, work, i, count, &plan.packages)?;
    if cfg.media_update {
        ctx.check_cancel()?;
        ctx.step(format!("Edition {i}/{count}: WinRE ersetzen"));
        replace_winre(&work.mount, &plan.new_winre)?;
    }
    // Nach den Updates, damit die Bootdateien dem neuesten Stand entsprechen.
    if cfg.boot_2023 && i == 1 {
        ctx.check_cancel()?;
        ctx.step(format!(
            "Edition {i}/{count}: UEFI-Bootdateien 2023 kopieren"
        ));
        stage_boot_files(ctx, &work.mount, &plan.boot_files)?;
    }
    Ok(())
}

fn service_image(
    ctx: &JobCtx,
    cfg: &BuildConfig,
    work: &WorkDir,
    i: u32,
    count: u32,
    packages: &[PathBuf],
) -> Result<()> {
    // Reihenfolge nach Microsoft „Update Windows installation media with Dynamic Update“:
    // OS-Updates → Bereinigung → .NET 3.5 → .NET-Updates. .NET 3.5 hinterlässt offline
    // ausstehende Vorgänge, danach ist keine Bereinigung mehr möglich (0x800f0806).
    let target = Target {
        root: &work.root,
        dir: &work.mount,
        label: format!("Edition {i}/{count}"),
        mode: Mode::InstallWim,
    };
    let (net_pkgs, os_pkgs): (Vec<&PathBuf>, Vec<&PathBuf>) =
        packages.iter().partition(|p| dism::is_dotnet_update(p));
    let total = packages.len();
    let mut n = 0;
    // Paketliste vor jedem Update; DISM meldet auch dann Erfolg, wenn ein Update nichts ändert
    // (bereits enthalten oder laut CompDB „Not applicable“).
    let mut known = if os_pkgs.is_empty() {
        None
    } else {
        read_packages(ctx, &work.mount, &work.root)?
    };

    for pkg in &os_pkgs {
        n += 1;
        add_one(ctx, &target, "Update", pkg, n, total, &mut known)?;
    }
    if cfg.cleanup {
        ctx.check_cancel()?;
        ctx.step(format!(
            "Edition {i}/{count}: Komponentenbereinigung (/ResetBase)"
        ));
        if !dism::cleanup(ctx, &work.mount, &work.root)? {
            ctx.log(
                "Warnung: Bereinigung nicht möglich, im Image stehen ausstehende Vorgänge an \
                 (0x800f0806). Das Image bleibt gültig, wird aber nicht verkleinert.",
            );
        }
    }
    if cfg.netfx3 {
        ctx.check_cancel()?;
        ctx.step(format!(
            "Edition {i}/{count}: .NET Framework 3.5 aktivieren"
        ));
        dism::enable_netfx3(
            ctx,
            &work.mount,
            &work.iso.join("sources").join("sxs"),
            &work.root,
        )?;
    }
    // Bereinigung und .NET 3.5 ändern die Paketliste – vor den .NET-Updates neu lesen.
    if !net_pkgs.is_empty() {
        known = read_packages(ctx, &work.mount, &work.root)?;
    }
    for pkg in &net_pkgs {
        n += 1;
        add_one(ctx, &target, "Update", pkg, n, total, &mut known)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// WinRE, boot.wim, Setup Dynamic Update (Microsoft „Update Windows installation media with
// Dynamic Update“)
// ---------------------------------------------------------------------------

/// Ziel-Update für WinRE und boot.wim: das letzte Nicht-.NET-Paket in Listenreihenfolge.
fn media_target(packages: &[PathBuf]) -> Option<PathBuf> {
    packages
        .iter()
        .rev()
        .find(|p| !dism::is_dotnet_update(p))
        .cloned()
}

/// Nicht-.NET-Pakete, die für WinRE und boot.wim übersprungen werden (alle vor dem Ziel-Update).
fn packages_before_target(packages: &[PathBuf]) -> Vec<PathBuf> {
    let mut os: Vec<PathBuf> = packages
        .iter()
        .filter(|p| !dism::is_dotnet_update(p))
        .cloned()
        .collect();
    os.pop();
    os
}

/// Kopiert WinRE aus der eingebundenen ersten Edition, spielt kumulative Updates und Safe OS
/// Dynamic Updates ein, bereinigt und exportiert es verkleinert nach `plan.new_winre`.
/// .NET-Updates gehören nicht in WinRE.
fn update_winre(ctx: &JobCtx, work: &WorkDir, plan: &Plan) -> Result<()> {
    let src = win_path(&work.mount, WINRE);
    if !src.is_file() {
        bail!(
            "{WINRE} fehlt in Edition 1 – WinRE lässt sich nicht aktualisieren. Bitte „Setup und \
             Wiederherstellung aktualisieren“ ausschalten."
        );
    }
    let dir = plan.new_winre.parent().unwrap_or(&work.media);
    fs::create_dir_all(dir)?;
    let copy = dir.join("winre.wim");
    ctx.step("WinRE: aus Edition 1 kopieren");
    system::make_writable(&copy)?;
    let _ = fs::remove_file(&copy);
    fs::copy(&src, &copy).with_context(|| format!("Kann {} nicht kopieren", src.display()))?;
    // Die Kopie trägt die Attribute versteckt/System – zum Einbinden normal setzen.
    system::set_file_attributes(&copy, system::ATTR_NORMAL)?;
    // Boot-Flag des Originals merken: der Export übernimmt es nicht von selbst.
    let bootable = dism::boot_index(&copy)? == 1;
    ctx.log(format!("WinRE: {}", human(fs::metadata(&copy)?.len())));

    ctx.check_cancel()?;
    ctx.step("WinRE: einbinden");
    dism::mount(ctx, &copy, 1, &work.mount_re, &work.root)?;
    match service_winre(ctx, work, plan) {
        Ok(()) => {
            ctx.step("WinRE: speichern und aushängen");
            dism::unmount(ctx, &work.mount_re, true, &work.root)?;
        }
        Err(e) => {
            ctx.step("WinRE: Änderungen verwerfen und aushängen");
            if let Err(u) = dism::unmount(ctx, &work.mount_re, false, &work.root) {
                ctx.log(format!("Warnung: {u:#}"));
            }
            return Err(e);
        }
    }
    ctx.check_cancel()?;
    ctx.step("WinRE: verkleinern (exportieren)");
    let _ = fs::remove_file(&plan.new_winre);
    dism::export(ctx, &copy, 1, &plan.new_winre, bootable, &work.root)?;
    ctx.log(format!(
        "WinRE nach Bereinigung: {}",
        human(fs::metadata(&plan.new_winre)?.len())
    ));
    Ok(())
}

fn service_winre(ctx: &JobCtx, work: &WorkDir, plan: &Plan) -> Result<()> {
    let target = Target {
        root: &work.root,
        dir: &work.mount_re,
        label: "WinRE".to_string(),
        mode: Mode::Tolerant,
    };
    let mut known = if plan.os_packages.is_empty() && plan.safe_os.is_empty() {
        None
    } else {
        read_packages(ctx, &work.mount_re, &work.root)?
    };
    // Kumulatives Update (ohne Checkpoint, siehe Plan::os_packages) – bringt den Servicing Stack mit
    let total = plan.os_packages.len();
    for (n, pkg) in plan.os_packages.iter().enumerate() {
        add_one(ctx, &target, "Update", pkg, n + 1, total, &mut known)?;
    }
    // Safe OS Dynamic Update: Pflicht, wenn angegeben
    let required = Target {
        mode: Mode::Required,
        ..target
    };
    let total = plan.safe_os.len();
    for (n, pkg) in plan.safe_os.iter().enumerate() {
        add_one(
            ctx,
            &required,
            "Safe OS Dynamic Update",
            pkg,
            n + 1,
            total,
            &mut known,
        )?;
    }
    ctx.check_cancel()?;
    ctx.step("WinRE: Komponentenbereinigung (/ResetBase)");
    if !dism::cleanup(ctx, &work.mount_re, &work.root)? {
        ctx.log(
            "Warnung: WinRE: Bereinigung nicht möglich, im Image stehen ausstehende Vorgänge an \
             (0x800f0806). WinRE bleibt gültig, wird aber nicht verkleinert.",
        );
    }
    Ok(())
}

/// Ersetzt `Windows\System32\Recovery\winre.wim` unterhalb von `root` (eingebundene Edition) durch
/// `new`. Die Attribute (normal versteckt + System) werden vorher entfernt und danach wieder gesetzt.
fn replace_winre(root: &Path, new: &Path) -> Result<()> {
    let target = win_path(root, WINRE);
    let attrs = system::file_attributes(&target);
    if target.exists() {
        system::set_file_attributes(&target, system::ATTR_NORMAL)?;
    } else if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::copy(new, &target).with_context(|| format!("Kann {} nicht ersetzen", target.display()))?;
    let attrs = attrs.unwrap_or(system::ATTR_HIDDEN | system::ATTR_SYSTEM | system::ATTR_ARCHIVE);
    system::set_file_attributes(&target, attrs)
}

/// boot.wim: in jedem Index das kumulative Update (ohne Checkpoint) und Bereinigung; aus dem Index mit
/// `sources\setup.exe` (normal 2) die Setup-Programme sichern; danach alle Indizes neu exportieren.
fn update_boot_wim(ctx: &JobCtx, work: &WorkDir, plan: &Plan) -> Result<()> {
    let sources = work.iso.join("sources");
    let boot = sources.join("boot.wim");
    ctx.check_cancel()?;
    ctx.step("boot.wim: Indizes lesen");
    let (indexes, _) = dism::read_image(ctx, &boot, &work.root)?;
    // Bootfähigen Index (normal 2, Windows Setup) merken: der Export übernimmt ihn nicht von selbst.
    let boot_idx = dism::boot_index(&boot)?;
    ctx.log(format!("boot.wim: bootfähiger Index {boot_idx}"));
    let n = indexes.len();
    for (k, e) in indexes.iter().enumerate() {
        let label = format!("boot.wim Index {}/{n}", k + 1);
        ctx.check_cancel()?;
        ctx.step(format!("{label} einbinden"));
        dism::mount(ctx, &boot, e.index, &work.mount_boot, &work.root)?;
        match service_boot_index(ctx, work, plan, &label) {
            Ok(()) => {
                ctx.step(format!("{label} speichern und aushängen"));
                dism::unmount(ctx, &work.mount_boot, true, &work.root)?;
            }
            Err(err) => {
                ctx.step(format!("{label}: Änderungen verwerfen und aushängen"));
                let why = if ctx.is_cancelled() {
                    "Abgebrochen"
                } else {
                    "Fehler"
                };
                ctx.log(format!(
                    "{why} – Änderungen an diesem Index werden verworfen"
                ));
                if let Err(u) = dism::unmount(ctx, &work.mount_boot, false, &work.root) {
                    ctx.log(format!("Warnung: {u:#}"));
                }
                return Err(err);
            }
        }
    }
    if !plan.setup_files.join("setup.exe").is_file() {
        bail!(
            "sources\\setup.exe in keinem Index der boot.wim gefunden – die Setup-Dateien lassen sich \
             nicht abgleichen"
        );
    }

    let tmp = sources.join("boot_neu.wim");
    let _ = fs::remove_file(&tmp);
    for (k, e) in indexes.iter().enumerate() {
        ctx.check_cancel()?;
        ctx.step(format!(
            "boot.wim verkleinern – Index {}/{n} exportieren",
            k + 1
        ));
        dism::export(ctx, &boot, e.index, &tmp, e.index == boot_idx, &work.root)?;
    }
    system::make_writable(&boot)?;
    fs::remove_file(&boot).with_context(|| format!("Kann {} nicht löschen", boot.display()))?;
    fs::rename(&tmp, &boot)?;
    ctx.log(format!(
        "boot.wim nach Bereinigung: {}",
        human(fs::metadata(&boot)?.len())
    ));
    Ok(())
}

fn service_boot_index(ctx: &JobCtx, work: &WorkDir, plan: &Plan, label: &str) -> Result<()> {
    let target = Target {
        root: &work.root,
        dir: &work.mount_boot,
        label: label.to_string(),
        mode: Mode::Tolerant,
    };
    let total = plan.os_packages.len();
    let mut known = if total == 0 {
        None
    } else {
        read_packages(ctx, &work.mount_boot, &work.root)?
    };
    for (n, pkg) in plan.os_packages.iter().enumerate() {
        add_one(ctx, &target, "Update", pkg, n + 1, total, &mut known)?;
    }
    ctx.check_cancel()?;
    ctx.step(format!("{label}: Komponentenbereinigung (/ResetBase)"));
    if !dism::cleanup(ctx, &work.mount_boot, &work.root)? {
        ctx.log(format!(
            "Warnung: {label}: Bereinigung nicht möglich, im Image stehen ausstehende Vorgänge an \
             (0x800f0806). Der Index bleibt gültig, wird aber nicht verkleinert."
        ));
    }
    // Setup-Programme sichern: Sie müssen zur Version der boot.wim passen, sonst scheitert Setup.
    let setup = work.mount_boot.join("sources").join("setup.exe");
    if setup.is_file() {
        system::remove_dir_force(&plan.setup_files)?;
        fs::create_dir_all(&plan.setup_files)?;
        for name in ["setup.exe", "setuphost.exe"] {
            let from = work.mount_boot.join("sources").join(name);
            if from.is_file() {
                fs::copy(&from, plan.setup_files.join(name))
                    .with_context(|| format!("Kann {} nicht sichern", from.display()))?;
                ctx.log(format!("{label}: sources\\{name} gesichert"));
            }
        }
    }
    Ok(())
}

/// Setup Dynamic Updates nach `sources` entpacken, danach die gesicherten Setup-Programme aus der
/// boot.wim darüber kopieren (ihre Version muss zur boot.wim passen).
///
/// Anders als Microsofts Beispielskript werden die Bootdateien aus boot.wim (bootmgfw.efi,
/// bootmgr.efi, boot.stl) **nicht** aufs Medium kopiert: Das wären 2011-signierte Dateien, die die
/// mit „UEFI-Start mit 2023-Zertifikat“ eingesetzten 2023-Bootdateien wieder überschreiben würden.
fn apply_setup_du(ctx: &JobCtx, cfg: &BuildConfig, work: &WorkDir, plan: &Plan) -> Result<()> {
    let sources = work.iso.join("sources");
    let total = cfg.setup_du.len();
    for (n, cab) in cfg.setup_du.iter().enumerate() {
        ctx.check_cancel()?;
        let name = file_name(cab);
        ctx.step(format!("Setup Dynamic Update {}/{total} – {name}", n + 1));
        let args = vec![
            system::win_quote(&cab.display().to_string()),
            "-F:*".to_string(),
            system::win_quote(&sources.display().to_string()),
        ];
        // expand.exe meldet jede Datei einzeln und in der OEM-Codepage (Umlaute unleserlich) –
        // nur bei Fehler die letzten Zeilen ins Protokoll.
        let out = system::run(ctx, &system::system_exe("expand.exe"), &args, false)?;
        if out.code == 0 {
            ctx.log(format!(
                "Setup Dynamic Update {name}: nach sources entpackt"
            ));
        } else {
            for line in out.lines.iter().rev().take(10).rev() {
                ctx.log(format!("  {line}"));
            }
            bail!(
                "Setup Dynamic Update {name}: expand.exe meldet Fehlercode {}",
                out.code
            );
        }
    }
    ctx.check_cancel()?;
    ctx.step("Setup-Programme aus boot.wim übernehmen");
    for name in ["setup.exe", "setuphost.exe"] {
        let from = plan.setup_files.join(name);
        if from.is_file() {
            let to = sources.join(name);
            system::make_writable(&to)?;
            fs::copy(&from, &to)
                .with_context(|| format!("Kann {} nicht ersetzen", to.display()))?;
            ctx.log(format!("sources\\{name} aus boot.wim übernommen"));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// UEFI-Bootdateien mit „Windows UEFI CA 2023“
// ---------------------------------------------------------------------------

/// Name der gesicherten Datei (letzter Teil des Pfads im Image).
fn staged_name(src: &str) -> &str {
    src.rsplit('\\').next().unwrap_or(src)
}

/// Sichert die 2023-Bootdateien aus der eingebundenen Edition (`mount`) nach `dir`. Fehlt eine,
/// ist das ein Fehler – kein stilles Zurückfallen auf die 2011-Dateien der Quell-ISO.
fn stage_boot_files(ctx: &JobCtx, mount: &Path, dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;
    for (src, _) in BOOT_FILES_2023 {
        let from = win_path(mount, src);
        if !from.is_file() {
            bail!(
                "{src} fehlt in Edition 1 – dieses Image bringt keine UEFI-Bootdateien mit dem \
                 Zertifikat „Windows UEFI CA 2023“ mit. Bitte „UEFI-Start mit 2023-Zertifikat“ \
                 ausschalten (die Bootdateien bleiben dann wie in der Quell-ISO)."
            );
        }
        let to = dir.join(staged_name(src));
        system::make_writable(&to)?;
        fs::copy(&from, &to).with_context(|| format!("Kann {} nicht kopieren", from.display()))?;
        ctx.log(format!("{src} gesichert"));
    }
    Ok(())
}

/// Setzt die gesicherten 2023-Bootdateien im ISO-Inhalt ein.
fn install_boot_files(ctx: &JobCtx, iso_dir: &Path, staged: &Path) -> Result<()> {
    for (src, dest) in BOOT_FILES_2023 {
        let from = staged.join(staged_name(src));
        let to = win_path(iso_dir, dest);
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent)?;
        }
        system::make_writable(&to)?;
        fs::copy(&from, &to).with_context(|| format!("Kann {} nicht ersetzen", to.display()))?;
        ctx.log(format!("{dest} ← {src}"));
    }
    Ok(())
}

/// Protokolliert, welches Zertifikat die UEFI-Bootdateien im ISO-Inhalt tragen. Mit
/// `require_2023` ist eine Datei ohne „Windows UEFI CA 2023“ ein Fehler.
fn check_boot_files(ctx: &JobCtx, iso_dir: &Path, require_2023: bool) -> Result<()> {
    for (_, dest) in BOOT_FILES_2023 {
        let path = win_path(iso_dir, dest);
        if !path.is_file() {
            if require_2023 {
                bail!("{dest} fehlt im ISO-Inhalt");
            }
            ctx.log(format!("UEFI-Bootdatei {dest}: nicht vorhanden"));
            continue;
        }
        match secureboot::file_signers(&path)? {
            Some(s) => {
                ctx.log(format!("UEFI-Bootdatei {dest}: {}", s.describe()));
                if require_2023 && !s.ca2023 {
                    bail!(
                        "{dest} trägt nach dem Ersetzen kein Zertifikat „Windows UEFI CA 2023“ ({})",
                        s.describe()
                    );
                }
            }
            None => {
                ctx.log(format!(
                    "UEFI-Bootdatei {dest}: keine PE-Datei gefunden – Zertifikat nicht prüfbar"
                ));
                if require_2023 {
                    bail!("{dest}: Zertifikat nicht prüfbar (keine PE-Datei gefunden)");
                }
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Pakete einspielen
// ---------------------------------------------------------------------------

/// Umgang mit Rückmeldungen beim Einspielen.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// install.wim: „nicht zutreffend“ ist ein Hinweis, alles andere ein Fehler
    InstallWim,
    /// WinRE/boot.wim: „nicht zutreffend“ (0x800F081E) und 0x8007007E sind Warnungen
    Tolerant,
    /// Pflichtpaket (Safe OS Dynamic Update): nur Erfolg zählt
    Required,
}

/// Eingebundenes Image, in das Pakete eingespielt werden.
struct Target<'a> {
    /// Arbeitsordner (Protokoll, Scratch)
    root: &'a Path,
    /// Mount-Ordner
    dir: &'a Path,
    /// Vorsatz für Schritt- und Protokolltexte, z. B. „Edition 1/3“, „WinRE“
    label: String,
    mode: Mode,
}

/// Paketliste nur zur Kontrolle: Ein Lesefehler bricht den Lauf nicht ab (nur Abbruch durch den Benutzer).
fn read_packages(ctx: &JobCtx, dir: &Path, root: &Path) -> Result<Option<Vec<dism::Package>>> {
    ctx.check_cancel()?;
    ctx.log("Paketliste des Images lesen");
    match dism::get_packages(ctx, dir, root) {
        Ok(list) => Ok(Some(list)),
        Err(e) => {
            ctx.log(format!(
                "Warnung: Paketliste nicht lesbar, Kontrolle für das nächste Update entfällt: {e:#}"
            ));
            Ok(None)
        }
    }
}

/// Höchstzahl protokollierter Paketänderungen je Update (ein LCU ändert oft Hunderte Pakete).
const MAX_CHANGE_LINES: usize = 20;

fn add_one(
    ctx: &JobCtx,
    t: &Target,
    what: &str,
    pkg: &Path,
    n: usize,
    total: usize,
    known: &mut Option<Vec<dism::Package>>,
) -> Result<()> {
    ctx.check_cancel()?;
    let name = file_name(pkg);
    let label = &t.label;
    ctx.step(format!("{label}: {what} {n}/{total} – {name}"));
    match dism::add_package(ctx, t.dir, pkg, t.root, t.mode == Mode::Tolerant)? {
        PackageResult::Installed => {}
        PackageResult::ModNotFound => ctx.log(format!(
            "Warnung: {name} meldet in {label} 0x8007007E – laut Microsoft bekannt beim Einspielen \
             des kumulativen Updates in WinRE/boot.wim, der Lauf geht weiter"
        )),
        PackageResult::NotApplicable => {
            match t.mode {
                Mode::InstallWim => ctx.log(format!(
                    "Hinweis: {name} ist für diese Edition nicht zutreffend – übersprungen"
                )),
                Mode::Tolerant => ctx.log(format!(
                    "Warnung: {name} ist für {label} nicht zutreffend (0x800F081E) – übersprungen"
                )),
                Mode::Required => bail!(
                    "{what} {name} ist für {label} nicht zutreffend (0x800F081E) – passt es zur \
                     Windows-Version der ISO?"
                ),
            }
            return Ok(());
        }
    }
    let after = read_packages(ctx, t.dir, t.root)?;
    if let (Some(before), Some(after)) = (known.as_ref(), after.as_ref()) {
        let changes = dism::diff_packages(before, after);
        if changes.is_empty() {
            ctx.log(format!(
                "Hinweis: {name} hat die Paketliste nicht verändert – bereits enthalten \
                 oder für dieses Image nicht zutreffend (Details in dism.log)"
            ));
        } else {
            ctx.log(format!(
                "Paketliste nach {name}: {} Änderung(en)",
                changes.len()
            ));
            for c in changes.iter().take(MAX_CHANGE_LINES) {
                ctx.log(format!("  {c}"));
            }
            if changes.len() > MAX_CHANGE_LINES {
                ctx.log(format!(
                    "  … und {} weitere (dism /Get-Packages zeigt sie ohne die Features-on-Demand-Pakete)",
                    changes.len() - MAX_CHANGE_LINES
                ));
            }
        }
    }
    *known = after;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secureboot::{CA_2023, PCA_2011, test_pe};

    fn test_ctx() -> (JobCtx, std::sync::mpsc::Receiver<Event>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = JobCtx {
            tx,
            cancel: Arc::new(AtomicBool::new(false)),
            repaint: Box::new(|| {}),
            log_file: Mutex::new(None),
            start: Instant::now(),
        };
        (ctx, rx)
    }

    #[test]
    fn media_gets_only_last_cumulative_update() {
        let p = |n: &str| PathBuf::from(format!("u/{n}"));
        let list = vec![
            p("windows11.0-kb5043080-x64_a.msu"),
            p("windows11.0-kb5135566-x64_b.msu"),
            p("windows11.0-kb5137299-x64-ndp481_c.msu"),
        ];
        assert_eq!(media_target(&list), Some(list[1].clone()));
        assert_eq!(packages_before_target(&list), vec![list[0].clone()]);
        let only_net = vec![p("windows11.0-kb5137299-x64-ndp481_c.msu")];
        assert_eq!(media_target(&only_net), None);
        assert!(packages_before_target(&only_net).is_empty());
        assert_eq!(media_target(&[]), None);
    }

    fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("job-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn write(path: &Path, data: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }

    #[test]
    fn windows_paths_are_split() {
        let p = win_path(Path::new("basis"), r"efi\microsoft\boot\efisys.bin");
        assert_eq!(
            p,
            Path::new("basis")
                .join("efi")
                .join("microsoft")
                .join("boot")
                .join("efisys.bin")
        );
        assert_eq!(staged_name(BOOT_FILES_2023[0].0), "bootmgfw_EX.efi");
    }

    #[test]
    fn updates_are_staged_one_per_folder() {
        let root = temp_dir("stage");
        let store = root.join("downloads");
        fs::create_dir_all(&store).unwrap();
        let (a, b) = (store.join("a.msu"), store.join("b.cab"));
        write(&a, b"aaa");
        write(&b, b"bb");
        let staged = stage_updates(&[a, b], &root.join("updates"), "safeos-").unwrap();
        assert_eq!(
            staged,
            vec![
                root.join("updates").join("safeos-01").join("a.msu"),
                root.join("updates").join("safeos-02").join("b.cab"),
            ]
        );
        assert_eq!(fs::read(&staged[0]).unwrap(), b"aaa");
        assert_eq!(fs::read(&staged[1]).unwrap(), b"bb");
        // Bereitstellung löschen lässt den Update-Speicher unberührt (Hardlink oder Kopie)
        system::remove_dir_force(&root.join("updates")).unwrap();
        assert_eq!(fs::read(store.join("a.msu")).unwrap(), b"aaa");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn boot_files_2023_are_staged_installed_and_checked() {
        let (ctx, _rx) = test_ctx();
        let root = temp_dir("boot");
        let mount = root.join("mount");
        let staged = root.join("medien").join("boot2023");
        let iso = root.join("iso");
        // Quell-ISO mit 2011-Dateien
        let mut efisys_2011 = vec![0u8; 1024];
        efisys_2011.extend_from_slice(&test_pe(true, &[PCA_2011]));
        write(
            &win_path(&iso, r"efi\boot\bootx64.efi"),
            &test_pe(true, &[PCA_2011]),
        );
        write(
            &win_path(&iso, r"efi\microsoft\boot\efisys.bin"),
            &efisys_2011,
        );
        // Schalter aus: nur protokollieren (efisys_noprompt.bin fehlt hier)
        check_boot_files(&ctx, &iso, false).unwrap();
        // mit 2023 verlangt: 2011-Dateien sind ein Fehler
        assert!(check_boot_files(&ctx, &iso, true).is_err());

        // Image ohne die 2023-Dateien → klarer Fehler
        let e = stage_boot_files(&ctx, &mount, &staged)
            .unwrap_err()
            .to_string();
        assert!(e.contains("bootmgfw_EX.efi fehlt in Edition 1"), "{e}");
        assert!(e.contains("ausschalten"), "{e}");

        let mut efisys_2023 = vec![0u8; 512];
        efisys_2023.extend_from_slice(&test_pe(true, &[CA_2023]));
        write(
            &win_path(&mount, BOOT_FILES_2023[0].0),
            &test_pe(true, &[CA_2023]),
        );
        write(&win_path(&mount, BOOT_FILES_2023[1].0), &efisys_2023);
        // noprompt fehlt noch → Fehler
        assert!(stage_boot_files(&ctx, &mount, &staged).is_err());
        write(&win_path(&mount, BOOT_FILES_2023[2].0), &efisys_2023);
        stage_boot_files(&ctx, &mount, &staged).unwrap();
        install_boot_files(&ctx, &iso, &staged).unwrap();
        check_boot_files(&ctx, &iso, true).unwrap();
        assert_eq!(
            fs::read(win_path(&iso, r"efi\microsoft\boot\efisys_noprompt.bin")).unwrap(),
            efisys_2023
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn winre_is_replaced() {
        let root = temp_dir("winre");
        let mount = root.join("mount");
        let new = root.join("winre_neu.wim");
        fs::write(&new, b"neu").unwrap();
        // fehlt noch: wird angelegt
        replace_winre(&mount, &new).unwrap();
        let target = win_path(&mount, WINRE);
        assert_eq!(fs::read(&target).unwrap(), b"neu");
        // vorhanden und schreibgeschützt: wird trotzdem ersetzt
        fs::write(&new, b"neuer").unwrap();
        let mut p = fs::metadata(&target).unwrap().permissions();
        p.set_readonly(true);
        fs::set_permissions(&target, p).unwrap();
        replace_winre(&mount, &new).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"neuer");
        system::make_writable(&target).unwrap();
        fs::remove_dir_all(&root).unwrap();
    }
}
