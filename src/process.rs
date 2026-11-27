//! `POST /v1/upload` and `POST /v1/process`, plus the job executor they feed.
//!
//! Uploads stream from the request body to disk with our own byte cap — a
//! buffered `Bytes` extractor would hold a 2 GB limit in RAM. Processing is
//! admitted against a bounded worker pool (429 when full), runs off the request
//! thread, and reports through the job store.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use nhttp::{Request, Response, StatusCode, StreamRequest};
use serde::Deserialize;
use serde_json::Value;
use tokio::io::AsyncWriteExt;

use crate::assets::{self, AssetMeta};
use crate::ffmpeg::{self, AudioOptions, VideoOptions};
use crate::image_processor::{self, ImageOptions};
use crate::util;
use crate::{AppState, Shared};
use crate::logging;

const VALID_PROCESSORS: [&str; 3] = ["image", "audio", "video"];
const VALID_VIDEO_MODES: [&str; 3] = ["extract_audio", "extract_keyframes", "transcode"];

/// Maximum silence between consecutive chunks on a streaming upload.
/// `post_stream` bypasses nhttp's `read_timeout` and `TimedIo` suppresses
/// `idle_timeout` while a handler is in flight, so the upload loop owns this
/// deadline directly to stop a stalled client from pinning a permit forever.
const UPLOAD_CHUNK_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Deserialize)]
pub struct ProcessRequest {
    // The upload response hands back `fileId`, so the documented flow says
    // camelCase while the option keys are snake_case. Both spellings are accepted
    // rather than making a caller guess which half of the contract is which.
    #[serde(default, alias = "inputPath")]
    pub input_path: Option<String>,
    #[serde(default, alias = "fileId")]
    pub file_id: Option<String>,
    pub processor: String,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub options: Option<Value>,
    #[serde(default, alias = "outputPath")]
    pub output_path: Option<String>,
}

fn bad(message: impl Into<String>) -> Response {
    crate::fail(StatusCode::BAD_REQUEST, message)
}

// ─── upload ──────────────────────────────────────────────────────────────

pub async fn upload(state: Shared, request: StreamRequest) -> Response {
    upload_with_chunk_timeout(state, request, UPLOAD_CHUNK_TIMEOUT).await
}

async fn upload_with_chunk_timeout(
    state: Shared,
    mut request: StreamRequest,
    chunk_timeout: Duration,
) -> Response {
    let filename = request
        .header("x-original-filename")
        .map(|v| {
            Path::new(v)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "upload.bin".into())
        })
        .unwrap_or_else(|| "upload.bin".into());

    // A declared length is refused before a byte is written; an undeclared
    // (chunked) body is enforced chunk by chunk below.
    let declared = request
        .header("content-length")
        .and_then(|v| v.parse::<u64>().ok());
    if let Some(length) = declared {
        if length > state.config.max_file_size_bytes {
            return crate::fail(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!(
                    "upload is {length} bytes, over the {} byte limit",
                    state.config.max_file_size_bytes
                ),
            );
        }
    }

    let id = util::id();
    let dir = state.config.uploads_dir.join(&id);
    if let Err(e) = std::fs::create_dir_all(&dir) {
        return internal(&format!("cannot create upload directory: {e}"));
    }
    let path = dir.join(&filename);
    let mut file = match tokio::fs::File::create(&path).await {
        Ok(f) => f,
        Err(e) => return internal(&format!("cannot create {}: {e}", path.display())),
    };

    let mut written: u64 = 0;
    loop {
        // `next_chunk` yields DATA frames only and `Ok(None)` is the clean end of
        // the body; both the byte cap and the stall deadline are ours because
        // `post_stream` bypasses nhttp's buffered-body limits.
        let chunk = match tokio::time::timeout(chunk_timeout, request.body.next_chunk()).await {
            Ok(Ok(Some(chunk))) => chunk,
            Ok(Ok(None)) => break,
            Ok(Err(e)) => {
                drop(file);
                discard_upload(&dir);
                return bad(format!("upload stream failed: {e}"));
            }
            Err(_) => {
                drop(file);
                discard_upload(&dir);
                return crate::fail(
                    StatusCode::REQUEST_TIMEOUT,
                    format!("upload stalled: no data received within {chunk_timeout:?}"),
                );
            }
        };
        written += chunk.len() as u64;
        if written > state.config.max_file_size_bytes {
            drop(file);
            discard_upload(&dir);
            return crate::fail(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!(
                    "upload exceeded the {} byte limit",
                    state.config.max_file_size_bytes
                ),
            );
        }
        if let Err(e) = file.write_all(&chunk).await {
            drop(file);
            discard_upload(&dir);
            return internal(&format!("cannot write upload: {e}"));
        }
    }
    if let Err(e) = file.flush().await {
        drop(file);
        discard_upload(&dir);
        return internal(&format!("cannot flush upload: {e}"));
    }
    drop(file);

    crate::ok(serde_json::json!({
        "fileId": id,
        "filename": filename,
        "path": path.to_string_lossy(),
        "size": written,
        "contentType": util::mime_for_ext(&util::ext_of(&path)),
    }))
}

