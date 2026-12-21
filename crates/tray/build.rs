//! Bundles `ui/App.tsx` to bytecode, which `popup.rs` embeds, and writes the
//! editor's types of `nsh` to `ui/.nsh`.

use std::{env, fs, path::PathBuf};

use nsh_core::element::description::SetDescription;

fn main() {
    let dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let ui = dir.join("ui");
    for path in fs::read_dir(&ui)
        .unwrap()
        .map(|entry| entry.unwrap().path())
    {
        if !path.ends_with(".nsh") {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
    let manifest = dir.join("app.manifest");
    println!("cargo:rerun-if-changed={}", manifest.display());
    println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
    println!(
        "cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}",
        manifest.display()
    );

    let ui_sets = vec![SetDescription::from(nsh_base::registry())];
    for (path, contents) in nsh_js::type_definitions(&ui_sets) {
        let path = ui.join(".nsh/types").join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    let release = env::var("PROFILE").unwrap() == "release";
    let bundle = nsh_bundler::bundle(&nsh_bundler::BundleOptions {
        entry: ui.join("App.tsx"),
        minify: release,
        split: false,
        ui_sets: ui_sets.clone(),
        development: !release,
        ..Default::default()
    })
    .unwrap_or_else(|error| {
        eprintln!("{}", error.plain);
        std::process::exit(1)
    });
    let bytecode = nsh_js::compile_bytecode_with(&bundle.code, release, &ui_sets)
        .unwrap_or_else(|error| panic!("{}", error.message));
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::write(out.join("app.nshc"), bytecode).unwrap();
}
