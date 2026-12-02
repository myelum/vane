//! Embeds `assets/vane.ico` into the Windows executable.
//!
//! On `x86_64-pc-windows-msvc` the icon is compiled to a `.res` by the pure-Rust writer in
//! `build/icon_res.rs` and handed to `link.exe`, which gives the binary its Explorer, taskbar,
//! Alt+Tab and tray icon (resource id 1). Every other target, including the Linux-hosted
//! cross-clippy run that never links, only registers the rebuild triggers.

use std::error::Error;
use std::io::{self, Write};
use std::path::PathBuf;
use std::{env, fs};

#[path = "build/icon_res.rs"]
mod icon_res;

fn main() -> Result<(), Box<dyn Error>> {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR")?);
    let icon = manifest_dir.join("../../assets/vane.ico");
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "cargo:rerun-if-changed=build.rs")?;
    writeln!(stdout, "cargo:rerun-if-changed=build/icon_res.rs")?;
    writeln!(stdout, "cargo:rerun-if-changed={}", icon.display())?;

    let windows_msvc = env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "windows")
        && env::var("CARGO_CFG_TARGET_ENV").is_ok_and(|abi| abi == "msvc");
    if !windows_msvc {
        return Ok(());
    }

    let resource = icon_res::build_res(&fs::read(&icon)?)?;
    let out = PathBuf::from(env::var("OUT_DIR")?).join("vane-icon.res");
    fs::write(&out, resource)?;
    writeln!(stdout, "cargo:rustc-link-arg-bins={}", out.display())?;
    Ok(())
}
