//! Update-Speicher: dauerhafter Ordner für geladene Update-Dateien (.msu/.cab).
//!
//! Die Indexdatei [`INDEX`] hält je Datei den Tag der letzten Nutzung fest (Download oder
//! Wiederverwendung), eine Zeile `Dateiname<TAB>JJJJ-MM-TT`. Dateien ohne Eintrag zählen mit ihrem
//! Änderungsdatum. Beim Start löscht das Programm Dateien, die seit [`MAX_AGE_DAYS`] Tagen nicht
//! genutzt wurden. Angefasst werden nur Dateien, die das Tool selbst anlegt: Update-Dateien mit
//! Katalog-Namen, ihre `.aria2`-Steuerdateien, der Index und der Zwischenordner `.katalog`.

use crate::download::safe_file_name;
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Indexdatei im Update-Speicher
pub const INDEX: &str = ".zuletzt-genutzt";
/// Zwischenordner für Antworten des Update-Katalogs (siehe `catalog.rs`)
pub const CATALOG_TMP: &str = ".katalog";
/// Nach so vielen Tagen ohne Nutzung wird eine Update-Datei gelöscht
pub const MAX_AGE_DAYS: i64 = 90;

/// Tag als Anzahl Tage seit 1970-01-01 (UTC).
pub type Day = i64;

/// Heutiger Tag (UTC).
pub fn today() -> Day {
    day_of(SystemTime::now())
}

fn day_of(t: SystemTime) -> Day {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => (d.as_secs() / 86_400) as Day,
        Err(e) => -((e.duration().as_secs() / 86_400) as Day) - 1,
    }
}

/// Tage seit 1970-01-01 für ein Datum des gregorianischen Kalenders (Verfahren nach H. Hinnant).
fn days_from_civil(y: i64, m: u32, d: u32) -> Day {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(m);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Umkehrung von [`days_from_civil`]: (Jahr, Monat, Tag).
fn civil_from_days(z: Day) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

/// `JJJJ-MM-TT`
pub fn format_date(day: Day) -> String {
    let (y, m, d) = civil_from_days(day);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Liest `JJJJ-MM-TT`; alles andere (auch ungültige Tage) ergibt `None`.
pub fn parse_date(s: &str) -> Option<Day> {
    let mut it = s.trim().split('-');
    let mut num = |len: usize| -> Option<i64> {
        let p = it.next()?;
        if p.len() != len || !p.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        p.parse().ok()
    };
    let (y, m, d) = (num(4)?, num(2)?, num(2)?);
    if it.next().is_some() || !(1..=12).contains(&m) || d < 1 {
        return None;
    }
    let day = days_from_civil(y, m as u32, d as u32);
    // 31.02. o. Ä. ergäbe ein anderes Datum zurück
    (civil_from_days(day) == (y, m as u32, d as u32)).then_some(day)
}

/// Index lesen: Dateiname (klein geschrieben, Windows unterscheidet nicht) → Tag der letzten Nutzung.
/// Unlesbare Zeilen werden übersprungen.
pub fn parse_index(text: &str) -> HashMap<String, Day> {
    let mut map = HashMap::new();
    for line in text.lines() {
        let Some((name, date)) = line.split_once('\t') else {
            continue;
        };
        let name = name.trim();
        if let Some(day) = parse_date(date)
            && !name.is_empty()
        {
            let e = map.entry(name.to_ascii_lowercase()).or_insert(day);
            *e = (*e).max(day);
        }
    }
    map
}

/// Index schreiben (sortiert, eine Zeile je Datei).
pub fn format_index(map: &HashMap<String, Day>) -> String {
    let mut names: Vec<&String> = map.keys().collect();
    names.sort();
    names
        .into_iter()
        .map(|n| format!("{n}\t{}\n", format_date(map[n])))
        .collect()
}

/// Datei im Update-Speicher mit ihrem Änderungstag.
#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub modified: Day,
}

/// Gehört die Datei zum Update-Speicher? Update-Dateien mit Katalog-Namen und ihre `.aria2`-Reste.
pub fn is_store_file(name: &str) -> bool {
    safe_file_name(name) || aria2_owner(name).is_some_and(safe_file_name)
}

/// `x.msu.aria2` → `x.msu`
fn aria2_owner(name: &str) -> Option<&str> {
    let cut = name.len().checked_sub(6)?;
    let (owner, ext) = (name.get(..cut)?, name.get(cut..)?);
    (ext.eq_ignore_ascii_case(".aria2") && !owner.is_empty()).then_some(owner)
}

/// Auswahl der zu löschenden Dateien: Update-Dateien, die seit mindestens `MAX_AGE_DAYS` Tagen nicht
/// genutzt wurden (Index, sonst Änderungsdatum; das spätere von beiden zählt), samt ihrer
/// `.aria2`-Reste; dazu `.aria2`-Reste ohne Update-Datei, deren Änderung so lange zurückliegt.
pub fn select_expired(entries: &[Entry], index: &HashMap<String, Day>, today: Day) -> Vec<String> {
    let old = |day: Day| today - day >= MAX_AGE_DAYS;
    let mut out = Vec::new();
    for e in entries {
        if !is_store_file(&e.name) {
            continue;
        }
        let expired = match aria2_owner(&e.name) {
            Some(owner) => match entries.iter().find(|o| o.name.eq_ignore_ascii_case(owner)) {
                // Steuerdatei folgt ihrer Update-Datei
                Some(o) => old(last_use(o, index)),
                None => old(last_use(e, index)),
            },
            None => old(last_use(e, index)),
        };
        if expired {
            out.push(e.name.clone());
        }
    }
    out.sort();
    out
}

fn last_use(e: &Entry, index: &HashMap<String, Day>) -> Day {
    index
        .get(&e.name.to_ascii_lowercase())
        .map_or(e.modified, |&d| d.max(e.modified))
}

fn read_index(dir: &Path) -> HashMap<String, Day> {
    fs::read_to_string(dir.join(INDEX))
        .map(|t| parse_index(&t))
        .unwrap_or_default()
}

fn write_index(dir: &Path, map: &HashMap<String, Day>) -> Result<()> {
    let tmp = dir.join(format!("{INDEX}.neu"));
    fs::write(&tmp, format_index(map))
        .with_context(|| format!("Kann {} nicht schreiben", tmp.display()))?;
    fs::rename(&tmp, dir.join(INDEX))
        .with_context(|| format!("Kann den Index in {} nicht ersetzen", dir.display()))
}

/// Dateien des Update-Speichers (nur Dateien, die [`is_store_file`] erkennt).
fn entries(dir: &Path) -> Vec<(Entry, u64)> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    rd.filter_map(Result::ok)
        .filter_map(|e| {
            let md = e.metadata().ok()?;
            let name = e.file_name().to_str()?.to_string();
            (md.is_file() && is_store_file(&name)).then(|| {
                let modified = md.modified().map(day_of).unwrap_or(0);
                (Entry { name, modified }, md.len())
            })
        })
        .collect()
}

