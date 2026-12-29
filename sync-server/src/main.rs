//! A small sync store. Everything a client sends under one secret code (its "space") is kept as
//! named items with a revision each; the apps decide what an item means. The server only
//! - finds the space by a hash of the code (the code itself is never stored),
//! - refuses a write that does not build on the current revision (409), so no device silently
//!   overwrites another,
//! - keeps the last few revisions of every item.
//!
//! Configuration by environment, see README.md.

use axum::{
    body::{Body, Bytes, HttpBody},
    extract::{DefaultBodyLimit, FromRequest, Path, Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    path::{Path as FsPath, PathBuf},
    pin::Pin,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::{Mutex, Semaphore},
    time::timeout,
};
use tower_http::cors::{Any, CorsLayer};

/// a code shorter than this is refused: it is the only thing guarding the data
const MIN_CODE: usize = 24;
const MAX_CODE: usize = 512;
/// uploads held in memory at the same time; with SYNC_MAX_ITEM_MB this bounds the memory needed
const MAX_UPLOADS: usize = 2;
/// how long the data of one upload may take; the apps give up after 20 s themselves
const UPLOAD_TIME: Duration = Duration::from_secs(60);
/// how long the data of a refused upload is read on (and thrown away), see `refuse`
const REFUSED_TIME: Duration = Duration::from_secs(10);

struct Config {
    data: PathBuf,
    port: u16,
    max_item: usize,
    max_space: u64,
    max_spaces: usize,
    /// so many of the newest revisions always stay
    history: usize,
    /// sha256 of SYNC_SERVER_KEY: without it, no new space can be made
    server_key: Option<[u8; 32]>,
}

struct App {
    config: Config,
    /// one writer at a time; this is a store for a handful of devices, not a database. Held by the
    /// disk work itself, not by the request: that one ends early when the client hangs up
    write: Arc<Mutex<()>>,
    uploads: Semaphore,
}

type Shared = Arc<App>;

#[derive(Serialize, Deserialize, Clone)]
struct Meta {
    rev: u64,
    size: u64,
    sha256: String,
    /// unix milliseconds
    updated: u64,
    content_type: String,
}

#[derive(Serialize)]
struct Listed {
    name: String,
    #[serde(flatten)]
    meta: Meta,
}

// ---------------------------------------------------------------------------------------------
// errors

struct ApiError(StatusCode, serde_json::Value);

impl ApiError {
    fn new(status: StatusCode, message: &str) -> Self {
        ApiError(status, serde_json::json!({ "error": message }))
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(self.1)).into_response()
    }
}

impl From<std::io::Error> for ApiError {
    fn from(error: std::io::Error) -> Self {
        eprintln!("io error: {error}");
        ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "storage error")
    }
}

type ApiResult<T> = Result<T, ApiError>;

// ---------------------------------------------------------------------------------------------
// helpers

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// compares without an early exit, so the time taken says nothing about the key
fn same(a: &[u8; 32], b: &[u8; 32]) -> bool {
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// the folder of the space the code opens; the folder name is a hash, never the code
fn space_dir(app: &App, headers: &HeaderMap) -> ApiResult<PathBuf> {
    let code = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .ok_or_else(|| ApiError::new(StatusCode::UNAUTHORIZED, "missing code (Authorization: Bearer <code>)"))?;
    if code.len() < MIN_CODE || code.len() > MAX_CODE {
        return Err(ApiError::new(StatusCode::UNAUTHORIZED, &format!("the code must have {MIN_CODE} to {MAX_CODE} characters")));
    }
    let mut hasher = Sha256::new();
    hasher.update(b"sync-space\0");
    hasher.update(code.as_bytes());
    Ok(app.config.data.join("spaces").join(hex::encode(hasher.finalize())))
}

/// item names: letters, digits, dot, dash, underscore; no path tricks
fn checked_name(name: &str) -> ApiResult<&str> {
    let ok = !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-' || b == b'_');
    if ok { Ok(name) } else { Err(ApiError::new(StatusCode::BAD_REQUEST, "item names use letters, digits, '.', '-' and '_' (max. 128)")) }
}

/// "If-Match: \"41\"" → Some(41); "*" → None (any); absent → error
fn expected_rev(headers: &HeaderMap) -> ApiResult<Option<u64>> {
    let raw = headers
        .get(header::IF_MATCH)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| ApiError::new(StatusCode::PRECONDITION_REQUIRED, "If-Match required: the revision the change builds on (\"0\" for a new item, * to overwrite)"))?
        .trim();
    if raw == "*" {
        return Ok(None);
    }
    raw.trim_start_matches("W/").trim_matches('"').parse::<u64>().map(Some).map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "If-Match must be a revision number"))
}

