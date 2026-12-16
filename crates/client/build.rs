//! On macOS the client carries its own Info.plist (in the `__TEXT,__info_plist`
//! section, as an app bundle would have it): macOS needs its text to ask for
//! the microphone when the client is not started by a terminal app. And the
//! calls that start the microphone's capture are made from Objective-C
//! (src/mac/tap.m), where an exception of AVAudioEngine's can be caught.

use std::env;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=Info.plist");
    println!("cargo:rerun-if-changed=src/mac/tap.m");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    let plist = format!("{}/Info.plist", env::var("CARGO_MANIFEST_DIR").expect("set by cargo"));
    // One linker argument each, so the path is taken whole.
    for arg in ["-sectcreate", "__TEXT", "__info_plist", &plist] {
        println!("cargo:rustc-link-arg-bins=-Xlinker");
        println!("cargo:rustc-link-arg-bins={arg}");
    }
    // Compiling tap.m takes Apple's SDK, which only a Mac has. From another
    // system the Mac client is only checked (`cargo check`), which links
    // nothing; a build would stop at the link, short of tap.m's calls.
    if env::var("HOST").is_ok_and(|host| host.contains("apple-darwin")) {
        objc();
    }
}

/// Compiles src/mac/tap.m, without ARC: it says itself who owns what.
fn objc() {
    cc::Build::new().file("src/mac/tap.m").flag("-fobjc-exceptions").flag("-fno-objc-arc").compile("hyperspace_tap");
    println!("cargo:rustc-link-lib=framework=Foundation");
}
