//! TubeBrowser: a small desktop browser for YouTube with a built-in downloader.
//!
//! The window hosts four system webviews. A toolbar strip sits above the web
//! content. The download list and the help sheet are separate webviews floating
//! over the page, so neither one shrinks the page. Pages are rendered by
//! WebView2 on Windows and WKWebView on macOS; downloads are handed to yt-dlp
//! (see `download` and `tools`).

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod download;
mod proc;
mod tools;

use std::{
    error::Error,
    fs,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use serde::Deserialize;
use serde_json::json;
use tao::{
    dpi::LogicalSize,
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy},
    window::{Window, WindowBuilder},
};
use wry::{
    NewWindowResponse, PageLoadEvent, Rect, WebContext, WebView, WebViewBuilder,
    dpi::{LogicalPosition, LogicalSize as ViewSize},
};

use download::{Downloads, Quality};

const APP_NAME: &str = "TubeBrowser";
const HOME: &str = "https://www.youtube.com/";
const TOOLBAR_HEIGHT: f64 = 48.0;
const PANEL_WIDTH: f64 = 420.0;
const PANEL_HEIGHT: f64 = 360.0;
const PANEL_MARGIN: f64 = 8.0;
const HELP_WIDTH: f64 = 760.0;
const HELP_MARGIN: f64 = 20.0;

/// Everything that reaches the event loop from webview callbacks and worker
/// threads; webviews may only be touched from the event loop's thread.
#[derive(Debug)]
enum UserEvent {
    Ui(UiCommand),
    /// The content page's address may have changed.
    ContentChanged,
    PageLoad { started: bool },
    Title(String),
    Fullscreen(bool),
    /// A page asked for a new window; it is opened in place instead.
    OpenInPlace(String),
    JobsChanged,
}

/// Messages sent by the toolbar page (`ui.html`).
#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "camelCase")]
enum UiCommand {
    Ready,
    Back,
    Forward,
    Reload,
    Home,
    OpenDir,
    Navigate { input: String },
    Panel { open: bool },
    Help { open: bool },
    Download { quality: Quality },
    Cancel { id: u64 },
    Remove { id: u64 },
    Reveal { id: u64 },
}

struct App {
    ui: WebView,
    /// Download list. Created after the content webview, so it paints above it.
    panel: WebView,
    /// Help sheet. Created last, so it paints above the page and the list.
    help: WebView,
    content: WebView,
    window: Window,
    downloads: Downloads,
    /// Set while a `JobsChanged` event is queued, so bursts of progress updates
    /// collapse into one UI refresh.
    jobs_pending: Arc<AtomicBool>,
    title: String,
    loading: bool,
    /// Address the toolbar asked for that the page has not reached yet; shown
    /// in the address bar while a slow navigation is still connecting.
    pending_url: Option<String>,
    panel_open: bool,
    help_open: bool,
    fullscreen: bool,
    // Both must outlive the webviews.
    _web_context: WebContext,
    #[cfg(target_os = "macos")]
    _menu: muda::Menu,
}

impl App {
    fn handle(&mut self, event: UserEvent) {
        match event {
            UserEvent::Ui(command) => self.command(command),
            UserEvent::ContentChanged => self.push_nav(),
            UserEvent::PageLoad { started } => {
                self.loading = started;
                self.pending_url = None;
                self.push_nav();
                if self.panel_open {
                    raise_above_page(&self.panel);
                }
                if self.help_open {
                    raise_above_page(&self.help);
                }
            }
            UserEvent::Title(title) => {
                let window_title = if title.is_empty() {
                    APP_NAME.to_string()
                } else {
                    format!("{title} - {APP_NAME}")
                };
                self.window.set_title(&window_title);
                self.title = title;
                self.push_nav();
            }
            UserEvent::Fullscreen(on) => self.set_fullscreen(on),
            UserEvent::OpenInPlace(url) => self.load(&url),
            UserEvent::JobsChanged => {
                self.jobs_pending.store(false, Ordering::Release);
                self.push_jobs();
            }
        }
    }

