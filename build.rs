// Embeds the app icon in the Windows .exe (needs windres, from MinGW-w64 when cross-compiling).
fn main() {
    println!("cargo:rerun-if-changed=brand/corammeet_icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        if std::env::var("HOST").map(|h| !h.contains("windows")).unwrap_or(false) {
            res.set_windres_path("x86_64-w64-mingw32-windres").set_ar_path("x86_64-w64-mingw32-ar");
        }
        res.set_icon("brand/corammeet_icon.ico");
        res.set("ProductName", "CoramMeet");
        res.set("FileDescription", "CoramMeet video meetings");
        if let Err(e) = res.compile() {
            println!("cargo:warning=no icon in the .exe: {e}");
        }
    }
}