fn etag(rev: u64) -> HeaderValue {
    HeaderValue::from_str(&format!("\"{rev}\"")).unwrap()
}

async fn read_meta(item: &FsPath) -> ApiResult<Option<Meta>> {
    match tokio::fs::read(item.join("meta.json")).await {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes).map_err(|e| std::io::Error::other(e.to_string()))?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Makes new and renamed entries of a folder survive a power cut. Best effort: the data is in place
/// already, and not every file system can do it.
fn sync_dir(path: &FsPath) {
    #[cfg(unix)]
    if let Err(e) = std::fs::File::open(path).and_then(|dir| dir.sync_all()) {
        eprintln!("cannot flush the folder: {e}");
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// written beside the target, flushed to the disk, then renamed over it
fn write_atomic(path: &FsPath, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let temp = path.with_extension("tmp");
    let mut file = std::fs::File::create(&temp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&temp, path)?;
    if let Some(dir) = path.parent() {
        sync_dir(dir);
    }
    Ok(())
}

/// an older revision on disk
struct Old {
    path: PathBuf,
    size: u64,
    time: SystemTime,
}

const HOUR: Duration = Duration::from_secs(3600);
const DAY: Duration = Duration::from_secs(24 * 3600);
/// this long, the last revision of each day stays
const DAYS: u32 = 30;

/// What becomes of the revisions of an item at `now`: the ones to remove, and the ones kept beyond the newest
/// `history`. Those are the last of each hour for a day and the last of each day (UTC) for `DAYS` days.
/// `coming` is a revision about to be stored now, it counts as the newest.
fn sift(revs: &FsPath, coming: Option<u64>, now: SystemTime, history: usize) -> (Vec<Old>, Vec<Old>) {
    let Ok(entries) = std::fs::read_dir(revs) else { return Default::default() };
    let mut all: Vec<(u64, Old)> = entries
        .flatten()
        .filter_map(|e| {
            let rev = e.file_name().to_str()?.strip_suffix(".bin")?.parse().ok()?;
            let metadata = e.metadata().ok()?;
            Some((rev, Old { path: e.path(), size: metadata.len(), time: metadata.modified().ok()? }))
        })
        .filter(|&(rev, _)| Some(rev) != coming)
        .collect();
    all.sort_unstable_by_key(|&(rev, _)| std::cmp::Reverse(rev));

    let part = |time: SystemTime, of: Duration| time.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() / of.as_secs();
    let (mut hours, mut days) = (HashSet::new(), HashSet::new());
    if coming.is_some() {
        hours.insert(part(now, HOUR));
        days.insert(part(now, DAY));
    }
    let newest = history.max(1) - usize::from(coming.is_some());
    let (mut outdated, mut extra) = (Vec::new(), Vec::new());
    for (i, (_, old)) in all.into_iter().enumerate() {
        let age = now.duration_since(old.time).unwrap_or_default();
        let (hour, day) = (part(old.time, HOUR), part(old.time, DAY));
        if i < newest {
            hours.insert(hour);
            days.insert(day);
        } else if age < DAY && hours.insert(hour) {
            days.insert(day);
            extra.push(old);
        } else if age >= DAY && age < DAY * DAYS && days.insert(day) {
            extra.push(old);
        } else {
            outdated.push(old);
        }
    }
    (outdated, extra)
}

/// What to remove so that `size` more bytes fit once `rev` of `item` is stored. When the space is full, the oldest
/// revisions kept beyond the newest ones go first, whichever item they belong to. None if that is not enough.
fn make_room(space: &FsPath, item: &FsPath, rev: u64, size: u64, config: &Config) -> Option<Vec<PathBuf>> {
    let now = SystemTime::now();
    let (outdated, mut extra) = sift(&item.join("revs"), Some(rev), now, config.history);
    let mut used = dir_size(space).saturating_sub(outdated.iter().map(|o| o.size).sum()) + size;
    let mut remove: Vec<PathBuf> = outdated.into_iter().map(|o| o.path).collect();
    if used > config.max_space {
        let items = std::fs::read_dir(space.join("items")).into_iter().flatten().flatten().map(|e| e.path());
        for other in items.filter(|other| other != item) {
            // an item nobody has written to for long may still have some that are due anyway
            let (outdated, more) = sift(&other.join("revs"), None, now, config.history);
            extra.extend(outdated.into_iter().chain(more));
        }
        extra.sort_unstable_by_key(|o| o.time);
        for old in extra {
            if used <= config.max_space {
                break;
            }
            used = used.saturating_sub(old.size);
            remove.push(old.path);
        }
    }
    (used <= config.max_space).then_some(remove)
}

fn dir_size(path: &FsPath) -> u64 {
    let Ok(entries) = std::fs::read_dir(path) else { return 0 };
    entries
        .flatten()
        .map(|e| match e.file_type() {
            Ok(t) if t.is_dir() => dir_size(&e.path()),
            _ => e.metadata().map(|m| m.len()).unwrap_or(0),
        })
        .sum()
}

fn item_headers(meta: &Meta) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(header::ETAG, etag(meta.rev));
    headers.insert("x-revision", HeaderValue::from(meta.rev));
    headers.insert("x-updated", HeaderValue::from(meta.updated));
    // tells states apart that share a number, after the data was put back to an older backup
    if let Ok(v) = HeaderValue::from_str(&meta.sha256) {
        headers.insert("x-sha256", v);
    }
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Ok(v) = HeaderValue::from_str(&meta.content_type) {
        headers.insert(header::CONTENT_TYPE, v);
    }
    headers
}

// ---------------------------------------------------------------------------------------------
// handlers

async fn health() -> &'static str {
    "ok"
}

/// all items of the space; an unknown code simply has none
async fn list(State(app): State<Shared>, headers: HeaderMap) -> ApiResult<Json<Vec<Listed>>> {
    let space = space_dir(&app, &headers)?;
    let mut out = Vec::new();
    let mut entries = match tokio::fs::read_dir(space.join("items")).await {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Json(out)),
        Err(e) => return Err(e.into()),
    };
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(meta) = read_meta(&entry.path()).await? {
            out.push(Listed { name, meta });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(Json(out))
}

/// the current revision; If-None-Match with it answers 304, so polling costs next to nothing
async fn get_item(State(app): State<Shared>, Path(name): Path<String>, headers: HeaderMap) -> ApiResult<Response> {
    let item = space_dir(&app, &headers)?.join("items").join(checked_name(&name)?);
    let meta = read_meta(&item).await?.ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "no such item"))?;
    let unchanged = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim_start_matches("W/").trim_matches('"') == meta.rev.to_string());
    if unchanged {
        return Ok((StatusCode::NOT_MODIFIED, item_headers(&meta)).into_response());
    }
    let body = tokio::fs::read(item.join("revs").join(format!("{}.bin", meta.rev))).await?;
    Ok((item_headers(&meta), body).into_response())
}

