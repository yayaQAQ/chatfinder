fn main() {
    // The App Store build must not carry the ChatGPT brand (see src/lib/brand.ts).
    // The same VITE_APP_STORE=1 that switches the frontend also gates the few
    // strings the backend sends to MCP clients, so the binary is clean too.
    println!("cargo:rerun-if-env-changed=VITE_APP_STORE");
    if std::env::var("VITE_APP_STORE").as_deref() == Ok("1") {
        println!("cargo:rustc-cfg=app_store");
    }
    println!("cargo:rustc-check-cfg=cfg(app_store)");
    tauri_build::build()
}
