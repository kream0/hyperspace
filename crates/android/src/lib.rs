//! The hyperspace client as a library for the Android app, called from Kotlin
//! through JNI. The interface is in docs/android-jni.md.
//!
//! On every other system this is an empty library. The part that does not
//! depend on Android (`common`) is also built for the unit tests, which run on
//! the development machine.

#[cfg(any(target_os = "android", test))]
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
mod common;

// The desktop client's connect and session code, compiled in as it is: the
// two files refer to each other as `crate::session` and `crate::relay`.
#[cfg(target_os = "android")]
#[allow(dead_code)]
#[path = "../../client/src/session.rs"]
mod session;

#[cfg(target_os = "android")]
#[allow(dead_code)]
#[path = "../../client/src/relay.rs"]
mod relay;

#[cfg(target_os = "android")]
mod exports;
#[cfg(target_os = "android")]
mod logcat;
#[cfg(target_os = "android")]
mod run;
