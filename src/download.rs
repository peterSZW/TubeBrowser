//! Download jobs. Each job runs yt-dlp on a worker thread and publishes its
//! progress so the UI can show it.

use std::{
    ffi::OsString,
    fs,
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
};

use serde::{Deserialize, Serialize};
use wry::cookie::Cookie;

use crate::{
    proc,
    tools::{self, Error, Tools},
};

/// Prefix of the machine-readable lines yt-dlp is asked to print.
const TAG: &str = "TB|";
const STDERR_TAIL_LINES: usize = 40;
const NO_FFMPEG_NOTE: &str = "未找到 ffmpeg，只能下载低清晰度的单文件格式（安装：brew install ffmpeg）";

#[derive(Clone, Copy, Debug, PartialEq, Deserialize)]
pub enum Quality {
    #[serde(rename = "best")]
    Best,
    #[serde(rename = "1080")]
    P1080,
    #[serde(rename = "720")]
    P720,
    #[serde(rename = "480")]
    P480,
    #[serde(rename = "audio")]
    Audio,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Phase {
    Preparing,
    Downloading,
    Merging,
    Done,
    Failed,
    Canceled,
}

impl Phase {
    fn is_finished(self) -> bool {
        matches!(self, Phase::Done | Phase::Failed | Phase::Canceled)
    }
}

#[derive(Serialize)]
struct Job {
    id: u64,
    title: String,
    phase: Phase,
    /// Status line shown under the title.
    detail: String,
    percent: Option<f32>,
    /// Path of the finished file.
    file: Option<String>,
    #[serde(skip)]
    cancel: Arc<AtomicBool>,
    #[serde(skip)]
    pid: Option<u32>,
    /// Private directory for this job's partial files and cookie jar.
    #[serde(skip)]
    scratch: PathBuf,
}

struct Inner {
    jobs: Mutex<Vec<Job>>,
    next_id: AtomicU64,
    /// Serializes tool installation so concurrent jobs do not download the
    /// same tool twice.
    tools_lock: Mutex<()>,
    bin_dir: PathBuf,
    tmp_dir: PathBuf,
    out_dir: PathBuf,
    notify: Box<dyn Fn() + Send + Sync>,
}

impl Inner {
    fn jobs(&self) -> MutexGuard<'_, Vec<Job>> {
        self.jobs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn update(&self, id: u64, change: impl FnOnce(&mut Job)) {
        if let Some(job) = self.jobs().iter_mut().find(|job| job.id == id) {
            change(job);
        }
        (self.notify)();
    }
}

pub struct Downloads {
    inner: Arc<Inner>,
}

impl Downloads {
    /// Tools are installed into `bin_dir`, partial files live in `tmp_dir` and
    /// finished downloads are moved to `out_dir`. `notify` is called (from any
    /// thread) whenever the job list changes.
    pub fn new(
        bin_dir: PathBuf,
        tmp_dir: PathBuf,
        out_dir: PathBuf,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                jobs: Mutex::new(Vec::new()),
                next_id: AtomicU64::new(1),
                tools_lock: Mutex::new(()),
                bin_dir,
                tmp_dir,
                out_dir,
                notify: Box::new(notify),
            }),
        }
    }

    pub fn out_dir(&self) -> &Path {
        &self.inner.out_dir
    }

    /// The job list as a JSON array, oldest first.
    pub fn to_json(&self) -> String {
        serde_json::to_string(&*self.inner.jobs()).unwrap_or_else(|_| "[]".into())
    }

    /// Starts downloading `url`. `cookies` is the content of a Netscape cookie
    /// file (see [`cookie_file`]) or empty.
    pub fn start(&self, url: String, title: String, quality: Quality, cookies: String) {
        let inner = Arc::clone(&self.inner);
        let id = inner.next_id.fetch_add(1, Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        let scratch = inner
            .tmp_dir
            .join(format!("job-{}-{id}", std::process::id()));

        inner.jobs().push(Job {
            id,
            title,
            phase: Phase::Preparing,
            detail: "正在准备…".into(),
            percent: None,
            file: None,
            cancel: Arc::clone(&cancel),
            pid: None,
            scratch: scratch.clone(),
        });
        (inner.notify)();

        thread::spawn(move || {
            let outcome = run_job(&inner, id, &url, quality, &cookies, &cancel, &scratch);
            let _ = fs::remove_dir_all(&scratch);
            inner.update(id, |job| {
                job.pid = None;
                job.percent = None;
                match outcome {
                    Ok(finished) => {
                        job.phase = Phase::Done;
                        job.detail = finished.note.unwrap_or("已完成").into();
                        job.file = finished.file;
                    }
                    Err(Error::Canceled) => {
                        job.phase = Phase::Canceled;
                        job.detail = "已取消".into();
                    }
                    Err(Error::Failed(message)) => {
                        job.phase = Phase::Failed;
                        job.detail = message;
                    }
                }
            });
        });
    }

    pub fn cancel(&self, id: u64) {
        let pid = self.inner.jobs().iter().find(|job| job.id == id).and_then(|job| {
            job.cancel.store(true, Ordering::Relaxed);
            job.pid
        });
        if let Some(pid) = pid {
            proc::kill_tree(pid);
        }
    }

    /// Removes a finished job from the list. The downloaded file is kept.
    pub fn remove(&self, id: u64) {
        self.inner
            .jobs()
            .retain(|job| job.id != id || !job.phase.is_finished());
        (self.inner.notify)();
    }

    pub fn file(&self, id: u64) -> Option<PathBuf> {
        let jobs = self.inner.jobs();
        let job = jobs.iter().find(|job| job.id == id)?;
        job.file.as_ref().map(PathBuf::from)
    }

    /// Stops every running job and deletes its partial files. Meant for app
    /// exit, where the worker threads will not get to clean up themselves.
    pub fn shutdown(&self) {
        let running: Vec<(Option<u32>, PathBuf)> = self
            .inner
            .jobs()
            .iter()
            .filter(|job| !job.phase.is_finished())
            .map(|job| {
                job.cancel.store(true, Ordering::Relaxed);
                (job.pid, job.scratch.clone())
            })
            .collect();
        for (pid, scratch) in running {
            if let Some(pid) = pid {
                proc::kill_tree(pid);
            }
            let _ = fs::remove_dir_all(scratch);
        }
    }
}