// ─── process ─────────────────────────────────────────────────────────────

pub async fn process(state: Shared, request: &Request) -> Response {
    let body: ProcessRequest = match crate::json_body(request) {
        Ok(body) => body,
        Err(response) => return response,
    };
    match start(state, body).await {
        Ok((job_id, processor)) => crate::ok(serde_json::json!({
            "jobId": job_id,
            "status": "queued",
            "processor": processor,
            "progress": 0,
            "progressUrl": format!("/v1/jobs/{job_id}/progress"),
        })),
        Err(response) => response,
    }
}

/// Validate and admit a job. `Ok` carries the identity the caller's envelope
/// needs; `Err` is the finished rejection. Both the modern route and the legacy
/// task adapter go through here, so there is exactly one admission path.
// `Response` is large because it owns a body and headers; the error path *is* the
// reply, so boxing it would allocate to satisfy a lint.
#[allow(clippy::result_large_err)]
pub async fn start(
    state: Shared,
    request: ProcessRequest,
) -> Result<(String, String), Response> {
    let (input, options, output_path) = validate(&state, &request)?;
    admit(state, request, input, options, output_path).await
}

#[allow(clippy::result_large_err)]
fn validate(
    state: &AppState,
    request: &ProcessRequest,
) -> Result<(InputRef, Value, Option<PathBuf>), Response> {
    if !VALID_PROCESSORS.contains(&request.processor.as_str()) {
        return Err(bad(format!(
            "invalid processor '{}' — one of: {}",
            request.processor,
            VALID_PROCESSORS.join(", ")
        )));
    }
    match (&request.input_path, &request.file_id) {
        (Some(_), Some(_)) => return Err(bad("provide either input_path or fileId, not both")),
        (None, None) => return Err(bad("either input_path or fileId is required")),
        _ => {}
    }
    if request.mode.is_some() && request.processor != "video" {
        return Err(bad("mode is only valid for the video processor"));
    }
    if let Some(mode) = &request.mode {
        if !VALID_VIDEO_MODES.contains(&mode.as_str()) {
            return Err(bad(format!(
                "invalid video mode '{mode}' — one of: {}",
                VALID_VIDEO_MODES.join(", ")
            )));
        }
    }

    // Option keys are validated at the boundary: a typo must fail here, not
    // inside a job that then returns a default-processed asset.
    let options = request.options.clone().unwrap_or(Value::Object(Default::default()));
    match request.processor.as_str() {
        "image" => {
            let parsed: ImageOptions = serde_json::from_value(options.clone())
                .map_err(|e| bad(format!("unknown image option(s): {e}")))?;
            image_processor::validate(&parsed).map_err(bad)?;
        }
        "audio" => {
            let parsed: AudioOptions = serde_json::from_value(options.clone())
                .map_err(|e| bad(format!("unknown audio option(s): {e}")))?;
            if let Some(format) = parsed.format.as_deref() {
                ffmpeg::validate_audio_format(format).map_err(bad)?;
            }
        }
        _ => {
            let parsed: VideoOptions = serde_json::from_value(options.clone())
                .map_err(|e| bad(format!("unknown video option(s): {e}")))?;
            if parsed.cli_command.is_some() {
                return Err(bad(
                    "cli_command (raw ffmpeg passthrough) is not available in the Rust service: \
                     arguments are built as argv arrays and never taken from input",
                ));
            }
            if let Some(format) = parsed.format.as_deref() {
                // extract_audio writes an audio container; every other video
                // mode writes a video container. Validating the wrong one is how
                // `format: "mp3"` got refused on a mode that needs it.
                if request.mode.as_deref() == Some("extract_audio") {
                    ffmpeg::validate_audio_format(format).map_err(bad)?;
                } else {
                    ffmpeg::validate_video_format(format).map_err(bad)?;
                }
            }
        }
    }
    let ffmpeg_only = request.processor == "audio"
        || (request.processor == "video" && request.mode.as_deref() == Some("extract_audio"));
    if ffmpeg_only && ffmpeg::ffmpeg_path().is_none() {
        return Err(unavailable("ffmpeg not found: set NMEDIA_FFMPEG or put ffmpeg on PATH"));
    }
    if request.processor == "video" && ffmpeg::ffmpeg_path().is_none() {
        return Err(unavailable("ffmpeg not found: set NMEDIA_FFMPEG or put ffmpeg on PATH"));
    }

    let input = match (&request.file_id, &request.input_path) {
        (Some(file_id), _) => {
            // Only an id this service minted names an upload; anything else is a
            // path, not a name, and must never reach the join below.
            if !crate::util::is_valid_id(file_id) {
                return Err(crate::fail(
                    StatusCode::NOT_FOUND,
                    format!("unknown fileId: {file_id}"),
                ));
            }
            let path = state.config.uploads_dir.join(file_id);
            let found = std::fs::read_dir(&path)
                .ok()
                .and_then(|mut rd| rd.next())
                .and_then(|e| e.ok())
                .map(|e| e.path());
            match found {
                Some(p) => InputRef::Path(p),
                None => {
                    return Err(crate::fail(
                        StatusCode::NOT_FOUND,
                        format!("unknown fileId: {file_id}"),
                    ))
                }
            }
        }
        (None, Some(input_path)) => {
            let p = PathBuf::from(input_path);
            // Canonicalised *and* allow-listed: a symlink that resolves outside
            // the roots is refused here, not left to the engine.
            let checked = state
                .config
                .allowed_input
                .check_existing(&p, "input_path")
                .map_err(bad)?;
            InputRef::Path(checked)
        }
        (None, None) => unreachable!("validated above"),
    };

    let output_path = match request.output_path.as_deref() {
        Some(raw) => Some(
            state
                .config
                .allowed_output
                .check_for_write(&PathBuf::from(raw), "output_path")
                .map_err(bad)?,
        ),
        None => None,
    };

    Ok((input, options, output_path))
}

