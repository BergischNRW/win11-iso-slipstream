//! Oberfläche (egui/eframe).

use crate::catalog::{Kind, Offer};
use crate::dism::{Edition, ImageInfo};
use crate::job::{self, AnalyzeConfig, BuildConfig, DownloadConfig, Event, SearchConfig};
use crate::paths;
use crate::store;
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

/// Startet die Oberfläche. `startup_log`: Meldungen der Startvorbereitung (siehe `paths::startup`).
pub fn run(update_check: bool, startup_log: Vec<String>) -> anyhow::Result<()> {
    update::spawn_cleanup();
    let mut log = startup_log;
    // Richtlinie DisableSelfUpdate: GitHub gar nicht erst abfragen
    let policy = update_check && paths::self_update_disabled();
    if policy {
        log.push("Programm-Updates werden zentral verwaltet (Richtlinie DisableSelfUpdate)".into());
    }
    let work_dir = paths::default_work_dir()
        .map(|d| d.display().to_string())
        .unwrap_or_default();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(format!("{TITLE} {}", update::CURRENT))
            .with_icon(
                eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon-256.png"))
                    .unwrap_or_default(),
            )
            .with_inner_size([960.0, 820.0])
            .with_min_inner_size([760.0, 560.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };
    eframe::run_native(
        TITLE,
        options,
        Box::new(|cc| {
            let fonts = install_fonts(&cc.egui_ctx);
            apply_style(&cc.egui_ctx);
            Ok(Box::new(App {
                fonts,
                update_rx: (update_check && !policy && cfg!(windows)).then(update::spawn_check),
                log,
                work_dir,
                ..Default::default()
            }))
        }),
    )
    .map_err(|e| anyhow::anyhow!("Oberfläche konnte nicht gestartet werden: {e}"))
}

/// Fehler vor dem Start der Oberfläche sichtbar melden (die GUI-exe hat keine Konsole).
pub fn show_error(text: &str) {
    rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Error)
        .set_title(TITLE)
        .set_description(text)
        .set_buttons(rfd::MessageButtons::Ok)
        .show();
}

const SEMIBOLD: &str = "Semibold";
const ICONS: &str = "Icons";
/// Abstand zwischen den Karten (wie in den Windows-11-Einstellungen eng gestapelt)
const SECTION_GAP: f32 = 8.0;
const CARD_MARGIN: egui::Margin = egui::Margin {
    left: 14,
    right: 14,
    top: 12,
    bottom: 12,
};
const PAGE_MARGIN: i8 = 20;
/// Einzug des Karteninhalts: Symbolspalte (22 px) plus Abstand – bündig mit dem Titel
const INDENT: i8 = 34;

/// Symbole aus „Segoe Fluent Icons“ (Windows 11) bzw. „Segoe MDL2 Assets“ (Windows 10).
mod glyph {
    pub const DOCUMENT: char = '\u{E8A5}';
    pub const FOLDER: char = '\u{E8B7}';
    pub const LIBRARY: char = '\u{E8F1}';
    pub const PACKAGE: char = '\u{E7B8}';
    pub const ADD: char = '\u{E710}';
    pub const SEARCH: char = '\u{E721}';
    pub const DOWNLOAD: char = '\u{E896}';
    pub const CLOSE: char = '\u{E711}';
    pub const UP: char = '\u{E74A}';
    pub const DOWN: char = '\u{E74B}';
    pub const CHEVRON_DOWN: char = '\u{E70D}';
    pub const CHEVRON_UP: char = '\u{E70E}';
    pub const COPY: char = '\u{E8C8}';
    pub const LIST: char = '\u{EA37}';
    pub const BROOM: char = '\u{EA99}';
    pub const POWER: char = '\u{E7E8}';
    pub const CODE: char = '\u{E943}';
    /// „UpdateRestore“ – Setup und Wiederherstellung (WinRE, boot.wim)
    pub const UPDATE_RESTORE: char = '\u{E777}';
    /// „Shield“ – Secure Boot / UEFI-Zertifikat
    pub const SHIELD: char = '\u{EA18}';
    pub const CHECK: char = '\u{E73E}';
    pub const ERROR: char = '\u{E783}';
}

/// Themenabhängige Farben nach Windows 11 (Fluent). Akzent aus den Systemeinstellungen.
#[derive(Clone, Copy)]
struct Palette {
    page: Color32,
    card: Color32,
    card_stroke: Color32,
    stripe: Color32,
    field: Color32,
    control: Color32,
    control_hover: Color32,
    control_stroke: Color32,
    text: Color32,
    weak: Color32,
    ok: Color32,
    warn: Color32,
    err: Color32,
    /// Füllung für Hauptknopf und Schalter
    accent: Color32,
    /// Text auf `accent`
    on_accent: Color32,
    /// Akzent als Textfarbe (Links, Hinweise)
    accent_text: Color32,
    /// Kumulatives Update samt Checkpoint (Markierung und Gruppenlinie)
    teal: Color32,
    /// .NET-Update (Erkennungsfarbe von .NET)
    violet: Color32,
    /// Dynamic Updates für Setup und WinRE („Safe OS“, „Setup“)
    orange: Color32,
}

/// Akzentpalette des Systems, einmal beim Start gelesen.
static ACCENT: std::sync::OnceLock<Option<[[u8; 4]; 8]>> = std::sync::OnceLock::new();

