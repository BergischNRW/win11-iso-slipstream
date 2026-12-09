//! Oberfläche (egui/eframe).

use crate::catalog::{Kind, Offer};
use crate::dism::{Edition, ImageInfo};
use crate::job::{self, AnalyzeConfig, BuildConfig, DownloadConfig, Event, SearchConfig};
use crate::system::{self, human};
use crate::update;
use eframe::egui::{
    self, Color32, FontData, FontDefinitions, FontFamily, FontId, Stroke, TextStyle, Theme,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};

const TITLE: &str = "Win11 ISO Slipstream";

pub fn run(update_check: bool) -> anyhow::Result<()> {
    update::spawn_cleanup();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(TITLE)
            .with_icon(
                eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon-256.png"))
                    .unwrap_or_default(),
            )
            .with_inner_size([1000.0, 800.0])
            .with_min_inner_size([760.0, 560.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };
    eframe::run_native(
        TITLE,
        options,
        Box::new(|cc| {
            let semibold = install_fonts(&cc.egui_ctx);
            apply_style(&cc.egui_ctx);
            Ok(Box::new(App {
                semibold,
                update_rx: (update_check && cfg!(windows)).then(update::spawn_check),
                ..Default::default()
            }))
        }),
    )
    .map_err(|e| anyhow::anyhow!("Oberfläche konnte nicht gestartet werden: {e}"))
}

const SEMIBOLD: &str = "Semibold";
const SECTION_GAP: f32 = 18.0;
const CARD_MARGIN: i8 = 14;
const PAGE_MARGIN: i8 = 16;

/// Themenabhängige Farben (Kontraste >= 5,5:1 auf den jeweiligen Flächen).
struct Palette {
    weak: Color32,
    ok: Color32,
    warn: Color32,
    err: Color32,
    accent: Color32,
    panel: Color32,
    card: Color32,
    stripe: Color32,
    field: Color32,
    text: Color32,
    card_stroke: Color32,
    ctrl_stroke: Color32,
}

impl Palette {
    fn of(dark: bool) -> Self {
        let g = Color32::from_gray;
        let c = Color32::from_rgb;
        if dark {
            Palette {
                text: c(230, 230, 230),
                weak: c(170, 170, 170),
                ok: c(100, 214, 130),
                warn: c(255, 180, 70),
                err: c(255, 120, 120),
                accent: c(140, 196, 255),
                panel: g(24),
                card: g(33),
                stripe: g(42),
                field: g(17),
                card_stroke: g(64),
                ctrl_stroke: g(120),
            }
        } else {
            Palette {
                text: c(28, 28, 28),
                weak: c(92, 92, 92),
                ok: c(0, 110, 45),
                warn: c(148, 76, 0),
                err: c(176, 28, 28),
                accent: c(0, 74, 140),
                panel: g(244),
                card: g(255),
                stripe: g(244),
                field: g(255),
                card_stroke: g(205),
                ctrl_stroke: g(140),
            }
        }
    }
}

fn pal(ui: &egui::Ui) -> Palette {
    Palette::of(ui.visuals().dark_mode)
}

fn win_font(names: &[&str]) -> Option<Vec<u8>> {
    let root = std::env::var_os("SystemRoot")
        .or_else(|| std::env::var_os("WINDIR"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let dir = root.join("Fonts");
    names.iter().find_map(|n| std::fs::read(dir.join(n)).ok())
}

/// Lädt Windows-Systemschriften zur Laufzeit (nichts eingebettet). Liefert, ob Semibold vorhanden ist.
fn install_fonts(ctx: &egui::Context) -> bool {
    let mut fonts = FontDefinitions::default();
    let mut semibold = false;
    if let Some(bytes) = win_font(&["segoeui.ttf"]) {
        fonts
            .font_data
            .insert("win-ui".into(), Arc::new(FontData::from_owned(bytes)));
        if let Some(list) = fonts.families.get_mut(&FontFamily::Proportional) {
            list.insert(0, "win-ui".into());
        }
        if let Some(bytes) = win_font(&["seguisb.ttf", "segoeuib.ttf"]) {
            fonts.font_data.insert(
                "win-ui-semibold".into(),
                Arc::new(FontData::from_owned(bytes)),
            );
            let mut chain = vec!["win-ui-semibold".to_string()];
            chain.extend(
                fonts
                    .families
                    .get(&FontFamily::Proportional)
                    .cloned()
                    .unwrap_or_default(),
            );
            fonts
                .families
                .insert(FontFamily::Name(SEMIBOLD.into()), chain);
            semibold = true;
        }
    }
    if let Some(bytes) = win_font(&["CascadiaMono.ttf", "consola.ttf"]) {
        fonts
            .font_data
            .insert("win-mono".into(), Arc::new(FontData::from_owned(bytes)));
        if let Some(list) = fonts.families.get_mut(&FontFamily::Monospace) {
            list.insert(0, "win-mono".into());
        }
    }
    ctx.set_fonts(fonts);
    semibold
}

fn apply_style(ctx: &egui::Context) {
    ctx.set_theme(egui::ThemePreference::System);
    for theme in [Theme::Light, Theme::Dark] {
        ctx.style_mut_of(theme, |s| {
            let dark = theme == Theme::Dark;
            let p = Palette::of(dark);
            s.text_styles.insert(
                TextStyle::Small,
                FontId::new(12.5, FontFamily::Proportional),
            );
            s.text_styles
                .insert(TextStyle::Body, FontId::new(14.5, FontFamily::Proportional));
            s.text_styles.insert(
                TextStyle::Button,
                FontId::new(14.5, FontFamily::Proportional),
            );
            s.text_styles.insert(
                TextStyle::Heading,
                FontId::new(22.0, FontFamily::Proportional),
            );
            s.text_styles.insert(
                TextStyle::Monospace,
                FontId::new(14.0, FontFamily::Monospace),
            );
            s.spacing.item_spacing = egui::vec2(10.0, 8.0);
            s.spacing.button_padding = egui::vec2(14.0, 6.0);
            s.spacing.interact_size = egui::vec2(44.0, 30.0);
            s.spacing.icon_width = 17.0;
            s.spacing.icon_width_inner = 9.0;
            s.spacing.icon_spacing = 7.0;
            s.spacing.indent = 22.0;
            let v = &mut s.visuals;
            v.panel_fill = p.panel;
            v.window_fill = p.panel;
            v.faint_bg_color = p.stripe;
            v.extreme_bg_color = p.field;
            v.weak_text_color = Some(p.weak);
            v.warn_fg_color = p.warn;
            v.error_fg_color = p.err;
            v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, p.text);
            v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, p.card_stroke);
            v.widgets.inactive.fg_stroke = Stroke::new(1.0, p.text);
            v.widgets.inactive.bg_stroke = Stroke::new(1.0, p.ctrl_stroke);
            let (idle, hover) = if dark { (52, 66) } else { (232, 220) };
            v.widgets.inactive.weak_bg_fill = Color32::from_gray(idle);
            v.widgets.hovered.weak_bg_fill = Color32::from_gray(hover);
            let r = egui::CornerRadius::same(6);
            v.widgets.noninteractive.corner_radius = r;
            v.widgets.inactive.corner_radius = r;
            v.widgets.hovered.corner_radius = r;
            v.widgets.active.corner_radius = r;
        });
    }
}

fn card<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let p = pal(ui);
    egui::Frame::new()
        .fill(p.card)
        .stroke(Stroke::new(1.0, p.card_stroke))
        .corner_radius(8.0)
        .inner_margin(CARD_MARGIN)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

fn section_title(ui: &mut egui::Ui, semibold: bool, text: &str) {
    let mut t = egui::RichText::new(text).size(17.0).color(pal(ui).accent);
    t = if semibold {
        t.family(FontFamily::Name(SEMIBOLD.into()))
    } else {
        t.strong()
    };
    ui.label(t);
    ui.add_space(4.0);
}

/// Eine Zeile „Beschriftung – Eingabefeld – Knopf“. Das Feld füllt den Rest der Breite, ohne dass
/// Knopf- oder Beschriftungsbreiten geschätzt werden müssen (Knopf wird zuerst rechts platziert).
/// Rückgabe: (Text geändert, Knopf geklickt).
fn path_row(ui: &mut egui::Ui, label: &str, text: &mut String, button: &str) -> (bool, bool) {
    let mut changed = false;
    let mut clicked = false;
    ui.horizontal(|ui| {
        // Feste Breite für die Beschriftung und gleich breite Knöpfe: Alle Felder beginnen und
        // enden bündig untereinander.
        let h = ui.spacing().interact_size.y;
        ui.allocate_ui_with_layout(
            egui::vec2(120.0, h),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.set_min_size(egui::vec2(120.0, h));
                ui.label(label);
            },
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            clicked = ui
                .add(egui::Button::new(button).min_size(egui::vec2(160.0, 0.0)))
                .clicked();
            changed = ui
                .add(egui::TextEdit::singleline(text).desired_width(f32::INFINITY))
                .changed();
        });
    });
    (changed, clicked)
}