/// Vermerkt die Nutzung von `file_name` mit dem heutigen Tag.
pub fn touch(dir: &Path, file_name: &str) -> Result<()> {
    let mut map = read_index(dir);
    map.insert(file_name.to_ascii_lowercase(), today());
    write_index(dir, &map)
}

/// Wie [`touch`], aber nur für Dateien, die direkt im Update-Speicher `dir` liegen.
pub fn touch_if_inside(dir: &Path, file: &Path) -> Result<()> {
    let inside = match (file.parent(), fs::canonicalize(dir)) {
        (Some(p), Ok(d)) => fs::canonicalize(p).is_ok_and(|p| p == d),
        _ => false,
    };
    match file.file_name().and_then(|n| n.to_str()) {
        Some(name) if inside && is_store_file(name) => touch(dir, name),
        _ => Ok(()),
    }
}

/// [`touch_if_inside`] für alle Dateien eines Auftrags – vor [`expire`] aufrufen, damit eine
/// ausgewählte, aber lange nicht genutzte Datei nicht vor ihrer Verwendung gelöscht wird.
/// Liefert Warnungen.
pub fn touch_all(dir: &Path, files: &[PathBuf]) -> Vec<String> {
    files
        .iter()
        .filter_map(|f| touch_if_inside(dir, f).err())
        .map(|e| format!("Warnung: {e:#}"))
        .collect()
}

