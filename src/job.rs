//! Ablaufsteuerung: ISO einlesen und ISO aktualisieren (läuft in einem Hintergrund-Thread).

use crate::catalog::{self, Offer};
use crate::dism::{self, Edition, ImageInfo, PackageResult};
use crate::download;
use crate::iso;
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
}

pub struct SearchConfig {
    pub work_dir: PathBuf,
    pub image: ImageInfo,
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
    pub updates: Vec<PathBuf>,
    pub netfx3: bool,
    pub cleanup: bool,
    pub efi_noprompt: bool,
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
    updates: PathBuf,
    /// Heruntergeladene Updates (bleiben über Läufe hinweg erhalten)
    downloads: PathBuf,
}

impl WorkDir {
    fn new(root: &Path) -> WorkDir {
        WorkDir {
            root: root.to_path_buf(),
            iso: root.join("iso"),
            mount: root.join("mount"),
            updates: root.join("updates"),
            downloads: root.join("downloads"),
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
    ctx.step(format!(
        "ISO-Inhalt von {} in den Arbeitsordner kopieren",
        drive.display()
    ));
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

    // Reste eines abgebrochenen Laufs
    if dir_has_entries(&work.mount) {
        ctx.step("Hängendes Image aus einem früheren Lauf verwerfen");
        ctx.log("Im Mount-Ordner hängt noch ein Image – es wird verworfen");
        let _ = dism::unmount(ctx, &work.mount, false, &work.root);
        if dir_has_entries(&work.mount) {
            ctx.log(
                "Einbindung lässt sich nicht verwerfen – verwaiste Einbindungen werden aufgeräumt",
            );
            if let Err(e) = dism::cleanup_mountpoints(ctx, &work.root) {
                ctx.log(format!("Warnung: {e:#}"));
            }
        }
        if dir_has_entries(&work.mount) {
            bail!(
                "{} ist nicht leer. Bitte in einer Admin-Konsole \"dism /Cleanup-Mountpoints\" ausführen.",
                work.mount.display()
            );
        }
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
    fs::create_dir_all(&work.iso)?;
    fs::create_dir_all(&work.mount)?;
    Ok(())
}

/// Bricht ab, wenn DISM im Arbeitsordner nicht einbinden kann (OneDrive, Netzfreigabe …).
fn check_work_dir(dir: &Path) -> Result<()> {
    if let Some(why) = system::work_dir_problem(dir) {
        bail!(
            "Der Arbeitsordner {} {why}. Dort kann DISM das Abbild nicht einbinden. Bitte einen Ordner auf \
             einem lokalen Laufwerk außerhalb von OneDrive wählen, z. B. {}",
            dir.display(),
            system::default_work_dir().display()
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
    let offers = catalog::search(ctx, &cfg.image, &work.downloads.join(".katalog"))?;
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
    ] {
        if !offers.iter().any(|o| o.kind == kind) {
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
        let files = catalog::files_of(ctx, o, &work.downloads.join(".katalog"))?;
        for f in &files {
            ctx.log(format!("  {} → {}", o.kb, f.file_name));
        }
        plan.push((o, files));
    }
    let aria2 = download::ensure_aria2(ctx);
    let total: usize = plan.iter().map(|(_, f)| f.len()).sum();
    let mut n = 0;
    for (o, files) in &plan {
        let mut paths = Vec::new();
        for f in files {
            ctx.check_cancel()?;
            n += 1;
            ctx.step(format!("Herunterladen {n}/{total} – {}", f.file_name));
            paths.push(download::fetch_file(
                ctx,
                f,
                &work.downloads,
                aria2.as_deref(),
            )?);
        }
        // Je fertigem Angebot melden: Bei einem späteren Fehler stehen die fertigen schon in
        // der Liste, und nur dieses Angebot wird in der Oberfläche abgehakt.
        ctx.send(Event::Downloaded {
            offer_id: o.id.clone(),
            files: paths,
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

fn build(ctx: &JobCtx, cfg: &BuildConfig) -> Result<String> {
    system::ensure_windows()?;
    let work = WorkDir::new(&cfg.work_dir);
    if !work.root.join(MARKER).exists() || !work.iso.join("sources").is_dir() {
        bail!("Arbeitsordner ist nicht vorbereitet – bitte zuerst „ISO einlesen“");
    }
    ctx.open_log(&work.root.join("protokoll.log"));
    validate(cfg, &work)?;

    let sources = work.iso.join("sources");
    let servicing = cfg.netfx3 || cfg.cleanup || !cfg.updates.is_empty();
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
        dism::export(ctx, &src_image, *idx, &tmp, &work.root)?;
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
    if !cfg.updates.is_empty() {
        ctx.step("Updates bereitstellen");
        system::remove_dir_force(&work.updates)?;
        for (n, u) in cfg.updates.iter().enumerate() {
            let dir = work.updates.join(format!("{:02}", n + 1));
            fs::create_dir_all(&dir)?;
            let target = dir.join(u.file_name().unwrap());
            fs::copy(u, &target).with_context(|| format!("Kann {} nicht kopieren", u.display()))?;
            packages.push(target);
        }
    }

    // 3. Jede Edition einbinden und warten
    if !packages.is_empty()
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
            match service_image(ctx, cfg, &work, i, count, &packages) {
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
            dism::export(ctx, &wim, i, &final_tmp, &work.root)?;
        }
        fs::remove_file(&wim)?;
        fs::rename(&final_tmp, &wim)?;
        ctx.log(format!(
            "install.wim nach Bereinigung: {}",
            human(fs::metadata(&wim)?.len())
        ));
    }

    // 5. ISO bauen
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

fn validate(cfg: &BuildConfig, work: &WorkDir) -> Result<()> {
    check_work_dir(&cfg.work_dir)?;
    if cfg.keep_indexes.is_empty() {
        bail!("Bitte mindestens eine Edition auswählen");
    }
    for u in &cfg.updates {
        if !u.is_file() {
            bail!("Update {} nicht gefunden", u.display());
        }
    }
    let mut names: Vec<String> = cfg
        .updates
        .iter()
        .map(|u| u.file_name().unwrap().to_string_lossy().to_lowercase())
        .collect();
    names.sort();
    if let Some(w) = names.windows(2).find(|w| w[0] == w[1]) {
        bail!("Update-Dateiname doppelt: {}", w[0]);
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
    let (net_pkgs, os_pkgs): (Vec<&PathBuf>, Vec<&PathBuf>) =
        packages.iter().partition(|p| dism::is_dotnet_update(p));
    let total = packages.len();
    let mut n = 0;
    // Paketliste vor jedem Update; DISM meldet auch dann Erfolg, wenn ein Update nichts ändert
    // (bereits enthalten oder laut CompDB „Not applicable“).
    let mut known = if os_pkgs.is_empty() {
        None
    } else {
        read_packages(ctx, work)?
    };

    for pkg in &os_pkgs {
        n += 1;
        add_one(ctx, work, pkg, i, count, n, total, &mut known)?;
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
        known = read_packages(ctx, work)?;
    }
    for pkg in &net_pkgs {
        n += 1;
        add_one(ctx, work, pkg, i, count, n, total, &mut known)?;
    }
    Ok(())
}

/// Paketliste nur zur Kontrolle: Ein Lesefehler bricht den Lauf nicht ab (nur Abbruch durch den Benutzer).
fn read_packages(ctx: &JobCtx, work: &WorkDir) -> Result<Option<Vec<dism::Package>>> {
    ctx.check_cancel()?;
    ctx.log("Paketliste des Images lesen");
    match dism::get_packages(ctx, &work.mount, &work.root) {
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

#[allow(clippy::too_many_arguments)]
fn add_one(
    ctx: &JobCtx,
    work: &WorkDir,
    pkg: &Path,
    i: u32,
    count: u32,
    n: usize,
    total: usize,
    known: &mut Option<Vec<dism::Package>>,
) -> Result<()> {
    ctx.check_cancel()?;
    let name = pkg.file_name().unwrap().to_string_lossy();
    ctx.step(format!("Edition {i}/{count}: Update {n}/{total} – {name}"));
    match dism::add_package(ctx, &work.mount, pkg, &work.root)? {
        PackageResult::Installed => {
            let after = read_packages(ctx, work)?;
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
        }
        PackageResult::NotApplicable => ctx.log(format!(
            "Hinweis: {name} ist für diese Edition nicht zutreffend – übersprungen"
        )),
    }
    Ok(())
}
