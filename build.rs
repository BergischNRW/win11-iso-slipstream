//! Windows-Ressourcen: Manifest mit Administratorrechten (DISM braucht sie), Programm-Icon und Versionsangaben.

use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if env::var_os("CARGO_CFG_WINDOWS").is_none() {
        return;
    }

    use embed_manifest::manifest::ExecutionLevel;
    use embed_manifest::{embed_manifest, new_manifest};
    embed_manifest(
        new_manifest("Win11IsoSlipstream")
            .requested_execution_level(ExecutionLevel::RequireAdministrator),
    )
    .expect("Manifest konnte nicht eingebettet werden");

    let root = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let icon = root.join("assets").join("icon.ico");
    let version = env::var("CARGO_PKG_VERSION").unwrap();
    let mut nums: Vec<u16> = version
        .split(['.', '-', '+'])
        .take(3)
        .map(|p| p.parse().unwrap_or(0))
        .collect();
    nums.resize(4, 0);
    let numeric = nums
        .iter()
        .map(u16::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let rc = format!(
        r#"#pragma code_page(65001)
1 ICON "{icon}"

1 VERSIONINFO
FILEVERSION {numeric}
PRODUCTVERSION {numeric}
FILEOS 0x40004
FILETYPE 0x1
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040704B0"
    BEGIN
      VALUE "FileDescription", "Win11 ISO Slipstream"
      VALUE "ProductName", "Win11 ISO Slipstream"
      VALUE "FileVersion", "{version}"
      VALUE "ProductVersion", "{version}"
      VALUE "OriginalFilename", "win11-iso-slipstream.exe"
      VALUE "LegalCopyright", "Apache License 2.0"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x0407, 1200
  END
END
"#,
        icon = icon.display().to_string().replace('\\', "/"),
    );
    let out = PathBuf::from(env::var("OUT_DIR").unwrap()).join("app.rc");
    fs::write(&out, rc).expect("app.rc konnte nicht geschrieben werden");
    embed_resource::compile(&out, embed_resource::NONE)
        .manifest_required()
        .expect("Icon/Versionsangaben konnten nicht eingebettet werden");
}
