//! Removes temporary files when a build fails or is interrupted (Ctrl-C or SIGTERM), so no downloads or partial
//! archives are left behind.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

static PATHS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Blocks SIGINT and SIGTERM in this thread and the threads it starts later, and starts a thread that removes the
/// registered paths and exits when either arrives. Call before starting other threads.
pub fn install() {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGINT);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        std::thread::spawn(move || {
            let mut sig = 0;
            libc::sigwait(&set, &mut sig);
            eprintln!();
            remove_all();
            eprintln!("interrupted");
            std::process::exit(128 + sig);
        });
    }
}

/// Removes `path` (a file or a directory) if the process fails or is interrupted before [`release`].
pub fn register(path: &Path) {
    PATHS.lock().unwrap().push(path.to_path_buf());
}

/// Stops tracking `path`, which the caller keeps or has removed.
pub fn release(path: &Path) {
    PATHS.lock().unwrap().retain(|p| p != path);
}

pub fn remove_all() {
    let paths = std::mem::take(&mut *PATHS.lock().unwrap());
    for p in paths {
        let _ = if p.is_dir() { std::fs::remove_dir_all(&p) } else { std::fs::remove_file(&p) };
    }
}
