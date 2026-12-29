// Desktop side of the editor: file access and the heavy raster work. The frontend holds all editing
// logic and reaches this through its platform adapter, so a web build can swap it out.
mod archive;
mod coast;
mod heightmap;
mod koppen;
mod raster;
mod rivers;
mod satellite;
mod tiles;
mod vault;
#[cfg(test)]
mod probe_tests;

use heightmap::{Heightmap, ImportOptions, ImportReport, TerrainMeta};
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use tauri::{Emitter, Manager, State};
use tauri_plugin_fs::{FilePath, FsExt};
use tauri_plugin_opener::OpenerExt;

/// whether this build can update itself: only builds made with the update key's public half
/// (the release workflow) can check a download's signature
fn updater_configured(config: &tauri::Config) -> bool {
    cfg!(desktop)
        && config
            .plugins
            .0
            .get("updater")
            .and_then(|u| u.get("pubkey"))
            .and_then(|k| k.as_str())
            .is_some_and(|k| !k.trim().is_empty())
}

#[tauri::command]
fn updater_ready(app: tauri::AppHandle) -> bool {
    updater_configured(app.config())
}

struct AppState {
    cache_root: PathBuf,
    /// the crash copy of the open project; app data, not the cache, so the system never empties it.
    /// None while another instance holds it: that session is still running, not crashed.
    recovery: Option<PathBuf>,
    /// held open for the whole run; the system lets go of the lock when the process ends, crash included
    _recovery_lock: Option<std::fs::File>,
    terrain: Mutex<Option<Arc<Heightmap>>>,
    /// files the user picked (city plans, textures) that the page may load through the protocol
    files: Mutex<HashMap<String, PathBuf>>,
}

#[derive(serde::Serialize, Clone)]
struct Progress {
    stage: String,
    fraction: f32,
}

fn emit_progress(handle: &tauri::AppHandle) -> impl Fn(&str, f32) + '_ {
    move |stage: &str, fraction: f32| {
        let _ = handle.emit("progress", Progress { stage: stage.into(), fraction });
    }
}

/// A path the user picked. On Android the file dialogs hand out content:// URIs, which only the fs
/// plugin can open; on the desktop this is a plain path.
fn user_path(path: &str) -> FilePath {
    path.parse().unwrap_or_else(|never| match never {})
}

fn read_user(app: &tauri::AppHandle, path: &str) -> Result<Vec<u8>, String> {
    app.fs().read(user_path(path)).map_err(|e| format!("{path}: {e}"))
}

fn write_user(app: &tauri::AppHandle, path: &str, content: &mut dyn std::io::Read) -> Result<(), String> {
    let target = user_path(path);
    if let FilePath::Path(p) = &target {
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
    }
    let mut options = tauri_plugin_fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    let mut file = app.fs().open(target, options).map_err(|e| format!("{path}: {e}"))?;
    std::io::copy(content, &mut file).map_err(|e| format!("{path}: {e}"))?;
    Ok(())
}

/// a scratch file in the cache, removed when dropped
struct Scratch(PathBuf);

