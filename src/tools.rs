//! Locates the external programs the downloader depends on and installs the
//! missing ones into the app's private `bin` directory.
//!
//! * `yt-dlp` does the actual extraction and download.
//! * `deno` is the JavaScript runtime yt-dlp needs to solve YouTube's player
//!   challenges; without one most formats are unavailable.
//! * `ffmpeg` merges the separate video and audio streams YouTube serves for
//!   anything above 360p.

use std::{
    env, fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::Stdio,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant, SystemTime},
};

use crate::proc;

const EXE: &str = env::consts::EXE_SUFFIX;

/// How often the managed yt-dlp looks for a newer release. YouTube changes
/// often enough that a stale yt-dlp stops working within weeks.
const UPDATE_INTERVAL: Duration = Duration::from_secs(3 * 24 * 60 * 60);
const UPDATE_TIMEOUT: Duration = Duration::from_secs(90);

/// A partial download older than this may belong to a previous release of the
/// same "latest" URL, so it is discarded rather than resumed.
const PART_MAX_AGE: Duration = Duration::from_secs(60 * 60);
const MAX_STALLED_ATTEMPTS: u32 = 6;

pub struct Tools {
    pub ytdlp: PathBuf,
    pub deno: PathBuf,
    /// Directory containing `ffmpeg`, or `None` when it is not available.
    pub ffmpeg_dir: Option<PathBuf>,
}

#[derive(Debug)]
pub enum Error {
    Canceled,
    Failed(String),
}

impl From<String> for Error {
    fn from(message: String) -> Self {
        Error::Failed(message)
    }
}

/// Receives a status line and, when known, a completion percentage.
pub type Progress<'a> = &'a dyn Fn(String, Option<f32>);

/// Makes sure every tool is present, downloading what is missing.
pub fn ensure(bin: &Path, cancel: &AtomicBool, progress: Progress) -> Result<Tools, Error> {
    fs::create_dir_all(bin).map_err(|e| format!("无法创建目录 {}：{e}", bin.display()))?;
    Ok(Tools {
        ytdlp: ensure_ytdlp(bin, cancel, progress)?,
        deno: ensure_deno(bin, cancel, progress)?,
        ffmpeg_dir: ensure_ffmpeg(bin, cancel, progress)?,
    })
}

fn ensure_ytdlp(bin: &Path, cancel: &AtomicBool, progress: Progress) -> Result<PathBuf, Error> {
    let managed = bin.join(format!("yt-dlp{EXE}"));
    let stamp = bin.join(".yt-dlp-update-check");

    if managed.is_file() {
        update_ytdlp(&managed, &stamp, cancel, progress)?;
        if managed.is_file() {
            return Ok(managed);
        }
    } else if let Some(found) = find_in_path("yt-dlp") {
        return Ok(found);
    }

    let asset = if cfg!(windows) { "yt-dlp.exe" } else { "yt-dlp_macos" };
    let url = format!("https://github.com/yt-dlp/yt-dlp/releases/latest/download/{asset}");
    fetch(&url, &managed, "yt-dlp", cancel, progress)?;
    progress("正在安装 yt-dlp…".into(), None);
    make_executable(&managed);
    if !runs(&managed, "--version") {
        let _ = fs::remove_file(&managed);
        return Err("下载的 yt-dlp 无法运行".to_string().into());
    }
    touch(&stamp);
    Ok(managed)
}

/// Lets a managed yt-dlp update itself, at most once per `UPDATE_INTERVAL`.
/// Failing to update is not an error: the installed version is still usable.
fn update_ytdlp(
    ytdlp: &Path,
    stamp: &Path,
    cancel: &AtomicBool,
    progress: Progress,
) -> Result<(), Error> {
    let checked_recently = fs::metadata(stamp)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|at| SystemTime::now().duration_since(at).ok())
        .is_some_and(|age| age < UPDATE_INTERVAL);
    if checked_recently {
        return Ok(());
    }
    touch(stamp);
    progress("正在检查 yt-dlp 更新…".into(), None);

    let mut cmd = proc::command(ytdlp);
    cmd.arg("--update")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    proc::isolate(&mut cmd);
    let Ok(mut child) = cmd.spawn() else {
        return Ok(());
    };
    let started = Instant::now();
    loop {
        if matches!(child.try_wait(), Ok(Some(_)) | Err(_)) {
            return Ok(());
        }
        let canceled = cancel.load(Ordering::Relaxed);
        if canceled || started.elapsed() > UPDATE_TIMEOUT {
            proc::kill_tree(child.id());
            let _ = child.wait();
            return if canceled { Err(Error::Canceled) } else { Ok(()) };
        }
        thread::sleep(Duration::from_millis(200));
    }
}

