//! Bootfähiger ISO-Writer für Windows-Installationsmedien.
//!
//! Erzeugt dasselbe Grundlayout wie `oscdimg -m -o -u2 -udfver102` mit zwei
//! Boot-Einträgen (BIOS: `boot\etfsboot.com`, UEFI: `efi\microsoft\boot\efisys.bin`):
//!
//! * ISO 9660 nur als Brücke (Wurzel mit README.TXT), damit ältere Leser die CD erkennen
//! * UDF 1.02 mit allen Dateien (auch > 4 GB, z. B. install.wim)
//! * El Torito mit BIOS-Eintrag (8 × 512 Byte) und UEFI-Eintrag (Plattform 0xEF)
//!
//! Sektorbelegung (2048 Byte je Sektor, absolut):
//!
//! | Sektor   | Inhalt                                             |
//! |----------|----------------------------------------------------|
//! | 0–15     | leer (System Area)                                 |
//! | 16       | ISO 9660 Primary Volume Descriptor                 |
//! | 17       | El Torito Boot Record                              |
//! | 18       | Volume Descriptor Set Terminator                   |
//! | 19–21    | UDF-Erkennung: BEA01, NSR02, TEA01                 |
//! | 22       | El-Torito-Bootkatalog                              |
//! | 23–26    | ISO 9660: Pfadtabellen, Wurzelverzeichnis, README  |
//! | 32–47    | UDF Main Volume Descriptor Sequence                |
//! | 48–63    | UDF Reserve Volume Descriptor Sequence             |
//! | 64–65    | UDF Logical Volume Integrity Sequence              |
//! | 256      | UDF Anchor Volume Descriptor Pointer               |
//! | 257 …    | UDF-Partition (FSD, File Entries, Verzeichnisse, Dateien) |
//! | letzter  | UDF Anchor Volume Descriptor Pointer (Kopie)       |

use anyhow::{Context, Result, anyhow, bail};
use std::fs::{self, File};
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const SECTOR: usize = 2048;
/// Größte Extent-Länge in UDF (< 2^30) als Vielfaches der Blockgröße.
const MAX_EXTENT: u64 = 0x3FFF_F800;

const S_PVD: u32 = 16;
const S_BOOT_RECORD: u32 = 17;
const S_TERMINATOR: u32 = 18;
const S_BEA: u32 = 19;
const S_NSR: u32 = 20;
const S_TEA: u32 = 21;
const S_CATALOG: u32 = 22;
const S_PATH_L: u32 = 23;
const S_PATH_M: u32 = 24;
const S_ROOT: u32 = 25;
const S_README: u32 = 26;
const S_MAIN_VDS: u32 = 32;
const S_RESERVE_VDS: u32 = 48;
const VDS_SECTORS: u32 = 16;
const S_LVID: u32 = 64;
const S_ANCHOR: u32 = 256;
/// Erster Sektor der UDF-Partition.
const P_START: u32 = 257;

const IMPL_ID: &[u8] = b"*Win11-ISO-Slipstream";
const DOMAIN_ID: &[u8] = b"*OSTA UDF Compliant";
const UDF_REV: u16 = 0x0102;
const README: &[u8] = b"Dieses Medium enthaelt ein UDF-Dateisystem.\r\n\
This disc contains a UDF file system.\r\n";

/// Einstellungen für den ISO-Bau.
pub struct IsoOptions {
    /// Datenträgerbezeichnung (wird für ISO 9660 und UDF passend gekürzt).
    pub volume_label: String,
    /// UEFI-Boot ohne „Press any key to boot from CD or DVD“ (efisys_noprompt.bin).
    pub efi_noprompt: bool,
}

/// Baut aus `src` (entpackter ISO-Inhalt) die bootfähige ISO-Datei `out`.
///
/// `progress(geschrieben, gesamt)` wird regelmäßig aufgerufen; gibt sie einen Fehler
/// zurück (z. B. Abbruch), wird der Vorgang beendet und die Teildatei gelöscht.
pub fn build_iso(
    src: &Path,
    out: &Path,
    opts: &IsoOptions,
    progress: &mut dyn FnMut(u64, u64) -> Result<()>,
) -> Result<()> {
    check_output_outside(src, out)?;
    let result = build_iso_inner(src, out, opts, progress);
    if result.is_err() {
        let _ = fs::remove_file(out);
    }
    result
}

