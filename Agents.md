# nMedia — LLM Briefing

**Purpose**: one HTTP service for media work — images, audio, video, HEIC, SVG —
with durable jobs, a cached asset store and honest capability reporting.

**Lineage**: this repo held a Node implementation (nImage/nVideo N-API modules,
a custom router, a task queue). The Rust rewrite replaced it in place on
2026-11-12; the old tree is in git history, not on disk. The HTTP contract was
preserved deliberately — consumers were not changed.

---

## Non-negotiables

1. **The contract is the product.** Endpoints, `{success, data}` envelopes, option
   keys and the *legacy* routes are what other services compile against. Changing
   a response shape is a breaking change even if nothing "fails".
2. **Engines are driven, never reimplemented.** ffmpeg for audio/video/HEIC,
   Chromium or resvg for SVG, `image`+`fast_image_resize` for rasters. Verify with
   the tool, not from memory.
3. **Refuse by name, never ignore.** An option this build cannot honour, a config
   key it does not know, a path outside the allowlist: say so. Silent degradation
   is the one defect a consumer cannot detect.
4. **Readiness is probed, not asserted.** `/health` reports what the binary in
   front of it can do (`ffmpeg` present? which version? Chromium?).
5. **Nothing grows without bound.** Assets, uploads and terminal job records age
   out on a timer; admission is bounded and refuses with 429.

---

## Layout

```
src/
  main.rs            config (config.json + env) → state → router (nhttp)
  logging.rs         thin wrapper over `nlogger`: global handle + call-site vocabulary
  server state       AppState: config, AssetCache, JobStore, Engines
  assets.rs          <cache>/assets/<id>.<ext> + <id>.json sidecar
  jobs.rs            per-job JSON, broadcast SSE, admission, cancellation
  process.rs         /v1/upload, /v1/process, executor (image/audio/video)
  legacy.rs          /v1/process/{image,image/crop,audio,video}, tasks, probes
  image_processor.rs option set, decode/resize/encode, SVG engine dispatch
  ffmpeg.rs          child process: transcode, still-image decode (HEIC), probes
  chromium.rs        browser resolution + headless screenshot for exact SVG
  engines.rs         startup probe: version, hwaccels, encoders, filters
  capabilities.rs    the discovery contract
  retention.rs       sweeper: assets by TTL then size, uploads, jobs
  health.rs, util.rs
scripts/             fetch-browser.ps1 (pins the bundled engine)
tests/               PowerShell harness + contract fixtures
```

## The two contracts (this is the trap)

**Modern** `/v1/process` returns a `jobId`; the caller polls or subscribes, and
assets are fetched by id. Wrapped in `{ success, data }`.

**Legacy** `/v1/process/image` and `/v1/process/image/crop` are *inline* and
**flat**: `{ success, base64, format, width, height }` with no wrapper — three
consumers read top-level keys and would get `undefined` from a wrapped reply
while still seeing HTTP 200. `format` is a bare subtype (`jpeg`, not `image/jpeg`)
because a consumer builds `data:image/${format}`. Base64 in ⇒ base64 out;
`response_type` is only an override. Crop takes a **normalised**
`{left,top,right,bottom}` and answers `crops: [ … ]` — a single-element array on
purpose.

## Transport and logging — shared, not owned

HTTP is `nhttp` v0.2.0 (`sse` feature) and logging is `nlogger` v0.1.0
(`serde_json` feature) — the same two crates every other Rust service in the
stack uses. There is **no `axum`, no `tower-http`, no `tracing`**:

- Routes are registered on `nhttp::Router`; handlers are plain
  `Fn(Shared, Request) -> Future<Output = Response>` closures. `/v1/upload` is a
  streaming route (`post_stream`) so the body is never buffered, and
  `/v1/assets/:id` returns `Response::stream` (64 KiB chunks, backpressure through
  the channel) so a video is not read into RAM.
- `ServerConfig` carries the limits that used to be framework defaults:
  `max_body_bytes = body_limit_bytes(maxFileSizeMb)` (base64 is 4 bytes per 3
  raw, plus 1 MiB), `read_timeout = 300 s`, `write_timeout = 300 s`,
  `built_in_health = false` (our `/health` shape wins) and
  `built_in_metrics = true` (uniform `GET /metrics` for nPM).
- Both crates are pinned by **git tag**. A machine that needs to iterate on them
  drops a git-ignored `.cargo/config.toml` with `[patch."…/nHttp"]` /
  `[patch."…/nLogger"]` path overrides; without it, the tags are used.
- `logging.rs` is a `OnceLock` handle plus `info/warn/error/debug` (+ `_meta`
  variants). The subsystem passed at the call site is what nPM shows as `type`.
  The JSONL/rolling/stdout-echo convention itself lives in `nlogger`.

## Where the sharp edges are

- **Deterministic behaviour over convenience:** a failed `output_path` publication
  fails the job but keeps the asset id, so a retry never re-runs the engine.
- **Cancellation kills the child.** `queued → processing` is a compare-and-swap;
  terminal states are final. A cancelled ffmpeg is killed and reaped.
