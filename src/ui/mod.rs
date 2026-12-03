//! WebView2 interface for NEXUS MC.
//!
//! The HTML/CSS/JavaScript front-end is embedded at compile time. It never
//! talks to the network or stores launcher state itself: every action is a
//! JSON command sent through `window.ipc.postMessage`. A dedicated backend
//! thread executes the command using the existing launcher modules and pushes
//! the complete UI state back into the page. Rust stays the single source of
//! truth for instances, downloads, Java and the game process.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::Context;
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{json, Value};
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::window::{Icon, Theme, WindowBuilder};
use wry::{WebContext, WebViewBuilder};

use crate::config::{normalize_ui_theme, validate_nickname, AppConfig, ClassicBackground};
use crate::downloader::Downloader;
use crate::instance_manager::{Instance, InstanceManager, LoaderKind};
use crate::metadata::MetadataCache;
use crate::minecraft_core::installer::{
    install_instance, InstallEvent, InstallEventSink, InstallOutcome,
};
use crate::minecraft_core::types::VersionManifest;
use crate::modrinth::api::ModrinthApi;
use crate::modrinth::dependencies::{self, ResolveOptions};
use crate::modrinth::filter;
use crate::modrinth::installed::{self, InstalledManifest, LocalFileCache, LocalFileCacheEntry};
use crate::modrinth::installer::{self, ModrinthProgress, ProgressSink};
use crate::modrinth::models::TagBundle;
use crate::modrinth::search::{self, InstanceContext, SearchFilters, SearchPage};
use crate::server::adoptium;
use crate::server::core::{
    self as server_core, InstallEventSink as ServerEventSink, ServerInstallEvent,
};
use crate::server::files as server_files;
use crate::server::manager::{Server, ServerCore, ServerManager};
use crate::server::modrinth as server_modrinth;
use crate::server::process::{self as server_process, PingInfo, ServerProcess, ServerState};
use crate::util;
use crate::workspace::api::WorkspaceClient;
use crate::workspace::install::{WorkspaceOutcome, WorkspaceProgress};
use crate::workspace::manifest::CatalogPage;
use crate::workspace::store::TokenStore;
use crate::AppPaths;

const HTML: &str = include_str!("index.html");
/// Application logo shown in the sidebar. Served from the embedded binary so
/// the launcher stays a single self-contained executable.
const LOGO_PNG: &[u8] = include_bytes!("logo.png");
/// Raw 128x128 RGBA pixels for the window/taskbar icon.
const WINDOW_ICON_RGBA: &[u8] = include_bytes!("window_icon.rgba");
/// Optional Neon backdrop module. It is only executed after a dynamic import
/// from the page, which happens exclusively when the `neon` theme is active.
const NEON_BACKGROUND_JS: &str = include_str!("neon_background.js");
/// Neon backdrop parameter schema/state. Tiny and dependency-free, so the
/// settings panel can use it even before the WebGL module is loaded.
const NEON_CONFIG_JS: &str = include_str!("neon_config.js");
/// Vendored Three.js build (r160, MIT). Served from memory so the launcher
/// never needs a network request or an external asset folder.
const THREE_MODULE_JS: &str = include_str!("vendor/three.module.js");

/// Vendored Three.js addons used by the Neon backdrop (r160, MIT). Keeping
/// them in the binary guarantees the 3D scene works fully offline.
const THREE_ADDONS: &[(&str, &str)] = &[
    (
        "/vendor/three/addons/postprocessing/EffectComposer.js",
        include_str!("vendor/three/addons/postprocessing/EffectComposer.js"),
    ),
    (
        "/vendor/three/addons/postprocessing/RenderPass.js",
        include_str!("vendor/three/addons/postprocessing/RenderPass.js"),
    ),
    (
        "/vendor/three/addons/postprocessing/UnrealBloomPass.js",
        include_str!("vendor/three/addons/postprocessing/UnrealBloomPass.js"),
    ),
    (
        "/vendor/three/addons/postprocessing/ShaderPass.js",
        include_str!("vendor/three/addons/postprocessing/ShaderPass.js"),
    ),
    (
        "/vendor/three/addons/postprocessing/OutputPass.js",
        include_str!("vendor/three/addons/postprocessing/OutputPass.js"),
    ),
    (
        "/vendor/three/addons/postprocessing/Pass.js",
        include_str!("vendor/three/addons/postprocessing/Pass.js"),
    ),
    (
        "/vendor/three/addons/postprocessing/MaskPass.js",
        include_str!("vendor/three/addons/postprocessing/MaskPass.js"),
    ),
    (
        "/vendor/three/addons/shaders/CopyShader.js",
        include_str!("vendor/three/addons/shaders/CopyShader.js"),
    ),
    (
        "/vendor/three/addons/shaders/LuminosityHighPassShader.js",
        include_str!("vendor/three/addons/shaders/LuminosityHighPassShader.js"),
    ),
    (
        "/vendor/three/addons/shaders/OutputShader.js",
        include_str!("vendor/three/addons/shaders/OutputShader.js"),
    ),
    (
        "/vendor/three/addons/environments/RoomEnvironment.js",
        include_str!("vendor/three/addons/environments/RoomEnvironment.js"),
    ),
    (
        "/vendor/three/addons/utils/BufferGeometryUtils.js",
        include_str!("vendor/three/addons/utils/BufferGeometryUtils.js"),
    ),
];
const UI_PROTOCOL: &str = "nexus";
const UI_URL: &str = "nexus://localhost/index.html";
const CLASSIC_BACKGROUND_ROUTE: &str = "/classic-background";
/// Upload caps for a user-provided Classic backdrop. The payload travels as
/// base64 through the IPC bridge, so keep it modest enough to stay responsive.
const MAX_CLASSIC_IMAGE_BYTES: u64 = 24 * 1024 * 1024;
const MAX_CLASSIC_VIDEO_BYTES: u64 = 64 * 1024 * 1024;
const MAX_ACTIVITY: usize = 60;
const MAX_OPERATIONS: usize = 12;
const CHILD_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Serve the embedded front-end files from a private HTTP-like origin. The
/// custom protocol is required for ES modules and import maps: `with_html`
/// has no stable base URL, so relative module specifiers would not resolve.
fn ui_asset(path: &str) -> wry::http::Response<Cow<'static, [u8]>> {
    if let Some((_, body)) = THREE_ADDONS.iter().find(|(route, _)| *route == path) {
        return wry::http::Response::builder()
            .status(200)
            .header("Content-Type", "text/javascript; charset=utf-8")
            .header("Cache-Control", "no-store")
            .body(Cow::Borrowed(body.as_bytes()))
            .expect("three addon asset response");
    }
    if path == "/logo.png" {
        return wry::http::Response::builder()
            .status(200)
            .header("Content-Type", "image/png")
            .header("Cache-Control", "no-store")
            .body(Cow::Borrowed(LOGO_PNG))
            .expect("logo asset response");
    }
    let (body, content_type): (&'static str, &'static str) = match path {
        "/" | "/index.html" => (HTML, "text/html; charset=utf-8"),
        "/neon_background.js" => (NEON_BACKGROUND_JS, "text/javascript; charset=utf-8"),
        "/neon_config.js" => (NEON_CONFIG_JS, "text/javascript; charset=utf-8"),
        "/vendor/three.module.js" => (THREE_MODULE_JS, "text/javascript; charset=utf-8"),
        _ => {
            return wry::http::Response::builder()
                .status(404)
                .header("Content-Type", "text/plain; charset=utf-8")
                .body(Cow::Borrowed(&b"Not found"[..]))
                .expect("static 404 response");
        }
    };
    wry::http::Response::builder()
        .status(200)
        .header("Content-Type", content_type)
        .header("Cache-Control", "no-store")
        .body(Cow::Borrowed(body.as_bytes()))
        .expect("static asset response")
}

/// Serve the Classic backdrop from the launcher data directory. Only files
/// created by the launcher (`media-<timestamp>.<known extension>`, plus the
/// legacy `media.<extension>` name) are considered, so the route can never be
/// used to read arbitrary paths.
fn classic_background_asset(
    dir: &Path,
    range_header: Option<&str>,
) -> wry::http::Response<Cow<'static, [u8]>> {
    let found = std::fs::read_dir(dir).ok().and_then(|entries| {
        entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let path = entry.path();
                let name = path.file_name()?.to_str()?;
                let rank = classic_background_file_rank(name)?;
                let extension = path.extension()?.to_str()?.to_ascii_lowercase();
                let content_type = classic_background_content_type(&extension)?;
                Some((rank, path, content_type))
            })
            .max_by_key(|(rank, _, _)| *rank)
            .map(|(_, path, content_type)| (path, content_type))
    });
    let Some((path, content_type)) = found else {
        return wry::http::Response::builder()
            .status(404)
            .header("Content-Type", "text/plain; charset=utf-8")
            .header("Cache-Control", "no-store")
            .body(Cow::Borrowed(&b"Not found"[..]))
            .expect("missing classic background response");
    };
    let Ok(metadata) = std::fs::metadata(&path) else {
        return wry::http::Response::builder()
            .status(500)
            .header("Content-Type", "text/plain; charset=utf-8")
            .header("Cache-Control", "no-store")
            .body(Cow::Borrowed(&b"Read error"[..]))
            .expect("classic background error response");
    };
    let size = metadata.len();
    if let Some((start, end)) = classic_background_range(range_header, size) {
        let length = end - start + 1;
        match read_classic_background_slice(&path, start, length) {
            Ok(bytes) => wry::http::Response::builder()
                .status(206)
                .header("Content-Type", content_type)
                .header("Cache-Control", "no-store")
                .header("Accept-Ranges", "bytes")
                .header("Content-Range", format!("bytes {start}-{end}/{size}"))
                .header("Content-Length", length.to_string())
                .body(Cow::Owned(bytes))
                .expect("classic background range response"),
            Err(error) => {
                log::warn!(
                    "Не удалось прочитать фрагмент Classic-фона {}: {error}",
                    path.display()
                );
                wry::http::Response::builder()
                    .status(500)
                    .header("Content-Type", "text/plain; charset=utf-8")
                    .header("Cache-Control", "no-store")
                    .body(Cow::Borrowed(&b"Read error"[..]))
                    .expect("classic background range error response")
            }
        }
    } else if range_header.is_some() {
        wry::http::Response::builder()
            .status(416)
            .header("Content-Type", "text/plain; charset=utf-8")
            .header("Cache-Control", "no-store")
            .header("Accept-Ranges", "bytes")
            .header("Content-Range", format!("bytes */{size}"))
            .body(Cow::Borrowed(&b"Range not satisfiable"[..]))
            .expect("classic background range rejection")
    } else {
        match std::fs::read(&path) {
            Ok(bytes) => wry::http::Response::builder()
                .status(200)
                .header("Content-Type", content_type)
                .header("Cache-Control", "no-store")
                .header("Accept-Ranges", "bytes")
                .header("Content-Length", bytes.len().to_string())
                .body(Cow::Owned(bytes))
                .expect("classic background response"),
            Err(error) => {
                log::warn!(
                    "Не удалось прочитать Classic-фон {}: {error}",
                    path.display()
                );
                wry::http::Response::builder()
                    .status(500)
                    .header("Content-Type", "text/plain; charset=utf-8")
                    .header("Cache-Control", "no-store")
                    .body(Cow::Borrowed(&b"Read error"[..]))
                    .expect("classic background error response")
            }
        }
    }
}

/// Parse a single `Range: bytes=...` span. Returns inclusive bounds.
fn classic_background_range(header: Option<&str>, size: u64) -> Option<(u64, u64)> {
    if size == 0 {
        return None;
    }
    let value = header?.trim();
    let value = value.strip_prefix("bytes=")?;
    let (start, end) = value.split_once('-')?;
    if start.trim().is_empty() {
        let suffix: u64 = end.trim().parse().ok()?;
        if suffix == 0 {
            return None;
        }
        return Some((size.saturating_sub(suffix), size - 1));
    }
    let start: u64 = start.trim().parse().ok()?;
    if start >= size {
        return None;
    }
    let end = if end.trim().is_empty() {
        size - 1
    } else {
        end.trim().parse::<u64>().ok()?.min(size - 1)
    };
    if end < start {
        return None;
    }
    Some((start, end))
}

fn read_classic_background_slice(path: &Path, start: u64, length: u64) -> std::io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = vec![0u8; length as usize];
    file.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// Map an uploaded file to a safe in-app extension. The MIME type reported by
/// the browser wins; the original file extension is only a fallback for empty
/// or generic MIME types.
fn classic_background_format(mime: &str, file_name: &str) -> Option<(&'static str, &'static str)> {
    let mime = mime.trim().to_ascii_lowercase();
    let extension = Path::new(file_name)
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match mime.as_str() {
        "image/png" => Some(("image", "png")),
        "image/jpeg" => Some(("image", "jpg")),
        "image/webp" => Some(("image", "webp")),
        "image/gif" => Some(("image", "gif")),
        "image/avif" => Some(("image", "avif")),
        "image/bmp" => Some(("image", "bmp")),
        "video/mp4" => Some(("video", "mp4")),
        "video/webm" => Some(("video", "webm")),
        "video/ogg" => Some(("video", "ogv")),
        "video/quicktime" => Some(("video", "mov")),
        _ => match extension.as_str() {
            "png" => Some(("image", "png")),
            "jpg" | "jpeg" => Some(("image", "jpg")),
            "webp" => Some(("image", "webp")),
            "gif" => Some(("image", "gif")),
            "avif" => Some(("image", "avif")),
            "bmp" => Some(("image", "bmp")),
            "mp4" | "m4v" => Some(("video", "mp4")),
            "webm" => Some(("video", "webm")),
            "ogv" | "ogg" => Some(("video", "ogv")),
            "mov" => Some(("video", "mov")),
            _ => None,
        },
    }
}

fn classic_background_content_type(extension: &str) -> Option<&'static str> {
    match extension {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        "avif" => Some("image/avif"),
        "bmp" => Some("image/bmp"),
        "mp4" | "m4v" => Some("video/mp4"),
        "webm" => Some("video/webm"),
        "ogv" | "ogg" => Some("video/ogg"),
        "mov" => Some("video/quicktime"),
        _ => None,
    }
}

/// Keep the URL relative. wry navigates the page through a rewritten
/// `http://nexus.localhost` origin on Windows, so an absolute `nexus://` URL
/// in a subresource is not intercepted and the image/video never loads.
fn classic_background_url(updated_ms: i64) -> String {
    format!("{CLASSIC_BACKGROUND_ROUTE}?v={updated_ms}")
}

fn classic_background_file_rank(name: &str) -> Option<i64> {
    if let Some(rest) = name.strip_prefix("media-") {
        let stamp = rest.split('.').next().unwrap_or_default();
        return stamp.parse::<i64>().ok();
    }
    // Older fixed-name layout; never preferred over a timestamped upload.
    name.starts_with("media.").then_some(0)
}

fn remove_classic_background_media(dir: &Path, keep: Option<&str>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
            continue;
        };
        if classic_background_file_rank(name).is_none() || keep == Some(name) {
            continue;
        }
        if let Err(error) = std::fs::remove_file(&path) {
            // A playing video may still hold the previous file open. It is
            // removed on the next upload or clear, so this is not fatal.
            log::warn!(
                "Не удалось удалить старый Classic-фон {}: {error}",
                path.display()
            );
        }
    }
}

pub fn run(paths: AppPaths, config: AppConfig) -> anyhow::Result<()> {
    let event_loop = EventLoopBuilder::<UiEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    let window = WindowBuilder::new()
        .with_title("NEXUS MC")
        .with_inner_size(LogicalSize::new(1280.0, 860.0))
        .with_min_inner_size(LogicalSize::new(420.0, 520.0))
        .with_theme(Some(Theme::Dark))
        .with_window_icon(Icon::from_rgba(WINDOW_ICON_RGBA.to_vec(), 128, 128).ok())
        .build(&event_loop)
        .context("Не удалось создать окно лаунчера")?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .context("Не удалось создать async runtime интерфейса")?;

    let modrinth_api = ModrinthApi::new(
        paths.cache.join("modrinth"),
        config.modrinth_api_base.clone(),
    )
    .context("Не удалось подготовить клиент Modrinth")?;

    let (tx, rx) = mpsc::channel::<BackendMsg>();
    let backend_tx = tx.clone();
    let backend_proxy = proxy.clone();
    let webview_data_dir = paths.root.join("webview");
    // Keep a copy for the protocol handler; the original paths value is moved
    // into the backend thread below.
    let classic_background_dir = paths.classic_background_dir();
    // The first paint must already know the saved theme. The page keeps a
    // localStorage mirror for its pre-render script; seed it from the config
    // so a cleared webview cache cannot cause a classic flash in Neon.
    let initial_theme = config.ui_theme.clone();
    std::thread::Builder::new()
        .name("nexus-backend".to_string())
        .spawn(move || {
            let backend = Backend::new(
                paths,
                config,
                runtime,
                backend_tx,
                backend_proxy,
                modrinth_api,
            );
            backend.run(rx);
        })
        .context("Не удалось запустить backend-поток интерфейса")?;

    let ipc_tx = tx;
    let mut web_context = WebContext::new(Some(webview_data_dir));
    let builder = WebViewBuilder::new_with_web_context(&mut web_context)
        .with_initialization_script(format!(
            "try {{ if (!localStorage.getItem('nexus.ui.theme')) localStorage.setItem('nexus.ui.theme', {}); }} catch (_) {{}}",
            serde_json::to_string(&initial_theme).unwrap_or_else(|_| "\"classic\"".to_string())
        ))
        .with_custom_protocol(UI_PROTOCOL.to_string(), move |_webview_id, request| {
            if request.uri().path() == CLASSIC_BACKGROUND_ROUTE {
                let range = request
                    .headers()
                    .get("range")
                    .and_then(|value| value.to_str().ok());
                classic_background_asset(&classic_background_dir, range)
            } else {
                ui_asset(request.uri().path())
            }
        })
        .with_url(UI_URL)
        .with_background_color((6, 3, 18, 255))
        .with_devtools(cfg!(debug_assertions))
        .with_ipc_handler(move |request| {
            let _ = ipc_tx.send(BackendMsg::Ipc(request.body().clone()));
        });
    let webview = builder.build(&window).context(
        "Не удалось создать WebView2. Установите Microsoft Edge WebView2 Runtime и повторите запуск",
    )?;

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => *control_flow = ControlFlow::Exit,
            Event::WindowEvent {
                event: WindowEvent::Focused(focused),
                ..
            } => {
                // Pause the Neon backdrop when the launcher loses focus. The
                // page also watches `visibilitychange`; both paths are no-ops
                // when the classic theme is active.
                let script = format!(
                    "window.__nexusSetNeonPaused && window.__nexusSetNeonPaused({});",
                    if focused { "false" } else { "true" }
                );
                if let Err(error) = webview.evaluate_script(&script) {
                    log::debug!("Не удалось передать состояние фокуса в интерфейс: {error}");
                }
            }
            Event::UserEvent(UiEvent::Script(script)) => {
                if let Err(error) = webview.evaluate_script(&script) {
                    log::warn!("Не удалось передать событие в интерфейс: {error}");
                }
            }
            Event::UserEvent(UiEvent::Exit) => *control_flow = ControlFlow::Exit,
            _ => {}
        }
    });
}

enum UiEvent {
    Script(String),
    Exit,
}