impl Palette {
    fn of(dark: bool) -> Self {
        let g = Color32::from_gray;
        let c = Color32::from_rgb;
        let sys = ACCENT
            .get_or_init(system::accent_palette)
            .map(|p| p.map(|[r, g, b, _]| c(r, g, b)));
        if dark {
            // Windows nutzt im Dunkelmodus die helle Abstufung „Light2“ (Text darauf schwarz)
            let accent = sys.map_or(c(96, 205, 255), |p| p[1]);
            Palette {
                page: g(32),
                card: g(43),
                card_stroke: g(24),
                stripe: g(50),
                field: g(38),
                control: g(55),
                control_hover: g(62),
                control_stroke: g(68),
                text: g(255),
                weak: g(197),
                ok: c(108, 203, 95),
                warn: c(252, 225, 0),
                err: c(255, 153, 164),
                accent,
                on_accent: g(0),
                accent_text: sys.map_or(c(153, 235, 255), |p| p[0]),
                teal: c(94, 216, 200),
                violet: c(199, 174, 255),
                // Kontrast 7,6:1 auf der Karte (43), 5,6:1 auf der eigenen 14-%-Tönung
                orange: c(255, 170, 110),
            }
        } else {
            // Im hellen Modus „Dark1“ (Text darauf weiß)
            let accent = sys.map_or(c(0, 95, 184), |p| p[4]);
            Palette {
                page: g(243),
                card: g(251),
                card_stroke: g(229),
                stripe: g(245),
                field: g(255),
                control: g(254),
                control_hover: g(246),
                control_stroke: g(214),
                text: g(26),
                weak: g(96),
                ok: c(15, 123, 15),
                warn: c(157, 93, 0),
                err: c(196, 43, 28),
                accent,
                on_accent: g(255),
                accent_text: sys.map_or(c(0, 62, 146), |p| p[5]),
                teal: c(0, 112, 102),
                violet: c(107, 63, 181),
                // Kontrast 6,0:1 auf der Karte (251), 4,8:1 auf der eigenen 14-%-Tönung
                orange: c(168, 64, 0),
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

/// Geladene Windows-Schriften.
#[derive(Clone, Copy, Default)]
struct Fonts {
    semibold: bool,
    icons: bool,
}

/// Lädt Windows-Systemschriften zur Laufzeit (nichts eingebettet).
fn install_fonts(ctx: &egui::Context) -> Fonts {
    let mut fonts = FontDefinitions::default();
    let mut found = Fonts::default();
    let add = |fonts: &mut FontDefinitions, name: &str, bytes: Vec<u8>, family: FontFamily| {
        fonts
            .font_data
            .insert(name.into(), Arc::new(FontData::from_owned(bytes)));
        fonts
            .families
            .entry(family)
            .or_default()
            .insert(0, name.into());
    };
    if let Some(bytes) = win_font(&["SegUIVar.ttf", "segoeui.ttf"]) {
        add(&mut fonts, "win-ui", bytes, FontFamily::Proportional);
    }
    let proportional = fonts
        .families
        .get(&FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();
    if let Some(bytes) = win_font(&["seguisb.ttf", "segoeuib.ttf"]) {
        add(
            &mut fonts,
            "win-ui-semibold",
            bytes,
            FontFamily::Name(SEMIBOLD.into()),
        );
        found.semibold = true;
    }
    if let Some(bytes) = win_font(&["SegoeIcons.ttf", "segmdl2.ttf"]) {
        add(
            &mut fonts,
            "win-icons",
            bytes,
            FontFamily::Name(ICONS.into()),
        );
        found.icons = true;
    }
    // Familien immer anlegen (egui bricht bei unbekannten Familien ab); Rest = normale Schrift
    for family in [SEMIBOLD, ICONS] {
        fonts
            .families
            .entry(FontFamily::Name(family.into()))
            .or_default()
            .extend(proportional.iter().cloned());
    }
    if let Some(bytes) = win_font(&["CascadiaMono.ttf", "consola.ttf"]) {
        add(&mut fonts, "win-mono", bytes, FontFamily::Monospace);
    }
    ctx.set_fonts(fonts);
    found
}

fn apply_style(ctx: &egui::Context) {
    ctx.set_theme(egui::ThemePreference::System);
    for theme in [Theme::Light, Theme::Dark] {
        ctx.style_mut_of(theme, |s| {
            let dark = theme == Theme::Dark;
            let p = Palette::of(dark);
            let font = |size| FontId::new(size, FontFamily::Proportional);
            s.text_styles.insert(TextStyle::Small, font(12.0));
            s.text_styles.insert(TextStyle::Body, font(14.0));
            s.text_styles.insert(TextStyle::Button, font(14.0));
            s.text_styles.insert(
                TextStyle::Heading,
                FontId::new(20.0, FontFamily::Name(SEMIBOLD.into())),
            );
            s.text_styles.insert(
                TextStyle::Monospace,
                FontId::new(12.5, FontFamily::Monospace),
            );
            s.spacing.item_spacing = egui::vec2(8.0, 6.0);
            s.spacing.button_padding = egui::vec2(11.0, 3.0);
            s.spacing.interact_size = egui::vec2(36.0, 28.0);
            s.spacing.icon_width = 16.0;
            s.spacing.icon_width_inner = 9.0;
            s.spacing.icon_spacing = 8.0;
            s.spacing.indent = 22.0;
            let v = &mut s.visuals;
            v.panel_fill = p.page;
            v.window_fill = p.card;
            v.faint_bg_color = p.stripe;
            v.extreme_bg_color = p.field;
            v.weak_text_color = Some(p.weak);
            v.warn_fg_color = p.warn;
            v.error_fg_color = p.err;
            v.hyperlink_color = p.accent_text;
            v.selection.bg_fill = p.accent.gamma_multiply(0.45);
            v.selection.stroke = Stroke::new(1.5, p.accent);
            v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, p.text);
            v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, p.card_stroke);
            v.widgets.inactive.fg_stroke = Stroke::new(1.0, p.text);
            v.widgets.inactive.bg_stroke = Stroke::new(1.0, p.control_stroke);
            v.widgets.inactive.weak_bg_fill = p.control;
            v.widgets.inactive.bg_fill = p.control;
            v.widgets.hovered.weak_bg_fill = p.control_hover;
            v.widgets.hovered.bg_fill = p.control_hover;
            v.widgets.hovered.bg_stroke = Stroke::new(1.0, p.control_stroke);
            v.widgets.hovered.fg_stroke = Stroke::new(1.0, p.text);
            v.widgets.active.weak_bg_fill = p.stripe;
            v.widgets.active.bg_fill = p.stripe;
            v.widgets.active.fg_stroke = Stroke::new(1.0, p.weak);
            v.widgets.active.bg_stroke = Stroke::new(1.0, p.control_stroke);
            // Windows 11: Bedienelemente 4 px, Karten 8 px
            let r = egui::CornerRadius::same(4);
            v.widgets.noninteractive.corner_radius = r;
            v.widgets.inactive.corner_radius = r;
            v.widgets.hovered.corner_radius = r;
            v.widgets.active.corner_radius = r;
            v.widgets.open.corner_radius = r;
            v.window_corner_radius = egui::CornerRadius::same(8);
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

/// Inhalt unter einer Kartenkopfzeile, bündig mit deren Titel (rechts vom Symbol).
fn indented<R>(ui: &mut egui::Ui, fonts: Fonts, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let left = if fonts.icons { INDENT } else { 0 };
    egui::Frame::new()
        .inner_margin(egui::Margin {
            left,
            right: 0,
            top: 6,
            bottom: 0,
        })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

/// Text in der Semibold-Schrift (oder fett, falls sie fehlt).
fn semibold(fonts: Fonts, text: impl Into<String>, size: f32) -> egui::RichText {
    let t = egui::RichText::new(text).size(size);
    if fonts.semibold {
        t.family(FontFamily::Name(SEMIBOLD.into()))
    } else {
        t.strong()
    }
}

/// Symbol als Text; ohne Symbolschrift leer.
fn icon_text(fonts: Fonts, g: char, size: f32) -> egui::RichText {
    if fonts.icons {
        egui::RichText::new(g.to_string())
            .family(FontFamily::Name(ICONS.into()))
            .size(size)
    } else {
        egui::RichText::new("")
    }
}

/// Knopftext aus Symbol, Text und optional einem Symbol dahinter (ohne Symbolschrift nur Text).
fn icon_job(fonts: Fonts, g: char, text: &str, after: Option<char>) -> egui::text::LayoutJob {
    // Farbe als Platzhalter: der Knopf setzt seine Textfarbe (sonst grau wie deaktiviert)
    let format = |family: FontFamily, size: f32| egui::TextFormat {
        font_id: FontId::new(size, family),
        valign: egui::Align::Center,
        color: Color32::PLACEHOLDER,
        ..Default::default()
    };
    let icons = FontFamily::Name(ICONS.into());
    let mut job = egui::text::LayoutJob::default();
    if fonts.icons {
        job.append(&g.to_string(), 0.0, format(icons.clone(), 13.0));
    }
    let gap = if fonts.icons { 8.0 } else { 0.0 };
    job.append(text, gap, format(FontFamily::Proportional, 14.0));
    if let Some(a) = after
        && fonts.icons
    {
        job.append(&a.to_string(), 8.0, format(icons, 11.0));
    }
    job
}

/// Knopf mit Symbol vor dem Text.
fn icon_button(fonts: Fonts, g: char, text: &str) -> egui::Button<'static> {
    egui::Button::new(icon_job(fonts, g, text, None))
}

/// Kleiner rahmenloser Symbolknopf in gedämpfter Farbe (Listenzeilen).
fn glyph_button(ui: &mut egui::Ui, fonts: Fonts, g: char, fallback: &str, tip: &str) -> bool {
    let c = pal(ui).weak;
    let text = if fonts.icons {
        icon_text(fonts, g, 11.0).color(c)
    } else {
        egui::RichText::new(fallback).color(c)
    };
    ui.add(
        egui::Button::new(text)
            .frame(false)
            .min_size(egui::vec2(24.0, 22.0)),
    )
    .on_hover_text(tip)
    .clicked()
}

/// Rahmenloser Textknopf in Akzentfarbe (wie ein Link).
fn link_button(ui: &mut egui::Ui, text: &str) -> bool {
    let c = pal(ui).accent_text;
    ui.add(egui::Button::new(egui::RichText::new(text).color(c)).frame(false))
        .clicked()
}

/// Hauptknopf in Akzentfarbe (einer pro Ansicht).
fn primary_button(ui: &egui::Ui, text: &str) -> egui::Button<'static> {
    let p = pal(ui);
    egui::Button::new(egui::RichText::new(text).color(p.on_accent))
        .fill(p.accent)
        .stroke(Stroke::NONE)
        .min_size(egui::vec2(150.0, 30.0))
}

/// Kopfzeile einer Karte wie in den Windows-Einstellungen: Symbol, Titel, graue Zeile darunter,
/// rechts Bedienelemente. `right` wird zuerst (von rechts) gesetzt, der Text kürzt sich.
/// `tip` erscheint beim Überfahren der grauen Zeile (sonst die Zeile selbst). Rückgabe: Fläche.
fn card_header(
    ui: &mut egui::Ui,
    fonts: Fonts,
    g: char,
    title: &str,
    subtitle: &str,
    tip: Option<&str>,
    right: impl FnOnce(&mut egui::Ui),
) -> egui::Rect {
    let p = pal(ui);
    let top = ui.cursor().min;
    row(ui, 36.0, |ui| {
        right(ui);
        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
            if fonts.icons {
                ui.add_sized(
                    [22.0, 36.0],
                    egui::Label::new(icon_text(fonts, g, 20.0).color(p.text)),
                );
                ui.add_space(f32::from(INDENT) - 22.0 - ui.spacing().item_spacing.x);
            }
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                ui.add(egui::Label::new(semibold(fonts, title, 14.0)).truncate());
                if !subtitle.is_empty() {
                    ui.add(
                        egui::Label::new(egui::RichText::new(subtitle).small().color(p.weak))
                            .truncate(),
                    )
                    .on_hover_text(tip.unwrap_or(subtitle));
                }
            });
        });
    });
    egui::Rect::from_min_max(top, egui::pos2(ui.max_rect().right(), top.y + 36.0))
}

/// Zeile fester Höhe, von rechts nach links gefüllt (rechte Bedienelemente zuerst, der Rest
/// links bekommt die übrige Breite). `with_layout` allein würde die ganze Resthöhe belegen.
fn row<R>(ui: &mut egui::Ui, height: f32, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    ui.allocate_ui_with_layout(
        egui::vec2(ui.available_width(), height),
        egui::Layout::right_to_left(egui::Align::Center),
        |ui| {
            ui.set_min_height(height);
            add(ui)
        },
    )
    .inner
}

/// Ein/Aus-Schalter wie in den Windows-Einstellungen.
fn toggle(ui: &mut egui::Ui, on: &mut bool) -> egui::Response {
    let size = egui::vec2(40.0, 20.0);
    let (rect, mut resp) = ui.allocate_exact_size(size, egui::Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Switch, ui.is_enabled(), *on, ""));
    if ui.is_rect_visible(rect) {
        let p = pal(ui);
        let t = ui.ctx().animate_bool_responsive(resp.id, *on);
        let r = rect.height() / 2.0;
        let painter = ui.painter();
        let (fill, stroke, knob) = if *on {
            (p.accent, p.accent, p.on_accent)
        } else {
            (Color32::TRANSPARENT, p.weak, p.weak)
        };
        let enabled = ui.is_enabled();
        let fade = |c: Color32| if enabled { c } else { c.gamma_multiply(0.4) };
        painter.rect(
            rect,
            r,
            fade(fill),
            Stroke::new(1.0, fade(stroke)),
            egui::StrokeKind::Inside,
        );
        let knob_r = if resp.hovered() { r * 0.62 } else { r * 0.5 };
        let x = egui::lerp((rect.left() + r)..=(rect.right() - r), t);
        painter.circle_filled(egui::pos2(x, rect.center().y), knob_r, fade(knob));
    }
    resp
}

/// Einstellung als eigene Zeile: Symbol, Titel, Beschreibung, Schalter rechts. `tip` erscheint
/// beim Überfahren der Beschreibung (sonst die Beschreibung selbst).
fn option_card(
    ui: &mut egui::Ui,
    fonts: Fonts,
    g: char,
    title: &str,
    subtitle: &str,
    tip: Option<&str>,
    on: &mut bool,
) {
    card(ui, |ui| {
        card_header(ui, fonts, g, title, subtitle, tip, |ui| {
            toggle(ui, on);
        });
    });
}

/// Dünner Fortschrittsbalken (4 px); ohne Wert läuft ein Abschnitt hin und her.
fn thin_progress(ui: &mut egui::Ui, value: Option<f32>) {
    let p = pal(ui);
    let (rect, _) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 4.0), egui::Sense::hover());
    let painter = ui.painter().with_clip_rect(rect);
    painter.rect_filled(rect, 2.0, p.card_stroke);
    let fill = match value {
        Some(v) => {
            let mut r = rect;
            r.set_width(rect.width() * v.clamp(0.0, 1.0));
            r
        }
        None => {
            let t = ui.input(|i| i.time) as f32;
            let w = rect.width() * 0.3;
            let x = rect.left() - w + ((t * 0.7).fract()) * (rect.width() + w);
            ui.ctx().request_repaint();
            egui::Rect::from_min_size(egui::pos2(x, rect.top()), egui::vec2(w, rect.height()))
        }
    };
    painter.rect_filled(fill, 2.0, p.accent);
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
        label_cell(ui, label);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            clicked = ui
                .add(egui::Button::new(button).min_size(egui::vec2(150.0, 0.0)))
                .clicked();
            changed = ui
                .add(
                    egui::TextEdit::singleline(text)
                        .desired_width(f32::INFINITY)
                        .margin(egui::vec2(8.0, 5.0)),
                )
                .changed();
        });
    });
    (changed, clicked)
}

