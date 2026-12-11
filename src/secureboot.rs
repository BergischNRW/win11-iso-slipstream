//! Secure Boot: erkennt, mit welchem Microsoft-Zertifikat eine UEFI-Bootdatei signiert ist.
//!
//! Gelesen wird nur der Authenticode-Block einer PE-Datei (Datenverzeichnis 4, „Security
//! Directory“). Darin stehen die Zertifikate der Signatur im DER-Format; die Namen der
//! Zertifizierungsstellen sind dort als einfacher Text enthalten. Die Signatur selbst wird nicht
//! geprüft – es geht nur darum, ob eine Datei zur Kette „Windows UEFI CA 2023“ oder zur
//! abgelaufenen Kette „Microsoft Windows Production PCA 2011“ gehört.
//!
//! `efisys.bin` ist ein kleines FAT-Abbild; darin steckt der Bootmanager als PE-Datei. Geprüft wird
//! die erste PE-Datei, die an einer 512-Byte-Grenze beginnt.

use anyhow::{Context, Result};
use std::path::Path;

pub(crate) const CA_2023: &[u8] = b"Windows UEFI CA 2023";
pub(crate) const PCA_2011: &[u8] = b"Microsoft Windows Production PCA 2011";
/// Nummer des Security Directory unter den Datenverzeichnissen
const SECURITY_DIR: usize = 4;

/// Gefundene Zertifizierungsstellen im Signaturblock.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Signers {
    pub ca2023: bool,
    pub pca2011: bool,
}

impl Signers {
    pub fn describe(self) -> &'static str {
        match (self.ca2023, self.pca2011) {
            (true, false) => "Windows UEFI CA 2023",
            (false, true) => "Microsoft Windows Production PCA 2011",
            (true, true) => "Windows UEFI CA 2023 und Microsoft Windows Production PCA 2011",
            (false, false) => "keine der beiden Microsoft-Zertifizierungsstellen erkennbar",
        }
    }
}

fn u16_at(d: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(d.get(off..off + 2)?.try_into().ok()?))
}

fn u32_at(d: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(d.get(off..off + 4)?.try_into().ok()?))
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// Prüft eine PE-Datei (Puffer beginnt mit „MZ“). `None`: kein gültiger PE-Kopf.
/// Eine gültige PE-Datei ohne Signaturblock liefert `Signers::default()`.
pub fn pe_signers(pe: &[u8]) -> Option<Signers> {
    if !pe.starts_with(b"MZ") {
        return None;
    }
    let e = u32_at(pe, 0x3C)? as usize;
    if pe.get(e..e + 4)? != b"PE\0\0" {
        return None;
    }
    let opt_size = usize::from(u16_at(pe, e + 20)?);
    let opt = e + 24;
    // Lage von NumberOfRvaAndSizes und der Datenverzeichnisse im Optional Header
    let (count_off, dirs_off) = match u16_at(pe, opt)? {
        0x10B => (92, 96),   // PE32
        0x20B => (108, 112), // PE32+
        _ => return None,
    };
    let count = u32_at(pe, opt + count_off)? as usize;
    let entry = dirs_off + SECURITY_DIR * 8;
    if count <= SECURITY_DIR || entry + 8 > opt_size {
        // Kein Security Directory vorhanden → nicht signiert
        return Some(Signers::default());
    }
    // Beim Security Directory ist die Adresse ein Datei-Offset (keine RVA).
    let off = u32_at(pe, opt + entry)? as usize;
    let size = u32_at(pe, opt + entry + 4)? as usize;
    if size == 0 || off >= pe.len() {
        return Some(Signers::default());
    }
    let block = &pe[off..pe.len().min(off.saturating_add(size))];
    Some(Signers {
        ca2023: contains(block, CA_2023),
        pca2011: contains(block, PCA_2011),
    })
}

/// Prüft die erste eingebettete PE-Datei eines Abbilds (z. B. efisys.bin), die an einer
/// 512-Byte-Grenze beginnt und einen gültigen PE-Kopf hat.
pub fn embedded_pe_signers(image: &[u8]) -> Option<Signers> {
    (0..image.len())
        .step_by(512)
        .filter(|&start| image[start..].starts_with(b"MZ"))
        .find_map(|start| pe_signers(&image[start..]))
}

/// Liest eine Bootdatei: PE-Datei direkt, sonst (efisys*.bin) die erste eingebettete PE-Datei.
pub fn file_signers(path: &Path) -> Result<Option<Signers>> {
    let data =
        std::fs::read(path).with_context(|| format!("Kann {} nicht lesen", path.display()))?;
    Ok(pe_signers(&data).or_else(|| embedded_pe_signers(&data)))
}

/// Synthetische PE-Datei: DOS-Kopf, PE-Signatur, COFF-Kopf, Optional Header mit 16
/// Datenverzeichnissen und – falls `cert` nicht leer – einem Signaturblock am Dateiende.
#[cfg(test)]
fn test_pe_with(plus: bool, cert: &[u8]) -> Vec<u8> {
    let e = 0x80usize;
    let (magic, count_off, dirs_off) = if plus {
        (0x20Bu16, 108, 112)
    } else {
        (0x10Bu16, 92, 96)
    };
    let opt_size = dirs_off + 16 * 8;
    let opt = e + 24;
    let mut pe = vec![0u8; opt + opt_size + 64];
    pe[..2].copy_from_slice(b"MZ");
    pe[0x3C..0x40].copy_from_slice(&(e as u32).to_le_bytes());
    pe[e..e + 4].copy_from_slice(b"PE\0\0");
    pe[e + 20..e + 22].copy_from_slice(&(opt_size as u16).to_le_bytes());
    pe[opt..opt + 2].copy_from_slice(&magic.to_le_bytes());
    pe[opt + count_off..opt + count_off + 4].copy_from_slice(&16u32.to_le_bytes());
    if !cert.is_empty() {
        let off = pe.len();
        let entry = opt + dirs_off + SECURITY_DIR * 8;
        pe[entry..entry + 4].copy_from_slice(&(off as u32).to_le_bytes());
        pe[entry + 4..entry + 8].copy_from_slice(&(cert.len() as u32).to_le_bytes());
        pe.extend_from_slice(cert);
    }
    pe
}