impl Scratch {
    fn new(cache_root: &Path, ext: &str) -> Result<Self, String> {
        let dir = cache_root.join("tmp");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
        Ok(Scratch(dir.join(format!("{nanos:x}.{ext}"))))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T, String> + Send + 'static) -> impl std::future::Future<Output = Result<T, String>> {
    async move { tauri::async_runtime::spawn_blocking(f).await.map_err(|e| e.to_string())? }
}

#[tauri::command]
async fn terrain_import(app: tauri::AppHandle, options: serde_json::Value, radius_m: f64) -> Result<ImportReport, String> {
    let options: ImportOptions = serde_json::from_value(options).map_err(|e| e.to_string())?;
    let cache_root = app.state::<AppState>().cache_root.clone();
    let handle = app.clone();
    let (report, map) = blocking(move || {
        let progress = |stage: &str, fraction: f32| {
            let _ = handle.emit("progress", Progress { stage: stage.into(), fraction });
        };
        progress("Datei lesen und prüfen", 0.0);
        let (checks, source, map) = heightmap::run_checks(&options);
        let failed = checks.iter().any(|c| c.status == "error");
        let Some(map) = map.filter(|_| !failed) else {
            return Ok((ImportReport { ok: false, source, checks, meta: None }, None));
        };
        let hash = raster::file_hash(Path::new(&options.path))?;
        let meta = heightmap::build_cache(&map, &options, &hash, radius_m, &cache_root, &progress)?;
        Ok((ImportReport { ok: true, source, checks, meta: Some(meta) }, Some(Arc::new(map))))
    })
    .await?;
    if let Some(map) = map {
        *app.state::<AppState>().terrain.lock().unwrap() = Some(map);
    }
    Ok(report)
}

#[tauri::command]
async fn terrain_open(app: tauri::AppHandle, id: String) -> Result<TerrainMeta, String> {
    let cache_root = app.state::<AppState>().cache_root.clone();
    let (meta, map) = blocking(move || heightmap::load_cached(&cache_root, &id)).await?;
    *app.state::<AppState>().terrain.lock().unwrap() = Some(Arc::new(map));
    Ok(meta)
}

#[tauri::command]
fn terrain_close(state: State<AppState>) {
    *state.terrain.lock().unwrap() = None;
}

#[tauri::command]
fn terrain_heights(state: State<AppState>, points: Vec<[f64; 2]>) -> Vec<Option<f32>> {
    let terrain = state.terrain.lock().unwrap().clone();
    points.iter().map(|p| terrain.as_ref().map(|t| t.sample(p[0], p[1]))).collect()
}

#[tauri::command]
async fn rivers_import(app: tauri::AppHandle, options: serde_json::Value, radius_m: f64) -> Result<rivers::RiverResult, String> {
    let options: rivers::RiverOptions = serde_json::from_value(options).map_err(|e| e.to_string())?;
    let terrain = app.state::<AppState>().terrain.lock().unwrap().clone();
    let handle = app.clone();
    blocking(move || {
        let _ = handle.emit("progress", Progress { stage: "Maske lesen".into(), fraction: 0.05 });
        let (mut values, info) = raster::read_luma(Path::new(&options.path))?;
        let (mut width, mut height) = (info.width, info.height);
        if options.crop_square && width == height {
            let (cropped, w, h) = raster::crop_square_middle(&values, width, height)?;
            values = cropped;
            width = w;
            height = h;
        }
        raster::check_ratio(width, height)?;
        let _ = handle.emit("progress", Progress { stage: "Flusslinien verfolgen".into(), fraction: 0.4 });
        let result = rivers::extract(&values, width, height, &options, terrain.as_deref(), radius_m / 1000.0)?;
        let _ = handle.emit("progress", Progress { stage: "Fertig".into(), fraction: 1.0 });
        Ok(result)
    })
    .await
}

#[tauri::command]
async fn koppen_import(app: tauri::AppHandle, options: serde_json::Value) -> Result<koppen::KoppenMeta, String> {
    let options: koppen::KoppenOptions = serde_json::from_value(options).map_err(|e| e.to_string())?;
    let terrain = app.state::<AppState>().terrain.lock().unwrap().clone();
    let cache_root = app.state::<AppState>().cache_root.clone();
    let handle = app.clone();
    blocking(move || {
        let _ = handle.emit("progress", Progress { stage: "Klimakarte einlesen".into(), fraction: 0.1 });
        let meta = koppen::import(&options, terrain.as_deref(), &cache_root)?;
        let _ = handle.emit("progress", Progress { stage: "Fertig".into(), fraction: 1.0 });
        Ok(meta)
    })
    .await
}

#[tauri::command]
async fn koppen_histogram(path: String) -> Result<Vec<(String, f32)>, String> {
    blocking(move || koppen::histogram(Path::new(&path), 48)).await
}

#[tauri::command]
fn vault_list(root: String) -> Result<Vec<vault::VaultNote>, String> {
    vault::list(&root)
}

#[tauri::command]
fn vault_read(root: String, path: String) -> Result<String, String> {
    vault::read(&root, &path)
}

#[tauri::command]
fn vault_write(root: String, path: String, text: String) -> Result<(), String> {
    vault::write(&root, &path, &text)
}

#[tauri::command]
fn read_text(app: tauri::AppHandle, path: String) -> Result<String, String> {
    String::from_utf8(read_user(&app, &path)?).map_err(|e| format!("{path}: {e}"))
}

#[tauri::command]
fn write_text(app: tauri::AppHandle, path: String, content: String) -> Result<(), String> {
    write_user(&app, &path, &mut content.as_bytes())
}

/// binary data the page made (globe pictures and animations); the bytes come as the raw request
/// body, the target in a header
#[tauri::command]
fn write_binary(app: tauri::AppHandle, request: tauri::ipc::Request<'_>) -> Result<(), String> {
    let tauri::ipc::InvokeBody::Raw(data) = request.body() else { return Err("Keine Binärdaten erhalten.".into()) };
    let header = request.headers().get("path").and_then(|v| v.to_str().ok()).ok_or("Kein Zielpfad angegeben.")?;
    let path = percent_encoding::percent_decode_str(header).decode_utf8().map_err(|e| e.to_string())?;
    write_user(&app, &path, &mut data.as_slice())
}

/// Replaces the crash copy: written beside it, flushed to the disk, then renamed over it, so a
/// crash in the middle leaves the previous copy intact. The text comes as the raw request body.
#[tauri::command]
fn recovery_write(state: State<'_, AppState>, request: tauri::ipc::Request<'_>) -> Result<(), String> {
    use std::io::Write;
    let tauri::ipc::InvokeBody::Raw(data) = request.body() else { return Err("Keine Daten erhalten.".into()) };
    let Some(target) = &state.recovery else { return Ok(()) };
    let temp = target.with_extension("tmp");
    let mut file = std::fs::File::create(&temp).map_err(|e| e.to_string())?;
    file.write_all(data).map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())?;
    drop(file);
    std::fs::rename(&temp, target).map_err(|e| e.to_string())
}

