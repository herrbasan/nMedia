//! nmedia-server — Rust port of the nMedia Node service.
//!
//! Compatibility is a contract: existing consumers keep the `{success, data}`
//! envelope, the endpoint paths and the option keys. Everything behind them is
//! ours — one binary, one processor registry (no nImage/nVideo split), jobs
//! persisted per file, bounded admission, and cancellation that actually kills
//! the child.
//!
//! Configuration is `config.json` (the Node service's format, read from
//! `NMEDIA_CONFIG` or `./config.json`) with environment variables as overrides,
//! so a drop-in swap needs no file change and a process manager can drive it
//! entirely by environment.
//!
//! Transport is the shared [`nhttp`] core and logging is the shared [`nlogger`]
//! crate — the same two every other service in the stack uses, so limits,
//! shutdown, metrics and log files behave identically across the ecosystem.
//!
//! Engines, not reimplementations (concept §8.1): the `image` crate for images,
//! ffmpeg for audio/video and HEIC, Chromium for SVG that must match a browser.

mod assets;
mod capabilities;
mod chromium;
mod engines;
mod ffmpeg;
mod health;
mod image_processor;
mod jobs;
mod legacy;
mod logging;
mod process;
mod retention;
mod util;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use nhttp::{Request, Response, Router, Server, ServerConfig, StatusCode, StreamRequest};
use serde::Deserialize;

use assets::AssetCache;
use engines::Engines;
use jobs::JobStore;
use util::PathList;

pub struct AppState {
    pub started: Instant,
    pub config: Config,
    pub assets: AssetCache,
    pub jobs: Arc<JobStore>,
    pub engines: Engines,
}

/// The state every handler clones into its own task.
pub type Shared = Arc<AppState>;

#[derive(Debug, Clone)]
pub struct Config {
    pub bind: SocketAddr,
    pub max_file_size_bytes: u64,
    pub cache_dir: PathBuf,
    pub assets_dir: PathBuf,
    pub uploads_dir: PathBuf,
    pub jobs_dir: PathBuf,
    pub workers: usize,
    pub allowed_input: PathList,
    pub allowed_output: PathList,
    /// How long a cached asset, upload or job record survives. The Node service
    /// implied this ("persist ~1 h"); writing it down is what stops the disk
    /// filling.
    pub ttl_seconds: u64,
    /// Hard ceiling for the asset cache; oldest entries go first.
    pub cache_max_bytes: u64,
    /// Where the values came from, reported by `/health`.
    pub source: String,
    /// Logging, per the ecosystem convention (infra_nlogger.md).
    pub log_level: logging::Level,
    pub logs_dir: PathBuf,
    pub log_retention_days: u64,
    /// Config keys we did not understand — reported at startup, never ignored silently.
    pub warnings: Vec<String>,
}