/// Beschriftung fester Breite vor einem Eingabefeld.
fn label_cell(ui: &mut egui::Ui, label: &str) {
    let h = ui.spacing().interact_size.y;
    ui.allocate_ui_with_layout(
        egui::vec2(110.0, h),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.set_min_size(egui::vec2(110.0, h));
            ui.label(label);
        },
    );
}

/// KB-Nummer aus einem Update-Dateinamen („…-kb5043080-x64…“ → „KB5043080“).
fn kb_label(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_string_lossy().to_lowercase();
    let mut rest = name.as_str();
    while let Some(i) = rest.find("kb") {
        let digits: String = rest[i + 2..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        if digits.len() >= 6 {
            return Some(format!("KB{digits}"));
        }
        rest = &rest[i + 2..];
    }
    None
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
    /// Art der aus dem Katalog geladenen Update-Dateien (Checkpoint / Kumulativ / .NET / Safe OS / Setup)
    update_kinds: std::collections::HashMap<PathBuf, &'static str>,
    /// Zusammengehörige Dateien eines Katalog-Downloads (kumulatives Update samt Checkpoint)
    update_group: std::collections::HashMap<PathBuf, u32>,
    /// Nächste Gruppennummer
    next_group: u32,
    netfx3: bool,
    cleanup: bool,
    efi_noprompt: bool,
    /// WinRE, boot.wim und Setup-Dateien aktualisieren (Dynamic Update)
    media_update: bool,
    /// UEFI-Bootdateien mit „Windows UEFI CA 2023“
    boot_2023: bool,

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
    /// Geladene Windows-Schriften (Semibold, Symbole)
    fonts: Fonts,
    /// Protokoll aufgeklappt
    log_open: bool,
    /// Karte „Arbeitsordner und Ziel“ aufgeklappt
    target_open: bool,
    /// Zuletzt gesetzter Zustand der Titelleiste (dunkel)
    #[cfg_attr(not(windows), allow(dead_code))]
    title_dark: Option<bool>,

    /// Programm-Update: Nachrichten des Prüf- bzw. Lade-Threads
    update_rx: Option<Receiver<update::Msg>>,
    update: UpdateState,
    /// Update-Speicher und seine Größe (neu ermittelt, wenn sich der Ordner ändert oder `None`)
    store_size: Option<(PathBuf, u64)>,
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
            update_kinds: std::collections::HashMap::new(),
            update_group: std::collections::HashMap::new(),
            next_group: 0,
            netfx3: true,
            cleanup: true,
            efi_noprompt: false,
            media_update: false,
            boot_2023: true,
            auto_output: String::new(),
            close_after_job: false,
            phase: Phase::Idle,
            rx: None,
            cancel: Arc::new(AtomicBool::new(false)),
            log: Vec::new(),
            step: String::new(),
            progress: None,
            result: None,
            fonts: Fonts::default(),
            log_open: false,
            target_open: false,
            title_dark: None,
            update_rx: None,
            update: UpdateState::None,
            store_size: None,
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
                Ok(update::Msg::MsiStarted) => {
                    // msiexec wartet, bis dieses Programm beendet ist
                    self.log.push(
                        "Programm-Update: Installation startet nach dem Beenden, danach startet \
                         die neue Version"
                            .into(),
                    );
                    self.update = UpdateState::None;
                    self.close_after_job = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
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
                        let msi = update::Package::current() == update::Package::Msi;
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
                                    egui::Button::new(if msi {
                                        "Herunterladen und installieren"
                                    } else {
                                        "Herunterladen und neu starten"
                                    }),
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
                            if msi {
                                "Die Prüfsumme aus dem Release wird kontrolliert. Das Programm beendet \
                                 sich, installiert das neue MSI-Paket und startet neu."
                            } else {
                                "Die Prüfsumme aus dem Release wird kontrolliert. Das Programm ersetzt \
                                 sich selbst und startet neu."
                            },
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
            // Installiert: zentraler Arbeitsordner. Einzelne exe: neben der ISO – außer dort kann
            // DISM nicht einbinden (OneDrive, Netzfreigabe).
            let next_to_iso = dir.join("ISO-Arbeitsordner");
            self.work_dir = paths::default_work_dir()
                .unwrap_or_else(|| {
                    if system::work_dir_problem(&next_to_iso).is_none() {
                        next_to_iso
                    } else {
                        system::default_work_dir()
                    }
                })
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
                // Die Update-Liste bleibt beim Einlesen stehen und darf nicht aufgeräumt werden
                in_use: self.updates.clone(),
            };
            job::spawn_analyze(cfg, tx, self.cancel.clone(), repaint);
        } else {
            self.phase = Phase::Building;
            let (updates, safe_os, setup_du) = self.routed_updates();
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
                updates,
                netfx3: self.netfx3,
                cleanup: self.cleanup,
                efi_noprompt: self.efi_noprompt,
                media_update: self.media_update,
                boot_2023: self.boot_2023,
                safe_os,
                setup_du,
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
            media_update: self.media_update,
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
                    self.log_open = true;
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
                    // Platz für die Editionen: Pfade sind jetzt festgelegt
                    self.target_open = false;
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
                    if let Some((o, _)) = self.offers.iter().find(|(o, _)| o.id == offer_id) {
                        let kb = o.kb.to_lowercase();
                        let mut group = self.next_group;
                        self.next_group += 1;
                        for f in &files {
                            // Jede Dynamic-Update-Datei bildet eine eigene Gruppe
                            if matches!(o.kind, Kind::SafeOs | Kind::SetupDu)
                                && self.update_group.values().any(|&g| g == group)
                            {
                                group = self.next_group;
                                self.next_group += 1;
                            }
                            self.update_group.insert(f.clone(), group);
                            let name = f
                                .file_name()
                                .map(|n| n.to_string_lossy().to_lowercase())
                                .unwrap_or_default();
                            let kind = match o.kind {
                                Kind::DotNet => ".NET",
                                Kind::SafeOs => KIND_SAFE_OS,
                                Kind::SetupDu => KIND_SETUP,
                                // Ohne KB-Nummer lässt sich Checkpoint und Kumulativ nicht unterscheiden
                                Kind::Cumulative if kb.is_empty() => continue,
                                // Weitere Dateien eines kumulativen Updates sind Checkpoint-Updates
                                Kind::Cumulative if name.contains(&kb) => "Kumulativ",
                                Kind::Cumulative => "Checkpoint",
                            };
                            self.update_kinds.insert(f.clone(), kind);
                        }
                    }
                    self.add_updates(files);
                    for (o, on) in &mut self.offers {
                        if o.id == offer_id {
                            *on = false;
                        }
                    }
                }
                Event::WorkDirChanged => self.analyzed = false,
                Event::Finished(r) => {
                    // Downloads und Aufräumen ändern die Größe des Update-Speichers; vom
                    // Aufräumen gelöschte Dateien verschwinden aus der Update-Liste
                    self.store_size = None;
                    if let Some(dir) = self.store_dir() {
                        self.forget_missing(&dir);
                    }
                    // Bei einem Fehler das Protokoll zeigen – dort steht die Ursache
                    if r.is_err() {
                        self.log_open = true;
                    }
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

    /// Update-Dateien nach Ziel: (install.wim, Safe OS Dynamic Updates, Setup Dynamic Updates).
    /// Maßgeblich ist die Art aus dem Katalog-Download; von Hand hinzugefügte Dateien (auch .cab
    /// ohne Art) gehen wie bisher ins install.wim.
    fn routed_updates(&self) -> (Vec<PathBuf>, Vec<PathBuf>, Vec<PathBuf>) {
        let (mut install, mut safe_os, mut setup) = (Vec::new(), Vec::new(), Vec::new());
        for u in &self.updates {
            match self.update_kinds.get(u).copied() {
                Some(KIND_SAFE_OS) => safe_os.push(u.clone()),
                Some(KIND_SETUP) => setup.push(u.clone()),
                _ => install.push(u.clone()),
            }
        }
        (install, safe_os, setup)
    }

    /// Update-Liste in Gruppen: aufeinanderfolgende Dateien desselben Katalog-Downloads bilden eine
    /// Gruppe (kumulatives Update samt Checkpoint), alle anderen Dateien stehen einzeln.
    fn update_groups(&self) -> Vec<std::ops::Range<usize>> {
        let mut groups: Vec<std::ops::Range<usize>> = Vec::new();
        for (i, p) in self.updates.iter().enumerate() {
            let id = self.update_group.get(p);
            match groups.last_mut() {
                Some(last)
                    if id.is_some() && self.update_group.get(&self.updates[last.start]) == id =>
                {
                    last.end = i + 1;
                }
                _ => groups.push(i..i + 1),
            }
        }
        groups
    }

    /// Gruppe `g` entfernen (0) oder um eine Gruppe nach oben (-1) bzw. unten (1) verschieben.
    fn update_group_action(&mut self, g: usize, action: i32) {
        let groups = self.update_groups();
        let Some(cur) = groups.get(g).cloned() else {
            return;
        };
        match action {
            0 => {
                for p in self.updates.drain(cur) {
                    self.update_kinds.remove(&p);
                    self.update_group.remove(&p);
                }
            }
            -1 if g > 0 => {
                let prev = groups[g - 1].clone();
                self.updates[prev.start..cur.end].rotate_left(prev.len());
            }
            1 if g + 1 < groups.len() => {
                let next = groups[g + 1].clone();
                self.updates[cur.start..next.end].rotate_left(cur.len());
            }
            _ => {}
        }
    }

    /// Arbeitsordner oder Ziel-ISO sind leer oder unbrauchbar (Felder der Karte „Arbeitsordner und Ziel“).
    fn target_problem(&self) -> bool {
        let work = self.work_dir.trim();
        let out = self.output_iso.trim();
        if self.source_iso.trim().is_empty() {
            // Noch nichts gewählt: Vorbelegung folgt mit der Quell-ISO
            return false;
        }
        work.is_empty()
            || system::work_dir_problem(Path::new(work)).is_some()
            || out.is_empty()
            || Path::new(out).exists()
            || Path::new(out)
                .parent()
                .is_some_and(|p| !p.as_os_str().is_empty() && !p.is_dir())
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
                paths::suggested_work_dir().display()
            ));
        }
        b
    }

    /// Alles, was vor „ISO aktualisieren“ noch fehlt (leer = bereit).
    fn build_blockers(&self) -> Vec<String> {
        let mut b = Vec::new();
        if !self.analyzed {
            b.push("ISO noch nicht eingelesen".to_string());
        } else if !self.editions.iter().any(|(_, on)| *on) {
            b.push("keine Edition ausgewählt".to_string());
        }
        let out = self.output_iso.trim();
        if out.is_empty() {
            b.push("keine Ziel-ISO angegeben (Arbeitsordner und Ziel)".to_string());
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
        if !self.media_update {
            let (_, safe_os, setup) = self.routed_updates();
            if !safe_os.is_empty() || !setup.is_empty() {
                b.push(
                    "Safe-OS- bzw. Setup-Update in der Liste, aber „Setup und Wiederherstellung \
                     aktualisieren“ ist aus"
                        .to_string(),
                );
            }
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

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = &ui.ctx().clone();
        self.sync_title_bar(frame, ui.visuals().dark_mode);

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

        let p = pal(ui);
        // Statusleiste ganz unten: Zustand und Fortschritt, Protokoll-Knopf, Hauptknopf
        egui::Panel::bottom("status")
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(p.card)
                    .stroke(Stroke::new(1.0, p.card_stroke))
                    .inner_margin(egui::Margin::symmetric(PAGE_MARGIN, 10)),
            )
            .show(ui, |ui| self.status_bar(ui, ctx));

        // Protokoll darüber, nur aufgeklappt
        if self.log_open {
            egui::Panel::bottom("log")
                .resizable(true)
                .default_size(220.0)
                .min_size(120.0)
                .frame(
                    egui::Frame::new()
                        .fill(p.page)
                        .inner_margin(egui::Margin::symmetric(PAGE_MARGIN, 10)),
                )
                .show(ui, |ui| self.log_panel(ui));
        }

        egui::CentralPanel::default()
            .frame(
                egui::Frame::central_panel(ui.style())
                    .inner_margin(egui::Margin::symmetric(PAGE_MARGIN, 16)),
            )
            .show(ui, |ui| {
                let out = egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.heading("ISO aktualisieren");
                        ui.label(
                            egui::RichText::new(
                                "Updates und .NET 3.5 in eine Windows-11-ISO integrieren",
                            )
                            .color(p.weak),
                        );
                        ui.spacing_mut().item_spacing.y = 6.0;
                        if !cfg!(windows) {
                            ui.colored_label(
                                p.warn,
                                "Hinweis: DISM gibt es nur unter Windows – Einlesen und Aktualisieren funktionieren nur dort.",
                            );
                        }
                        ui.add_space(10.0);
                        self.update_banner(ui);
                        let busy = self.busy() || self.updating();
                        ui.add_enabled_ui(!busy, |ui| {
                            ui.spacing_mut().item_spacing.y = SECTION_GAP;
                            if self.section_source(ui) {
                                self.start(ctx, true);
                            }
                            self.section_target(ui);
                            self.section_editions(ui);
                            self.section_updates(ui, ctx);
                            self.section_options(ui);
                        });
                        ui.add_space(8.0);
                    });
                scroll_fade(ui, &out, ui.visuals().panel_fill, 40.0);
            });
    }
}