/// Löscht Dateien, die seit [`MAX_AGE_DAYS`] Tagen nicht genutzt wurden. Liefert Protokollzeilen
/// (leer, wenn nichts zu tun war). Nur aufrufen, wenn kein Auftrag läuft.
pub fn expire(dir: &Path, today: Day) -> Vec<String> {
    let all = entries(dir);
    if all.is_empty() {
        return Vec::new();
    }
    let mut index = read_index(dir);
    let list: Vec<Entry> = all.iter().map(|(e, _)| e.clone()).collect();
    let mut log = Vec::new();
    let mut freed = 0u64;
    for name in select_expired(&list, &index, today) {
        let size = all
            .iter()
            .find(|(e, _)| e.name == name)
            .map_or(0, |(_, s)| *s);
        match fs::remove_file(dir.join(&name)) {
            Ok(()) => {
                freed += size;
                index.remove(&name.to_ascii_lowercase());
                log.push(format!(
                    "Update-Speicher: {name} gelöscht (seit mindestens {MAX_AGE_DAYS} Tagen nicht genutzt)"
                ));
            }
            Err(e) => log.push(format!(
                "Warnung: Update-Speicher: {name} nicht gelöscht ({e})"
            )),
        }
    }
    if !log.is_empty() {
        // Einträge für Dateien, die es nicht mehr gibt, fallen mit weg
        index.retain(|n, _| dir.join(n).is_file());
        if let Err(e) = write_index(dir, &index) {
            log.push(format!("Warnung: {e:#}"));
        }
        log.push(format!(
            "Update-Speicher {}: {} freigegeben",
            dir.display(),
            crate::system::human(freed)
        ));
    }
    log
}

/// Belegter Platz der Update-Dateien in `dir`.
pub fn size(dir: &Path) -> u64 {
    entries(dir).iter().map(|(_, s)| s).sum()
}