enum InputRef {
    Path(PathBuf),
}

async fn admit(
    state: Shared,
    request: ProcessRequest,
    input: InputRef,
    options: Value,
    output_path: Option<PathBuf>,
) -> Result<(String, String), Response> {
    let InputRef::Path(input_path) = input;
    let input_label = input_path.to_string_lossy().to_string();

    // The permit is reserved here and travels with the job; dropping it at
    // admission would let a burst pass the bound and queue behind it.
    let (job, permit) = match state
        .jobs
        .admit(&request.processor, request.mode.as_deref(), &input_label)
        .await
    {
        Ok(pair) => pair,
        Err(()) => {
            return Err(crate::fail(
                StatusCode::TOO_MANY_REQUESTS,
                format!(
                    "worker pool is full ({} concurrent jobs) - retry when a job finishes or poll /v1/jobs/active",
                    state.jobs.capacity()
                ),
            ))
        }
    };

    let job_id = job.id.clone();
    let state_for_task = state.clone();
    let processor = request.processor.clone();
    let mode = request.mode.clone();

    tokio::spawn(async move {
        run_job(
            state_for_task,
            job_id,
            permit,
            input_path,
            processor,
            mode,
            options,
            output_path,
        )
        .await;
    });

    Ok((job.id, request.processor))
}