enum BackendMsg {
    Ipc(String),
    Versions {
        result: Result<VersionManifest, String>,
    },
    LoaderBuilds {
        key: String,
        result: Result<LoaderCacheEntry, String>,
    },
    LoaderAvailability {
        id: u64,
        result: Result<Value, String>,
    },
    InstallProgress {
        id: u64,
        event: InstallEvent,
    },
    InstallFinished {
        id: u64,
        instance: String,
        result: Box<Result<InstallOutcome, String>>,
    },
    ModrinthResult {
        id: u64,
        result: Box<Result<Value, String>>,
        operation: Option<u64>,
        store_tags: bool,
        activity: Option<(String, &'static str)>,
    },
    LookupResult {
        id: u64,
        result: Box<Result<Value, String>>,
    },
    ModrinthProgress {
        operation: u64,
        event: ModrinthProgress,
    },
    ServerCoreResult {
        id: u64,
        result: Box<Result<Value, String>>,
    },
    ServerResult {
        id: u64,
        result: Box<Result<Value, String>>,
    },
    ServerInstallProgress {
        operation: u64,
        event: ServerInstallEvent,
    },
    ServerInstallDone {
        operation: u64,
        name: String,
        result: Box<Result<crate::server::core::InstallOutcome, String>>,
    },
    ServerContentDone {
        operation: u64,
        name: String,
        result: Box<Result<String, String>>,
    },
    ServerPing {
        name: String,
        result: Box<Result<PingInfo, String>>,
    },
    ServerDisk {
        name: String,
        bytes: u64,
    },
    WorkspaceResult {
        id: Option<u64>,
        kind: WorkspaceResultKind,
        result: Box<Result<Value, String>>,
        activity: Option<(String, &'static str)>,
    },
    WorkspaceProgress {
        operation: u64,
        event: WorkspaceProgress,
    },
    WorkspaceDone {
        operation: u64,
        instance: Option<String>,
        result: Box<Result<WorkspaceOutcome, String>>,
    },
}

enum WorkspaceResultKind {
    Catalog,
    Details,
    Icon(String),
    Connect {
        base_url: String,
        username: String,
        token: String,
    },
}

#[derive(Deserialize)]
struct IpcRequest {
    id: u64,
    cmd: String,
    #[serde(default)]
    args: Value,
}

#[derive(Clone)]
struct LoaderInfo {
    version: String,
    build: String,
    label: String,
    channel: String,
    recommended: bool,
    latest: bool,
}

#[derive(Clone)]
struct LoaderCacheEntry {
    builds: Vec<LoaderInfo>,
    default_version: Option<String>,
}

struct Operation {
    id: u64,
    kind: String,
    instance: String,
    title: String,
    phase: String,
    message: String,
    completed: u64,
    total: u64,
    bytes_downloaded: u64,
    bytes_total: u64,
    started_at_ms: i64,
    finished: Option<Result<String, String>>,
    finished_at_ms: Option<i64>,
}

struct Activity {
    id: u64,
    text: String,
    kind: &'static str,
    at_ms: i64,
}

#[derive(Clone)]
struct JavaInfo {
    component: String,
    version_name: String,
    major: u32,
    path: String,
}

#[derive(Clone, Debug, Default)]
struct ServerLive {
    cpu_percent: f32,
    memory_bytes: u64,
    run_time_secs: u64,
    net_rx_bps: f64,
    net_tx_bps: f64,
    players_online: Option<u32>,
    max_players: Option<u32>,
    player_names: Vec<String>,
    tps: Option<f32>,
    mspt: Option<f32>,
    ping_ms: Option<u64>,
    server_version: Option<String>,
    motd: Option<String>,
    ping_error: Option<String>,
    disk_bytes: u64,
    disk_at_ms: Option<i64>,
}

struct Backend {
    paths: AppPaths,
    config: AppConfig,
    manager: InstanceManager,
    instances: Vec<Instance>,
    selected: Option<String>,
    versions: Option<VersionManifest>,
    versions_loading: bool,
    versions_error: Option<String>,
    versions_waiters: Vec<u64>,
    loader_cache: HashMap<String, LoaderCacheEntry>,
    loader_loading: HashSet<String>,
    loader_waiters: HashMap<String, Vec<u64>>,
    java_runtimes: Vec<JavaInfo>,
    operations: Vec<Operation>,
    next_operation_id: u64,
    child: Option<Child>,
    running_instance: Option<String>,
    running_pid: Option<u32>,
    activity: Vec<Activity>,
    next_activity_id: u64,
    startup_error: Option<String>,
    exit_requested: bool,
    runtime: tokio::runtime::Runtime,
    tx: Sender<BackendMsg>,
    proxy: EventLoopProxy<UiEvent>,
    modrinth_api: ModrinthApi,
    modrinth_tags: Option<TagBundle>,
    server_manager: ServerManager,
    servers: Vec<Server>,
    selected_server: Option<String>,
    server_runtimes: HashMap<String, ServerProcess>,
    server_operations: Vec<Operation>,
    server_live: HashMap<String, ServerLive>,
    server_system: sysinfo::System,
    server_networks: sysinfo::Networks,
    server_net_last: Option<(Instant, server_process::NetworkSample)>,
    server_disk_pending: HashSet<String>,
    server_disk_at: HashMap<String, Instant>,
    server_ping_at: HashMap<String, Instant>,
    server_ping_inflight: HashSet<String>,
    server_metrics_at: HashMap<String, Instant>,
    server_restart_at: HashMap<String, Instant>,
    server_progress_at: HashMap<u64, Instant>,
    workspace_catalog: Option<CatalogPage>,
    workspace_catalog_loading: bool,
    workspace_catalog_error: Option<String>,
    workspace_icons: HashMap<String, String>,
}

impl Backend {
    fn new(
        paths: AppPaths,
        config: AppConfig,
        runtime: tokio::runtime::Runtime,
        tx: Sender<BackendMsg>,
        proxy: EventLoopProxy<UiEvent>,
        modrinth_api: ModrinthApi,
    ) -> Self {
        let manager = InstanceManager::new(config.resolved_instances_dir(&paths));
        let mut startup_error = None;
        let instances = match manager.ensure_root().and_then(|_| manager.list()) {
            Ok(instances) => instances,
            Err(error) => {
                startup_error = Some(format!("{error:#}"));
                Vec::new()
            }
        };
        let server_manager = ServerManager::new(config.resolved_servers_dir(&paths));
        let servers = match server_manager
            .ensure_root()
            .and_then(|_| server_manager.list())
        {
            Ok(servers) => servers,
            Err(error) => {
                if startup_error.is_none() {
                    startup_error = Some(format!("{error:#}"));
                }
                Vec::new()
            }
        };
        let selected = instances
            .first()
            .map(|instance| instance.config.name.clone());
        let selected_server = servers.first().map(|server| server.config.name.clone());
        let mut backend = Self {
            java_runtimes: scan_java_runtimes(&paths),
            paths,
            config,
            manager,
            instances,
            selected,
            versions: None,
            versions_loading: false,
            versions_error: None,
            versions_waiters: Vec::new(),
            loader_cache: HashMap::new(),
            loader_loading: HashSet::new(),
            loader_waiters: HashMap::new(),
            operations: Vec::new(),
            next_operation_id: 1,
            child: None,
            running_instance: None,
            running_pid: None,
            activity: Vec::new(),
            next_activity_id: 1,
            startup_error,
            exit_requested: false,
            runtime,
            tx,
            proxy,
            modrinth_api,
            modrinth_tags: None,
            server_manager,
            servers,
            selected_server,
            server_runtimes: HashMap::new(),
            server_operations: Vec::new(),
            server_live: HashMap::new(),
            server_system: sysinfo::System::new_all(),
            server_networks: server_process::new_networks(),
            server_net_last: None,
            server_disk_pending: HashSet::new(),
            server_disk_at: HashMap::new(),
            server_ping_at: HashMap::new(),
            server_ping_inflight: HashSet::new(),
            server_metrics_at: HashMap::new(),
            server_restart_at: HashMap::new(),
            server_progress_at: HashMap::new(),
            workspace_catalog: None,
            workspace_catalog_loading: false,
            workspace_catalog_error: None,
            workspace_icons: HashMap::new(),
        };
        let _ = backend.refresh_instances(None);
        backend.push_activity("Лаунчер запущен", "info");
        backend
    }

    fn run(mut self, rx: Receiver<BackendMsg>) {
        loop {
            match rx.recv_timeout(CHILD_POLL_INTERVAL) {
                Ok(message) => self.handle(message),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            while let Ok(message) = rx.try_recv() {
                self.handle(message);
            }
            self.poll_child();
            self.poll_servers();
        }
    }

    fn handle(&mut self, message: BackendMsg) {
        match message {
            BackendMsg::Ipc(raw) => self.handle_ipc(&raw),
            BackendMsg::Versions { result } => self.finish_versions(result),
            BackendMsg::LoaderBuilds { key, result } => self.finish_loader_builds(key, result),
            BackendMsg::LoaderAvailability { id, result } => match result {
                Ok(payload) => self.reply_ok(id, payload),
                Err(error) => self.reply_err(id, error),
            },
            BackendMsg::InstallProgress { id, event } => {
                if let Some(operation) = self.operation_mut(id) {
                    operation.phase = event.phase;
                    operation.message = event.message;
                    operation.completed = event.completed;
                    operation.total = event.total;
                    operation.bytes_downloaded = event.bytes_downloaded;
                    operation.bytes_total = event.bytes_total;
                    self.emit_state();
                }
            }
            BackendMsg::InstallFinished {
                id,
                instance,
                result,
            } => self.finish_install(id, &instance, *result),
            BackendMsg::ModrinthResult {
                id,
                result,
                operation,
                store_tags,
                activity,
            } => self.finish_modrinth(id, *result, operation, store_tags, activity),
            BackendMsg::LookupResult { id, result } => match *result {
                Ok(data) => self.reply_ok(id, data),
                Err(error) => {
                    log::debug!("Поиск метаданных компонентов не удался: {error}");
                    self.reply_err(id, error);
                }
            },
            BackendMsg::ModrinthProgress { operation, event } => {
                if let Some(operation) = self.operation_mut(operation) {
                    operation.phase = event.phase;
                    operation.message = event.message;
                    operation.completed = event.completed;
                    operation.total = event.total;
                    operation.bytes_downloaded = event.bytes_downloaded;
                    operation.bytes_total = event.bytes_total;
                    self.emit_state();
                }
            }
            BackendMsg::ServerCoreResult { id, result } => match *result {
                Ok(data) => self.reply_ok(id, data),
                Err(error) => {
                    self.push_activity(error.clone(), "error");
                    self.emit_state();
                    self.reply_err(id, error);
                }
            },
            BackendMsg::ServerResult { id, result } => match *result {
                Ok(data) => self.reply_ok(id, data),
                Err(error) => {
                    self.push_activity(error.clone(), "error");
                    self.emit_state();
                    self.reply_err(id, error);
                }
            },
            BackendMsg::ServerInstallProgress {
                operation: id,
                event,
            } => {
                let important = matches!(event.phase.as_str(), "done" | "error");
                let mut update = true;
                if let Some(operation) = self
                    .server_operations
                    .iter_mut()
                    .find(|operation| operation.id == id)
                {
                    operation.phase = event.phase.clone();
                    operation.message = event.message;
                    operation.completed = event.completed;
                    operation.total = event.total;
                    operation.bytes_downloaded = event.bytes_downloaded;
                    operation.bytes_total = event.bytes_total;
                } else {
                    update = false;
                }
                if update {
                    let now = Instant::now();
                    let allowed = important
                        || self
                            .server_progress_at
                            .get(&id)
                            .map(|last| last.elapsed() >= Duration::from_millis(180))
                            .unwrap_or(true);
                    if allowed {
                        self.server_progress_at.insert(id, now);
                        self.emit_state();
                    }
                }
            }
            BackendMsg::ServerInstallDone {
                operation,
                name,
                result,
            } => self.finish_server_install(operation, &name, *result),
            BackendMsg::ServerContentDone {
                operation,
                name,
                result,
            } => {
                self.finish_server_operation(operation, &name, *result, "Установка контента");
            }
            BackendMsg::ServerPing { name, result } => {
                self.server_ping_inflight.remove(&name);
                let state = self.server_state(&name);
                let live = self.server_live.entry(name.clone()).or_default();
                match *result {
                    Ok(info) => {
                        live.players_online = Some(info.online);
                        live.max_players = Some(info.max);
                        live.player_names = info.names;
                        live.ping_ms = Some(info.latency_ms);
                        live.server_version = info.version;
                        live.motd = info.motd;
                        live.ping_error = None;
                        if let Some(runtime) = self.server_runtimes.get_mut(&name) {
                            if runtime.state == ServerState::Starting {
                                runtime.state = ServerState::Online;
                                self.push_activity(format!("Сервер «{name}» онлайн"), "success");
                            }
                        }
                        self.emit_state();
                    }
                    Err(error) => {
                        // A starting server does not listen yet; this is not an
                        // error the user should see. Keep the reason only for
                        // diagnostic payloads while the server claims Online.
                        live.ping_error = if state == ServerState::Online {
                            Some(error)
                        } else {
                            None
                        };
                    }
                }
            }
            BackendMsg::ServerDisk { name, bytes } => {
                self.server_disk_pending.remove(&name);
                let live = self.server_live.entry(name).or_default();
                live.disk_bytes = bytes;
                live.disk_at_ms = Some(now_ms());
                self.emit_state();
            }
            BackendMsg::WorkspaceResult {
                id,
                kind,
                result,
                activity,
            } => self.finish_workspace(id, kind, *result, activity),
            BackendMsg::WorkspaceProgress { operation, event } => {
                if let Some(operation) = self.operation_mut(operation) {
                    operation.phase = event.phase;
                    operation.message = event.message;
                    operation.completed = event.completed;
                    operation.total = event.total;
                    operation.bytes_downloaded = event.bytes_downloaded;
                    operation.bytes_total = event.bytes_total;
                    self.emit_state();
                }
            }
            BackendMsg::WorkspaceDone {
                operation,
                instance,
                result,
            } => self.finish_workspace_operation(operation, instance, *result),
        }
    }

    fn handle_ipc(&mut self, raw: &str) {
        let request: IpcRequest = match serde_json::from_str(raw) {
            Ok(request) => request,
            Err(error) => {
                log::warn!("Некорректная команда интерфейса: {error}");
                return;
            }
        };
        log::debug!("UI → {}", request.cmd);
        let result = match request.cmd.as_str() {
            "bootstrap" => Ok(self.state_json()),
            "refresh_instances" => self.cmd_refresh_instances(),
            "select_instance" => self.cmd_select_instance(&request.args),
            "create_instance" => self.cmd_create_instance(&request.args),
            "delete_instance" => self.cmd_delete_instance(&request.args),
            "rename_instance" => self.cmd_rename_instance(&request.args),
            "install_instance" => self.cmd_install_instance(&request.args),
            "launch_instance" => self.cmd_launch_instance(&request.args),
            "stop_instance" => self.cmd_stop_instance(),
            "save_instance_settings" => self.cmd_save_instance_settings(&request.args),
            "save_settings" => self.cmd_save_settings(&request.args),
            "set_ui_theme" => self.cmd_set_ui_theme(&request.args),
            "classic_background_set" => self.cmd_classic_background_set(&request.args),
            "classic_background_clear" => self.cmd_classic_background_clear(),
            "complete_welcome" => self.cmd_complete_welcome(&request.args),
            "instance_details" => self.cmd_instance_details(&request.args),
            "instance_components" => self.cmd_instance_components(&request.args),
            "instance_component_lookup" => {
                self.cmd_instance_component_lookup(request.id, &request.args);
                return;
            }
            "instance_component_delete" => self.cmd_instance_component_delete(&request.args),
            "instance_component_open" => self.cmd_instance_component_open(&request.args),
            "instance_configs" => self.cmd_instance_configs(&request.args),
            "instance_config_read" => self.cmd_instance_config_read(&request.args),
            "instance_config_write" => self.cmd_instance_config_write(&request.args),
            "instance_config_delete" => self.cmd_instance_config_delete(&request.args),
            "instance_logs" => self.cmd_instance_logs(&request.args),
            "open_path" => self.cmd_open_path(&request.args),
            "clear_activity" => self.cmd_clear_activity(),
            "clear_finished_operations" => self.cmd_clear_finished_operations(),
            "versions" => {
                self.cmd_versions(request.id, &request.args);
                return;
            }
            "loader_builds" => {
                self.cmd_loader_builds(request.id, &request.args);
                return;
            }
            "loader_availability" => {
                self.cmd_loader_availability(request.id, &request.args);
                return;
            }
            "modrinth_tags" => {
                self.cmd_modrinth_tags(request.id);
                return;
            }
            "modrinth_search" => {
                self.cmd_modrinth_search(request.id, &request.args);
                return;
            }
            "modrinth_project" => {
                self.cmd_modrinth_project(request.id, &request.args);
                return;
            }
            "modrinth_projects" => {
                self.cmd_modrinth_projects(request.id, &request.args);
                return;
            }
            "modrinth_dependencies" => {
                self.cmd_modrinth_dependencies(request.id, &request.args);
                return;
            }
            "modrinth_install" => {
                self.cmd_modrinth_install(request.id, &request.args);
                return;
            }
            "modrinth_quick_install" => {
                self.cmd_modrinth_quick_install(request.id, &request.args);
                return;
            }
            "modrinth_updates" => {
                self.cmd_modrinth_updates(request.id, &request.args);
                return;
            }
            "modrinth_installed" => self.cmd_modrinth_installed(&request.args),
            "modrinth_uninstall" => self.cmd_modrinth_uninstall(&request.args),
            "workspace_connect" => {
                self.cmd_workspace_connect(request.id, &request.args);
                return;
            }
            "workspace_disconnect" => self.cmd_workspace_disconnect(),
            "workspace_catalog" => {
                self.cmd_workspace_catalog(request.id, &request.args);
                return;
            }
            "workspace_details" => {
                self.cmd_workspace_details(request.id, &request.args);
                return;
            }
            "workspace_icon" => {
                self.cmd_workspace_icon(request.id, &request.args);
                return;
            }
            "workspace_install" => {
                match self.start_workspace_install(&request.args) {
                    Ok(data) => self.reply_ok(request.id, data),
                    Err(error) => {
                        self.push_activity(error.clone(), "error");
                        self.emit_state();
                        self.reply_err(request.id, error);
                    }
                }
                return;
            }
            "workspace_update" => {
                match self.start_workspace_update(&request.args) {
                    Ok(data) => self.reply_ok(request.id, data),
                    Err(error) => {
                        self.push_activity(error.clone(), "error");
                        self.emit_state();
                        self.reply_err(request.id, error);
                    }
                }
                return;
            }
            "open_url" => self.cmd_open_url(&request.args),
            "server_refresh" => self.cmd_server_refresh(),
            "server_select" => self.cmd_server_select(&request.args),
            "server_create" => self.cmd_server_create(&request.args),
            "server_clone" => self.cmd_server_clone(&request.args),
            "server_rename" => self.cmd_server_rename(&request.args),
            "server_delete" => self.cmd_server_delete(&request.args),
            "server_save_settings" => self.cmd_server_save_settings(&request.args),
            "server_start" => self.cmd_server_start(&request.args),
            "server_stop" => self.cmd_server_stop(&request.args),
            "server_restart" => self.cmd_server_restart(&request.args),
            "server_kill" => self.cmd_server_kill(&request.args),
            "server_command" => self.cmd_server_command(&request.args),
            "server_console" => self.cmd_server_console(&request.args),
            "server_console_clear" => self.cmd_server_console_clear(&request.args),
            "server_console_search" => self.cmd_server_console_search(&request.args),
            "server_accept_eula" => self.cmd_server_accept_eula(&request.args),
            "server_poll" => self.cmd_server_poll(&request.args),
            "server_files" => self.cmd_server_files(&request.args),
            "server_file_read" => self.cmd_server_file_read(&request.args),
            "server_file_write" => self.cmd_server_file_write(&request.args),
            "server_file_create" => self.cmd_server_file_create(&request.args),
            "server_file_rename" => self.cmd_server_file_rename(&request.args),
            "server_file_delete" => self.cmd_server_file_delete(&request.args),
            "server_file_upload" => self.cmd_server_file_upload(&request.args),
            "server_file_export" => self.cmd_server_file_export(&request.args),
            "server_backup" => self.start_server_backup(&request.args),
            "server_open_folder" => self.cmd_server_open_folder(&request.args),
            "server_java_runtimes" => self.cmd_server_java_runtimes(),
            "server_modrinth_installed" => self.cmd_server_mr_installed(&request.args),
            "server_modrinth_uninstall" => self.cmd_server_mr_uninstall(&request.args),
            "server_core_versions" => {
                self.cmd_server_core_versions(request.id, &request.args);
                return;
            }
            "server_install" => {
                match self.start_server_install(&request.args) {
                    Ok(data) => self.reply_ok(request.id, data),
                    Err(error) => {
                        self.push_activity(error.clone(), "error");
                        self.emit_state();
                        self.reply_err(request.id, error);
                    }
                }
                return;
            }
            "server_modrinth_search" => {
                self.cmd_server_mr_search(request.id, &request.args);
                return;
            }
            "server_modrinth_project" => {
                self.cmd_server_mr_project(request.id, &request.args);
                return;
            }
            "server_modrinth_plan" => {
                self.cmd_server_mr_plan(request.id, &request.args);
                return;
            }
            "server_modrinth_install" => {
                self.cmd_server_mr_install(request.id, &request.args);
                return;
            }
            "server_modrinth_updates" => {
                self.cmd_server_mr_updates(request.id, &request.args);
                return;
            }
            "server_modrinth_update" => {
                self.cmd_server_mr_update(request.id, &request.args);
                return;
            }
            other => Err(format!("Неизвестная команда: {other}")),
        };
        match result {
            Ok(data) => self.reply_ok(request.id, data),
            Err(error) => {
                self.push_activity(error.clone(), "error");
                self.emit_state();
                self.reply_err(request.id, error);
            }
        }
        if self.exit_requested {
            self.exit_requested = false;
            let _ = self.proxy.send_event(UiEvent::Exit);
        }
    }

    // ---- Commands -----------------------------------------------------

    fn cmd_refresh_instances(&mut self) -> Result<Value, String> {
        self.refresh_instances(None)?;
        self.push_activity("Список инстансов обновлён", "info");
        self.emit_state();
        Ok(Value::Null)
    }

    fn cmd_select_instance(&mut self, args: &Value) -> Result<Value, String> {
        let name = arg_str(args, "name")?;
        if !self
            .instances
            .iter()
            .any(|instance| instance.config.name == name)
        {
            return Err(format!("Инстанс «{name}» не найден"));
        }
        self.selected = Some(name);
        self.emit_state();
        Ok(Value::Null)
    }

    fn cmd_create_instance(&mut self, args: &Value) -> Result<Value, String> {
        let name = arg_str(args, "name")?;
        let mc_version = arg_str(args, "mc_version")?;
        let loader =
            LoaderKind::parse(&arg_str(args, "loader")?).map_err(|error| format!("{error:#}"))?;
        let loader_version = arg_opt_str(args, "loader_version")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let instance = self
            .manager
            .create_with_loader(&name, &mc_version, loader, loader_version.as_deref())
            .map_err(|error| format!("{error:#}"))?;
        let created = instance.config.name.clone();
        self.push_activity(
            format!("Создан инстанс «{created}» (Minecraft {mc_version}, {loader})"),
            "success",
        );
        self.refresh_instances(Some(created.clone()))?;
        self.emit_state();
        Ok(json!({ "name": created }))
    }

    fn cmd_delete_instance(&mut self, args: &Value) -> Result<Value, String> {
        let name = arg_str(args, "name")?;
        if self.running_instance.as_deref() == Some(name.as_str()) {
            return Err("Нельзя удалить запущенный инстанс".to_string());
        }
        if self.has_active_operation(&name) {
            return Err("Дождитесь завершения установки этого инстанса".to_string());
        }
        self.manager
            .delete(&name)
            .map_err(|error| format!("{error:#}"))?;
        if self.selected.as_deref() == Some(name.as_str()) {
            self.selected = None;
        }
        self.operations
            .retain(|operation| operation.instance != name);
        self.push_activity(format!("Инстанс «{name}» удалён"), "success");
        self.refresh_instances(None)?;
        self.emit_state();
        Ok(Value::Null)
    }

    fn cmd_rename_instance(&mut self, args: &Value) -> Result<Value, String> {
        let old_name = arg_str(args, "name")?;
        let new_name = arg_str(args, "new_name")?;
        if self.running_instance.as_deref() == Some(old_name.as_str()) {
            return Err("Нельзя переименовать запущенный инстанс".to_string());
        }
        if self.has_active_operation(&old_name) {
            return Err("Дождитесь завершения установки этого инстанса".to_string());
        }
        let instance = self
            .manager
            .rename(&old_name, &new_name)
            .map_err(|error| format!("{error:#}"))?;
        let renamed = instance.config.name.clone();
        for operation in self.operations.iter_mut() {
            if operation.instance == old_name {
                operation.instance = renamed.clone();
            }
        }
        self.push_activity(
            format!("Инстанс «{old_name}» переименован в «{renamed}»"),
            "success",
        );
        self.refresh_instances(Some(renamed.clone()))?;
        self.emit_state();
        Ok(json!({ "name": renamed }))
    }

    fn cmd_install_instance(&mut self, args: &Value) -> Result<Value, String> {
        let name = arg_str(args, "name")?;
        self.begin_install(&name)?;
        Ok(Value::Null)
    }

    fn cmd_launch_instance(&mut self, args: &Value) -> Result<Value, String> {
        let name = arg_str(args, "name")?;
        self.launch_instance(&name)
    }

    fn cmd_stop_instance(&mut self) -> Result<Value, String> {
        self.stop_instance()?;
        Ok(Value::Null)
    }

    fn cmd_save_instance_settings(&mut self, args: &Value) -> Result<Value, String> {
        let name = arg_str(args, "name")?;
        let memory = args
            .get("memory_mb")
            .and_then(Value::as_u64)
            .ok_or_else(|| "Не указан объём памяти".to_string())?;
        let memory = memory.clamp(512, 65536) as u32;
        let jvm = arg_opt_str(args, "extra_jvm_args").unwrap_or_default();
        self.manager
            .update(&name, |config| {
                config.memory_mb = memory;
                config.extra_jvm_args = jvm;
                Ok(())
            })
            .map_err(|error| format!("{error:#}"))?;
        self.push_activity(format!("Сохранены настройки инстанса «{name}»"), "success");
        self.refresh_instances(Some(name))?;
        self.emit_state();
        Ok(Value::Null)
    }

    fn cmd_save_settings(&mut self, args: &Value) -> Result<Value, String> {
        if self
            .operations
            .iter()
            .any(|operation| operation.finished.is_none())
        {
            return Err("Дождитесь завершения текущих операций".to_string());
        }
        if self.child.is_some() {
            return Err("Сначала закройте запущенную игру".to_string());
        }
        let nickname = arg_str(args, "nickname")?;
        let nickname = validate_nickname(&nickname)?.to_string();
        let instances_dir = arg_str(args, "instances_dir")?;
        let instances_dir = instances_dir.trim();
        if instances_dir.is_empty() {
            return Err("Укажите каталог инстансов".to_string());
        }
        let new_root = if PathBuf::from(instances_dir).is_absolute() {
            PathBuf::from(instances_dir)
        } else {
            self.paths.root.join(instances_dir)
        };
        std::fs::create_dir_all(&new_root)
            .map_err(|error| format!("Не удалось создать каталог: {error}"))?;
        let close_after_launch = args
            .get("close_after_launch")
            .and_then(Value::as_bool)
            .unwrap_or(self.config.close_after_launch);
        let old_root = self.config.resolved_instances_dir(&self.paths);
        self.config.nickname = nickname;
        self.config.instances_dir = new_root.clone();
        self.config.close_after_launch = close_after_launch;
        self.config
            .save(&self.paths)
            .map_err(|error| format!("{error:#}"))?;
        if old_root != new_root {
            self.manager = InstanceManager::new(new_root);
            self.selected = None;
            self.push_activity(
                "Каталог инстансов изменён: существующие сборки не перенесены",
                "warning",
            );
        }
        self.push_activity("Настройки лаунчера сохранены", "success");
        self.refresh_instances(None)?;
        self.emit_state();
        Ok(Value::Null)
    }

    fn cmd_set_ui_theme(&mut self, args: &Value) -> Result<Value, String> {
        let requested = arg_str(args, "theme")?;
        let theme = requested.trim().to_ascii_lowercase();
        if theme != "classic" && theme != "neon" {
            return Err(format!("Неизвестная тема интерфейса: {requested}"));
        }
        if theme == self.config.ui_theme {
            return Ok(json!({ "theme": theme }));
        }
        self.config.ui_theme = theme.clone();
        self.config
            .save(&self.paths)
            .map_err(|error| format!("{error:#}"))?;
        self.emit_state();
        Ok(json!({ "theme": theme }))
    }

    fn cmd_classic_background_set(&mut self, args: &Value) -> Result<Value, String> {
        use base64::Engine;

        let raw_name = arg_str(args, "name")?;
        let mime = arg_str(args, "mime")?;
        let encoded = arg_str(args, "data")?;
        let (kind, extension) = classic_background_format(&mime, &raw_name).ok_or_else(|| {
            "Поддерживаются изображения PNG, JPEG, WebP, GIF, AVIF и видео MP4, WebM, OGG"
                .to_string()
        })?;
        let limit = if kind == "video" {
            MAX_CLASSIC_VIDEO_BYTES
        } else {
            MAX_CLASSIC_IMAGE_BYTES
        };
        // Base64 is roughly 4/3 of the binary size: reject before allocating
        // the decoded buffer when the payload is clearly too large.
        if encoded.len() as u64 > (limit / 3 + 1) * 4 {
            return Err(format!("Файл больше {} МиБ", limit / (1024 * 1024)));
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded.as_bytes())
            .map_err(|error| format!("Не удалось прочитать файл фона: {error}"))?;
        if bytes.is_empty() {
            return Err("Файл фона пуст".to_string());
        }
        if bytes.len() as u64 > limit {
            return Err(format!("Файл больше {} МиБ", limit / (1024 * 1024)));
        }

        let display_name: String = Path::new(raw_name.trim())
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("background")
            .chars()
            .filter(|character| !character.is_control())
            .take(120)
            .collect();
        let display_name = if display_name.trim().is_empty() {
            "background".to_string()
        } else {
            display_name
        };

        let dir = self.paths.classic_background_dir();
        std::fs::create_dir_all(&dir)
            .map_err(|error| format!("Не удалось создать каталог фона: {error}"))?;
        let updated_ms = chrono::Utc::now().timestamp_millis();
        // A new file name avoids Windows sharing violations when the previous
        // video is still open in the WebView. Older files are removed after the
        // config points at the new one (and retried on the next change).
        let media = format!("media-{updated_ms}.{extension}");
        std::fs::write(dir.join(&media), &bytes)
            .map_err(|error| format!("Не удалось сохранить файл фона: {error}"))?;

        self.config.classic_background = Some(ClassicBackground {
            kind: kind.to_string(),
            name: display_name.clone(),
            media: media.clone(),
            updated_ms,
        });
        if let Err(error) = self.config.save(&self.paths) {
            // Do not leave a newer media file that the protocol would prefer
            // over the one still referenced by the old config.
            let _ = std::fs::remove_file(dir.join(&media));
            return Err(format!("{error:#}"));
        }
        remove_classic_background_media(&dir, Some(&media));
        self.push_activity(
            format!("Classic-фон: загружено «{display_name}»"),
            "success",
        );
        self.emit_state();
        Ok(json!({
            "kind": kind,
            "name": display_name,
            "updated_ms": updated_ms,
            "url": classic_background_url(updated_ms),
        }))
    }

    fn cmd_classic_background_clear(&mut self) -> Result<Value, String> {
        let dir = self.paths.classic_background_dir();
        if self.config.classic_background.is_some() {
            self.config.classic_background = None;
            self.config
                .save(&self.paths)
                .map_err(|error| format!("{error:#}"))?;
            self.push_activity("Classic-фон убран", "info");
            self.emit_state();
        }
        if dir.is_dir() {
            remove_classic_background_media(&dir, None);
        }
        Ok(json!({ "cleared": true }))
    }

    fn cmd_complete_welcome(&mut self, args: &Value) -> Result<Value, String> {
        let nickname = arg_str(args, "nickname")?;
        let nickname = validate_nickname(&nickname)?.to_string();
        let theme = normalize_ui_theme(&arg_str(args, "theme")?);
        self.config.nickname = nickname;
        self.config.ui_theme = theme;
        self.config.welcome_completed = true;
        self.config
            .save(&self.paths)
            .map_err(|error| format!("{error:#}"))?;
        self.push_activity("Локальный аккаунт создан. Добро пожаловать!", "success");
        self.emit_state();
        Ok(json!({
            "nickname": self.config.nickname,
            "theme": self.config.ui_theme,
        }))
    }

    fn cmd_instance_details(&mut self, args: &Value) -> Result<Value, String> {
        let name = arg_str(args, "name")?;
        let instance = self
            .manager
            .load(&name)
            .map_err(|error| format!("{error:#}"))?;
        let running = self.running_instance.as_deref() == Some(name.as_str());
        let marker = instance.marker().ok();
        let marker_json = marker.map(|marker| {
            json!({
                "profile_id": marker.profile_id,
                "java_path": marker.java_path,
                "java_major": marker.java_major,
                "classpath_count": marker.classpath.len(),
                "main_class": marker.main_class,
                "asset_index": marker.asset_index,
                "installed_at": marker.installed_at,
            })
        });
        let manifest = InstalledManifest::load(&instance).ok();
        let entries: Vec<_> = manifest
            .as_ref()
            .map(|manifest| manifest.entries.values().cloned().collect())
            .unwrap_or_default();
        let counts = instance_component_counts(&instance, manifest.as_ref());
        Ok(json!({
            "instance": instance_json(&instance, running),
            "marker": marker_json,
            "manifest": entries,
            "component_counts": counts,
        }))
    }

    fn cmd_instance_components(&mut self, args: &Value) -> Result<Value, String> {
        let instance = self.require_instance(args)?;
        let kind = arg_str(args, "kind")?;
        instance_components_payload(&instance, &kind)
    }

    fn cmd_instance_component_lookup(&mut self, id: u64, args: &Value) {
        let instance = match self.require_instance(args) {
            Ok(instance) => instance,
            Err(error) => {
                self.reply_err(id, error);
                return;
            }
        };
        let kind = arg_opt_str(args, "kind").unwrap_or_else(|| "mod".to_string());
        let paths: Vec<String> = args
            .get("paths")
            .and_then(Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if paths.is_empty() {
            self.reply_ok(id, json!({ "files": [] }));
            return;
        }
        let api = self.modrinth_api.clone();
        let tx = self.tx.clone();
        self.runtime.spawn(async move {
            let result = async {
                let directory = component_directory(&kind).map_err(anyhow::Error::msg)?;
                let game_dir = instance.game_dir();
                let prefix = format!("{}/", directory.to_ascii_lowercase());
                let mut cache = LocalFileCache::load(&instance).unwrap_or_else(|error| {
                    log::warn!("Не удалось прочитать кэш локальных файлов: {error:#}");
                    LocalFileCache::default()
                });
                let mut files = Vec::new();
                let mut pending = Vec::new();
                for path in paths {
                    let normalized = path.replace('\\', "/");
                    if !normalized.to_ascii_lowercase().starts_with(&prefix) {
                        continue;
                    }
                    let target = match server_files::resolve(&game_dir, &normalized) {
                        Ok(target) => target,
                        Err(_) => continue,
                    };
                    let Ok(metadata) = std::fs::metadata(&target) else {
                        continue;
                    };
                    if !metadata.is_file() {
                        continue;
                    }
                    let size = metadata.len();
                    let modified_ms = metadata
                        .modified()
                        .ok()
                        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                        .map(|duration| duration.as_millis() as i64)
                        .unwrap_or(0);
                    if let Some(cached) = cache.entry(&normalized, size, modified_ms) {
                        files.push(cache_entry_json(&normalized, cached));
                        continue;
                    }
                    pending.push((normalized, size, modified_ms, target));
                }

                let mut hashed = Vec::new();
                let mut stream = futures_util::stream::iter(pending.into_iter().map(
                    |(path, size, modified_ms, target)| async move {
                        let sha1 =
                            tokio::task::spawn_blocking(move || util::hash_file_sha1(&target))
                                .await
                                .map_err(|error| {
                                    anyhow::anyhow!("Задача хеширования: {error}")
                                })??;
                        Ok::<_, anyhow::Error>((path, size, modified_ms, sha1))
                    },
                ))
                .buffer_unordered(4);
                while let Some(item) = stream.next().await {
                    match item {
                        Ok(value) => hashed.push(value),
                        Err(error) => log::warn!("Не удалось вычислить SHA-1: {error:#}"),
                    }
                }

                let mut unique_hashes = Vec::new();
                let mut seen_hashes = HashSet::new();
                for (_, _, _, sha1) in &hashed {
                    if seen_hashes.insert(sha1.clone()) {
                        unique_hashes.push(sha1.clone());
                    }
                }
                let versions = if unique_hashes.is_empty() {
                    Default::default()
                } else {
                    api.versions_by_hashes(&unique_hashes).await?
                };
                let mut project_ids = Vec::new();
                let mut seen_projects = HashSet::new();
                for version in versions.values() {
                    if seen_projects.insert(version.project_id.clone()) {
                        project_ids.push(version.project_id.clone());
                    }
                }
                let projects = if project_ids.is_empty() {
                    Vec::new()
                } else {
                    api.projects(&project_ids).await.unwrap_or_else(|error| {
                        log::warn!("Не удалось получить иконки Modrinth: {error:#}");
                        Vec::new()
                    })
                };
                let project_map: HashMap<String, _> = projects
                    .into_iter()
                    .map(|project| (project.id.clone(), project))
                    .collect();

                for (path, size, modified_ms, sha1) in hashed {
                    let version = versions.get(&sha1);
                    let project = version.and_then(|version| project_map.get(&version.project_id));
                    let entry = LocalFileCacheEntry {
                        size,
                        modified_ms,
                        sha1: Some(sha1),
                        project_id: version.map(|version| version.project_id.clone()),
                        icon_url: project.and_then(|project| project.icon_url.clone()),
                        client_side: project
                            .map(|project| project.client_side.clone())
                            .unwrap_or_default(),
                        server_side: project
                            .map(|project| project.server_side.clone())
                            .unwrap_or_default(),
                        environment: version
                            .map(|version| version.environment.clone())
                            .unwrap_or(Value::Null),
                        version_id: version.map(|version| version.id.clone()),
                        version_number: version.map(|version| version.version_number.clone()),
                        version_name: version.map(|version| version.name.clone()),
                        version_type: version.map(|version| version.version_type.clone()),
                        date_published: version.map(|version| version.date_published.clone()),
                        filename: version.and_then(|version| {
                            version.primary_file().map(|file| file.filename.clone())
                        }),
                    };
                    files.push(cache_entry_json(&path, &entry));
                    cache.entries.insert(path, entry);
                }
                cache.prune(&game_dir);
                if let Err(error) = cache.save(&instance) {
                    log::warn!("Не удалось сохранить кэш локальных файлов: {error:#}");
                }
                Ok(json!({ "files": files }))
            }
            .await
            .map_err(|error: anyhow::Error| format!("{error:#}"));
            let _ = tx.send(BackendMsg::LookupResult {
                id,
                result: Box::new(result),
            });
        });
    }

    fn cmd_instance_component_delete(&mut self, args: &Value) -> Result<Value, String> {
        let instance = self.require_instance(args)?;
        let name = instance.config.name.clone();
        if self.running_instance.as_deref() == Some(name.as_str()) {
            return Err("Сначала остановите игру, чтобы удалить компонент".to_string());
        }
        if self.has_active_operation(&name) {
            return Err("Дождитесь завершения текущей операции инстанса".to_string());
        }
        let kind = arg_str(args, "kind")?;
        let project_id = arg_opt_str(args, "project_id");
        let path = arg_opt_str(args, "path");
        let removed = match project_id.filter(|value| !value.trim().is_empty()) {
            Some(project_id) => {
                let entry = installed::uninstall(&instance, &project_id)
                    .map_err(|error| format!("{error:#}"))?
                    .ok_or_else(|| "Компонент не найден в манифесте инстанса".to_string())?;
                json!({
                    "managed": true,
                    "title": entry.title,
                    "path": entry.relative_path,
                })
            }
            None => {
                let path = path.ok_or_else(|| "Не указан файл компонента".to_string())?;
                delete_instance_content(&instance, &kind, &path)?;
                json!({ "managed": false, "title": path.clone(), "path": path })
            }
        };
        self.push_activity(
            format!(
                "Из инстанса «{}» удалён компонент «{}»",
                instance.config.name,
                removed
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("компонент")
            ),
            "success",
        );
        self.emit_state();
        Ok(json!({ "removed": removed }))
    }

    fn cmd_instance_component_open(&mut self, args: &Value) -> Result<Value, String> {
        let instance = self.require_instance(args)?;
        let kind = arg_str(args, "kind")?;
        let directory = component_directory(&kind)?;
        let root = instance.game_dir().join(directory);
        let path = arg_opt_str(args, "path");
        let target = match path {
            Some(path) if !path.trim().is_empty() => {
                let resolved = server_files::resolve(&instance.game_dir(), &path)
                    .map_err(|error| format!("{error:#}"))?;
                if !resolved.starts_with(&root) {
                    return Err("Компонент находится вне каталога своего типа".to_string());
                }
                resolved
            }
            _ => root,
        };
        let folder = if target.is_file() {
            target
                .parent()
                .unwrap_or(&instance.game_dir())
                .to_path_buf()
        } else {
            target
        };
        open_folder(&folder)?;
        Ok(Value::Null)
    }

    fn cmd_instance_configs(&mut self, args: &Value) -> Result<Value, String> {
        let instance = self.require_instance(args)?;
        instance_configs_payload(&instance)
    }

    fn cmd_instance_config_read(&mut self, args: &Value) -> Result<Value, String> {
        let instance = self.require_instance(args)?;
        let path = arg_str(args, "path")?;
        ensure_config_path(&path)?;
        let content = server_files::read_text(&instance.game_dir(), &path)
            .map_err(|error| format!("{error:#}"))?;
        Ok(json!({ "content": content }))
    }

    fn cmd_instance_config_write(&mut self, args: &Value) -> Result<Value, String> {
        let instance = self.require_instance(args)?;
        let path = arg_str(args, "path")?;
        ensure_config_path(&path)?;
        let content = args
            .get("content")
            .and_then(Value::as_str)
            .ok_or_else(|| "Не указано содержимое файла".to_string())?;
        server_files::write_text(&instance.game_dir(), &path, content)
            .map_err(|error| format!("{error:#}"))?;
        self.push_activity(
            format!(
                "Сохранён конфигурационный файл {} в «{}»",
                path, instance.config.name
            ),
            "success",
        );
        self.emit_state();
        Ok(Value::Null)
    }

    fn cmd_instance_config_delete(&mut self, args: &Value) -> Result<Value, String> {
        let instance = self.require_instance(args)?;
        let path = arg_str(args, "path")?;
        ensure_config_path(&path)?;
        let target = server_files::resolve(&instance.game_dir(), &path)
            .map_err(|error| format!("{error:#}"))?;
        if !target.is_file() {
            return Err("Это не файл конфигурации".to_string());
        }
        std::fs::remove_file(&target)
            .map_err(|error| format!("Не удалось удалить {}: {error}", target.display()))?;
        self.push_activity(
            format!(
                "Удалён конфигурационный файл {} из «{}»",
                path, instance.config.name
            ),
            "success",
        );
        self.emit_state();
        Ok(Value::Null)
    }

    fn cmd_instance_logs(&mut self, args: &Value) -> Result<Value, String> {
        let instance = self.require_instance(args)?;
        let logs_dir = instance.logs_dir();
        std::fs::create_dir_all(&logs_dir)
            .map_err(|error| format!("Не удалось создать {}: {error}", logs_dir.display()))?;
        let entries = server_files::list(&logs_dir, "")
            .map_err(|error| format!("{error:#}"))?
            .into_iter()
            .filter(|entry| !entry.is_dir && !entry.is_symlink)
            .map(|entry| {
                json!({
                    "name": entry.name,
                    "path": entry.path,
                    "size": entry.size,
                    "modified_ms": entry.modified_ms,
                    "extension": entry.extension,
                })
            })
            .collect::<Vec<_>>();
        let requested = arg_opt_str(args, "path");
        let selected = requested
            .filter(|path| {
                entries
                    .iter()
                    .any(|entry| entry.get("path").and_then(Value::as_str) == Some(path))
            })
            .or_else(|| {
                entries
                    .iter()
                    .find(|entry| entry.get("name").and_then(Value::as_str) == Some("latest.log"))
                    .and_then(|entry| entry.get("path").and_then(Value::as_str))
                    .map(str::to_string)
            })
            .or_else(|| {
                entries
                    .first()
                    .and_then(|entry| entry.get("path").and_then(Value::as_str))
                    .map(str::to_string)
            });
        let mut payload = json!({
            "entries": entries,
            "selected": selected,
            "content": "",
            "size": 0,
            "modified_ms": 0,
            "truncated": false,
        });
        if let Some(path) = payload
            .get("selected")
            .and_then(Value::as_str)
            .map(str::to_string)
        {
            let target =
                server_files::resolve(&logs_dir, &path).map_err(|error| format!("{error:#}"))?;
            let (content, truncated, size, modified_ms) =
                read_text_tail(&target, 512 * 1024).map_err(|error| format!("{error:#}"))?;
            payload["content"] = Value::String(content);
            payload["truncated"] = Value::Bool(truncated);
            payload["size"] = json!(size);
            payload["modified_ms"] = json!(modified_ms);
        }
        Ok(payload)
    }

    fn require_instance(&self, args: &Value) -> Result<Instance, String> {
        let name = arg_str(args, "instance").or_else(|_| arg_str(args, "name"))?;
        self.manager
            .load(&name)
            .map_err(|error| format!("{error:#}"))
    }

    fn cmd_open_path(&mut self, args: &Value) -> Result<Value, String> {
        let target = arg_str(args, "target")?;
        let path = match target.as_str() {
            "instances" => self.manager.root().to_path_buf(),
            "cache" => self.paths.cache.clone(),
            "runtimes" => self.paths.runtimes.clone(),
            "launcher_logs" => self.paths.logs.clone(),
            "instance" | "game" | "data" | "logs" | "mods" | "resourcepacks" | "shaderpacks" => {
                let name = arg_str(args, "instance")?;
                let instance = self
                    .manager
                    .load(&name)
                    .map_err(|error| format!("{error:#}"))?;
                match target.as_str() {
                    "game" => instance.game_dir(),
                    "data" => instance.data_dir(),
                    "logs" => instance.logs_dir(),
                    "mods" | "resourcepacks" | "shaderpacks" => instance.game_dir().join(target),
                    _ => instance.dir,
                }
            }
            other => return Err(format!("Неизвестный каталог: {other}")),
        };
        open_folder(&path)?;
        Ok(Value::Null)
    }

    fn cmd_clear_activity(&mut self) -> Result<Value, String> {
        self.activity.clear();
        self.emit_state();
        Ok(Value::Null)
    }

    fn cmd_clear_finished_operations(&mut self) -> Result<Value, String> {
        self.operations
            .retain(|operation| operation.finished.is_none());
        self.server_operations
            .retain(|operation| operation.finished.is_none());
        self.emit_state();
        Ok(Value::Null)
    }

    // ---- NEXUS Workspace ----------------------------------------------

    fn workspace_store(&self) -> TokenStore {
        TokenStore::new(&self.paths.root)
    }

    fn workspace_client(&self) -> Result<WorkspaceClient, String> {
        let stored = self
            .workspace_store()
            .load()
            .map_err(|error| format!("{error:#}"))?
            .ok_or_else(|| "Сначала подключитесь к NEXUS Workspace".to_string())?;
        let configured = crate::workspace::api::normalize_base_url(&self.config.workspace_base_url)
            .map_err(|error| format!("{error:#}"))?;
        let configured = configured.as_str().trim_end_matches('/');
        if stored.base_url.trim_end_matches('/') != configured {
            return Err(
                "Сохранённый токен выдан для другого адреса NEXUS. Подключитесь заново."
                    .to_string(),
            );
        }
        WorkspaceClient::new(configured, &stored.token).map_err(|error| format!("{error:#}"))
    }

    fn cmd_workspace_connect(&mut self, id: u64, args: &Value) {
        let base_url = arg_opt_str(args, "base_url")
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| self.config.workspace_base_url.clone());
        let base_url = match crate::workspace::api::normalize_base_url(&base_url) {
            Ok(url) => url.as_str().trim_end_matches('/').to_string(),
            Err(error) => {
                self.reply_err(id, format!("{error:#}"));
                return;
            }
        };
        let username = arg_opt_str(args, "username")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| self.config.workspace_username.clone());
        let password = arg_opt_str(args, "password").unwrap_or_default();
        let supplied_token = arg_opt_str(args, "token")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        if supplied_token.is_none() && (username.is_empty() || password.is_empty()) {
            self.reply_err(
                id,
                "Укажите логин и пароль NEXUS или готовый токен лаунчера".to_string(),
            );
            return;
        }
        self.workspace_catalog_loading = true;
        self.workspace_catalog_error = None;
        self.emit_state();
        let tx = self.tx.clone();
        let connect_username = username.clone();
        self.runtime.spawn(async move {
            let result = async {
                let token = match supplied_token {
                    Some(token) => token,
                    None => {
                        crate::workspace::api::issue_token(&base_url, &username, &password)
                            .await?
                            .token
                    }
                };
                let client = WorkspaceClient::new(&base_url, &token)?;
                let page = client.catalog().await?;
                Ok(json!({
                    "catalog": page,
                    "base_url": base_url,
                    "username": connect_username,
                    "token": token,
                }))
            }
            .await
            .map_err(|error: anyhow::Error| format!("{error:#}"));
            let (result, kind) = match result {
                Ok(mut value) => {
                    let token = value
                        .get("token")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    if let Some(object) = value.as_object_mut() {
                        object.remove("token");
                    }
                    (
                        Ok(value),
                        WorkspaceResultKind::Connect {
                            base_url,
                            username: connect_username,
                            token,
                        },
                    )
                }
                Err(error) => (
                    Err(error),
                    WorkspaceResultKind::Connect {
                        base_url,
                        username: connect_username,
                        token: String::new(),
                    },
                ),
            };
            let _ = tx.send(BackendMsg::WorkspaceResult {
                id: Some(id),
                kind,
                result: Box::new(result),
                activity: None,
            });
        });
    }

    fn cmd_workspace_disconnect(&mut self) -> Result<Value, String> {
        self.workspace_store()
            .clear()
            .map_err(|error| format!("{error:#}"))?;
        self.workspace_catalog = None;
        self.workspace_catalog_error = None;
        self.workspace_icons.clear();
        self.push_activity("NEXUS Workspace отключён", "info");
        self.emit_state();
        Ok(Value::Null)
    }

    fn cmd_workspace_catalog(&mut self, id: u64, args: &Value) {
        let client = match self.workspace_client() {
            Ok(client) => client,
            Err(error) => {
                self.workspace_catalog_error = Some(error.clone());
                self.reply_err(id, error);
                return;
            }
        };
        let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
        self.workspace_catalog_loading = true;
        self.workspace_catalog_error = None;
        self.emit_state();
        let tx = self.tx.clone();
        self.runtime.spawn(async move {
            let result = async {
                let page = client.catalog().await?;
                Ok::<Value, anyhow::Error>(serde_json::to_value(page)?)
            }
            .await;
            let _ = force;
            let result = result.map_err(|error: anyhow::Error| format!("{error:#}"));
            let _ = tx.send(BackendMsg::WorkspaceResult {
                id: Some(id),
                kind: WorkspaceResultKind::Catalog,
                result: Box::new(result),
                activity: None,
            });
        });
    }

    fn cmd_workspace_details(&mut self, id: u64, args: &Value) {
        let slug = match arg_str(args, "slug") {
            Ok(value) => value,
            Err(error) => {
                self.reply_err(id, error);
                return;
            }
        };
        let version = arg_opt_str(args, "version")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let client = match self.workspace_client() {
            Ok(client) => client,
            Err(error) => {
                self.reply_err(id, error);
                return;
            }
        };
        let cached_build = self
            .workspace_catalog
            .as_ref()
            .and_then(|catalog| catalog.builds.iter().find(|build| build.slug == slug))
            .cloned();
        let installed: Vec<Value> = self
            .instances
            .iter()
            .filter_map(|instance| {
                let link = instance.config.workspace.as_ref()?;
                if link.slug != slug {
                    return None;
                }
                Some(json!({
                    "instance": instance.config.name,
                    "release": link.release,
                    "optional": crate::workspace::installed_optional_paths(instance)
                        .unwrap_or_default()
                        .into_iter()
                        .collect::<Vec<_>>(),
                }))
            })
            .collect();
        let tx = self.tx.clone();
        self.runtime.spawn(async move {
            let result = async {
                let (releases, manifest) = tokio::join!(
                    client.releases(&slug),
                    client.manifest(&slug, version.as_deref())
                );
                let releases = releases?;
                let manifest = manifest?;
                let build = match cached_build {
                    Some(build) => serde_json::to_value(build)?,
                    None => client.build(&slug).await?,
                };
                Ok(json!({
                    "build": build,
                    "releases": releases,
                    "manifest": manifest,
                    "installed": installed,
                }))
            }
            .await
            .map_err(|error: anyhow::Error| format!("{error:#}"));
            let _ = tx.send(BackendMsg::WorkspaceResult {
                id: Some(id),
                kind: WorkspaceResultKind::Details,
                result: Box::new(result),
                activity: None,
            });
        });
    }

    fn cmd_workspace_icon(&mut self, id: u64, args: &Value) {
        let slug = match arg_str(args, "slug") {
            Ok(value) => value,
            Err(error) => {
                self.reply_err(id, error);
                return;
            }
        };
        if let Some(data_url) = self.workspace_icons.get(&slug) {
            self.reply_ok(id, json!({ "slug": slug, "data_url": data_url }));
            return;
        }
        let client = match self.workspace_client() {
            Ok(client) => client,
            Err(error) => {
                self.reply_err(id, error);
                return;
            }
        };
        let tx = self.tx.clone();
        let icon_slug = slug.clone();
        self.runtime.spawn(async move {
            let result = async {
                use base64::Engine;
                let (bytes, content_type) = client.icon(&icon_slug).await?;
                let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
                Ok(json!({
                    "slug": icon_slug,
                    "data_url": format!("data:{content_type};base64,{encoded}"),
                }))
            }
            .await
            .map_err(|error: anyhow::Error| format!("{error:#}"));
            let _ = tx.send(BackendMsg::WorkspaceResult {
                id: Some(id),
                kind: WorkspaceResultKind::Icon(icon_slug),
                result: Box::new(result),
                activity: None,
            });
        });
    }

    fn start_workspace_install(&mut self, args: &Value) -> Result<Value, String> {
        let slug = arg_str(args, "slug")?;
        let release = arg_opt_str(args, "release")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let optional = arg_string_set(args, "optional")?;
        let client = self.workspace_client()?;
        let build = self
            .workspace_catalog
            .as_ref()
            .and_then(|catalog| catalog.builds.iter().find(|build| build.slug == slug))
            .cloned();
        let name = build
            .as_ref()
            .map(|build| build.name.clone())
            .unwrap_or_else(|| slug.clone());
        if self.operations.iter().any(|operation| {
            operation.finished.is_none()
                && operation.kind == "workspace"
                && operation.instance.eq_ignore_ascii_case(&name)
        }) {
            return Err("Установка этой сборки уже выполняется".to_string());
        }
        self.next_operation_id += 1;
        let id = self.next_operation_id;
        self.operations.insert(
            0,
            Operation {
                id,
                kind: "workspace".to_string(),
                instance: name.clone(),
                title: format!(
                    "NEXUS Workspace · {}{}",
                    name,
                    release
                        .as_deref()
                        .map(|value| format!(" {value}"))
                        .unwrap_or_default()
                ),
                phase: "workspace".to_string(),
                message: "Получение манифеста".to_string(),
                completed: 0,
                total: 0,
                bytes_downloaded: 0,
                bytes_total: 0,
                started_at_ms: chrono::Utc::now().timestamp_millis(),
                finished: None,
                finished_at_ms: None,
            },
        );
        self.prune_operations();
        self.push_activity(format!("Начата установка сборки NEXUS «{name}»"), "install");
        self.emit_state();
        let paths = self.paths.clone();
        let config = self.config.clone();
        let root = self.manager.root().to_path_buf();
        let tx = self.tx.clone();
        let progress: crate::workspace::install::ProgressSink = {
            let tx = self.tx.clone();
            Arc::new(move |event: WorkspaceProgress| {
                let _ = tx.send(BackendMsg::WorkspaceProgress {
                    operation: id,
                    event,
                });
            })
        };
        let mc_progress: Option<InstallEventSink> = {
            let tx = self.tx.clone();
            Some(Arc::new(move |event: InstallEvent| {
                let _ = tx.send(BackendMsg::WorkspaceProgress {
                    operation: id,
                    event: WorkspaceProgress {
                        phase: event.phase,
                        message: event.message,
                        completed: event.completed,
                        total: event.total,
                        bytes_downloaded: event.bytes_downloaded,
                        bytes_total: event.bytes_total,
                    },
                });
            }))
        };
        self.runtime.spawn(async move {
            let result = async {
                let manifest = client.manifest(&slug, release.as_deref()).await?;
                let manager = InstanceManager::new(root);
                let downloader = Downloader::new(8)?;
                let artifact_downloader = Downloader::without_redirects(6)?;
                let cache = MetadataCache::new(paths.cache.clone(), downloader.client().clone())?;
                crate::workspace::install_new_build(
                    &paths,
                    &config,
                    &cache,
                    &downloader,
                    &artifact_downloader,
                    &manager,
                    &client,
                    &manifest,
                    &optional,
                    Some(progress),
                    mc_progress,
                )
                .await
            }
            .await
            .map_err(|error: anyhow::Error| format!("{error:#}"));
            let instance = result.as_ref().ok().map(|outcome| outcome.instance.clone());
            let _ = tx.send(BackendMsg::WorkspaceDone {
                operation: id,
                instance,
                result: Box::new(result),
            });
        });
        Ok(json!({ "operation": id }))
    }

    fn start_workspace_update(&mut self, args: &Value) -> Result<Value, String> {
        let name = arg_str(args, "instance")?;
        let release = arg_opt_str(args, "release")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let instance = self
            .manager
            .load(&name)
            .map_err(|error| format!("{error:#}"))?;
        let link = instance
            .config
            .workspace
            .clone()
            .ok_or_else(|| "Инстанс не связан со сборкой NEXUS Workspace".to_string())?;
        if self.has_active_operation(&name) {
            return Err("Операция для этого инстанса уже выполняется".to_string());
        }
        if self.running_instance.as_deref() == Some(name.as_str()) {
            return Err("Сначала остановите игру".to_string());
        }
        let optional = if args.get("optional").is_some() {
            arg_string_set(args, "optional")?
        } else {
            crate::workspace::installed_optional_paths(&instance)
                .map_err(|error| format!("{error:#}"))?
        };
        let client = self.workspace_client()?;
        self.next_operation_id += 1;
        let id = self.next_operation_id;
        self.operations.insert(
            0,
            Operation {
                id,
                kind: "workspace".to_string(),
                instance: name.clone(),
                title: format!(
                    "NEXUS Workspace · Обновление «{name}»{}",
                    release
                        .as_deref()
                        .map(|value| format!(" до {value}"))
                        .unwrap_or_default()
                ),
                phase: "workspace".to_string(),
                message: "Получение манифеста".to_string(),
                completed: 0,
                total: 0,
                bytes_downloaded: 0,
                bytes_total: 0,
                started_at_ms: chrono::Utc::now().timestamp_millis(),
                finished: None,
                finished_at_ms: None,
            },
        );
        self.prune_operations();
        self.push_activity(format!("Начато обновление сборки «{name}»"), "install");
        self.emit_state();
        let tx = self.tx.clone();
        let root = self.manager.root().to_path_buf();
        let progress: crate::workspace::install::ProgressSink = {
            let tx = self.tx.clone();
            Arc::new(move |event: WorkspaceProgress| {
                let _ = tx.send(BackendMsg::WorkspaceProgress {
                    operation: id,
                    event,
                });
            })
        };
        self.runtime.spawn(async move {
            let result = async {
                let manifest = client.manifest(&link.slug, release.as_deref()).await?;
                let manager = InstanceManager::new(root);
                let artifact_downloader = Downloader::without_redirects(6)?;
                crate::workspace::update_build(
                    &manager,
                    &client,
                    &artifact_downloader,
                    &instance,
                    &manifest,
                    &optional,
                    Some(progress),
                )
                .await
            }
            .await
            .map_err(|error: anyhow::Error| format!("{error:#}"));
            let instance = result.as_ref().ok().map(|outcome| outcome.instance.clone());
            let _ = tx.send(BackendMsg::WorkspaceDone {
                operation: id,
                instance,
                result: Box::new(result),
            });
        });
        Ok(json!({ "operation": id }))
    }

    fn finish_workspace(
        &mut self,
        id: Option<u64>,
        kind: WorkspaceResultKind,
        result: Result<Value, String>,
        activity: Option<(String, &'static str)>,
    ) {
        match kind {
            WorkspaceResultKind::Catalog => {
                self.workspace_catalog_loading = false;
                match &result {
                    Ok(value) => match serde_json::from_value::<CatalogPage>(value.clone()) {
                        Ok(page) => {
                            self.workspace_catalog = Some(page);
                            self.workspace_catalog_error = None;
                        }
                        Err(error) => {
                            self.workspace_catalog_error =
                                Some(format!("Некорректный каталог NEXUS: {error}"));
                        }
                    },
                    Err(error) => {
                        self.workspace_catalog_error = Some(error.clone());
                    }
                }
            }
            WorkspaceResultKind::Details => {}
            WorkspaceResultKind::Icon(slug) => {
                if let Ok(value) = &result {
                    if let Some(data_url) = value.get("data_url").and_then(Value::as_str) {
                        self.workspace_icons.insert(slug, data_url.to_string());
                    }
                }
            }
            WorkspaceResultKind::Connect {
                base_url,
                username,
                token,
            } => {
                self.workspace_catalog_loading = false;
                if result.is_ok() && !token.is_empty() {
                    self.workspace_catalog_error = None;
                    if let Err(error) = self.workspace_store().save(&base_url, &token) {
                        self.workspace_catalog_error = Some(format!("{error:#}"));
                    } else {
                        self.config.workspace_base_url = base_url;
                        self.config.workspace_username = username;
                        if let Err(error) = self.config.save(&self.paths) {
                            let _ = self.workspace_store().clear();
                            self.workspace_catalog_error = Some(format!("{error:#}"));
                        }
                        if let Ok(value) = &result {
                            if let Ok(page) = serde_json::from_value::<CatalogPage>(
                                value.get("catalog").cloned().unwrap_or(Value::Null),
                            ) {
                                self.workspace_catalog = Some(page);
                            }
                        }
                    }
                } else if let Err(error) = &result {
                    self.workspace_catalog_error = Some(error.clone());
                }
            }
        }
        if let Some((message, kind)) = activity {
            self.push_activity(message, kind);
        }
        if let Some(id) = id {
            match result {
                Ok(value) => self.reply_ok(id, value),
                Err(error) => self.reply_err(id, error),
            }
        }
        self.emit_state();
    }

    fn finish_workspace_operation(
        &mut self,
        id: u64,
        instance: Option<String>,
        result: Result<WorkspaceOutcome, String>,
    ) {
        match result {
            Ok(outcome) => {
                self.push_activity(
                    format!(
                        "Сборка релиза {} установлена в инстанс «{}»",
                        outcome.release, outcome.instance
                    ),
                    "success",
                );
                for warning in &outcome.warnings {
                    self.push_activity(
                        format!("Необязательный файл сборки пропущен: {warning}"),
                        "warning",
                    );
                }
                if let Some(operation) = self.operation_mut(id) {
                    operation.instance = outcome.instance.clone();
                    operation.finished =
                        Some(Ok(format!("Сборка {} установлена", outcome.release)));
                    operation.finished_at_ms = Some(chrono::Utc::now().timestamp_millis());
                }
                self.selected = Some(outcome.instance.clone());
            }
            Err(error) => {
                self.push_activity(format!("NEXUS Workspace: {error}"), "error");
                if let Some(operation) = self.operation_mut(id) {
                    operation.finished = Some(Err(error));
                    operation.finished_at_ms = Some(chrono::Utc::now().timestamp_millis());
                }
            }
        }
        self.prune_operations();
        let preferred = instance.or_else(|| self.selected.clone());
        let _ = self.refresh_instances(preferred);
        self.emit_state();
    }

    // ---- Local servers -------------------------------------------------

    fn refresh_servers(&mut self, prefer: Option<String>) -> Result<(), String> {
        self.servers = self
            .server_manager
            .list()
            .map_err(|error| format!("{error:#}"))?;
        let prefer = prefer.or_else(|| self.selected_server.clone());
        let selected = prefer.filter(|name| {
            self.servers
                .iter()
                .any(|server| &server.config.name == name)
        });
        self.selected_server = selected.or_else(|| {
            self.servers
                .first()
                .map(|server| server.config.name.clone())
        });
        Ok(())
    }

    fn require_server(&self, args: &Value) -> Result<Server, String> {
        let name = arg_str(args, "name")?;
        self.servers
            .iter()
            .find(|server| server.config.name == name)
            .cloned()
            .or_else(|| self.server_manager.load(&name).ok())
            .ok_or_else(|| format!("Сервер «{name}» не найден"))
    }

    fn server_is_busy(&self, name: &str) -> bool {
        self.server_operations
            .iter()
            .any(|operation| operation.instance == name && operation.finished.is_none())
    }

    fn server_install_valid(&self, server: &Server) -> bool {
        if !server.is_installed() {
            return false;
        }
        match server.marker() {
            Ok(marker) => {
                marker.core == server.config.core
                    && marker.mc_version == server.config.mc_version
                    && server
                        .config
                        .core_version
                        .as_deref()
                        .map(|pin| marker.core_version.as_deref() == Some(pin))
                        .unwrap_or(true)
            }
            Err(_) => false,
        }
    }

    fn server_state(&self, name: &str) -> ServerState {
        self.server_runtimes
            .get(name)
            .map(|runtime| runtime.state)
            .unwrap_or(ServerState::Offline)
    }

    fn server_summary_json(&self, server: &Server) -> Value {
        let runtime = self.server_runtimes.get(&server.config.name);
        let live = self.server_live.get(&server.config.name);
        let state = runtime
            .map(|runtime| runtime.state)
            .unwrap_or(ServerState::Offline);
        let uptime = if state.is_active() {
            runtime
                .and_then(|runtime| runtime.started_instant)
                .map(|instant| instant.elapsed().as_secs())
                .unwrap_or(0)
        } else {
            0
        };
        json!({
            "name": server.config.name,
            "dir": server.dir.to_string_lossy(),
            "mc_version": server.config.mc_version,
            "core": server.config.core.key(),
            "core_label": server.config.core.to_string(),
            "core_version": server.config.core_version,
            "min_memory_mb": server.config.min_memory_mb,
            "max_memory_mb": server.config.max_memory_mb,
            "jvm_args": server.config.jvm_args,
            "port": server.config.port,
            "java_path": server.config.java_path,
            "java_major": server.config.java_major,
            "installed": self.server_install_valid(server),
            "has_files": server.is_installed(),
            "eula": server.eula_accepted(),
            "state": state,
            "state_label": state.label(),
            "pid": runtime.and_then(|runtime| runtime.pid),
            "uptime_secs": uptime,
            "players_online": live.and_then(|live| live.players_online),
            "players_max": live.and_then(|live| live.max_players),
            "tps": live.and_then(|live| live.tps),
            "mspt": live.and_then(|live| live.mspt),
            "disk_bytes": live.map(|live| live.disk_bytes).unwrap_or(0),
            "last_error": server.config.last_error.clone().or_else(|| runtime.and_then(|runtime| runtime.last_error.clone())),
            "level_name": server_files::level_name(&server.dir).unwrap_or_else(|| "world".to_string()),
        })
    }

    fn cmd_server_refresh(&mut self) -> Result<Value, String> {
        self.refresh_servers(None)?;
        self.push_activity("Список серверов обновлён", "info");
        self.emit_state();
        Ok(Value::Null)
    }

    fn cmd_server_select(&mut self, args: &Value) -> Result<Value, String> {
        let name = arg_str(args, "name")?;
        if !self.servers.iter().any(|server| server.config.name == name) {
            return Err(format!("Сервер «{name}» не найден"));
        }
        self.selected_server = Some(name);
        self.emit_state();
        Ok(Value::Null)
    }

    fn cmd_server_create(&mut self, args: &Value) -> Result<Value, String> {
        let core =
            ServerCore::parse(&arg_str(args, "core")?).map_err(|error| format!("{error:#}"))?;
        let config = crate::server::manager::ServerConfig {
            name: arg_str(args, "name")?,
            mc_version: arg_str(args, "mc_version")?,
            core,
            core_version: arg_opt_str(args, "core_version"),
            min_memory_mb: arg_u32(args, "min_memory_mb").unwrap_or(1024),
            max_memory_mb: arg_u32(args, "max_memory_mb").unwrap_or(4096),
            jvm_args: arg_opt_str(args, "jvm_args").unwrap_or_default(),
            port: arg_u32(args, "port").unwrap_or(25565).min(65535) as u16,
            java_path: arg_opt_str(args, "java_path").filter(|value| !value.trim().is_empty()),
            ..Default::default()
        };
        let server = self
            .server_manager
            .create(config)
            .map_err(|error| format!("{error:#}"))?;
        server_files::ensure_server_properties(&server.dir, server.config.port)
            .map_err(|error| format!("{error:#}"))?;
        self.refresh_servers(Some(server.config.name.clone()))?;
        self.push_activity(
            format!(
                "Создан сервер «{}» (Minecraft {}, {})",
                server.config.name, server.config.mc_version, server.config.core
            ),
            "success",
        );
        self.emit_state();
        Ok(json!({ "name": server.config.name }))
    }

    fn cmd_server_clone(&mut self, args: &Value) -> Result<Value, String> {
        let source = arg_str(args, "name")?;
        let target = arg_str(args, "new_name")?;
        if self.server_state(&source).is_active() {
            return Err("Остановите сервер перед клонированием".to_string());
        }
        if self.server_is_busy(&source) {
            return Err("Дождитесь завершения операции с сервером".to_string());
        }
        let server = self
            .server_manager
            .clone(&source, &target)
            .map_err(|error| format!("{error:#}"))?;
        self.refresh_servers(Some(server.config.name.clone()))?;
        self.push_activity(
            format!("Сервер «{source}» склонирован в «{target}»"),
            "success",
        );
        self.emit_state();
        Ok(json!({ "name": server.config.name }))
    }

    fn cmd_server_rename(&mut self, args: &Value) -> Result<Value, String> {
        let source = arg_str(args, "name")?;
        let target = arg_str(args, "new_name")?;
        if self.server_state(&source).is_active() {
            return Err("Остановите сервер перед переименованием".to_string());
        }
        if self.server_is_busy(&source) {
            return Err("Дождитесь завершения операции с сервером".to_string());
        }
        let server = self
            .server_manager
            .rename(&source, &target)
            .map_err(|error| format!("{error:#}"))?;
        if self.selected_server.as_deref() == Some(source.as_str()) {
            self.selected_server = Some(server.config.name.clone());
        }
        self.server_runtimes.remove(&source);
        self.server_live.remove(&source);
        self.refresh_servers(Some(server.config.name.clone()))?;
        self.push_activity(
            format!("Сервер «{source}» переименован в «{target}»"),
            "success",
        );
        self.emit_state();
        Ok(Value::Null)
    }

    fn cmd_server_delete(&mut self, args: &Value) -> Result<Value, String> {
        let name = arg_str(args, "name")?;
        if self.server_state(&name).is_active() {
            return Err("Остановите сервер перед удалением".to_string());
        }
        if self.server_is_busy(&name) {
            return Err("Дождитесь завершения операции с сервером".to_string());
        }
        self.server_manager
            .delete(&name)
            .map_err(|error| format!("{error:#}"))?;
        self.server_runtimes.remove(&name);
        self.server_live.remove(&name);
        self.server_operations
            .retain(|operation| operation.instance != name);
        if self.selected_server.as_deref() == Some(name.as_str()) {
            self.selected_server = None;
        }
        self.refresh_servers(None)?;
        self.push_activity(format!("Сервер «{name}» удалён"), "info");
        self.emit_state();
        Ok(Value::Null)
    }

    fn cmd_server_save_settings(&mut self, args: &Value) -> Result<Value, String> {
        let name = arg_str(args, "name")?;
        if self.server_is_busy(&name) {
            return Err("Дождитесь завершения операции с сервером".to_string());
        }
        let active = self.server_state(&name).is_active();
        let server = self
            .server_manager
            .load(&name)
            .map_err(|error| format!("{error:#}"))?;
        let core = match arg_opt_str(args, "core") {
            Some(value) => ServerCore::parse(&value).map_err(|error| format!("{error:#}"))?,
            None => server.config.core,
        };
        let mc_version =
            arg_opt_str(args, "mc_version").unwrap_or_else(|| server.config.mc_version.clone());
        let core_changed = core != server.config.core || mc_version != server.config.mc_version;
        if active && core_changed {
            return Err("Остановите сервер перед сменой ядра или версии Minecraft".to_string());
        }
        let min_memory_mb = arg_u32(args, "min_memory_mb").unwrap_or(server.config.min_memory_mb);
        let max_memory_mb = arg_u32(args, "max_memory_mb").unwrap_or(server.config.max_memory_mb);
        let jvm_args =
            arg_opt_str(args, "jvm_args").unwrap_or_else(|| server.config.jvm_args.clone());
        let port = arg_u32(args, "port")
            .unwrap_or(server.config.port as u32)
            .min(65535) as u16;
        let java_path = args
            .get("java_path")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .map(str::to_string)
            .filter(|value| !value.is_empty());
        let core_version = arg_opt_str(args, "core_version");
        let updated = self
            .server_manager
            .update(&name, |config| {
                config.core = core;
                config.mc_version = mc_version;
                if core_changed {
                    config.installed = false;
                }
                if core_version.is_some() {
                    config.core_version = core_version;
                } else if core_changed {
                    config.core_version = None;
                }
                config.min_memory_mb = min_memory_mb;
                config.max_memory_mb = max_memory_mb;
                config.jvm_args = jvm_args;
                config.port = port;
                config.java_path = java_path;
                config.last_error = None;
                Ok(())
            })
            .map_err(|error| format!("{error:#}"))?;
        server_files::ensure_server_properties(&updated.dir, updated.config.port)
            .map_err(|error| format!("{error:#}"))?;
        self.refresh_servers(Some(updated.config.name.clone()))?;
        self.push_activity(format!("Настройки сервера «{name}» сохранены"), "success");
        self.emit_state();
        Ok(Value::Null)
    }

    fn cmd_server_start(&mut self, args: &Value) -> Result<Value, String> {
        let server = self.require_server(args)?;
        self.start_server(server)?;
        Ok(Value::Null)
    }

    fn start_server(&mut self, server: Server) -> Result<(), String> {
        let name = server.config.name.clone();
        if self.server_state(&name).is_active() {
            return Err(format!("Сервер «{name}» уже запущен"));
        }
        if self.server_is_busy(&name) {
            return Err("Дождитесь завершения установки сервера".to_string());
        }
        if let Some(conflict) = self.servers.iter().find(|other| {
            other.config.name != name
                && other.config.port == server.config.port
                && self
                    .server_runtimes
                    .get(&other.config.name)
                    .map(|runtime| runtime.state.is_active())
                    .unwrap_or(false)
        }) {
            return Err(format!(
                "Порт {} уже используется сервером «{}»",
                server.config.port, conflict.config.name
            ));
        }
        if !self.server_install_valid(&server) {
            return Err(
                "Сервер не установлен или параметры ядра изменились — установите его заново"
                    .to_string(),
            );
        }
        crate::server::core::validate_install(&server).map_err(|error| format!("{error:#}"))?;
        if !server.eula_accepted() {
            return Err(
                "EULA Minecraft не принята. Откройте eula.txt или нажмите «Принять EULA» на панели сервера."
                    .to_string(),
            );
        }
        server_files::ensure_server_properties(&server.dir, server.config.port)
            .map_err(|error| format!("{error:#}"))?;
        let (java_path, java_major) =
            crate::server::core::launch_java(&server, &self.paths.runtimes)
                .map_err(|error| format!("{error:#}"))?;
        let process = match server_process::launch(&server, &java_path, java_major) {
            Ok(process) => process,
            Err(error) => {
                let message = format!("{error:#}");
                let _ = self.server_manager.update(&name, |config| {
                    config.last_error = Some(message.clone());
                    Ok(())
                });
                if let Some(cached) = self
                    .servers
                    .iter_mut()
                    .find(|cached| cached.config.name == name)
                {
                    cached.config.last_error = Some(message.clone());
                }
                return Err(message);
            }
        };
        let _ = self.server_manager.update(&name, |config| {
            config.last_error = None;
            Ok(())
        });
        if let Some(cached) = self
            .servers
            .iter_mut()
            .find(|cached| cached.config.name == name)
        {
            cached.config.last_error = None;
        }
        let live = self.server_live.entry(name.clone()).or_default();
        live.cpu_percent = 0.0;
        live.memory_bytes = 0;
        live.run_time_secs = 0;
        live.players_online = None;
        live.max_players = None;
        live.player_names.clear();
        live.tps = None;
        live.mspt = None;
        live.ping_ms = None;
        live.ping_error = None;
        self.server_ping_at.insert(name.clone(), Instant::now());
        self.server_runtimes.insert(name.clone(), process);
        self.server_restart_at.remove(&name);
        self.push_activity(format!("Сервер «{name}» запускается"), "info");
        self.emit_state();
        Ok(())
    }

    fn cmd_server_stop(&mut self, args: &Value) -> Result<Value, String> {
        let name = arg_str(args, "name")?;
        let Some(runtime) = self.server_runtimes.get_mut(&name) else {
            return Err("Сервер не запущен".to_string());
        };
        server_process::request_stop(runtime).map_err(|error| format!("{error:#}"))?;
        self.push_activity(format!("Сервер «{name}» останавливается"), "info");
        self.emit_state();
        Ok(Value::Null)
    }

    fn cmd_server_restart(&mut self, args: &Value) -> Result<Value, String> {
        let name = arg_str(args, "name")?;
        if self.server_state(&name).is_active() {
            let Some(runtime) = self.server_runtimes.get_mut(&name) else {
                return Err("Сервер не запущен".to_string());
            };
            runtime.restart_pending = true;
            server_process::request_stop(runtime).map_err(|error| format!("{error:#}"))?;
            self.push_activity(format!("Сервер «{name}» перезапускается"), "info");
        } else {
            let server = self.require_server(args)?;
            self.start_server(server)?;
        }
        Ok(Value::Null)
    }
    fn cmd_server_kill(&mut self, args: &Value) -> Result<Value, String> {
        let name = arg_str(args, "name")?;
        let Some(runtime) = self.server_runtimes.get_mut(&name) else {
            return Err("Сервер не запущен".to_string());
        };
        server_process::force_kill(runtime).map_err(|error| format!("{error:#}"))?;
        self.push_activity(format!("Сервер «{name}» принудительно завершён"), "warning");
        self.emit_state();
        Ok(Value::Null)
    }

    fn cmd_server_command(&mut self, args: &Value) -> Result<Value, String> {
        let name = arg_str(args, "name")?;
        let command = arg_str(args, "command")?;
        let Some(runtime) = self.server_runtimes.get_mut(&name) else {
            return Err("Сервер не запущен".to_string());
        };
        if command.eq_ignore_ascii_case("stop") {
            runtime.stop_requested = true;
            runtime.state = ServerState::Stopping;
        }
        server_process::send_command(runtime, &command).map_err(|error| format!("{error:#}"))?;
        Ok(Value::Null)
    }

    fn cmd_server_console(&mut self, args: &Value) -> Result<Value, String> {
        let name = arg_str(args, "name")?;
        let after = args
            .get("after")
            .and_then(|value| value.as_u64())
            .unwrap_or(0);
        let limit = args
            .get("limit")
            .and_then(|value| value.as_u64())
            .unwrap_or(500)
            .clamp(1, 1000) as usize;
        let Some(runtime) = self.server_runtimes.get(&name) else {
            return Ok(json!({
                "lines": [],
                "last_seq": 0,
                "state": ServerState::Offline,
            }));
        };
        let state = runtime
            .shared
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let (lines, last_seq) = state.since(after, limit);
        Ok(json!({
            "lines": lines,
            "last_seq": last_seq,
            "state": runtime.state,
            "ready": state.ready,
        }))
    }

    fn cmd_server_console_clear(&mut self, args: &Value) -> Result<Value, String> {
        let name = arg_str(args, "name")?;
        if let Some(runtime) = self.server_runtimes.get(&name) {
            if let Ok(mut state) = runtime.shared.lock() {
                state.clear();
            }
        }
        Ok(Value::Null)
    }

    fn cmd_server_console_search(&mut self, args: &Value) -> Result<Value, String> {
        let name = arg_str(args, "name")?;
        let query = arg_str(args, "query")?;
        let limit = args
            .get("limit")
            .and_then(|value| value.as_u64())
            .unwrap_or(200)
            .clamp(1, 1000) as usize;
        let Some(runtime) = self.server_runtimes.get(&name) else {
            return Ok(json!({ "lines": [] }));
        };
        let state = runtime
            .shared
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        Ok(json!({ "lines": state.search(&query, limit) }))
    }

    fn cmd_server_accept_eula(&mut self, args: &Value) -> Result<Value, String> {
        let server = self.require_server(args)?;
        server_files::accept_eula(&server.dir).map_err(|error| format!("{error:#}"))?;
        self.push_activity(
            format!(
                "Пользователь принял EULA для сервера «{}»",
                server.config.name
            ),
            "warning",
        );
        self.emit_state();
        Ok(Value::Null)
    }

    fn cmd_server_poll(&mut self, args: &Value) -> Result<Value, String> {
        let server = self.require_server(args)?;
        let name = server.config.name.clone();
        let live = self.server_live.get(&name).cloned().unwrap_or_default();
        let runtime = self.server_runtimes.get(&name);
        let state = runtime
            .map(|runtime| runtime.state)
            .unwrap_or(ServerState::Offline);
        let uptime = if state.is_active() {
            runtime
                .and_then(|runtime| runtime.started_instant)
                .map(|instant| instant.elapsed().as_secs())
                .unwrap_or(0)
        } else {
            0
        };
        let started_at_ms = runtime
            .and_then(|runtime| runtime.started_at)
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_millis() as i64)
            .unwrap_or(0);
        let (lines, last_seq, ready) = if let Some(runtime) = runtime {
            let after = args
                .get("after")
                .and_then(|value| value.as_u64())
                .unwrap_or(0);
            let limit = args
                .get("limit")
                .and_then(|value| value.as_u64())
                .unwrap_or(500)
                .clamp(1, 1000) as usize;
            let state = runtime
                .shared
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let (lines, last) = state.since(after, limit);
            (lines, last, state.ready)
        } else {
            (Vec::new(), 0, false)
        };
        Ok(json!({
            "name": name,
            "state": state,
            "state_label": state.label(),
            "pid": runtime.and_then(|runtime| runtime.pid),
            "uptime_secs": uptime,
            "started_at_ms": started_at_ms,
            "stats": {
                "cpu_percent": live.cpu_percent,
                "memory_bytes": live.memory_bytes,
                "memory_max_bytes": (server.config.max_memory_mb as u64) * 1024 * 1024,
                "run_time_secs": live.run_time_secs,
                "disk_bytes": live.disk_bytes,
                "disk_at_ms": live.disk_at_ms,
            },
            "players": {
                "online": live.players_online,
                "max": live.max_players,
                "names": live.player_names,
                "available": live.players_online.is_some(),
            },
            "tps": live.tps,
            "mspt": live.mspt,
            "ping": {
                "latency_ms": live.ping_ms,
                "version": live.server_version,
                "motd": live.motd,
                "error": if state == ServerState::Online {
                    live.ping_error
                } else {
                    None
                },
            },
            "network": {
                "rx_bps": live.net_rx_bps,
                "tx_bps": live.net_tx_bps,
                "scope": "system",
                "note": "Windows не предоставляет счётчики сети для отдельного процесса; график показывает сетевые интерфейсы системы.",
            },
            "console": {
                "lines": lines,
                "last_seq": last_seq,
                "ready": ready,
            },
            "eula": server.eula_accepted(),
            "installed": self.server_install_valid(&server),
            "note": "TPS/MSPT отображаются только если их сообщает сервер, плагин или мод.",
        }))
    }

    fn cmd_server_files(&mut self, args: &Value) -> Result<Value, String> {
        let server = self.require_server(args)?;
        let path = arg_opt_str(args, "path").unwrap_or_default();
        let entries =
            server_files::list(&server.dir, &path).map_err(|error| format!("{error:#}"))?;
        Ok(json!({
            "path": path,
            "entries": entries,
            "level_name": server_files::level_name(&server.dir).unwrap_or_else(|| "world".to_string()),
        }))
    }

    fn cmd_server_file_read(&mut self, args: &Value) -> Result<Value, String> {
        let server = self.require_server(args)?;
        let path = arg_str(args, "path")?;
        let content =
            server_files::read_text(&server.dir, &path).map_err(|error| format!("{error:#}"))?;
        serde_json::to_value(content).map_err(|error| error.to_string())
    }

    fn cmd_server_file_write(&mut self, args: &Value) -> Result<Value, String> {
        let server = self.require_server(args)?;
        let path = arg_str(args, "path")?;
        let content = arg_str(args, "content")?;
        server_files::write_text(&server.dir, &path, &content)
            .map_err(|error| format!("{error:#}"))?;
        self.push_activity(format!("Сохранён файл {path}"), "info");
        Ok(Value::Null)
    }

    fn cmd_server_file_create(&mut self, args: &Value) -> Result<Value, String> {
        let server = self.require_server(args)?;
        let path = arg_str(args, "path")?;
        let kind = arg_str(args, "kind")?;
        server_files::create(&server.dir, &path, &kind).map_err(|error| format!("{error:#}"))?;
        Ok(Value::Null)
    }

    fn cmd_server_file_rename(&mut self, args: &Value) -> Result<Value, String> {
        let server = self.require_server(args)?;
        let from = arg_str(args, "from")?;
        let to = arg_str(args, "to")?;
        server_files::rename(&server.dir, &from, &to).map_err(|error| format!("{error:#}"))?;
        Ok(Value::Null)
    }

    fn cmd_server_file_delete(&mut self, args: &Value) -> Result<Value, String> {
        let server = self.require_server(args)?;
        let path = arg_str(args, "path")?;
        server_files::delete(&server.dir, &path).map_err(|error| format!("{error:#}"))?;
        Ok(Value::Null)
    }

    fn cmd_server_file_upload(&mut self, args: &Value) -> Result<Value, String> {
        let server = self.require_server(args)?;
        let directory = arg_opt_str(args, "path").unwrap_or_default();
        let name = arg_str(args, "filename")?;
        let data = arg_str(args, "data")?;
        let relative = server_files::upload(&server.dir, &directory, &name, &data)
            .map_err(|error| format!("{error:#}"))?;
        Ok(json!({ "path": relative }))
    }

    fn cmd_server_file_export(&mut self, args: &Value) -> Result<Value, String> {
        let server = self.require_server(args)?;
        let path = arg_str(args, "path")?;
        let destination = server_files::export(&server.dir, &path, &server.config.name)
            .map_err(|error| format!("{error:#}"))?;
        if let Some(parent) = destination.parent() {
            let _ = open_folder(parent);
        }
        Ok(json!({ "path": destination.to_string_lossy() }))
    }

    fn cmd_server_open_folder(&mut self, args: &Value) -> Result<Value, String> {
        let server = self.require_server(args)?;
        open_folder(&server.dir)?;
        Ok(Value::Null)
    }

    fn cmd_server_java_runtimes(&mut self) -> Result<Value, String> {
        let mut seen = HashSet::new();
        let mut result = Vec::new();
        for info in &self.java_runtimes {
            if seen.insert(info.path.clone()) {
                result.push(json!({
                    "path": info.path,
                    "version": info.version_name,
                    "major": info.major,
                    "source": "Mojang",
                }));
            }
        }
        for runtime in adoptium::installed_runtimes(&self.paths.runtimes) {
            let path = runtime.path.to_string_lossy().to_string();
            if seen.insert(path.clone()) {
                result.push(json!({
                    "path": path,
                    "version": runtime.version_name,
                    "major": runtime.major,
                    "source": "Adoptium",
                }));
            }
        }
        Ok(json!({ "runtimes": result }))
    }

    fn cmd_server_core_versions(&mut self, id: u64, args: &Value) {
        let result = (|| -> Result<(ServerCore, String, bool), String> {
            let core =
                ServerCore::parse(&arg_str(args, "core")?).map_err(|error| format!("{error:#}"))?;
            let mc_version = arg_str(args, "mc_version")?;
            let force = args
                .get("force")
                .and_then(|value| value.as_bool())
                .unwrap_or(false);
            Ok((core, mc_version, force))
        })();
        let (core, mc_version, force) = match result {
            Ok(value) => value,
            Err(error) => {
                self.reply_err(id, error);
                return;
            }
        };
        let downloader = match Downloader::new(4) {
            Ok(downloader) => downloader,
            Err(error) => {
                self.reply_err(id, format!("{error:#}"));
                return;
            }
        };
        let cache = match MetadataCache::new(self.paths.cache.clone(), downloader.client().clone())
        {
            Ok(cache) => cache,
            Err(error) => {
                self.reply_err(id, format!("{error:#}"));
                return;
            }
        };
        let config = self.config.clone();
        let tx = self.tx.clone();
        self.runtime.spawn(async move {
            let result = server_core::list_core_builds(&cache, &config, core, &mc_version, force)
                .await
                .and_then(|catalog| {
                    serde_json::to_value(catalog).context("Не удалось сериализовать каталог ядер")
                })
                .map_err(|error| format!("{error:#}"));
            let _ = tx.send(BackendMsg::ServerCoreResult {
                id,
                result: Box::new(result),
            });
        });
    }

    fn start_server_install(&mut self, args: &Value) -> Result<Value, String> {
        let name = arg_str(args, "name")?;
        let server = self
            .server_manager
            .load(&name)
            .map_err(|error| format!("{error:#}"))?;
        if self.server_state(&name).is_active() {
            return Err("Остановите сервер перед установкой".to_string());
        }
        if self.server_is_busy(&name) {
            return Err("Установка уже выполняется".to_string());
        }
        let id = self.next_operation_id;
        self.next_operation_id += 1;
        self.server_operations.push(Operation {
            id,
            kind: "server_install".to_string(),
            instance: name.clone(),
            title: format!("Установка сервера «{name}»"),
            phase: "prepare".to_string(),
            message: "Подготовка установки".to_string(),
            completed: 0,
            total: 0,
            bytes_downloaded: 0,
            bytes_total: 0,
            started_at_ms: now_ms(),
            finished: None,
            finished_at_ms: None,
        });
        self.emit_state();

        let paths = self.paths.clone();
        let config = self.config.clone();
        let tx = self.tx.clone();
        let downloader = Downloader::new(8).map_err(|error| format!("{error:#}"))?;
        let cache = MetadataCache::new(self.paths.cache.clone(), downloader.client().clone())
            .map_err(|error| format!("{error:#}"))?;
        let operation = id;
        let sink: ServerEventSink = Arc::new(move |event| {
            let _ = tx.send(BackendMsg::ServerInstallProgress { operation, event });
        });
        let result_tx = self.tx.clone();
        let server_name = name.clone();
        self.runtime.spawn(async move {
            let result = server_core::install_server(
                &paths,
                &config,
                &cache,
                &downloader,
                &server,
                Some(sink),
            )
            .await
            .map_err(|error| format!("{error:#}"));
            let _ = result_tx.send(BackendMsg::ServerInstallDone {
                operation,
                name: server_name,
                result: Box::new(result),
            });
        });
        Ok(json!({ "operation_id": id }))
    }

    fn finish_server_install(
        &mut self,
        id: u64,
        name: &str,
        result: Result<crate::server::core::InstallOutcome, String>,
    ) {
        let outcome = match result {
            Ok(outcome) => {
                let _ = self.server_manager.update(name, |config| {
                    config.installed = true;
                    config.core_version = outcome.core_version.clone();
                    config.java_major = Some(outcome.java_major);
                    config.last_error = None;
                    Ok(())
                });
                self.push_activity(
                    format!("Сервер «{name}» установлен (Java {})", outcome.java_major),
                    "success",
                );
                Ok(format!(
                    "Установлен {name}{}",
                    outcome
                        .backup
                        .as_deref()
                        .map(|path| format!(", резервная копия мира: {path}"))
                        .unwrap_or_default()
                ))
            }
            Err(error) => {
                let _ = self.server_manager.update(name, |config| {
                    config.installed = false;
                    config.last_error = Some(error.clone());
                    Ok(())
                });
                self.push_activity(
                    format!("Ошибка установки сервера «{name}»: {error}"),
                    "error",
                );
                Err(error)
            }
        };
        if let Some(operation) = self.server_operations.iter_mut().find(|op| op.id == id) {
            operation.finished = Some(outcome);
            operation.finished_at_ms = Some(now_ms());
            operation.phase = "done".to_string();
        }
        self.prune_server_operations();
        let _ = self.refresh_servers(Some(name.to_string()));
        self.emit_state();
    }

    fn finish_server_operation(
        &mut self,
        id: u64,
        name: &str,
        result: Result<String, String>,
        label: &str,
    ) {
        if let Some(operation) = self.server_operations.iter_mut().find(|op| op.id == id) {
            operation.finished = Some(result.clone());
            operation.finished_at_ms = Some(now_ms());
        }
        self.prune_server_operations();
        match result {
            Ok(message) => {
                self.push_activity(format!("{label} для «{name}»: {message}"), "success");
            }
            Err(error) => {
                self.push_activity(format!("{label} для «{name}»: {error}"), "error");
            }
        }
        let _ = self.refresh_servers(Some(name.to_string()));
        self.emit_state();
    }

    fn server_mr_filters(args: &Value) -> Result<server_modrinth::ServerFilters, String> {
        let value = args
            .get("filters")
            .cloned()
            .unwrap_or_else(|| Value::Object(Default::default()));
        serde_json::from_value(value)
            .map_err(|error| format!("Некорректные фильтры Modrinth: {error}"))
    }

    fn cmd_server_mr_search(&mut self, id: u64, args: &Value) {
        let result = (|| -> Result<(Server, server_modrinth::ServerFilters, bool), String> {
            Ok((
                self.require_server(args)?,
                Self::server_mr_filters(args)?,
                args.get("force")
                    .and_then(|value| value.as_bool())
                    .unwrap_or(false),
            ))
        })();
        let (server, filters, force) = match result {
            Ok(value) => value,
            Err(error) => {
                self.reply_err(id, error);
                return;
            }
        };
        let api = self.modrinth_api.clone();
        let tx = self.tx.clone();
        self.runtime.spawn(async move {
            let result = server_modrinth::search(&api, &server, filters, force)
                .await
                .map_err(|error| format!("{error:#}"));
            let _ = tx.send(BackendMsg::ServerResult {
                id,
                result: Box::new(result),
            });
        });
    }

    fn cmd_server_mr_project(&mut self, id: u64, args: &Value) {
        let result = (|| -> Result<(Server, String), String> {
            Ok((self.require_server(args)?, arg_str(args, "project_id")?))
        })();
        let (server, project_id) = match result {
            Ok(value) => value,
            Err(error) => {
                self.reply_err(id, error);
                return;
            }
        };
        let api = self.modrinth_api.clone();
        let tx = self.tx.clone();
        self.runtime.spawn(async move {
            let result = server_modrinth::project_details(&api, &server, &project_id)
                .await
                .map_err(|error| format!("{error:#}"));
            let _ = tx.send(BackendMsg::ServerResult {
                id,
                result: Box::new(result),
            });
        });
    }

    fn cmd_server_mr_plan(&mut self, id: u64, args: &Value) {
        let result = (|| -> Result<(Server, String, Option<String>), String> {
            Ok((
                self.require_server(args)?,
                arg_str(args, "project_id")?,
                arg_opt_str(args, "version_id"),
            ))
        })();
        let (server, project_id, version_id) = match result {
            Ok(value) => value,
            Err(error) => {
                self.reply_err(id, error);
                return;
            }
        };
        let api = self.modrinth_api.clone();
        let tx = self.tx.clone();
        self.runtime.spawn(async move {
            let result =
                server_modrinth::plan_content(&api, &server, &project_id, version_id.as_deref())
                    .await
                    .and_then(|plan| {
                        serde_json::to_value(plan).context("Не удалось сериализовать план")
                    })
                    .map_err(|error| format!("{error:#}"));
            let _ = tx.send(BackendMsg::ServerResult {
                id,
                result: Box::new(result),
            });
        });
    }

    fn spawn_server_content_install(
        &mut self,
        reply_id: u64,
        args: &Value,
        update: bool,
    ) -> Result<(), String> {
        let server = self.require_server(args)?;
        let project_id = arg_str(args, "project_id")?;
        let version_id = arg_opt_str(args, "version_id");
        let name = server.config.name.clone();
        if self.server_state(&name).is_active() {
            return Err("Остановите сервер перед установкой контента".to_string());
        }
        if self.server_is_busy(&name) {
            return Err("Другая операция с сервером уже выполняется".to_string());
        }
        let operation = self.next_operation_id;
        self.next_operation_id += 1;
        self.server_operations.push(Operation {
            id: operation,
            kind: "server_content".to_string(),
            instance: name.clone(),
            title: if update {
                format!("Обновление контента на «{name}»")
            } else {
                format!("Установка контента на «{name}»")
            },
            phase: "plan".to_string(),
            message: "Проверка совместимости".to_string(),
            completed: 0,
            total: 0,
            bytes_downloaded: 0,
            bytes_total: 0,
            started_at_ms: now_ms(),
            finished: None,
            finished_at_ms: None,
        });
        self.reply_ok(reply_id, json!({ "operation_id": operation }));
        self.emit_state();
        let api = self.modrinth_api.clone();
        let tx = self.tx.clone();
        let result_tx = self.tx.clone();
        let downloader = Downloader::new(8).map_err(|error| format!("{error:#}"))?;
        self.runtime.spawn(async move {
            let progress: ServerEventSink = Arc::new(move |event| {
                let _ = tx.send(BackendMsg::ServerInstallProgress { operation, event });
            });
            let result = if update {
                server_modrinth::update_installed(
                    &api,
                    &downloader,
                    &server,
                    &project_id,
                    Some(progress),
                )
                .await
                .map(|plan| {
                    format!(
                        "обновлено {}",
                        plan.root
                            .as_ref()
                            .map(|item| item.version_number.clone())
                            .unwrap_or_default()
                    )
                })
            } else {
                server_modrinth::install_content(
                    &api,
                    &downloader,
                    &server,
                    &project_id,
                    version_id.as_deref(),
                    Some(progress),
                )
                .await
                .map(|plan| {
                    format!(
                        "установлено компонентов: {}",
                        plan.required.len() + usize::from(plan.root.is_some())
                    )
                })
            }
            .map_err(|error| format!("{error:#}"));
            let _ = result_tx.send(BackendMsg::ServerContentDone {
                operation,
                name,
                result: Box::new(result),
            });
        });
        Ok(())
    }

    fn cmd_server_mr_install(&mut self, id: u64, args: &Value) {
        if let Err(error) = self.spawn_server_content_install(id, args, false) {
            self.reply_err(id, error);
        }
    }

    fn cmd_server_mr_update(&mut self, id: u64, args: &Value) {
        if let Err(error) = self.spawn_server_content_install(id, args, true) {
            self.reply_err(id, error);
        }
    }

    fn cmd_server_mr_installed(&mut self, args: &Value) -> Result<Value, String> {
        let server = self.require_server(args)?;
        server_modrinth::installed(&server).map_err(|error| format!("{error:#}"))
    }

    fn cmd_server_mr_uninstall(&mut self, args: &Value) -> Result<Value, String> {
        let server = self.require_server(args)?;
        if self.server_state(&server.config.name).is_active() {
            return Err("Остановите сервер перед удалением контента".to_string());
        }
        let project_id = arg_str(args, "project_id")?;
        let removed = server_modrinth::uninstall(&server, &project_id)
            .map_err(|error| format!("{error:#}"))?;
        self.push_activity(
            format!(
                "{} удалён с сервера «{}»",
                removed
                    .as_ref()
                    .map(|entry| entry.title.clone())
                    .unwrap_or_else(|| project_id.clone()),
                server.config.name
            ),
            "info",
        );
        Ok(json!({ "removed": removed.is_some() }))
    }

    fn cmd_server_mr_updates(&mut self, id: u64, args: &Value) {
        let server = match self.require_server(args) {
            Ok(server) => server,
            Err(error) => {
                self.reply_err(id, error);
                return;
            }
        };
        let api = self.modrinth_api.clone();
        let tx = self.tx.clone();
        self.runtime.spawn(async move {
            let result = server_modrinth::check_updates(&api, &server)
                .await
                .map_err(|error| format!("{error:#}"));
            let _ = tx.send(BackendMsg::ServerResult {
                id,
                result: Box::new(result),
            });
        });
    }

    fn start_server_backup(&mut self, args: &Value) -> Result<Value, String> {
        let server = self.require_server(args)?;
        let name = server.config.name.clone();
        if self.server_is_busy(&name) {
            return Err("Другая операция с сервером уже выполняется".to_string());
        }
        let operation = self.next_operation_id;
        self.next_operation_id += 1;
        self.server_operations.push(Operation {
            id: operation,
            kind: "server_backup".to_string(),
            instance: name.clone(),
            title: format!("Резервная копия мира «{name}»"),
            phase: "backup".to_string(),
            message: "Архивирование мира".to_string(),
            completed: 0,
            total: 0,
            bytes_downloaded: 0,
            bytes_total: 0,
            started_at_ms: now_ms(),
            finished: None,
            finished_at_ms: None,
        });
        self.emit_state();
        let tx = self.tx.clone();
        self.runtime.spawn(async move {
            let dir = server.dir.clone();
            let result = tokio::task::spawn_blocking(move || server_files::backup_world(&dir))
                .await
                .map_err(|error| format!("{error:#}"))
                .and_then(|result| result.map_err(|error| format!("{error:#}")))
                .map(|path| {
                    path.map(|path| path.to_string_lossy().to_string())
                        .unwrap_or_else(|| "мир ещё не создан".to_string())
                });
            let _ = tx.send(BackendMsg::ServerContentDone {
                operation,
                name,
                result: Box::new(result),
            });
        });
        Ok(json!({ "operation_id": operation }))
    }

    /// Poll running server processes, collect real process metrics, ping status
    /// and schedule disk scans. Never invents players, TPS or MSPT.
    fn poll_servers(&mut self) {
        let now = Instant::now();
        let totals = server_process::refresh_networks(&mut self.server_networks);
        let mut rx_bps = 0.0;
        let mut tx_bps = 0.0;
        if let Some((last, previous)) = self.server_net_last.replace((now, totals.clone())) {
            let elapsed = now.duration_since(last).as_secs_f64().max(0.001);
            rx_bps = totals
                .received_bytes
                .saturating_sub(previous.received_bytes) as f64
                / elapsed;
            tx_bps = totals
                .transmitted_bytes
                .saturating_sub(previous.transmitted_bytes) as f64
                / elapsed;
        }

        let names: Vec<String> = self.server_runtimes.keys().cloned().collect();
        let mut changed = false;
        let mut crash_updates: Vec<(String, String)> = Vec::new();
        for name in names {
            let Some(server) = self
                .servers
                .iter()
                .find(|server| server.config.name == name)
                .cloned()
            else {
                continue;
            };
            let Some(runtime) = self.server_runtimes.get_mut(&name) else {
                continue;
            };
            let mut activities: Vec<(String, &'static str)> = Vec::new();

            let mut exited = None;
            match server_process::take_exit(runtime) {
                Ok(Some(status)) => exited = Some(status),
                Ok(None) => {}
                Err(error) => {
                    runtime.last_error = Some(format!("{error:#}"));
                }
            }
            if let Some(status) = exited {
                let was_stopping = runtime.stop_requested || status.success();
                runtime.state = if was_stopping {
                    ServerState::Offline
                } else {
                    ServerState::Crashed
                };
                let tail =
                    server_process::log_tail(&server.logs_dir().join("nexus-console.log"), 12);
                runtime.last_error = if was_stopping {
                    None
                } else {
                    Some(format!(
                        "Процесс Java завершился с кодом {status}.{}",
                        if tail.is_empty() {
                            String::new()
                        } else {
                            format!("\n{}", tail.join("\n"))
                        }
                    ))
                };
                if runtime.restart_pending {
                    runtime.restart_pending = false;
                    self.server_restart_at
                        .insert(name.clone(), now + Duration::from_millis(1200));
                }
                if let Some(live) = self.server_live.get_mut(&name) {
                    live.cpu_percent = 0.0;
                    live.memory_bytes = 0;
                    live.run_time_secs = 0;
                    live.players_online = None;
                    live.max_players = None;
                    live.player_names.clear();
                    live.tps = None;
                    live.mspt = None;
                    live.ping_ms = None;
                    live.ping_error = None;
                }
                if was_stopping {
                    activities.push((format!("Сервер «{name}» остановлен"), "info"));
                } else {
                    activities.push((
                        format!("Сервер «{name}» аварийно завершился ({status})"),
                        "error",
                    ));
                    if let Some(error) = runtime.last_error.clone() {
                        crash_updates.push((name.clone(), error));
                    }
                }
                changed = true;
            }

            let state = runtime.state;
            if state.is_active() {
                if let Some(pid) = runtime.pid {
                    if let Some(stats) =
                        server_process::sample_process(&mut self.server_system, pid)
                    {
                        let live = self.server_live.entry(name.clone()).or_default();
                        live.cpu_percent = stats.cpu_percent;
                        live.memory_bytes = stats.memory_bytes;
                        live.run_time_secs = stats.run_time_secs;
                        live.net_rx_bps = rx_bps;
                        live.net_tx_bps = tx_bps;
                    }
                }
                {
                    let ready = runtime
                        .shared
                        .lock()
                        .map(|console| console.ready)
                        .unwrap_or(false);
                    if ready && state == ServerState::Starting {
                        runtime.state = ServerState::Online;
                        changed = true;
                        activities.push((format!("Сервер «{name}» онлайн"), "success"));
                    }
                }
                if server.config.core.is_plugin_based() && state == ServerState::Online {
                    let due = self
                        .server_metrics_at
                        .get(&name)
                        .map(|last| last.elapsed() > Duration::from_secs(10))
                        .unwrap_or(true);
                    if due {
                        let _ = server_process::send_silent_command(runtime, "tps");
                        self.server_metrics_at.insert(name.clone(), now);
                    }
                }
            }

            if let Ok(console) = runtime.shared.lock() {
                let live = self.server_live.entry(name.clone()).or_default();
                live.tps = console.tps;
                live.mspt = console.mspt;
                if live.players_online.is_none() {
                    live.players_online = console.players_online;
                    live.max_players = console.max_players;
                }
                if live.player_names.is_empty() && !console.player_names.is_empty() {
                    live.player_names = console.player_names.clone();
                }
            }
            for (text, kind) in activities {
                self.push_activity(text, kind);
            }
        }
        for (name, error) in crash_updates {
            let _ = self.server_manager.update(&name, |config| {
                config.last_error = Some(error.clone());
                Ok(())
            });
            if let Some(server) = self
                .servers
                .iter_mut()
                .find(|server| server.config.name == name)
            {
                server.config.last_error = Some(error);
            }
        }

        for (name, runtime) in self.server_runtimes.iter() {
            if runtime.state == ServerState::Offline || runtime.state == ServerState::Crashed {
                continue;
            }
            let due = self
                .server_ping_at
                .get(name)
                .map(|last| last.elapsed() > Duration::from_secs(2))
                .unwrap_or(true);
            if !due || self.server_ping_inflight.contains(name) {
                continue;
            }
            let Some(server) = self
                .servers
                .iter()
                .find(|server| &server.config.name == name)
            else {
                continue;
            };
            let port = server.config.port;
            let tx = self.tx.clone();
            let ping_name = name.clone();
            self.server_ping_at.insert(name.clone(), now);
            self.server_ping_inflight.insert(name.clone());
            std::thread::spawn(move || {
                let result = server_process::ping(port, Duration::from_millis(3000))
                    .map_err(|error| format!("{error:#}"));
                let _ = tx.send(BackendMsg::ServerPing {
                    name: ping_name,
                    result: Box::new(result),
                });
            });
        }

        for server in &self.servers {
            let name = &server.config.name;
            let due = self
                .server_disk_at
                .get(name)
                .map(|last| last.elapsed() > Duration::from_secs(20))
                .unwrap_or(true);
            if !due || self.server_disk_pending.contains(name) {
                continue;
            }
            let dir = server.dir.clone();
            let tx = self.tx.clone();
            let disk_name = name.clone();
            self.server_disk_at.insert(name.clone(), now);
            self.server_disk_pending.insert(name.clone());
            std::thread::spawn(move || {
                let bytes = server_files::dir_size(&dir);
                let _ = tx.send(BackendMsg::ServerDisk {
                    name: disk_name,
                    bytes,
                });
            });
        }

        let restart_names: Vec<String> = self
            .server_restart_at
            .iter()
            .filter(|(_, at)| **at <= now)
            .map(|(name, _)| name.clone())
            .collect();
        for name in restart_names {
            self.server_restart_at.remove(&name);
            if let Ok(server) = self.server_manager.load(&name) {
                if let Err(error) = self.start_server(server) {
                    self.push_activity(
                        format!("Не удалось перезапустить сервер «{name}»: {error}"),
                        "error",
                    );
                }
            }
        }

        if changed {
            self.emit_state();
        }
    }

    // ---- Versions and loader builds -----------------------------------

    fn cmd_versions(&mut self, id: u64, args: &Value) {
        let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
        if !force {
            if let Some(manifest) = &self.versions {
                self.reply_ok(id, versions_payload(manifest));
                return;
            }
        }
        self.versions_waiters.push(id);
        if self.versions_loading {
            return;
        }
        self.versions_loading = true;
        self.versions_error = None;
        let paths = self.paths.clone();
        let config = self.config.clone();
        let tx = self.tx.clone();
        self.emit_state();
        self.runtime.spawn(async move {
            let result = async {
                let downloader = Downloader::new(8)?;
                let cache = MetadataCache::new(paths.cache.clone(), downloader.client().clone())?;
                crate::minecraft_core::fetch_manifest(&cache, &config.version_manifest_url, force)
                    .await
            }
            .await
            .map_err(|error| format!("{error:#}"));
            let _ = tx.send(BackendMsg::Versions { result });
        });
    }

    fn finish_versions(&mut self, result: Result<VersionManifest, String>) {
        self.versions_loading = false;
        let waiters = std::mem::take(&mut self.versions_waiters);
        match result {
            Ok(manifest) => {
                self.versions = Some(manifest);
                self.versions_error = None;
                let payload = versions_payload(self.versions.as_ref().unwrap());
                for id in waiters {
                    self.reply_ok(id, payload.clone());
                }
                self.push_activity("Список версий Minecraft обновлён", "info");
            }
            Err(error) => {
                self.versions_error = Some(error.clone());
                for id in waiters {
                    self.reply_err(id, error.clone());
                }
                self.push_activity(format!("Не удалось загрузить версии: {error}"), "error");
            }
        }
        self.emit_state();
    }

    fn cmd_loader_builds(&mut self, id: u64, args: &Value) {
        let loader = match arg_str(args, "loader")
            .and_then(|value| LoaderKind::parse(&value).map_err(|error| format!("{error:#}")))
        {
            Ok(loader) => loader,
            Err(error) => {
                self.reply_err(id, error);
                return;
            }
        };
        let mc_version = match arg_str(args, "mc_version") {
            Ok(value) => value,
            Err(error) => {
                self.reply_err(id, error);
                return;
            }
        };
        if loader == LoaderKind::Vanilla {
            self.reply_ok(id, json!({ "builds": [], "default_version": Value::Null }));
            return;
        }
        let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
        let key = loader_cache_key(loader, &mc_version);
        if !force {
            if let Some(entry) = self.loader_cache.get(&key) {
                self.reply_ok(id, loader_payload(entry));
                return;
            }
        }
        self.loader_waiters.entry(key.clone()).or_default().push(id);
        if !self.loader_loading.insert(key.clone()) {
            return;
        }
        let paths = self.paths.clone();
        let config = self.config.clone();
        let tx = self.tx.clone();
        self.runtime.spawn(async move {
            let result: anyhow::Result<LoaderCacheEntry> = async {
                let downloader = Downloader::new(4)?;
                let cache = MetadataCache::new(paths.cache.clone(), downloader.client().clone())?;
                fetch_loader_entry(&cache, &config, loader, &mc_version, force).await
            }
            .await;
            let result = result.map_err(|error| format!("{error:#}"));
            let _ = tx.send(BackendMsg::LoaderBuilds { key, result });
        });
    }

    /// Check every modded loader against one Minecraft version in parallel.
    /// The front-end uses the result to hide loaders that publish no builds,
    /// and reuses the returned build lists so selecting a loader is instant.
    fn cmd_loader_availability(&mut self, id: u64, args: &Value) {
        let mc_version = match arg_str(args, "mc_version") {
            Ok(value) => value,
            Err(error) => {
                self.reply_err(id, error);
                return;
            }
        };
        let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
        let paths = self.paths.clone();
        let config = self.config.clone();
        let tx = self.tx.clone();
        self.runtime.spawn(async move {
            let result: Result<Value, String> = async {
                let downloader = Downloader::new(4)?;
                let cache = MetadataCache::new(paths.cache.clone(), downloader.client().clone())?;
                let loaders = [
                    LoaderKind::Fabric,
                    LoaderKind::Forge,
                    LoaderKind::NeoForge,
                    LoaderKind::Quilt,
                ];
                let results = futures_util::future::join_all(loaders.into_iter().map(|loader| {
                    let cache = &cache;
                    let config = &config;
                    let mc_version = mc_version.as_str();
                    async move {
                        let result = fetch_loader_entry(cache, config, loader, mc_version, force)
                            .await
                            .map_err(|error| format!("{error:#}"));
                        (loader, result)
                    }
                }))
                .await;
                let mut by_loader = serde_json::Map::new();
                for (loader, entry) in results {
                    by_loader.insert(loader.to_string(), availability_payload(&entry));
                }
                Ok::<Value, anyhow::Error>(json!({
                    "mc_version": mc_version,
                    "loaders": Value::Object(by_loader),
                }))
            }
            .await
            .map_err(|error| format!("{error:#}"));
            let _ = tx.send(BackendMsg::LoaderAvailability { id, result });
        });
    }

    fn finish_loader_builds(&mut self, key: String, result: Result<LoaderCacheEntry, String>) {
        self.loader_loading.remove(&key);
        let waiters = self.loader_waiters.remove(&key).unwrap_or_default();
        match result {
            Ok(entry) => {
                let payload = loader_payload(&entry);
                self.loader_cache.insert(key, entry);
                for id in waiters {
                    self.reply_ok(id, payload.clone());
                }
            }
            Err(error) => {
                for id in waiters {
                    self.reply_err(id, error.clone());
                }
                self.push_activity(
                    format!("Не удалось получить сборки загрузчика: {error}"),
                    "error",
                );
            }
        }
    }

    // ---- Modrinth -----------------------------------------------------

    fn resolve_modrinth_instance(&self, args: &Value) -> Result<Option<Instance>, String> {
        let name = arg_opt_str(args, "instance").or_else(|| self.selected.clone());
        match name {
            Some(name) => self
                .manager
                .load(&name)
                .map(Some)
                .map_err(|error| format!("{error:#}")),
            None => Ok(None),
        }
    }

    fn require_modrinth_instance(&self, args: &Value) -> Result<Instance, String> {
        self.resolve_modrinth_instance(args)?
            .ok_or_else(|| "Сначала создайте и выберите инстанс".to_string())
    }

    fn cmd_modrinth_tags(&mut self, id: u64) {
        if let Some(tags) = &self.modrinth_tags {
            match serde_json::to_value(tags) {
                Ok(value) => self.reply_ok(id, value),
                Err(error) => self.reply_err(id, format!("Ошибка сериализации тегов: {error}")),
            }
            return;
        }
        let api = self.modrinth_api.clone();
        let tx = self.tx.clone();
        self.runtime.spawn(async move {
            let result = async {
                let tags = api.tags().await?;
                Ok(serde_json::to_value(tags)?)
            }
            .await
            .map_err(|error: anyhow::Error| format!("{error:#}"));
            let _ = tx.send(BackendMsg::ModrinthResult {
                id,
                result: Box::new(result),
                operation: None,
                store_tags: true,
                activity: None,
            });
        });
    }

    fn cmd_modrinth_search(&mut self, id: u64, args: &Value) {
        let mut filters: SearchFilters = match serde_json::from_value(args.clone()) {
            Ok(filters) => filters,
            Err(error) => {
                self.reply_err(id, format!("Некорректные фильтры Modrinth: {error}"));
                return;
            }
        };
        let instance = match self.resolve_modrinth_instance(args) {
            Ok(instance) => instance,
            Err(error) => {
                self.reply_err(id, error);
                return;
            }
        };
        filters = filters.sanitized();
        if let Some(instance) = &instance {
            // The Minecraft version and mod loader are always pinned to the
            // selected instance; the catalogue cannot install anything else.
            filters.game_version = Some(instance.config.mc_version.clone());
            if filters.project_type == crate::modrinth::models::PROJECT_RESOURCEPACK {
                filters.loaders.clear();
            } else {
                filters.loaders = vec![search::loader_key(instance.config.loader).to_string()];
            }
        }
        filters = filters.sanitized();
        let plan = filter::build_facets(&filters);
        let context = instance
            .as_ref()
            .map(|instance| InstanceContext::from_instance(instance, &filters.environment));
        if plan.empty {
            let page = SearchPage {
                hits: Vec::new(),
                offset: filters.offset,
                limit: filters.limit,
                total_hits: 0,
                note: plan.note,
                context,
                facets: serde_json::to_value(&plan.facets).unwrap_or(Value::Null),
            };
            match serde_json::to_value(page) {
                Ok(value) => self.reply_ok(id, value),
                Err(error) => self.reply_err(id, format!("Ошибка сериализации поиска: {error}")),
            }
            return;
        }
        let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
        let note = plan.note.clone().or_else(|| {
            let mut notes = Vec::new();
            if let Some(minimum) = filters.min_downloads {
                notes.push(format!(
                    "Минимум {} загрузок применяется к проектам текущей страницы.",
                    minimum
                ));
            }
            if !filters.version_types.is_empty() {
                notes.push(
                    "Тип выпуска проверяется по совместимым версиям каждого проекта.".to_string(),
                );
            }
            (!notes.is_empty()).then(|| notes.join(" "))
        });
        let facets_json = serde_json::to_value(&plan.facets).unwrap_or(Value::Null);
        let api = self.modrinth_api.clone();
        let tx = self.tx.clone();
        self.runtime.spawn(async move {
            let result = async {
                let (search_result, local_result) = tokio::join!(
                    api.search(&filters, force),
                    async {
                        match &instance {
                            Some(instance) => {
                                local_installed_projects(&api, instance, &filters.project_type)
                                    .await
                            }
                            None => Ok(HashMap::new()),
                        }
                    }
                );
                let mut page = search_result?;
                if let Some(minimum) = filters.min_downloads {
                    page.hits.retain(|hit| hit.downloads >= minimum);
                }
                let manifest = match &instance {
                    Some(instance) => Some(InstalledManifest::load(instance)?),
                    None => None,
                };
                let local_installed = match local_result {
                    Ok(projects) => projects,
                    Err(error) => {
                        log::warn!(
                            "Modrinth: не удалось определить локально установленные проекты: {error:#}"
                        );
                        HashMap::new()
                    }
                };
                let offset = page.offset;
                let limit = page.limit;
                let total_hits = page.total_hits;
                let instance_ref = instance.as_ref();
                let mut checked = futures_util::stream::iter(page.hits.into_iter().enumerate())
                    .map(|(index, hit)| {
                        let api = &api;
                        let filters = &filters;
                        async move {
                            let best = match instance_ref {
                                Some(instance) => {
                                    best_compatible_hit(api, &hit, instance, filters).await
                                }
                                None => Ok(None),
                            };
                            (index, hit, best)
                        }
                    })
                    .buffer_unordered(6)
                    .collect::<Vec<_>>()
                    .await;
                checked.sort_by_key(|(index, _, _)| *index);

                let mut hits = Vec::new();
                for (_, hit, best_result) in checked {
                    let mut value = serde_json::to_value(&hit)?;
                    if let Some(instance) = &instance {
                        let installed_entry = manifest
                            .as_ref()
                            .and_then(|manifest| manifest.entry(&hit.project_id))
                            .cloned();
                        let best_check_failed = best_result.is_err();
                        let best = best_result.ok().flatten();
                        if !filters.version_types.is_empty() && !best_check_failed && best.is_none()
                        {
                            continue;
                        }
                        value["compatible"] = Value::Bool(best.is_some());
                        if best_check_failed {
                            value["version_check_failed"] = Value::Bool(true);
                        }
                        let manifest_present = installed_entry
                            .as_ref()
                            .map(|entry| entry.is_present(&instance.game_dir(), false))
                            .unwrap_or(false);
                        let local_installed_entry =
                            local_installed.get(&hit.project_id).cloned();
                        let installed_present =
                            manifest_present || local_installed_entry.is_some();
                        let installed_version_id = if manifest_present {
                            installed_entry
                                .as_ref()
                                .map(|entry| entry.version_id.clone())
                        } else {
                            local_installed_entry
                                .as_ref()
                                .and_then(|entry| entry.version_id.clone())
                        };
                        let installed_published = if manifest_present {
                            installed_entry
                                .as_ref()
                                .and_then(|entry| entry.published_at.clone())
                        } else {
                            local_installed_entry
                                .as_ref()
                                .and_then(|entry| entry.date_published.clone())
                        };
                        let update_available = installed_present
                            && best
                                .as_ref()
                                .map(|version| {
                                    installed_version_id.as_deref()
                                        != Some(version.id.as_str())
                                        && installed_published
                                            .as_deref()
                                            .map(|published| {
                                                version.date_published.as_str() > published
                                            })
                                            .unwrap_or(true)
                                })
                                .unwrap_or(false);
                        let installed_value = match (
                            &installed_entry,
                            manifest_present,
                            &local_installed_entry,
                        ) {
                            (Some(entry), true, _) => {
                                let mut value = serde_json::to_value(entry)?;
                                value["present"] = Value::Bool(true);
                                Some(value)
                            }
                            (_, _, Some(local)) => Some(json!({
                                "project_id": hit.project_id.clone(),
                                "slug": hit.slug.clone(),
                                "title": hit.title.clone(),
                                "project_type": hit.project_type.clone(),
                                "icon_url": hit.icon_url.clone(),
                                "version_id": local.version_id.clone(),
                                "version_number": local.version_number.clone(),
                                "version_name": local.version_name.clone(),
                                "version_type": local.version_type.clone(),
                                "filename": local.filename.clone(),
                                "relative_path": local.relative_path.clone(),
                                "published_at": local.date_published.clone(),
                                "present": true,
                                "manual": true,
                            })),
                            (Some(entry), false, None) => {
                                let mut value = serde_json::to_value(entry)?;
                                value["present"] = Value::Bool(false);
                                Some(value)
                            }
                            _ => None,
                        };
                        value["installed"] = installed_value.unwrap_or(Value::Null);
                        value["update_available"] = Value::Bool(update_available);
                        value["install_state"] = Value::String(if update_available {
                            "update".to_string()
                        } else if installed_present {
                            "installed".to_string()
                        } else if best.is_some() {
                            "download".to_string()
                        } else if best_check_failed {
                            "unknown".to_string()
                        } else {
                            "incompatible".to_string()
                        });
                        if let Some(best) = &best {
                            value["best_version"] = serde_json::to_value(best)?;
                        }
                    }
                    hits.push(value);
                }
                let page = SearchPage {
                    hits,
                    offset,
                    limit,
                    total_hits,
                    note,
                    context,
                    facets: facets_json,
                };
                Ok(serde_json::to_value(page)?)
            }
            .await
            .map_err(|error: anyhow::Error| format!("{error:#}"));
            let _ = tx.send(BackendMsg::ModrinthResult {
                id,
                result: Box::new(result),
                operation: None,
                store_tags: false,
                activity: None,
            });
        });
    }

    fn cmd_modrinth_projects(&mut self, id: u64, args: &Value) {
        let ids: Vec<String> = args
            .get("project_ids")
            .and_then(Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if ids.is_empty() {
            self.reply_ok(id, json!({ "projects": [] }));
            return;
        }
        let api = self.modrinth_api.clone();
        let tx = self.tx.clone();
        self.runtime.spawn(async move {
            let result = async {
                let projects = api.projects(&ids).await?;
                Ok(json!({ "projects": projects }))
            }
            .await
            .map_err(|error: anyhow::Error| format!("{error:#}"));
            let _ = tx.send(BackendMsg::ModrinthResult {
                id,
                result: Box::new(result),
                operation: None,
                store_tags: false,
                activity: None,
            });
        });
    }

    fn cmd_modrinth_project(&mut self, id: u64, args: &Value) {
        let reference = match arg_str(args, "project_id") {
            Ok(value) => value,
            Err(error) => {
                self.reply_err(id, error);
                return;
            }
        };
        let instance = match self.require_modrinth_instance(args) {
            Ok(instance) => instance,
            Err(error) => {
                self.reply_err(id, error);
                return;
            }
        };
        let environment = arg_opt_str(args, "environment").unwrap_or_else(|| "client".to_string());
        let api = self.modrinth_api.clone();
        let tx = self.tx.clone();
        self.runtime.spawn(async move {
            let result = async {
                let project = api.project(&reference).await?;
                let loaders =
                    filter::version_request_loaders(&project.project_type, instance.config.loader);
                let versions = api
                    .project_versions(
                        &project.id,
                        &loaders,
                        std::slice::from_ref(&instance.config.mc_version),
                        false,
                    )
                    .await?;
                let compatible =
                    filter::compatible_versions(versions, &project, &instance, &environment, &[]);
                let default_version = filter::pick_latest_version(
                    &compatible,
                    &project,
                    &instance,
                    &environment,
                    &["release".to_string()],
                )
                .cloned()
                .or_else(|| compatible.first().cloned());
                let manifest = InstalledManifest::load(&instance)?;
                let manifest_installed = manifest.entry(&project.id).cloned();
                let manifest_present = manifest_installed
                    .as_ref()
                    .map(|entry| entry.is_present(&instance.game_dir(), false))
                    .unwrap_or(false);
                let local_installed = match
                    local_installed_projects(&api, &instance, &project.project_type).await
                {
                    Ok(projects) => projects,
                    Err(error) => {
                        log::warn!(
                            "Modrinth: не удалось определить локально установленные проекты: {error:#}"
                        );
                        HashMap::new()
                    }
                };
                let local_entry = local_installed.get(&project.id).cloned();
                let installed_present = manifest_present || local_entry.is_some();
                let installed_version_id = if manifest_present {
                    manifest_installed
                        .as_ref()
                        .map(|entry| entry.version_id.clone())
                } else {
                    local_entry
                        .as_ref()
                        .and_then(|entry| entry.version_id.clone())
                };
                let installed_published = if manifest_present {
                    manifest_installed
                        .as_ref()
                        .and_then(|entry| entry.published_at.clone())
                } else {
                    local_entry
                        .as_ref()
                        .and_then(|entry| entry.date_published.clone())
                };
                let update_available = match (&installed_version_id, &default_version) {
                    (Some(version_id), Some(best)) => {
                        installed_present
                            && version_id != &best.id
                            && installed_published
                                .as_deref()
                                .map(|published| best.date_published.as_str() > published)
                                .unwrap_or(true)
                    }
                    _ => false,
                };
                let installed = if manifest_present {
                    let entry = manifest_installed.as_ref().expect("present entry");
                    let mut value = serde_json::to_value(entry)?;
                    value["present"] = Value::Bool(true);
                    value
                } else if let Some(local) = &local_entry {
                    json!({
                        "project_id": project.id.clone(),
                        "slug": project.slug.clone(),
                        "title": project.title.clone(),
                        "project_type": project.project_type.clone(),
                        "icon_url": project.icon_url.clone(),
                        "version_id": local.version_id.clone(),
                        "version_number": local.version_number.clone(),
                        "version_name": local.version_name.clone(),
                        "version_type": local.version_type.clone(),
                        "filename": local.filename.clone(),
                        "relative_path": local.relative_path.clone(),
                        "published_at": local.date_published.clone(),
                        "present": true,
                        "manual": true,
                    })
                } else if let Some(entry) = &manifest_installed {
                    let mut value = serde_json::to_value(entry)?;
                    value["present"] = Value::Bool(false);
                    value
                } else {
                    Value::Null
                };
                Ok(json!({
                    "project": project,
                    "versions": compatible,
                    "default_version_id": default_version.map(|version| version.id),
                    "installed": installed,
                    "installed_present": installed_present,
                    "update_available": update_available,
                    "context": InstanceContext::from_instance(&instance, &environment),
                }))
            }
            .await
            .map_err(|error: anyhow::Error| format!("{error:#}"));
            let _ = tx.send(BackendMsg::ModrinthResult {
                id,
                result: Box::new(result),
                operation: None,
                store_tags: false,
                activity: None,
            });
        });
    }

    fn cmd_modrinth_dependencies(&mut self, id: u64, args: &Value) {
        let project_id = match arg_str(args, "project_id") {
            Ok(value) => value,
            Err(error) => {
                self.reply_err(id, error);
                return;
            }
        };
        let version_id = match arg_str(args, "version_id") {
            Ok(value) => value,
            Err(error) => {
                self.reply_err(id, error);
                return;
            }
        };
        let instance = match self.require_modrinth_instance(args) {
            Ok(instance) => instance,
            Err(error) => {
                self.reply_err(id, error);
                return;
            }
        };
        let environment = arg_opt_str(args, "environment").unwrap_or_else(|| "client".to_string());
        let include_optional = arg_string_list(args, "optional_project_ids");
        let api = self.modrinth_api.clone();
        let tx = self.tx.clone();
        self.runtime.spawn(async move {
            let result = async {
                let project = api.project(&project_id).await?;
                if !filter::project_is_available(&project) {
                    anyhow::bail!(
                        "Проект «{}» не опубликован (статус: {})",
                        project.title,
                        project.status
                    );
                }
                let version = api.version(&version_id).await?;
                if !filter::version_is_available(&version) {
                    anyhow::bail!(
                        "Версия {} недоступна для установки (статус: {})",
                        version.id,
                        version.status
                    );
                }
                if !version.project_id.is_empty() && version.project_id != project.id {
                    anyhow::bail!(
                        "Версия {} принадлежит другому проекту ({})",
                        version_id,
                        version.project_id
                    );
                }
                let plan = dependencies::resolve(
                    &api,
                    &instance,
                    &project,
                    &version,
                    &ResolveOptions {
                        include_optional,
                        environment,
                    },
                )
                .await?;
                Ok(json!({
                    "plan": plan,
                    "project": project,
                    "version": version,
                }))
            }
            .await
            .map_err(|error: anyhow::Error| format!("{error:#}"));
            let _ = tx.send(BackendMsg::ModrinthResult {
                id,
                result: Box::new(result),
                operation: None,
                store_tags: false,
                activity: None,
            });
        });
    }

    fn cmd_modrinth_install(&mut self, id: u64, args: &Value) {
        let instance = match self.require_modrinth_instance(args) {
            Ok(instance) => instance,
            Err(error) => {
                self.reply_err(id, error);
                return;
            }
        };
        let project_id = match arg_str(args, "project_id") {
            Ok(value) => value,
            Err(error) => {
                self.reply_err(id, error);
                return;
            }
        };
        let version_id = match arg_str(args, "version_id") {
            Ok(value) => value,
            Err(error) => {
                self.reply_err(id, error);
                return;
            }
        };
        let name = instance.config.name.clone();
        if self.running_instance.as_deref() == Some(name.as_str()) {
            self.reply_err(
                id,
                "Сначала остановите игру, чтобы изменить моды".to_string(),
            );
            return;
        }
        if self.has_active_operation(&name) {
            self.reply_err(
                id,
                "Дождитесь завершения текущей установки этого инстанса".to_string(),
            );
            return;
        }
        let environment = arg_opt_str(args, "environment").unwrap_or_else(|| "client".to_string());
        let include_optional = arg_string_list(args, "optional_project_ids");
        let project_title =
            arg_opt_str(args, "project_title").unwrap_or_else(|| project_id.clone());

        self.next_operation_id += 1;
        let operation_id = self.next_operation_id;
        self.operations.insert(
            0,
            Operation {
                id: operation_id,
                kind: "modrinth".to_string(),
                instance: name.clone(),
                title: format!("Modrinth · {project_title}"),
                phase: "resolve".to_string(),
                message: "Проверка совместимости и зависимостей".to_string(),
                completed: 0,
                total: 0,
                bytes_downloaded: 0,
                bytes_total: 0,
                started_at_ms: chrono::Utc::now().timestamp_millis(),
                finished: None,
                finished_at_ms: None,
            },
        );
        self.prune_operations();
        self.emit_state();

        let api = self.modrinth_api.clone();
        let tx = self.tx.clone();
        let sink: ProgressSink = {
            let tx = self.tx.clone();
            std::sync::Arc::new(move |event: ModrinthProgress| {
                let _ = tx.send(BackendMsg::ModrinthProgress {
                    operation: operation_id,
                    event,
                });
            })
        };
        let success_message = format!("Modrinth: «{project_title}» установлен в «{name}»");
        self.runtime.spawn(async move {
            let result = async {
                let project = api.project(&project_id).await?;
                if !filter::project_is_available(&project) {
                    anyhow::bail!(
                        "Проект «{}» не опубликован (статус: {})",
                        project.title,
                        project.status
                    );
                }
                let version = api.version(&version_id).await?;
                if !filter::version_is_available(&version) {
                    anyhow::bail!(
                        "Версия {} недоступна для установки (статус: {})",
                        version.id,
                        version.status
                    );
                }
                if !version.project_id.is_empty() && version.project_id != project.id {
                    anyhow::bail!(
                        "Версия {} принадлежит проекту {}, а не {}",
                        version_id,
                        version.project_id,
                        project.id
                    );
                }
                let plan = dependencies::resolve(
                    &api,
                    &instance,
                    &project,
                    &version,
                    &ResolveOptions {
                        include_optional,
                        environment,
                    },
                )
                .await?;
                if !plan.can_install() {
                    let mut reasons = plan.errors.clone();
                    reasons.extend(plan.conflicts.clone());
                    anyhow::bail!("Установка заблокирована: {}", reasons.join("; "));
                }
                let report = installer::install_plan(&instance, &plan, Some(sink)).await?;
                Ok(json!({ "report": report, "plan": plan }))
            }
            .await
            .map_err(|error: anyhow::Error| format!("{error:#}"));
            let _ = tx.send(BackendMsg::ModrinthResult {
                id,
                result: Box::new(result),
                operation: Some(operation_id),
                store_tags: false,
                activity: Some((success_message, "success")),
            });
        });
    }

    fn cmd_modrinth_quick_install(&mut self, id: u64, args: &Value) {
        let instance = match self.require_modrinth_instance(args) {
            Ok(instance) => instance,
            Err(error) => {
                self.reply_err(id, error);
                return;
            }
        };
        let project_id = match arg_str(args, "project_id") {
            Ok(value) => value,
            Err(error) => {
                self.reply_err(id, error);
                return;
            }
        };
        let name = instance.config.name.clone();
        if self.running_instance.as_deref() == Some(name.as_str()) {
            self.reply_err(
                id,
                "Сначала остановите игру, чтобы изменить моды".to_string(),
            );
            return;
        }
        if self.has_active_operation(&name) {
            self.reply_err(
                id,
                "Дождитесь завершения текущей установки этого инстанса".to_string(),
            );
            return;
        }
        let environment = arg_opt_str(args, "environment").unwrap_or_else(|| "client".to_string());
        let mut version_types = arg_string_list(args, "version_types");
        if version_types.is_empty() {
            version_types.push("release".to_string());
        }
        let overwrite = args
            .get("overwrite")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let project_title =
            arg_opt_str(args, "project_title").unwrap_or_else(|| project_id.clone());

        self.next_operation_id += 1;
        let operation_id = self.next_operation_id;
        self.operations.insert(
            0,
            Operation {
                id: operation_id,
                kind: "modrinth".to_string(),
                instance: name.clone(),
                title: format!("Modrinth · {project_title}"),
                phase: "resolve".to_string(),
                message: "Подбор последней совместимой версии".to_string(),
                completed: 0,
                total: 0,
                bytes_downloaded: 0,
                bytes_total: 0,
                started_at_ms: chrono::Utc::now().timestamp_millis(),
                finished: None,
                finished_at_ms: None,
            },
        );
        self.prune_operations();
        self.emit_state();

        let api = self.modrinth_api.clone();
        let tx = self.tx.clone();
        let sink: ProgressSink = {
            let tx = self.tx.clone();
            std::sync::Arc::new(move |event: ModrinthProgress| {
                let _ = tx.send(BackendMsg::ModrinthProgress {
                    operation: operation_id,
                    event,
                });
            })
        };
        let success_message = format!("Modrinth: «{project_title}» установлен в «{name}»");
        self.runtime.spawn(async move {
            let result = async {
                let project = api.project(&project_id).await?;
                if !filter::project_is_available(&project) {
                    anyhow::bail!(
                        "Проект «{}» не опубликован (статус: {})",
                        project.title,
                        project.status
                    );
                }
                let loaders =
                    filter::version_request_loaders(&project.project_type, instance.config.loader);
                let versions = api
                    .project_versions(
                        &project.id,
                        &loaders,
                        std::slice::from_ref(&instance.config.mc_version),
                        false,
                    )
                    .await?;
                let version = filter::pick_latest_version(
                    &versions,
                    &project,
                    &instance,
                    &environment,
                    &version_types,
                )
                .cloned()
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "Нет совместимой версии для Minecraft {} и загрузчика {} (канал: {})",
                        instance.config.mc_version,
                        instance.config.loader,
                        version_types.join(", ")
                    )
                })?;
                let plan = dependencies::resolve(
                    &api,
                    &instance,
                    &project,
                    &version,
                    &ResolveOptions {
                        include_optional: Vec::new(),
                        environment,
                    },
                )
                .await?;
                if !plan.can_install() {
                    let mut reasons = plan.errors.clone();
                    reasons.extend(plan.conflicts.clone());
                    anyhow::bail!("Установка заблокирована: {}", reasons.join("; "));
                }
                let conflicts = installer::plan_conflicts(&instance, &plan)?;
                if !conflicts.is_empty() && !overwrite {
                    return Ok(json!({
                        "status": "conflict",
                        "project": project,
                        "version": version,
                        "conflicts": conflicts,
                    }));
                }
                let report = installer::install_plan_with_options(
                    &instance,
                    &plan,
                    Some(sink),
                    &installer::InstallOptions { overwrite },
                )
                .await?;
                Ok(json!({
                    "status": "installed",
                    "report": report,
                    "plan": plan,
                    "project": project,
                    "version": version,
                }))
            }
            .await
            .map_err(|error: anyhow::Error| format!("{error:#}"));
            let _ = tx.send(BackendMsg::ModrinthResult {
                id,
                result: Box::new(result),
                operation: Some(operation_id),
                store_tags: false,
                activity: Some((success_message, "success")),
            });
        });
    }

    fn cmd_modrinth_installed(&mut self, args: &Value) -> Result<Value, String> {
        let instance = self.require_modrinth_instance(args)?;
        let environment = arg_opt_str(args, "environment").unwrap_or_else(|| "client".to_string());
        let manifest = InstalledManifest::load(&instance).map_err(|error| format!("{error:#}"))?;
        let game_dir = instance.game_dir();
        let mut entries = Vec::new();
        for entry in manifest.entries.values() {
            let present = entry.is_present(&game_dir, false);
            let mut value = serde_json::to_value(entry)
                .map_err(|error| format!("Ошибка сериализации: {error}"))?;
            value["present"] = Value::Bool(present);
            entries.push(value);
        }
        Ok(json!({
            "entries": entries,
            "context": InstanceContext::from_instance(&instance, &environment),
        }))
    }

    fn cmd_modrinth_uninstall(&mut self, args: &Value) -> Result<Value, String> {
        let instance = self.require_modrinth_instance(args)?;
        let project_id = arg_str(args, "project_id")?;
        if self.running_instance.as_deref() == Some(instance.config.name.as_str()) {
            return Err("Сначала остановите игру, чтобы удалить моды".to_string());
        }
        if self.has_active_operation(&instance.config.name) {
            return Err("Дождитесь завершения текущей установки инстанса".to_string());
        }
        let removed = installed::uninstall(&instance, &project_id)
            .map_err(|error| format!("{error:#}"))?
            .ok_or_else(|| "Этот проект не установлен в выбранном инстансе".to_string())?;
        self.push_activity(
            format!(
                "Modrinth: «{}» удалён из «{}»",
                removed.title, instance.config.name
            ),
            "success",
        );
        self.emit_state();
        Ok(json!({ "removed": removed }))
    }

    fn cmd_modrinth_updates(&mut self, id: u64, args: &Value) {
        let instance = match self.require_modrinth_instance(args) {
            Ok(instance) => instance,
            Err(error) => {
                self.reply_err(id, error);
                return;
            }
        };
        let environment = arg_opt_str(args, "environment").unwrap_or_else(|| "client".to_string());
        let api = self.modrinth_api.clone();
        let tx = self.tx.clone();
        self.runtime.spawn(async move {
            let result = async {
                let manifest = InstalledManifest::load(&instance)?;
                let mut updates = Vec::new();
                let mut warnings = Vec::new();
                for entry in manifest.entries.values() {
                    if !entry.is_present(&instance.game_dir(), false) {
                        continue;
                    }
                    let project = match api.project(&entry.project_id).await {
                        Ok(project) => project,
                        Err(error) => {
                            warnings.push(format!("«{}»: {error:#}", entry.title));
                            continue;
                        }
                    };
                    let loaders = filter::version_request_loaders(
                        &project.project_type,
                        instance.config.loader,
                    );
                    let versions = match api
                        .project_versions(
                            &project.id,
                            &loaders,
                            std::slice::from_ref(&instance.config.mc_version),
                            false,
                        )
                        .await
                    {
                        Ok(versions) => versions,
                        Err(error) => {
                            warnings.push(format!("«{}»: {error:#}", entry.title));
                            continue;
                        }
                    };
                    let compatible = filter::compatible_versions(
                        versions,
                        &project,
                        &instance,
                        &environment,
                        &[],
                    );
                    let Some(best) = filter::pick_latest_version(
                        &compatible,
                        &project,
                        &instance,
                        &environment,
                        &["release".to_string()],
                    )
                    .cloned()
                    .or_else(|| compatible.first().cloned()) else {
                        continue;
                    };
                    let newer = best.id != entry.version_id
                        && entry
                            .published_at
                            .as_deref()
                            .map(|published| best.date_published.as_str() > published)
                            .unwrap_or(true);
                    if !newer {
                        continue;
                    }
                    updates.push(json!({
                        "project_id": entry.project_id.clone(),
                        "title": entry.title.clone(),
                        "project_type": entry.project_type.clone(),
                        "current_version": entry.version_number.clone(),
                        "current_version_id": entry.version_id.clone(),
                        "version_id": best.id.clone(),
                        "version_number": best.version_number.clone(),
                        "version_name": best.name.clone(),
                        "version_type": best.version_type.clone(),
                        "date_published": best.date_published.clone(),
                        "filename": best.primary_file().map(|file| file.filename.clone()),
                        "size": best.primary_file().map(|file| file.size),
                    }));
                }
                Ok(json!({
                    "updates": updates,
                    "warnings": warnings,
                    "checked": manifest.entries.len(),
                }))
            }
            .await
            .map_err(|error: anyhow::Error| format!("{error:#}"));
            let _ = tx.send(BackendMsg::ModrinthResult {
                id,
                result: Box::new(result),
                operation: None,
                store_tags: false,
                activity: None,
            });
        });
    }

    fn cmd_open_url(&mut self, args: &Value) -> Result<Value, String> {
        let url = arg_str(args, "url")?;
        if !url.starts_with("https://") {
            return Err("Разрешено открывать только HTTPS-ссылки".to_string());
        }
        open_external(&url)?;
        Ok(Value::Null)
    }

    fn finish_modrinth(
        &mut self,
        id: u64,
        result: Result<Value, String>,
        operation: Option<u64>,
        store_tags: bool,
        activity: Option<(String, &'static str)>,
    ) {
        if store_tags {
            if let Ok(value) = &result {
                match serde_json::from_value::<TagBundle>(value.clone()) {
                    Ok(tags) => self.modrinth_tags = Some(tags),
                    Err(error) => log::warn!("Некорректные теги Modrinth: {error}"),
                }
            }
        }
        if let Some(operation_id) = operation {
            let conflict = result
                .as_ref()
                .ok()
                .and_then(|value| value.get("status"))
                .and_then(Value::as_str)
                == Some("conflict");
            if let Some(operation) = self.operation_mut(operation_id) {
                operation.finished = Some(if conflict {
                    Ok("Требуется подтверждение перезаписи существующих файлов".to_string())
                } else {
                    match &result {
                        Ok(_) => Ok(activity
                            .as_ref()
                            .map(|(message, _)| message.clone())
                            .unwrap_or_else(|| "Готово".to_string())),
                        Err(error) => Err(error.clone()),
                    }
                });
                operation.finished_at_ms = Some(chrono::Utc::now().timestamp_millis());
            }
            self.prune_operations();
        }
        match &result {
            Ok(value) => {
                let conflict = value.get("status").and_then(Value::as_str) == Some("conflict");
                if let Some((message, kind)) = activity {
                    if !conflict {
                        self.push_activity(message, kind);
                    }
                }
                self.reply_ok(id, value.clone());
            }
            Err(error) => {
                self.push_activity(error.clone(), "error");
                self.reply_err(id, error.clone());
            }
        }
        if result.is_ok() || operation.is_some() {
            self.emit_state();
        }
    }

    // ---- Install, launch, stop ----------------------------------------

    fn begin_install(&mut self, name: &str) -> Result<(), String> {
        if self.has_active_operation(name) {
            return Err("Установка этого инстанса уже выполняется".to_string());
        }
        if self.running_instance.as_deref() == Some(name) {
            return Err("Сначала остановите игру".to_string());
        }
        let instance = self
            .manager
            .load(name)
            .map_err(|error| format!("{error:#}"))?;
        self.next_operation_id += 1;
        let id = self.next_operation_id;
        let title = format!(
            "Установка Minecraft {} · {}",
            instance.config.mc_version, instance.config.loader
        );
        self.operations.insert(
            0,
            Operation {
                id,
                kind: "install".to_string(),
                instance: name.to_string(),
                title,
                phase: "metadata".to_string(),
                message: "Подготовка установки".to_string(),
                completed: 0,
                total: 0,
                bytes_downloaded: 0,
                bytes_total: 0,
                started_at_ms: chrono::Utc::now().timestamp_millis(),
                finished: None,
                finished_at_ms: None,
            },
        );
        self.prune_operations();
        self.push_activity(format!("Начата установка «{name}»"), "install");
        self.emit_state();
        let paths = self.paths.clone();
        let config = self.config.clone();
        let tx = self.tx.clone();
        let instance_name = name.to_string();
        let sink: InstallEventSink = {
            let tx = self.tx.clone();
            std::sync::Arc::new(move |event: InstallEvent| {
                let _ = tx.send(BackendMsg::InstallProgress { id, event });
            })
        };
        self.runtime.spawn(async move {
            let result = async {
                let downloader = Downloader::new(8)?;
                let cache = MetadataCache::new(paths.cache.clone(), downloader.client().clone())?;
                install_instance(&paths, &config, &cache, &downloader, &instance, Some(sink)).await
            }
            .await
            .map_err(|error| format!("{error:#}"));
            let _ = tx.send(BackendMsg::InstallFinished {
                id,
                instance: instance_name,
                result: Box::new(result),
            });
        });
        Ok(())
    }

    fn finish_install(
        &mut self,
        id: u64,
        instance_name: &str,
        result: Result<InstallOutcome, String>,
    ) {
        match result {
            Ok(outcome) => {
                let update_result = self.manager.update(instance_name, |stored| {
                    stored.installed = true;
                    stored.last_error = None;
                    stored.profile_id = Some(outcome.profile_id.clone());
                    stored.loader_version = outcome.loader_version.clone();
                    stored.java_major = Some(outcome.java_major);
                    stored.java_component = outcome.java_component.clone();
                    Ok(())
                });
                if let Err(error) = update_result {
                    self.push_activity(format!("Не удалось сохранить инстанс: {error:#}"), "error");
                }
                self.push_activity(
                    format!(
                        "Инстанс «{instance_name}» установлен (профиль {})",
                        outcome.profile_id
                    ),
                    "success",
                );
                if let Some(operation) = self.operation_mut(id) {
                    operation.finished =
                        Some(Ok(format!("Установка завершена: {}", outcome.profile_id)));
                    operation.finished_at_ms = Some(chrono::Utc::now().timestamp_millis());
                }
            }
            Err(error) => {
                let marker_exists = self
                    .manager
                    .root()
                    .join(instance_name)
                    .join("data")
                    .join(".installed")
                    .is_file();
                let _ = self.manager.update(instance_name, |stored| {
                    stored.last_error = Some(error.clone());
                    stored.installed = marker_exists;
                    Ok(())
                });
                self.push_activity(
                    format!("Установка «{instance_name}» не удалась: {error}"),
                    "error",
                );
                if let Some(operation) = self.operation_mut(id) {
                    operation.finished = Some(Err(error));
                    operation.finished_at_ms = Some(chrono::Utc::now().timestamp_millis());
                }
            }
        }
        self.prune_operations();
        self.java_runtimes = scan_java_runtimes(&self.paths);
        let preferred = self.selected.clone();
        let _ = self.refresh_instances(preferred);
        self.emit_state();
    }

    fn launch_instance(&mut self, name: &str) -> Result<Value, String> {
        if self.child.is_some() {
            return Err(format!(
                "Minecraft уже запущен ({}). Остановите текущую игру.",
                self.running_instance.clone().unwrap_or_default()
            ));
        }
        if let Some(operation) = self.operation_for_instance(name) {
            if operation.finished.is_none() {
                return Err("Дождитесь завершения установки".to_string());
            }
        }
        if let Err(error) = self.config.validate_nickname() {
            return Err(format!("Проверьте оффлайн-никнейм в настройках: {error}"));
        }
        let instance = self
            .manager
            .load(name)
            .map_err(|error| format!("{error:#}"))?;
        let launch = crate::launcher::launch_instance(&instance, &self.config.nickname)
            .map_err(|error| format!("{error:#}"))?;
        let pid = launch.pid;
        self.running_pid = Some(pid);
        self.running_instance = Some(name.to_string());
        self.child = Some(launch.child);
        self.push_activity(
            format!("Minecraft запущен для «{name}» (PID {pid})"),
            "launch",
        );
        self.emit_state();
        if self.config.close_after_launch {
            self.exit_requested = true;
        }
        Ok(json!({ "pid": pid }))
    }

    fn stop_instance(&mut self) -> Result<(), String> {
        let Some(child) = self.child.as_mut() else {
            return Err("Minecraft не запущен".to_string());
        };
        let name = self.running_instance.clone().unwrap_or_default();
        if let Err(error) = child.kill() {
            return Err(format!("Не удалось остановить игру: {error}"));
        }
        let _ = child.wait();
        self.child = None;
        self.running_instance = None;
        self.running_pid = None;
        self.push_activity(format!("Игра «{name}» остановлена"), "info");
        self.emit_state();
        Ok(())
    }

    fn poll_child(&mut self) {
        let Some(child) = self.child.as_mut() else {
            return;
        };
        match child.try_wait() {
            Ok(Some(status)) => {
                let name = self.running_instance.clone().unwrap_or_default();
                let (text, kind) = if status.success() {
                    (format!("Игра «{name}» завершилась: {status}"), "info")
                } else {
                    (
                        format!("Игра «{name}» завершилась с ненулевым кодом: {status}"),
                        "warning",
                    )
                };
                self.push_activity(text, kind);
                self.child = None;
                self.running_instance = None;
                self.running_pid = None;
                self.emit_state();
            }
            Ok(None) => {}
            Err(error) => {
                let name = self.running_instance.clone().unwrap_or_default();
                self.push_activity(
                    format!("Не удалось получить состояние игры «{name}»: {error}"),
                    "error",
                );
                self.child = None;
                self.running_instance = None;
                self.running_pid = None;
                self.emit_state();
            }
        }
    }

    // ---- Helpers ------------------------------------------------------

    fn operation_mut(&mut self, id: u64) -> Option<&mut Operation> {
        self.operations
            .iter_mut()
            .find(|operation| operation.id == id)
    }

    fn operation_for_instance(&self, name: &str) -> Option<&Operation> {
        self.operations
            .iter()
            .find(|operation| operation.instance == name)
    }

    fn has_active_operation(&self, name: &str) -> bool {
        self.operations
            .iter()
            .any(|operation| operation.finished.is_none() && operation.instance == name)
    }

    /// Keep the widget history bounded. Active tasks are never discarded; only
    /// the oldest completed entries are dropped.
    fn prune_operations(&mut self) {
        while self.operations.len() > MAX_OPERATIONS {
            let Some(position) = self
                .operations
                .iter()
                .rposition(|operation| operation.finished.is_some())
            else {
                break;
            };
            self.operations.remove(position);
        }
    }

    fn prune_server_operations(&mut self) {
        while self.server_operations.len() > MAX_OPERATIONS {
            let Some(position) = self
                .server_operations
                .iter()
                .rposition(|operation| operation.finished.is_some())
            else {
                break;
            };
            self.server_operations.remove(position);
        }
    }

    fn refresh_instances(&mut self, prefer: Option<String>) -> Result<(), String> {
        let mut instances = self.manager.list().map_err(|error| format!("{error:#}"))?;
        let mut recovered = false;
        for instance in &instances {
            if !instance
                .dir
                .join(crate::workspace::install::JOURNAL_FILE)
                .is_file()
            {
                continue;
            }
            match crate::workspace::install::recover_interrupted(&self.manager, instance) {
                Ok(()) => {
                    recovered = true;
                    log::info!(
                        "Незавершённое обновление NEXUS Workspace в «{}» отменено",
                        instance.config.name
                    );
                }
                Err(error) => log::error!(
                    "Не удалось восстановить обновление NEXUS Workspace в «{}»: {error:#}",
                    instance.config.name
                ),
            }
        }
        if recovered {
            instances = self.manager.list().map_err(|error| format!("{error:#}"))?;
        }
        self.instances = instances;
        if let Some(prefer) = prefer {
            self.selected = Some(prefer);
        }
        let selection_still_valid = self
            .selected
            .as_ref()
            .map(|name| {
                self.instances
                    .iter()
                    .any(|instance| &instance.config.name == name)
            })
            .unwrap_or(false);
        if !selection_still_valid {
            self.selected = self
                .instances
                .first()
                .map(|instance| instance.config.name.clone());
        }
        Ok(())
    }

    fn push_activity(&mut self, text: impl Into<String>, kind: &'static str) {
        let text = text.into();
        if kind == "error" || kind == "warning" {
            log::warn!("{text}");
        }
        self.next_activity_id += 1;
        self.activity.insert(
            0,
            Activity {
                id: self.next_activity_id,
                text,
                kind,
                at_ms: chrono::Utc::now().timestamp_millis(),
            },
        );
        self.activity.truncate(MAX_ACTIVITY);
    }

    fn state_json(&self) -> Value {
        let running_name = self.running_instance.as_deref();
        let java: Vec<Value> = self
            .java_runtimes
            .iter()
            .map(|runtime| {
                json!({
                    "component": runtime.component,
                    "version_name": runtime.version_name,
                    "major": runtime.major,
                    "path": runtime.path,
                })
            })
            .collect();
        let versions = json!({
            "loaded": self.versions.is_some(),
            "loading": self.versions_loading,
            "error": self.versions_error,
            "latest_release": self.versions.as_ref().map(|manifest| manifest.latest.release.clone()),
            "latest_snapshot": self.versions.as_ref().map(|manifest| manifest.latest.snapshot.clone()),
            "count": self.versions.as_ref().map(|manifest| manifest.versions.len()),
        });
        let server_java: Vec<Value> = adoptium::installed_runtimes(&self.paths.runtimes)
            .into_iter()
            .map(|runtime| {
                json!({
                    "version_name": runtime.version_name,
                    "major": runtime.major,
                    "path": runtime.path.to_string_lossy(),
                })
            })
            .collect();
        let classic_background = self
            .config
            .classic_background
            .as_ref()
            .filter(|background| {
                self.paths
                    .classic_background_dir()
                    .join(&background.media)
                    .is_file()
            })
            .map(|background| {
                json!({
                    "kind": background.kind,
                    "name": background.name,
                    "updated_ms": background.updated_ms,
                    "url": classic_background_url(background.updated_ms),
                })
            });
        json!({
            "config": {
                "nickname": self.config.nickname,
                "instances_dir": self.config.resolved_instances_dir(&self.paths).to_string_lossy(),
                "servers_dir": self.config.resolved_servers_dir(&self.paths).to_string_lossy(),
                "close_after_launch": self.config.close_after_launch,
                "ui_theme": self.config.ui_theme,
                "classic_background": classic_background,
                "welcome_completed": self.config.welcome_completed,
            },
            "paths": {
                "root": self.paths.root.to_string_lossy(),
                "cache": self.paths.cache.to_string_lossy(),
                "runtimes": self.paths.runtimes.to_string_lossy(),
                "logs": self.paths.logs.to_string_lossy(),
                "instances": self.manager.root().to_string_lossy(),
                "servers": self.server_manager.root().to_string_lossy(),
            },
            "instances": self.instances.iter().map(|instance| instance_json(instance, running_name == Some(instance.config.name.as_str()))).collect::<Vec<_>>(),
            "servers": self.servers.iter().map(|server| self.server_summary_json(server)).collect::<Vec<_>>(),
            "server_selected": self.selected_server,
            "server_operations": self.server_operations.iter().map(operation_json).collect::<Vec<_>>(),
            "server_java": server_java,
            "selected": self.selected,
            "running": self.running_instance.as_ref().map(|name| json!({
                "instance": name,
                "pid": self.running_pid,
            })),
            "operations": self.operations.iter().map(operation_json).collect::<Vec<_>>(),
            "versions": versions,
            "workspace": {
                "connected": self.workspace_store().exists(),
                "base_url": self.config.workspace_base_url,
                "username": self.config.workspace_username,
                "catalog": self.workspace_catalog,
                "loading": self.workspace_catalog_loading,
                "error": self.workspace_catalog_error,
            },
            "java": java,
            "activity": self.activity.iter().map(|activity| json!({
                "id": activity.id,
                "text": activity.text,
                "kind": activity.kind,
                "at_ms": activity.at_ms,
            })).collect::<Vec<_>>(),
            "platform": platform_label(),
            "launcher_version": crate::LAUNCHER_VERSION,
            "startup_error": self.startup_error,
        })
    }

    fn emit_state(&self) {
        let state = self.state_json();
        let payload = match serde_json::to_string(&state) {
            Ok(payload) => payload,
            Err(error) => {
                log::error!("Не удалось сериализовать состояние UI: {error}");
                return;
            }
        };
        let literal = match serde_json::to_string(&payload) {
            Ok(literal) => literal,
            Err(_) => return,
        };
        self.send_script(format!("window.__nexusState(JSON.parse({literal}));"));
    }

    fn reply_ok(&self, id: u64, data: Value) {
        let payload = match serde_json::to_string(&data) {
            Ok(payload) => payload,
            Err(error) => {
                self.reply_err(id, format!("Ошибка сериализации ответа: {error}"));
                return;
            }
        };
        let literal = match serde_json::to_string(&payload) {
            Ok(literal) => literal,
            Err(_) => return,
        };
        self.send_script(format!(
            "window.__nexusResolve({id}, true, JSON.parse({literal}));"
        ));
    }

    fn reply_err(&self, id: u64, error: String) {
        let message = serde_json::to_string(&error).unwrap_or_else(|_| "\"Ошибка\"".to_string());
        self.send_script(format!("window.__nexusReject({id}, {message});"));
    }

    fn send_script(&self, script: String) {
        if self.proxy.send_event(UiEvent::Script(script)).is_err() {
            log::debug!("Окно лаунчера уже закрыто; событие пропущено");
        }
    }
}

fn instance_json(instance: &Instance, running: bool) -> Value {
    let installed = instance.is_installed();
    let status = if running {
        "running"
    } else if installed {
        "installed"
    } else {
        "missing"
    };
    json!({
        "name": instance.config.name,
        "mc_version": instance.config.mc_version,
        "loader": instance.config.loader.to_string(),
        "loader_key": loader_key(instance.config.loader),
        "loader_version": instance.config.loader_version,
        "profile_id": instance.config.profile_id,
        "java_major": instance.config.java_major,
        "java_component": instance.config.java_component,
        "memory_mb": instance.config.memory_mb,
        "extra_jvm_args": instance.config.extra_jvm_args,
        "installed": installed,
        "running": running,
        "status": status,
        "last_error": instance.config.last_error,
        "dir": instance.dir.to_string_lossy(),
        "game_dir": instance.game_dir().to_string_lossy(),
        "data_dir": instance.data_dir().to_string_lossy(),
        "logs_dir": instance.logs_dir().to_string_lossy(),
        "created_at": instance.config.created_at,
        "updated_at": instance.config.updated_at,
        "workspace": instance.config.workspace.as_ref().map(|link| json!({
            "build_id": link.build_id,
            "slug": link.slug,
            "release": link.release,
            "installed_at": link.installed_at,
        })),
    })
}

fn component_directory(kind: &str) -> Result<&'static str, String> {
    match kind.to_ascii_lowercase().as_str() {
        "mod" | "mods" => Ok("mods"),
        "resourcepack" | "resourcepacks" => Ok("resourcepacks"),
        "shader" | "shaders" | "shaderpacks" => Ok("shaderpacks"),
        other => Err(format!("Неизвестный тип компонента: {other}")),
    }
}

fn component_project_type(kind: &str) -> Result<&'static str, String> {
    match kind.to_ascii_lowercase().as_str() {
        "mod" | "mods" => Ok("mod"),
        "resourcepack" | "resourcepacks" => Ok("resourcepack"),
        "shader" | "shaders" | "shaderpacks" => Ok("shader"),
        other => Err(format!("Неизвестный тип компонента: {other}")),
    }
}