#[tauri::command]
fn recovery_read(state: State<'_, AppState>) -> Option<String> {
    std::fs::read_to_string(state.recovery.as_ref()?).ok()
}

#[tauri::command]
fn recovery_clear(state: State<'_, AppState>) -> Result<(), String> {
    let Some(target) = &state.recovery else { return Ok(()) };
    match std::fs::remove_file(target) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
        _ => Ok(()),
    }
}

#[tauri::command]
async fn satellite_import(app: tauri::AppHandle, options: serde_json::Value) -> Result<satellite::SatelliteMeta, String> {
    let options: satellite::SatelliteOptions = serde_json::from_value(options).map_err(|e| e.to_string())?;
    let cache_root = app.state::<AppState>().cache_root.clone();
    blocking(move || satellite::import(&options, &cache_root, &emit_progress(&app))).await
}

/// Writes a .veilmap archive. It is built in the cache first, so a content:// target on Android
/// (not seekable) and an interrupted save never leave half a file behind.
#[tauri::command]
async fn archive_save(app: tauri::AppHandle, path: String, options: serde_json::Value) -> Result<archive::SaveReport, String> {
    let options: archive::SaveOptions = serde_json::from_value(options).map_err(|e| e.to_string())?;
    let cache_root = app.state::<AppState>().cache_root.clone();
    blocking(move || {
        let scratch = Scratch::new(&cache_root, "veilmap")?;
        let report = archive::write(&options, &cache_root, &scratch.0, &emit_progress(&app))?;
        let mut file = std::fs::File::open(&scratch.0).map_err(|e| e.to_string())?;
        write_user(&app, &path, &mut file)?;
        Ok(report)
    })
    .await
}