#[allow(clippy::too_many_arguments)]
async fn run_job(
    state: Arc<AppState>,
    job_id: String,
    _permit: tokio::sync::OwnedSemaphorePermit,
    input: PathBuf,
    processor: String,
    mode: Option<String>,
    options: Value,
    output_path: Option<PathBuf>,
) {
    // CAS queued -> processing: a job cancelled between admission and here stays
    // cancelled instead of being resurrected by its own executor.
    let Some(_job) = state.jobs.begin(&job_id) else {
        return;
    };
    let cancel = state.jobs.notify_handle(&job_id);

    let stem = input
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "asset".into());

    let outcome: Result<Produced, String> = match processor.as_str() {
        "image" => process_image(&state, &input, &stem, &options, &cancel).await,
        "audio" => process_audio(&state, &input, &stem, &options, &cancel).await,
        _ => process_video(&state, &input, &stem, mode.as_deref(), &options, &cancel).await,
    };

    match outcome {
        Ok(produced) => {
            state.jobs.mark(&job_id, "processing", 90, "storing asset");
            match store(&state, produced, &job_id) {
                Ok((asset_id, cache_path)) => {
                    // Publishing is part of success: a caller that asked for a
                    // path and did not get it must not see "completed". The cache
                    // copy stays referenced, so nothing is lost and the publish
                    // can be retried without rerunning the engine.
                    if let Some(destination) = output_path.as_deref() {
                        if let Err(e) = publish(&cache_path, destination) {
                            state.jobs.fail_keeping(
                                &job_id,
                                &format!(
                                    "processed, but cannot publish to {}: {e}",
                                    destination.display()
                                ),
                                asset_id,
                            );
                            return;
                        }
                    }
                    let reported = output_path
                        .as_deref()
                        .unwrap_or(cache_path.as_path())
                        .to_string_lossy()
                        .to_string();
                    state.jobs.finish(&job_id, asset_id, Some(reported));
                }
                Err(e) => {
                    state.jobs.fail(&job_id, &e);
                }
            }
        }
        Err(message) if message == "cancelled" => {
            state.jobs.finish_cancelled(&job_id);
        }
        Err(message) => {
            state.jobs.fail(&job_id, &message);
        }
    }
}

/// Copy into a sibling temp file, then move it over the destination: a failed
/// transcode never truncates a file the caller already had.
fn publish(source: &Path, destination: &Path) -> Result<(), String> {
    let parent = destination
        .parent()
        .ok_or_else(|| "destination has no parent directory".to_string())?;
    std::fs::create_dir_all(parent)
        .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    let name = destination
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "output".into());
    let temp = parent.join(format!(".{name}.tmp-{}", util::id()));
    std::fs::copy(source, &temp).map_err(|e| format!("cannot write {}: {e}", temp.display()))?;
    // Windows refuses to rename over an existing file; replacing explicitly
    // preserves the overwrite behaviour the Node service had (-y).
    if destination.exists() {
        std::fs::remove_file(destination)
            .map_err(|e| format!("cannot replace {}: {e}", destination.display()))?;
    }
    std::fs::rename(&temp, destination).map_err(|e| {
        // The temp file lives in the caller's own output tree, which nothing else
        // sweeps, so a failed cleanup has to be visible.
        if let Err(cleanup) = std::fs::remove_file(&temp) {
            logging::warn_meta(
                "process",
                "failed to remove publish temp file",
                logging::Meta::new()
                    .field("temp", temp.display().to_string())
                    .field("error", cleanup.to_string()),
            );
        }
        format!("cannot move into place at {}: {e}", destination.display())
    })
}