fn instance_component_counts(instance: &Instance, manifest: Option<&InstalledManifest>) -> Value {
    let mut result = serde_json::Map::new();
    for kind in ["mod", "resourcepack", "shader"] {
        let directory = component_directory(kind).unwrap_or("mods");
        let project_type = component_project_type(kind).unwrap_or("mod");
        let managed = manifest
            .map(|manifest| {
                manifest
                    .entries
                    .values()
                    .filter(|entry| entry.project_type == project_type)
                    .count()
            })
            .unwrap_or(0);
        let files = std::fs::read_dir(instance.game_dir().join(directory))
            .map(|entries| entries.filter_map(Result::ok).count())
            .unwrap_or(0);
        result.insert(
            kind.to_string(),
            json!({
                "managed": managed,
                "files": files,
                "directory": directory,
            }),
        );
    }
    Value::Object(result)
}

fn cache_entry_json(path: &str, entry: &LocalFileCacheEntry) -> Value {
    json!({
        "path": path,
        "sha1": entry.sha1,
        "project_id": entry.project_id,
        "icon_url": entry.icon_url,
        "client_side": entry.client_side,
        "server_side": entry.server_side,
        "environment": entry.environment,
        "size": entry.size,
        "modified_ms": entry.modified_ms,
    })
}

