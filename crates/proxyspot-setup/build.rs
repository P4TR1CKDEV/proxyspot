fn main() {
    println!("cargo:rerun-if-env-changed=PROXYSPOT_EMBED_EXE");
    println!("cargo:rustc-check-cfg=cfg(embedded_payload)");

    if let Ok(path) = std::env::var("PROXYSPOT_EMBED_EXE") {
        let p = std::path::Path::new(&path);
        if p.exists() {
            println!("cargo:rustc-cfg=embedded_payload");
            println!("cargo:rustc-env=PROXYSPOT_EMBED_PATH={}", p.display());
            println!("cargo:rerun-if-changed={}", p.display());
        }
    }

    #[cfg(target_os = "windows")]
    {
        if std::env::var("PROFILE").as_deref() == Ok("release") {
            println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
            println!(
                "cargo:rustc-link-arg=/MANIFESTUAC:level='requireAdministrator' uiAccess='false'"
            );
        }
    }
}