/// Opens a project: a .veil as text, a .veilmap unpacked into the cache. Told apart by content,
/// since a content:// URI has no file name to go by.
#[tauri::command]
async fn project_open(app: tauri::AppHandle, path: String) -> Result<archive::Opened, String> {
    let cache_root = app.state::<AppState>().cache_root.clone();
    blocking(move || {
        let progress = emit_progress(&app);
        match user_path(&path) {
            FilePath::Path(local) => archive::open(&local, &cache_root, &progress),
            FilePath::Url(_) => {
                let scratch = Scratch::new(&cache_root, "open")?;
                let mut options = tauri_plugin_fs::OpenOptions::new();
                options.read(true);
                let mut source = app.fs().open(user_path(&path), options).map_err(|e| format!("{path}: {e}"))?;
                let mut copy = std::fs::File::create(&scratch.0).map_err(|e| e.to_string())?;
                std::io::copy(&mut source, &mut copy).map_err(|e| e.to_string())?;
                drop(copy);
                archive::open(&scratch.0, &cache_root, &progress)
            }
        }
    })
    .await
}

/// A path to another computer (`\\server\share`) or a device. The files a project names are looked for
/// on this computer only; a share with a drive letter is a path like any other.
fn is_network_path(path: &str) -> bool {
    let path = path.trim_start().replace('/', "\\");
    path.starts_with("\\\\") || path.starts_with("\\??\\")
}

fn check_local(path: &str) -> Result<(), String> {
    if is_network_path(path) {
        return Err(format!("Netzwerkpfade werden nicht geöffnet, bitte über einen Laufwerksbuchstaben verknüpfen: {path}"));
    }
    Ok(())
}

/// what a city plan may be, as in the page's file dialog
fn is_plan(path: &Path) -> bool {
    let extension = path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase();
    ["png", "jpg", "jpeg", "webp", "svg", "pdf", "html"].contains(&extension.as_str())
}

#[tauri::command]
fn file_exists(path: String) -> bool {
    !is_network_path(&path) && matches!(user_path(&path), FilePath::Path(p) if p.exists())
}

/// lets the page load a file the user picked, by a token instead of its path
#[tauri::command]
fn register_file(state: State<AppState>, path: String) -> Result<String, String> {
    check_local(&path)?;
    if !Path::new(&path).is_file() {
        return Err(format!("Datei nicht gefunden: {path}"));
    }
    let token = blake3::hash(path.as_bytes()).to_hex()[..16].to_string();
    state.files.lock().unwrap().insert(token.clone(), PathBuf::from(path));
    Ok(token)
}

#[tauri::command]
fn open_external(app: tauri::AppHandle, url: String) -> Result<(), String> {
    let allowed = ["obsidian://", "https://", "http://"];
    if !allowed.iter().any(|p| url.starts_with(p)) {
        return Err("Nur Obsidian- und Web-Links werden geöffnet.".into());
    }
    app.opener().open_url(url, None::<&str>).map_err(|e| e.to_string())
}

#[tauri::command]
fn open_file(app: tauri::AppHandle, path: String) -> Result<(), String> {
    check_local(&path)?;
    if !is_plan(Path::new(&path)) {
        return Err(format!("Nur Bilder, PDF und HTML werden geöffnet: {path}"));
    }
    if !Path::new(&path).is_file() {
        return Err(format!("Datei nicht gefunden: {path}"));
    }
    app.opener().open_path(path, None::<&str>).map_err(|e| e.to_string())
}

fn content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref() {
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("svg") => "image/svg+xml",
        Some("json") => "application/json",
        _ => "application/octet-stream",
    }
}