/// An aborted upload is refused, not tolerated — but a failed removal would leave
/// bytes nobody enumerates, so it is reported rather than discarded.
fn discard_upload(dir: &std::path::Path) {
    if let Err(e) = std::fs::remove_dir_all(dir) {
        logging::warn_meta(
            "process",
            "aborted upload left on disk",
            logging::Meta::new()
                .field("dir", dir.display().to_string())
                .field("error", e.to_string()),
        );
    }
}
enum Produced {
    Asset {
        meta: AssetMeta,
        bytes: Option<Vec<u8>>,
        file: Option<PathBuf>,
    },
    /// Keyframe extraction produces a directory, not one file. The job reports
    /// the path; registering the first frame as "the" asset would be a lie.
    Directory(PathBuf),
}

fn store(state: &AppState, produced: Produced, job_id: &str) -> Result<(Option<String>, PathBuf), String> {
    match produced {
        Produced::Directory(path) => {
            let count = std::fs::read_dir(&path).map(|rd| rd.count()).unwrap_or(0);
            logging::info_meta(
                "process",
                "keyframes written",
                logging::Meta::new()
                    .field("job", job_id)
                    .field("dir", path.display().to_string())
                    .field("frames", count),
            );
            Ok((None, path))
        }
        Produced::Asset { mut meta, bytes, file } => {
            meta.job_id = Some(job_id.to_string());
            let saved = match (bytes, file) {
                (Some(bytes), _) => state
                    .assets
                    .put(meta, &bytes)
                    .map_err(|e| format!("cannot store asset: {e}"))?,
                (None, Some(file)) => state
                    .assets
                    .register(meta, &file)
                    .map_err(|e| format!("cannot register asset: {e}"))?,
                (None, None) => return Err("processor produced neither bytes nor a file".into()),
            };
            let id = saved.id.clone();
            Ok((Some(id), state.assets.path_of(&saved)))
        }
    }
}

// ─── per-processor work ──────────────────────────────────────────────────

async fn process_image(
    state: &AppState,
    input: &Path,
    stem: &str,
    options: &Value,
    cancel: &tokio::sync::Notify,
) -> Result<Produced, String> {
    let opts: ImageOptions = serde_json::from_value(options.clone())
        .map_err(|e| format!("invalid image options: {e}"))?;

    let head = std::fs::File::open(input)
        .and_then(|mut f| {
            use std::io::Read;
            let mut buf = vec![0u8; 16];
            let n = f.read(&mut buf)?;
            buf.truncate(n);
            Ok::<Vec<u8>, std::io::Error>(buf)
        })
        .map_err(|e| format!("cannot read {}: {e}", input.display()))?;

    // HEIC/HEIF: no Rust decoder here, and ffmpeg is the one that measured
    // 4.6x faster than the alternatives with identical detail (see §13.2d).
    if ffmpeg::is_heif(&head) {
        let (rgb, width, height) = ffmpeg::decode_image_rgb(input, cancel).await?;
        let buffer = image::RgbImage::from_raw(width, height, rgb)
            .ok_or_else(|| "ffmpeg returned a pixel buffer of the wrong size".to_string())?;
        let img = image::DynamicImage::ImageRgb8(buffer);
        return tokio::task::spawn_blocking(move || image_processor::process_pixels(img, &opts))
            .await
            .map_err(|e| format!("image worker panicked: {e}"))?
            .map(|processed| Produced::Asset {
                meta: assets::new_meta(
                    &format!("{stem}.{}", processed.ext),
                    processed.mime,
                    Some(processed.width),
                    Some(processed.height),
                ),
                bytes: Some(processed.bytes),
                file: None,
            });
    }

    let work = state.config.cache_dir.join("work");
    let source = input.to_path_buf();
    let processed = tokio::task::spawn_blocking(move || {
        let bytes = std::fs::read(&source).map_err(|e| format!("cannot read {}: {e}", source.display()))?;
        image_processor::process(&bytes, &opts, &work)
    })
    .await
    .map_err(|e| format!("image worker panicked: {e}"))??;

    Ok(Produced::Asset {
        meta: assets::new_meta(
            &format!("{stem}.{}", processed.ext),
            processed.mime,
            Some(processed.width),
            Some(processed.height),
        ),
        bytes: Some(processed.bytes),
        file: None,
    })
}

