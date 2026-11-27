//! Asset cache: `<cache>/assets/<id>.<ext>` plus `<id>.json` beside it.
//!
//! Files on disk are the record; the sidecar holds what a caller asks for
//! (`/metadata`). Nothing is held in memory across restarts, so a service restart
//! never loses an asset a job already produced.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use nhttp::{Bytes, Request, Response, StatusCode};
use serde::{Deserialize, Serialize};

use crate::util;
use crate::Shared;
use crate::logging;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssetMeta {
    pub id: String,
    pub filename: String,
    pub mime: String,
    pub size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    pub created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
}

pub struct AssetCache {
    dir: PathBuf,
}

impl AssetCache {
    pub fn open(dir: &str) -> io::Result<Self> {
        let dir = PathBuf::from(dir);
        fs::create_dir_all(&dir)?;
        Ok(Self { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn file_for(&self, meta: &AssetMeta) -> PathBuf {
        let ext = Path::new(&meta.filename)
            .extension()
            .map(|e| e.to_string_lossy().to_string())
            .unwrap_or_else(|| "bin".into());
        self.dir.join(format!("{}.{}", meta.id, ext))
    }

    fn meta_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    /// Write the bytes and the sidecar. The caller supplies identity; this only
    /// persists, so a failed write leaves no half-registered asset behind.
    pub fn put(&self, mut meta: AssetMeta, bytes: &[u8]) -> io::Result<AssetMeta> {
        let file = self.file_for(&meta);
        meta.size = bytes.len() as u64;
        let text = serde_json::to_string_pretty(&meta)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        fs::write(&file, bytes)?;
        // The sidecar is the index: without it these bytes are unreachable and
        // nothing enumerates them, so a failed write takes the data file with it.
        if let Err(e) = fs::write(self.meta_path(&meta.id), text) {
            let _ = fs::remove_file(&file);
            return Err(e);
        }
        Ok(meta)
    }

    /// Register an asset whose file was written by a processor (ffmpeg writes to
    /// its own path; copying it into the cache would double the I/O for video).
    pub fn register(&self, mut meta: AssetMeta, file: &Path) -> io::Result<AssetMeta> {
        if !file.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("asset file missing: {}", file.display()),
            ));
        }
        meta.size = fs::metadata(file)?.len();
        let target = self.file_for(&meta);
        if target != file {
            fs::rename(file, &target)?;
        }
        let text = serde_json::to_string_pretty(&meta)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if let Err(e) = fs::write(self.meta_path(&meta.id), text) {
            let _ = fs::remove_file(&target);
            return Err(e);
        }
        Ok(meta)
    }

    pub fn read(&self, id: &str) -> Option<AssetMeta> {
        let text = fs::read_to_string(self.meta_path(id)).ok()?;
        serde_json::from_str(&text).ok()
    }

    pub fn bytes(&self, meta: &AssetMeta) -> io::Result<Vec<u8>> {
        fs::read(self.file_for(meta))
    }

    pub fn list(&self) -> Vec<AssetMeta> {
        let mut out: Vec<AssetMeta> = fs::read_dir(&self.dir)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .filter(|e| e.path().extension().map(|x| x == "json").unwrap_or(false))
                    .filter_map(|e| fs::read_to_string(e.path()).ok())
                    .filter_map(|t| serde_json::from_str::<AssetMeta>(&t).ok())
                    .collect()
            })
            .unwrap_or_default();
        out.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        out
    }

    /// `Ok(false)` means the id was never here. A removal that fails is an error,
    /// not a success — otherwise a locked file is reported deleted while `list()`
    /// keeps returning it.
    pub fn delete(&self, id: &str) -> io::Result<bool> {
        let Some(meta) = self.read(id) else { return Ok(false) };
        fs::remove_file(self.file_for(&meta))?;
        fs::remove_file(self.meta_path(id))?;
        Ok(true)
    }

    pub fn clear(&self) -> io::Result<usize> {
        let mut removed = 0;
        for meta in self.list() {
            fs::remove_file(self.file_for(&meta))?;
            fs::remove_file(self.meta_path(&meta.id))?;
            removed += 1;
        }
        Ok(removed)
    }

    pub fn path_of(&self, meta: &AssetMeta) -> PathBuf {
        self.file_for(meta)
    }
}

// ─── routes ──────────────────────────────────────────────────────────────