/// Blendet die Ränder eines Scrollbereichs weich in den Hintergrund aus, solange dort noch
/// Inhalt verborgen ist: oben, sobald gescrollt wurde, unten, solange noch etwas folgt.
/// Die Stärke wächst mit dem verbleibenden Weg, damit der Verlauf am Ende sanft verschwindet.
fn scroll_fade<R>(
    ui: &egui::Ui,
    out: &egui::scroll_area::ScrollAreaOutput<R>,
    bg: Color32,
    height: f32,
) {
    let mut r = out.inner_rect;
    let scroll = &ui.spacing().scroll;
    if scroll.floating {
        // Den schwebenden Scrollbalken nicht überdecken.
        r.max.x -= scroll.bar_width + scroll.bar_outer_margin;
    }
    let max = (out.content_size.y - r.height()).max(0.0);
    let offset = out.state.clamped_offset().y;
    let height = height.min(r.height() / 3.0);
    let top = (offset / height).clamp(0.0, 1.0);
    let bottom = ((max - offset) / height).clamp(0.0, 1.0);
    let painter = ui.painter().with_clip_rect(r);
    let band = |y0: f32, y1: f32, c0: Color32, c1: Color32| {
        let mut m = egui::Mesh::default();
        m.colored_vertex(egui::pos2(r.left(), y0), c0);
        m.colored_vertex(egui::pos2(r.right(), y0), c0);
        m.colored_vertex(egui::pos2(r.left(), y1), c1);
        m.colored_vertex(egui::pos2(r.right(), y1), c1);
        m.add_triangle(0, 1, 2);
        m.add_triangle(1, 2, 3);
        painter.add(m);
    };
    if top > 0.0 {
        band(
            r.top(),
            r.top() + height,
            bg.gamma_multiply(top),
            Color32::TRANSPARENT,
        );
    }
    if bottom > 0.0 {
        band(
            r.bottom() - height,
            r.bottom(),
            Color32::TRANSPARENT,
            bg.gamma_multiply(bottom),
        );
    }
}

fn hint(ui: &mut egui::Ui, text: impl Into<String>) {
    let c = pal(ui).weak;
    ui.label(egui::RichText::new(text.into()).small().color(c));
}

#[derive(PartialEq, Clone, Copy)]
enum Phase {
    Idle,
    Analyzing,
    Searching,
    Downloading,
    Building,
}

struct App {
    source_iso: String,
    work_dir: String,
    output_iso: String,
    label: String,

    image_file: String,
    editions: Vec<(Edition, bool)>,
    /// Arbeitsordner passt zu den angezeigten Editionen
    analyzed: bool,
    /// Version/Architektur der eingelesenen ISO
    image_info: Option<ImageInfo>,
    /// Gefundene Updates aus dem Katalog (mit Auswahl)
    offers: Vec<(Offer, bool)>,
    /// Suche wurde ausgeführt (auch wenn nichts gefunden wurde)
    searched: bool,

    updates: Vec<PathBuf>,
    netfx3: bool,
    cleanup: bool,
    efi_noprompt: bool,