    fn command(&mut self, command: UiCommand) {
        match command {
            UiCommand::Ready => {
                self.push_nav();
                self.push_jobs();
            }
            UiCommand::Back => report(self.content.go_back()),
            UiCommand::Forward => report(self.content.go_forward()),
            UiCommand::Reload => report(self.content.reload()),
            UiCommand::Home => self.load(HOME),
            UiCommand::Navigate { input } => {
                self.load(&resolve_input(&input));
                report(self.content.focus());
            }
            UiCommand::Panel { open } => self.set_panel(open),
            UiCommand::Help { open } => self.set_help(open),
            UiCommand::Download { quality } => self.start_download(quality),
            UiCommand::Cancel { id } => self.downloads.cancel(id),
            UiCommand::Remove { id } => self.downloads.remove(id),
            UiCommand::Reveal { id } => {
                if let Some(file) = self.downloads.file(id) {
                    proc::reveal(&file);
                }
            }
            UiCommand::OpenDir => {
                let dir = self.downloads.out_dir();
                let _ = fs::create_dir_all(dir);
                proc::open_dir(dir);
            }
        }
    }

    fn start_download(&mut self, quality: Quality) {
        let url = self.content.url().unwrap_or_default();
        if !download::is_video_url(&url) {
            return;
        }
        // The downloader signs in as the browser does: YouTube refuses
        // anonymous downloads from many networks.
        let cookies = self.content.cookies_for_url(HOME).unwrap_or_else(|err| {
            eprintln!("could not read cookies: {err}");
            Vec::new()
        });
        let title = self.title.strip_suffix(" - YouTube").unwrap_or(&self.title);
        self.downloads
            .start(url, title.to_string(), quality, download::cookie_file(&cookies));

        if !self.panel_open {
            self.set_panel(true);
        }
    }

    /// Shows or hides the download list. The page keeps its size either way;
    /// the list is a webview floating over the top-right of the page.
    fn set_panel(&mut self, open: bool) {
        self.panel_open = open && !self.fullscreen;
        self.layout();
        // `setPanel` without a second argument does not echo the command back.
        self.eval_ui(&format!("tb.setPanel({})", self.panel_open));
    }

    /// Shows or hides the help sheet. It floats over the page; the content
    /// webview's rectangle is left untouched.
    fn set_help(&mut self, open: bool) {
        self.help_open = open && !self.fullscreen;
        self.layout();
        self.eval_ui(&format!("tb.setHelp({})", self.help_open));
        if self.help_open {
            report(self.help.focus());
            report(self.help.evaluate_script("document.getElementById('help-close').focus()"));
        } else {
            report(self.content.focus());
        }
    }

    fn load(&mut self, url: &str) {
        if url.starts_with("https://") || url.starts_with("http://") {
            report(self.content.load_url(url));
            self.loading = true;
            self.pending_url = Some(url.to_string());
            self.push_nav();
        }
    }

    fn push_nav(&self) {
        let url = self.content.url().unwrap_or_default();
        let state = json!({
            "canDownload": download::is_video_url(&url),
            "url": self.pending_url.as_ref().unwrap_or(&url),
            "canBack": self.content.can_go_back().unwrap_or(false),
            "canForward": self.content.can_go_forward().unwrap_or(false),
            "loading": self.loading,
        });
        self.eval_ui(&format!("tb.setNav({state})"));
    }

    fn eval_ui(&self, script: &str) {
        report(self.ui.evaluate_script(script));
    }

    /// The badge lives in the toolbar and the rows live in the floating list,
    /// and both pages understand `tb.setJobs`.
    fn push_jobs(&self) {
        let script = format!("tb.setJobs({})", self.downloads.to_json());
        self.eval_ui(&script);
        report(self.panel.evaluate_script(&script));
    }