fn serve(state: &AppState, uri_path: &str) -> Option<PathBuf> {
    let decoded = uri_path.trim_start_matches('/');
    if let Some(rest) = decoded.strip_prefix("cache/") {
        let relative = PathBuf::from(rest);
        if relative.components().any(|c| !matches!(c, Component::Normal(_))) {
            return None;
        }
        return Some(state.cache_root.join(relative));
    }
    if let Some(token) = decoded.strip_prefix("file/") {
        return state.files.lock().unwrap().get(token).cloned();
    }
    None
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_opener::init())
        .register_uri_scheme_protocol("veil", |context, request| {
            let state = context.app_handle().state::<AppState>();
            let response = tauri::http::Response::builder().header("Access-Control-Allow-Origin", "*");
            match serve(&state, request.uri().path()).and_then(|p| std::fs::read(&p).ok().map(|b| (p, b))) {
                Some((path, bytes)) => response
                    .header("Content-Type", content_type(&path))
                    .header("Cache-Control", "max-age=31536000")
                    .body(bytes)
                    .unwrap(),
                None => response.status(404).body(Vec::new()).unwrap(),
            }
        })
        .setup(|app| {
            // Android may empty the cache folder when storage runs low; terrain unpacked from an
            // archive has no source file to be rebuilt from there, so it lives with the app data
            let cache_root = if cfg!(mobile) { app.path().app_local_data_dir()?.join("cache") } else { app.path().app_cache_dir()? };
            std::fs::create_dir_all(&cache_root)?;
            let recovery_dir = app.path().app_local_data_dir()?.join("recovery");
            std::fs::create_dir_all(&recovery_dir)?;
            // the first instance owns the crash copy; a second one leaves it alone
            let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(recovery_dir.join("lock"))?;
            let (recovery, _recovery_lock) = match lock.try_lock() {
                Ok(()) => (Some(recovery_dir.join("project.json")), Some(lock)),
                Err(_) => (None, None),
            };
            app.manage(AppState { cache_root, recovery, _recovery_lock, terrain: Mutex::new(None), files: Mutex::new(HashMap::new()) });
            #[cfg(desktop)]
            {
                app.handle().plugin(tauri_plugin_process::init())?;
                if updater_configured(app.config()) {
                    app.handle().plugin(tauri_plugin_updater::Builder::new().build())?;
                }
            }
            if cfg!(debug_assertions) {
                app.handle().plugin(tauri_plugin_log::Builder::default().level(log::LevelFilter::Info).build())?;
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            terrain_import,
            terrain_open,
            terrain_close,
            terrain_heights,
            rivers_import,
            koppen_import,
            koppen_histogram,
            vault_list,
            vault_read,
            vault_write,
            read_text,
            write_text,
            write_binary,
            recovery_write,
            recovery_read,
            recovery_clear,
            satellite_import,
            archive_save,
            project_open,
            file_exists,
            register_file,
            open_external,
            updater_ready,
            open_file
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_paths_are_told_apart() {
        for path in ["\\\\server\\share\\a.png", "//server/share/a.png", "\\/server/a.png", " \\\\server\\a", "\\\\?\\UNC\\server\\a", "\\??\\UNC\\server\\a"] {
            assert!(is_network_path(path), "{path}");
        }
        for path in ["C:\\Karten\\a.png", "Z:/Karten/a.png", "/home/a.png", "a.png", ""] {
            assert!(!is_network_path(path), "{path}");
        }
    }

    #[test]
    fn city_plans_are_pictures_and_documents() {
        for path in ["C:/a/plan.PNG", "plan.jpeg", "plan.svg", "plan.pdf", "plan.html"] {
            assert!(is_plan(Path::new(path)), "{path}");
        }
        for path in ["plan.exe", "plan.pdf.lnk", "plan", "plan.bat", ".png", "plan.png/x"] {
            assert!(!is_plan(Path::new(path)), "{path}");
        }
    }
}