    /// Zuletzt automatisch vorgeschlagene Ziel-ISO (wird beim Quellwechsel mitgeführt)
    auto_output: String,
    /// Fenster soll nach dem Ende des laufenden Vorgangs schließen
    close_after_job: bool,

    phase: Phase,
    rx: Option<Receiver<Event>>,
    cancel: Arc<AtomicBool>,
    log: Vec<String>,
    step: String,
    progress: Option<f32>,
    result: Option<Result<String, String>>,
    /// Windows-Schrift Segoe UI Semibold wurde geladen
    semibold: bool,

    /// Programm-Update: Nachrichten des Prüf- bzw. Lade-Threads
    update_rx: Option<Receiver<update::Msg>>,
    update: UpdateState,
}

/// Zustand des Programm-Updates (Hinweisbalken oben im Fenster).
#[derive(Clone, PartialEq, Debug)]
enum UpdateState {
    None,
    Available(String),
    Installing(String),
    Failed(String, String),
}

impl Default for App {
    fn default() -> Self {
        App {
            source_iso: String::new(),
            work_dir: String::new(),
            output_iso: String::new(),
            label: String::new(),
            image_file: String::new(),
            editions: Vec::new(),
            analyzed: false,
            image_info: None,
            offers: Vec::new(),
            searched: false,
            updates: Vec::new(),
            netfx3: true,
            cleanup: true,
            efi_noprompt: false,
            auto_output: String::new(),
            close_after_job: false,
            phase: Phase::Idle,
            rx: None,
            cancel: Arc::new(AtomicBool::new(false)),
            log: Vec::new(),
            step: String::new(),
            progress: None,
            result: None,
            semibold: false,
            update_rx: None,
            update: UpdateState::None,
        }
    }
}

impl App {
    fn busy(&self) -> bool {
        self.phase != Phase::Idle
    }

    fn updating(&self) -> bool {
        matches!(self.update, UpdateState::Installing(_))
    }

