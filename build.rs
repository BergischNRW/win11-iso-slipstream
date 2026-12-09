//! Bettet unter Windows ein Manifest ein, das Administratorrechte anfordert (DISM braucht sie).

fn main() {
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        use embed_manifest::manifest::ExecutionLevel;
        use embed_manifest::{embed_manifest, new_manifest};
        embed_manifest(
            new_manifest("Win11IsoSlipstream")
                .requested_execution_level(ExecutionLevel::RequireAdministrator),
        )
        .expect("Manifest konnte nicht eingebettet werden");
    }
    println!("cargo:rerun-if-changed=build.rs");
}