async fn process_audio(
    state: &AppState,
    input: &Path,
    stem: &str,
    options: &Value,
    cancel: &tokio::sync::Notify,
) -> Result<Produced, String> {
    let opts: AudioOptions = serde_json::from_value(options.clone())
        .map_err(|e| format!("invalid audio options: {e}"))?;
    let format = opts.format.clone().unwrap_or_else(|| "mp3".into());
    let ext = ffmpeg::default_ext(&format);
    let target = state.config.assets_dir.join(format!("{}.{ext}", util::id()));

    ffmpeg::transcode_audio(input, &target, &opts, cancel).await?;
    Ok(Produced::Asset {
        meta: assets::new_meta(&format!("{stem}.{ext}"), util::mime_for_ext(ext), None, None),
        bytes: None,
        file: Some(target),
    })
}

async fn process_video(
    state: &AppState,
    input: &Path,
    stem: &str,
    mode: Option<&str>,
    options: &Value,
    cancel: &tokio::sync::Notify,
) -> Result<Produced, String> {
    let opts: VideoOptions = serde_json::from_value(options.clone())
        .map_err(|e| format!("invalid video options: {e}"))?;
    match mode.unwrap_or("transcode") {
        "extract_audio" => {
            let audio = AudioOptions {
                sample_rate: None,
                channels: None,
                format: opts.format.clone(),
                audio_bitrate: opts.audio_bitrate.clone(),
            };
            let format = audio.format.clone().unwrap_or_else(|| "mp3".into());
            let ext = ffmpeg::default_ext(&format);
            let target = state.config.assets_dir.join(format!("{}.{ext}", util::id()));
            ffmpeg::extract_audio(input, &target, &audio, cancel).await?;
            Ok(Produced::Asset {
                meta: assets::new_meta(&format!("{stem}.{ext}"), util::mime_for_ext(ext), None, None),
                bytes: None,
                file: Some(target),
            })
        }
        "extract_keyframes" => {
            let dir = state.config.assets_dir.join(format!("{}-frames", util::id()));
            let fps = opts.fps.unwrap_or(1.0);
            ffmpeg::extract_keyframes(input, &dir, fps, cancel).await?;
            // Keyframes are many files, not one asset; the job reports the
            // directory and the count, and registers no asset rather than
            // pretending the first frame represents the set.
            Ok(Produced::Directory(dir))
        }
        _ => {
            let format = opts.format.clone().unwrap_or_else(|| "mp4".into());
            let ext = ffmpeg::default_ext(&format);
            let target = state.config.assets_dir.join(format!("{}.{ext}", util::id()));
            ffmpeg::transcode_video(input, &target, &opts, cancel).await?;
            Ok(Produced::Asset {
                meta: assets::new_meta(&format!("{stem}.{ext}"), util::mime_for_ext(ext), None, None),
                bytes: None,
                file: Some(target),
            })
        }
    }
}

fn internal(message: &str) -> Response {
    crate::fail(StatusCode::INTERNAL_SERVER_ERROR, message)
}