fn ensure_deno(bin: &Path, cancel: &AtomicBool, progress: Progress) -> Result<PathBuf, Error> {
    let name = format!("deno{EXE}");
    let managed = bin.join(&name);
    if managed.is_file() {
        return Ok(managed);
    }
    if let Some(found) = find_in_path("deno") {
        return Ok(found);
    }

    let target = match (env::consts::OS, env::consts::ARCH) {
        ("windows", "aarch64") => "aarch64-pc-windows-msvc",
        ("windows", _) => "x86_64-pc-windows-msvc",
        (_, "aarch64") => "aarch64-apple-darwin",
        _ => "x86_64-apple-darwin",
    };
    let url = format!("https://github.com/denoland/deno/releases/latest/download/deno-{target}.zip");
    let archive = bin.join("deno.zip");
    fetch(&url, &archive, "deno", cancel, progress)?;

    progress("正在解压 deno…".into(), None);
    let staging = bin.join("deno.extract");
    let extracted = unzip(&archive, &staging, &|entry| (entry == name).then(|| name.clone()));
    let _ = fs::remove_file(&archive);
    let installed = extracted.and_then(|_| {
        fs::rename(staging.join(&name), &managed).map_err(|e| format!("安装 deno 失败：{e}"))
    });
    let _ = fs::remove_dir_all(&staging);
    installed?;

    make_executable(&managed);
    if !runs(&managed, "--version") {
        let _ = fs::remove_file(&managed);
        return Err("下载的 deno 无法运行".to_string().into());
    }
    Ok(managed)
}

fn ensure_ffmpeg(
    bin: &Path,
    cancel: &AtomicBool,
    progress: Progress,
) -> Result<Option<PathBuf>, Error> {
    let name = format!("ffmpeg{EXE}");
    let managed = bin.join("ffmpeg");
    // Written last, so a directory left half-extracted by a crash or a full
    // disk is never mistaken for a working install.
    let marker = managed.join(".installed");
    if marker.is_file() && managed.join(&name).is_file() {
        return Ok(Some(managed));
    }
    if let Some(found) = find_in_path("ffmpeg") {
        return Ok(found.parent().map(Path::to_path_buf));
    }
    if !cfg!(windows) {
        // There is no official static ffmpeg build for macOS to fetch; the
        // downloader falls back to single-file formats and says so.
        return Ok(None);
    }

    // The "shared" build is less than half the size of the static one.
    let url = "https://github.com/yt-dlp/FFmpeg-Builds/releases/download/latest/\
               ffmpeg-master-latest-win64-gpl-shared.zip";
    let archive = bin.join("ffmpeg.zip");
    fetch(url, &archive, "ffmpeg", cancel, progress)?;

    // Extracted straight into its final place rather than staged and renamed:
    // Windows refuses to rename a directory while any file in it is open, and
    // freshly written DLLs often still are (antivirus scans, for one).
    progress("正在解压 ffmpeg…".into(), None);
    let extracted = unzip(&archive, &managed, &|entry| {
        let (dir, file) = entry.rsplit_once('/')?;
        let wanted = dir.ends_with("/bin") && !file.is_empty() && !file.starts_with("ffplay");
        wanted.then(|| file.to_string())
    });
    let _ = fs::remove_file(&archive);
    let installed = extracted.and_then(|_| {
        if !runs(&managed.join(&name), "-version") {
            return Err("下载的 ffmpeg 无法运行".to_string());
        }
        fs::write(&marker, b"").map_err(|e| format!("安装 ffmpeg 失败：{e}"))
    });
    if installed.is_err() {
        let _ = fs::remove_dir_all(&managed);
    }
    installed?;
    Ok(Some(managed))
}

/// Searches `PATH`, plus the Homebrew locations that GUI apps on macOS do not
/// inherit from the shell.
fn find_in_path(program: &str) -> Option<PathBuf> {
    let file = format!("{program}{EXE}");
    let path = env::var_os("PATH").unwrap_or_default();
    let extra: &[&str] = if cfg!(target_os = "macos") {
        &["/opt/homebrew/bin", "/usr/local/bin"]
    } else {
        &[]
    };
    env::split_paths(&path)
        .chain(extra.iter().map(PathBuf::from))
        .map(|dir| dir.join(&file))
        .find(|candidate| candidate.is_file())
}

fn runs(program: &Path, arg: &str) -> bool {
    proc::command(program)
        .arg(arg)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn touch(path: &Path) {
    let _ = fs::write(path, b"");
}

fn make_executable(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o755));
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Extracts the archive entries for which `select` returns a file name into
/// `dest`. Only the returned bare file name is used, so entries cannot escape
/// `dest`.
fn unzip(
    archive: &Path,
    dest: &Path,
    select: &dyn Fn(&str) -> Option<String>,
) -> Result<(), String> {
    let run = || -> Result<usize, Box<dyn std::error::Error>> {
        let _ = fs::remove_dir_all(dest);
        fs::create_dir_all(dest)?;
        let mut zip = zip::ZipArchive::new(fs::File::open(archive)?)?;
        let mut count = 0;
        for index in 0..zip.len() {
            let mut entry = zip.by_index(index)?;
            let Some(file_name) = select(&entry.name()?) else {
                continue;
            };
            let file_name = Path::new(&file_name)
                .file_name()
                .ok_or("invalid entry name")?
                .to_owned();
            let mut out = fs::File::create(dest.join(file_name))?;
            io::copy(&mut entry, &mut out)?;
            count += 1;
        }
        Ok(count)
    };
    match run() {
        Ok(0) => Err("压缩包里没有找到需要的文件".into()),
        Ok(_) => Ok(()),
        Err(err) => Err(format!("解压失败：{err}")),
    }
}