// ─── config file (Node-compatible) ───────────────────────────────────────

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct FileConfig {
    server: ServerSection,
    media: MediaSection,
    cache: CacheSection,
    workers: WorkersSection,
    logging: LoggingSection,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct ServerSection {
    port: Option<u16>,
    host: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct MediaSection {
    max_file_size_mb: Option<u64>,
    /// Present in the Node config; hardware selection is per-request here.
    gpu: Option<serde_json::Value>,
    /// Reported at startup rather than dropped in silence.
    #[serde(flatten)]
    extra: serde_json::Map<String, serde_json::Value>,
    allowed_input_paths: Option<Vec<String>>,
    allowed_output_paths: Option<Vec<String>>,
    /// Our extension: the ffmpeg and Chromium binaries to drive. The Node
    /// service embedded ffmpeg; this one is told where it lives.
    ffmpeg_path: Option<String>,
    chrome_path: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct CacheSection {
    dir: Option<String>,
    ttl: Option<u64>,
    max_size: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct WorkersSection {
    max_concurrent_tasks: Option<usize>,
    #[serde(flatten)]
    extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct LoggingSection {
    level: Option<String>,
    logs_dir: Option<String>,
    retention_days: Option<u64>,
    /// Accepted and ignored on purpose: the service derives its own prefix, but
    /// the Node config sets one and a parse error would be a worse surprise.
    session_prefix: Option<String>,
    /// Anything else is reported at startup rather than dropped in silence.
    #[serde(flatten)]
    extra: serde_json::Map<String, serde_json::Value>,
}

const KNOWN_KEYS: [&str; 5] = ["server", "media", "cache", "workers", "logging"];

impl Config {
    pub fn load() -> anyhow::Result<Self> {
        let path = std::env::var("NMEDIA_CONFIG")
            .ok()
            .filter(|p| !p.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("config.json"));

        let file = if path.is_file() {
            let text = std::fs::read_to_string(&path)
                .map_err(|e| anyhow::anyhow!("cannot read {}: {e}", path.display()))?;
            // Parse to a Value first so unknown top-level keys can be named. A
            // misspelled `logging` must not be a no-op.
            let value: serde_json::Value = serde_json::from_str(&text)
                .map_err(|e| anyhow::anyhow!("invalid config {}: {e}", path.display()))?;
            let mut warnings = Vec::new();
            if let Some(object) = value.as_object() {
                for key in object.keys() {
                    if !KNOWN_KEYS.contains(&key.as_str()) {
                        warnings.push(format!(
                            "config key '{key}' is not understood by nmedia-server — ignored"
                        ));
                    }
                }
            }
            let parsed: FileConfig = serde_json::from_value(value)
                .map_err(|e| anyhow::anyhow!("invalid config {}: {e}", path.display()))?;
            // Nested keys the section structs did not recognise are reported too:
            // a silent drop inside `logging` is the same bug as a silent drop at
            // the top level.
            for (section, extras) in [
                ("logging", &parsed.logging.extra),
                ("media", &parsed.media.extra),
                ("workers", &parsed.workers.extra),
            ] {
                for key in extras.keys() {
                    warnings.push(format!(
                        "config key '{section}.{key}' is not understood by nmedia-server — ignored"
                    ));
                }
            }
            Some((parsed, warnings))
        } else {
            None
        };
        let base = path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let parsed = file.as_ref().map(|(config, _)| config);
        let mut warnings = file
            .as_ref()
            .map(|(_, warnings)| warnings.clone())
            .unwrap_or_default();

        let port = env_num("NMEDIA_PORT", parsed.and_then(|c| c.server.port).unwrap_or(3500))?;
        let host = std::env::var("NMEDIA_HOST")
            .ok()
            .or_else(|| parsed.and_then(|c| c.server.host.clone()))
            .unwrap_or_else(|| "0.0.0.0".into());
        let bind: SocketAddr = format!("{host}:{port}")
            .parse()
            .map_err(|e| anyhow::anyhow!("cannot parse {host}:{port}: {e}"))?;

        let max_mb = env_num(
            "NMEDIA_MAX_FILE_MB",
            parsed.and_then(|c| c.media.max_file_size_mb).unwrap_or(2048),
        )?;
        let workers = env_num(
            "NMEDIA_WORKERS",
            parsed
                .and_then(|c| c.workers.max_concurrent_tasks)
                .unwrap_or(4),
        )?;
        if workers == 0 {
            anyhow::bail!("maxConcurrentTasks must be at least 1");
        }

        let cache_dir = std::env::var("NMEDIA_CACHE_DIR")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
            .or_else(|| parsed.and_then(|c| c.cache.dir.clone()).map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from("./cache"));
        let cache_dir = if cache_dir.is_absolute() {
            cache_dir
        } else {
            base.join(cache_dir)
        };

        let ttl_seconds = env_num(
            "NMEDIA_CACHE_TTL",
            parsed.and_then(|c| c.cache.ttl).unwrap_or(3600),
        )?;
        let cache_max_bytes = env_num(
            "NMEDIA_CACHE_MAX_BYTES",
            parsed
                .and_then(|c| c.cache.max_size)
                .unwrap_or(10 * 1024 * 1024 * 1024),
        )?;

        // Engine paths: env wins over config.json. Setting them in the process
        // environment is how `ffmpeg::ffmpeg_path` and `chromium` resolve.
        if let Some(ffmpeg) = parsed.and_then(|c| c.media.ffmpeg_path.clone()) {
            if std::env::var_os("NMEDIA_FFMPEG").is_none() {
                std::env::set_var("NMEDIA_FFMPEG", absolute(&base, &ffmpeg));
            }
            if std::env::var_os("NMEDIA_FFPROBE").is_none() {
                let probe = Path::new(&ffmpeg).with_file_name(format!(
                    "ffprobe{}",
                    std::env::consts::EXE_SUFFIX
                ));
                std::env::set_var(
                    "NMEDIA_FFPROBE",
                    absolute(&base, &probe.to_string_lossy()),
                );
            }
        }
        if let Some(chrome) = parsed.and_then(|c| c.media.chrome_path.clone()) {
            if std::env::var_os("NMEDIA_CHROME").is_none() {
                std::env::set_var("NMEDIA_CHROME", absolute(&base, &chrome));
            }
        }

        let allowed_input = PathList::from_config_or_env(
            "NMEDIA_ALLOWED_INPUT",
            parsed.and_then(|c| c.media.allowed_input_paths.clone()),
        );
        let allowed_output = PathList::from_config_or_env(
            "NMEDIA_ALLOWED_OUTPUT",
            parsed.and_then(|c| c.media.allowed_output_paths.clone()),
        );

        Ok(Self {
            bind,
            max_file_size_bytes: max_mb * 1024 * 1024,
            assets_dir: cache_dir.join("assets"),
            uploads_dir: cache_dir.join("uploads"),
            jobs_dir: cache_dir.join("jobs"),
            cache_dir,
            workers,
            allowed_input,
            allowed_output,
            ttl_seconds,
            cache_max_bytes,
            log_level: parse_level(
                std::env::var("LOG_LEVEL")
                    .ok()
                    .or_else(|| parsed.and_then(|c| c.logging.level.clone()))
                    .as_deref(),
                &mut warnings,
            ),
            logs_dir: {
                let dir = parsed
                    .and_then(|c| c.logging.logs_dir.clone())
                    .unwrap_or_else(|| String::from("./logs"));
                PathBuf::from(absolute(&base, &dir))
            },
            log_retention_days: env_num(
                "LOG_RETENTION_DAYS",
                parsed
                    .and_then(|c| c.logging.retention_days)
                    .unwrap_or(1),
            )?,
            warnings,
            source: if file.is_some() {
                path.display().to_string()
            } else {
                "environment only (no config.json found)".to_string()
            },
        })
    }
}

fn parse_level(value: Option<&str>, warnings: &mut Vec<String>) -> logging::Level {
    match value.map(|v| v.trim().to_ascii_lowercase()) {
        None => logging::Level::Info,
        Some(level) => match level.as_str() {
            "debug" | "trace" => logging::Level::Debug,
            "info" => logging::Level::Info,
            "warn" | "warning" => logging::Level::Warn,
            "error" => logging::Level::Error,
            other => {
                warnings.push(format!(
                    "log level '{other}' is not one of debug|info|warn|error — using info"
                ));
                logging::Level::Info
            }
        },
    }
}

fn absolute(base: &Path, value: &str) -> String {
    let path = PathBuf::from(value);
    if path.is_absolute() {
        path.to_string_lossy().to_string()
    } else {
        base.join(path).to_string_lossy().to_string()
    }
}

/// Buffered-body ceiling derived from the media file cap: base64 costs 4 bytes
/// per 3 raw, plus the JSON around it. 1 MiB of slack covers option payloads
/// without letting the ceiling drift away from the number it is derived from.
pub fn body_limit_bytes(max_file_size_bytes: u64) -> usize {
    let encoded = max_file_size_bytes.saturating_mul(4) / 3 + 4;
    encoded.saturating_add(1024 * 1024).min(usize::MAX as u64) as usize
}

fn env_num<T>(key: &str, fallback: T) -> anyhow::Result<T>
where
    T: std::str::FromStr + Copy,
{
    match std::env::var(key) {
        Ok(value) if !value.trim().is_empty() => value
            .trim()
            .parse()
            .map_err(|_| anyhow::anyhow!("{key} must be a number, got '{value}'")),
        _ => Ok(fallback),
    }
}

// ─── the wire ────────────────────────────────────────────────────────────

/// `{ "success": true, "data": … }` — the Node service's envelope.
pub fn ok<T: serde::Serialize>(data: T) -> Response {
    json(
        StatusCode::OK,
        serde_json::json!({ "success": true, "data": data }),
    )
}

pub fn json(status: StatusCode, value: serde_json::Value) -> Response {
    let body = serde_json::to_vec(&value).expect("a serde_json::Value always serialises");
    Response::json_raw(status, body)
}

/// `{ "success": false, "error": … }` — every failure the service owns.
pub fn fail(status: StatusCode, message: impl Into<String>) -> Response {
    json(
        status,
        serde_json::json!({ "success": false, "error": message.into() }),
    )
}

// A `Response` is large because it owns a body and headers; a malformed body's
// error *is* the reply, so boxing it would allocate to satisfy a lint.
#[allow(clippy::result_large_err)]
pub fn json_body<T: serde::de::DeserializeOwned>(request: &Request) -> Result<T, Response> {
    serde_json::from_slice(&request.body)
        .map_err(|e| fail(StatusCode::BAD_REQUEST, format!("invalid JSON body: {e}")))
}

/// A `:param` of a route that was matched — its presence is guaranteed by the
/// pattern, so a miss is a routing bug, not client input.
pub fn param<'a>(request: &'a Request, name: &str) -> &'a str {
    request
        .param(name)
        .unwrap_or_else(|| panic!("route pattern guarantees a ':{name}' segment"))
}

fn build_router() -> Router<Shared> {
    Router::new()
        .get("/health", |state: Shared, _: Request| async move {
            health::health(state).await
        })
        .get(
            "/v1/capabilities",
            |state: Shared, request: Request| async move {
                capabilities::capabilities(state, &request).await
            },
        )
        // Uploads stream and enforce the cap chunk by chunk, so the buffered-body
        // limit does not apply to them; every JSON route does honour it.
        .post_stream(
            "/v1/upload",
            |state: Shared, request: StreamRequest| async move {
                process::upload(state, request).await
            },
        )
        .post("/v1/process", |state: Shared, request: Request| async move {
            process::process(state, &request).await
        })
        .post(
            "/v1/process/image",
            |state: Shared, request: Request| async move { legacy::image(state, &request).await },
        )
        .post(
            "/v1/process/image/crop",
            |state: Shared, request: Request| async move {
                legacy::image_crop(state, &request).await
            },
        )
        .post(
            "/v1/process/audio",
            |state: Shared, request: Request| async move { legacy::audio(state, &request).await },
        )
        .post(
            "/v1/process/video",
            |state: Shared, request: Request| async move { legacy::video(state, &request).await },
        )
        .post(
            "/v1/audio/probe",
            |state: Shared, request: Request| async move {
                legacy::audio_probe(state, &request).await
            },
        )
        .post(
            "/v1/video/probe",
            |state: Shared, request: Request| async move {
                legacy::video_probe(state, &request).await
            },
        )
        .get("/v1/jobs", |state: Shared, _: Request| async move {
            jobs::list_jobs(state).await
        })
        .get("/v1/jobs/active", |state: Shared, _: Request| async move {
            jobs::list_active(state).await
        })
        .get("/v1/jobs/:id", |state: Shared, request: Request| async move {
            jobs::get_job(state, &request).await
        })
        .delete("/v1/jobs/:id", |state: Shared, request: Request| async move {
            jobs::cancel_job(state, &request).await
        })
        .get(
            "/v1/jobs/:id/progress",
            |state: Shared, request: Request| async move {
                jobs::progress(state, &request).await
            },
        )
        .post("/v1/tasks", |state: Shared, request: Request| async move {
            legacy::create_task(state, &request).await
        })
        .get("/v1/tasks", |state: Shared, _: Request| async move {
            legacy::list_tasks(state).await
        })
        .get("/v1/tasks/stats", |state: Shared, _: Request| async move {
            legacy::task_stats(state).await
        })
        .get("/v1/tasks/:id", |state: Shared, request: Request| async move {
            legacy::get_task(state, &request).await
        })
        .delete("/v1/tasks/:id", |state: Shared, request: Request| async move {
            legacy::cancel_task(state, &request).await
        })
        .get(
            "/v1/tasks/:id/result",
            |state: Shared, request: Request| async move {
                legacy::task_result(state, &request).await
            },
        )
        .get("/v1/assets", |state: Shared, _: Request| async move {
            assets::list(state).await
        })
        .delete("/v1/assets", |state: Shared, _: Request| async move {
            assets::clear_all(state).await
        })
        .get(
            "/v1/assets/:id",
            |state: Shared, request: Request| async move { assets::download(state, &request).await },
        )
        .delete(
            "/v1/assets/:id",
            |state: Shared, request: Request| async move { assets::delete_one(state, &request).await },
        )
        .get(
            "/v1/assets/:id/metadata",
            |state: Shared, request: Request| async move { assets::metadata(state, &request).await },
        )
        .get(
            "/v1/thumbnail/*path",
            |state: Shared, request: Request| async move {
                legacy::thumbnail(state, &request).await
            },
        )
        .get("/v1/info/*path", |state: Shared, request: Request| async move {
            legacy::info(state, &request).await
        })
        .get("/v1/ws", |_state: Shared, _: Request| async move {
            legacy::websocket_unsupported().await
        })
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let config = Config::load()?;
    // Logging first: config warnings go through it, and the convention wants a
    // session id on every line from the first one.
    logging::init(
        "ms",
        &config.logs_dir,
        config.log_level,
        config.log_retention_days,
    )?;
    for warning in &config.warnings {
        logging::warn("nmedia", warning);
    }
    logging::info_meta(
        "nmedia",
        "configuration loaded",
        logging::Meta::new()
            .field("config", config.source.clone())
            .field("ttl", config.ttl_seconds)
            .field("workers", config.workers),
    );
    let assets = AssetCache::open(&config.assets_dir.to_string_lossy())?;
    let jobs = JobStore::open(config.jobs_dir.clone(), config.workers)?;
    std::fs::create_dir_all(&config.uploads_dir)?;

    // Engines are probed once: a capability is a fact about the binary we will
    // run, not a claim in a config file.
    let engine_report = Engines::probe();
    match &engine_report.ffmpeg {
        Some(path) => logging::info_meta(
            "engines",
            "engine ready",
            logging::Meta::new()
                .field("ffmpeg", path.display().to_string())
                .field(
                    "version",
                    engine_report.ffmpeg_version.clone().unwrap_or_default(),
                )
                .field("hwaccels", engine_report.hwaccels.len())
                .field("hardwareEncoders", engine_report.hardware_encoders().len()),
        ),
        None => logging::warn("engines", "no ffmpeg found — audio, video and HEIC will refuse"),
    }
    match &engine_report.chrome {
        Some(path) => logging::info_meta(
            "engines",
            "browser engine ready",
            logging::Meta::new()
                .field("chrome", path.display().to_string())
                .field(
                    "source",
                    engine_report.chrome_source.unwrap_or("unknown").to_string(),
                )
                .field(
                    "version",
                    engine_report.chrome_version.clone().unwrap_or_default(),
                ),
        ),
        None => logging::warn(
            "engines",
            "no browser engine — SVG falls back to resvg (approximate); \
             run scripts/fetch-browser.ps1 to ship one",
        ),
    }

    let bind = config.bind;
    let capacity = jobs.capacity();
    // JSON media bodies carry the media as base64 — 4/3 of the raw bytes — so a
    // body limit derived from the file cap keeps legacy base64 processing working
    // without making the router unbounded. A framework default of 2 MB rejected
    // any real image; that is the limit this replaces.
    let body_limit = body_limit_bytes(config.max_file_size_bytes);
    logging::info_meta(
        "nmedia",
        "buffered request bodies accepted",
        logging::Meta::new()
            .field("bodyLimit", body_limit)
            .field("maxFileSize", config.max_file_size_bytes),
    );
    let state = Arc::new(AppState {
        started: Instant::now(),
        config,
        assets,
        jobs,
        engines: engine_report,
    });

    // Retention loop: assets, uploads and job records all age out. Without this
    // the cache grows until the disk says no.
    retention::spawn(state.clone());

    let server_config = ServerConfig {
        bind: bind.ip().to_string(),
        port: bind.port(),
        max_body_bytes: body_limit,
        // A base64 body of the full file cap can take a while to arrive; the
        // idle window is what reaps a stalled keep-alive socket.
        read_timeout: Duration::from_secs(300),
        idle_timeout: Duration::from_secs(120),
        // One write may block for a large asset stream to a slow client.
        write_timeout: Duration::from_secs(300),
        shutdown_drain_timeout: Duration::from_secs(10),
        logger: Some(logging::logger().clone()),
        // `/health` is ours: consumers parse `status`, `processors` and
        // `backends`, which the transport's generic answer does not carry.
        built_in_health: false,
        built_in_metrics: true,
        ..ServerConfig::default()
    };
    let server = Server::bind(server_config, build_router(), state.clone())
        .map_err(|e| anyhow::anyhow!("cannot bind {bind}: {e}"))?;
    logging::info_meta(
        "nmedia",
        "nmedia-server listening",
        logging::Meta::new()
            .field("bind", bind.to_string())
            .field("workers", capacity),
    );
    server
        .serve_until(async {
            let _ = tokio::signal::ctrl_c().await;
            let killed = ffmpeg::kill_all_children();
            if killed > 0 {
                logging::info_meta(
                    "ffmpeg",
                    "stopped running media children",
                    logging::Meta::new().field("killed", killed),
                );
            }
        })
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(())
}