- **Transparency:** tiny-skia hands back *premultiplied* RGBA — un-premultiply
  before encoding or translucent pixels darken. Formats that cannot carry alpha
  (JPEG, BMP) **refuse** unless `background` or `transparent:false` is given.
- **WebP has two encoders.** No `quality` → `image-webp` (pure Rust, lossless,
  in-process). With `quality` → libwebp through the `webp` crate, because the
  pure-Rust encoder has no quality knob and ignoring the request would return
  media that looks right and is not. `quality` is part of the webp contract.
- **SVG has two engines.** Chromium is exact (CSS variables, media queries, font
  weights); resvg is in-process and approximate — its limits are published in
  `/v1/capabilities`. Default is Chromium when a browser resolves.
- **The browser ships with the service.** `scripts/fetch-browser.ps1` pins
  `chrome-headless-shell` (Chrome for Testing) into `runtime/` with a SHA-256 lock;
  resolution is `NMEDIA_CHROME`/`NMEDIA_CHROME_DIR` → `runtime/` beside the binary →
  system Chrome/Edge → PATH, and `/health` publishes which one answered as
  `backends.chromeSource`. The bundled engine is deliberately ahead of the host's:
  rendering must not change when someone else's updater runs. `chrome-headless-shell`
  is headless by construction and gets no `--headless=` flag.
- **Buffered bodies are bounded by the file cap, not by a transport default.**
  Base64 costs 4 bytes per 3 raw, so the limit is `maxFileSizeMb × 4/3 + 1 MiB`
  (`/v1/capabilities?section=config` → `maxBodyBytes`), fed to
  `nhttp::ServerConfig::max_body_bytes`. Uploads stream and enforce their own
  cap, so the buffered limit does not apply to them.
- **Path tails are raw on the wire.** `nhttp` never percent-decodes a path
  segment, so `/v1/thumbnail/*path` and `/v1/info/*path` decode `%XX` themselves
  (`util::percent_decode_path`) — a caller that escaped a Windows path still
  names the file it meant.
- **HEIC** has no Rust decoder here: ffmpeg decodes it to PPM (measured 4.5×
  faster than the alternatives with identical detail), and it colour-manages
  correctly where Windows WIC does not.
- **Logging** follows the ecosystem convention; a file handle held open leaves the
  directory entry at size 0 on Windows, so files are opened per line.

## Testing

```powershell
cargo test                                    # in-module unit tests, no service needed
$env:NMEDIA_URL = "http://127.0.0.1:3500"     # default port; set it for the contract suite
powershell -NoProfile -File tests\compat.ps1  # end-to-end HTTP contract against a running service
```

`cargo test` covers the self-contained pieces (option parsing, path allowlists,
retention math, encoder selection). `tests/compat.ps1` needs a live service and
asserts the endpoint contract, envelopes and binary outputs; it prints
`passed=N failed=N` and exits non-zero on failure. Nothing in `tests/` starts or
stops the service.

## Running

```bash
cargo build --release
powershell -NoProfile -File scripts/fetch-browser.ps1   # once: pins the engine
target/release/nmedia-server.exe          # reads ./config.json, env overrides
```

`runtime/` is fetched, git-ignored, and resolved beside the binary — so a deploy
carries the binary plus `runtime/`, and nothing else on the machine decides how SVG
looks.

Deployed on Badkid as the nPM service `mediaservice` (port 3500), config at
`config.json` beside the binary; logs in `./logs`.

## Updating the running service — always allowed, no permission needed

nMedia is deployed here and nPM owns the process, so an update is a stop → build →
start around a **locked executable**. For `mediaservice` this is **always allowed**:
whenever a change is ready to go live, run the whole sequence yourself instead of
handing it back to David. He knows the restart is part of working on this service,
so a brief outage — or a stop/start that fails — is expected and is not something
to ask about first:

```powershell
Invoke-RestMethod -Method Post 'http://192.168.0.100:9333/api/services/mediaservice/stop'
cargo build --release                     # fails "Access is denied" while the exe lives
Invoke-RestMethod -Method Post 'http://192.168.0.100:9333/api/services/mediaservice/start'
```

nPM's API is the only sanctioned way in (port 9333): `POST /api/services/:key/stop`,
`/start`, `/restart`, `GET /api/services` and `GET /api/services/:key` for state.
Services here are `mediaservice` for nMedia — check the key in `GET /api/services`
before acting; the LLM-log findings sometimes name it `mediaservice-rust`.

Then verify, do not assume:

- `GET /health` — `backends.chromeSource` must read `bundled` and
  `backends.chromeVersion` must name the pinned build.
- `Get-Item target\release\nmedia-server.exe | Select LastWriteTime` — if the
  timestamp did not move, nothing was rebuilt.
- A restart alone never picks up a new build. The old binary runs just fine and
  reports nothing about being stale; only the fields above tell you which code
  answered.

`/restart` exists but cannot swap a running executable — it is for config-only
changes. This standing instruction is a deliberate, David-granted exception to the
"never start or restart a service" rule; it covers `mediaservice` only.