enum Attempt {
    Done,
    /// The transfer broke off; worth another try. `progressed` tells whether
    /// any new bytes arrived.
    Interrupted { reason: String, progressed: bool },
}

/// Downloads `url` to `dest`, resuming across dropped connections.
fn fetch(
    url: &str,
    dest: &Path,
    label: &str,
    cancel: &AtomicBool,
    progress: Progress,
) -> Result<(), Error> {
    let part = PathBuf::from(format!("{}.part", dest.display()));
    let part_is_stale = fs::metadata(&part)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|at| SystemTime::now().duration_since(at).ok())
        .is_none_or(|age| age > PART_MAX_AGE);
    if part_is_stale {
        let _ = fs::remove_file(&part);
    }

    let agent = http_agent();
    let mut stalled = 0;
    loop {
        match fetch_attempt(&agent, url, &part, label, cancel, progress)? {
            Attempt::Done => break,
            Attempt::Interrupted { reason, progressed } => {
                stalled = if progressed { 0 } else { stalled + 1 };
                if stalled >= MAX_STALLED_ATTEMPTS {
                    return Err(format!("下载 {label} 失败：{reason}").into());
                }
                progress(format!("下载 {label} 中断，正在重试…"), None);
                thread::sleep(Duration::from_secs(2));
                if cancel.load(Ordering::Relaxed) {
                    return Err(Error::Canceled);
                }
            }
        }
    }
    fs::rename(&part, dest).map_err(|e| format!("保存 {label} 失败：{e}"))?;
    Ok(())
}

fn fetch_attempt(
    agent: &ureq::Agent,
    url: &str,
    part: &Path,
    label: &str,
    cancel: &AtomicBool,
    progress: Progress,
) -> Result<Attempt, Error> {
    let interrupted = |reason: String, progressed: bool| Ok(Attempt::Interrupted { reason, progressed });
    let have = fs::metadata(part).map(|m| m.len()).unwrap_or(0);

    let mut request = agent.get(url);
    if have > 0 {
        request = request.header("Range", format!("bytes={have}-"));
    }
    let mut response = match request.call() {
        Ok(response) => response,
        Err(err) => return interrupted(err.to_string(), false),
    };

    let status = response.status().as_u16();
    let (mut done, total) = match status {
        200 => (0, response.body().content_length()),
        206 => {
            // "bytes <start>-<end>/<total>"
            let total = response
                .headers()
                .get("content-range")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.rsplit_once('/'))
                .and_then(|(_, total)| total.trim().parse::<u64>().ok());
            (have, total)
        }
        // Our partial file does not match what the server has; start over.
        416 => {
            let _ = fs::remove_file(part);
            return interrupted("服务器拒绝了续传请求".into(), false);
        }
        500..=599 => return interrupted(format!("服务器错误 HTTP {status}"), false),
        _ => return Err(format!("下载 {label} 失败：HTTP {status}").into()),
    };

    let mut file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(done > 0)
        .truncate(done == 0)
        .open(part)
        .map_err(|e| format!("无法写入 {}：{e}", part.display()))?;

    let report = |done: u64| {
        let mb = |bytes: u64| bytes as f64 / 1_048_576.0;
        match total {
            Some(total) if total > 0 => progress(
                format!("正在下载 {label}  {:.1} / {:.1} MB", mb(done), mb(total)),
                Some(done as f32 * 100.0 / total as f32),
            ),
            _ => progress(format!("正在下载 {label}  {:.1} MB", mb(done)), None),
        }
    };

    let started_at = done;
    let mut reader = response.body_mut().as_reader();
    let mut buf = vec![0u8; 64 * 1024];
    let mut last_report = Instant::now() - Duration::from_secs(1);
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Canceled);
        }
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) => return interrupted(err.to_string(), done > started_at),
        };
        file.write_all(&buf[..n])
            .map_err(|e| format!("无法写入 {}：{e}", part.display()))?;
        done += n as u64;
        if last_report.elapsed() >= Duration::from_millis(200) {
            last_report = Instant::now();
            report(done);
        }
    }
    report(done);

    match total {
        Some(total) if done < total => interrupted("连接提前关闭".into(), done > started_at),
        Some(total) if done > total => {
            let _ = fs::remove_file(part);
            interrupted("文件大小不一致".into(), false)
        }
        _ => Ok(Attempt::Done),
    }
}

fn http_agent() -> ureq::Agent {
    use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
    // The system TLS stack and trust store keep this working behind corporate
    // proxies and avoid shipping a second TLS implementation.
    let tls = TlsConfig::builder()
        .provider(TlsProvider::NativeTls)
        .root_certs(RootCerts::PlatformVerifier)
        .build();
    ureq::Agent::config_builder()
        .tls_config(tls)
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(20)))
        .timeout_recv_response(Some(Duration::from_secs(30)))
        .timeout_per_read(Some(Duration::from_secs(30)))
        .build()
        .into()
}