impl App {
    /// Titelleiste an hell/dunkel der Oberfläche angleichen (auch bei Wechsel zur Laufzeit).
    #[cfg(windows)]
    fn sync_title_bar(&mut self, frame: &eframe::Frame, dark: bool) {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        if self.title_dark == Some(dark) {
            return;
        }
        if let Ok(h) = frame.window_handle()
            && let RawWindowHandle::Win32(w) = h.as_raw()
        {
            system::set_dark_title_bar(w.hwnd.get(), dark);
            // Nur einmal pro Wechsel versuchen, auch wenn Windows das Attribut nicht kennt
            self.title_dark = Some(dark);
        }
    }

    #[cfg(not(windows))]
    fn sync_title_bar(&mut self, _frame: &eframe::Frame, _dark: bool) {}

    /// Quell-ISO als eine Zeile: Pfad · Größe · Build, rechts „Durchsuchen“.
    /// Rückgabe: „Neu einlesen“ geklickt.
    fn section_source(&mut self, ui: &mut egui::Ui) -> bool {
        let fonts = self.fonts;
        let mut reread = false;
        let can_reread = self.analyzed && self.analyze_blockers().is_empty();
        let src = self.source_iso.trim().to_string();
        let subtitle = if src.is_empty() {
            "Keine ISO gewählt – Durchsuchen oder Datei ins Fenster ziehen".to_string()
        } else {
            let mut parts = vec![src.clone()];
            match std::fs::metadata(&src) {
                Ok(m) => parts.push(human(m.len())),
                Err(_) => parts.push("nicht gefunden".into()),
            }
            match (&self.image_info, self.analyzed) {
                (Some(info), true) => parts.push(format!("Build {}", info.display())),
                (None, true) => {}
                _ => parts.push("noch nicht eingelesen".into()),
            }
            parts.join(" · ")
        };
        let mut browse = false;
        card(ui, |ui| {
            card_header(
                ui,
                fonts,
                glyph::DOCUMENT,
                "Quell-ISO",
                &subtitle,
                None,
                |ui| {
                    browse = ui.button("Durchsuchen").clicked();
                    if can_reread {
                        reread = ui
                            .button("Neu einlesen")
                            .on_hover_text(
                                "ISO erneut in den Arbeitsordner kopieren und einlesen \
                                 (Auswahl der Editionen wird zurückgesetzt)",
                            )
                            .clicked();
                    }
                },
            );
        });
        if browse
            && let Some(p) = rfd::FileDialog::new()
                .add_filter("ISO-Abbild", &["iso"])
                .pick_file()
        {
            self.set_source(p);
        }
        reread
    }

