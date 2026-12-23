//! Compiles `plugins.json` into the launcher's plugin registration list.
use std::{env, fs, path::Path};

mod manifest;

fn main() {
    println!("cargo::rerun-if-changed=plugins.json");
    println!("cargo::rerun-if-changed=build");
    let json = fs::read_to_string("plugins.json").expect("read plugins.json");
    let code = manifest::generate(&json).unwrap_or_else(|error| panic!("plugins.json: {error}"));
    let out = env::var_os("OUT_DIR").expect("OUT_DIR");
    fs::write(Path::new(&out).join("plugins.rs"), code).expect("write plugins.rs");
}