    /// Follows a page entering or leaving fullscreen (a video's fullscreen
    /// button) by doing the same with the window.
    fn set_fullscreen(&mut self, on: bool) {
        // WKWebView moves fullscreen content into a window of its own.
        if cfg!(target_os = "macos") || self.fullscreen == on {
            return;
        }
        self.fullscreen = on;
        let mode = on.then_some(tao::window::Fullscreen::Borderless(None));
        self.window.set_fullscreen(mode);
        self.layout();
    }

    /// Positions the webviews. The page always fills everything below the
    /// toolbar; the download list, when open, overlaps the page's top-right.
    fn layout(&self) {
        let size = self
            .window
            .inner_size()
            .to_logical::<f64>(self.window.scale_factor());
        if size.width < 1.0 || size.height < 1.0 {
            return; // minimized
        }
        let top = if self.fullscreen { 0.0 } else { TOOLBAR_HEIGHT };
        let rect = |x: f64, y: f64, width: f64, height: f64| Rect {
            position: LogicalPosition::new(x, y).into(),
            size: ViewSize::new(width.max(0.0), height.max(0.0)).into(),
        };
        report(self.ui.set_bounds(rect(0.0, 0.0, size.width, TOOLBAR_HEIGHT)));
        report(self.ui.set_visible(!self.fullscreen));
        report(self.content.set_bounds(rect(0.0, top, size.width, size.height - top)));

        let room_x = (size.width - 2.0 * PANEL_MARGIN).max(0.0);
        let room_y = (size.height - top - 2.0 * PANEL_MARGIN).max(0.0);
        let panel_width = PANEL_WIDTH.min(room_x);
        let panel_height = PANEL_HEIGHT.min(room_y);
        report(self.panel.set_bounds(rect(
            size.width - panel_width - PANEL_MARGIN,
            top + PANEL_MARGIN,
            panel_width,
            panel_height,
        )));
        let show_panel = self.panel_open && !self.fullscreen;
        report(self.panel.set_visible(show_panel));
        // The page's host window is created asynchronously and lands above
        // anything created before it. `set_bounds` keeps the current order, so
        // an open overlay has to be lifted or the page paints over it.
        if show_panel {
            raise_above_page(&self.panel);
        }

        let help_width = HELP_WIDTH.min((size.width - HELP_MARGIN * 2.0).max(0.0));
        let help_height = (size.height - top - HELP_MARGIN * 2.0).max(0.0);
        report(self.help.set_bounds(rect(
            (size.width - help_width) / 2.0,
            top + HELP_MARGIN,
            help_width,
            help_height,
        )));
        let show_help = self.help_open && !self.fullscreen;
        report(self.help.set_visible(show_help));
        if show_help {
            raise_above_page(&self.help);
        }
    }
}

/// Puts `webview`'s host window above its siblings without moving or focusing it.
fn raise_above_page(webview: &WebView) {
    #[cfg(windows)]
    {
        use wry::WebViewExtWindows;
        #[link(name = "user32")]
        unsafe extern "system" {
            fn SetWindowPos(
                hwnd: *mut std::ffi::c_void,
                insert_after: *mut std::ffi::c_void,
                x: i32,
                y: i32,
                cx: i32,
                cy: i32,
                flags: u32,
            ) -> i32;
        }
        // HWND_TOP. Position, size and focus stay as they are.
        const SWP_NOMOVE: u32 = 0x0002;
        const SWP_NOSIZE: u32 = 0x0001;
        const SWP_NOACTIVATE: u32 = 0x0010;
        unsafe {
            SetWindowPos(
                webview.hwnd().0,
                std::ptr::null_mut(),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }
    #[cfg(not(windows))]
    let _ = webview;
}

fn report<T>(result: wry::Result<T>) {
    if let Err(err) = result {
        eprintln!("webview error: {err}");
    }
}

/// Turns what was typed into the address bar into a URL: addresses are opened,
/// anything else becomes a YouTube search.
fn resolve_input(input: &str) -> String {
    let input = input.trim();
    if input.is_empty() {
        return HOME.to_string();
    }
    if input.starts_with("https://") || input.starts_with("http://") {
        return input.to_string();
    }
    let host = input.split(['/', '?', '#']).next().unwrap_or_default();
    let looks_like_address = !input.contains(char::is_whitespace)
        && !input.contains(':')
        && host.split('.').count() >= 2
        && host.split('.').all(|label| !label.is_empty());
    if looks_like_address {
        return format!("https://{input}");
    }
    let mut query = String::new();
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                query.push(byte as char)
            }
            b' ' => query.push('+'),
            _ => query.push_str(&format!("%{byte:02X}")),
        }
    }
    format!("https://www.youtube.com/results?search_query={query}")
}