    /// Nachrichten der Update-Prüfung bzw. des Update-Downloads abholen.
    fn poll_update(&mut self, ctx: &egui::Context) {
        let Some(rx) = self.update_rx.take() else {
            return;
        };
        loop {
            match rx.try_recv() {
                Ok(update::Msg::Info(l)) => self.log.push(l),
                Ok(update::Msg::Available(v)) => {
                    self.log.push(format!(
                        "Programm-Update: Version {v} verfügbar (installiert {})",
                        update::CURRENT
                    ));
                    self.update = UpdateState::Available(v);
                }
                Ok(update::Msg::Installed(exe)) => {
                    let version = match &self.update {
                        UpdateState::Installing(v) => v.clone(),
                        _ => String::new(),
                    };
                    match update::restart(&exe) {
                        Ok(()) => {
                            self.log
                                .push("Programm-Update: neue Version gestartet".into());
                            self.update = UpdateState::None;
                            self.close_after_job = true;
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                        Err(e) => {
                            let e = format!(
                                "{e:#} – die neue Version ist installiert und startet beim nächsten Aufruf"
                            );
                            self.log.push(format!("Programm-Update: {e}"));
                            self.update = UpdateState::Failed(version, e);
                        }
                    }
                    return;
                }
                Ok(update::Msg::Failed(e)) => {
                    self.log
                        .push(format!("Programm-Update fehlgeschlagen: {e}"));
                    let version = match &self.update {
                        UpdateState::Installing(v) => v.clone(),
                        _ => String::new(),
                    };
                    self.update = UpdateState::Failed(version, e);
                    return;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    if self.updating() {
                        self.update = UpdateState::Failed(
                            String::new(),
                            "Update-Vorgang unerwartet beendet".into(),
                        );
                    }
                    return;
                }
            }
        }
        self.update_rx = Some(rx);
        // Thread läuft noch: regelmäßig nachsehen, auch ohne Benutzereingabe
        ctx.request_repaint_after(std::time::Duration::from_millis(250));
    }

    /// Hinweisbalken für das Programm-Update (nur sichtbar, wenn es etwas zu melden gibt).
    fn update_banner(&mut self, ui: &mut egui::Ui) {
        if self.update == UpdateState::None {
            return;
        }
        let p = pal(ui);
        egui::Frame::new()
            .fill(p.card)
            .stroke(Stroke::new(1.5, p.accent))
            .corner_radius(8.0)
            .inner_margin(CARD_MARGIN)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                match self.update.clone() {
                    UpdateState::None => {}
                    UpdateState::Available(v) => {
                        ui.label(
                            egui::RichText::new(format!(
                                "Neue Version {v} verfügbar (installiert: {})",
                                update::CURRENT
                            ))
                            .color(p.accent),
                        );
                        ui.horizontal(|ui| {
                            let busy = self.busy();
                            let install = ui
                                .add_enabled(
                                    !busy,
                                    egui::Button::new("Herunterladen und neu starten"),
                                )
                                .on_disabled_hover_text("Erst nach dem laufenden Vorgang möglich");
                            if install.clicked() {
                                self.log.push(format!("Programm-Update auf Version {v} gestartet"));
                                self.update_rx = Some(update::spawn_install(v.clone()));
                                self.update = UpdateState::Installing(v.clone());
                            }
                            if ui.button("Später").clicked() {
                                self.update = UpdateState::None;
                            }
                            ui.hyperlink_to("Was ist neu?", update::release_page(&v));
                        });
                        hint(
                            ui,
                            "Die Prüfsumme aus dem Release wird kontrolliert. Das Programm ersetzt sich selbst und startet neu.",
                        );
                    }
                    UpdateState::Installing(v) => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(format!("Version {v} wird geladen und geprüft …"));
                        });
                    }
                    UpdateState::Failed(v, e) => {
                        ui.label(
                            egui::RichText::new(format!("✖ Programm-Update fehlgeschlagen: {e}"))
                                .color(p.err),
                        );
                        ui.horizontal(|ui| {
                            if !v.is_empty() {
                                ui.hyperlink_to("Release-Seite öffnen", update::release_page(&v));
                            }
                            if ui.button("Schließen").clicked() {
                                self.update = UpdateState::None;
                            }
                        });
                    }
                }
            });
        ui.add_space(SECTION_GAP);
    }

    fn reset_analysis(&mut self) {
        self.analyzed = false;
        self.editions.clear();
        self.image_info = None;
        self.offers.clear();
        self.searched = false;
        // Eine alte Erfolgsmeldung passt nicht mehr zu geänderter Quelle/Arbeitsordner
        self.result = None;
    }

    fn set_source(&mut self, path: PathBuf) {
        self.source_iso = path.display().to_string();
        self.reset_analysis();
        let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
        let stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        if self.work_dir.is_empty() {
            // Neben der ISO – außer dort kann DISM nicht einbinden (OneDrive, Netzfreigabe)
            let next_to_iso = dir.join("ISO-Arbeitsordner");
            self.work_dir = if system::work_dir_problem(&next_to_iso).is_none() {
                next_to_iso
            } else {
                system::default_work_dir()
            }
            .display()
            .to_string();
        }
        // Ziel-ISO nur neu vorschlagen, wenn sie leer ist oder noch der alte Vorschlag drinsteht
        if self.output_iso.trim().is_empty() || self.output_iso == self.auto_output {
            self.output_iso = dir
                .join(format!("{stem}_aktualisiert.iso"))
                .display()
                .to_string();
            self.auto_output = self.output_iso.clone();
        }
    }

    fn add_updates(&mut self, paths: impl IntoIterator<Item = PathBuf>) {
        for p in paths {
            let ext = p
                .extension()
                .map(|e| e.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            if (ext == "msu" || ext == "cab") && !self.updates.contains(&p) {
                self.updates.push(p);
            }
        }
    }

    fn start(&mut self, ctx: &egui::Context, analyze: bool) {
        let (tx, repaint) = self.prepare_job(ctx);
        if analyze {
            self.phase = Phase::Analyzing;
            self.reset_analysis();
            let cfg = AnalyzeConfig {
                source_iso: PathBuf::from(self.source_iso.trim()),
                work_dir: PathBuf::from(self.work_dir.trim()),
            };
            job::spawn_analyze(cfg, tx, self.cancel.clone(), repaint);
        } else {
            self.phase = Phase::Building;
            let cfg = BuildConfig {
                source_iso: PathBuf::from(self.source_iso.trim()),
                work_dir: PathBuf::from(self.work_dir.trim()),
                output_iso: PathBuf::from(self.output_iso.trim()),
                label: self.label.trim().to_string(),
                keep_indexes: self
                    .editions
                    .iter()
                    .filter(|(_, on)| *on)
                    .map(|(e, _)| e.index)
                    .collect(),
                updates: self.updates.clone(),
                netfx3: self.netfx3,
                cleanup: self.cleanup,
                efi_noprompt: self.efi_noprompt,
            };
            // analyzed wird erst bei Event::WorkDirChanged zurückgesetzt – scheitert die
            // Vorprüfung, bleibt der Arbeitsordner unverändert und muss nicht neu eingelesen werden.
            job::spawn_build(cfg, tx, self.cancel.clone(), repaint);
        }
    }

    fn start_search(&mut self, ctx: &egui::Context) {
        let Some(image) = self.image_info.clone() else {
            return;
        };
        let (tx, repaint) = self.prepare_job(ctx);
        self.phase = Phase::Searching;
        self.offers.clear();
        self.searched = false;
        let cfg = SearchConfig {
            work_dir: PathBuf::from(self.work_dir.trim()),
            image,
        };
        job::spawn_search(cfg, tx, self.cancel.clone(), repaint);
    }

    fn start_download(&mut self, ctx: &egui::Context) {
        let offers: Vec<Offer> = self
            .offers
            .iter()
            .filter(|(_, on)| *on)
            .map(|(o, _)| o.clone())
            .collect();
        if offers.is_empty() {
            return;
        }
        let (tx, repaint) = self.prepare_job(ctx);
        self.phase = Phase::Downloading;
        let cfg = DownloadConfig {
            work_dir: PathBuf::from(self.work_dir.trim()),
            offers,
        };
        job::spawn_download(cfg, tx, self.cancel.clone(), repaint);
    }

    fn prepare_job(
        &mut self,
        ctx: &egui::Context,
    ) -> (std::sync::mpsc::Sender<Event>, Box<dyn Fn() + Send + Sync>) {
        let (tx, rx) = channel();
        self.rx = Some(rx);
        self.cancel = Arc::new(AtomicBool::new(false));
        self.log.clear();
        self.result = None;
        self.progress = None;
        self.step.clear();
        let c = ctx.clone();
        let repaint: Box<dyn Fn() + Send + Sync> = Box::new(move || c.request_repaint());
        (tx, repaint)
    }

    fn poll(&mut self) {
        let Some(rx) = self.rx.take() else { return };
        let mut finished = false;
        loop {
            let ev = match rx.try_recv() {
                Ok(ev) => ev,
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    // Kanal zu, ohne dass „Finished“ kam: Hintergrund-Thread abgestürzt
                    self.result = Some(Err(
                        "Der Vorgang wurde unerwartet beendet (siehe Protokoll)".into(),
                    ));
                    finished = true;
                    break;
                }
            };
            match ev {
                Event::Log(l) => self.log.push(l),
                Event::Step(s) => {
                    self.step = s;
                    self.progress = None;
                }
                Event::Progress(p) => self.progress = p,
                Event::Analyzed(a) => {
                    self.label = a.label;
                    self.image_file = a.image_file;
                    self.editions = a.editions.into_iter().map(|e| (e, false)).collect();
                    self.image_info = a.image;
                    self.analyzed = true;
                }
                Event::Searched(offers) => {
                    // Vorauswahl: alles, was nicht nachweislich schon in der ISO steckt
                    self.offers = offers
                        .into_iter()
                        .map(|o| {
                            let on = o.newer != Some(false);
                            (o, on)
                        })
                        .collect();
                    self.searched = true;
                }
                Event::Downloaded { offer_id, files } => {
                    self.add_updates(files);
                    for (o, on) in &mut self.offers {
                        if o.id == offer_id {
                            *on = false;
                        }
                    }
                }
                Event::WorkDirChanged => self.analyzed = false,
                Event::Finished(r) => {
                    self.result = Some(r);
                    finished = true;
                    // Danach schließt der Thread den Kanal – das ist das normale Ende, kein Absturz
                    break;
                }
            }
        }
        if finished {
            self.phase = Phase::Idle;
            self.progress = None;
        } else {
            self.rx = Some(rx);
        }
    }

    /// Alles, was vor „ISO einlesen“ noch fehlt (leer = bereit).
    fn analyze_blockers(&self) -> Vec<String> {
        let mut b = Vec::new();
        if self.source_iso.trim().is_empty() {
            b.push("Quell-ISO wählen".to_string());
        } else if !Path::new(self.source_iso.trim()).is_file() {
            b.push("Quell-ISO nicht gefunden".to_string());
        }
        if self.work_dir.trim().is_empty() {
            b.push("Arbeitsordner angeben".to_string());
        } else if let Some(why) = system::work_dir_problem(Path::new(self.work_dir.trim())) {
            b.push(format!(
                "Arbeitsordner {why} – dort kann DISM nicht einbinden. Lokalen Ordner wählen, z. B. {}",
                system::default_work_dir().display()
            ));
        }
        b
    }

    /// Alles, was vor „ISO aktualisieren“ noch fehlt (leer = bereit).
    fn build_blockers(&self) -> Vec<String> {
        let mut b = Vec::new();
        if !self.analyzed {
            b.push("ISO noch nicht eingelesen (Abschnitt 1: „ISO einlesen“)".to_string());
        } else if !self.editions.iter().any(|(_, on)| *on) {
            b.push("keine Edition ausgewählt (Abschnitt 2)".to_string());
        }
        let out = self.output_iso.trim();
        if out.is_empty() {
            b.push("keine Ziel-ISO angegeben (Abschnitt 1)".to_string());
        } else if Path::new(out).exists() {
            b.push(
                "Ziel-ISO existiert bereits – anderen Namen wählen oder Datei löschen".to_string(),
            );
        } else if Path::new(out)
            .parent()
            .is_some_and(|p| !p.as_os_str().is_empty() && !p.is_dir())
        {
            b.push("Ordner der Ziel-ISO existiert nicht".to_string());
        }
        for u in &self.updates {
            if !u.is_file() {
                let name = u
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                b.push(format!("Update-Datei fehlt: {name}"));
            }
        }
        // Gleicher Dateiname aus zwei Ordnern (z. B. von Hand und aus dem Katalog-Download)
        let mut names: Vec<String> = self
            .updates
            .iter()
            .filter_map(|u| u.file_name())
            .map(|n| n.to_string_lossy().to_lowercase())
            .collect();
        let total = names.len();
        names.sort();
        names.dedup();
        if names.len() < total {
            b.push(
                "eine Update-Datei steht doppelt in der Liste (gleicher Name) – eine entfernen"
                    .to_string(),
            );
        }
        if self.analyzed
            && self.netfx3
            && !Path::new(self.work_dir.trim())
                .join("iso")
                .join("sources")
                .join("sxs")
                .is_dir()
        {
            b.push("sources\\sxs fehlt in der ISO – „.NET 3.5 aktivieren“ abwählen".to_string());
        }
        b
    }
}