fn instance_components_payload(instance: &Instance, kind: &str) -> Result<Value, String> {
    let directory = component_directory(kind)?;
    let project_type = component_project_type(kind)?;
    let manifest = InstalledManifest::load(instance).map_err(|error| format!("{error:#}"))?;
    let game_dir = instance.game_dir();
    let content_dir = game_dir.join(directory);
    std::fs::create_dir_all(&content_dir)
        .map_err(|error| format!("Не удалось создать {}: {error}", content_dir.display()))?;
    let mut managed_paths: HashSet<String> = HashSet::new();
    let mut entries: Vec<Value> = Vec::new();
    for entry in manifest
        .entries
        .values()
        .filter(|entry| entry.project_type == project_type)
    {
        let present = entry.is_present(&game_dir, false);
        if entry.files.is_empty() {
            managed_paths.insert(entry.relative_path.clone());
        } else {
            for file in &entry.files {
                managed_paths.insert(file.path.clone());
            }
        }
        let mut value =
            serde_json::to_value(entry).map_err(|error| format!("Ошибка сериализации: {error}"))?;
        value["managed"] = Value::Bool(true);
        value["present"] = Value::Bool(present);
        value["last_modified_ms"] = json!(entry
            .primary_path(&game_dir)
            .ok()
            .and_then(|path| std::fs::metadata(path).ok())
            .and_then(|metadata| metadata.modified().ok())
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_millis() as i64)
            .unwrap_or(0));
        entries.push(value);
    }
    let listed = server_files::list(&game_dir, directory).map_err(|error| format!("{error:#}"))?;
    let local_cache = LocalFileCache::load(instance).unwrap_or_default();
    for file in listed {
        if file.is_symlink || managed_paths.contains(&file.path) {
            continue;
        }
        let cached = local_cache.entry(&file.path, file.size, file.modified_ms);
        entries.push(json!({
            "managed": false,
            "project_id": cached.and_then(|entry| entry.project_id.clone()),
            "sha1": cached.and_then(|entry| entry.sha1.clone()),
            "icon_url": cached.and_then(|entry| entry.icon_url.clone()),
            "client_side": cached.map(|entry| entry.client_side.clone()).unwrap_or_default(),
            "server_side": cached.map(|entry| entry.server_side.clone()).unwrap_or_default(),
            "environment": cached.map(|entry| entry.environment.clone()).unwrap_or(Value::Null),
            "lookup_checked": cached.is_some(),
            "title": file.name,
            "filename": file.name,
            "relative_path": file.path,
            "files": [{
                "path": file.path,
                "size": file.size,
            }],
            "present": true,
            "size": file.size,
            "last_modified_ms": file.modified_ms,
            "is_dir": file.is_dir,
        }));
    }
    entries.sort_by(|left, right| {
        let left_managed = left
            .get("managed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let right_managed = right
            .get("managed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        right_managed.cmp(&left_managed).then_with(|| {
            left.get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_lowercase()
                .cmp(
                    &right
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_lowercase(),
                )
        })
    });
    Ok(json!({
        "kind": kind,
        "directory": directory,
        "entries": entries,
        "managed": manifest.entries.values().filter(|entry| entry.project_type == project_type).count(),
    }))
}

