//! Suche im Microsoft Update Catalog (https://www.catalog.update.microsoft.com).
//!
//! Der Katalog hat keine offizielle Schnittstelle; ausgewertet werden die Suchseite (`Search.aspx`)
//! und der Download-Dialog (`DownloadDialog.aspx`). HTTP läuft über PowerShell, damit Proxy- und
//! Zertifikatseinstellungen von Windows gelten (z. B. TLS-Inspektion im Firmennetz).

use crate::dism::ImageInfo;
use crate::job::JobCtx;
use crate::system;
use anyhow::{Context, Result, bail};
use std::fs;
use std::path::Path;

const BASE: &str = "https://www.catalog.update.microsoft.com";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Kumulatives Update für Windows (LCU)
    Cumulative,
    /// Kumulatives Update für .NET Framework
    DotNet,
}

/// Eine Zeile der Katalog-Suche.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub id: String,
    pub title: String,
    /// Datum wie im Katalog (M/D/YYYY)
    pub date: String,
    pub size: u64,
}

/// Ein angebotenes Update (das jeweils neueste je Art).
#[derive(Clone, Debug)]
pub struct Offer {
    pub kind: Kind,
    pub id: String,
    pub title: String,
    pub kb: String,
    pub date: String,
    pub size: u64,
    /// Build aus dem Titel, z. B. (26300, 10248)
    pub build: Option<(u32, u32)>,
    /// `Some(true)`: neuer als die ISO, `Some(false)`: nicht neuer, `None`: nicht vergleichbar
    pub newer: Option<bool>,
}

/// Eine Datei aus dem Download-Dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteFile {
    pub url: String,
    pub file_name: String,
    /// SHA-1 als Hex (aus dem Base64-„digest“ des Katalogs)
    pub sha1: Option<String>,
}

// ---------------------------------------------------------------------------
// HTTP über PowerShell
// ---------------------------------------------------------------------------

fn ps_str(s: &str) -> String {
    system::ps_literal(s)
}

fn fetch(ctx: &JobCtx, tmp: &Path, url: &str, form: Option<&[(&str, String)]>) -> Result<String> {
    fs::create_dir_all(tmp)?;
    let file = tmp.join("antwort.html");
    let _ = fs::remove_file(&file);
    let body = match form {
        Some(fields) => {
            let pairs: Vec<String> = fields
                .iter()
                .map(|(k, v)| format!("{} = {}", ps_str(k), ps_str(v)))
                .collect();
            format!("-Method Post -Body @{{ {} }}", pairs.join("; "))
        }
        None => String::new(),
    };
    let script = format!(
        "$ErrorActionPreference = 'Stop'\n\
         [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12\n\
         Invoke-WebRequest -UseBasicParsing -UserAgent 'Mozilla/5.0' -TimeoutSec 120 -Uri {} {body} -OutFile {}\n",
        ps_str(url),
        ps_str(&file.display().to_string()),
    );
    let out = system::powershell_killable(ctx, &script)?;
    if out.code != 0 || !file.is_file() {
        bail!("Abruf von {url} fehlgeschlagen (Code {})", out.code);
    }
    let bytes = fs::read(&file)?;
    let _ = fs::remove_file(&file);
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

// ---------------------------------------------------------------------------
// Suche
// ---------------------------------------------------------------------------

/// Sucht das neueste kumulative Update und das neueste .NET-Update passend zum Image.
pub fn search(ctx: &JobCtx, info: &ImageInfo, tmp: &Path) -> Result<Vec<Offer>> {
    let query = format!("Cumulative Update Windows 11 {} {}", info.arch, info.build);
    ctx.log(format!("Suche im Microsoft Update Catalog: „{query}“"));
    let url = format!("{BASE}/Search.aspx?q={}", url_encode(&query));
    let page = fetch(ctx, tmp, &url, None)?;
    let rows = parse_search(&page);
    if rows.is_empty() {
        if page.contains("noResultText") || page.contains("did not return any results") {
            bail!("Der Katalog hat zu „{query}“ nichts gefunden");
        }
        bail!("Die Antwort des Update Catalog ließ sich nicht auswerten (Seitenaufbau geändert?)");
    }
    ctx.log(format!("{} Treffer im Katalog", rows.len()));
    Ok(select_offers(&rows, info))
}

fn url_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Liest die Ergebniszeilen der Suchseite.
pub fn parse_search(page: &str) -> Vec<Row> {
    let mut rows = Vec::new();
    let mut rest = page;
    while let Some(pos) = rest.find("<tr id=\"") {
        rest = &rest[pos + 8..];
        let Some(end) = rest.find("</tr>") else { break };
        let row = &rest[..end];
        let Some(id) = row.split('"').next().and_then(|r| {
            r.strip_suffix("_R")
                .or_else(|| r.rsplit_once("_R").map(|(a, _)| a))
        }) else {
            continue;
        };
        if id.len() != 36 || !id.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-') {
            continue;
        }
        let title = between(row, "_link'", "</a>")
            .or_else(|| between(row, "_link\"", "</a>"))
            .and_then(|t| t.split_once('>').map(|(_, v)| v))
            .map(clean);
        let date = cell(row, 4);
        let size = between(row, "_originalSize\">", "<").and_then(|v| v.trim().parse().ok());
        if let (Some(title), Some(date), Some(size)) = (title, date, size) {
            rows.push(Row {
                id: id.to_string(),
                title,
                date,
                size,
            });
        }
        rest = &rest[end..];
    }
    rows
}