    /// Arbeitsordner, Ziel-ISO und Datenträgerbezeichnung (einklappbar).
    fn section_target(&mut self, ui: &mut egui::Ui) {
        let fonts = self.fonts;
        let subtitle = if self.work_dir.trim().is_empty() && self.output_iso.trim().is_empty() {
            "Werden mit der Quell-ISO vorbelegt".to_string()
        } else {
            let out = Path::new(self.output_iso.trim())
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            if out.is_empty() {
                // Installiert ist der Arbeitsordner schon vor der Quell-ISO vorbelegt
                self.work_dir.trim().to_string()
            } else {
                format!("{} → {out}", self.work_dir.trim())
            }
        };
        let tip = format!(
            "Arbeitsordner: {}\nZiel-ISO: {}",
            self.work_dir.trim(),
            self.output_iso.trim()
        );
        // Bei einem Problem mit Arbeitsordner oder Ziel-ISO die Felder zeigen
        if self.target_problem() {
            self.target_open = true;
        }
        let open = self.target_open;
        let mut toggled = false;
        card(ui, |ui| {
            let g = if open {
                glyph::CHEVRON_UP
            } else {
                glyph::CHEVRON_DOWN
            };
            let rect = card_header(
                ui,
                fonts,
                glyph::FOLDER,
                "Arbeitsordner und Ziel",
                &subtitle,
                Some(&tip),
                |ui| {
                    let c = pal(ui).weak;
                    if fonts.icons {
                        ui.label(icon_text(fonts, g, 12.0).color(c));
                    } else {
                        ui.label(egui::RichText::new(if open { "▲" } else { "▼" }).color(c));
                    }
                },
            );
            // Die ganze Kopfzeile klappt auf und zu (wie in den Windows-Einstellungen)
            toggled = ui
                .interact(
                    rect,
                    ui.make_persistent_id("target-header"),
                    egui::Sense::click(),
                )
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text(&tip)
                .clicked();
            if !open {
                return;
            }
            indented(ui, fonts, |ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                let (changed, browse) =
                    path_row(ui, "Arbeitsordner", &mut self.work_dir, "Wählen …");
                if changed {
                    self.reset_analysis();
                }
                if browse && let Some(p) = rfd::FileDialog::new().pick_folder() {
                    self.work_dir = p.display().to_string();
                    self.reset_analysis();
                }
                let (_, browse) =
                    path_row(ui, "Ziel-ISO", &mut self.output_iso, "Speichern unter …");
                if browse
                    && let Some(p) = rfd::FileDialog::new()
                        .add_filter("ISO-Abbild", &["iso"])
                        .save_file()
                {
                    self.output_iso = p.display().to_string();
                }
                ui.horizontal(|ui| {
                    label_cell(ui, "Bezeichnung");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.label)
                            .desired_width(300.0)
                            .char_limit(32)
                            .margin(egui::vec2(8.0, 5.0))
                            .hint_text("wird beim Einlesen übernommen"),
                    );
                });
                self.store_row(ui);
                hint(
                    ui,
                    "Freier Platz im Arbeitsordner: etwa das Dreifache der ISO, mit großen \
                     kumulativen Updates mehr.",
                );
            });
        });
        if toggled {
            self.target_open = !self.target_open;
        }
    }

    /// Update-Speicher dieses Laufs: installiert zentral, sonst `<Arbeitsordner>\downloads`
    /// (`None`, solange kein Arbeitsordner angegeben ist).
    fn store_dir(&self) -> Option<PathBuf> {
        let work = self.work_dir.trim();
        if paths::installed() || !work.is_empty() {
            Some(paths::dirs(Path::new(work)).store)
        } else {
            None
        }
    }

    /// Zeile „Update-Speicher: <Größe> [Leeren]“ in der Karte „Arbeitsordner und Ziel“.
    /// Liegt in der gesperrten Karte, solange ein Vorgang läuft.
    fn store_row(&mut self, ui: &mut egui::Ui) {
        let Some(dir) = self.store_dir() else {
            return;
        };
        let size = match &self.store_size {
            Some((d, s)) if *d == dir => *s,
            _ => {
                let s = store::size(&dir);
                self.store_size = Some((dir.clone(), s));
                s
            }
        };
        let tip = format!(
            "{}\nUpdate-Dateien, die {} Tage nicht genutzt wurden, löscht das Programm beim Start \
             bzw. beim Einlesen.",
            dir.display(),
            store::MAX_AGE_DAYS
        );
        let mut clear = false;
        ui.horizontal(|ui| {
            label_cell(ui, "Update-Speicher");
            ui.label(human(size)).on_hover_text(&tip);
            clear = ui
                .add_enabled(size > 0, egui::Button::new("Leeren"))
                .on_hover_text("Alle geladenen Update-Dateien löschen")
                .clicked();
        });
        if clear && !self.busy() && !self.updating() && self.confirm_clear(&dir, size) {
            self.clear_store(&dir);
        }
    }

    /// Eine Rückfrage vor dem Leeren (mehrere GB, neu laden dauert).
    fn confirm_clear(&self, dir: &Path, size: u64) -> bool {
        rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Warning)
            .set_title(TITLE)
            .set_description(format!(
                "Update-Speicher leeren?\n\n{} in {} werden gelöscht. Benötigte Updates lassen \
                 sich wieder herunterladen.",
                human(size),
                dir.display()
            ))
            .set_buttons(rfd::MessageButtons::YesNo)
            .show()
            == rfd::MessageDialogResult::Yes
    }

    fn clear_store(&mut self, dir: &Path) {
        match store::clear(dir) {
            Ok((n, freed)) => self.log.push(format!(
                "Update-Speicher {} geleert: {n} Datei(en), {} freigegeben",
                dir.display(),
                human(freed)
            )),
            Err(e) => {
                self.log
                    .push(format!("Update-Speicher nicht vollständig geleert: {e:#}"));
                self.log_open = true;
            }
        }
        self.forget_missing(dir);
        self.store_size = None;
    }

    /// Nimmt Dateien aus der Update-Liste (samt Markierung und Gruppe), die im Update-Speicher
    /// `dir` lagen und dort gelöscht wurden (Leeren, 90-Tage-Aufräumen).
    fn forget_missing(&mut self, dir: &Path) {
        let gone: Vec<PathBuf> = self
            .updates
            .iter()
            .filter(|u| u.parent() == Some(dir) && !u.is_file())
            .cloned()
            .collect();
        for p in &gone {
            self.update_kinds.remove(p);
            self.update_group.remove(p);
        }
        self.updates.retain(|u| !gone.contains(u));
    }

    fn section_editions(&mut self, ui: &mut egui::Ui) {
        let fonts = self.fonts;
        let n = self.editions.iter().filter(|(_, on)| *on).count();
        let subtitle = if self.editions.is_empty() {
            "Erscheinen nach dem Einlesen der ISO".to_string()
        } else if n == 0 {
            format!(
                "Keine von {} ausgewählt – mindestens eine anhaken",
                self.editions.len()
            )
        } else {
            format!(
                "{n} von {} ausgewählt – die übrigen werden entfernt",
                self.editions.len()
            )
        };
        let has = !self.editions.is_empty();
        let (mut all, mut none) = (false, false);
        card(ui, |ui| {
            card_header(
                ui,
                fonts,
                glyph::LIBRARY,
                "Editionen",
                &subtitle,
                None,
                |ui| {
                    if has {
                        none = link_button(ui, "Keine");
                        ui.label(egui::RichText::new("·").color(pal(ui).weak));
                        all = link_button(ui, "Alle");
                    }
                },
            );
            if !has {
                return;
            }
            indented(ui, fonts, |ui| {
                // Gemeinsamen Vorsatz („Windows 11 “) weglassen, voller Name beim Überfahren
                let prefix = "Windows 11 ";
                let short = self
                    .editions
                    .iter()
                    .all(|(e, _)| e.name.starts_with(prefix));
                let half = self.editions.len().div_ceil(2);
                ui.columns(2, |cols| {
                    for c in cols.iter_mut() {
                        c.spacing_mut().item_spacing.y = 4.0;
                        c.spacing_mut().interact_size.y = 22.0;
                    }
                    for (i, (e, on)) in self.editions.iter_mut().enumerate() {
                        let col = &mut cols[usize::from(i >= half)];
                        let name = if short {
                            &e.name[prefix.len()..]
                        } else {
                            e.name.as_str()
                        };
                        col.checkbox(on, name)
                            .on_hover_text(format!("{} (Index {})", e.name, e.index));
                    }
                });
                if self.image_file.eq_ignore_ascii_case("install.esd") {
                    hint(
                        ui,
                        "install.esd wird beim Start automatisch in install.wim umgewandelt.",
                    );
                }
            });
        });
        if all {
            self.editions.iter_mut().for_each(|(_, on)| *on = true);
        }
        if none {
            self.editions.iter_mut().for_each(|(_, on)| *on = false);
        }
    }

    fn section_updates(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let fonts = self.fonts;
        let total: u64 = self
            .updates
            .iter()
            .filter_map(|u| std::fs::metadata(u).ok())
            .map(|m| m.len())
            .sum();
        let subtitle = match self.updates.len() {
            0 => "Keine – im Katalog suchen, hinzufügen oder ins Fenster ziehen".to_string(),
            1 => format!("1 Datei · {}", human(total)),
            n => format!("{n} Dateien · {}", human(total)),
        };
        let order = "Reihenfolge = Installationsreihenfolge: Servicing Stack (SSU) vor dem kumulativen \
                     Update, Checkpoint-Updates zuerst. .NET-Updates (Dateiname mit „-ndp“) kommen \
                     automatisch nach Bereinigung und .NET-3.5-Aktivierung.";
        let search_reason = if !self.analyzed {
            Some("Zuerst die ISO einlesen – die Suche richtet sich nach deren Windows-Build")
        } else if self.image_info.is_none() {
            Some("Windows-Build der ISO unbekannt (siehe Protokoll)")
        } else {
            None
        };
        let mut search = false;
        let mut add = false;
        card(ui, |ui| {
            card_header(
                ui,
                fonts,
                glyph::PACKAGE,
                "Updates",
                &subtitle,
                Some(order),
                |ui| {
                    add = ui
                        .add(icon_button(fonts, glyph::ADD, "Hinzufügen"))
                        .on_hover_text(".msu- oder .cab-Dateien auswählen")
                        .clicked();
                    let resp = ui.add_enabled(
                        search_reason.is_none(),
                        icon_button(fonts, glyph::SEARCH, "Im Katalog suchen"),
                    );
                    match (search_reason, &self.image_info) {
                        (Some(r), _) => {
                            resp.on_disabled_hover_text(r);
                        }
                        (None, Some(info)) => {
                            let extra = if self.media_update {
                                " sowie Safe OS und Setup Dynamic Update"
                            } else {
                                ""
                            };
                            search = resp
                                .on_hover_text(format!(
                                    "Sucht im Microsoft Update Catalog das neueste kumulative Update \
                                     und .NET-Update{extra} für Build {}",
                                    info.display()
                                ))
                                .clicked();
                        }
                        _ => {}
                    }
                },
            );
            if self.updates.is_empty() && self.offers.is_empty() && !self.searched {
                return;
            }
            indented(ui, fonts, |ui| {
                self.catalog_box(ui, ctx);
                self.update_rows(ui);
            });
        });
        if add
            && let Some(files) = rfd::FileDialog::new()
                .add_filter("Windows-Update", &["msu", "cab"])
                .pick_files()
        {
            self.add_updates(files);
        }
        if search {
            self.start_search(ctx);
        }
    }

    /// Update-Liste in Gruppen: Linie in der Farbe der Art, je Zeile Markierung, KB-Nummer und
    /// Größe; ein gemeinsames ✕ je Gruppe, Pfeile zum Sortieren der Gruppen beim Überfahren.
    fn update_rows(&mut self, ui: &mut egui::Ui) {
        const ROW: f32 = 26.0;
        let p = pal(ui);
        let fonts = self.fonts;
        let groups = self.update_groups();
        let n = groups.len();
        let mut action: Option<(usize, i32)> = None;
        let any_kind = self
            .updates
            .iter()
            .any(|f| self.update_kinds.contains_key(f) || crate::dism::is_dotnet_update(f));
        for (g, range) in groups.iter().enumerate() {
            let files = &self.updates[range.clone()];
            let kinds: Vec<Option<&'static str>> = files
                .iter()
                .map(|f| {
                    self.update_kinds
                        .get(f)
                        .copied()
                        .or_else(|| crate::dism::is_dotnet_update(f).then_some(".NET"))
                })
                .collect();
            let line = if kinds.contains(&Some(".NET")) {
                Some(p.violet)
            } else if kinds
                .iter()
                .any(|k| matches!(k, Some(KIND_SAFE_OS | KIND_SETUP)))
            {
                Some(p.orange)
            } else if kinds
                .iter()
                .any(|k| matches!(k, Some("Kumulativ" | "Checkpoint")))
            {
                Some(p.teal)
            } else {
                None
            };
            let (rect, _) = ui.allocate_exact_size(
                egui::vec2(ui.available_width(), ROW * files.len() as f32),
                egui::Sense::hover(),
            );
            let hovered = ui.rect_contains_pointer(rect);
            if hovered {
                ui.painter().rect_filled(rect, 4.0, p.stripe);
            }
            if let Some(c) = line {
                let bar = egui::Rect::from_min_max(
                    egui::pos2(rect.left() + 2.0, rect.top() + 5.0),
                    egui::pos2(rect.left() + 5.0, rect.bottom() - 5.0),
                );
                ui.painter().rect_filled(bar, 1.5, c);
            }
            let mut inner = rect;
            inner.min.x += 14.0;
            inner.max.x -= 2.0;
            ui.scope_builder(
                egui::UiBuilder::new()
                    .max_rect(inner)
                    .layout(egui::Layout::right_to_left(egui::Align::Center)),
                |ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    let tip = if files.len() > 1 {
                        "Kumulatives Update samt Checkpoint entfernen"
                    } else {
                        "Entfernen"
                    };
                    if glyph_button(ui, fonts, glyph::CLOSE, "✖", tip) {
                        action = Some((g, 0));
                    }
                    // Platz für die Pfeile immer freihalten, damit die Größen nicht springen
                    ui.scope(|ui| {
                        if !hovered {
                            ui.set_invisible();
                        }
                        ui.add_enabled_ui(g + 1 < n, |ui| {
                            if glyph_button(ui, fonts, glyph::DOWN, "▼", "Nach unten") {
                                action = Some((g, 1));
                            }
                        });
                        ui.add_enabled_ui(g > 0, |ui| {
                            if glyph_button(ui, fonts, glyph::UP, "▲", "Nach oben") {
                                action = Some((g, -1));
                            }
                        });
                    });
                    ui.add_space(6.0);
                    ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        for (f, kind) in files.iter().zip(&kinds) {
                            let size = std::fs::metadata(f)
                                .map(|m| human(m.len()))
                                .unwrap_or_else(|_| "fehlt".into());
                            row(ui, ROW, |ui| {
                                ui.label(egui::RichText::new(size).color(p.weak));
                                ui.with_layout(
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        ui.spacing_mut().item_spacing.x = 8.0;
                                        match kind {
                                            Some(kind) => badge(ui, kind, true),
                                            // Platz freihalten, wenn andere Gruppen Markierungen haben
                                            None if any_kind => badge_space(ui),
                                            None => {}
                                        }
                                        let label = kb_label(f).unwrap_or_else(|| {
                                            f.file_name()
                                                .map(|s| s.to_string_lossy().to_string())
                                                .unwrap_or_default()
                                        });
                                        ui.add(egui::Label::new(label).truncate())
                                            .on_hover_text(f.display().to_string());
                                    },
                                );
                            });
                        }
                    });
                },
            );
        }
        if let Some((g, a)) = action {
            self.update_group_action(g, a);
        }
    }

    /// Ergebnisse der Update-Suche im Microsoft Update Catalog.
    fn catalog_box(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if self.searched && self.offers.is_empty() {
            hint(ui, "Im Katalog keine passenden Updates gefunden.");
        }
        if self.offers.is_empty() {
            return;
        }
        let p = pal(ui);
        let fonts = self.fonts;
        egui::Frame::new()
            .fill(p.field)
            .stroke(Stroke::new(1.0, p.card_stroke))
            .corner_radius(6.0)
            .inner_margin(egui::Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 4.0;
                ui.label(
                    egui::RichText::new("Im Microsoft Update Catalog gefunden")
                        .small()
                        .color(p.weak),
                );
                egui::Grid::new("offers")
                    .num_columns(4)
                    .spacing([14.0, 4.0])
                    .show(ui, |ui| {
                        for (o, on) in &mut self.offers {
                            let kind = match o.kind {
                                Kind::Cumulative => "Kumulativ",
                                Kind::DotNet => ".NET",
                                Kind::SafeOs => KIND_SAFE_OS,
                                Kind::SetupDu => KIND_SETUP,
                            };
                            ui.horizontal(|ui| {
                                ui.checkbox(on, "").on_hover_text(&o.title);
                                badge(ui, kind, false);
                                ui.label(&o.kb).on_hover_text(&o.title);
                            });
                            ui.label(egui::RichText::new(&o.date).color(p.weak));
                            ui.label(egui::RichText::new(human(o.size)).color(p.weak));
                            let (text, color) = match (o.newer, o.build) {
                                (Some(true), Some((b, r))) => {
                                    (format!("neuer als die ISO ({b}.{r})"), p.ok)
                                }
                                (Some(false), Some((b, r))) => {
                                    (format!("schon in der ISO ({b}.{r})"), p.weak)
                                }
                                _ => ("Stand nicht vergleichbar".to_string(), p.weak),
                            };
                            ui.colored_label(color, text);
                            ui.end_row();
                        }
                    });
                ui.add_space(2.0);
                ui.horizontal_wrapped(|ui| {
                    let any = self.offers.iter().any(|(_, on)| *on);
                    let resp = ui.add_enabled(
                        any,
                        icon_button(fonts, glyph::DOWNLOAD, "Ausgewählte herunterladen"),
                    );
                    if any {
                        if resp
                            .on_hover_text(
                                "Lädt die Dateien in den Update-Speicher (mit aria2, Prüfsumme wird \
                                 kontrolliert) und setzt sie in der richtigen Reihenfolge in die Liste",
                            )
                            .clicked()
                        {
                            self.start_download(ctx);
                        }
                    } else {
                        resp.on_disabled_hover_text("Kein Update ausgewählt");
                    }
                    hint(
                        ui,
                        "Kumulative Updates bringen nötige Checkpoint-Updates automatisch mit.",
                    );
                });
            });
        ui.add_space(4.0);
    }

    fn section_options(&mut self, ui: &mut egui::Ui) {
        let fonts = self.fonts;
        option_card(
            ui,
            fonts,
            glyph::CODE,
            ".NET Framework 3.5 aktivieren",
            "aus sources\\sxs der ISO",
            None,
            &mut self.netfx3,
        );
        option_card(
            ui,
            fonts,
            glyph::BROOM,
            "Komponentenbereinigung (/ResetBase)",
            "kleinere ISO; eingespielte Updates lassen sich danach nicht mehr deinstallieren",
            None,
            &mut self.cleanup,
        );
        option_card(
            ui,
            fonts,
            glyph::UPDATE_RESTORE,
            "Setup und Wiederherstellung aktualisieren",
            "boot.wim, WinRE und Setup-Dateien – dauert deutlich länger",
            Some(
                "Spielt das kumulative Update auch in WinRE und boot.wim ein, dazu Safe OS und Setup \
                 Dynamic Update (aus der Update-Liste bzw. der Katalogsuche). Ablauf nach Microsoft \
                 „Update Windows installation media with Dynamic Update“.",
            ),
            &mut self.media_update,
        );
        option_card(
            ui,
            fonts,
            glyph::SHIELD,
            "UEFI-Start mit 2023-Zertifikat",
            "Windows UEFI CA 2023 – aus: Bootdateien wie in der Quell-ISO (2011)",
            Some(
                "Geräte, die das 2011-Zertifikat gesperrt haben, starten nur Medien mit \
                 2023-Zertifikat. Geräte ohne das 2023-Zertifikat in der Firmware starten nur Medien \
                 mit 2011-Zertifikat.",
            ),
            &mut self.boot_2023,
        );
        option_card(
            ui,
            fonts,
            glyph::POWER,
            "UEFI-Start ohne Tastendruck",
            "kein „Press any key to boot from CD or DVD“ (efisys_noprompt.bin)",
            None,
            &mut self.efi_noprompt,
        );
    }

    /// Statusleiste: links Zustand und Fortschritt, rechts Protokoll und Hauptknopf.
    fn status_bar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let p = pal(ui);
        let fonts = self.fonts;
        let h = 30.0;
        row(ui, h, |ui| {
            // Hauptknopf: nächster Schritt (einlesen → aktualisieren) bzw. Abbrechen
            if self.busy() {
                let cancelling = self.cancel.load(Ordering::Relaxed);
                let text = if cancelling {
                    "Wird abgebrochen …"
                } else {
                    "Abbrechen"
                };
                if ui
                    .add_enabled(
                        !cancelling,
                        egui::Button::new(text).min_size(egui::vec2(150.0, h)),
                    )
                    .on_hover_text(if self.phase == Phase::Building {
                        "DISM hört auf, sobald der laufende Schritt es zulässt – ein Update kann je \
                         nach Phase noch bis zum Ende laufen. Danach werden die Änderungen verworfen."
                    } else {
                        "Bricht den laufenden Vorgang ab."
                    })
                    .clicked()
                {
                    self.cancel.store(true, Ordering::Relaxed);
                }
            } else {
                let (text, blockers) = if self.analyzed {
                    ("ISO aktualisieren", self.build_blockers())
                } else {
                    ("ISO einlesen", self.analyze_blockers())
                };
                let enabled = blockers.is_empty() && !self.updating();
                let resp = ui.add_enabled(enabled, primary_button(ui, text));
                if enabled {
                    if resp.clicked() {
                        self.start(ctx, !self.analyzed);
                    }
                } else if !blockers.is_empty() {
                    resp.on_disabled_hover_text(format!(
                        "Noch nicht möglich:\n• {}",
                        blockers.join("\n• ")
                    ));
                }
            }
            let chevron = if self.log_open {
                glyph::CHEVRON_DOWN
            } else {
                glyph::CHEVRON_UP
            };
            let log_button = if fonts.icons {
                egui::Button::new(icon_job(fonts, glyph::LIST, "Protokoll", Some(chevron)))
            } else {
                egui::Button::new(if self.log_open {
                    "Protokoll ▼"
                } else {
                    "Protokoll ▲"
                })
            };
            if ui
                .add(log_button.min_size(egui::vec2(0.0, h)))
                .on_hover_text(if self.log_open {
                    "Protokoll einklappen"
                } else {
                    "Protokoll anzeigen"
                })
                .clicked()
            {
                self.log_open = !self.log_open;
            }
            ui.add_space(12.0);
            // Links: Zustand, senkrecht mittig zu den Knöpfen
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.vertical(|ui| {
                    if self.busy() {
                        let small = ui.text_style_height(&TextStyle::Small);
                        ui.add_space(((h - small - 6.0 - 4.0) / 2.0).max(0.0));
                        ui.spacing_mut().item_spacing.y = 6.0;
                        let step = if self.close_after_job {
                            "Das Fenster schließt sich nach dem laufenden Schritt …".to_string()
                        } else {
                            self.step.clone()
                        };
                        row(ui, small, |ui| {
                            if let Some(v) = self.progress {
                                ui.label(
                                    egui::RichText::new(format!("{:.0} %", v * 100.0))
                                        .small()
                                        .color(p.weak),
                                );
                            }
                            ui.with_layout(
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    let label = ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(&step).small().color(p.weak),
                                        )
                                        .truncate(),
                                    );
                                    if self.close_after_job {
                                        label.on_hover_text(
                                            "Erneutes Schließen beendet sofort – ein eingebundenes \
                                             Image muss dann mit „dism /Cleanup-Mountpoints“ \
                                             bereinigt werden.",
                                        );
                                    }
                                },
                            );
                        });
                        thin_progress(ui, self.progress);
                        return;
                    }
                    let body = ui.text_style_height(&TextStyle::Body);
                    ui.add_space(((h - body) / 2.0).max(0.0));
                    let blockers = if self.analyzed {
                        self.build_blockers()
                    } else {
                        self.analyze_blockers()
                    };
                    // Ein Fehler bleibt sichtbar; eine Erfolgsmeldung nur, solange nichts fehlt –
                    // nach dem Einlesen sind die Sperrgründe für „ISO aktualisieren“ wichtiger.
                    // Nach dem Aktualisieren ist `analyzed` falsch, die Erfolgsmeldung bleibt.
                    let shown = match &self.result {
                        Some(Err(e)) => Some((glyph::ERROR, e.as_str(), p.err)),
                        Some(Ok(m)) if blockers.is_empty() || !self.analyzed => {
                            Some((glyph::CHECK, m.as_str(), p.ok))
                        }
                        _ => None,
                    };
                    if let Some((g, text, color)) = shown {
                        ui.horizontal(|ui| {
                            if fonts.icons {
                                ui.label(icon_text(fonts, g, 13.0).color(color));
                            }
                            ui.add(
                                egui::Label::new(egui::RichText::new(text).color(color)).truncate(),
                            )
                            .on_hover_text(text);
                        });
                    } else {
                        let text = match blockers.as_slice() {
                            [] if self.analyzed => "Bereit zum Aktualisieren".to_string(),
                            [] => "Bereit zum Einlesen".to_string(),
                            [one] => format!("Noch nötig: {one}"),
                            [first, rest @ ..] => {
                                format!("Noch nötig: {first} (+{} weitere)", rest.len())
                            }
                        };
                        let label = ui.add(
                            egui::Label::new(egui::RichText::new(&text).color(p.weak)).truncate(),
                        );
                        if !blockers.is_empty() {
                            label.on_hover_text(format!("• {}", blockers.join("\n• ")));
                        }
                    }
                });
            });
        });
    }

    fn log_panel(&mut self, ui: &mut egui::Ui) {
        let p = pal(ui);
        let fonts = self.fonts;
        ui.horizontal_wrapped(|ui| {
            ui.label(semibold(fonts, "Protokoll", 14.0));
            if ui
                .add(icon_button(fonts, glyph::COPY, "Kopieren"))
                .clicked()
            {
                ui.ctx().copy_text(self.log.join("\n"));
            }
            if !self.work_dir.trim().is_empty() {
                hint(ui, "auch in protokoll.log und dism.log im Arbeitsordner");
            }
        });
        egui::Frame::new()
            .fill(p.field)
            .stroke(Stroke::new(1.0, p.card_stroke))
            .corner_radius(6.0)
            .inner_margin(8.0)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let out = egui::ScrollArea::vertical()
                    .stick_to_bottom(true)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        if self.log.is_empty() {
                            ui.label(egui::RichText::new("Noch keine Einträge").color(p.weak));
                        }
                        for l in &self.log {
                            ui.label(egui::RichText::new(l).monospace());
                        }
                    });
                scroll_fade(ui, &out, p.field, 24.0);
            });
    }
}

