fn main() {
    #[cfg(target_os = "windows")]
    {
        if std::env::var("PROFILE").as_deref() == Ok("release") {
            // Embed UAC requireAdministrator manifest directly via MSVC linker so
            // ProxySpot always has permission to create the Wintun adapter & SoftAP.
            println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
            println!(
                "cargo:rustc-link-arg=/MANIFESTUAC:level='requireAdministrator' uiAccess='false'"
            );
        }
    }
}
