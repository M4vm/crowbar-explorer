//! Puts the app icon (and the name Windows shows in Task Manager and file
//! properties) into `crowbar.exe`, so Explorer, shortcuts and the taskbar
//! show it. The window picks the right size from it too (`window_icon.rs`).
//!
//! Also lists the Material icons (`assets/material-icons/icons`) for
//! `src/material.rs` to embed, sorted by name.

fn main() -> std::io::Result<()> {
    material_icons()?;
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

/// Writes `material_icons.rs` into OUT_DIR: `static SVGS: &[(&str, &[u8])]`.
/// Runs at build time, so the app's no-disk-on-the-UI-thread rule does not
/// apply.
#[allow(clippy::disallowed_methods)]
fn material_icons() -> std::io::Result<()> {
    use std::fmt::Write as _;
    let dir = std::path::Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default())
        .join("../../assets/material-icons/icons");
    println!("cargo:rerun-if-changed={}", dir.display());
    let mut names: Vec<(String, std::path::PathBuf)> = std::fs::read_dir(&dir)?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "svg"))
        .filter_map(|p| Some((p.file_stem()?.to_str()?.to_owned(), p)))
        .collect();
    names.sort();
    let mut code = String::from("static SVGS: &[(&str, &[u8])] = &[\n");
    for (name, path) in &names {
        let path = path.canonicalize()?;
        let _ = writeln!(
            code,
            "    ({name:?}, include_bytes!({:?})),",
            path.display().to_string()
        );
    }
    code.push_str("];\n");
    let out = std::path::Path::new(&std::env::var("OUT_DIR").unwrap_or_default())
        .join("material_icons.rs");
    std::fs::write(out, code)
}

/// Must match `ICON_ID` in `src/window_icon.rs`.
const ICON_ID: &str = "1";