fn build_iso_inner(
    src: &Path,
    out: &Path,
    opts: &IsoOptions,
    progress: &mut dyn FnMut(u64, u64) -> Result<()>,
) -> Result<()> {
    let now = Time::from_system(SystemTime::now());
    let plan = Plan::new(src, opts)?;
    let label = opts.volume_label.trim();
    let label = if label.is_empty() { "WINDOWS" } else { label };

    // Kopfbereich (alles vor den Dateidaten) im Speicher aufbauen – wenige MB.
    let header_sectors = (P_START + plan.meta_end) as usize;
    let mut img = vec![0u8; header_sectors * SECTOR];
    write_iso9660(&mut img, &plan, label, &now);
    write_eltorito(&mut img, &plan)?;
    write_vrs(&mut img);
    write_udf_volume(&mut img, &plan, label, &now);
    write_udf_partition_meta(&mut img, &plan, label, &now)?;

    let total_bytes = plan.total_sectors as u64 * SECTOR as u64;
    let file =
        File::create(out).with_context(|| format!("Kann {} nicht anlegen", out.display()))?;
    let mut w = BufWriter::with_capacity(8 << 20, file);
    w.write_all(&img)?;
    let mut written = img.len() as u64;
    progress(written, total_bytes)?;

    // Dateidaten in Blockreihenfolge
    let mut buf = vec![0u8; 8 << 20];
    let mut files: Vec<&Node> = plan
        .nodes
        .iter()
        .filter(|n| !n.is_dir && n.size > 0)
        .collect();
    files.sort_by_key(|n| n.data_block);
    for node in files {
        let expected = (P_START + node.data_block) as u64 * SECTOR as u64;
        if written != expected {
            bail!(
                "Interner Fehler: Dateiposition stimmt nicht ({})",
                node.src.display()
            );
        }
        let mut f = File::open(&node.src)
            .with_context(|| format!("Kann {} nicht lesen", node.src.display()))?;
        let mut remaining = node.size;
        while remaining > 0 {
            let want = remaining.min(buf.len() as u64) as usize;
            let got = f.read(&mut buf[..want])?;
            if got == 0 {
                bail!(
                    "{} ist kürzer als erwartet (während des Schreibens geändert?)",
                    node.src.display()
                );
            }
            w.write_all(&buf[..got])?;
            remaining -= got as u64;
            written += got as u64;
            progress(written, total_bytes)?;
        }
        let pad = (SECTOR - (node.size as usize % SECTOR)) % SECTOR;
        if pad > 0 {
            w.write_all(&vec![0u8; pad])?;
            written += pad as u64;
        }
    }

    // Zweiter Anker im letzten Sektor
    let last = plan.total_sectors - 1;
    if written != last as u64 * SECTOR as u64 {
        bail!("Interner Fehler: Endposition stimmt nicht");
    }
    let mut anchor = vec![0u8; SECTOR];
    udf_anchor(&mut anchor[..512], last);
    w.write_all(&anchor)?;
    written += SECTOR as u64;
    w.flush()?;
    progress(written, total_bytes)?;
    Ok(())
}

/// Liest die Datenträgerbezeichnung aus dem ISO-9660-Deskriptor einer ISO-Datei.
pub fn read_volume_label(iso: &Path) -> Result<String> {
    use std::io::{Seek, SeekFrom};
    let mut f = File::open(iso).with_context(|| format!("Kann {} nicht öffnen", iso.display()))?;
    let mut s = [0u8; SECTOR];
    f.seek(SeekFrom::Start(16 * SECTOR as u64))?;
    f.read_exact(&mut s)?;
    if &s[1..6] != b"CD001" {
        bail!("{} ist keine ISO-9660-Datei", iso.display());
    }
    Ok(String::from_utf8_lossy(&s[40..72]).trim().to_string())
}