impl eframe::App for App {
    /// Läuft vor jedem `ui()` und auch bei minimiertem Fenster (dann ohne `ui()`).
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll();
        self.poll_update(ctx);

        // Fenster schließen während eines Vorgangs: beim ersten Mal sauber abbrechen (aria2
        // beenden, DISM-Schritt zu Ende führen, Image freigeben) und danach schließen.
        // Ein zweiter Schließwunsch schließt sofort (Notausstieg, falls ein Schritt hängt).
        if ctx.input(|i| i.viewport().close_requested()) && self.updating() {
            // Während des Updates (Laden, Tausch der exe) das erste Schließen abfangen; danach
            // schließt das Programm von selbst. Ein zweites Schließen beendet sofort.
            if !self.close_after_job {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.close_after_job = true;
            }
            return;
        }
        if ctx.input(|i| i.viewport().close_requested()) && self.busy() {
            if self.close_after_job {
                return;
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.cancel.store(true, Ordering::Relaxed);
            self.close_after_job = true;
        }
        if self.close_after_job && !self.busy() && !self.updating() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = &ui.ctx().clone();

        // Drag & Drop: .iso als Quelle, .msu/.cab als Updates
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .filter(|p| !p.as_os_str().is_empty())
                .collect()
        });
        if !dropped.is_empty() && !self.busy() && !self.updating() {
            for p in &dropped {
                if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("iso")) {
                    self.set_source(p.clone());
                }
            }
            self.add_updates(dropped);
        }

        egui::Panel::bottom("log")
            .resizable(true)
            .default_size(220.0)
            .min_size(140.0)
            .frame(
                egui::Frame::side_top_panel(ui.style())
                    .inner_margin(egui::Margin::symmetric(PAGE_MARGIN, 10)),
            )
            .show(ui, |ui| self.log_panel(ui));

        egui::CentralPanel::default()
            .frame(egui::Frame::central_panel(ui.style()).inner_margin(PAGE_MARGIN))
            .show(ui, |ui| {
            let out = egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                ui.heading(TITLE);
                if !cfg!(windows) {
                    ui.colored_label(
                        pal(ui).warn,
                        "Hinweis: DISM gibt es nur unter Windows – Einlesen und Aktualisieren funktionieren nur dort.",
                    );
                }
                ui.add_space(10.0);
                self.update_banner(ui);
                let busy = self.busy() || self.updating();
                ui.add_enabled_ui(!busy, |ui| {
                    self.section_source(ui, ctx);
                    ui.add_space(SECTION_GAP);
                    self.section_editions(ui);
                    ui.add_space(SECTION_GAP);
                    self.section_updates(ui, ctx);
                    ui.add_space(SECTION_GAP);
                    self.section_options(ui);
                });
                ui.add_space(20.0);
                let updating = self.updating();
                ui.add_enabled_ui(!updating, |ui| self.section_actions(ui, ctx));
            });
            scroll_fade(ui, &out, ui.visuals().panel_fill, 48.0);
        });
    }
}