struct Finished {
    file: Option<String>,
    note: Option<&'static str>,
}

fn run_job(
    inner: &Inner,
    id: u64,
    url: &str,
    quality: Quality,
    cookies: &str,
    cancel: &AtomicBool,
    scratch: &Path,
) -> Result<Finished, Error> {
    let tools = {
        let _installing = inner
            .tools_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Canceled);
        }
        tools::ensure(&inner.bin_dir, cancel, &|detail, percent| {
            inner.update(id, |job| {
                job.detail = detail;
                job.percent = percent;
            });
        })?
    };

    for dir in [scratch, inner.out_dir.as_path()] {
        fs::create_dir_all(dir).map_err(|e| format!("无法创建目录 {}：{e}", dir.display()))?;
    }
    let cookie_jar = if cookies.is_empty() {
        None
    } else {
        let path = scratch.join("cookies.txt");
        write_private(&path, cookies).map_err(|e| format!("无法写入临时文件：{e}"))?;
        Some(path)
    };

    inner.update(id, |job| {
        job.detail = "正在解析视频…".into();
        job.percent = None;
    });

    let mut cmd = proc::command(&tools.ytdlp);
    cmd.args(ytdlp_args(&tools, quality, &inner.out_dir, scratch, cookie_jar.as_deref(), url))
        .env("PYTHONIOENCODING", "utf-8")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    proc::isolate(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| format!("无法启动 yt-dlp：{e}"))?;

    // Publish the pid first and check the flag second: `Downloads::cancel` sets
    // the flag first and reads the pid second, so one side always sees the other.
    inner.update(id, |job| job.pid = Some(child.id()));
    if cancel.load(Ordering::Relaxed) {
        proc::kill_tree(child.id());
    }

    let stderr = child.stderr.take().expect("stderr is piped");
    let stderr_tail = thread::spawn(move || {
        let mut tail = Vec::new();
        for_each_line(stderr, |line| {
            if tail.len() == STDERR_TAIL_LINES {
                tail.remove(0);
            }
            tail.push(line.to_string());
        });
        tail
    });

    let mut file = None;
    for_each_line(child.stdout.take().expect("stdout is piped"), |line| {
        match parse_line(line) {
            Some(Event::File(path)) => file = Some(path),
            Some(event) => inner.update(id, |job| apply(job, event, quality)),
            None => {}
        }
    });

    let status = child.wait().map_err(|e| format!("yt-dlp 运行出错：{e}"))?;
    let stderr_tail = stderr_tail.join().unwrap_or_default();

    if status.success() {
        let low_quality = tools.ffmpeg_dir.is_none() && quality != Quality::Audio;
        Ok(Finished {
            file,
            note: low_quality.then_some(NO_FFMPEG_NOTE),
        })
    } else if cancel.load(Ordering::Relaxed) {
        Err(Error::Canceled)
    } else {
        Err(Error::Failed(explain_failure(&stderr_tail)))
    }
}