pub async fn list(state: Shared) -> Response {
    // A directory scan over the whole cache: blocking work, so it runs on the
    // blocking pool rather than on a reactor thread that serves every request.
    match nhttp::spawn_blocking(move || state.assets.list()).await {
        Ok(assets) => {
            let count = assets.len();
            crate::ok(serde_json::json!({ "assets": assets, "count": count }))
        }
        Err(e) => server_error(&format!("cannot list assets: {e}")),
    }
}

pub async fn download(state: Shared, request: &Request) -> Response {
    let id = crate::param(request, "id").to_string();
    let Some(meta) = state.assets.read(&id) else {
        return not_found(&id);
    };
    // Opened before the response is built: a missing or unreadable file is still a
    // clean 500, and only a read that fails *after* streaming starts can truncate.
    let file = match tokio::fs::File::open(state.assets.path_of(&meta)).await {
        Ok(file) => file,
        Err(e) => return server_error(&format!("cannot read asset {id}: {e}")),
    };
    // A raw filename in the header is both a 500 (non-ASCII) and an injection
    // surface ('"'), so the plain filename is sanitised to ASCII and the real
    // name rides along in RFC 5987 form.
    let ascii: String = meta
        .filename
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || " .-_()".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    let encoded = crate::util::percent_encode(&meta.filename);
    // Streamed, not buffered: an asset can be a video, and reading it whole costs
    // file size × concurrent downloads of RSS. The length is stated, so a client
    // can tell a truncated stream from a complete one.
    let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(8);
    let streamed_id = id.clone();
    tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut file = file;
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            match file.read(&mut buffer).await {
                Ok(0) => break,
                Ok(read) => {
                    // A full channel is the backpressure — the read waits, the
                    // connection does not. A closed receiver means the client is
                    // gone, so there is nothing left to read for.
                    if tx
                        .send(Bytes::copy_from_slice(&buffer[..read]))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Err(e) => {
                    logging::warn_meta(
                        "assets",
                        "asset stream aborted mid-body",
                        logging::Meta::new()
                            .field("asset", streamed_id.clone())
                            .field("error", e.to_string()),
                    );
                    break;
                }
            }
        }
    });
    Response::stream(StatusCode::OK, "application/octet-stream", rx)
        .with_header("content-type", meta.mime.clone())
        .with_header("content-length", meta.size.to_string())
        .with_header(
            "content-disposition",
            format!("inline; filename=\"{ascii}\"; filename*=UTF-8''{encoded}"),
        )
}

pub async fn metadata(state: Shared, request: &Request) -> Response {
    let id = crate::param(request, "id");
    match state.assets.read(id) {
        Some(meta) => crate::ok(meta),
        None => not_found(id),
    }
}

pub async fn delete_one(state: Shared, request: &Request) -> Response {
    let id = crate::param(request, "id");
    match state.assets.delete(id) {
        Ok(true) => crate::ok(serde_json::json!({ "deleted": id })),
        Ok(false) => not_found(id),
        // A locked or read-only asset must not be reported as gone.
        Err(e) => server_error(&format!("cannot delete asset {id}: {e}")),
    }
}

pub async fn clear_all(state: Shared) -> Response {
    // Clearing the cache is a full directory walk plus unlinks — blocking pool.
    match nhttp::spawn_blocking(move || state.assets.clear()).await {
        Ok(Ok(cleared)) => crate::ok(serde_json::json!({ "cleared": cleared })),
        Ok(Err(e)) => server_error(&format!("cannot clear assets: {e}")),
        Err(e) => server_error(&format!("cannot clear assets: {e}")),
    }
}

fn not_found(id: &str) -> Response {
    crate::fail(StatusCode::NOT_FOUND, format!("asset not found: {id}"))
}

fn server_error(message: &str) -> Response {
    crate::fail(StatusCode::INTERNAL_SERVER_ERROR, message)
}

/// Build the metadata a processor reports back, with the id already assigned.
pub fn new_meta(filename: &str, mime: &str, width: Option<u32>, height: Option<u32>) -> AssetMeta {
    AssetMeta {
        id: util::id(),
        filename: filename.to_string(),
        mime: mime.to_string(),
        size: 0,
        width,
        height,
        created_at: util::rfc3339_now(),
        source: None,
        job_id: None,
    }
}