impl App {
    fn section_source(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        card(ui, |ui| {
            section_title(ui, self.semibold, "1. Quelle und Ziel");
            let (changed, browse) =
                path_row(ui, "Quell-ISO:", &mut self.source_iso, "Durchsuchen …");
            if changed {
                self.reset_analysis();
            }
            if browse
                && let Some(p) = rfd::FileDialog::new()
                    .add_filter("ISO-Abbild", &["iso"])
                    .pick_file()
            {
                self.set_source(p);
            }
            ui.add_space(6.0);
            let (changed, browse) = path_row(ui, "Arbeitsordner:", &mut self.work_dir, "Wählen …");
            if changed {
                self.reset_analysis();
            }
            if browse && let Some(p) = rfd::FileDialog::new().pick_folder() {
                self.work_dir = p.display().to_string();
                self.reset_analysis();
            }
            ui.add_space(6.0);
            let (_, browse) = path_row(ui, "Ziel-ISO:", &mut self.output_iso, "Speichern unter …");
            if browse
                && let Some(p) = rfd::FileDialog::new()
                    .add_filter("ISO-Abbild", &["iso"])
                    .save_file()
            {
                self.output_iso = p.display().to_string();
            }
            hint(
                ui,
                "Der Arbeitsordner braucht etwa das Dreifache der ISO-Größe an freiem Platz \
                 (ISO-Inhalt, eingebundenes Image, Exporte).",
            );
            ui.horizontal_wrapped(|ui| {
                let blockers = self.analyze_blockers();
                let resp = ui.add_enabled(blockers.is_empty(), egui::Button::new("ISO einlesen"));
                if blockers.is_empty() {
                    if resp.clicked() {
                        self.start(ctx, true);
                    }
                } else {
                    let text = format!("Noch nicht möglich:\n• {}", blockers.join("\n• "));
                    resp.on_disabled_hover_text(&text);
                    ui.label(egui::RichText::new(format!("Fehlt: {}", blockers.join(", "))).weak());
                }
                if self.analyzed {
                    ui.label(format!("✔ {} eingelesen", self.image_file));
                }
            });
        });
    }

    fn section_editions(&mut self, ui: &mut egui::Ui) {
        card(ui, |ui| {
            section_title(ui, self.semibold, "2. Editionen behalten");
            if self.editions.is_empty() {
                ui.label(egui::RichText::new("Erscheint nach dem Einlesen der ISO.").weak());
                return;
            }
            ui.horizontal_wrapped(|ui| {
                if ui.button("Alle").clicked() {
                    self.editions.iter_mut().for_each(|(_, on)| *on = true);
                }
                if ui.button("Keine").clicked() {
                    self.editions.iter_mut().for_each(|(_, on)| *on = false);
                }
                let n = self.editions.iter().filter(|(_, on)| *on).count();
                ui.label(format!(
                    "{n} von {} ausgewählt – nicht ausgewählte Editionen werden entfernt",
                    self.editions.len()
                ));
            });
            egui::Grid::new("editions")
                .num_columns(3)
                .striped(true)
                .spacing([16.0, 8.0])
                .show(ui, |ui| {
                    for (e, on) in &mut self.editions {
                        ui.checkbox(on, format!("Index {}", e.index));
                        ui.label(&e.name);
                        ui.label(egui::RichText::new(&e.size).weak());
                        ui.end_row();
                    }
                });
            if self.image_file.eq_ignore_ascii_case("install.esd") {
                ui.label("install.esd wird beim Start automatisch in install.wim umgewandelt.");
            }
        });
    }