/// an existing space is open to its code; a new one needs the server key and room
async fn check_space(app: &App, space: &FsPath, headers: &HeaderMap) -> ApiResult<()> {
    if !tokio::fs::try_exists(space).await? {
        if let Some(key) = &app.config.server_key {
            let given = headers.get("x-server-key").and_then(|v| v.to_str().ok()).map(|v| sha256(v.trim().as_bytes()));
            if !given.is_some_and(|g| same(&g, key)) {
                return Err(ApiError::new(StatusCode::FORBIDDEN, "new spaces need the server key (X-Server-Key)"));
            }
        }
        let spaces = std::fs::read_dir(app.config.data.join("spaces")).map(|d| d.count()).unwrap_or(0);
        if spaces >= app.config.max_spaces {
            return Err(ApiError::new(StatusCode::INSUFFICIENT_STORAGE, "no room for another space"));
        }
    }
    Ok(())
}

/// Reads the data of a refused upload without keeping it, for a short while: a connection closed
/// in the middle of an upload would hide the answer from the client.
async fn refuse(mut body: Body, error: ApiError) -> ApiError {
    let _ = timeout(REFUSED_TIME, async { while let Some(Ok(_)) = std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await {} }).await;
    error
}

/// a new revision, only if it builds on the current one
async fn put_item(State(app): State<Shared>, Path(name): Path<String>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    // everything the headers can answer comes before the data: without a valid code (and for a new
    // space the server key) nothing of the upload is kept in memory
    let checked = async {
        let space = space_dir(&app, &parts.headers)?;
        let name = checked_name(&name)?.to_owned();
        let expected = expected_rev(&parts.headers)?;
        check_space(&app, &space, &parts.headers).await?;
        Ok((space, name, expected))
    }
    .await;
    let (space, name, expected) = match checked {
        Ok(checked) => checked,
        Err(error) => return refuse(body, error).await.into_response(),
    };
    let _upload = app.uploads.acquire().await.expect("never closed");
    let headers = parts.headers.clone();
    // the extractor applies the limit set with DefaultBodyLimit
    let body = match timeout(UPLOAD_TIME, Bytes::from_request(Request::from_parts(parts, body), &())).await {
        Ok(Ok(body)) => body,
        Ok(Err(rejection)) => return rejection.into_response(),
        Err(_) => return ApiError::new(StatusCode::REQUEST_TIMEOUT, "the upload took too long").into_response(),
    };
    store(app.clone(), space, name, expected, headers, body).await.into_response()
}