fn ytdlp_args(
    tools: &Tools,
    quality: Quality,
    out_dir: &Path,
    scratch: &Path,
    cookie_jar: Option<&Path>,
    url: &str,
) -> Vec<OsString> {
    let mut args: Vec<OsString> = Vec::new();
    let mut arg = |value: &dyn AsRef<std::ffi::OsStr>| args.push(value.as_ref().to_owned());

    for flag in ["--encoding", "utf-8", "--color", "never", "--no-playlist"] {
        arg(&flag);
    }
    // `--print` silences the normal output, leaving only the tagged lines below.
    for flag in ["--no-simulate", "--progress", "--newline"] {
        arg(&flag);
    }
    arg(&"--progress-template");
    arg(&format!(
        "download:{TAG}P|%(info.vcodec)s|%(progress.downloaded_bytes)s|%(progress.total_bytes)s|\
         %(progress.total_bytes_estimate)s|%(progress.speed)s|%(progress.eta)s"
    ));
    for template in [
        format!("before_dl:{TAG}T|%(title)s"),
        format!("post_process:{TAG}M"),
        format!("after_move:{TAG}F|%(filepath)s"),
    ] {
        arg(&"--print");
        arg(&template);
    }

    arg(&"--js-runtimes");
    let mut runtime = OsString::from("deno:");
    runtime.push(&tools.deno);
    arg(&runtime);
    if let Some(dir) = &tools.ffmpeg_dir {
        arg(&"--ffmpeg-location");
        arg(dir);
    }
    if let Some(jar) = cookie_jar {
        arg(&"--cookies");
        arg(&jar);
    }

    // Partial files stay in the scratch directory; only the finished file is
    // moved into the download folder.
    arg(&"--paths");
    arg(&out_dir);
    arg(&"--paths");
    let mut temp = OsString::from("temp:");
    temp.push(scratch);
    arg(&temp);
    arg(&"--output");
    arg(&"%(title).150B [%(id)s].%(ext)s");

    for flag in format_args(quality, tools.ffmpeg_dir.is_some()) {
        arg(&flag);
    }
    arg(&"--");
    arg(&url);
    args
}

