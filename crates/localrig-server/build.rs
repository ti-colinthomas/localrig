//! Ensure the embedded-frontend folder exists before rust-embed expands.
//!
//! On a fresh checkout `frontend/dist/` is gitignored and unbuilt;
//! rust-embed fails compilation if the folder is missing. Creating an
//! empty placeholder here lets `cargo run` work before the first
//! `npm run build` (the server then serves a 503 telling you to build).

use std::fs;
use std::path::PathBuf;

fn main() {
    let dist = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../frontend/dist");
    if !dist.exists() {
        fs::create_dir_all(&dist).expect("create frontend/dist placeholder");
        fs::write(dist.join(".gitkeep"), b"").expect("write frontend/dist/.gitkeep");
    }
    println!("cargo:rerun-if-changed={}", dist.display());
}