fn delete_instance_content(instance: &Instance, kind: &str, path: &str) -> Result<(), String> {
    let directory = component_directory(kind)?;
    let content_root = instance.game_dir().join(directory);
    let target =
        server_files::resolve(&instance.game_dir(), path).map_err(|error| format!("{error:#}"))?;
    if target == content_root || !target.starts_with(&content_root) {
        return Err("Можно удалять только файлы внутри каталога компонентов инстанса".to_string());
    }
    if target.is_dir() {
        std::fs::remove_dir_all(&target)
            .map_err(|error| format!("Не удалось удалить {}: {error}", target.display()))?;
    } else {
        std::fs::remove_file(&target)
            .map_err(|error| format!("Не удалось удалить {}: {error}", target.display()))?;
    }
    Ok(())
}

fn ensure_config_path(path: &str) -> Result<(), String> {
    let normalized = path.replace('\\', "/");
    let allowed_root = matches!(
        normalized.as_str(),
        "options.txt" | "optionsof.txt" | "iris.properties"
    );
    if normalized.starts_with("config/") || allowed_root {
        if normalized.contains("..") {
            return Err("Путь к конфигурации небезопасен".to_string());
        }
        return Ok(());
    }
    Err("Редактировать можно только файлы в config/ и корневые файлы опций".to_string())
}