async fn store(app: Shared, space: PathBuf, name: String, expected: Option<u64>, headers: HeaderMap, body: Bytes) -> ApiResult<Response> {
    let content_type = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("application/octet-stream").to_owned();
    let guard = app.write.clone().lock_owned().await;
    // again under the lock: another upload may have taken the last place meanwhile
    check_space(&app, &space, &headers).await?;

    let item = space.join("items").join(&name);
    let current = read_meta(&item).await?;
    let current_rev = current.as_ref().map_or(0, |m| m.rev);
    if let Some(expected) = expected {
        if expected != current_rev {
            let mut response = ApiError(
                StatusCode::CONFLICT,
                serde_json::json!({ "error": "conflict: the item changed since", "rev": current_rev, "updated": current.as_ref().map(|m| m.updated) }),
            )
            .into_response();
            response.headers_mut().insert(header::ETAG, etag(current_rev));
            return Ok(response);
        }
    }

    let rev = current_rev + 1;
    let (app_for_room, space_for_room, item_for_room, size) = (app.clone(), space.clone(), item.clone(), body.len() as u64);
    let room = tokio::task::spawn_blocking(move || make_room(&space_for_room, &item_for_room, rev, size, &app_for_room.config))
        .await
        .map_err(|_| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "write failed"))?;
    let Some(remove) = room else {
        return Err(ApiError::new(StatusCode::INSUFFICIENT_STORAGE, "the space is full; delete items or raise SYNC_MAX_SPACE_MB"));
    };

    let meta = Meta { rev, size: body.len() as u64, sha256: hex::encode(sha256(&body)), updated: now_ms(), content_type };
    let saved = meta.clone();
    let new_item = current.is_none();
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        let _guard = guard;
        let revs = item.join("revs");
        std::fs::create_dir_all(&revs)?;
        write_atomic(&revs.join(format!("{}.bin", saved.rev)), &body)?;
        // the meta file is what makes the new revision current
        write_atomic(&item.join("meta.json"), &serde_json::to_vec(&saved).map_err(|e| std::io::Error::other(e.to_string()))?)?;
        if new_item {
            // the folders made for it: items, the space, spaces
            item.ancestors().skip(1).take(3).for_each(sync_dir);
        }
        for old in remove {
            let _ = std::fs::remove_file(old);
        }
        Ok(())
    })
    .await
    .map_err(|_| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "write failed"))??;

    let status = if current.is_some() { StatusCode::OK } else { StatusCode::CREATED };
    Ok((status, item_headers(&meta), Json(meta)).into_response())
}