/// Format selection. Without ffmpeg only formats that already contain both
/// video and audio can be used.
fn format_args(quality: Quality, have_ffmpeg: bool) -> Vec<String> {
    let max_height = match quality {
        Quality::Audio => return vec!["--format".into(), "ba[ext=m4a]/ba".into()],
        Quality::Best => None,
        Quality::P1080 => Some(1080),
        Quality::P720 => Some(720),
        Quality::P480 => Some(480),
    };
    let mut args = vec!["--format".to_string()];
    if have_ffmpeg {
        args.extend(["bv*+ba/b", "--merge-output-format", "mp4/mkv"].map(String::from));
    } else {
        args.push("b".into());
    }
    if let Some(height) = max_height {
        // At a fixed resolution prefer H.264 + AAC, which plays everywhere.
        // "Best" leaves the codec open so 4K (VP9/AV1 only) stays reachable.
        args.push("--format-sort".into());
        args.push(format!("res:{height},vcodec:h264,acodec:m4a"));
    }
    args
}

#[derive(Debug, PartialEq)]
enum Event {
    Title(String),
    Progress {
        audio: bool,
        fraction: Option<f64>,
        speed: Option<f64>,
        eta: Option<f64>,
    },
    Merging,
    File(String),
}

fn parse_line(line: &str) -> Option<Event> {
    let (kind, rest) = line.strip_prefix(TAG)?.split_at_checked(1)?;
    let rest = rest.strip_prefix('|').unwrap_or(rest);
    match kind {
        "T" => Some(Event::Title(rest.to_string())),
        "F" => Some(Event::File(rest.to_string())),
        "M" => Some(Event::Merging),
        "P" => {
            let mut fields = rest.split('|');
            let audio = fields.next()? == "none";
            // yt-dlp prints "NA" for values it does not know.
            let mut number = || fields.next().and_then(|field| field.trim().parse::<f64>().ok());
            let downloaded = number();
            let total = number();
            let estimate = number();
            let fraction = match (downloaded, total.or(estimate)) {
                (Some(done), Some(total)) if total > 0.0 => Some((done / total).clamp(0.0, 1.0)),
                _ => None,
            };
            Some(Event::Progress {
                audio,
                fraction,
                speed: number(),
                eta: number(),
            })
        }
        _ => None,
    }
}

fn apply(job: &mut Job, event: Event, quality: Quality) {
    match event {
        Event::Title(title) => job.title = title,
        Event::Merging => {
            job.phase = Phase::Merging;
            job.percent = None;
            job.detail = "正在处理文件…".into();
        }
        Event::Progress {
            audio,
            fraction,
            speed,
            eta,
        } => {
            job.phase = Phase::Downloading;
            job.percent = fraction.map(|f| (f * 100.0) as f32);
            let stream = if audio || quality == Quality::Audio { "音频" } else { "视频" };
            let mut detail = match fraction {
                Some(f) => format!("正在下载{stream} {:.0}%", f * 100.0),
                None => format!("正在下载{stream}"),
            };
            if let Some(speed) = speed {
                detail.push_str(&format!(" · {}/s", human_bytes(speed)));
            }
            if let Some(eta) = eta {
                detail.push_str(&format!(" · 剩余 {}", human_duration(eta)));
            }
            job.detail = detail;
        }
        Event::File(_) => {}
    }
}