#[cfg(test)]
fn cert(names: &[&[u8]]) -> Vec<u8> {
    let mut c = vec![0x30, 0x82, 0x01, 0x00];
    for n in names {
        c.extend_from_slice(b"\x13\x14");
        c.extend_from_slice(n);
        c.extend_from_slice(&[0xA0; 7]);
    }
    c
}

/// Synthetische, mit den Namen `issuers` „signierte“ PE-Datei für Tests anderer Module.
#[cfg(test)]
pub(crate) fn test_pe(plus: bool, issuers: &[&[u8]]) -> Vec<u8> {
    test_pe_with(plus, &cert(issuers))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_pe(plus: bool, cert: &[u8]) -> Vec<u8> {
        test_pe_with(plus, cert)
    }

    #[test]
    fn detects_issuers_pe32_and_pe32plus() {
        for plus in [false, true] {
            let only_2011 = make_pe(plus, &cert(&[PCA_2011]));
            assert_eq!(
                pe_signers(&only_2011),
                Some(Signers {
                    ca2023: false,
                    pca2011: true
                })
            );
            let only_2023 = make_pe(plus, &cert(&[CA_2023, b"Microsoft Corporation"]));
            assert_eq!(
                pe_signers(&only_2023),
                Some(Signers {
                    ca2023: true,
                    pca2011: false
                })
            );
            let both = make_pe(plus, &cert(&[PCA_2011, CA_2023]));
            assert_eq!(
                pe_signers(&both),
                Some(Signers {
                    ca2023: true,
                    pca2011: true
                })
            );
            let none = make_pe(plus, &cert(&[b"Andere CA"]));
            assert_eq!(pe_signers(&none), Some(Signers::default()));
            let unsigned = make_pe(plus, &[]);
            assert_eq!(pe_signers(&unsigned), Some(Signers::default()));
        }
    }

    #[test]
    fn name_outside_signature_block_does_not_count() {
        // Der Name steht im Programmcode, aber nicht im Signaturblock
        let mut pe = make_pe(true, &[]);
        pe.extend_from_slice(CA_2023);
        assert_eq!(pe_signers(&pe), Some(Signers::default()));
    }

    #[test]
    fn rejects_invalid_headers() {
        assert_eq!(pe_signers(b"MZ"), None);
        assert_eq!(pe_signers(&[0u8; 512]), None);
        let mut pe = make_pe(false, &cert(&[CA_2023]));
        pe[0x80] = b'X'; // PE-Signatur kaputt
        assert_eq!(pe_signers(&pe), None);
        let mut pe = make_pe(false, &cert(&[CA_2023]));
        pe[0x80 + 24] = 0x07; // unbekannter Magic-Wert
        assert_eq!(pe_signers(&pe), None);
        // e_lfanew zeigt hinter das Pufferende
        let mut pe = make_pe(false, &[]);
        pe[0x3C..0x40].copy_from_slice(&0xFFFF_0000u32.to_le_bytes());
        assert_eq!(pe_signers(&pe), None);
    }

    #[test]
    fn finds_first_embedded_pe_in_efisys_like_image() {
        // FAT-artiges Abbild: Bootsektor, Füllbytes, ein „MZ“ ohne PE-Kopf, dann zwei PE-Dateien
        let mut img = vec![0u8; 512];
        img[0] = 0xEB;
        img[510..512].copy_from_slice(&[0x55, 0xAA]);
        let mut junk = vec![0u8; 512];
        junk[..2].copy_from_slice(b"MZ");
        img.extend_from_slice(&junk);
        let first = make_pe(true, &cert(&[CA_2023]));
        img.extend_from_slice(&first);
        img.resize(img.len().div_ceil(512) * 512, 0);
        img.extend_from_slice(&make_pe(true, &cert(&[PCA_2011])));
        // „MZ“ außerhalb einer 512-Byte-Grenze wird ignoriert
        let mut shifted = vec![0u8; 100];
        shifted.extend_from_slice(&make_pe(false, &cert(&[PCA_2011])));

        assert_eq!(
            embedded_pe_signers(&img),
            Some(Signers {
                ca2023: true,
                pca2011: false
            })
        );
        assert_eq!(embedded_pe_signers(&shifted), None);
        assert_eq!(embedded_pe_signers(&[0u8; 2048]), None);
    }

    #[test]
    fn reads_files() {
        let dir = std::env::temp_dir().join(format!("secureboot-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let efi = dir.join("bootx64.efi");
        std::fs::write(&efi, make_pe(true, &cert(&[CA_2023]))).unwrap();
        let mut bin = vec![0u8; 1024];
        bin.extend_from_slice(&make_pe(true, &cert(&[PCA_2011])));
        let efisys = dir.join("efisys.bin");
        std::fs::write(&efisys, &bin).unwrap();
        assert!(file_signers(&efi).unwrap().unwrap().ca2023);
        assert!(file_signers(&efisys).unwrap().unwrap().pca2011);
        assert!(file_signers(&dir.join("fehlt.efi")).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn descriptions() {
        assert_eq!(
            Signers {
                ca2023: true,
                pca2011: false
            }
            .describe(),
            "Windows UEFI CA 2023"
        );
        assert!(
            Signers {
                ca2023: true,
                pca2011: true
            }
            .describe()
            .contains("und")
        );
    }
}