/// removes an item with its history; also needs the revision it was looked at
async fn delete_item(State(app): State<Shared>, Path(name): Path<String>, headers: HeaderMap) -> ApiResult<StatusCode> {
    let item = space_dir(&app, &headers)?.join("items").join(checked_name(&name)?);
    let expected = expected_rev(&headers)?;
    let guard = app.write.clone().lock_owned().await;
    let meta = read_meta(&item).await?.ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "no such item"))?;
    if expected.is_some_and(|e| e != meta.rev) {
        return Err(ApiError(StatusCode::CONFLICT, serde_json::json!({ "error": "conflict: the item changed since", "rev": meta.rev })));
    }
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        std::fs::remove_dir_all(&item)
    })
    .await
    .map_err(|_| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "delete failed"))??;
    Ok(StatusCode::NO_CONTENT)
}

/// the kept revisions, newest first
async fn history(State(app): State<Shared>, Path(name): Path<String>, headers: HeaderMap) -> ApiResult<Json<Vec<serde_json::Value>>> {
    let revs = space_dir(&app, &headers)?.join("items").join(checked_name(&name)?).join("revs");
    let mut out = Vec::new();
    let mut entries = match tokio::fs::read_dir(&revs).await {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(ApiError::new(StatusCode::NOT_FOUND, "no such item")),
        Err(e) => return Err(e.into()),
    };
    while let Some(entry) = entries.next_entry().await? {
        let Some(rev) = entry.file_name().to_str().and_then(|n| n.strip_suffix(".bin")).and_then(|n| n.parse::<u64>().ok()) else { continue };
        let metadata = entry.metadata().await?;
        let modified = metadata.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_millis() as u64);
        out.push(serde_json::json!({ "rev": rev, "size": metadata.len(), "updated": modified }));
    }
    out.sort_by_key(|v| std::cmp::Reverse(v["rev"].as_u64()));
    Ok(Json(out))
}

