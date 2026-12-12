//! Puts the app icon (and the name Windows shows in Task Manager and file
//! properties) into `crowbar.exe`, so Explorer, shortcuts and the taskbar
//! show it. The window picks the right size from it too (`window_icon.rs`).

fn main() -> std::io::Result<()> {
    println!("cargo:rerun-if-changed=../../assets/crowbar.ico");
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon_with_id("../../assets/crowbar.ico", ICON_ID)
            .set("ProductName", "Crowbar Explorer")
            .set("FileDescription", "Crowbar Explorer");
        res.compile()?;
    }
    Ok(())
}

/// Must match `ICON_ID` in `src/window_icon.rs`.
const ICON_ID: &str = "1";