fn check_output_outside(src: &Path, out: &Path) -> Result<()> {
    let src =
        fs::canonicalize(src).with_context(|| format!("Quellordner {} fehlt", src.display()))?;
    let parent = out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent = fs::canonicalize(parent)
        .with_context(|| format!("Zielordner {} fehlt", parent.display()))?;
    if parent.starts_with(&src) {
        bail!("Die Ziel-ISO darf nicht im Quellordner liegen");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Planung: Verzeichnisbaum einlesen und Blöcke vergeben
// ---------------------------------------------------------------------------

struct Node {
    name: String,
    src: PathBuf,
    is_dir: bool,
    /// Dateigröße bzw. Länge der Verzeichnisdaten
    size: u64,
    mtime: Time,
    parent: usize,
    children: Vec<usize>,
    /// Block des File Entry (partitionsrelativ)
    fe_block: u32,
    /// erster Datenblock (partitionsrelativ)
    data_block: u32,
    unique_id: u64,
}

struct Plan {
    nodes: Vec<Node>,
    /// erster Block nach FSD, File Entries und Verzeichnisdaten
    meta_end: u32,
    partition_len: u32,
    total_sectors: u32,
    /// (Plattform, Knoten, Anzahl 512-Byte-Sektoren)
    boot: Vec<(u8, usize, u16)>,
}

impl Plan {
    fn new(src: &Path, opts: &IsoOptions) -> Result<Plan> {
        let mut nodes = scan(src)?;

        let mut boot = Vec::new();
        if let Some(i) = find(&nodes, &["boot", "etfsboot.com"]) {
            let sectors = nodes[i].size.div_ceil(512).clamp(1, 8) as u16;
            boot.push((0x00, i, sectors));
        }
        let efi_name = if opts.efi_noprompt {
            "efisys_noprompt.bin"
        } else {
            "efisys.bin"
        };
        match find(&nodes, &["efi", "microsoft", "boot", efi_name]) {
            Some(i) => boot.push((0xEF, i, 1)),
            None if opts.efi_noprompt => {
                bail!("efi\\microsoft\\boot\\efisys_noprompt.bin fehlt im ISO-Inhalt")
            }
            None => {}
        }
        if boot.is_empty() {
            bail!(
                "Keine Bootdateien gefunden (boot\\etfsboot.com bzw. efi\\microsoft\\boot\\efisys.bin)"
            );
        }

        // Block 0: File Set Descriptor, Block 1: Terminating Descriptor, danach File Entries
        let n = nodes.len() as u64;
        let mut next: u64 = 2 + n;
        for (i, node) in nodes.iter_mut().enumerate() {
            node.fe_block = 2 + i as u32;
            node.unique_id = if i == 0 { 0 } else { 15 + i as u64 };
        }
        for i in 0..nodes.len() {
            if nodes[i].is_dir {
                let len = dir_size(&nodes, i)?;
                nodes[i].size = len;
                nodes[i].data_block = next as u32;
                next += len.div_ceil(SECTOR as u64);
            }
        }
        let meta_end = next;
        for node in nodes.iter_mut().filter(|n| !n.is_dir && n.size > 0) {
            if node.size.div_ceil(MAX_EXTENT) as usize > (SECTOR - 176) / 8 {
                bail!("{} ist zu groß für einen UDF-Eintrag", node.src.display());
            }
            node.data_block = next as u32;
            next += node.size.div_ceil(SECTOR as u64);
        }
        let total = P_START as u64 + next + 1;
        if total > u32::MAX as u64 {
            bail!("ISO wäre größer als 8 TB");
        }
        Ok(Plan {
            nodes,
            meta_end: meta_end as u32,
            partition_len: next as u32,
            total_sectors: total as u32,
            boot,
        })
    }
}

fn scan(root: &Path) -> Result<Vec<Node>> {
    let md = fs::metadata(root).with_context(|| format!("Quellordner {} fehlt", root.display()))?;
    if !md.is_dir() {
        bail!("{} ist kein Ordner", root.display());
    }
    let mut nodes = vec![Node {
        name: String::new(),
        src: root.to_path_buf(),
        is_dir: true,
        size: 0,
        mtime: Time::from_system(md.modified().unwrap_or(SystemTime::now())),
        parent: 0,
        children: Vec::new(),
        fe_block: 0,
        data_block: 0,
        unique_id: 0,
    }];
    let mut i = 0;
    while i < nodes.len() {
        if nodes[i].is_dir {
            let mut entries = fs::read_dir(&nodes[i].src)
                .with_context(|| format!("Kann {} nicht lesen", nodes[i].src.display()))?
                .collect::<std::io::Result<Vec<_>>>()?;
            entries.sort_by_key(|e| e.file_name().to_string_lossy().to_uppercase());
            for e in entries {
                let path = e.path();
                let md = fs::metadata(&path)
                    .with_context(|| format!("Kann {} nicht lesen", path.display()))?;
                let name = e
                    .file_name()
                    .into_string()
                    .map_err(|_| anyhow!("Ungültiger Dateiname: {}", path.display()))?;
                if cs0(&name).len() > 255 {
                    bail!("Dateiname zu lang für UDF: {}", path.display());
                }
                let idx = nodes.len();
                nodes.push(Node {
                    name,
                    src: path,
                    is_dir: md.is_dir(),
                    size: if md.is_dir() { 0 } else { md.len() },
                    mtime: Time::from_system(md.modified().unwrap_or(SystemTime::now())),
                    parent: i,
                    children: Vec::new(),
                    fe_block: 0,
                    data_block: 0,
                    unique_id: 0,
                });
                nodes[i].children.push(idx);
            }
        }
        i += 1;
    }
    Ok(nodes)
}

/// Sucht eine Datei über ihren Pfad (Groß-/Kleinschreibung egal).
fn find(nodes: &[Node], comps: &[&str]) -> Option<usize> {
    let mut cur = 0;
    for c in comps {
        cur = *nodes[cur]
            .children
            .iter()
            .find(|&&k| nodes[k].name.eq_ignore_ascii_case(c))?;
    }
    (!nodes[cur].is_dir).then_some(cur)
}

fn fid_len(ident_len: usize) -> usize {
    (38 + ident_len + 3) & !3
}

fn dir_size(nodes: &[Node], i: usize) -> Result<u64> {
    let mut len = fid_len(0) as u64;
    for &c in &nodes[i].children {
        len += fid_len(cs0(&nodes[c].name).len()) as u64;
    }
    if len >= MAX_EXTENT {
        bail!(
            "Verzeichnis {} hat zu viele Einträge",
            nodes[i].src.display()
        );
    }
    Ok(len)
}

// ---------------------------------------------------------------------------
// ISO 9660 und El Torito
// ---------------------------------------------------------------------------

fn sector(img: &mut [u8], s: u32) -> &mut [u8] {
    let start = s as usize * SECTOR;
    &mut img[start..start + SECTOR]
}

fn write_iso9660(img: &mut [u8], plan: &Plan, label: &str, now: &Time) {
    let iso_label: String = label
        .to_uppercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(32)
        .collect();

    let b = sector(img, S_PVD);
    b[0] = 1;
    b[1..6].copy_from_slice(b"CD001");
    b[6] = 1;
    pad_spaces(&mut b[8..40], b"");
    pad_spaces(&mut b[40..72], iso_label.as_bytes());
    both32(b, 80, plan.total_sectors);
    both16(b, 120, 1);
    both16(b, 124, 1);
    both16(b, 128, SECTOR as u16);
    both32(b, 132, 10);
    put32(b, 140, S_PATH_L);
    b[148..152].copy_from_slice(&S_PATH_M.to_be_bytes());
    iso_dir_record(&mut b[156..190], S_ROOT, SECTOR as u32, 2, &[0], now);
    pad_spaces(&mut b[190..574], b"");
    pad_spaces(&mut b[574..702], b"WIN11-ISO-SLIPSTREAM");
    pad_spaces(&mut b[702..813], b"");
    b[813..830].copy_from_slice(&now.iso17());
    b[830..847].copy_from_slice(&now.iso17());
    b[847..863].copy_from_slice(b"0000000000000000");
    b[864..880].copy_from_slice(b"0000000000000000");
    b[881] = 1;

    // Pfadtabellen (nur Wurzel)
    let l = sector(img, S_PATH_L);
    l[0] = 1;
    put32(l, 2, S_ROOT);
    put16(l, 6, 1);
    let m = sector(img, S_PATH_M);
    m[0] = 1;
    m[2..6].copy_from_slice(&S_ROOT.to_be_bytes());
    m[6..8].copy_from_slice(&1u16.to_be_bytes());

    // Wurzelverzeichnis: ".", "..", README.TXT
    let r = sector(img, S_ROOT);
    let mut off = iso_dir_record(&mut r[0..], S_ROOT, SECTOR as u32, 2, &[0], now);
    off += iso_dir_record(&mut r[off..], S_ROOT, SECTOR as u32, 2, &[1], now);
    iso_dir_record(
        &mut r[off..],
        S_README,
        README.len() as u32,
        0,
        b"README.TXT;1",
        now,
    );
    sector(img, S_README)[..README.len()].copy_from_slice(README);
}

fn iso_dir_record(b: &mut [u8], loc: u32, len: u32, flags: u8, id: &[u8], t: &Time) -> usize {
    let rl = 33 + id.len() + usize::from(id.len().is_multiple_of(2));
    b[0] = rl as u8;
    both32(b, 2, loc);
    both32(b, 10, len);
    b[18..25].copy_from_slice(&t.iso7());
    b[25] = flags;
    both16(b, 28, 1);
    b[32] = id.len() as u8;
    b[33..33 + id.len()].copy_from_slice(id);
    rl
}

fn write_eltorito(img: &mut [u8], plan: &Plan) -> Result<()> {
    let b = sector(img, S_BOOT_RECORD);
    b[0] = 0;
    b[1..6].copy_from_slice(b"CD001");
    b[6] = 1;
    b[7..30].copy_from_slice(b"EL TORITO SPECIFICATION");
    put32(b, 0x47, S_CATALOG);

    let entries: Vec<(u8, u32, u16)> = plan
        .boot
        .iter()
        .map(|&(platform, node, count)| (platform, P_START + plan.nodes[node].data_block, count))
        .collect();
    if entries.iter().any(|e| e.1 == P_START) {
        bail!("Bootdatei ist leer");
    }

    let c = sector(img, S_CATALOG);
    // Validation Entry
    c[0] = 1;
    c[1] = entries[0].0;
    let id = b"Win11-ISO-Slipstream"; // max. 24 Byte
    c[4..4 + id.len()].copy_from_slice(id);
    c[30] = 0x55;
    c[31] = 0xAA;
    let sum = c[..32].chunks(2).fold(0u16, |s, w| {
        s.wrapping_add(u16::from_le_bytes([w[0], w[1]]))
    });
    put16(c, 28, 0u16.wrapping_sub(sum));
    // Initial/Default Entry
    boot_entry(&mut c[32..64], entries[0].1, entries[0].2);
    // Weitere Einträge (UEFI) als Section
    if let Some(&(platform, lba, count)) = entries.get(1) {
        c[64] = 0x91; // letzter Section Header
        c[65] = platform;
        put16(c, 66, 1);
        boot_entry(&mut c[96..128], lba, count);
    }
    Ok(())
}

fn boot_entry(e: &mut [u8], lba: u32, count: u16) {
    e[0] = 0x88; // bootfähig
    e[1] = 0; // keine Emulation
    put16(e, 2, 0); // Ladesegment 0 = Standard 0x07C0
    put16(e, 6, count);
    put32(e, 8, lba);
}

fn write_vrs(img: &mut [u8]) {
    for (s, id) in [
        (S_TERMINATOR, b"CD001"),
        (S_BEA, b"BEA01"),
        (S_NSR, b"NSR02"),
        (S_TEA, b"TEA01"),
    ] {
        let b = sector(img, s);
        b[0] = if s == S_TERMINATOR { 255 } else { 0 };
        b[1..6].copy_from_slice(id);
        b[6] = 1;
    }
}

// ---------------------------------------------------------------------------
// UDF 1.02
// ---------------------------------------------------------------------------

fn write_udf_volume(img: &mut [u8], plan: &Plan, label: &str, now: &Time) {
    let vsi = format!("{:016X}{}", now.unix as u64, label);
    for base in [S_MAIN_VDS, S_RESERVE_VDS] {
        udf_pvd(&mut sector(img, base)[..512], base, label, &vsi, now);
        udf_iuvd(&mut sector(img, base + 1)[..512], base + 1, label);
        udf_pd(
            &mut sector(img, base + 2)[..512],
            base + 2,
            plan.partition_len,
        );
        udf_lvd(
            &mut sector(img, base + 3)[..446],
            base + 3,
            label,
            plan.nodes[0].fe_block,
        );
        udf_usd(&mut sector(img, base + 4)[..24], base + 4);
        tag(&mut sector(img, base + 5)[..512], 8, base + 5);
    }
    udf_lvid(&mut sector(img, S_LVID)[..134], plan, now);
    tag(&mut sector(img, S_LVID + 1)[..512], 8, S_LVID + 1);
    udf_anchor(&mut sector(img, S_ANCHOR)[..512], S_ANCHOR);
}

fn write_udf_partition_meta(img: &mut [u8], plan: &Plan, label: &str, now: &Time) -> Result<()> {
    let p = |block: u32| P_START + block;

    // File Set Descriptor + Terminating Descriptor
    {
        let b = &mut sector(img, p(0))[..512];
        b[16..28].copy_from_slice(&now.udf());
        put16(b, 28, 3);
        put16(b, 30, 3);
        put32(b, 32, 1);
        put32(b, 36, 1);
        charspec(&mut b[48..112]);
        dstring(&mut b[112..240], label);
        charspec(&mut b[240..304]);
        dstring(&mut b[304..336], label);
        long_ad(&mut b[400..416], SECTOR as u32, plan.nodes[0].fe_block);
        regid(&mut b[416..448], DOMAIN_ID, &domain_suffix());
        tag(b, 256, 0);
    }
    tag(&mut sector(img, p(1))[..512], 8, 1);

    // File Entries
    for (i, node) in plan.nodes.iter().enumerate() {
        let fe = file_entry(plan, i)?;
        sector(img, p(node.fe_block))[..fe.len()].copy_from_slice(&fe);
    }

    // Verzeichnisdaten
    for (i, node) in plan.nodes.iter().enumerate().filter(|(_, n)| n.is_dir) {
        let data = dir_data(plan, i);
        debug_assert_eq!(data.len() as u64, node.size);
        let start = p(node.data_block) as usize * SECTOR;
        img[start..start + data.len()].copy_from_slice(&data);
    }
    Ok(())
}

fn file_entry(plan: &Plan, i: usize) -> Result<Vec<u8>> {
    let node = &plan.nodes[i];
    let mut ads = Vec::new();
    let mut remaining = node.size;
    let mut block = node.data_block;
    while remaining > 0 {
        let len = remaining.min(MAX_EXTENT);
        ads.extend_from_slice(&(len as u32).to_le_bytes());
        ads.extend_from_slice(&block.to_le_bytes());
        block += (len / SECTOR as u64) as u32;
        remaining -= len;
    }
    if 176 + ads.len() > SECTOR {
        bail!("{}: zu viele Extents", node.src.display());
    }
    let links = if node.is_dir {
        1 + node
            .children
            .iter()
            .filter(|&&c| plan.nodes[c].is_dir)
            .count() as u16
    } else {
        1
    };

    let mut b = vec![0u8; 176 + ads.len()];
    // ICB Tag
    put16(&mut b, 20, 4); // Strategy 4
    put16(&mut b, 24, 1); // max. Einträge
    b[27] = if node.is_dir { 4 } else { 5 };
    put16(&mut b, 34, 0); // short_ad
    put32(&mut b, 36, u32::MAX); // UID
    put32(&mut b, 40, u32::MAX); // GID
    // Rechte: Verzeichnisse r-x, Dateien r-- (für Besitzer, Gruppe, Andere)
    put32(&mut b, 44, if node.is_dir { 0x14A5 } else { 0x1084 });
    put16(&mut b, 48, links);
    put64(&mut b, 56, node.size);
    put64(&mut b, 64, node.size.div_ceil(SECTOR as u64));
    let t = node.mtime.udf();
    b[72..84].copy_from_slice(&t);
    b[84..96].copy_from_slice(&t);
    b[96..108].copy_from_slice(&t);
    put32(&mut b, 108, 1); // Checkpoint
    regid(&mut b[128..160], IMPL_ID, &[]);
    put64(&mut b, 160, node.unique_id);
    put32(&mut b, 168, 0);
    put32(&mut b, 172, ads.len() as u32);
    b[176..].copy_from_slice(&ads);
    tag(&mut b, 261, node.fe_block);
    Ok(b)
}

fn dir_data(plan: &Plan, i: usize) -> Vec<u8> {
    let node = &plan.nodes[i];
    let mut d = Vec::with_capacity(node.size as usize);
    push_fid(
        &mut d,
        node.data_block,
        0x0A,
        plan.nodes[node.parent].fe_block,
        &[],
    );
    for &c in &node.children {
        let ch = &plan.nodes[c];
        let chars = if ch.is_dir { 0x02 } else { 0x00 };
        push_fid(&mut d, node.data_block, chars, ch.fe_block, &cs0(&ch.name));
    }
    d
}

fn push_fid(d: &mut Vec<u8>, dir_block: u32, characteristics: u8, icb: u32, ident: &[u8]) {
    let start = d.len();
    d.resize(start + fid_len(ident.len()), 0);
    let b = &mut d[start..];
    put16(b, 16, 1); // Dateiversion
    b[18] = characteristics;
    b[19] = ident.len() as u8;
    long_ad(&mut b[20..36], SECTOR as u32, icb);
    put16(b, 36, 0);
    b[38..38 + ident.len()].copy_from_slice(ident);
    tag(b, 257, dir_block + (start / SECTOR) as u32);
}

fn udf_pvd(b: &mut [u8], loc: u32, label: &str, vsi: &str, now: &Time) {
    put32(b, 16, 0); // VDS-Nummer
    put32(b, 20, 0);
    dstring(&mut b[24..56], label);
    put16(b, 56, 1);
    put16(b, 58, 1);
    put16(b, 60, 2);
    put16(b, 62, 2);
    put32(b, 64, 1);
    put32(b, 68, 1);
    dstring(&mut b[72..200], vsi);
    charspec(&mut b[200..264]);
    charspec(&mut b[264..328]);
    b[376..388].copy_from_slice(&now.udf());
    regid(&mut b[388..420], IMPL_ID, &[]);
    tag(b, 1, loc);
}

fn udf_iuvd(b: &mut [u8], loc: u32, label: &str) {
    put32(b, 16, 1);
    regid(&mut b[20..52], b"*UDF LV Info", &udf_suffix());
    charspec(&mut b[52..116]);
    dstring(&mut b[116..244], label);
    regid(&mut b[352..384], IMPL_ID, &[]);
    tag(b, 4, loc);
}

fn udf_pd(b: &mut [u8], loc: u32, partition_len: u32) {
    put32(b, 16, 2);
    put16(b, 20, 1); // belegt
    put16(b, 22, 0); // Partitionsnummer
    regid(&mut b[24..56], b"+NSR02", &[]);
    put32(b, 184, 1); // nur lesen
    put32(b, 188, P_START);
    put32(b, 192, partition_len);
    regid(&mut b[196..228], IMPL_ID, &[]);
    tag(b, 5, loc);
}

fn udf_lvd(b: &mut [u8], loc: u32, label: &str, _root_fe: u32) {
    put32(b, 16, 3);
    charspec(&mut b[20..84]);
    dstring(&mut b[84..212], label);
    put32(b, 212, SECTOR as u32);
    regid(&mut b[216..248], DOMAIN_ID, &domain_suffix());
    long_ad(&mut b[248..264], SECTOR as u32, 0); // File Set Descriptor in Block 0
    put32(b, 264, 6);
    put32(b, 268, 1);
    regid(&mut b[272..304], IMPL_ID, &[]);
    put32(b, 432, 2 * SECTOR as u32);
    put32(b, 436, S_LVID);
    // Partition Map Typ 1
    b[440] = 1;
    b[441] = 6;
    put16(b, 442, 1);
    put16(b, 444, 0);
    tag(b, 6, loc);
}

fn udf_usd(b: &mut [u8], loc: u32) {
    put32(b, 16, 4);
    put32(b, 20, 0);
    tag(b, 7, loc);
}

fn udf_lvid(b: &mut [u8], plan: &Plan, now: &Time) {
    b[16..28].copy_from_slice(&now.udf());
    put32(b, 28, 1); // geschlossen
    let next_uid = 16 + plan.nodes.len() as u64;
    put64(b, 40, next_uid);
    put32(b, 72, 1);
    put32(b, 76, 46);
    put32(b, 80, 0); // freier Platz
    put32(b, 84, plan.partition_len);
    regid(&mut b[88..120], IMPL_ID, &[]);
    let dirs = plan.nodes.iter().filter(|n| n.is_dir).count() as u32;
    put32(b, 120, plan.nodes.len() as u32 - dirs);
    put32(b, 124, dirs);
    put16(b, 128, UDF_REV);
    put16(b, 130, UDF_REV);
    put16(b, 132, UDF_REV);
    tag(b, 9, S_LVID);
}

fn udf_anchor(b: &mut [u8], loc: u32) {
    put32(b, 16, VDS_SECTORS * SECTOR as u32);
    put32(b, 20, S_MAIN_VDS);
    put32(b, 24, VDS_SECTORS * SECTOR as u32);
    put32(b, 28, S_RESERVE_VDS);
    tag(b, 2, loc);
}

/// Setzt den 16-Byte-Deskriptor-Tag; `b` umfasst genau den Deskriptor.
fn tag(b: &mut [u8], id: u16, location: u32) {
    let crc_len = b.len() - 16;
    put16(b, 0, id);
    put16(b, 2, 2); // Deskriptorversion für NSR02
    b[5] = 0;
    put16(b, 6, 1); // Seriennummer
    let crc = crc_itu(&b[16..]);
    put16(b, 8, crc);
    put16(b, 10, crc_len as u16);
    put32(b, 12, location);
    let sum = b[..16]
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != 4)
        .fold(0u8, |s, (_, v)| s.wrapping_add(*v));
    b[4] = sum;
}

/// CRC-ITU-T (Polynom 0x1021, Startwert 0) nach ECMA-167 7.2.6.
fn crc_itu(data: &[u8]) -> u16 {
    let mut crc: u16 = 0;
    for &byte in data {
        crc ^= (byte as u16) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// OSTA Compressed Unicode: 8 Bit, wenn möglich, sonst UTF-16BE.
fn cs0(s: &str) -> Vec<u8> {
    if s.chars().all(|c| (c as u32) < 256) {
        let mut v = vec![8u8];
        v.extend(s.chars().map(|c| c as u32 as u8));
        v
    } else {
        let mut v = vec![16u8];
        for u in s.encode_utf16() {
            v.extend_from_slice(&u.to_be_bytes());
        }
        v
    }
}

/// dstring fester Länge: CS0-Daten, letztes Byte = Länge der Daten.
fn dstring(field: &mut [u8], s: &str) {
    field.fill(0);
    if s.is_empty() {
        return;
    }
    let mut e = cs0(s);
    let max = field.len() - 1;
    if e.len() > max {
        let keep = if e[0] == 16 {
            1 + ((max - 1) / 2) * 2
        } else {
            max
        };
        e.truncate(keep);
    }
    field[..e.len()].copy_from_slice(&e);
    field[max] = e.len() as u8;
}

fn charspec(b: &mut [u8]) {
    b.fill(0);
    b[0] = 0; // CS0
    b[1..24].copy_from_slice(b"OSTA Compressed Unicode");
}

fn regid(b: &mut [u8], id: &[u8], suffix: &[u8]) {
    b.fill(0);
    b[1..1 + id.len()].copy_from_slice(id);
    b[24..24 + suffix.len()].copy_from_slice(suffix);
}

fn domain_suffix() -> [u8; 3] {
    let r = UDF_REV.to_le_bytes();
    [r[0], r[1], 0]
}

fn udf_suffix() -> [u8; 2] {
    UDF_REV.to_le_bytes()
}

fn long_ad(b: &mut [u8], len: u32, block: u32) {
    put32(b, 0, len);
    put32(b, 4, block);
    put16(b, 8, 0);
}

fn pad_spaces(b: &mut [u8], s: &[u8]) {
    b.fill(b' ');
    let n = s.len().min(b.len());
    b[..n].copy_from_slice(&s[..n]);
}

fn put16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_le_bytes());
}
fn put32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}
fn put64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_le_bytes());
}
fn both16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_le_bytes());
    b[o + 2..o + 4].copy_from_slice(&v.to_be_bytes());
}
fn both32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
    b[o + 4..o + 8].copy_from_slice(&v.to_be_bytes());
}