fn human_bytes(bytes: f64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes.max(0.0);
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn human_duration(seconds: f64) -> String {
    let total = seconds.max(0.0) as u64;
    let (h, m, s) = (total / 3600, total / 60 % 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// Turns yt-dlp's stderr into a message for the user.
fn explain_failure(stderr_tail: &[String]) -> String {
    let error = stderr_tail
        .iter()
        .rev()
        .find(|line| line.starts_with("ERROR:"))
        .or_else(|| stderr_tail.iter().rev().find(|line| !line.trim().is_empty()));
    let Some(error) = error else {
        return "yt-dlp 异常退出".into();
    };
    if error.contains("Sign in to confirm") {
        return "YouTube 要求登录验证：请先在浏览器里登录 YouTube 账号，再重新下载。".into();
    }
    let message = error.strip_prefix("ERROR:").unwrap_or(error).trim();
    let short: String = message.chars().take(300).collect();
    format!("下载失败：{short}")
}

/// Calls `f` for every line of `reader`, tolerating invalid UTF-8.
fn for_each_line(reader: impl Read, mut f: impl FnMut(&str)) {
    let mut reader = BufReader::new(reader);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => f(String::from_utf8_lossy(&buf).trim_end_matches(['\r', '\n'])),
        }
    }
}

/// Writes a file only the current user can read (it holds session cookies).
fn write_private(path: &Path, content: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(content.as_bytes())
}

/// Whether `url` is a single YouTube video that can be downloaded, as opposed
/// to a home page, channel or search results.
pub fn is_video_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = ["www.", "m.", "music."]
        .iter()
        .find_map(|prefix| host.strip_prefix(prefix))
        .unwrap_or(host);
    let has_id = |prefix: &str| path.strip_prefix(prefix).is_some_and(|id| !id.is_empty());
    match host {
        "youtu.be" => !path.is_empty() && !path.starts_with('?'),
        "youtube.com" => {
            let watch = path.strip_prefix("watch?").is_some_and(|query| {
                query
                    .split(['&', '#'])
                    .any(|pair| pair.strip_prefix("v=").is_some_and(|v| !v.is_empty()))
            });
            watch || has_id("shorts/") || has_id("live/")
        }
        _ => false,
    }
}

