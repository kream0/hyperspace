//! On macOS the client carries its own Info.plist (in the `__TEXT,__info_plist`
//! section, as an app bundle would have it): macOS needs its text to ask for
//! the microphone when the client is not started by a terminal app.

use std::env;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=Info.plist");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    let plist = format!("{}/Info.plist", env::var("CARGO_MANIFEST_DIR").expect("set by cargo"));
    // One linker argument each, so the path is taken whole.
    for arg in ["-sectcreate", "__TEXT", "__info_plist", &plist] {
        println!("cargo:rustc-link-arg-bins=-Xlinker");
        println!("cargo:rustc-link-arg-bins={arg}");
    }
}