// ---------------------------------------------------------------------------
// Zeitstempel (UTC)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Time {
    unix: i64,
    year: u16,
    month: u8,
    day: u8,
    hour: u8,
    minute: u8,
    second: u8,
}

impl Time {
    fn from_system(t: SystemTime) -> Time {
        let unix = t
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let days = unix.div_euclid(86_400);
        let rem = unix.rem_euclid(86_400);
        let (y, m, d) = civil_from_days(days);
        Time {
            unix,
            year: y.clamp(1970, 9999) as u16,
            month: m as u8,
            day: d as u8,
            hour: (rem / 3600) as u8,
            minute: (rem % 3600 / 60) as u8,
            second: (rem % 60) as u8,
        }
    }

    /// UDF-Zeitstempel, Typ 1 (lokale Zeit) mit Zeitzone UTC±0.
    fn udf(&self) -> [u8; 12] {
        let mut b = [0u8; 12];
        b[0..2].copy_from_slice(&0x1000u16.to_le_bytes());
        b[2..4].copy_from_slice(&(self.year as i16).to_le_bytes());
        b[4] = self.month;
        b[5] = self.day;
        b[6] = self.hour;
        b[7] = self.minute;
        b[8] = self.second;
        b
    }

    fn iso17(&self) -> [u8; 17] {
        let s = format!(
            "{:04}{:02}{:02}{:02}{:02}{:02}00",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        );
        let mut b = [0u8; 17];
        b[..16].copy_from_slice(s.as_bytes());
        b
    }