fn instance_configs_payload(instance: &Instance) -> Result<Value, String> {
    let game_dir = instance.game_dir();
    std::fs::create_dir_all(&game_dir)
        .map_err(|error| format!("Не удалось создать {}: {error}", game_dir.display()))?;
    let mut entries: Vec<Value> = Vec::new();
    let mut seen = HashSet::new();
    if game_dir.join("config").is_dir() {
        collect_config_entries(&game_dir, "config", 0, &mut entries, &mut seen);
    }
    if let Ok(listed) = server_files::list(&game_dir, "") {
        for file in listed {
            if file.is_dir
                || file.is_symlink
                || !matches!(
                    file.name.as_str(),
                    "options.txt" | "optionsof.txt" | "iris.properties"
                )
            {
                continue;
            }
            if seen.insert(file.path.clone()) {
                entries.push(json!({
                    "name": file.name,
                    "path": file.path,
                    "size": file.size,
                    "modified_ms": file.modified_ms,
                }));
            }
        }
    }
    entries.sort_by(|left, right| {
        left.get("path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_lowercase()
            .cmp(
                &right
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_lowercase(),
            )
    });
    Ok(json!({
        "entries": entries,
        "config_dir": game_dir.join("config").to_string_lossy(),
    }))
}

fn collect_config_entries(
    root: &Path,
    relative: &str,
    depth: usize,
    out: &mut Vec<Value>,
    seen: &mut HashSet<String>,
) {
    if depth > 8 || out.len() >= 2_000 {
        return;
    }
    let Ok(listed) = server_files::list(root, relative) else {
        return;
    };
    for file in listed {
        if file.is_symlink {
            continue;
        }
        if file.is_dir {
            collect_config_entries(root, &file.path, depth + 1, out, seen);
            continue;
        }
        if seen.insert(file.path.clone()) {
            out.push(json!({
                "name": file.name,
                "path": file.path,
                "size": file.size,
                "modified_ms": file.modified_ms,
            }));
        }
    }
}

fn read_text_tail(path: &Path, max_bytes: u64) -> anyhow::Result<(String, bool, u64, i64)> {
    let metadata = std::fs::metadata(path)
        .with_context(|| format!("Не удалось прочитать {}", path.display()))?;
    let size = metadata.len();
    let modified_ms = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0);
    let mut file =
        File::open(path).with_context(|| format!("Не удалось открыть {}", path.display()))?;
    let truncated = size > max_bytes;
    if truncated {
        file.seek(SeekFrom::Start(size - max_bytes))?;
    }
    let mut bytes = Vec::with_capacity((size.min(max_bytes)) as usize);
    file.read_to_end(&mut bytes)?;
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if truncated {
        if let Some(index) = text.find('\n') {
            text.drain(..=index);
        }
    }
    Ok((text, truncated, size, modified_ms))
}