async fn history_rev(State(app): State<Shared>, Path((name, rev)): Path<(String, u64)>, headers: HeaderMap) -> ApiResult<Response> {
    let path = space_dir(&app, &headers)?.join("items").join(checked_name(&name)?).join("revs").join(format!("{rev}.bin"));
    match tokio::fs::read(&path).await {
        Ok(body) => Ok(([(header::ETAG, etag(rev))], body).into_response()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(ApiError::new(StatusCode::NOT_FOUND, "this revision is not kept")),
        Err(e) => Err(e.into()),
    }
}

// ---------------------------------------------------------------------------------------------
// start

fn env_num<T: std::str::FromStr>(name: &str, fallback: T) -> T {
    std::env::var(name).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(fallback)
}

fn config() -> Config {
    let key = std::env::var("SYNC_SERVER_KEY").ok().map(|k| k.trim().to_owned()).filter(|k| !k.is_empty());
    Config {
        data: PathBuf::from(std::env::var("SYNC_DATA").unwrap_or_else(|_| "/data".into())),
        port: env_num("SYNC_PORT", 8080),
        max_item: env_num::<usize>("SYNC_MAX_ITEM_MB", 64) * 1024 * 1024,
        max_space: env_num::<u64>("SYNC_MAX_SPACE_MB", 1024) * 1024 * 1024,
        max_spaces: env_num("SYNC_MAX_SPACES", 100),
        history: env_num("SYNC_HISTORY", 20),
        server_key: key.map(|k| sha256(k.as_bytes())),
    }
}

/// `sync-server healthcheck`: for the container's health check (the image has no curl)
fn healthcheck(port: u16) -> std::process::ExitCode {
    use std::io::{Read, Write};
    let ok = (|| -> std::io::Result<bool> {
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", port))?;
        stream.set_read_timeout(Some(std::time::Duration::from_secs(3)))?;
        stream.write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
        let mut reply = String::new();
        stream.read_to_string(&mut reply)?;
        Ok(reply.starts_with("HTTP/1.1 200"))
    })()
    .unwrap_or(false);
    if ok { std::process::ExitCode::SUCCESS } else { std::process::ExitCode::FAILURE }
}

async fn shutdown() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut signal) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            signal.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! { _ = ctrl_c => {}, _ = term => {} }
}

fn main() -> std::process::ExitCode {
    let config = config();
    if std::env::args().nth(1).as_deref() == Some("healthcheck") {
        return healthcheck(config.port);
    }
    tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("runtime").block_on(serve(config))
}