fn between<'a>(s: &'a str, start: &str, end: &str) -> Option<&'a str> {
    let a = s.find(start)? + start.len();
    let b = s[a..].find(end)? + a;
    Some(&s[a..b])
}

fn cell(row: &str, n: u32) -> Option<String> {
    let marker = format!("_C{n}_R");
    let a = row.find(&marker)?;
    let text = between(&row[a..], ">", "</td>")?;
    Some(clean(text))
}

/// Entfernt Tags, dekodiert die üblichen HTML-Entitäten und fasst Leerraum zusammen.
fn clean(s: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    let out = out
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ");
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Datum M/D/YYYY als sortierbare Zahl JJJJMMTT.
fn date_key(d: &str) -> u32 {
    let p: Vec<u32> = d.split('/').filter_map(|x| x.trim().parse().ok()).collect();
    match p.as_slice() {
        [m, day, y] => y * 10000 + m * 100 + day,
        _ => 0,
    }
}

/// „(KB5135566)“ → „KB5135566“
fn kb_of(title: &str) -> Option<String> {
    let a = title.find("(KB")? + 1;
    let b = title[a..].find(')')? + a;
    Some(title[a..b].to_string())
}

/// „… (26300.10248)“ am Titelende → (26300, 10248)
fn build_of(title: &str) -> Option<(u32, u32)> {
    let t = title.trim_end().strip_suffix(')')?;
    let inner = &t[t.rfind('(')? + 1..];
    let (a, b) = inner.split_once('.')?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

/// „…, version 26H2 for …“ → „26H2“
fn version_of(title: &str) -> Option<String> {
    // ASCII-Kleinschreibung ändert keine Byte-Längen – die Indizes passen auch auf `title`.
    let lower = title.to_ascii_lowercase();
    let a = lower.find(" version ")? + 9;
    let b = lower[a..].find(' ').map_or(lower.len(), |b| b + a);
    let v = title[a..b].trim_end_matches(',');
    (!v.is_empty()).then(|| v.to_uppercase())
}

fn classify(title: &str, arch: &str) -> Option<Kind> {
    let t = title.to_lowercase();
    if [
        "preview",
        "dynamic update",
        "hotpatch",
        "server",
        "azure stack",
    ]
    .iter()
    .any(|w| t.contains(w))
    {
        return None;
    }
    if !t.contains("windows 11") {
        return None;
    }
    if t.contains("cumulative update for windows 11")
        && t.contains(&format!("for {arch}-based systems"))
    {
        return Some(Kind::Cumulative);
    }
    if t.contains("cumulative update for .net framework")
        && (t.contains(&format!("for {arch} (kb")) || t.contains(&format!("for {arch}-based")))
    {
        return Some(Kind::DotNet);
    }
    None
}

/// Wählt das neueste kumulative Update und das neueste .NET-Update (ohne Vorschau-Updates).
pub fn select_offers(rows: &[Row], info: &ImageInfo) -> Vec<Offer> {
    let mut sorted: Vec<&Row> = rows.iter().collect();
    sorted.sort_by_key(|r| std::cmp::Reverse(date_key(&r.date)));

    let lcu = sorted.iter().find(|r| {
        classify(&r.title, &info.arch) == Some(Kind::Cumulative)
            && build_of(&r.title).is_none_or(|(major, _)| major == info.build)
    });
    let version = lcu.and_then(|r| version_of(&r.title));
    let net = sorted.iter().find(|r| {
        classify(&r.title, &info.arch) == Some(Kind::DotNet)
            && match &version {
                Some(v) => version_of(&r.title).as_deref() == Some(v.as_str()),
                None => true,
            }
    });

    let mut offers = Vec::new();
    for (kind, row) in [(Kind::Cumulative, lcu), (Kind::DotNet, net)] {
        let Some(r) = row else { continue };
        let build = build_of(&r.title);
        let newer = match kind {
            Kind::Cumulative => build.map(|(_, rev)| rev > info.revision),
            Kind::DotNet => None,
        };
        offers.push(Offer {
            kind,
            id: r.id.clone(),
            title: r.title.clone(),
            kb: kb_of(&r.title).unwrap_or_default(),
            date: r.date.clone(),
            size: r.size,
            build,
            newer,
        });
    }
    offers
}

// ---------------------------------------------------------------------------
// Download-Adressen
// ---------------------------------------------------------------------------

/// Liefert die Dateien eines Updates in Installationsreihenfolge (Checkpoint-Updates zuerst).
pub fn files_of(ctx: &JobCtx, offer: &Offer, tmp: &Path) -> Result<Vec<RemoteFile>> {
    let ids = format!(
        "[{{\"size\":0,\"languages\":\"\",\"uidInfo\":\"{0}\",\"updateID\":\"{0}\"}}]",
        offer.id
    );
    let page = fetch(
        ctx,
        tmp,
        &format!("{BASE}/DownloadDialog.aspx"),
        Some(&[("updateIDs", ids)]),
    )
    .with_context(|| format!("Download-Adressen für {} nicht abrufbar", offer.kb))?;
    let files = parse_download_dialog(&page);
    if files.is_empty() {
        bail!("Keine Download-Adresse für {} gefunden", offer.kb);
    }
    Ok(order_files(files, &offer.kb))
}

/// Liest `downloadInformation[0].files[n].url/fileName/digest = '…'` aus dem Dialog.
pub fn parse_download_dialog(page: &str) -> Vec<RemoteFile> {
    let value = |n: usize, key: &str| -> Option<String> {
        let marker = format!("downloadInformation[0].files[{n}].{key} = '");
        between(page, &marker, "'").map(str::to_string)
    };
    let mut files = Vec::new();
    for n in 0.. {
        let Some(url) = value(n, "url") else { break };
        let file_name = value(n, "fileName")
            .unwrap_or_else(|| url.rsplit('/').next().unwrap_or_default().to_string());
        let sha1 = value(n, "digest")
            .and_then(|d| base64_decode(&d))
            .and_then(|b| (b.len() == 20).then(|| b.iter().map(|x| format!("{x:02x}")).collect()));
        files.push(RemoteFile {
            url,
            file_name,
            sha1,
        });
    }
    files
}

/// Checkpoint-Updates (andere KB-Nummer) nach KB aufsteigend vor das eigentliche Update.
pub fn order_files(mut files: Vec<RemoteFile>, main_kb: &str) -> Vec<RemoteFile> {
    let main = main_kb.to_lowercase();
    let kb_num = |f: &RemoteFile| -> u64 {
        let n = f.file_name.to_lowercase();
        n.find("kb")
            .map(|i| {
                n[i + 2..]
                    .chars()
                    .take_while(char::is_ascii_digit)
                    .collect::<String>()
            })
            .and_then(|d| d.parse().ok())
            .unwrap_or(0)
    };
    files.sort_by_key(|f| {
        let is_main = !main.is_empty() && f.file_name.to_lowercase().contains(&main);
        (is_main, kb_num(f))
    });
    files
}

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    let s: Vec<u8> = s
        .bytes()
        .filter(|&c| c != b'=' && !c.is_ascii_whitespace())
        .collect();
    let mut out = Vec::new();
    for chunk in s.chunks(4) {
        let mut acc = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            acc |= val(c)? << (18 - 6 * i);
        }
        let bytes = [(acc >> 16) as u8, (acc >> 8) as u8, acc as u8];
        out.extend_from_slice(&bytes[..chunk.len().saturating_sub(1)]);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, title: &str, date: &str) -> String {
        format!(
            "<tr id=\"{id}_R1\" style=\"border-width:0px;\">\n\
             <td class=\"x\" id=\"{id}_C0_R1\">\n</td><td class=\"x\" id=\"{id}_C1_R1\">\n\
             <a id='{id}_link' href= \"javascript:void(0);\" onclick='goToDetails(\"{id}\");' class=\"y\">\n\
             {title}\n</a>\n</td><td class=\"x\" id=\"{id}_C2_R1\">\nWindows 11\n</td>\
             <td class=\"x\" id=\"{id}_C3_R1\">\nSecurity Updates\n</td>\
             <td class=\"x \" id=\"{id}_C4_R1\">\n{date}\n</td><td class=\"x\" id=\"{id}_C5_R1\">\nn/a\n</td>\
             <td class=\"x\" id=\"{id}_C6_R1\">\n<span id=\"{id}_size\">5112.3 MB</span>\n\
             <span class=\"noDisplay\" id=\"{id}_originalSize\">5360685387</span>\n</td></tr>"
        )
    }

    const ID1: &str = "b2ea196b-c857-4cbd-a4b8-13e062022fd3";
    const ID2: &str = "556e7fdd-0000-4000-8000-000000000002";
    const ID3: &str = "fa4e077e-0000-4000-8000-000000000003";
    const ID4: &str = "8ed6d735-0000-4000-8000-000000000004";
    const ID5: &str = "11111111-0000-4000-8000-000000000005";

    fn page() -> String {
        [
            row(ID3, "2026-11 Cumulative Update Preview for Windows 11, version 26H2 for x64-based Systems (KB5132057) (26300.10075)", "11/19/2026"),
            row(ID1, "2026-12 Cumulative Update for Windows 11, version 26H2 for x64-based Systems (KB5135566) (26300.10248)", "12/8/2026"),
            row(ID4, "2026-12 Cumulative Update for Windows 11, version 26H2 for arm64-based Systems (KB5135566) (26300.10248)", "12/8/2026"),
            row(ID2, "2026-12 Cumulative Update for .NET Framework 3.5 and 4.8.1 for Windows 11, version 26H2 for x64 (KB5137299)", "12/8/2026"),
            row(ID5, "2026-11 Cumulative Update for Windows 11, version 26H2 for x64-based Systems (KB5132061) (26300.9974)", "11/10/2026"),
        ]
        .concat()
    }

    fn info(rev: u32) -> ImageInfo {
        ImageInfo {
            arch: "x64".into(),
            build: 26300,
            revision: rev,
        }
    }

    #[test]
    fn parses_rows() {
        let rows = parse_search(&page());
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[1].id, ID1);
        assert_eq!(rows[1].date, "12/8/2026");
        assert_eq!(rows[1].size, 5360685387);
        assert!(
            rows[1]
                .title
                .starts_with("2026-12 Cumulative Update for Windows 11")
        );
    }

    #[test]
    fn selects_newest_without_preview() {
        let offers = select_offers(&parse_search(&page()), &info(9457));
        assert_eq!(offers.len(), 2);
        assert_eq!(offers[0].kind, Kind::Cumulative);
        assert_eq!(offers[0].id, ID1);
        assert_eq!(offers[0].kb, "KB5135566");
        assert_eq!(offers[0].build, Some((26300, 10248)));
        assert_eq!(offers[0].newer, Some(true));
        assert_eq!(offers[1].kind, Kind::DotNet);
        assert_eq!(offers[1].kb, "KB5137299");
        assert_eq!(offers[1].newer, None);

        let same = select_offers(&parse_search(&page()), &info(10248));
        assert_eq!(same[0].newer, Some(false));

        let arm = ImageInfo {
            arch: "arm64".into(),
            ..info(1)
        };
        let a = select_offers(&parse_search(&page()), &arm);
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].id, ID4);
    }

    #[test]
    fn parses_download_dialog_and_orders_checkpoint_first() {
        let page = "var x;\n\
            downloadInformation[0].files[0].url = 'https://catalog.sf.dl.delivery.mp.microsoft.com/a/public/windows11.0-kb5135566-x64_3252a3d27b5f97cc344b68f79473bc2e82cac65d.msu';\n\
            downloadInformation[0].files[0].digest = 'MlKj0ntfl8w0S2j3lHO8LoLKxl0=';\n\
            downloadInformation[0].files[0].fileName = 'windows11.0-kb5135566-x64_3252a3d27b5f97cc344b68f79473bc2e82cac65d.msu';\n\
            downloadInformation[0].files[1].url = 'https://catalog.sf.dl.delivery.mp.microsoft.com/b/public/windows11.0-kb5043080-x64_953449672073f8fb99badb4cc6d5d7849b9c83e8.msu';\n\
            downloadInformation[0].files[1].digest = 'lTRJZyBz+PuZuttMxtXXhJucg+g=';\n\
            downloadInformation[0].files[1].fileName = 'windows11.0-kb5043080-x64_953449672073f8fb99badb4cc6d5d7849b9c83e8.msu';\n";
        let files = parse_download_dialog(page);
        assert_eq!(files.len(), 2);
        // Digest = SHA-1, entspricht dem Hash im Dateinamen
        assert_eq!(
            files[0].sha1.as_deref(),
            Some("3252a3d27b5f97cc344b68f79473bc2e82cac65d")
        );
        assert_eq!(
            files[1].sha1.as_deref(),
            Some("953449672073f8fb99badb4cc6d5d7849b9c83e8")
        );
        let ordered = order_files(files, "KB5135566");
        assert!(ordered[0].file_name.contains("kb5043080"));
        assert!(ordered[1].file_name.contains("kb5135566"));
    }

    #[test]
    fn helpers() {
        assert_eq!(url_encode("a b,c"), "a%20b%2Cc");
        assert_eq!(date_key("12/8/2026"), 20261208);
        assert!(date_key("12/8/2026") > date_key("11/19/2026"));
        assert_eq!(
            version_of(
                "2026-12 Cumulative Update for Windows 11, version 26H2 for x64-based Systems (KB1)"
            ),
            Some("26H2".into())
        );
        assert_eq!(
            build_of("… (KB5135566) (26300.10248)"),
            Some((26300, 10248))
        );
        assert_eq!(build_of("… for x64 (KB5137299)"), None);
        assert_eq!(
            version_of(
                "2023-10 Cumulative Update for Windows 11 Version 22H2 for x64-based Systems (KB5031354)"
            ),
            Some("22H2".into())
        );
        assert_eq!(clean("  A &amp; B\n  <b>C</b> "), "A & B C");
    }
}
