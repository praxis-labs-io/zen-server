// Modified by Praxis Labs.
fn main() {
    println!("cargo:rerun-if-changed=../../distribution/macos-Info.plist");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    let setting = |var: &str, default: &str| {
        println!("cargo:rerun-if-env-changed={var}");
        std::env::var(var).unwrap_or_else(|_| default.into())
    };
    let plist = include_str!("../../distribution/macos-Info.plist")
        .replace("@VERSION@", &std::env::var("CARGO_PKG_VERSION").unwrap())
        .replace("@BUNDLE_ID@", &setting("HC_BUNDLE_ID", "dev.herdr.core"))
        .replace("@BUNDLE_NAME@", &setting("HC_BUNDLE_NAME", "Herdr Core"))
        .replace("@EXECUTABLE@", &setting("HC_EXECUTABLE", "herdr-core"))
        .replace("@PRODUCT@", &setting("HC_PRODUCT", "Herdr"));
    let path = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("Info.plist");
    std::fs::write(&path, plist).unwrap();
    // Separate arguments preserve paths containing spaces.
    for arg in ["-sectcreate", "__TEXT", "__info_plist"] {
        println!("cargo:rustc-link-arg-bin=herdr-core=-Wl,{arg}");
    }
    println!("cargo:rustc-link-arg-bin=herdr-core={}", path.display());
}
