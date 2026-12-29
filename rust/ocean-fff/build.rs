//! Puts Node's `fff_c.dll` beside the built server, where it is loaded from.

use std::{env, fs, path::PathBuf};

const LIBRARY: &str = "node_modules/.pnpm/@ff-labs+fff-bin-win32-x64@0.11.0/node_modules/@ff-labs/fff-bin-win32-x64/fff_c.dll";

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let (Ok(manifest), Ok(out)) = (env::var("CARGO_MANIFEST_DIR"), env::var("OUT_DIR")) else {
        return;
    };
    let source = PathBuf::from(manifest).join("../..").join(LIBRARY);
    // `OUT_DIR` is below `<target>/<profile>/build`, at a depth Cargo chooses.
    let Some(folder) = PathBuf::from(out)
        .ancestors()
        .find(|folder| folder.ends_with("build"))
        .and_then(|folder| folder.parent())
        .map(PathBuf::from)
    else {
        return;
    };
    let destination = folder.join("fff_c.dll");
    println!("cargo::rerun-if-changed={}", source.display());
    println!("cargo::rerun-if-changed={}", destination.display());
    // A running server holds the file, so an equal one is left alone.
    let copied = fs::read(&source).is_ok_and(|bytes| {
        fs::read(&destination).ok().as_ref() == Some(&bytes)
            || fs::write(&destination, bytes).is_ok()
    });
    if !copied {
        println!(
            "cargo::warning=fff_c.dll was not copied to {}; search will be unavailable",
            destination.display()
        );
    }
}
