//! Embeds the icon and product name into the Windows .exe (Explorer, taskbar, installer).

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    #[cfg(windows)]
    {
        if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
            let mut res = winresource::WindowsResource::new();
            res.set_icon("assets/icon.ico")
                .set("ProductName", "RustDB Studio")
                .set("FileDescription", "RustDB Studio - database manager");
            // A missing resource compiler shouldn't stop the build; the app just has no embedded icon.
            if let Err(e) = res.compile() {
                println!("cargo:warning=icon not embedded in the .exe: {e}");
            }
        }
    }
}