    fn section_updates(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        card(ui, |ui| {
            section_title(ui, self.semibold, "3. Updates (.msu / .cab)");
            self.catalog_box(ui, ctx);
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                if ui.button("Updates hinzufügen …").clicked()
                    && let Some(files) = rfd::FileDialog::new()
                        .add_filter("Windows-Update", &["msu", "cab"])
                        .pick_files()
                {
                    self.add_updates(files);
                }
                if ui
                    .add_enabled(
                        !self.updates.is_empty(),
                        egui::Button::new("Alle entfernen"),
                    )
                    .clicked()
                {
                    self.updates.clear();
                }
                ui.label(egui::RichText::new("oder Dateien ins Fenster ziehen").weak());
            });
            let mut action: Option<(usize, i32)> = None;
            egui::Grid::new("updates")
                .num_columns(4)
                .striped(true)
                .spacing([14.0, 8.0])
                .show(ui, |ui| {
                    let n = self.updates.len();
                    for (i, p) in self.updates.iter().enumerate() {
                        ui.label(format!("{}.", i + 1));
                        let name = p
                            .file_name()
                            .map(|s| s.to_string_lossy().to_string())
                            .unwrap_or_default();
                        ui.label(name).on_hover_text(p.display().to_string());
                        let size = std::fs::metadata(p)
                            .map(|m| human(m.len()))
                            .unwrap_or_else(|_| "fehlt".into());
                        ui.label(egui::RichText::new(size).weak());
                        ui.horizontal(|ui| {
                            if ui
                                .add_enabled(
                                    i > 0,
                                    egui::Button::new("▲").min_size(egui::vec2(30.0, 26.0)),
                                )
                                .clicked()
                            {
                                action = Some((i, -1));
                            }
                            if ui
                                .add_enabled(
                                    i + 1 < n,
                                    egui::Button::new("▼").min_size(egui::vec2(30.0, 26.0)),
                                )
                                .clicked()
                            {
                                action = Some((i, 1));
                            }
                            if ui
                                .add(egui::Button::new("✖").min_size(egui::vec2(30.0, 26.0)))
                                .on_hover_text("Entfernen")
                                .clicked()
                            {
                                action = Some((i, 0));
                            }
                        });
                        ui.end_row();
                    }
                });
            match action {
                Some((i, 0)) => {
                    self.updates.remove(i);
                }
                Some((i, d)) => self.updates.swap(i, (i as i32 + d) as usize),
                None => {}
            }
            hint(
                ui,
                "Reihenfolge = Installationsreihenfolge: Servicing Stack (SSU) vor dem kumulativen Update; \
                 bei Checkpoint-Updates zuerst das Checkpoint-Update. .NET-Updates (Dateiname mit „-ndp“) \
                 werden automatisch erst nach Bereinigung und .NET-3.5-Aktivierung eingespielt.",
            );
        });
    }

    /// Update-Suche im Microsoft Update Catalog.
    fn catalog_box(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal_wrapped(|ui| {
            let reason = if !self.analyzed {
                Some("Zuerst die ISO einlesen – die Suche richtet sich nach deren Windows-Build")
            } else if self.image_info.is_none() {
                Some("Windows-Build der ISO unbekannt (siehe Protokoll)")
            } else {
                None
            };
            let resp = ui.add_enabled(
                reason.is_none(),
                egui::Button::new("🔎 Updates im Microsoft Update Catalog suchen"),
            );
            match (reason, &self.image_info) {
                (Some(r), _) => {
                    resp.on_disabled_hover_text(r);
                }
                (None, Some(info)) => {
                    let info = info.display();
                    if resp
                        .on_hover_text(format!(
                            "Sucht das neueste kumulative Update und .NET-Update für Build {info}"
                        ))
                        .clicked()
                    {
                        self.start_search(ctx);
                    }
                }
                _ => {}
            }
            if let Some(info) = &self.image_info {
                ui.label(
                    egui::RichText::new(format!("ISO-Stand: Build {}", info.display())).weak(),
                );
            }
        });
        if self.searched && self.offers.is_empty() {
            ui.label("Keine passenden Updates gefunden.");
        }
        if self.offers.is_empty() {
            return;
        }
        let p = pal(ui);
        egui::Grid::new("offers")
            .num_columns(4)
            .striped(true)
            .spacing([14.0, 8.0])
            .show(ui, |ui| {
                for (o, on) in &mut self.offers {
                    let kind = match o.kind {
                        Kind::Cumulative => "Kumulatives Update",
                        Kind::DotNet => ".NET-Update",
                    };
                    ui.checkbox(on, format!("{kind} {}", o.kb))
                        .on_hover_text(&o.title);
                    ui.label(egui::RichText::new(&o.date).weak());
                    ui.label(egui::RichText::new(human(o.size)).weak());
                    let (text, color) = match (o.newer, o.build) {
                        (Some(true), Some((b, r))) => {
                            (format!("neuer als die ISO ({b}.{r})"), p.ok)
                        }
                        (Some(false), Some((b, r))) => {
                            (format!("in der ISO schon enthalten ({b}.{r})"), p.weak)
                        }
                        _ => ("Stand nicht vergleichbar".to_string(), p.weak),
                    };
                    ui.colored_label(color, text);
                    ui.end_row();
                }
            });
        ui.horizontal_wrapped(|ui| {
            let any = self.offers.iter().any(|(_, on)| *on);
            let resp = ui.add_enabled(any, egui::Button::new("⬇ Ausgewählte herunterladen und hinzufügen"));
            if any {
                if resp.on_hover_text("Lädt die Dateien in <Arbeitsordner>\\downloads (mit aria2, Prüfsumme wird kontrolliert) und setzt sie in der richtigen Reihenfolge in die Liste").clicked() {
                    self.start_download(ctx);
                }
            } else {
                resp.on_disabled_hover_text("Kein Update ausgewählt");
            }
            hint(ui, "Kumulative Updates bringen nötige Checkpoint-Updates automatisch mit.");
        });
    }

    fn section_options(&mut self, ui: &mut egui::Ui) {
        card(ui, |ui| {
            section_title(ui, self.semibold, "4. Optionen");
            ui.checkbox(
                &mut self.netfx3,
                ".NET Framework 3.5 aktivieren (Quelle: sources\\sxs der ISO)",
            );
            ui.checkbox(&mut self.cleanup, "Komponentenbereinigung mit /ResetBase (kleiner, Updates danach nicht deinstallierbar)");
            ui.checkbox(
                &mut self.efi_noprompt,
                "UEFI-Start ohne „Press any key to boot from CD or DVD“ (efisys_noprompt.bin)",
            );
            ui.horizontal(|ui| {
                ui.label("Datenträgerbezeichnung:");
                ui.add(
                    egui::TextEdit::singleline(&mut self.label)
                        .desired_width(320.0)
                        .char_limit(32),
                );
            });
        });
    }

    fn section_actions(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal_wrapped(|ui| {
            if self.busy() {
                let cancelling = self.cancel.load(Ordering::Relaxed);
                let text = if cancelling { "Wird abgebrochen …" } else { "Abbrechen" };
                if ui.add_enabled(!cancelling, egui::Button::new(text)).clicked() {
                    self.cancel.store(true, Ordering::Relaxed);
                }
                if self.close_after_job {
                    ui.colored_label(
                        pal(ui).warn,
                        "Das Fenster schließt sich, sobald der laufende Schritt sauber beendet ist. \
                         Erneutes Schließen beendet sofort – ein eingebundenes Image muss dann mit \
                         „dism /Cleanup-Mountpoints“ bereinigt werden.",
                    );
                } else {
                    ui.label("Abbruch greift zwischen zwei Schritten; eine laufende DISM-Aktion wird zu Ende geführt.");
                }
            } else {
                let blockers = self.build_blockers();
                let button = egui::Button::new(egui::RichText::new("▶  ISO aktualisieren").strong().size(16.0)).min_size([240.0, 38.0].into());
                let resp = ui.add_enabled(blockers.is_empty(), button);
                if blockers.is_empty() {
                    if resp.clicked() {
                        self.start(ctx, false);
                    }
                } else {
                    // Grund sowohl beim Überfahren als auch dauerhaft neben dem Knopf anzeigen
                    let text = format!("Noch nicht möglich:\n• {}", blockers.join("\n• "));
                    resp.on_disabled_hover_text(&text);
                    ui.vertical(|ui| {
                        ui.label(egui::RichText::new("Noch nicht möglich:").strong());
                        for b in &blockers {
                            ui.label(format!("• {b}"));
                        }
                    });
                }
            }
        });
    }

    fn log_panel(&mut self, ui: &mut egui::Ui) {
        let p = pal(ui);
        ui.add_space(6.0);
        if self.busy() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(&self.step);
            });
            let bar = match self.progress {
                Some(p) => egui::ProgressBar::new(p).show_percentage(),
                None => egui::ProgressBar::new(0.0).animate(true),
            };
            ui.add(bar);
            ui.add_space(6.0);
        } else if let Some(r) = &self.result {
            match r {
                Ok(msg) => ui.colored_label(p.ok, format!("✔ {msg}")),
                Err(e) => ui.colored_label(p.err, format!("✖ {e}")),
            };
        }
        ui.horizontal_wrapped(|ui| {
            ui.label(egui::RichText::new("Protokoll").strong());
            if ui.button("Kopieren").clicked() {
                ui.ctx().copy_text(self.log.join("\n"));
            }
            if !self.work_dir.trim().is_empty() {
                hint(ui, "(auch in protokoll.log und dism.log im Arbeitsordner)");
            }
        });
        egui::Frame::new()
            .fill(ui.visuals().extreme_bg_color)
            .stroke(Stroke::new(1.0, p.card_stroke))
            .corner_radius(6.0)
            .inner_margin(8.0)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let out = egui::ScrollArea::vertical()
                    .stick_to_bottom(true)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for l in &self.log {
                            ui.label(egui::RichText::new(l).monospace());
                        }
                    });
                scroll_fade(ui, &out, ui.visuals().extreme_bg_color, 24.0);
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app_with(events: Vec<Event>) -> App {
        let (tx, rx) = std::sync::mpsc::channel();
        for e in events {
            tx.send(e).unwrap();
        }
        drop(tx); // Thread beendet
        App {
            rx: Some(rx),
            phase: Phase::Analyzing,
            ..Default::default()
        }
    }

    #[test]
    fn normal_end_keeps_success() {
        let mut app = app_with(vec![
            Event::Log("x".into()),
            Event::Finished(Ok("fertig".into())),
        ]);
        app.poll();
        assert_eq!(app.result, Some(Ok("fertig".into())));
        assert!(app.rx.is_none());
        assert!(matches!(app.phase, Phase::Idle));
    }

    #[test]
    fn crash_without_finished_is_reported() {
        let mut app = app_with(vec![Event::Log("x".into())]);
        app.poll();
        assert!(matches!(app.result, Some(Err(_))));
        assert!(matches!(app.phase, Phase::Idle));
    }

    fn offer(id: &str, kind: Kind) -> Offer {
        Offer {
            kind,
            id: id.into(),
            title: format!("Update {id}"),
            kb: format!("KB{id}"),
            date: "2026-12-08".into(),
            size: 1,
            build: None,
            newer: Some(true),
        }
    }

    #[test]
    fn download_unticks_only_finished_offer() {
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(Event::Downloaded {
            offer_id: "lcu".into(),
            files: vec![PathBuf::from("a.msu"), PathBuf::from("b.msu")],
        })
        .unwrap();
        tx.send(Event::Finished(Err("Abbruch".into()))).unwrap();
        let mut app = App {
            rx: Some(rx),
            phase: Phase::Downloading,
            offers: vec![
                (offer("lcu", Kind::Cumulative), true),
                (offer("net", Kind::DotNet), true),
            ],
            ..Default::default()
        };
        app.poll();
        assert_eq!(
            app.updates,
            vec![PathBuf::from("a.msu"), PathBuf::from("b.msu")]
        );
        assert!(!app.offers[0].1, "fertiges Angebot abgehakt");
        assert!(app.offers[1].1, "nicht geladenes Angebot bleibt ausgewählt");
    }

    #[test]
    fn build_keeps_analysis_until_work_dir_changes() {
        // Vorprüfung scheitert: kein WorkDirChanged → eingelesen bleibt gültig
        let mut app = app_with(vec![Event::Finished(
            Err("Update-Dateiname doppelt".into()),
        )]);
        app.analyzed = true;
        app.poll();
        assert!(app.analyzed);
        // Lauf hat begonnen: danach muss neu eingelesen werden
        let mut app = app_with(vec![
            Event::WorkDirChanged,
            Event::Finished(Err("DISM-Fehler".into())),
        ]);
        app.analyzed = true;
        app.poll();
        assert!(!app.analyzed);
    }

    #[test]
    fn source_change_updates_suggested_output_and_clears_result() {
        let mut app = App {
            result: Some(Ok("eingelesen".into())),
            ..Default::default()
        };
        app.set_source(PathBuf::from("/isos/A.iso"));
        assert!(app.output_iso.ends_with("A_aktualisiert.iso"));
        assert!(app.result.is_none());
        app.set_source(PathBuf::from("/isos/B.iso"));
        assert!(
            app.output_iso.ends_with("B_aktualisiert.iso"),
            "Vorschlag folgt der Quelle"
        );
        // Von Hand eingetragenes Ziel bleibt stehen
        app.output_iso = "/ziel/eigen.iso".into();
        app.set_source(PathBuf::from("/isos/C.iso"));
        assert_eq!(app.output_iso, "/ziel/eigen.iso");
    }

    #[test]
    fn duplicate_update_names_block_build() {
        let app = App {
            updates: vec![
                PathBuf::from("/a/windows11.0-kb1-x64.msu"),
                PathBuf::from("/b/Windows11.0-KB1-x64.msu"),
            ],
            ..Default::default()
        };
        assert!(app.build_blockers().iter().any(|b| b.contains("doppelt")));
    }

    #[test]
    fn running_job_keeps_receiver() {
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(Event::Log("läuft".into())).unwrap();
        let mut app = App {
            rx: Some(rx),
            phase: Phase::Analyzing,
            ..Default::default()
        };
        app.poll();
        assert!(app.rx.is_some());
        assert!(app.result.is_none());
        drop(tx);
    }
}