/// Renders browser cookies as a Netscape cookie file, the format yt-dlp reads.
/// Returns an empty string when there is nothing to write.
pub fn cookie_file(cookies: &[Cookie<'_>]) -> String {
    let flag = |on: bool| if on { "TRUE" } else { "FALSE" };
    let mut out = String::new();
    for cookie in cookies {
        let Some(domain) = cookie.domain().filter(|d| !d.is_empty()) else {
            continue;
        };
        let fields = [domain, cookie.path().unwrap_or("/"), cookie.name(), cookie.value()];
        if fields.iter().any(|f| f.contains(['\t', '\r', '\n'])) {
            continue;
        }
        // The cookie API drops the leading dot that tells host-only cookies
        // from domain cookies. Treating all of them as domain cookies is the
        // safe direction: `.youtube.com` cookies must reach `www.youtube.com`.
        let http_only = if cookie.http_only() == Some(true) { "#HttpOnly_" } else { "" };
        let expires = cookie.expires_datetime().map_or(0, |at| at.unix_timestamp().max(0));
        out.push_str(&format!(
            "{http_only}.{domain}\tTRUE\t{}\t{}\t{expires}\t{}\t{}\n",
            cookie.path().unwrap_or("/"),
            flag(cookie.secure() == Some(true)),
            cookie.name(),
            cookie.value(),
        ));
    }
    if out.is_empty() {
        out
    } else {
        format!("# Netscape HTTP Cookie File\n{out}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wry::cookie::{Expiration, time::OffsetDateTime};

    #[test]
    fn recognizes_video_urls() {
        for url in [
            "https://www.youtube.com/watch?v=jNQXAC9IVRw",
            "https://www.youtube.com/watch?list=PL123&v=jNQXAC9IVRw&t=3s",
            "https://m.youtube.com/watch?v=jNQXAC9IVRw",
            "https://music.youtube.com/watch?v=jNQXAC9IVRw",
            "https://youtube.com/shorts/abc123",
            "https://www.youtube.com/live/abc123?feature=share",
            "https://youtu.be/jNQXAC9IVRw",
        ] {
            assert!(is_video_url(url), "{url}");
        }
        for url in [
            "https://www.youtube.com/",
            "https://www.youtube.com",
            "https://www.youtube.com/results?search_query=v=1",
            "https://www.youtube.com/watch?v=",
            "https://www.youtube.com/watch?list=PL123",
            "https://www.youtube.com/@channel",
            "https://www.youtube.com/shorts/",
            "https://youtu.be/",
            "http://www.youtube.com/watch?v=jNQXAC9IVRw",
            "https://evil.example/watch?v=jNQXAC9IVRw",
            "https://notyoutube.com/watch?v=jNQXAC9IVRw",
            "https://accounts.google.com/signin?continue=https://www.youtube.com/watch?v=x",
            "",
        ] {
            assert!(!is_video_url(url), "{url}");
        }
    }

    #[test]
    fn writes_netscape_cookie_file() {
        let expires = OffsetDateTime::from_unix_timestamp(1_900_000_000).unwrap();
        let cookies = [
            Cookie::build(("SID", "abc"))
                .domain(".youtube.com")
                .path("/")
                .secure(true)
                .http_only(true)
                .expires(Expiration::DateTime(expires))
                .build(),
            Cookie::build(("PREF", "f6=40"))
                .domain("www.youtube.com")
                .path("/feed")
                .expires(Expiration::Session)
                .build(),
            Cookie::build(("bad", "line\nbreak")).domain("youtube.com").build(),
            Cookie::build(("nodomain", "x")).build(),
        ];
        assert_eq!(
            cookie_file(&cookies),
            "# Netscape HTTP Cookie File\n\
             #HttpOnly_.youtube.com\tTRUE\t/\tTRUE\t1900000000\tSID\tabc\n\
             .www.youtube.com\tTRUE\t/feed\tFALSE\t0\tPREF\tf6=40\n"
        );
        assert_eq!(cookie_file(&[]), "");
    }

    #[test]
    fn parses_ytdlp_lines() {
        assert_eq!(
            parse_line("TB|T|A | B"),
            Some(Event::Title("A | B".into()))
        );
        assert_eq!(
            parse_line(r"TB|F|C:\Users\me\Downloads\a [x].mp4"),
            Some(Event::File(r"C:\Users\me\Downloads\a [x].mp4".into()))
        );
        assert_eq!(parse_line("TB|M"), Some(Event::Merging));
        assert_eq!(
            parse_line("TB|P|avc1.640028|512|NA|2048.0|1024.5|3"),
            Some(Event::Progress {
                audio: false,
                fraction: Some(0.25),
                speed: Some(1024.5),
                eta: Some(3.0),
            })
        );
        assert_eq!(
            parse_line("TB|P|none|100|NA|NA|NA|NA"),
            Some(Event::Progress {
                audio: true,
                fraction: None,
                speed: None,
                eta: None,
            })
        );
        assert_eq!(parse_line("[youtube] Extracting URL"), None);
        assert_eq!(parse_line("TB|"), None);
        assert_eq!(parse_line("TB|X|1"), None);
    }

    #[test]
    fn selects_formats() {
        assert_eq!(
            format_args(Quality::P720, true),
            [
                "--format",
                "bv*+ba/b",
                "--merge-output-format",
                "mp4/mkv",
                "--format-sort",
                "res:720,vcodec:h264,acodec:m4a"
            ]
        );
        assert_eq!(
            format_args(Quality::Best, true),
            ["--format", "bv*+ba/b", "--merge-output-format", "mp4/mkv"]
        );
        assert_eq!(format_args(Quality::Best, false), ["--format", "b"]);
        assert_eq!(format_args(Quality::Audio, true), ["--format", "ba[ext=m4a]/ba"]);
    }

    #[test]
    fn explains_failures() {
        let bot = ["WARNING: something".to_string(), "ERROR: [youtube] x: Sign in to confirm you’re not a bot.".to_string()];
        assert!(explain_failure(&bot).contains("登录"));
        let other = ["ERROR: [youtube] x: Video unavailable".to_string(), String::new()];
        assert_eq!(explain_failure(&other), "下载失败：[youtube] x: Video unavailable");
        assert_eq!(explain_failure(&[]), "yt-dlp 异常退出");
    }

    #[test]
    fn formats_sizes_and_durations() {
        assert_eq!(human_bytes(512.0), "512 B");
        assert_eq!(human_bytes(1536.0), "1.5 KB");
        assert_eq!(human_bytes(5.0 * 1024.0 * 1024.0), "5.0 MB");
        assert_eq!(human_duration(75.0), "1:15");
        assert_eq!(human_duration(3725.0), "1:02:05");
    }

    /// End-to-end tests against the real yt-dlp and the network, using a
    /// public test stream that, like YouTube, serves video and audio
    /// separately. Run with `cargo test -- --ignored`; tools that are not
    /// installed yet are downloaded first.
    mod e2e {
        use super::*;
        use serde_json::Value;
        use std::time::{Duration, Instant};

        const SAMPLE: &str = "https://storage.googleapis.com/shaka-demo-assets/angel-one/dash.mpd";

        /// Uses the app's own tool directory and a per-test work folder. The
        /// folder is cleared at the start of each run rather than at the end,
        /// so the result of the last run stays around for inspection.
        fn downloads(name: &str) -> Downloads {
            let bin_dir = dirs::data_local_dir().unwrap().join(crate::APP_NAME).join("bin");
            let work = std::env::temp_dir().join(format!("tube-browser-e2e-{name}"));
            let _ = fs::remove_dir_all(&work);
            Downloads::new(bin_dir, work.join("tmp"), work.join("out"), || {})
        }

        /// Polls the only job until `done` accepts it, returning every
        /// distinct phase seen on the way and the final job.
        fn wait_until(downloads: &Downloads, done: impl Fn(&Value) -> bool) -> (Vec<String>, Value) {
            let deadline = Instant::now() + Duration::from_secs(600);
            let mut phases: Vec<String> = Vec::new();
            loop {
                let job = serde_json::from_str::<Vec<Value>>(&downloads.to_json())
                    .unwrap()
                    .remove(0);
                let phase = job["phase"].as_str().unwrap().to_string();
                if phases.last() != Some(&phase) {
                    phases.push(phase);
                }
                if done(&job) {
                    return (phases, job);
                }
                assert!(Instant::now() < deadline, "timed out; last state: {job}");
                thread::sleep(Duration::from_millis(50));
            }
        }

        fn finished(job: &Value) -> bool {
            matches!(job["phase"].as_str(), Some("done" | "failed" | "canceled"))
        }

        #[test]
        #[ignore = "needs network"]
        fn downloads_and_merges_separate_streams() {
            let downloads = downloads("merge");
            downloads.start(SAMPLE.into(), "placeholder".into(), Quality::P480, String::new());
            let (phases, job) = wait_until(&downloads, finished);

            assert_eq!(job["phase"], "done", "{job}");
            assert!(phases.contains(&"downloading".to_string()), "{phases:?}");
            assert_ne!(job["title"], "placeholder", "title should come from yt-dlp");
            let file = downloads.file(1).expect("finished job has a file");
            assert!(file.starts_with(downloads.out_dir()), "{}", file.display());
            assert_eq!(file.extension().unwrap(), "mp4");
            assert!(fs::metadata(&file).unwrap().len() > 1_000_000);
            println!("phases: {phases:?}\nfile: {}", file.display());
        }

        #[test]
        #[ignore = "needs network"]
        fn cancel_stops_the_download_and_cleans_up() {
            let downloads = downloads("cancel");
            downloads.start(SAMPLE.into(), "placeholder".into(), Quality::P480, String::new());
            wait_until(&downloads, |job| job["phase"] == "downloading" || finished(job));
            downloads.cancel(1);
            let (_, job) = wait_until(&downloads, finished);

            assert_eq!(job["phase"], "canceled", "{job}");
            let leftovers: Vec<_> = fs::read_dir(&downloads.inner.tmp_dir)
                .map(|dir| dir.flatten().map(|entry| entry.path()).collect())
                .unwrap_or_default();
            assert!(leftovers.is_empty(), "scratch not removed: {leftovers:?}");
            let delivered = fs::read_dir(downloads.out_dir()).map_or(0, Iterator::count);
            assert_eq!(delivered, 0, "a canceled download must not leave a file");
        }    }
}