    fn iso7(&self) -> [u8; 7] {
        [
            (self.year - 1900).min(255) as u8,
            self.month,
            self.day,
            self.hour,
            self.minute,
            self.second,
            0,
        ]
    }
}

/// Tage seit 1970-01-01 → (Jahr, Monat, Tag), Algorithmus von H. Hinnant.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_matches_ecma_example() {
        // ECMA-167 7.2.6: CRC der Bytes 70 6A 77 ist 3299
        assert_eq!(crc_itu(&[0x70, 0x6A, 0x77]), 0x3299);
    }

    #[test]
    fn civil_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20_795), (2026, 12, 8));
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
    }

    #[test]
    fn dstring_layout() {
        let mut f = [0u8; 32];
        dstring(&mut f, "CPBA_X64FRE");
        assert_eq!(f[0], 8);
        assert_eq!(&f[1..12], b"CPBA_X64FRE");
        assert_eq!(f[31], 12);
    }

    /// Baut eine kleine ISO und liest sie mit einem minimalen UDF-Leser zurück.
    #[test]
    fn roundtrip_small_tree() {
        let base =
            std::env::temp_dir().join(format!("win11-iso-slipstream-test-{}", std::process::id()));
        let src = base.join("src");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(src.join("boot")).unwrap();
        fs::create_dir_all(src.join("efi/microsoft/boot")).unwrap();
        fs::create_dir_all(src.join("sources/sxs")).unwrap();
        fs::write(src.join("boot/etfsboot.com"), vec![0xEB; 4096]).unwrap();
        fs::write(
            src.join("efi/microsoft/boot/efisys.bin"),
            vec![0xEF; 1_474_560],
        )
        .unwrap();
        let big: Vec<u8> = (0..5_000_123u32).map(|i| (i * 7 % 251) as u8).collect();
        fs::write(src.join("sources/install.wim"), &big).unwrap();
        fs::write(src.join("sources/sxs/leer.cab"), b"").unwrap();
        fs::write(src.join("setup.exe"), b"MZ test").unwrap();
        fs::write(src.join("Übergröße – ünïcødé ✓.txt"), b"unicode").unwrap();

        let out = base.join("test.iso");
        let opts = IsoOptions {
            volume_label: "TEST_LABEL".into(),
            efi_noprompt: false,
        };
        build_iso(&src, &out, &opts, &mut |_, _| Ok(())).unwrap();
        let iso = fs::read(&out).unwrap();
        assert_eq!(iso.len() % SECTOR, 0);
        let sec = |s: u32| &iso[s as usize * SECTOR..(s as usize + 1) * SECTOR];

        // ISO 9660 + El Torito
        assert_eq!(&sec(16)[1..6], b"CD001");
        assert_eq!(&sec(16)[40..50], b"TEST_LABEL");
        assert_eq!(
            u32::from_le_bytes(sec(16)[80..84].try_into().unwrap()) as usize,
            iso.len() / SECTOR
        );
        assert_eq!(&sec(17)[7..30], b"EL TORITO SPECIFICATION");
        let cat = sec(22);
        let sum = cat[..32].chunks(2).fold(0u16, |s, w| {
            s.wrapping_add(u16::from_le_bytes([w[0], w[1]]))
        });
        assert_eq!(sum, 0);
        assert_eq!((cat[32], cat[38]), (0x88, 8));
        assert_eq!((cat[64], cat[65], cat[96]), (0x91, 0xEF, 0x88));
        let bios_lba = u32::from_le_bytes(cat[40..44].try_into().unwrap());
        assert_eq!(sec(bios_lba)[0], 0xEB);
        let efi_lba = u32::from_le_bytes(cat[104..108].try_into().unwrap());
        assert_eq!(sec(efi_lba)[0], 0xEF);

        // UDF: alle Tags prüfen und Baum lesen
        let check_tag = |b: &[u8]| {
            let sum = b[..16]
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != 4)
                .fold(0u8, |s, (_, v)| s.wrapping_add(*v));
            assert_eq!(sum, b[4], "Tag-Prüfsumme");
            let len = u16::from_le_bytes([b[10], b[11]]) as usize;
            assert_eq!(
                crc_itu(&b[16..16 + len]),
                u16::from_le_bytes([b[8], b[9]]),
                "CRC"
            );
            u16::from_le_bytes([b[0], b[1]])
        };
        let last = (iso.len() / SECTOR - 1) as u32;
        assert_eq!(check_tag(sec(256)), 2);
        assert_eq!(check_tag(sec(last)), 2);
        let vds = u32::from_le_bytes(sec(256)[20..24].try_into().unwrap());
        let mut part_start = 0;
        let mut fsd_block = u32::MAX;
        for s in vds.. {
            match check_tag(sec(s)) {
                5 => part_start = u32::from_le_bytes(sec(s)[188..192].try_into().unwrap()),
                6 => fsd_block = u32::from_le_bytes(sec(s)[252..256].try_into().unwrap()),
                8 => break,
                _ => {}
            }
        }
        assert_eq!(check_tag(sec(64)), 9);
        let fsd = sec(part_start + fsd_block);
        assert_eq!(check_tag(fsd), 256);
        let root_fe = u32::from_le_bytes(fsd[404..408].try_into().unwrap());

        // Datei lesen: (FE-Block) → Inhalt
        let read_fe = |block: u32| -> (u8, Vec<u8>) {
            let fe = sec(part_start + block);
            assert_eq!(check_tag(fe), 261);
            let size = u64::from_le_bytes(fe[56..64].try_into().unwrap()) as usize;
            let l_ad = u32::from_le_bytes(fe[172..176].try_into().unwrap()) as usize;
            let mut data = Vec::new();
            for ad in fe[176..176 + l_ad].chunks(8) {
                let len = u32::from_le_bytes(ad[0..4].try_into().unwrap()) as usize & 0x3FFF_FFFF;
                let pos = u32::from_le_bytes(ad[4..8].try_into().unwrap());
                let start = (part_start + pos) as usize * SECTOR;
                data.extend_from_slice(&iso[start..start + len]);
            }
            assert_eq!(data.len(), size);
            (fe[27], data)
        };
        let list_dir = |block: u32| -> Vec<(String, u32)> {
            let (ty, data) = read_fe(block);
            assert_eq!(ty, 4);
            let mut out = Vec::new();
            let mut off = 0;
            while off < data.len() {
                let fid = &data[off..];
                let l_fi = fid[19] as usize;
                let len = (38 + l_fi + 3) & !3;
                let full_len = u16::from_le_bytes([fid[10], fid[11]]) as usize + 16;
                assert_eq!(full_len, len);
                check_tag(&fid[..len]);
                let icb = u32::from_le_bytes(fid[24..28].try_into().unwrap());
                if fid[18] & 0x08 == 0 {
                    let id = &fid[38..38 + l_fi];
                    let name = if id[0] == 8 {
                        id[1..].iter().map(|&c| c as char).collect()
                    } else {
                        let u: Vec<u16> = id[1..]
                            .chunks(2)
                            .map(|c| u16::from_be_bytes([c[0], c[1]]))
                            .collect();
                        String::from_utf16(&u).unwrap()
                    };
                    out.push((name, icb));
                }
                off += len;
            }
            out
        };
        let root = list_dir(root_fe);
        let names: Vec<_> = root.iter().map(|(n, _)| n.as_str()).collect();
        assert!(names.contains(&"setup.exe"));
        assert!(names.contains(&"Übergröße – ünïcødé ✓.txt"));
        let sources = root.iter().find(|(n, _)| n == "sources").unwrap().1;
        let wim = list_dir(sources)
            .into_iter()
            .find(|(n, _)| n == "install.wim")
            .unwrap()
            .1;
        assert_eq!(read_fe(wim).1, big);

        fs::remove_dir_all(&base).unwrap();
    }
}
