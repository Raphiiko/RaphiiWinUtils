//! Bundles `ui/App.tsx`, which `main.rs` embeds.

use std::{env, fs, path::PathBuf};

fn main() {
    let dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let manifest = dir.join("../tray/app.manifest");
    println!("cargo:rerun-if-changed={}", manifest.display());
    println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
    println!("cargo:rustc-link-arg=/MANIFESTINPUT:{}", manifest.display());

    let release = env::var("PROFILE").unwrap() == "release";
    let bundle = nsh_bundler::bundle(&nsh_bundler::BundleOptions {
        entry: dir.join("ui/App.tsx"),
        minify: release,
        development: !release,
        split: false,
        ..Default::default()
    })
    .unwrap_or_else(|error| panic!("{}", error.plain));
    for file in &bundle.watch_files {
        println!("cargo:rerun-if-changed={}", file.display());
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::write(out.join("overlay.js"), bundle.code).unwrap();
}