/// macOS routes Cmd+C/V/X/A and Cmd+Q through the menu bar; without these
/// items the shortcuts do nothing inside a webview.
#[cfg(target_os = "macos")]
fn install_menu() -> Result<muda::Menu, Box<dyn Error>> {
    use muda::{Menu, PredefinedMenuItem as Item, Submenu};
    let app = Submenu::with_items(
        APP_NAME,
        true,
        &[&Item::hide(None), &Item::separator(), &Item::quit(None)],
    )?;
    let edit = Submenu::with_items(
        "Edit",
        true,
        &[
            &Item::undo(None),
            &Item::redo(None),
            &Item::separator(),
            &Item::cut(None),
            &Item::copy(None),
            &Item::paste(None),
            &Item::select_all(None),
        ],
    )?;
    let menu = Menu::with_items(&[&app, &edit])?;
    menu.init_for_nsapp();
    Ok(menu)
}

/// Chrome pages share one document. `root_class` is `float` for the download
/// list and `help` for the help sheet; the toolbar passes `None`. The class
/// has to be in the markup itself: a script added with
/// `with_initialization_script` runs on the blank document that
/// `NavigateToString` then replaces.
fn build_chrome(
    window: &Window,
    context: &mut WebContext,
    proxy: EventLoopProxy<UserEvent>,
    root_class: Option<&str>,
) -> wry::Result<WebView> {
    let html = match root_class {
        Some(class) => include_str!("ui.html").replacen(
            "<html lang=\"zh-CN\">",
            &format!("<html lang=\"zh-CN\" class=\"{class}\">"),
            1,
        ),
        None => include_str!("ui.html").to_string(),
    };
    let mut builder = WebViewBuilder::new_with_web_context(context)
        .with_html(html)
        // These pages control the app, so they must never show anything else.
        .with_navigation_handler(|url| url.starts_with("about:") || url.starts_with("data:"))
        .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
        .with_ipc_handler(move |request| match serde_json::from_str(request.body()) {
            Ok(command) => {
                let _ = proxy.send_event(UserEvent::Ui(command));
            }
            Err(err) => eprintln!("unknown chrome message {:?}: {err}", request.body()),
        });
    if root_class.is_some() {
        builder = builder.with_visible(false);
    }
    builder.build_as_child(window)
}

fn build_content(
    window: &Window,
    context: &mut WebContext,
    proxy: EventLoopProxy<UserEvent>,
) -> wry::Result<WebView> {
    let send = move |event| {
        let _ = proxy.send_event(event);
    };
    let (on_message, on_title, on_load, on_popup) =
        (send.clone(), send.clone(), send.clone(), send);

    #[allow(unused_mut)]
    let mut builder = WebViewBuilder::new_with_web_context(context)
        .with_url(HOME)
        .with_initialization_script(include_str!("content.js"))
        // Pages are untrusted: they can only nudge the app to re-read its own
        // state, never issue commands.
        .with_ipc_handler(move |request| match request.body().as_str() {
            "nav" => on_message(UserEvent::ContentChanged),
            "fs:1" => on_message(UserEvent::Fullscreen(true)),
            "fs:0" => on_message(UserEvent::Fullscreen(false)),
            _ => {}
        })
        .with_document_title_changed_handler(move |title| on_title(UserEvent::Title(title)))
        .with_on_page_load_handler(move |event, _url| {
            on_load(UserEvent::PageLoad {
                started: matches!(event, PageLoadEvent::Started),
            })
        })
        .with_new_window_req_handler(move |url, _features| {
            on_popup(UserEvent::OpenInPlace(url));
            NewWindowResponse::Deny
        });

    // Google refuses sign-in from WKWebView's default user agent, which lacks
    // the Safari version tokens.
    #[cfg(target_os = "macos")]
    {
        builder = builder.with_user_agent(
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 \
             (KHTML, like Gecko) Version/18.6 Safari/605.1.15",
        );
    }
    builder.build_as_child(window)
}