fn unavailable(message: &str) -> Response {
    crate::fail(StatusCode::SERVICE_UNAVAILABLE, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpStream};
    use std::time::Instant;
    use tokio::sync::oneshot;

    fn test_state(root: &Path) -> Shared {
        let assets_dir = root.join("assets");
        let uploads_dir = root.join("uploads");
        let jobs_dir = root.join("jobs");
        std::fs::create_dir_all(&uploads_dir).unwrap();
        let config = crate::Config {
            bind: SocketAddr::from(([127, 0, 0, 1], 0)),
            max_file_size_bytes: 1024 * 1024,
            cache_dir: root.to_path_buf(),
            assets_dir: assets_dir.clone(),
            uploads_dir,
            jobs_dir: jobs_dir.clone(),
            workers: 1,
            allowed_input: util::PathList {
                all: true,
                roots: Vec::new(),
            },
            allowed_output: util::PathList {
                all: true,
                roots: Vec::new(),
            },
            ttl_seconds: 3600,
            cache_max_bytes: 10 * 1024 * 1024,
            source: "test".to_string(),
            log_level: logging::Level::Info,
            logs_dir: root.join("logs"),
            log_retention_days: 1,
            warnings: Vec::new(),
        };
        let assets = crate::assets::AssetCache::open(&assets_dir.to_string_lossy()).unwrap();
        let jobs = crate::jobs::JobStore::open(jobs_dir, 1).unwrap();
        Arc::new(AppState {
            started: Instant::now(),
            config,
            assets,
            jobs,
            engines: crate::engines::Engines::default(),
        })
    }

    #[tokio::test]
    async fn stalled_upload_times_out_with_408_and_cleans_up_temp_dir() {
        let root = std::env::temp_dir().join(format!("nmedia-upload-test-{}", util::id()));
        let state = test_state(&root);
        let router = nhttp::Router::new().post_stream(
            "/v1/upload",
            |state: Shared, req: StreamRequest| async move {
                upload_with_chunk_timeout(state, req, Duration::from_millis(150)).await
            },
        );
        let bound = nhttp::Server::bind(
            nhttp::ServerConfig {
                bind: "127.0.0.1".to_string(),
                port: 0,
                ..nhttp::ServerConfig::default()
            },
            router,
            state.clone(),
        )
        .unwrap();
        let addr = bound.local_addr();
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let server_task = tokio::spawn(async move {
            let _ = bound
                .serve_until(async move {
                    let _ = stop_rx.await;
                })
                .await;
        });

        // 1. Stalled upload: declare 100 bytes, send 5, then go silent.
        let stalled_reply = tokio::task::spawn_blocking(move || {
            let mut stream = TcpStream::connect(addr).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            stream
                .write_all(
                    b"POST /v1/upload HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nX-Original-Filename: stalled.bin\r\nContent-Length: 100\r\n\r\nhello",
                )
                .unwrap();
            let mut buf = String::new();
            let _ = stream.read_to_string(&mut buf);
            buf
        })
        .await
        .unwrap();

        assert!(
            stalled_reply.starts_with("HTTP/1.1 408"),
            "expected 408 Request Timeout, got:\n{stalled_reply}"
        );
        assert!(
            stalled_reply.contains("upload stalled"),
            "expected stall message in body, got:\n{stalled_reply}"
        );
        let leftover: Vec<_> = std::fs::read_dir(&state.config.uploads_dir)
            .unwrap()
            .collect();
        assert!(
            leftover.is_empty(),
            "stalled upload directory was not cleaned up: {leftover:?}"
        );

        // 2. Complete upload still succeeds on the same route.
        let ok_reply = tokio::task::spawn_blocking(move || {
            let mut stream = TcpStream::connect(addr).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            stream
                .write_all(
                    b"POST /v1/upload HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nX-Original-Filename: ok.bin\r\nContent-Length: 5\r\n\r\nhello",
                )
                .unwrap();
            let mut buf = String::new();
            let _ = stream.read_to_string(&mut buf);
            buf
        })
        .await
        .unwrap();

        assert!(
            ok_reply.starts_with("HTTP/1.1 200"),
            "expected 200 OK, got:\n{ok_reply}"
        );
        assert!(ok_reply.contains("\"size\":5"), "got:\n{ok_reply}");

        let _ = stop_tx.send(());
        let _ = server_task.await;
        let _ = std::fs::remove_dir_all(&root);
    }
}