fn operation_json(operation: &Operation) -> Value {
    let percent = if operation.total > 0 {
        operation.completed as f64 / operation.total as f64
    } else if operation.bytes_total > 0 {
        operation.bytes_downloaded as f64 / operation.bytes_total as f64
    } else {
        0.0
    };
    let finished = match &operation.finished {
        Some(Ok(message)) => json!({ "ok": true, "message": message }),
        Some(Err(error)) => json!({ "ok": false, "message": error }),
        None => Value::Null,
    };
    let finished_at_ms = operation.finished_at_ms.unwrap_or(0);
    json!({
        "id": operation.id,
        "kind": operation.kind,
        "instance": operation.instance,
        "title": operation.title,
        "phase": operation.phase,
        "phase_label": phase_label(&operation.phase),
        "message": operation.message,
        "completed": operation.completed,
        "total": operation.total,
        "bytes_downloaded": operation.bytes_downloaded,
        "bytes_total": operation.bytes_total,
        "percent": (percent * 100.0).clamp(0.0, 100.0),
        "started_at_ms": operation.started_at_ms,
        "finished_at_ms": finished_at_ms,
        "active": operation.finished.is_none(),
        "finished": finished,
    })
}

fn versions_payload(manifest: &VersionManifest) -> Value {
    json!({
        "latest": {
            "release": manifest.latest.release,
            "snapshot": manifest.latest.snapshot,
        },
        "versions": manifest.versions.iter().map(|version| json!({
            "id": version.id,
            "type": version.version_type,
        })).collect::<Vec<_>>(),
    })
}