fn run() -> Result<(), Box<dyn Error>> {
    let app_dir = dirs::data_local_dir()
        .ok_or("no local data directory")?
        .join(APP_NAME);
    fs::create_dir_all(&app_dir)?;
    let out_dir = dirs::download_dir()
        .or_else(|| dirs::home_dir().map(|home| home.join("Downloads")))
        .ok_or("no download directory")?;

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    let window = WindowBuilder::new()
        .with_title(APP_NAME)
        .with_inner_size(LogicalSize::new(1280.0, 820.0))
        .with_min_inner_size(LogicalSize::new(720.0, 420.0))
        .build(&event_loop)?;

    let jobs_pending = Arc::new(AtomicBool::new(false));
    let downloads = Downloads::new(app_dir.join("bin"), app_dir.join("tmp"), out_dir, {
        let (proxy, pending) = (proxy.clone(), Arc::clone(&jobs_pending));
        move || {
            if !pending.swap(true, Ordering::AcqRel) {
                let _ = proxy.send_event(UserEvent::JobsChanged);
            }
        }
    });

    // Keeps the profile (cookies, sign-in) in the app's data directory on
    // Windows; WKWebView manages its own store.
    let mut web_context = WebContext::new(Some(app_dir.join("webview")));
    let ui = build_chrome(&window, &mut web_context, proxy.clone(), None)?;
    let content = build_content(&window, &mut web_context, proxy.clone())?;
    // After the page, so where the two overlap the list is the one on top.
    let panel = build_chrome(&window, &mut web_context, proxy.clone(), Some("float"))?;
    // After the list, so the help sheet paints above both.
    let help = build_chrome(&window, &mut web_context, proxy, Some("help"))?;

    let mut app = App {
        ui,
        panel,
        help,
        content,
        window,
        downloads,
        jobs_pending,
        title: String::new(),
        loading: true,
        pending_url: None,
        panel_open: false,
        help_open: false,
        fullscreen: false,
        _web_context: web_context,
        #[cfg(target_os = "macos")]
        _menu: install_menu()?,
    };
    app.layout();

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::UserEvent(event) => app.handle(event),
            Event::WindowEvent { event, .. } => match event {
                WindowEvent::CloseRequested => {
                    app.downloads.shutdown();
                    *control_flow = ControlFlow::Exit;
                }
                WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => app.layout(),
                _ => {}
            },
            _ => {}
        }
    })
}

fn main() {
    if let Err(err) = run() {
        eprintln!("{APP_NAME} failed to start: {err}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_address_bar_input() {
        assert_eq!(resolve_input("  "), HOME);
        assert_eq!(resolve_input("https://example.com/a b"), "https://example.com/a b");
        assert_eq!(resolve_input("youtube.com/watch?v=1"), "https://youtube.com/watch?v=1");
        assert_eq!(resolve_input("youtu.be"), "https://youtu.be");
        assert_eq!(
            resolve_input("rust 教程"),
            "https://www.youtube.com/results?search_query=rust+%E6%95%99%E7%A8%8B"
        );
        assert_eq!(
            resolve_input("lofi"),
            "https://www.youtube.com/results?search_query=lofi"
        );
        // Not an http(s) address, so it is searched for rather than opened.
        assert_eq!(
            resolve_input("javascript:alert(1)"),
            "https://www.youtube.com/results?search_query=javascript%3Aalert%281%29"
        );
        assert_eq!(
            resolve_input("a..b"),
            "https://www.youtube.com/results?search_query=a..b"
        );
    }
}
