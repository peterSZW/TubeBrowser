//! Small helpers for running and stopping external programs.

use std::{ffi::OsStr, path::Path, process::Command};

/// Builds a `Command` that never pops up a console window on Windows.
pub fn command(program: impl AsRef<OsStr>) -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Puts the child in its own process group so `kill_tree` can reach its
/// descendants (yt-dlp spawns ffmpeg and, in its bundled form, a second copy of
/// itself).
pub fn isolate(cmd: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(not(unix))]
    let _ = cmd;
}

/// Stops a process started through `isolate` together with everything it spawned.
pub fn kill_tree(pid: u32) {
    #[cfg(windows)]
    let result = command("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .output()
        .map(drop);
    #[cfg(unix)]
    let result = {
        // SAFETY: `kill` has no memory-safety preconditions. A negative pid
        // addresses the process group that `isolate` created.
        match unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGTERM) } {
            0 => Ok(()),
            _ => Err(std::io::Error::last_os_error()),
        }
    };
    if let Err(err) = result {
        eprintln!("failed to stop process {pid}: {err}");
    }
}

/// Shows `path` selected in Explorer / Finder.
pub fn reveal(path: &Path) {
    #[cfg(windows)]
    let result = {
        use std::os::windows::process::CommandExt;
        // Explorer needs the quotes inside the `/select,` argument, which the
        // standard argument quoting would not produce.
        Command::new("explorer")
            .raw_arg(format!("/select,\"{}\"", path.display()))
            .spawn()
    };
    #[cfg(not(windows))]
    let result = Command::new("open").arg("-R").arg(path).spawn();
    if let Err(err) = result {
        eprintln!("failed to reveal {}: {err}", path.display());
    }
}

/// Opens a folder in Explorer / Finder.
pub fn open_dir(dir: &Path) {
    let opener = if cfg!(windows) { "explorer" } else { "open" };
    if let Err(err) = Command::new(opener).arg(dir).spawn() {
        eprintln!("failed to open {}: {err}", dir.display());
    }
}