fn loader_payload(entry: &LoaderCacheEntry) -> Value {
    json!({
        "builds": entry.builds.iter().map(|build| json!({
            "version": build.version,
            "build": build.build,
            "label": build.label,
            "channel": build.channel,
            "recommended": build.recommended,
            "latest": build.latest,
        })).collect::<Vec<_>>(),
        "default_version": entry.default_version,
    })
}

fn availability_payload(result: &Result<LoaderCacheEntry, String>) -> Value {
    match result {
        Ok(entry) => {
            let mut payload = loader_payload(entry);
            if let Value::Object(map) = &mut payload {
                map.insert(
                    "status".to_string(),
                    json!(if entry.builds.is_empty() {
                        "unavailable"
                    } else {
                        "available"
                    }),
                );
                map.insert("error".to_string(), Value::Null);
            }
            payload
        }
        Err(error) => json!({
            "status": "error",
            "error": error,
            "builds": [],
            "default_version": Value::Null,
        }),
    }
}

async fn fetch_loader_entry(
    cache: &MetadataCache,
    config: &AppConfig,
    loader: LoaderKind,
    mc_version: &str,
    force: bool,
) -> anyhow::Result<LoaderCacheEntry> {
    match loader {
        LoaderKind::Fabric => {
            let loaders = crate::fabric_installer::compatible_loaders(
                cache,
                &config.fabric_api_base,
                mc_version,
            )
            .await?;
            let default_version = loaders
                .iter()
                .find(|entry| entry.loader.stable)
                .or_else(|| loaders.first())
                .map(|entry| entry.loader.version.clone());
            let mut seen_stable = false;
            let builds = loaders
                .into_iter()
                .enumerate()
                .map(|(index, entry)| {
                    let stable = entry.loader.stable;
                    let recommended = stable && !seen_stable;
                    if recommended {
                        seen_stable = true;
                    }
                    LoaderInfo {
                        version: entry.loader.version.clone(),
                        build: entry.loader.version.clone(),
                        label: format!(
                            "{}  ·  {}",
                            entry.loader.version,
                            if stable { "Stable" } else { "Beta" }
                        ),
                        channel: if stable { "Stable" } else { "Beta" }.to_string(),
                        recommended,
                        latest: index == 0,
                    }
                })
                .collect();
            Ok(LoaderCacheEntry {
                builds,
                default_version,
            })
        }
        LoaderKind::Quilt => {
            let loaders = crate::quilt_installer::compatible_loaders(
                cache,
                &config.quilt_api_base,
                mc_version,
            )
            .await?;
            let default_version = loaders
                .iter()
                .find(|entry| entry.loader.stable)
                .or_else(|| loaders.first())
                .map(|entry| entry.loader.version.clone());
            let mut seen_stable = false;
            let builds = loaders
                .into_iter()
                .enumerate()
                .map(|(index, entry)| {
                    let stable = entry.loader.stable;
                    let recommended = stable && !seen_stable;
                    if recommended {
                        seen_stable = true;
                    }
                    LoaderInfo {
                        version: entry.loader.version.clone(),
                        build: entry.loader.version.clone(),
                        label: format!(
                            "{}  ·  {}",
                            entry.loader.version,
                            if stable { "Stable" } else { "Beta" }
                        ),
                        channel: if stable { "Stable" } else { "Beta" }.to_string(),
                        recommended,
                        latest: index == 0,
                    }
                })
                .collect();
            Ok(LoaderCacheEntry {
                builds,
                default_version,
            })
        }
        LoaderKind::Forge | LoaderKind::NeoForge => {
            let builds =
                crate::loader_catalog::list_builds(cache, config, loader, mc_version, force)
                    .await?;
            let default_version =
                crate::loader_catalog::default_build(&builds).map(|build| build.version.clone());
            let builds = builds
                .into_iter()
                .map(|build| {
                    let label = build.label();
                    LoaderInfo {
                        version: build.version,
                        build: build.build,
                        label,
                        channel: build.channel.label().to_string(),
                        recommended: build.recommended,
                        latest: build.latest,
                    }
                })
                .collect();
            Ok(LoaderCacheEntry {
                builds,
                default_version,
            })
        }
        LoaderKind::Vanilla => Ok(LoaderCacheEntry {
            builds: Vec::new(),
            default_version: None,
        }),
    }
}

fn loader_cache_key(loader: LoaderKind, mc_version: &str) -> String {
    format!("{}|{}", loader_key(loader), mc_version)
}

fn loader_key(loader: LoaderKind) -> &'static str {
    match loader {
        LoaderKind::Vanilla => "vanilla",
        LoaderKind::Fabric => "fabric",
        LoaderKind::Forge => "forge",
        LoaderKind::NeoForge => "neoforge",
        LoaderKind::Quilt => "quilt",
    }
}

fn phase_label(phase: &str) -> &'static str {
    match phase {
        "metadata" => "Метаданные",
        "fabric" => "Fabric",
        "quilt" => "Quilt",
        "loader" | "forge" | "neoforge" => "Загрузчик",
        "workspace" => "NEXUS Workspace",
        "files" => "Файлы сборки",
        "java" => "Java",
        "client" => "Клиент",
        "libraries" => "Библиотеки",
        "assets" => "Ресурсы",
        "logging" => "Логирование",
        "resolve" => "Зависимости",
        "download" => "Загрузка",
        "verify" => "Проверка",
        "extract" => "Распаковка",
        "done" => "Готово",
        "error" => "Ошибка",
        _ => "Операция",
    }
}

fn platform_label() -> String {
    if cfg!(all(windows, target_arch = "x86_64")) {
        "Windows x64".to_string()
    } else {
        format!("{} {}", std::env::consts::OS, std::env::consts::ARCH)
    }
}

fn scan_java_runtimes(paths: &AppPaths) -> Vec<JavaInfo> {
    let mut runtimes = Vec::new();
    let Ok(entries) = std::fs::read_dir(&paths.runtimes) else {
        return runtimes;
    };
    for entry in entries.flatten() {
        let marker_path = entry.path().join(".nexus-runtime.json");
        let Ok(marker) = util::read_json::<Value>(&marker_path) else {
            continue;
        };
        let component = marker
            .get("component")
            .and_then(Value::as_str)
            .unwrap_or("java")
            .to_string();
        let version_name = marker
            .get("version_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let java_path = marker
            .get("java_path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if java_path.is_empty() || !Path::new(&java_path).is_file() {
            continue;
        }
        let Some(major) = crate::java_manager::runtime_major(&version_name) else {
            continue;
        };
        runtimes.push(JavaInfo {
            component,
            version_name,
            major,
            path: java_path,
        });
    }
    runtimes.sort_by(|left, right| {
        right
            .major
            .cmp(&left.major)
            .then_with(|| left.component.cmp(&right.component))
    });
    runtimes
}

fn open_folder(path: &Path) -> Result<(), String> {
    std::fs::create_dir_all(path)
        .map_err(|error| format!("Не удалось создать каталог {}: {error}", path.display()))?;
    #[cfg(windows)]
    {
        Command::new("explorer")
            .arg(path)
            .spawn()
            .map_err(|error| format!("Не удалось открыть проводник: {error}"))?;
    }
    #[cfg(not(windows))]
    {
        Command::new("xdg-open")
            .arg(path)
            .spawn()
            .map_err(|error| format!("Не удалось открыть файловый менеджер: {error}"))?;
    }
    Ok(())
}

fn arg_str(args: &Value, key: &str) -> Result<String, String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| format!("Не указан параметр «{key}»"))
}

fn arg_opt_str(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|value| !value.is_empty())
}

fn arg_string_set(args: &Value, key: &str) -> Result<HashSet<String>, String> {
    let Some(values) = args.get(key) else {
        return Ok(HashSet::new());
    };
    let Some(values) = values.as_array() else {
        return Err(format!("Параметр «{key}» должен быть массивом"));
    };
    let mut result = HashSet::new();
    for value in values {
        let Some(value) = value.as_str() else {
            return Err(format!("Параметр «{key}» содержит не строку"));
        };
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        crate::workspace::manifest::validate_relative_path(value)
            .map_err(|error| format!("{error:#}"))?;
        result.insert(value.to_string());
    }
    Ok(result)
}

fn arg_u32(args: &Value, key: &str) -> Option<u32> {
    args.get(key)
        .and_then(|value| {
            value
                .as_u64()
                .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
        })
        .and_then(|value| u32::try_from(value).ok())
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn arg_string_list(args: &Value, key: &str) -> Vec<String> {
    args.get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Clone, Debug, Default)]
struct LocalInstalledProject {
    version_id: Option<String>,
    version_number: String,
    version_name: String,
    version_type: String,
    date_published: Option<String>,
    filename: String,
    relative_path: String,
}

impl LocalInstalledProject {
    fn from_cache(path: &str, entry: &LocalFileCacheEntry) -> Option<(String, Self)> {
        let project_id = entry.project_id.clone()?;
        Some((
            project_id,
            Self {
                version_id: entry.version_id.clone(),
                version_number: entry.version_number.clone().unwrap_or_default(),
                version_name: entry.version_name.clone().unwrap_or_default(),
                version_type: entry.version_type.clone().unwrap_or_default(),
                date_published: entry.date_published.clone(),
                filename: entry
                    .filename
                    .clone()
                    .unwrap_or_else(|| file_basename(path)),
                relative_path: path.to_string(),
            },
        ))
    }

    fn from_version(path: &str, version: &crate::modrinth::models::Version) -> Self {
        Self {
            version_id: Some(version.id.clone()),
            version_number: version.version_number.clone(),
            version_name: version.name.clone(),
            version_type: version.version_type.clone(),
            date_published: Some(version.date_published.clone()),
            filename: version
                .primary_file()
                .map(|file| file.filename.clone())
                .unwrap_or_else(|| file_basename(path)),
            relative_path: path.to_string(),
        }
    }
}

fn file_basename(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_string()
}

fn fill_cache_entry_version(
    entry: &mut LocalFileCacheEntry,
    path: &str,
    version: &crate::modrinth::models::Version,
) {
    entry.project_id = Some(version.project_id.clone());
    entry.version_id = Some(version.id.clone());
    entry.version_number = Some(version.version_number.clone());
    entry.version_name = Some(version.name.clone());
    entry.version_type = Some(version.version_type.clone());
    entry.date_published = Some(version.date_published.clone());
    entry.filename = Some(
        version
            .primary_file()
            .map(|file| file.filename.clone())
            .unwrap_or_else(|| file_basename(path)),
    );
    if entry.environment.is_null() {
        entry.environment = version.environment.clone();
    }
}

fn merge_local_match(
    map: &mut HashMap<String, LocalInstalledProject>,
    project_id: String,
    local: LocalInstalledProject,
) {
    match map.get(&project_id) {
        Some(existing) => {
            let existing_has_version = existing.version_id.is_some();
            let local_has_version = local.version_id.is_some();
            let existing_date = existing.date_published.as_deref().unwrap_or("");
            let local_date = local.date_published.as_deref().unwrap_or("");
            if (local_has_version && !existing_has_version) || local_date > existing_date {
                map.insert(project_id, local);
            }
        }
        None => {
            map.insert(project_id, local);
        }
    }
}

/// Match files that are present in an instance but absent from `installed.json`
/// (manual copies, old launcher versions, modpack overrides) to Modrinth
/// projects. This mirrors the icon lookup used by the instance page so the
/// catalogue can disable "install" for content that already exists on disk.
async fn local_installed_projects(
    api: &ModrinthApi,
    instance: &Instance,
    project_type: &str,
) -> anyhow::Result<HashMap<String, LocalInstalledProject>> {
    let kind = match project_type {
        crate::modrinth::models::PROJECT_MOD => "mod",
        crate::modrinth::models::PROJECT_RESOURCEPACK => "resourcepack",
        crate::modrinth::models::PROJECT_SHADER => "shader",
        _ => return Ok(HashMap::new()),
    };
    let Ok(directory) = component_directory(kind) else {
        return Ok(HashMap::new());
    };
    let game_dir = instance.game_dir();
    let content_dir = game_dir.join(directory);
    if !content_dir.is_dir() {
        return Ok(HashMap::new());
    }
    let listed = match server_files::list(&game_dir, directory) {
        Ok(listed) => listed,
        Err(error) => {
            log::warn!(
                "Modrinth: не удалось прочитать локальные компоненты {}: {error:#}",
                content_dir.display()
            );
            return Ok(HashMap::new());
        }
    };
    let manifest = InstalledManifest::load(instance)?;
    let managed: HashSet<String> = manifest
        .entries
        .values()
        .filter(|entry| entry.project_type == project_type)
        .flat_map(|entry| {
            if entry.files.is_empty() {
                vec![entry.relative_path.clone()]
            } else {
                entry.files.iter().map(|file| file.path.clone()).collect()
            }
        })
        .filter(|path| !path.is_empty())
        .collect();

    let mut cache = LocalFileCache::load(instance).unwrap_or_else(|error| {
        log::warn!("Не удалось прочитать кэш локальных файлов: {error:#}");
        LocalFileCache::default()
    });
    let mut cache_changed = false;
    let mut result = HashMap::new();
    let mut pending = Vec::new();
    let mut known_hashes: Vec<(String, String, u64, i64)> = Vec::new();

    for file in listed {
        if file.is_dir || file.is_symlink || managed.contains(&file.path) {
            continue;
        }
        if let Some(cached) = cache.entry(&file.path, file.size, file.modified_ms) {
            if let Some((project_id, local)) = LocalInstalledProject::from_cache(&file.path, cached)
            {
                let needs_version = local.version_id.is_none();
                merge_local_match(&mut result, project_id, local);
                if needs_version {
                    if let Some(sha1) = cached.sha1.clone() {
                        known_hashes.push((file.path.clone(), sha1, file.size, file.modified_ms));
                    }
                }
            }
            continue;
        }
        let Ok(target) = server_files::resolve(&game_dir, &file.path) else {
            continue;
        };
        pending.push((file.path, file.size, file.modified_ms, target));
    }

    let mut hashed = Vec::new();
    let mut stream = futures_util::stream::iter(pending.into_iter().map(
        |(path, size, modified_ms, target)| async move {
            let sha1 = tokio::task::spawn_blocking(move || util::hash_file_sha1(&target))
                .await
                .map_err(|error| anyhow::anyhow!("Задача хеширования: {error}"))??;
            Ok::<_, anyhow::Error>((path, size, modified_ms, sha1))
        },
    ))
    .buffer_unordered(4);
    while let Some(item) = stream.next().await {
        match item {
            Ok(value) => hashed.push(value),
            Err(error) => log::warn!("Не удалось вычислить SHA-1: {error:#}"),
        }
    }

    let mut unique_hashes = Vec::new();
    let mut seen_hashes = HashSet::new();
    for (_, _, _, sha1) in &hashed {
        if seen_hashes.insert(sha1.clone()) {
            unique_hashes.push(sha1.clone());
        }
    }
    for (_, sha1, _, _) in &known_hashes {
        if seen_hashes.insert(sha1.clone()) {
            unique_hashes.push(sha1.clone());
        }
    }
    let versions = if unique_hashes.is_empty() {
        Default::default()
    } else {
        match api.versions_by_hashes(&unique_hashes).await {
            Ok(versions) => versions,
            Err(error) => {
                log::warn!("Modrinth: не удалось сопоставить локальные файлы: {error:#}");
                Default::default()
            }
        }
    };

    for (path, size, modified_ms, sha1) in hashed {
        let version = versions.get(&sha1);
        let mut entry = LocalFileCacheEntry {
            size,
            modified_ms,
            sha1: Some(sha1),
            ..Default::default()
        };
        if let Some(version) = version {
            fill_cache_entry_version(&mut entry, &path, version);
        }
        cache.entries.insert(path.clone(), entry);
        cache_changed = true;
        if let Some(version) = version {
            merge_local_match(
                &mut result,
                version.project_id.clone(),
                LocalInstalledProject::from_version(&path, version),
            );
        }
    }

    for (path, sha1, _size, _modified_ms) in known_hashes {
        let Some(version) = versions.get(&sha1) else {
            continue;
        };
        if let Some(entry) = cache.entries.get_mut(&path) {
            fill_cache_entry_version(entry, &path, version);
            cache_changed = true;
        }
        merge_local_match(
            &mut result,
            version.project_id.clone(),
            LocalInstalledProject::from_version(&path, version),
        );
    }

    let before_prune = cache.entries.len();
    cache.prune(&game_dir);
    if cache.entries.len() != before_prune {
        cache_changed = true;
    }
    if cache_changed {
        if let Err(error) = cache.save(instance) {
            log::warn!("Не удалось сохранить кэш локальных файлов: {error:#}");
        }
    }
    Ok(result)
}

async fn best_compatible_hit(
    api: &ModrinthApi,
    hit: &crate::modrinth::models::SearchHit,
    instance: &Instance,
    filters: &SearchFilters,
) -> anyhow::Result<Option<crate::modrinth::models::Version>> {
    let project = crate::modrinth::models::Project {
        id: hit.project_id.clone(),
        project_type: hit.project_type.clone(),
        client_side: hit.client_side.clone(),
        server_side: hit.server_side.clone(),
        ..Default::default()
    };
    let loaders = filter::version_request_loaders(&project.project_type, instance.config.loader);
    let versions = api
        .project_versions(
            &project.id,
            &loaders,
            std::slice::from_ref(&instance.config.mc_version),
            false,
        )
        .await?;
    Ok(filter::pick_latest_version(
        &versions,
        &project,
        instance,
        &filters.environment,
        &filters.version_types,
    )
    .cloned())
}

fn open_external(url: &str) -> Result<(), String> {
    if !url.starts_with("https://")
        || url
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
    {
        return Err("Некорректная внешняя ссылка".to_string());
    }
    #[cfg(windows)]
    {
        Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", url])
            .spawn()
            .map_err(|error| format!("Не удалось открыть ссылку: {error}"))?;
    }
    #[cfg(not(windows))]
    {
        Command::new("xdg-open")
            .arg(url)
            .spawn()
            .map_err(|error| format!("Не удалось открыть ссылку: {error}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loader_build(version: &str) -> LoaderInfo {
        LoaderInfo {
            version: version.to_string(),
            build: version.to_string(),
            label: version.to_string(),
            channel: "Stable".to_string(),
            recommended: true,
            latest: true,
        }
    }

    #[test]
    fn availability_marks_empty_build_lists_unavailable() {
        let payload = availability_payload(&Ok(LoaderCacheEntry {
            builds: Vec::new(),
            default_version: None,
        }));
        assert_eq!(payload["status"], "unavailable");
        assert!(payload["error"].is_null());
    }

    #[test]
    fn availability_marks_published_builds_available() {
        let payload = availability_payload(&Ok(LoaderCacheEntry {
            builds: vec![loader_build("0.16.0")],
            default_version: Some("0.16.0".to_string()),
        }));
        assert_eq!(payload["status"], "available");
        assert_eq!(payload["default_version"], "0.16.0");
        assert_eq!(payload["builds"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn availability_keeps_failed_checks_visible() {
        let payload = availability_payload(&Err("timeout".to_string()));
        assert_eq!(payload["status"], "error");
        assert_eq!(payload["error"], "timeout");
        assert_eq!(payload["builds"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn embedded_assets_are_served_with_module_safe_content_types() {
        let index = ui_asset("/index.html");
        assert_eq!(index.status(), 200);
        assert!(index
            .headers()
            .get("Content-Type")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("text/html"));
        assert!(!index.body().is_empty());

        let background = ui_asset("/neon_background.js");
        assert_eq!(background.status(), 200);
        assert_eq!(
            background.headers().get("Content-Type").unwrap(),
            "text/javascript; charset=utf-8"
        );
        assert!(!background.body().is_empty());

        let three = ui_asset("/vendor/three.module.js");
        assert_eq!(three.status(), 200);
        assert_eq!(
            three.headers().get("Content-Type").unwrap(),
            "text/javascript; charset=utf-8"
        );
        assert!(!three.body().is_empty());

        assert_eq!(ui_asset("/missing.js").status(), 404);
    }

    #[test]
    fn classic_background_asset_serves_the_newest_upload_and_ranges() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("media-100.png"), b"old").unwrap();
        std::fs::write(dir.path().join("media-200.png"), b"new").unwrap();

        let full = classic_background_asset(dir.path(), None);
        assert_eq!(full.status(), 200);
        assert_eq!(full.headers().get("Content-Type").unwrap(), "image/png");
        assert_eq!(full.headers().get("Accept-Ranges").unwrap(), "bytes");
        assert_eq!(full.body().as_ref(), b"new");

        let ranged = classic_background_asset(dir.path(), Some("bytes=1-2"));
        assert_eq!(ranged.status(), 206);
        assert_eq!(
            ranged.headers().get("Content-Range").unwrap(),
            "bytes 1-2/3"
        );
        assert_eq!(ranged.body().as_ref(), b"ew");

        let missing = dir.path().join("missing");
        assert_eq!(classic_background_asset(&missing, None).status(), 404);
    }

    #[test]
    fn classic_background_ranges_are_bounded() {
        assert_eq!(classic_background_range(None, 100), None);
        assert_eq!(
            classic_background_range(Some("bytes=0-9"), 100),
            Some((0, 9))
        );
        assert_eq!(
            classic_background_range(Some("bytes=90-"), 100),
            Some((90, 99))
        );
        assert_eq!(
            classic_background_range(Some("bytes=-10"), 100),
            Some((90, 99))
        );
        assert_eq!(
            classic_background_range(Some("bytes=95-400"), 100),
            Some((95, 99))
        );
        assert_eq!(classic_background_range(Some("bytes=100-"), 100), None);
        assert_eq!(classic_background_range(Some("bytes=0-"), 0), None);
        assert_eq!(classic_background_range(Some("items=0-1"), 100), None);
    }

    #[test]
    fn classic_background_formats_prefer_mime_and_validate_extensions() {
        assert_eq!(
            classic_background_format("video/mp4", "clip.bin"),
            Some(("video", "mp4"))
        );
        assert_eq!(
            classic_background_format("", "photo.PNG"),
            Some(("image", "png"))
        );
        assert_eq!(
            classic_background_format("application/octet-stream", "loop.webm"),
            Some(("video", "webm"))
        );
        assert_eq!(classic_background_format("text/plain", "notes.txt"), None);

        assert_eq!(
            classic_background_file_rank("media-1700000000000.mp4"),
            Some(1700000000000)
        );
        assert_eq!(classic_background_file_rank("media.png"), Some(0));
        assert_eq!(classic_background_file_rank("photo.png"), None);
        assert_eq!(classic_background_file_rank("media-not-a-time.mp4"), None);

        // wry rewrites the page origin, so subresource URLs must stay relative.
        assert_eq!(classic_background_url(42), "/classic-background?v=42");
    }
}