/// Markierung der Dynamic Updates (Katalog-Art „Safe OS“ bzw. „Setup“).
const KIND_SAFE_OS: &str = "Safe OS";
const KIND_SETUP: &str = "Setup";

/// Kleine Markierung für die Art eines Updates: Türkis für das kumulative Update samt Checkpoint,
/// Violett für .NET, Orange für die Dynamic Updates (Safe OS, Setup). Selbst gezeichnet,
/// damit sie unabhängig von der Zeilenhöhe klein bleibt.
/// `aligned`: einheitliche Breite (die von „Checkpoint“), damit danach folgende Texte bündig stehen.
fn badge(ui: &mut egui::Ui, text: &str, aligned: bool) {
    let p = pal(ui);
    let color = match text {
        "Kumulativ" | "Checkpoint" => p.teal,
        ".NET" => p.violet,
        KIND_SAFE_OS | KIND_SETUP => p.orange,
        _ => p.weak,
    };
    let fill = color.gamma_multiply(0.14);
    let galley = ui.painter().layout_no_wrap(
        text.to_string(),
        FontId::new(11.5, FontFamily::Proportional),
        color,
    );
    let mut size = galley.size() + egui::vec2(12.0, 2.0);
    if aligned {
        let widest = ui
            .painter()
            .layout_no_wrap(
                "Checkpoint".to_string(),
                FontId::new(11.5, FontFamily::Proportional),
                color,
            )
            .size()
            .x;
        size.x = size.x.max(widest + 12.0);
    }
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, 4.0, fill);
    painter.galley(rect.center() - galley.size() / 2.0, galley, color);
}