async fn serve(config: Config) -> std::process::ExitCode {
    if let Err(e) = std::fs::create_dir_all(config.data.join("spaces")) {
        eprintln!("cannot use the data folder {}: {e}", config.data.display());
        return std::process::ExitCode::FAILURE;
    }
    println!(
        "sync-server {} on port {}, data in {}, items up to {} MB, spaces up to {} MB, {} revisions kept, server key {}",
        env!("CARGO_PKG_VERSION"),
        config.port,
        config.data.display(),
        config.max_item / 1024 / 1024,
        config.max_space / 1024 / 1024,
        config.history,
        if config.server_key.is_some() { "required for new spaces" } else { "not set" },
    );
    let port = config.port;
    let max_item = config.max_item;
    let app = Arc::new(App { config, write: Arc::default(), uploads: Semaphore::new(MAX_UPLOADS) });
    // the apps call from their own origins (tauri.localhost, veil.localhost …); there are no
    // cookies, the code travels in a header, so any origin may ask
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods([Method::GET, Method::HEAD, Method::PUT, Method::DELETE, Method::OPTIONS])
        .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE, header::IF_MATCH, header::IF_NONE_MATCH, "x-server-key".parse().unwrap()])
        .expose_headers([header::ETAG, "x-revision".parse().unwrap(), "x-updated".parse().unwrap(), "x-sha256".parse().unwrap()]);
    let router = Router::new()
        .route("/health", get(health))
        .route("/v1/items", get(list))
        .route("/v1/items/{name}", get(get_item).put(put_item).delete(delete_item))
        .route("/v1/items/{name}/history", get(history))
        .route("/v1/items/{name}/history/{rev}", get(history_rev))
        .layer(DefaultBodyLimit::max(max_item))
        .layer(cors)
        .with_state(app);
    let listener = match tokio::net::TcpListener::bind(("0.0.0.0", port)).await {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("cannot listen on port {port}: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    match axum::serve(listener, router).with_graceful_shutdown(shutdown()).await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("server stopped: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CODE: &str = "Bearer 0123456789abcdef01234567";

    /// with no upload slot free, any answer proves that the data was not taken in first
    fn app(slots: usize) -> Shared {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let data = std::env::temp_dir().join(format!("sync-server-test-{}-{n}", std::process::id()));
        std::fs::create_dir_all(data.join("spaces")).unwrap();
        let config = Config { data, port: 0, max_item: 1024, max_space: 4096, max_spaces: 2, history: 2, server_key: Some(sha256(b"key")) };
        Arc::new(App { config, write: Arc::default(), uploads: Semaphore::new(slots) })
    }

    async fn put(app: &Shared, code: Option<&str>, key: Option<&str>, rev: &str) -> StatusCode {
        let mut request = Request::builder().method(Method::PUT).header(header::IF_MATCH, rev);
        if let Some(code) = code {
            request = request.header(header::AUTHORIZATION, code);
        }
        if let Some(key) = key {
            request = request.header("x-server-key", key);
        }
        put_item(State(app.clone()), Path("item".into()), request.body(Body::from("data")).unwrap()).await.status()
    }

    #[tokio::test]
    async fn refuses_before_the_data_is_taken_in() {
        let app = app(0);
        assert_eq!(put(&app, None, None, "\"0\"").await, StatusCode::UNAUTHORIZED);
        assert_eq!(put(&app, Some("Bearer short"), Some("key"), "\"0\"").await, StatusCode::UNAUTHORIZED);
        // any code is long enough, but the space does not exist
        assert_eq!(put(&app, Some(CODE), None, "\"0\"").await, StatusCode::FORBIDDEN);
        assert_eq!(put(&app, Some(CODE), Some("wrong"), "\"0\"").await, StatusCode::FORBIDDEN);
        assert_eq!(put(&app, Some(CODE), Some("key"), "x").await, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn stores_and_detects_conflicts() {
        let app = app(1);
        assert_eq!(put(&app, Some(CODE), Some("key"), "\"0\"").await, StatusCode::CREATED);
        // the space exists now: its code is enough
        assert_eq!(put(&app, Some(CODE), None, "\"1\"").await, StatusCode::OK);
        assert_eq!(put(&app, Some(CODE), None, "\"1\"").await, StatusCode::CONFLICT);
    }

    async fn save(app: &Shared, name: &str, expected: u64, size: usize) -> StatusCode {
        let headers = HeaderMap::from_iter([(header::HeaderName::from_static("x-server-key"), HeaderValue::from_static("key"))]);
        let space = app.config.data.join("spaces").join("test");
        store(app.clone(), space, name.into(), Some(expected), headers, Bytes::from(vec![b'x'; size])).await.into_response().status()
    }

    #[tokio::test]
    async fn a_full_space_counts_what_the_upload_replaces() {
        // room for 4096 bytes, two revisions kept
        let app = app(1);
        assert_eq!(save(&app, "a", 0, 1500).await, StatusCode::CREATED);
        assert_eq!(save(&app, "a", 1, 1500).await, StatusCode::OK);
        // the third takes the place of the first
        assert_eq!(save(&app, "a", 2, 1500).await, StatusCode::OK);
        // another item replaces nothing, and nothing kept is given up for it
        assert_eq!(save(&app, "b", 0, 1500).await, StatusCode::INSUFFICIENT_STORAGE);
        let revs = app.config.data.join("spaces/test/items/a/revs");
        assert!(!revs.join("1.bin").exists() && revs.join("2.bin").exists() && revs.join("3.bin").exists());
    }

    /// makes a stored revision look older
    fn age(app: &Shared, name: &str, rev: u64, time: SystemTime) {
        let path = app.config.data.join(format!("spaces/test/items/{name}/revs/{rev}.bin"));
        std::fs::File::options().write(true).open(path).unwrap().set_modified(time).unwrap();
    }

    fn kept(app: &Shared, name: &str) -> Vec<u64> {
        let revs = app.config.data.join(format!("spaces/test/items/{name}/revs"));
        let names = std::fs::read_dir(revs).unwrap().flatten().map(|e| e.file_name().into_string().unwrap());
        let mut revs: Vec<u64> = names.map(|n| n.strip_suffix(".bin").unwrap().parse().unwrap()).collect();
        revs.sort_unstable();
        revs
    }

    #[test]
    fn older_revisions_thin_out() {
        let dir = std::env::temp_dir().join(format!("sync-server-sift-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // noon, so that hours and days are easy to count
        let now = UNIX_EPOCH + DAY * 20_000 + HOUR * 12;
        let minutes = |m: u64| Duration::from_secs(m * 60);
        // the age of revisions 1 to 11
        let ages = [
            DAY * 31,                      // too old
            DAY * 3 + HOUR * 2,            // not the last of its day
            DAY * 3 + HOUR,
            DAY * 2,
            HOUR * 20 + minutes(20),       // yesterday, not the last of its hour
            HOUR * 20 + minutes(10),
            HOUR * 5 + minutes(30),
            minutes(50),                   // the same hour as the next, which is among the newest
            minutes(40),
            minutes(20),
            minutes(10),
        ];
        for (rev, age) in (1..).zip(ages) {
            let path = dir.join(format!("{rev}.bin"));
            std::fs::write(&path, "x").unwrap();
            std::fs::File::options().write(true).open(path).unwrap().set_modified(now - age).unwrap();
        }
        let names = |old: Vec<Old>| old.iter().map(|o| o.path.file_stem().unwrap().to_str().unwrap().parse().unwrap()).collect::<Vec<u64>>();
        let (outdated, extra) = sift(&dir, Some(12), now, 4);
        assert_eq!((names(outdated), names(extra)), (vec![8, 5, 2, 1], vec![7, 6, 4, 3]));
        // nothing new comes: one more of the newest
        let (outdated, _) = sift(&dir, None, now, 4);
        assert_eq!(names(outdated), [5, 2, 1]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_full_space_gives_up_the_oldest_beyond_the_newest() {
        // room for 4096 bytes, two revisions kept in any case
        let app = app(1);
        let now = SystemTime::now();
        for (name, days) in [("a", 5), ("b", 9)] {
            assert_eq!(save(&app, name, 0, 600).await, StatusCode::CREATED);
            age(&app, name, 1, now - DAY * days);
            assert_eq!(save(&app, name, 1, 600).await, StatusCode::OK);
            assert_eq!(save(&app, name, 2, 600).await, StatusCode::OK);
        }
        assert_eq!((kept(&app, "a"), kept(&app, "b")), (vec![1, 2, 3], vec![1, 2, 3]));
        // the oldest is one of the other item
        assert_eq!(save(&app, "c", 0, 600).await, StatusCode::CREATED);
        assert_eq!((kept(&app, "a"), kept(&app, "b")), (vec![1, 2, 3], vec![2, 3]));
        // giving up all of them would not be enough, so nothing goes
        assert_eq!(save(&app, "d", 0, 1200).await, StatusCode::INSUFFICIENT_STORAGE);
        assert_eq!(kept(&app, "a"), [1, 2, 3]);
    }

    #[tokio::test]
    async fn a_dropped_upload_keeps_the_lock_until_it_is_written() {
        let mut app = app(1);
        Arc::get_mut(&mut app).unwrap().config.max_space = 1 << 30;
        let revs = app.config.data.join("spaces/test/items/a/revs");
        let task = tokio::spawn({
            let app = app.clone();
            async move { save(&app, "a", 0, 64 << 20).await }
        });
        // the client hangs up while the data is being written
        while !revs.exists() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let _guard = app.write.lock().await;
        assert!(revs.with_file_name("meta.json").exists());
        std::fs::remove_dir_all(&app.config.data).unwrap();
    }

    #[test]
    fn the_answer_names_the_content() {
        let meta = Meta { rev: 3, size: 1, sha256: "ab".into(), updated: 0, content_type: "application/json".into() };
        assert_eq!(item_headers(&meta)["x-sha256"], "ab");
    }
}