/// Leert den Update-Speicher: alle Update-Dateien, `.aria2`-Reste, Index und `.katalog`.
/// Liefert (gelöschte Dateien, freigegebene Bytes); bricht beim ersten Fehler ab.
pub fn clear(dir: &Path) -> Result<(usize, u64)> {
    let mut n = 0;
    let mut freed = 0;
    for (e, size) in entries(dir) {
        let p = dir.join(&e.name);
        crate::system::make_writable(&p)?;
        fs::remove_file(&p).with_context(|| format!("Kann {} nicht löschen", p.display()))?;
        n += 1;
        freed += size;
    }
    let index = dir.join(INDEX);
    if index.is_file() {
        fs::remove_file(&index)
            .with_context(|| format!("Kann {} nicht löschen", index.display()))?;
    }
    crate::system::remove_dir_force(&dir.join(CATALOG_TMP))?;
    Ok((n, freed))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MSU: &str = "windows11.0-kb5135566-x64_3252a3d27b5f97cc344b68f79473bc2e82cac65d.msu";

    #[test]
    fn dates_round_trip() {
        assert_eq!(parse_date("1970-01-01"), Some(0));
        assert_eq!(
            parse_date("2026-12-11"),
            Some(days_from_civil(2026, 12, 11))
        );
        for d in [-1000, 0, 59, 60, 365, 11_016, 20_798, 20_799, 100_000] {
            assert_eq!(parse_date(&format_date(d)), Some(d), "{d}");
        }
        assert_eq!(format_date(parse_date("2024-02-29").unwrap()), "2024-02-29");
        for bad in [
            "",
            "2026-1-01",
            "2026-13-01",
            "2026-02-30",
            "2026-00-10",
            "26-12-11",
            "2026-12-11-1",
            "2026/12/11",
        ] {
            assert_eq!(parse_date(bad), None, "{bad}");
        }
        // 90 Tage vor dem 11.12.2026 = 12.09.2026
        assert_eq!(
            parse_date("2026-12-11").unwrap() - parse_date("2026-09-12").unwrap(),
            90
        );
    }

    #[test]
    fn index_round_trip() {
        let text = format!(
            "{MSU}\t2026-12-01\nKB1.CAB\t2026-01-05\r\nkaputt\nohne-datum\t\nx.msu\t2026-13-01\n\
             kb1.cab\t2026-02-01\n"
        );
        let map = parse_index(&text);
        assert_eq!(map.len(), 2);
        assert_eq!(map[MSU], parse_date("2026-12-01").unwrap());
        // gleicher Name in anderer Schreibweise: das spätere Datum gilt
        assert_eq!(map["kb1.cab"], parse_date("2026-02-01").unwrap());
        let written = format_index(&map);
        assert_eq!(written, format!("kb1.cab\t2026-02-01\n{MSU}\t2026-12-01\n"));
        assert_eq!(parse_index(&written), map);
    }

    #[test]
    fn store_files_are_recognised() {
        assert!(is_store_file(MSU));
        assert!(is_store_file(&format!("{MSU}.aria2")));
        assert!(is_store_file("SSU.CAB.ARIA2"));
        for other in [
            INDEX,
            ".katalog",
            "antwort.html",
            "x.aria2",
            ".aria2",
            "a b.msu",
        ] {
            assert!(!is_store_file(other), "{other}");
        }
    }

    #[test]
    fn selects_files_unused_for_90_days() {
        let today = parse_date("2026-12-11").unwrap();
        let day = |s| parse_date(s).unwrap();
        let e = |name: &str, modified| Entry {
            name: name.to_string(),
            modified,
        };
        let entries = vec![
            // im Index vor genau 90 Tagen genutzt → weg
            e("alt.msu", day("2026-01-01")),
            // im Index vor 89 Tagen genutzt → bleibt
            e("jung.msu", day("2026-01-01")),
            // ohne Index: Änderungsdatum zählt
            e("ohne-index-alt.cab", day("2026-08-01")),
            e("ohne-index-neu.cab", day("2026-12-01")),
            // Index alt, aber Datei frisch geändert → bleibt
            e("frisch.msu", day("2026-12-10")),
            // Steuerdatei folgt ihrer Update-Datei
            e("alt.msu.aria2", day("2026-12-10")),
            e("jung.msu.aria2", day("2026-01-01")),
            // verwaiste Steuerdatei nach eigenem Datum
            e("weg.msu.aria2", day("2026-01-01")),
            // fremde Dateien bleiben immer
            e(INDEX, day("2020-01-01")),
            e("notiz.txt", day("2020-01-01")),
        ];
        let index = parse_index(
            "alt.msu\t2026-09-12\njung.msu\t2026-09-13\nfrisch.msu\t2025-01-01\nweg.msu\t2026-12-01\n",
        );
        assert_eq!(
            select_expired(&entries, &index, today),
            vec![
                "alt.msu",
                "alt.msu.aria2",
                "ohne-index-alt.cab",
                "weg.msu.aria2"
            ]
        );
        assert!(select_expired(&entries, &index, day("2026-03-31")).is_empty());
    }

    #[test]
    fn expire_touch_and_clear_in_folder() {
        let dir = std::env::temp_dir().join(format!("w11s-store-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(CATALOG_TMP)).unwrap();
        fs::write(dir.join("a.msu"), b"12345").unwrap();
        fs::write(dir.join("b.cab"), b"123").unwrap();
        fs::write(dir.join("notiz.txt"), b"bleibt").unwrap();
        // a.msu heute genutzt, b.cab im Index uralt – zählt aber mit dem (heutigen) Änderungsdatum
        touch(&dir, "A.msu").unwrap();
        fs::write(
            dir.join(INDEX),
            format!("a.msu\t{}\nb.cab\t2000-01-01\n", format_date(today())),
        )
        .unwrap();
        assert!(expire(&dir, today()).is_empty());
        assert_eq!(size(&dir), 8);
        // 200 Tage später: beide weg, Index leer, fremde Datei bleibt
        let log = expire(&dir, today() + 200);
        assert_eq!(log.len(), 3, "{log:?}");
        assert!(!dir.join("a.msu").exists() && !dir.join("b.cab").exists());
        assert!(dir.join("notiz.txt").exists());
        assert_eq!(fs::read_to_string(dir.join(INDEX)).unwrap(), "");

        // Eine für den Auftrag ausgewählte Datei gilt vor dem Aufräumen als genutzt
        fs::write(dir.join("d.msu"), b"12").unwrap();
        fs::File::options()
            .write(true)
            .open(dir.join("d.msu"))
            .unwrap()
            .set_modified(UNIX_EPOCH)
            .unwrap();
        fs::write(dir.join(INDEX), "d.msu\t2000-01-01\n").unwrap();
        let in_use = [dir.join("d.msu"), dir.join("fehlt").join("x.msu")];
        assert!(touch_all(&dir, &in_use).is_empty());
        assert!(expire(&dir, today()).is_empty());
        assert!(dir.join("d.msu").exists());
        fs::remove_file(dir.join("d.msu")).unwrap();

        fs::write(dir.join("c.msu"), b"1234").unwrap();
        touch_if_inside(&dir, &dir.join("c.msu")).unwrap();
        assert!(read_index(&dir).contains_key("c.msu"));
        assert_eq!(clear(&dir).unwrap(), (1, 4));
        assert!(!dir.join(INDEX).exists() && !dir.join(CATALOG_TMP).exists());
        assert!(dir.join("notiz.txt").exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}
