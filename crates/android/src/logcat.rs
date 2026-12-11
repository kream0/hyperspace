//! The client's log on Android. The shared code writes its log lines to
//! stderr, which an app does not show anywhere: at the first `start`, stderr
//! becomes a pipe, and a thread reads it line by line, writes each line to
//! logcat (tag `hyperspace`) and passes it to the listener of the latest run.
//!
//! Nothing here writes to stderr: the reading thread would be reading itself.

use crate::common::LineSplitter;
use crate::run;
use std::ffi::{c_char, c_int, CString};
use std::sync::Once;

const TAG: &std::ffi::CStr = c"hyperspace";
const INFO: c_int = 4;
const WARN: c_int = 5;
const ERROR: c_int = 6;

#[link(name = "log")]
extern "C" {
    fn __android_log_write(prio: c_int, tag: *const c_char, text: *const c_char) -> c_int;
}

fn write(prio: c_int, line: &str) {
    let text = CString::new(line.replace('\0', " ")).unwrap_or_default();
    // SAFETY: both are NUL-terminated strings that outlive the call.
    unsafe {
        __android_log_write(prio, TAG.as_ptr(), text.as_ptr());
    }
}

/// A line straight to logcat, for what cannot go through stderr.
pub fn warn(line: &str) {
    write(WARN, line);
}

/// Sends stderr to logcat and to the listener, once for the life of the
/// process. If the pipe or the thread cannot be made, stderr stays as it was.
/// A panic's message and place go straight to logcat: through the pipe they
/// would be lost, as the library aborts at once.
pub fn capture_stderr() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        std::panic::set_hook(Box::new(|info| {
            let payload = info.payload();
            let what = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("(no message)");
            let at = info
                .location()
                .map(|l| format!(" at {}:{}", l.file(), l.line()))
                .unwrap_or_default();
            write(ERROR, &format!("panic: {what}{at}"));
        }));
        if let Err(what) = redirect() {
            warn(&format!("the client's log is not shown: {what}"));
        }
    });
}

fn redirect() -> Result<(), String> {
    let mut fds = [0 as c_int; 2];
    // SAFETY: `fds` has room for the two descriptors pipe2 writes.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(format!("no pipe ({})", std::io::Error::last_os_error()));
    }
    let [read_end, write_end] = fds;
    // The stderr the process had, put back if the reading thread ever stops,
    // so that writers are never left with a pipe nobody reads.
    // SAFETY: plain descriptor calls on descriptors this function owns.
    let saved = unsafe { libc::fcntl(2, libc::F_DUPFD_CLOEXEC, 3) };
    let reader = std::thread::Builder::new()
        .name("hyperspace-log".into())
        .spawn(move || read_lines(read_end, saved));
    if let Err(e) = reader {
        // SAFETY: as above; nothing else uses these descriptors.
        unsafe {
            libc::close(read_end);
            libc::close(write_end);
            if saved >= 0 {
                libc::close(saved);
            }
        }
        return Err(format!("no thread to read it ({e})"));
    }
    // SAFETY: as above. From here on the pipe's write end is fd 2.
    unsafe {
        let moved = libc::dup2(write_end, 2);
        libc::close(write_end);
        if moved < 0 {
            // The reading thread sees the end of the pipe and stops.
            return Err(format!(
                "stderr could not be moved ({})",
                std::io::Error::last_os_error()
            ));
        }
    }
    Ok(())
}

fn read_lines(fd: c_int, saved: c_int) {
    let mut env = run::vm().and_then(|vm| vm.attach_current_thread_as_daemon().ok());
    let mut lines = LineSplitter::default();
    let mut buf = [0u8; 4096];
    loop {
        // SAFETY: `buf` is valid for `buf.len()` bytes; `fd` is the pipe's read end.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        let Ok(n @ 1..) = usize::try_from(n) else {
            break;
        };
        for line in lines.push(&buf[..n]) {
            pass_on(env.as_mut(), &line);
        }
    }
    if let Some(line) = lines.finish() {
        pass_on(env.as_mut(), &line);
    }
    // SAFETY: descriptor calls on the descriptors this thread was given.
    unsafe {
        if saved >= 0 {
            libc::dup2(saved, 2);
            libc::close(saved);
        }
        libc::close(fd);
    }
    warn("the client's log stopped");
}

fn pass_on(env: Option<&mut jni::JNIEnv<'static>>, line: &str) {
    write(INFO, line);
    if let Some(env) = env {
        run::log_line(env, line);
    }
}
