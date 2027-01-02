//! The name of the program under test. The Blood version (`$LIGHTBULB_TEST_BIN`) is `bloodline`; the
//! Rust one is `lightbulb`. Its data folder, settings and addresses have the old name in both.
#![allow(dead_code)]
use std::path::{Path, PathBuf};

fn is_blood() -> bool {
    std::env::var_os("LIGHTBULB_TEST_BIN").is_some()
}

/// `text` as the program under test says it.
pub fn named(text: &str) -> String {
    if !is_blood() {
        return text.into();
    }
    text.replace(
        "company.thelightbulb.connect",
        "company.thelightbulb.bloodline",
    )
    .replace("lightbulb", "bloodline")
    .replace(".bloodline", ".lightbulb")
    .replace("thebloodline", "thelightbulb")
    .replace(
        "company.thelightbulb.lightbulb",
        "company.thelightbulb.bloodline",
    )
    .replace("Lightbulb", "Bloodline")
}

pub fn version() -> &'static str {
    if is_blood() {
        "0.12.0"
    } else {
        env!("CARGO_PKG_VERSION")
    }
}

/// Where it installs itself.
pub fn canonical(home: &Path) -> PathBuf {
    let rust = lightbulb::cli::canonical(home);
    let name = named(rust.file_name().unwrap().to_str().unwrap());
    rust.with_file_name(name)
}