/// Leerraum in Breite einer ausgerichteten Markierung.
fn badge_space(ui: &mut egui::Ui) {
    let w = ui
        .painter()
        .layout_no_wrap(
            "Checkpoint".to_string(),
            FontId::new(11.5, FontFamily::Proportional),
            Color32::PLACEHOLDER,
        )
        .size()
        .x;
    ui.add_space(w + 12.0);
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
    fn update_groups_move_and_remove_together() {
        let mut app = App::default();
        let f = |n: &str| PathBuf::from(format!("C:\\u\\{n}"));
        // Einzeldatei, Katalog-Gruppe (Checkpoint + kumulativ), .NET-Einzeldatei
        app.updates = vec![f("a.msu"), f("cp.msu"), f("cu.msu"), f("ndp.msu")];
        app.update_group.insert(f("cp.msu"), 7);
        app.update_group.insert(f("cu.msu"), 7);
        app.update_kinds.insert(f("cp.msu"), "Checkpoint");
        app.update_kinds.insert(f("cu.msu"), "Kumulativ");
        assert_eq!(app.update_groups(), vec![0..1, 1..3, 3..4]);

        // Gruppe nach oben: beide Dateien bleiben in ihrer Reihenfolge zusammen
        app.update_group_action(1, -1);
        assert_eq!(
            app.updates,
            vec![f("cp.msu"), f("cu.msu"), f("a.msu"), f("ndp.msu")]
        );
        // und wieder nach unten
        app.update_group_action(0, 1);
        assert_eq!(
            app.updates,
            vec![f("a.msu"), f("cp.msu"), f("cu.msu"), f("ndp.msu")]
        );
        // Grenzen: erste Gruppe nicht nach oben, letzte nicht nach unten
        app.update_group_action(0, -1);
        app.update_group_action(2, 1);
        assert_eq!(
            app.updates,
            vec![f("a.msu"), f("cp.msu"), f("cu.msu"), f("ndp.msu")]
        );

        // Ein ✕ entfernt die ganze Gruppe samt Markierungen
        app.update_group_action(1, 0);
        assert_eq!(app.updates, vec![f("a.msu"), f("ndp.msu")]);
        assert!(app.update_kinds.is_empty() && app.update_group.is_empty());
        assert_eq!(app.update_groups(), vec![0..1, 1..2]);
    }

    #[test]
    fn download_groups_checkpoint_with_cumulative() {
        let mut app = app_with(vec![]);
        let mut o = offer("cu-id", Kind::Cumulative);
        o.kb = "KB5132061".into();
        app.offers = vec![(o, true)];
        let cp = PathBuf::from("C:\\d\\windows11.0-kb5043080-x64_aa.msu");
        let cu = PathBuf::from("C:\\d\\windows11.0-kb5132061-x64_bb.msu");
        let (tx, rx) = std::sync::mpsc::channel();
        app.rx = Some(rx);
        tx.send(Event::Downloaded {
            offer_id: "cu-id".into(),
            files: vec![cp.clone(), cu.clone()],
        })
        .unwrap();
        app.poll();
        assert_eq!(app.updates, vec![cp.clone(), cu.clone()]);
        assert_eq!(app.update_groups(), vec![0..2]);
        assert_eq!(app.update_kinds.get(&cp), Some(&"Checkpoint"));
        assert_eq!(app.update_kinds.get(&cu), Some(&"Kumulativ"));
    }

    #[test]
    fn new_switch_defaults() {
        let app = App::default();
        assert!(
            !app.media_update,
            "Setup und Wiederherstellung standardmäßig aus"
        );
        assert!(
            app.boot_2023,
            "UEFI-Start mit 2023-Zertifikat standardmäßig an"
        );
    }

    #[test]
    fn dynamic_updates_are_routed_and_grouped_singly() {
        let mut app = app_with(vec![]);
        let mut cu = offer("cu-id", Kind::Cumulative);
        cu.kb = "KB5135566".into();
        let mut safe = offer("safe-id", Kind::SafeOs);
        safe.kb = "KB5135568".into();
        let mut setup = offer("setup-id", Kind::SetupDu);
        setup.kb = "KB5135609".into();
        app.offers = vec![(cu, true), (safe, true), (setup, true)];
        let f = |n: &str| PathBuf::from(format!("C:\\d\\{n}"));
        let (tx, rx) = std::sync::mpsc::channel();
        app.rx = Some(rx);
        for (id, files) in [
            (
                "cu-id",
                vec![
                    f("windows11.0-kb5043080-x64.msu"),
                    f("windows11.0-kb5135566-x64.msu"),
                ],
            ),
            ("safe-id", vec![f("windows11.0-kb5135568-x64.cab")]),
            (
                "setup-id",
                vec![f("windows11.0-kb5135609-x64.cab"), f("zweite.cab")],
            ),
        ] {
            tx.send(Event::Downloaded {
                offer_id: id.into(),
                files,
            })
            .unwrap();
        }
        // von Hand hinzugefügte .cab ohne Art → install.wim
        app.poll();
        app.add_updates([f("ssu-handarbeit.cab")]);
        assert_eq!(
            app.update_kinds.get(&f("windows11.0-kb5135568-x64.cab")),
            Some(&"Safe OS")
        );
        assert_eq!(app.update_kinds.get(&f("zweite.cab")), Some(&"Setup"));
        // Kumulativ samt Checkpoint als Gruppe, jede Dynamic-Update-Datei einzeln
        assert_eq!(app.update_groups(), vec![0..2, 2..3, 3..4, 4..5, 5..6]);

        let (install, safe_os, setup) = app.routed_updates();
        assert_eq!(
            install,
            vec![
                f("windows11.0-kb5043080-x64.msu"),
                f("windows11.0-kb5135566-x64.msu"),
                f("ssu-handarbeit.cab")
            ]
        );
        assert_eq!(safe_os, vec![f("windows11.0-kb5135568-x64.cab")]);
        assert_eq!(
            setup,
            vec![f("windows11.0-kb5135609-x64.cab"), f("zweite.cab")]
        );
    }

    #[test]
    fn dynamic_updates_need_media_switch() {
        let reason = |app: &App| {
            app.build_blockers()
                .iter()
                .any(|b| b.contains("„Setup und Wiederherstellung aktualisieren“ ist aus"))
        };
        let mut app = App::default();
        let cab = PathBuf::from("C:\\d\\windows11.0-kb5135568-x64.cab");
        app.updates = vec![cab.clone()];
        // ohne Art (von Hand): kein Sperrgrund
        assert!(!reason(&app));
        app.update_kinds.insert(cab, "Safe OS");
        assert!(reason(&app));
        app.media_update = true;
        assert!(!reason(&app));
    }

    #[test]
    fn kb_from_file_name() {
        let kb = |n: &str| kb_label(Path::new(n));
        assert_eq!(
            kb("windows11.0-kb5043080-x64_953449672073f8fb99badb4cc6d5d7849b9c83e8.msu").as_deref(),
            Some("KB5043080")
        );
        assert_eq!(
            kb("windows11.0-kb5127694-x64-ndp481_a1a6.msu").as_deref(),
            Some("KB5127694")
        );
        // „kb“ ohne genug Ziffern wird übersprungen
        assert_eq!(kb("kbx-update-KB123456.cab").as_deref(), Some("KB123456"));
        assert_eq!(kb("update.msu"), None);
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
