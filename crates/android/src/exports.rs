//! The functions Kotlin's `io.github.kream0.hyperspace.Native` calls. None of
//! them panics or leaves a Java exception pending.

use crate::common;
use crate::logcat;
use crate::run;
use hyperspace_proto::input::InputEvent;
use jni::objects::{JClass, JObject, JString};
use jni::sys::{jboolean, jint, jlong, jstring, JNI_FALSE, JNI_TRUE};
use jni::JNIEnv;
use std::path::PathBuf;

fn clear_exception(env: &mut JNIEnv) {
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_describe();
        let _ = env.exception_clear();
    }
}

/// A Java string, or None (null, or not readable).
fn text(env: &mut JNIEnv, s: &JString) -> Option<String> {
    if s.is_null() {
        return None;
    }
    let out = env.get_string(s).map(String::from).ok();
    clear_exception(env);
    out
}

/// The app's settings folder; None when Kotlin gave none.
fn dir(env: &mut JNIEnv, s: &JString) -> Option<PathBuf> {
    text(env, s).filter(|d| !d.is_empty()).map(PathBuf::from)
}

/// A new Java string, or null if it cannot be made.
fn java_string(env: &mut JNIEnv, s: &str) -> jstring {
    match env.new_string(s) {
        Ok(j) => j.into_raw(),
        Err(_) => {
            clear_exception(env);
            std::ptr::null_mut()
        }
    }
}

fn input(handle: jlong, event: InputEvent) {
    if let Some(tx) = run::input(handle) {
        tx.send(event);
    }
}

#[no_mangle]
pub extern "system" fn Java_io_github_kream0_hyperspace_Native_version<'l>(
    mut env: JNIEnv<'l>,
    _class: JClass<'l>,
) -> jstring {
    java_string(&mut env, env!("CARGO_PKG_VERSION"))
}

#[no_mangle]
pub extern "system" fn Java_io_github_kream0_hyperspace_Native_pairingSaved<'l>(
    mut env: JNIEnv<'l>,
    _class: JClass<'l>,
    config_dir: JString<'l>,
) -> jboolean {
    match dir(&mut env, &config_dir) {
        Some(d) if common::pairing_saved(&d) => JNI_TRUE,
        _ => JNI_FALSE,
    }
}

#[no_mangle]
pub extern "system" fn Java_io_github_kream0_hyperspace_Native_savePairing<'l>(
    mut env: JNIEnv<'l>,
    _class: JClass<'l>,
    config_dir: JString<'l>,
    pairing: JString<'l>,
) -> jstring {
    // The answer never quotes what was typed.
    let answer = match (dir(&mut env, &config_dir), text(&mut env, &pairing)) {
        (None, _) => common::CANNOT_SAVE,
        (_, None) => common::CANNOT_READ,
        (Some(d), Some(p)) => match common::save_pairing(&d, &p) {
            Ok(()) => "",
            Err(why) => why,
        },
    };
    java_string(&mut env, answer)
}

#[no_mangle]
pub extern "system" fn Java_io_github_kream0_hyperspace_Native_forgetPairing<'l>(
    mut env: JNIEnv<'l>,
    _class: JClass<'l>,
    config_dir: JString<'l>,
) {
    let Some(d) = dir(&mut env, &config_dir) else {
        logcat::warn("the pairing was not forgotten: no settings folder");
        return;
    };
    if let Err(e) = common::forget_pairing(&d) {
        logcat::warn(&format!("the pairing could not be forgotten: {e}"));
    }
}

#[no_mangle]
pub extern "system" fn Java_io_github_kream0_hyperspace_Native_start<'l>(
    mut env: JNIEnv<'l>,
    _class: JClass<'l>,
    config_dir: JString<'l>,
    fps: jint,
    bitrate_kbps: jint,
    listener: JObject<'l>,
) -> jlong {
    run::set_vm(&env);
    logcat::capture_stderr();
    let d = dir(&mut env, &config_dir);
    run::start(
        &mut env,
        d,
        common::fps(fps),
        common::bitrate_kbps(bitrate_kbps),
        &listener,
    )
}

#[no_mangle]
pub extern "system" fn Java_io_github_kream0_hyperspace_Native_stop<'l>(
    _env: JNIEnv<'l>,
    _class: JClass<'l>,
    handle: jlong,
) {
    run::stop(handle);
}

#[no_mangle]
pub extern "system" fn Java_io_github_kream0_hyperspace_Native_mouseAbs<'l>(
    _env: JNIEnv<'l>,
    _class: JClass<'l>,
    handle: jlong,
    x: jint,
    y: jint,
) {
    input(
        handle,
        InputEvent::MouseAbs {
            x: common::abs_coord(x),
            y: common::abs_coord(y),
        },
    );
}

#[no_mangle]
pub extern "system" fn Java_io_github_kream0_hyperspace_Native_mouseRel<'l>(
    _env: JNIEnv<'l>,
    _class: JClass<'l>,
    handle: jlong,
    dx: jint,
    dy: jint,
) {
    input(
        handle,
        InputEvent::MouseRel {
            dx: common::rel_amount(dx),
            dy: common::rel_amount(dy),
        },
    );
}

#[no_mangle]
pub extern "system" fn Java_io_github_kream0_hyperspace_Native_button<'l>(
    _env: JNIEnv<'l>,
    _class: JClass<'l>,
    handle: jlong,
    button: jint,
    down: jboolean,
) {
    // A button the protocol has no number for is ignored.
    if let Ok(button) = u8::try_from(button) {
        input(
            handle,
            InputEvent::Button {
                button,
                down: down != JNI_FALSE,
            },
        );
    }
}

#[no_mangle]
pub extern "system" fn Java_io_github_kream0_hyperspace_Native_wheel<'l>(
    _env: JNIEnv<'l>,
    _class: JClass<'l>,
    handle: jlong,
    dx: jint,
    dy: jint,
) {
    input(
        handle,
        InputEvent::Wheel {
            dx: common::rel_amount(dx),
            dy: common::rel_amount(dy),
        },
    );
}

#[no_mangle]
pub extern "system" fn Java_io_github_kream0_hyperspace_Native_key<'l>(
    _env: JNIEnv<'l>,
    _class: JClass<'l>,
    handle: jlong,
    scancode: jint,
    down: jboolean,
) {
    if let Ok(scancode) = u16::try_from(scancode) {
        input(
            handle,
            InputEvent::Key {
                scancode,
                down: down != JNI_FALSE,
            },
        );
    }
}
