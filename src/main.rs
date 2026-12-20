mod ocr;
mod writer;

use axum::{
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, Path as AxumPath, Query, Request, State},
    http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use tokio_util::io::ReaderStream;
use exif::{Exif, In, Rational, Reader, Tag, Value};
use ocr::{normalize_vi, OcrCache};
use writer::{
    censor_video_copy, copy_file_to_clipboard, inspect_video_metadata, is_exiftool_available,
    is_supported_video, restrict_private_file_permissions, strip_metadata_copy,
    strip_video_metadata_copy_with_options, write_metadata_copy, MetadataPatch, VideoCensorRegion,
    VideoMetadataSummary,
};
use serde::{Deserialize, Serialize};
use std::env;
use std::fmt::Write as FmtWrite;
use std::fs::{self, File};
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};
use walkdir::WalkDir;

const INDEX_HTML: &str = include_str!("../web/index.html");
const VENDOR_TAILWIND_JS: &str = include_str!("../web/vendor/tailwind.js");
const VENDOR_LEAFLET_CSS: &str = include_str!("../web/vendor/leaflet.css");
const VENDOR_LEAFLET_JS: &str = include_str!("../web/vendor/leaflet.js");
const VENDOR_LUCIDE_JS: &str = include_str!("../web/vendor/lucide.min.js");
const TOKEN_PLACEHOLDER: &str = "__EXIF_MAP_TOKEN__";
const CSP_NONCE_PLACEHOLDER: &str = "__EXIF_MAP_CSP_NONCE__";
const UI_SESSION_COOKIE_NAME: &str = "exif_map_ui";
const MEDIA_SESSION_COOKIE_NAME: &str = "exif_map_session";
const BOOT_SECRET_TTL: Duration = Duration::from_secs(120);
const SESSION_COOKIE_MAX_AGE_SECS: u64 = 60 * 60;
const VIDEO_TRUNCATION_COUNT_BUDGET: Duration = Duration::from_secs(5);
const CLIPBOARD_TEMP_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
// Giới hạn tài nguyên quét thư mục mặc định chống treo CPU/RAM trên thư mục quá lớn (đổi được qua biến môi trường).
const DEFAULT_MAX_SCAN_FILES: usize = 10_000;
const DEFAULT_MAX_SCAN_VIDEOS: usize = 2_000;
const DEFAULT_MAX_SCAN_DEPTH: usize = 16;
const DEFAULT_MAX_IMAGE_BYTES: u64 = 128 * 1024 * 1024;
// Cache OCR mặc định chỉ nằm trên RAM; khi bật lưu đĩa sẽ dùng ocr::default_encrypted_cache_path() (ChaCha20-Poly1305).
const OCR_FLUSH_MAX_PENDING: usize = 25;
const OCR_FLUSH_INTERVAL: Duration = Duration::from_secs(5);
static COPY_SEQ: AtomicU64 = AtomicU64::new(1);

const SUPPORTED_EXTS: &[&str] = &[
    "jpg", "jpeg", "tif", "tiff", "heic", "heif", "png", "webp", "avif",
];

#[derive(Clone, Copy, Debug)]
struct ScanLimits {
    max_files: usize,
    max_depth: usize,
    max_image_bytes: u64,
}

impl ScanLimits {
    fn from_env() -> Self {
        let max_files = env::var("EXIF_MAP_MAX_SCAN_FILES")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(DEFAULT_MAX_SCAN_FILES);
        let max_depth = env::var("EXIF_MAP_MAX_SCAN_DEPTH")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(DEFAULT_MAX_SCAN_DEPTH);
        let max_image_bytes = env::var("EXIF_MAP_MAX_IMAGE_BYTES")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(DEFAULT_MAX_IMAGE_BYTES);
        Self {
            max_files,
            max_depth,
            max_image_bytes,
        }
    }
}

struct CollectImagesOutcome {
    paths: Vec<PathBuf>,
    truncated: bool,
    skipped_oversize: usize,
}

struct AtomicFlagResetGuard {
    flag: Arc<AtomicBool>,
}

impl Drop for AtomicFlagResetGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Release);
    }
}

#[derive(Debug, PartialEq, Eq)]
enum BootConsumeOutcome {
    Valid,
    Invalid,
    AlreadyUsed,
    Expired,
}

struct BootStateInner {
    secret: String,
    issued_at: Instant,
    used: bool,
}

#[derive(Clone)]
struct BootState {
    inner: Arc<Mutex<BootStateInner>>,
}

impl BootState {
    fn new(secret: String) -> Self {
        Self {
            inner: Arc::new(Mutex::new(BootStateInner {
                secret,
                issued_at: Instant::now(),
                used: false,
            })),
        }
    }

    fn current_secret(&self) -> String {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.secret.clone()
    }

    fn reset_clock(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.issued_at = Instant::now();
    }

    fn reissue(&self) -> String {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let next = generate_random_token();
        guard.secret = next.clone();
        guard.issued_at = Instant::now();
        guard.used = false;
        next
    }

    fn try_consume(&self, provided: Option<&str>, ttl: Duration) -> BootConsumeOutcome {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let matches = provided
            .map(|b| constant_time_eq(b.as_bytes(), guard.secret.as_bytes()))
            .unwrap_or(false);
        if !matches {
            return BootConsumeOutcome::Invalid;
        }
        if guard.issued_at.elapsed() > ttl {
            return BootConsumeOutcome::Expired;
        }
        if guard.used {
            return BootConsumeOutcome::AlreadyUsed;
        }
        guard.used = true;
        BootConsumeOutcome::Valid
    }
}

#[derive(Clone)]
struct SecurityConfig {
    port: u16,
    token: String,
    boot: BootState,
    ui_cookie_token: String,
    media_cookie_token: String,
    csp_nonce: String,
}

#[derive(Clone)]
struct IndexedVideo {
    id: String,
    filename: String,
    disk_path: PathBuf,
}

#[derive(Clone)]
struct AppState {
    photos: Arc<RwLock<Vec<IndexedPhoto>>>,
    videos: Arc<RwLock<Vec<IndexedVideo>>>,
    ocr_progress: Arc<RwLock<OcrProgress>>,
    ocr_cache: Arc<RwLock<OcrCache>>,
    ocr_persist_disk: Arc<AtomicBool>,
    ocr_cache_generation: Arc<AtomicU64>,
    ocr_run_generation: Arc<AtomicU64>,
    scan_in_progress: Arc<AtomicBool>,
    ocr_disk_lock: Arc<Mutex<()>>,
    ocr_cache_path: Option<PathBuf>,
    last_scanned_dir: Arc<RwLock<Option<PathBuf>>>,
    allowed_root: Option<PathBuf>,
    clipboard_temp_dir: PathBuf,
    security: SecurityConfig,
}

impl AppState {
    #[allow(dead_code)]
    fn new(port: u16, token: String) -> Self {
        Self::new_with_ocr_persist(port, token, false)
    }

    fn new_with_ocr_persist(port: u16, token: String, persist_disk: bool) -> Self {
        let boot_secret = generate_random_token();
        let csp_nonce = generate_random_token();
        let ui_cookie_token = generate_random_token();
        let media_cookie_token = generate_random_token();
        // Sinh hậu tố ngẫu nhiên độc lập (không tái sử dụng csp_nonce xuất hiện trong HTML)
        let clip_rand = generate_random_token();
        let rand_suffix = &clip_rand[..16.min(clip_rand.len())];
        let clipboard_temp_dir =
            env::temp_dir().join(format!("exif_map_clip_{}_{}", process::id(), rand_suffix));
        Self {
            photos: Arc::new(RwLock::new(Vec::new())),
            videos: Arc::new(RwLock::new(Vec::new())),
            ocr_progress: Arc::new(RwLock::new(OcrProgress::default())),
            ocr_cache: Arc::new(RwLock::new(OcrCache::default())),
            ocr_persist_disk: Arc::new(AtomicBool::new(persist_disk)),
            ocr_cache_generation: Arc::new(AtomicU64::new(0)),
            ocr_run_generation: Arc::new(AtomicU64::new(0)),
            scan_in_progress: Arc::new(AtomicBool::new(false)),
            ocr_disk_lock: Arc::new(Mutex::new(())),
            ocr_cache_path: None,
            last_scanned_dir: Arc::new(RwLock::new(None)),
            allowed_root: None,
            clipboard_temp_dir,
            security: SecurityConfig {
                port,
                token,
                boot: BootState::new(boot_secret),
                ui_cookie_token,
                media_cookie_token,
                csp_nonce,
            },
        }
    }

    fn with_allowed_root(mut self, root: Option<PathBuf>) -> Self {
        self.allowed_root = root;
        self
    }

    fn ensure_within_allowed_root(&self, canonical_target: &Path) -> Result<(), String> {
        ensure_path_within_root(canonical_target, self.allowed_root.as_deref())
    }

    #[allow(dead_code)]
    fn with_ocr_cache_path(mut self, path: PathBuf) -> Self {
        self.ocr_cache_path = Some(path);
        self
    }

    fn resolve_ocr_cache_path(&self) -> Result<PathBuf, String> {
        match &self.ocr_cache_path {
            Some(p) => Ok(p.clone()),
            None => ocr::default_encrypted_cache_path(),
        }
    }
}

/// Đẩy các kết quả OCR mới vào RAM (và lưu đĩa mã hóa nếu đang bật) CHỈ KHI thế hệ cache chưa đổi.
/// Nếu người dùng đã bấm "Xóa cache" trong lúc OCR đang chạy, `generation` tăng lên -> bỏ qua toàn bộ
/// để dữ liệu đã xóa không bao giờ quay trở lại trên RAM hay ổ cứng.
fn flush_ocr_entries_if_generation_matches(
    state: &AppState,
    start_gen: u64,
    pending: &mut Vec<(PathBuf, String)>,
) -> bool {
    if pending.is_empty() {
        return state.ocr_cache_generation.load(Ordering::Acquire) == start_gen;
    }

    let _disk_guard = state
        .ocr_disk_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    if state.ocr_cache_generation.load(Ordering::Acquire) != start_gen {
        pending.clear();
        return false;
    }

    let batch = std::mem::take(pending);
    let snapshot_to_save = {
        if let Ok(mut shared_cache) = state.ocr_cache.write() {
            for (p, text) in batch {
                shared_cache.insert(&p, text);
            }
            if state.ocr_persist_disk.load(Ordering::Relaxed) {
                Some(shared_cache.clone())
            } else {
                None
            }
        } else {
            None
        }
    };

    if let Some(snapshot) = snapshot_to_save {
        if let Ok(cache_path) = state.resolve_ocr_cache_path() {
            if let Err(err) = snapshot.save_encrypted(&cache_path) {
                eprintln!("⚠️ Không thể lưu cache OCR mã hóa: {err}");
            }
        }
    }

    true
}

#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct OcrProgress {
    running: bool,
    stopped: bool,
    done: usize,
    total: usize,
    from_cache: usize,
    errors: usize,
}

#[derive(Clone)]
struct IndexedPhoto {
    id: String,
    disk_path: PathBuf,
    record: PhotoRecord,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct PhotoRecord {
    id: String,
    filename: String,
    path: String,
    size_bytes: u64,
    thumb_url: String,
    lat: Option<f64>,
    lon: Option<f64>,
    altitude: Option<f64>,
    datetime: Option<String>,
    camera_make: Option<String>,
    camera_model: Option<String>,
    focal_length: Option<String>,
    f_number: Option<String>,
    iso: Option<u32>,
    ocr_text: Option<String>,
    ocr_status: String,
}

#[derive(Deserialize)]
struct ScanRequest {
    folder: String,
}

#[derive(Deserialize)]
struct SearchParams {
    q: Option<String>,
}

#[derive(Serialize)]
struct OcrStatusResponse {
    progress: OcrProgress,
    photos: Vec<PhotoRecord>,
}

#[derive(Serialize)]
struct FeatureCollection {
    #[serde(rename = "type")]
    kind: &'static str,
    features: Vec<Feature>,
}

#[derive(Serialize)]
struct Feature {
    #[serde(rename = "type")]
    kind: &'static str,
    geometry: Geometry,
    properties: Properties,
}

#[derive(Serialize)]
struct Geometry {
    #[serde(rename = "type")]
    kind: &'static str,
    /// Theo chuẩn GeoJSON (RFC 7946): [longitude, latitude] hoặc [longitude, latitude, altitude]
    coordinates: Vec<f64>,
}

#[derive(Clone, Copy, Default, Debug)]
struct GeoJsonOptions {
    include_path: bool,
    include_ocr: bool,
}

#[derive(Serialize)]
struct Properties {
    filename: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    datetime: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    camera_make: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    camera_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    altitude: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ocr_text: Option<String>,
}

/// Sinh token ngẫu nhiên 256-bit (64 ký tự hex) từ nguồn CSPRNG của hệ điều hành.
fn generate_random_token() -> String {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes)
        .expect("Không thể sinh token bảo mật ngẫu nhiên từ hệ điều hành");
    let mut hex = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

/// So sánh 2 chuỗi byte theo thời gian hằng (dành riêng cho token 256-bit độ dài cố định 64 hex).
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff: u8 = if a.len() != b.len() { 1 } else { 0 };
    let max_len = a.len().max(b.len());
    for i in 0..max_len {
        let ba = if i < a.len() { a[i] } else { 0 };
        let bb = if i < b.len() { b[i] } else { 0 };
        diff |= ba ^ bb;
    }
    diff == 0
}

/// Gắn header chống đoán MIME và chống lưu cache cho mọi phản hồi của `/api/*`.
fn apply_api_security_headers(mut resp: Response) -> Response {
    let headers = resp.headers_mut();
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    resp
}

fn is_allowed_local_host(req: &Request, port: u16) -> bool {
    let expected_ip = format!("127.0.0.1:{port}");
    let expected_lh = format!("localhost:{port}");
    req.headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(|h| {
            let lower = h.trim().to_ascii_lowercase();
            lower == expected_ip || lower == expected_lh
        })
        .unwrap_or(false)
}

/// Middleware kiểm tra Host cho trang gốc `/` (ngăn DNS rebinding đọc token phiên từ HTML).
async fn root_host_check_middleware(
    State(sec): State<SecurityConfig>,
    req: Request,
    next: Next,
) -> Response {
    if !is_allowed_local_host(&req, sec.port) {
        return (
            StatusCode::FORBIDDEN,
            [(header::CACHE_CONTROL, "no-store")],
            "Host không hợp lệ (đã chặn DNS rebinding).",
        )
            .into_response();
    }
    next.run(req).await
}

/// Nhận diện các route media tải trực tiếp bởi thẻ `<img>` hoặc `<a download>` của trình duyệt.
/// Từ v0.7.9 KHÔNG còn miễn xác thực: các route này bắt buộc có `X-Exif-Map-Token` HOẶC cookie phiên `HttpOnly; SameSite=Strict`.
fn is_media_direct_get(path: &str) -> bool {
    if let Some(rest) = path.strip_prefix("/api/photo/") {
        return !rest.is_empty() && (!rest.contains('/') || rest.ends_with("/download"));
    }
    if let Some(rest) = path.strip_prefix("/api/video/") {
        return rest.ends_with("/download");
    }
    false
}

/// Kiểm tra đường dẫn đã chuẩn hóa nằm trong thư mục gốc `--root` (nếu có cấu hình).
fn ensure_path_within_root(canonical_target: &Path, allowed_root: Option<&Path>) -> Result<(), String> {
    if let Some(root) = allowed_root {
        if !canonical_target.starts_with(root) {
            return Err(format!(
                "Đường dẫn bị từ chối vì nằm ngoài thư mục gốc cho phép (--root: {}).",
                root.display()
            ));
        }
    }
    Ok(())
}

/// Trích xuất giá trị cookie theo tên chính xác từ `HeaderMap`.
fn extract_cookie_from_headers<'a>(headers: &'a HeaderMap, cookie_name: &str) -> Option<&'a str> {
    for header_val in headers.get_all(header::COOKIE) {
        let Ok(raw) = header_val.to_str() else {
            continue;
        };
        for part in raw.split(';') {
            let Some((k, v)) = part.trim().split_once('=') else {
                continue;
            };
            if k.trim() == cookie_name {
                return Some(v.trim());
            }
        }
    }
    None
}

/// Trích xuất giá trị cookie theo tên chính xác từ các header `Cookie` của yêu cầu HTTP.
fn extract_cookie_value<'a>(req: &'a Request, cookie_name: &str) -> Option<&'a str> {
    extract_cookie_from_headers(req.headers(), cookie_name)
}

/// Middleware bảo vệ toàn bộ route `/api/*` (100% có xác thực phiên, không còn ngoại lệ mở):
///
/// - Kiểm tra `Host` (chống DNS rebinding).
/// - Kiểm tra `Origin` và `Sec-Fetch-Site: cross-site` (chống CSRF).
/// - Mọi API ghi và mọi API JSON GET bắt buộc `X-Exif-Map-Token` (constant-time);
///   riêng GET/HEAD tài nguyên media (`/api/photo/{id}`, `.../download`) chấp nhận `X-Exif-Map-Token`
///   HOẶC cookie phiên `exif_map_session` (`HttpOnly; SameSite=Strict; Path=/api/`) do `/` cấp.
/// - Gắn `X-Content-Type-Options: nosniff` và `Cache-Control: no-store`.
async fn api_security_middleware(
    State(sec): State<SecurityConfig>,
    req: Request,
    next: Next,
) -> Response {
    if !is_allowed_local_host(&req, sec.port) {
        return apply_api_security_headers(
            (
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({ "error": "Host không hợp lệ (đã chặn DNS rebinding)." })),
            )
                .into_response(),
        );
    }

    let allowed_origin_ip = format!("http://127.0.0.1:{}", sec.port);
    let allowed_origin_lh = format!("http://localhost:{}", sec.port);
    if let Some(origin_val) = req.headers().get(header::ORIGIN) {
        let origin_ok = origin_val
            .to_str()
            .ok()
            .map(|o| {
                let lower = o.trim().to_ascii_lowercase();
                lower == allowed_origin_ip || lower == allowed_origin_lh
            })
            .unwrap_or(false);
        if !origin_ok {
            return apply_api_security_headers(
                (
                    StatusCode::FORBIDDEN,
                    Json(serde_json::json!({ "error": "Origin không được phép gọi API cục bộ." })),
                )
                    .into_response(),
            );
        }
    }

    if let Some(sfs) = req.headers().get("sec-fetch-site") {
        if sfs
            .to_str()
            .ok()
            .map(|s| s.trim().eq_ignore_ascii_case("cross-site"))
            .unwrap_or(false)
        {
            return apply_api_security_headers(
                (
                    StatusCode::FORBIDDEN,
                    Json(serde_json::json!({ "error": "Chặn yêu cầu cross-site (Sec-Fetch-Site)." })),
                )
                    .into_response(),
            );
        }
    }

    let has_valid_header_token = req
        .headers()
        .get("x-exif-map-token")
        .and_then(|v| v.to_str().ok())
        .map(|provided| constant_time_eq(provided.as_bytes(), sec.token.as_bytes()))
        .unwrap_or(false);

    let is_direct_media_read = matches!(*req.method(), Method::GET | Method::HEAD)
        && is_media_direct_get(req.uri().path());

    if is_direct_media_read {
        let has_valid_media_cookie = extract_cookie_value(&req, MEDIA_SESSION_COOKIE_NAME)
            .map(|cookie_val| {
                constant_time_eq(cookie_val.as_bytes(), sec.media_cookie_token.as_bytes())
            })
            .unwrap_or(false);
        if !has_valid_header_token && !has_valid_media_cookie {
            return apply_api_security_headers(
                (
                    StatusCode::UNAUTHORIZED,
                    Json(serde_json::json!({
                        "error": "Thiếu hoặc sai phiên xác thực media (X-Exif-Map-Token hoặc cookie phiên)."
                    })),
                )
                    .into_response(),
            );
        }
    } else if !has_valid_header_token {
        return apply_api_security_headers(
            (
                StatusCode::UNAUTHORIZED,
                Json(serde_json::json!({ "error": "Thiếu hoặc sai token bảo mật X-Exif-Map-Token." })),
            )
                .into_response(),
        );
    }

    let mut resp = apply_api_security_headers(next.run(req).await);
    // Sliding session cookie: gia hạn 60 phút cho phiên đang hoạt động.
    // Request có X-Exif-Map-Token hợp lệ được gia hạn cả 2 cookie (UI + media);
    // request chỉ có cookie media chỉ gia hạn riêng cookie media (không bao giờ cấp exif_map_ui).
    if has_valid_header_token {
        append_session_cookie(&mut resp, &build_ui_session_cookie(&sec));
        append_session_cookie(&mut resp, &build_media_session_cookie(&sec));
    } else if is_direct_media_read {
        append_session_cookie(&mut resp, &build_media_session_cookie(&sec));
    }
    resp
}

fn build_ui_session_cookie(sec: &SecurityConfig) -> String {
    format!(
        "{UI_SESSION_COOKIE_NAME}={}; HttpOnly; SameSite=Strict; Path=/; Max-Age={SESSION_COOKIE_MAX_AGE_SECS}",
        sec.ui_cookie_token
    )
}

fn build_media_session_cookie(sec: &SecurityConfig) -> String {
    format!(
        "{MEDIA_SESSION_COOKIE_NAME}={}; HttpOnly; SameSite=Strict; Path=/api/; Max-Age={SESSION_COOKIE_MAX_AGE_SECS}",
        sec.media_cookie_token
    )
}

fn append_session_cookie(resp: &mut Response, cookie_val: &str) {
    if let Ok(v) = HeaderValue::from_str(cookie_val) {
        resp.headers_mut().append(header::SET_COOKIE, v);
    }
}

fn build_router(state: AppState) -> Router {
    let sec = state.security.clone();
    let api_routes = Router::new()
        .route("/api/scan", post(api_scan_folder))
        .route("/api/photos", get(api_list_photos))
        .route("/api/photo/{id}", get(api_serve_photo))
        .route("/api/photo/{id}/metadata", post(api_write_metadata_copy))
        .route("/api/photo/{id}/strip", post(api_strip_metadata_copy))
        .route("/api/photos/strip-batch", post(api_strip_metadata_batch))
        .route("/api/photo/{id}/download", get(api_download_photo))
        .route(
            "/api/photo/{id}/copy-clipboard",
            post(api_copy_photo_to_clipboard),
        )
        .route(
            "/api/clipboard/copy-file",
            post(api_copy_uploaded_to_clipboard).layer(DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        .route("/api/ocr/start", post(api_start_ocr))
        .route("/api/ocr/stop", post(api_stop_ocr))
        .route("/api/ocr/status", get(api_ocr_status))
        .route("/api/capabilities", get(api_capabilities))
        .route("/api/capabilities/refresh", post(api_refresh_capabilities))
        .route("/api/ocr/cache/status", get(api_ocr_cache_status))
        .route("/api/ocr/cache/mode", post(api_ocr_cache_set_mode))
        .route("/api/ocr/cache/clear", post(api_ocr_cache_clear))
        .route("/api/search", get(api_search_photos))
        .route("/api/geojson", get(api_geojson))
        .route("/api/video/inspect", post(api_inspect_video))
        .route("/api/video/strip", post(api_strip_video))
        .route("/api/video/censor", post(api_censor_video))
        .route("/api/video/{id}/download", get(api_download_video))
        .route(
            "/api/video/{id}/copy-clipboard",
            post(api_copy_video_to_clipboard),
        )
        .route_layer(middleware::from_fn_with_state(sec, api_security_middleware));

    let root_route = Router::new()
        .route("/", get(serve_index))
        .route_layer(middleware::from_fn_with_state(
            state.security.clone(),
            root_host_check_middleware,
        ));

    Router::new()
        .merge(root_route)
        .route("/vendor/tailwind.js", get(serve_vendor_tailwind))
        .route("/vendor/leaflet.css", get(serve_vendor_leaflet_css))
        .route("/vendor/leaflet.js", get(serve_vendor_leaflet_js))
        .route("/vendor/lucide.min.js", get(serve_vendor_lucide))
        .merge(api_routes)
        .with_state(state)
}

#[derive(Debug, PartialEq, Eq)]
enum LaunchMode {
    Help,
    Server {
        port: u16,
        persist_ocr_cache: bool,
        allowed_root: Option<String>,
        no_open: bool,
    },
    Cli {
        input: String,
        output: Option<String>,
        ocr_query: Option<String>,
        persist_ocr_cache: bool,
        include_path: bool,
        include_ocr: bool,
    },
}

fn parse_launch_args(args: &[String]) -> Result<LaunchMode, String> {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        return Ok(LaunchMode::Help);
    }

    let mut explicit_serve = false;
    let mut port: u16 = 3030;
    let mut persist_ocr_cache = false;
    let mut allowed_root: Option<String> = None;
    let mut no_open = false;
    let mut include_path = false;
    let mut include_ocr = false;
    let mut ocr_query: Option<String> = None;
    let mut positionals: Vec<String> = Vec::new();

    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--serve" | "-s" => {
                explicit_serve = true;
                if let Some(p) = args.get(i + 1).and_then(|s| s.parse::<u16>().ok()) {
                    port = p;
                    i += 2;
                    continue;
                }
            }
            "--persist-ocr-cache" => {
                persist_ocr_cache = true;
            }
            "--root" => {
                let Some(dir) = args.get(i + 1) else {
                    return Err("Thiếu đường dẫn thư mục sau cờ --root.".to_string());
                };
                allowed_root = Some(dir.clone());
                i += 2;
                continue;
            }
            "--no-open" => {
                no_open = true;
            }
            "--include-path" => {
                include_path = true;
            }
            "--include-ocr" => {
                include_ocr = true;
            }
            "--ocr" => {
                let Some(q) = args.get(i + 1) else {
                    return Err("Thiếu từ khóa sau cờ --ocr.".to_string());
                };
                ocr_query = Some(q.clone());
                i += 2;
                continue;
            }
            other if other.starts_with("--") => {
                return Err(format!("Tham số không hợp lệ: '{other}'. Dùng --help để xem hướng dẫn."));
            }
            pos => {
                positionals.push(pos.to_string());
            }
        }
        i += 1;
    }

    if explicit_serve || (positionals.is_empty() && ocr_query.is_none()) {
        if explicit_serve && !positionals.is_empty() {
            return Err(format!(
                "Không thể truyền đường dẫn '{}' cùng với cờ --serve.",
                positionals[0]
            ));
        }
        return Ok(LaunchMode::Server {
            port,
            persist_ocr_cache,
            allowed_root,
            no_open,
        });
    }

    if allowed_root.is_some() || no_open {
        return Err(
            "Cờ --root và --no-open chỉ áp dụng cho chế độ Web UI (--serve), không áp dụng cho chế độ CLI."
                .to_string(),
        );
    }
    let Some(input) = positionals.first().cloned() else {
        return Err("Chế độ CLI cần chỉ định đường dẫn thư mục hoặc tệp ảnh đầu vào.".to_string());
    };
    let output = positionals.get(1).cloned();
    Ok(LaunchMode::Cli {
        input,
        output,
        ocr_query,
        persist_ocr_cache,
        include_path,
        include_ocr,
    })
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = env::args().collect();
    let program = args.first().map(|s| s.as_str()).unwrap_or("exif_map");

    let (port, persist_ocr_cache, allowed_root_arg, no_open) = match parse_launch_args(&args[1..]) {
        Ok(LaunchMode::Help) => {
            eprintln!("Exif_Map — Quản lý ảnh EXIF, OCR gốc hệ điều hành, xóa/che mờ bản sao & xuất GeoJSON (không sửa file gốc)");
            eprintln!("  Chế độ Web UI: {program} [--serve [port]] [--root <thu_muc_goc>] [--persist-ocr-cache] [--no-open]");
            eprintln!(
                "  Chế độ CLI:    {program} <file_hoac_thu_muc> [output.geojson] [--ocr \"tu khoa\"] [--persist-ocr-cache] [--include-path] [--include-ocr]"
            );
            eprintln!("  Lưu ý: Mặc định cache OCR chỉ lưu trên RAM và GeoJSON ẩn path/ocr_text để bảo vệ riêng tư.");
            process::exit(0);
        }
        Ok(LaunchMode::Cli {
            input,
            output,
            ocr_query,
            persist_ocr_cache,
            include_path,
            include_ocr,
        }) => {
            run_cli(
                &input,
                output.as_deref(),
                ocr_query,
                persist_ocr_cache,
                GeoJsonOptions {
                    include_path,
                    include_ocr,
                },
            );
            return;
        }
        Ok(LaunchMode::Server {
            port,
            persist_ocr_cache,
            allowed_root,
            no_open,
        }) => (port, persist_ocr_cache, allowed_root, no_open),
        Err(err) => {
            eprintln!("Lỗi tham số: {err}");
            process::exit(2);
        }
    };

    let allowed_root = match allowed_root_arg {
        Some(raw_root) => match fs::canonicalize(&raw_root) {
            Ok(canon) if canon.is_dir() => Some(canon),
            Ok(_) => {
                eprintln!("Lỗi --root: '{}' không phải là thư mục hợp lệ.", raw_root);
                process::exit(2);
            }
            Err(err) => {
                eprintln!("Lỗi --root: Không tìm thấy thư mục '{}' ({err}).", raw_root);
                process::exit(2);
            }
        },
        None => None,
    };

    let token = generate_random_token();
    let state = AppState::new_with_ocr_persist(port, token, persist_ocr_cache)
        .with_allowed_root(allowed_root.clone());

    if persist_ocr_cache {
        match ocr::default_encrypted_cache_path()
            .and_then(|p| OcrCache::load_encrypted(&p).map(|c| (p, c)))
        {
            Ok((path, loaded)) => {
                let count = loaded.len();
                if let Ok(mut guard) = state.ocr_cache.write() {
                    *guard = loaded;
                }
                eprintln!(
                    "Cache OCR: Lưu đĩa MÃ HÓA ({}) tại {} ({count} mục đã nạp).",
                    ocr::key_storage_description(),
                    path.display()
                );
            }
            Err(err) => {
                state.ocr_persist_disk.store(false, Ordering::Relaxed);
                eprintln!(
                    "⚠️ Không thể khởi tạo cache OCR mã hóa ({err}). Tạm chuyển về chế độ Chỉ lưu RAM."
                );
            }
        }
    } else {
        eprintln!("Cache OCR: Chỉ lưu trên RAM (mặc định an toàn — không ghi ổ cứng; có thể bật lưu mã hóa AEAD ngay trên Web UI hoặc chạy với --persist-ocr-cache).");
    }

    if ocr::legacy_plaintext_exists() {
        eprintln!(
            "⚠️ CẢNH BÁO RIÊNG TƯ: Phát hiện file cache cũ không mã hóa '{}' trong thư mục hiện tại! Hãy bấm nút xóa trên giao diện hoặc chạy: rm {}",
            ocr::LEGACY_OCR_CACHE_FILE,
            ocr::LEGACY_OCR_CACHE_FILE
        );
    }

    // Dọn sạch mọi thư mục tạm clipboard sót lại từ các phiên trước (Ctrl+C, SIGTERM, đóng Terminal, crash...)
    let session_clip_dir = state.clipboard_temp_dir.clone();
    cleanup_stale_clipboard_dirs(&session_clip_dir);

    let boot_state = state.security.boot.clone();
    let app = build_router(state);

    let addr = format!("127.0.0.1:{port}");
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .expect("Không thể mở cổng local server");

    // Chỉ bắt đầu tính đồng hồ TTL 120 giây SAU KHI cổng đã bind sẵn sàng
    boot_state.reset_clock();
    let boot_secret = boot_state.current_secret();
    let launch_url = format!("http://{addr}/?boot={boot_secret}");
    eprintln!("Exif_Map Web UI (không sửa file gốc) đang chạy tại: {launch_url}");
    if let Some(ref root) = allowed_root {
        eprintln!("Giới hạn phạm vi truy cập (--root): {}", root.display());
    }
    eprintln!("(Giữ bí mật liên kết ?boot=... này trên máy dùng chung; trình duyệt sẽ tự ẩn mã khỏi thanh địa chỉ sau khi mở.)");
    // Trên Unix: đăng ký SIGUSR1 đồng bộ TRƯỚC khi in hướng dẫn (tránh race SIGUSR1 giết tiến trình)
    #[cfg(unix)]
    let sigusr1_ready = {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::user_defined1()) {
            Ok(mut sigusr1) => {
                let boot_for_sig = boot_state.clone();
                let addr_for_sig = addr.clone();
                tokio::spawn(async move {
                    while sigusr1.recv().await.is_some() {
                        let new_secret = boot_for_sig.reissue();
                        eprintln!(
                            "[SIGUSR1] Link đăng nhập mới (dùng 1 lần, hiệu lực {} giây): http://{addr_for_sig}/?boot={new_secret}",
                            BOOT_SECRET_TTL.as_secs()
                        );
                    }
                });
                true
            }
            Err(_) => false,
        }
    };

    #[cfg(unix)]
    if sigusr1_ready {
        eprintln!(
            "Mẹo: Nhấn [Enter] trong cửa sổ Terminal này (hoặc gửi `kill -USR1 {}` khi chạy nền) để cấp link ?boot=... mới mà không mất cache OCR trên RAM.",
            process::id()
        );
    } else {
        eprintln!("Mẹo: Nhấn [Enter] trong cửa sổ Terminal này bất cứ lúc nào để cấp link ?boot=... mới (không cần tắt server, không mất cache OCR trên RAM).");
    }
    #[cfg(not(unix))]
    eprintln!("Mẹo: Nhấn [Enter] trong cửa sổ Terminal này bất cứ lúc nào để cấp link ?boot=... mới (không cần tắt server, không mất cache OCR trên RAM).");
    eprintln!("Nhấn Ctrl+C để dừng server.");

    // Cho phép cấp lại mã ?boot= dùng 1 lần từ Terminal nếu mở nhầm trình duyệt / hết hạn 120s / bị chặn cookie
    let boot_for_stdin = boot_state.clone();
    let addr_for_stdin = addr.clone();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut line = String::new();
        let mut read_any = false;
        loop {
            line.clear();
            match stdin.read_line(&mut line) {
                Ok(0) | Err(_) => {
                    if !read_any {
                        #[cfg(unix)]
                        if sigusr1_ready {
                            eprintln!(
                                "Lưu ý: stdin không tương tác (đang chạy nền/detach). Khi cần link ?boot=... mới, hãy chạy: kill -USR1 {}",
                                process::id()
                            );
                        } else {
                            eprintln!("Lưu ý: stdin không tương tác — nhấn Enter để cấp link ?boot=... mới không khả dụng trong phiên này.");
                        }
                        #[cfg(not(unix))]
                        eprintln!("Lưu ý: stdin không tương tác — nhấn Enter để cấp link ?boot=... mới không khả dụng trong phiên này.");
                    }
                    break;
                }
                Ok(_) => {
                    read_any = true;
                    let new_secret = boot_for_stdin.reissue();
                    eprintln!(
                        "Link đăng nhập mới (dùng 1 lần, hiệu lực {} giây): http://{addr_for_stdin}/?boot={new_secret}",
                        BOOT_SECRET_TTL.as_secs()
                    );
                }
            }
        }
    });

    if !no_open {
        open_url_in_default_browser(&launch_url);
    }

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .expect("Lỗi chạy axum server");

    if fs::symlink_metadata(&session_clip_dir)
        .map(|m| m.is_dir() && !m.file_type().is_symlink())
        .unwrap_or(false)
    {
        let _ = fs::remove_dir_all(&session_clip_dir);
    }
}

fn open_url_in_default_browser(url: &str) {
    #[cfg(target_os = "macos")]
    let launcher = ("open", vec![url.to_string()]);
    #[cfg(target_os = "windows")]
    let launcher = (
        "rundll32",
        vec!["url.dll,FileProtocolHandler".to_string(), url.to_string()],
    );
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let launcher = ("xdg-open", vec![url.to_string()]);

    let (bin, args) = launcher;
    if let Some(resolved) = writer::resolve_trusted_executable(bin) {
        let _ = process::Command::new(&resolved)
            .args(&args)
            .stdin(process::Stdio::null())
            .stdout(process::Stdio::null())
            .stderr(process::Stdio::null())
            .spawn();
    }
}

fn parse_clipboard_dir_pid(dir_name: &str) -> Option<u32> {
    let rest = dir_name.strip_prefix("exif_map_clip_")?;
    let pid_str = rest.split('_').next()?;
    pid_str.parse::<u32>().ok()
}

fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if pid == process::id() {
        return true;
    }
    #[cfg(target_os = "linux")]
    {
        Path::new(&format!("/proc/{pid}")).exists()
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let kill_bin = writer::resolve_trusted_executable("kill")
            .unwrap_or_else(|| PathBuf::from("/bin/kill"));
        match process::Command::new(&kill_bin)
            .args(["-0", &pid.to_string()])
            .stdin(process::Stdio::null())
            .stdout(process::Stdio::null())
            .stderr(process::Stdio::piped())
            .output()
        {
            Ok(out) => {
                if out.status.success() {
                    return true;
                }
                let err = String::from_utf8_lossy(&out.stderr).to_ascii_lowercase();
                err.contains("not permitted") || err.contains("eperm")
            }
            Err(_) => true, // Bảo thủ: không xóa nếu không kiểm tra được PID
        }
    }
    #[cfg(target_os = "windows")]
    {
        let Some(tasklist_bin) = writer::resolve_trusted_executable("tasklist") else {
            return true;
        };
        let filter = format!("PID eq {pid}");
        match process::Command::new(&tasklist_bin)
            .args(["/FI", &filter, "/NH"])
            .stdin(process::Stdio::null())
            .stderr(process::Stdio::null())
            .output()
        {
            Ok(out) => {
                let stdout = String::from_utf8_lossy(&out.stdout);
                let pid_str = pid.to_string();
                stdout.split_whitespace().any(|tok| tok == pid_str)
            }
            Err(_) => true,
        }
    }
}

fn current_exe_stem_lower() -> Option<String> {
    env::current_exe()
        .ok()
        .and_then(|p| p.file_stem().map(|s| s.to_string_lossy().to_ascii_lowercase()))
        .filter(|s| s.len() >= 3)
}

fn matches_exif_map_process_name(text: &str, exe_stem_lower: Option<&str>) -> bool {
    let lc = text.to_ascii_lowercase();
    lc.contains("exif_map") || exe_stem_lower.map(|stem| lc.contains(stem)).unwrap_or(false)
}

fn is_pid_likely_exif_map(pid: u32) -> bool {
    let exe_stem = current_exe_stem_lower();
    #[cfg(target_os = "linux")]
    {
        if let (Ok(proc_exe), Ok(curr_exe)) = (
            fs::read_link(format!("/proc/{pid}/exe")),
            env::current_exe(),
        ) {
            if proc_exe == curr_exe {
                return true;
            }
            if let (Ok(c1), Ok(c2)) = (fs::canonicalize(&proc_exe), fs::canonicalize(&curr_exe)) {
                if c1 == c2 {
                    return true;
                }
            }
            let proc_str = proc_exe.to_string_lossy();
            let curr_str = curr_exe.to_string_lossy();
            if proc_str.strip_suffix(" (deleted)") == Some(curr_str.as_ref()) {
                return true;
            }
        }
        if let Ok(comm) = fs::read_to_string(format!("/proc/{pid}/comm")) {
            return matches_exif_map_process_name(&comm, exe_stem.as_deref());
        }
        if let Ok(cmdline) = fs::read(format!("/proc/{pid}/cmdline")) {
            return matches_exif_map_process_name(
                &String::from_utf8_lossy(&cmdline),
                exe_stem.as_deref(),
            );
        }
        false
    }
    #[cfg(target_os = "macos")]
    {
        let ps_bin = writer::resolve_trusted_executable("ps")
            .unwrap_or_else(|| PathBuf::from("/bin/ps"));
        match process::Command::new(&ps_bin)
            .args(["-p", &pid.to_string(), "-o", "comm="])
            .stdin(process::Stdio::null())
            .stderr(process::Stdio::null())
            .output()
        {
            Ok(out) if out.status.success() => matches_exif_map_process_name(
                &String::from_utf8_lossy(&out.stdout),
                exe_stem.as_deref(),
            ),
            _ => true,
        }
    }
    #[cfg(target_os = "windows")]
    {
        let Some(tasklist_bin) = writer::resolve_trusted_executable("tasklist") else {
            return true;
        };
        let filter = format!("PID eq {pid}");
        match process::Command::new(&tasklist_bin)
            .args(["/FI", &filter, "/FO", "CSV", "/NH"])
            .stdin(process::Stdio::null())
            .stderr(process::Stdio::null())
            .output()
        {
            Ok(out) if out.status.success() => matches_exif_map_process_name(
                &String::from_utf8_lossy(&out.stdout),
                exe_stem.as_deref(),
            ),
            _ => true,
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = (pid, exe_stem);
        true
    }
}

fn cleanup_stale_clipboard_dirs(current_session_dir: &Path) {
    let temp_dir = env::temp_dir();
    if let Ok(entries) = fs::read_dir(&temp_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path == current_session_dir {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if name != "exif_map_clipboard" && !name.starts_with("exif_map_clip_") {
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.is_dir() || meta.file_type().is_symlink() {
                continue;
            }
            let is_expired = meta
                .modified()
                .ok()
                .and_then(|mtime| SystemTime::now().duration_since(mtime).ok())
                .map(|age| age >= CLIPBOARD_TEMP_MAX_AGE)
                .unwrap_or(false);
            // Nếu PID còn sống: giữ lại nếu chưa quá 24h HOẶC đúng là tiến trình exif_map đang chạy lâu;
            // nếu quá 24h mà PID bị tiến trình khác tái sử dụng sau reboot -> dọn sạch.
            if let Some(pid) = parse_clipboard_dir_pid(&name) {
                if is_pid_alive(pid) && (!is_expired || is_pid_likely_exif_map(pid)) {
                    continue;
                }
            } else if !is_expired {
                continue;
            }
            let _ = fs::remove_dir_all(&path);
        }
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        let mut sighup = signal(SignalKind::hangup()).ok();
        match (&mut sigterm, &mut sighup) {
            (Some(t), Some(h)) => {
                tokio::select! {
                    _ = t.recv() => {}
                    _ = h.recv() => {}
                }
            }
            (Some(t), None) => {
                let _ = t.recv().await;
            }
            (None, Some(h)) => {
                let _ = h.recv().await;
            }
            (None, None) => std::future::pending::<()>().await,
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
    eprintln!("\nĐang tắt server và dọn sạch tệp tạm phiên...");
}

#[derive(Deserialize, Default)]
struct IndexBootQuery {
    boot: Option<String>,
}

async fn serve_index(
    State(state): State<AppState>,
    Query(query): Query<IndexBootQuery>,
    headers: HeaderMap,
) -> Response {
    let has_valid_ui_cookie = extract_cookie_from_headers(&headers, UI_SESSION_COOKIE_NAME)
        .map(|v| constant_time_eq(v.as_bytes(), state.security.ui_cookie_token.as_bytes()))
        .unwrap_or(false);

    if !has_valid_ui_cookie {
        let outcome = state
            .security
            .boot
            .try_consume(query.boot.as_deref(), BOOT_SECRET_TTL);

        if outcome != BootConsumeOutcome::Valid {
            let reason = match outcome {
                BootConsumeOutcome::Expired => {
                    "Liên kết khởi chạy <code>?boot=...</code> đã hết hạn (quá 120 giây). Hãy nhấn <b>Enter</b> trong cửa sổ Terminal đang chạy server — hoặc chạy <code>kill -USR1 &lt;pid&gt;</code> trên macOS/Linux nếu chạy nền — để nhận liên kết mới (không mất cache OCR trên RAM)."
                }
                BootConsumeOutcome::AlreadyUsed => {
                    "Liên kết khởi chạy <code>?boot=...</code> là mã dùng một lần và đã được sử dụng. Hãy mở tab trình duyệt đã xác thực, hoặc nhấn <b>Enter</b> trong Terminal (hoặc <code>kill -USR1 &lt;pid&gt;</code> khi chạy nền) để cấp liên kết mới."
                }
                BootConsumeOutcome::Invalid | BootConsumeOutcome::Valid => {
                    "Để bảo vệ dữ liệu trên máy dùng chung, Exif_Map chỉ cấp phiên truy cập thông qua liên kết khởi chạy dùng 1 lần <code>?boot=...</code> in trong cửa sổ Terminal (nhấn <b>Enter</b> trong Terminal hoặc gửi <code>kill -USR1 &lt;pid&gt;</code> khi chạy nền để cấp link mới)."
                }
            };
            return (
                StatusCode::FORBIDDEN,
                [
                    (header::CACHE_CONTROL, "no-store"),
                    (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                    (header::REFERRER_POLICY, "no-referrer"),
                ],
                Html(format!(
                    "<!doctype html><html lang=\"vi\"><head><meta charset=\"utf-8\"><title>Exif_Map — Cần liên kết khởi chạy</title></head><body style=\"font-family:system-ui,sans-serif;max-width:560px;margin:64px auto;padding:0 20px;color:#0f172a;line-height:1.6\"><h2>403 — Phiên chưa được xác thực</h2><p>{reason}</p></body></html>"
                )),
            )
                .into_response();
        }
    }

    let nonce = &state.security.csp_nonce;
    let rendered = INDEX_HTML
        .replace(TOKEN_PLACEHOLDER, &state.security.token)
        .replace(CSP_NONCE_PLACEHOLDER, nonce);
    let csp = format!(
        "default-src 'self'; script-src 'self' 'nonce-{nonce}'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob: https://server.arcgisonline.com; media-src 'self' blob: data:; connect-src 'self' blob: data:; font-src 'self' data:; object-src 'none'; base-uri 'self'; frame-ancestors 'none'"
    );
    // Tách biệt 2 cookie: exif_map_ui (Path=/) chỉ dùng tải lại trang /, exif_map_session (Path=/api/) chỉ mở route media
    let ui_cookie = build_ui_session_cookie(&state.security);
    let media_cookie = build_media_session_cookie(&state.security);
    let mut resp = (
        [
            (header::CACHE_CONTROL, "no-store".to_string()),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
            (header::REFERRER_POLICY, "no-referrer".to_string()),
            (header::CONTENT_SECURITY_POLICY, csp),
        ],
        Html(rendered),
    )
        .into_response();
    append_session_cookie(&mut resp, &ui_cookie);
    append_session_cookie(&mut resp, &media_cookie);
    resp
}

async fn serve_vendor_tailwind() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "application/javascript; charset=utf-8"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        VENDOR_TAILWIND_JS,
    )
}

async fn serve_vendor_leaflet_css() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        VENDOR_LEAFLET_CSS,
    )
}

async fn serve_vendor_leaflet_js() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "application/javascript; charset=utf-8"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        VENDOR_LEAFLET_JS,
    )
}

async fn serve_vendor_lucide() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "application/javascript; charset=utf-8"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        VENDOR_LUCIDE_JS,
    )
}

async fn api_scan_folder(
    State(state): State<AppState>,
    Json(payload): Json<ScanRequest>,
) -> impl IntoResponse {
    let raw = payload.folder.trim();
    if raw.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "Đường dẫn thư mục không được để trống." })),
        )
            .into_response();
    }

    if state
        .scan_in_progress
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(serde_json::json!({
                "error": "Đang có tiến trình quét thư mục khác chạy song song, vui lòng đợi hoàn tất."
            })),
        )
            .into_response();
    }
    let _scan_guard = AtomicFlagResetGuard {
        flag: state.scan_in_progress.clone(),
    };

    let limits = ScanLimits::from_env();
    let raw_owned = raw.to_string();
    let allowed_root = state.allowed_root.clone();
    let cache_snapshot = state
        .ocr_cache
        .read()
        .map(|g| g.clone())
        .unwrap_or_default();
    struct ScanTaskResult {
        indexed: Vec<IndexedPhoto>,
        exiftool_ok: bool,
        scanned_dir: PathBuf,
        truncated: bool,
        skipped_oversize: usize,
    }
    enum ScanTaskError {
        BadRequest(String),
        Forbidden(String),
    }
    let scan_task = tokio::task::spawn_blocking(
        move || -> Result<ScanTaskResult, ScanTaskError> {
            let canonical = fs::canonicalize(&raw_owned).map_err(|_| {
                ScanTaskError::BadRequest(
                    "Không tìm thấy đường dẫn thư mục hoặc tệp ảnh.".to_string(),
                )
            })?;

            ensure_path_within_root(&canonical, allowed_root.as_deref())
                .map_err(ScanTaskError::Forbidden)?;

            if !canonical.is_dir() && !(canonical.is_file() && is_supported_image(&canonical)) {
                return Err(ScanTaskError::BadRequest(
                    "Đường dẫn phải là thư mục hoặc tệp ảnh hợp lệ.".to_string(),
                ));
            }

            let scanned_dir = if canonical.is_dir() {
                canonical.clone()
            } else {
                canonical
                    .parent()
                    .map(|p| p.to_path_buf())
                    .unwrap_or_else(|| canonical.clone())
            };

            let cache = cache_snapshot;
            let outcome = collect_image_paths_with_limits(&canonical, limits);
            let mut indexed = Vec::with_capacity(outcome.paths.len());

            for (idx, path) in outcome.paths.into_iter().enumerate() {
                let id = format!("local-{idx}");
                let mut record = read_photo_record(&id, &path);
                if let Some(cached_text) = cache.get_valid(&path) {
                    record.ocr_text = if cached_text.is_empty() {
                        None
                    } else {
                        Some(cached_text)
                    };
                    record.ocr_status = "cached".to_string();
                }
                indexed.push(IndexedPhoto {
                    id,
                    disk_path: path,
                    record,
                });
            }

            let exiftool_ok = is_exiftool_available();
            Ok(ScanTaskResult {
                indexed,
                exiftool_ok,
                scanned_dir,
                truncated: outcome.truncated,
                skipped_oversize: outcome.skipped_oversize,
            })
        },
    )
    .await;

    let ScanTaskResult {
        indexed,
        exiftool_ok,
        scanned_dir,
        truncated: scan_truncated,
        skipped_oversize,
    } = match scan_task {
        Ok(Ok(res)) => res,
        Ok(Err(ScanTaskError::Forbidden(err))) => {
            return (
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({ "error": err })),
            )
                .into_response();
        }
        Ok(Err(ScanTaskError::BadRequest(err))) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": err })),
            )
                .into_response();
        }
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": "Lỗi tác vụ nền khi quét thư mục." })),
            )
                .into_response();
        }
    };

    // Dừng mềm mọi đợt OCR cũ đang chạy (nếu có) trước khi thay danh sách ảnh mới (không xóa cache)
    state.ocr_run_generation.fetch_add(1, Ordering::AcqRel);

    let records: Vec<PhotoRecord> = indexed.iter().map(|p| p.record.clone()).collect();
    if let Ok(mut dir_guard) = state.last_scanned_dir.write() {
        *dir_guard = Some(scanned_dir);
    }
    if let Ok(mut guard) = state.photos.write() {
        *guard = indexed;
    }
    if let Ok(mut prog) = state.ocr_progress.write() {
        let cached_count = records.iter().filter(|r| r.ocr_status == "cached").count();
        *prog = OcrProgress {
            running: false,
            stopped: false,
            done: cached_count,
            total: records.len(),
            from_cache: cached_count,
            errors: 0,
        };
    }

    let has_exiftool = if exiftool_ok { "true" } else { "false" };
    let truncated_str = if scan_truncated { "true" } else { "false" };
    let max_files_hdr = HeaderValue::from_str(&limits.max_files.to_string())
        .unwrap_or_else(|_| HeaderValue::from_static("10000"));
    let skipped_oversize_hdr = HeaderValue::from_str(&skipped_oversize.to_string())
        .unwrap_or_else(|_| HeaderValue::from_static("0"));
    (
        [
            (
                HeaderName::from_static("x-exif-map-exiftool"),
                HeaderValue::from_static(has_exiftool),
            ),
            (
                HeaderName::from_static("x-exif-map-scan-truncated"),
                HeaderValue::from_static(truncated_str),
            ),
            (
                HeaderName::from_static("x-exif-map-scan-max-files"),
                max_files_hdr,
            ),
            (
                HeaderName::from_static("x-exif-map-scan-skipped-oversize"),
                skipped_oversize_hdr,
            ),
        ],
        Json(records),
    )
        .into_response()
}


#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct VideoInspectRequest {
    path: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct VideoStripRequest {
    path: String,
    #[serde(default)]
    custom_name: Option<String>,
    #[serde(default)]
    reencode: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct VideoStripItem {
    id: String,
    source_path: String,
    filename: String,
    saved_path: String,
    download_url: String,
    copy_url: String,
    size_bytes: u64,
    method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    warning: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    after: Option<VideoMetadataSummary>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct VideoStripError {
    source_path: String,
    error: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct VideoStripResponse {
    count: usize,
    failed: usize,
    warnings: usize,
    truncated: bool,
    total_found: usize,
    max_videos: usize,
    items: Vec<VideoStripItem>,
    errors: Vec<VideoStripError>,
}

struct VideoScanOutcome {
    paths: Vec<PathBuf>,
    truncated: bool,
    total_found: usize,
    max_videos: usize,
}

fn max_scan_videos_from_env() -> usize {
    env::var("EXIF_MAP_MAX_SCAN_VIDEOS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(DEFAULT_MAX_SCAN_VIDEOS)
}

fn collect_video_paths_with_limits(root: &Path, max_videos: usize, max_depth: usize) -> VideoScanOutcome {
    if root.is_file() {
        let paths = if is_supported_video(root) {
            vec![root.to_path_buf()]
        } else {
            Vec::new()
        };
        let total_found = paths.len();
        return VideoScanOutcome {
            paths,
            truncated: false,
            total_found,
            max_videos,
        };
    }

    let mut out = Vec::new();
    let mut total_found = 0usize;
    let mut truncated = false;
    let mut truncated_at: Option<Instant> = None;
    let count_ceiling = max_videos.saturating_mul(25).clamp(1_000, 50_000);
    for entry in WalkDir::new(root)
        .follow_links(false)
        .max_depth(max_depth)
        .into_iter()
        .filter_entry(|e| {
            if e.file_type().is_dir() {
                let name = e.file_name().to_string_lossy();
                return name != "exif_map_clean" && name != "exif_map_edited";
            }
            true
        })
        .filter_map(|e| e.ok())
    {
        if entry.file_type().is_file() && is_supported_video(entry.path()) {
            total_found += 1;
            if out.len() < max_videos {
                out.push(entry.into_path());
            } else {
                truncated = true;
                let started = *truncated_at.get_or_insert_with(Instant::now);
                if total_found >= count_ceiling || started.elapsed() >= VIDEO_TRUNCATION_COUNT_BUDGET
                {
                    break;
                }
            }
        }
    }
    out.sort();
    VideoScanOutcome {
        paths: out,
        truncated,
        total_found,
        max_videos,
    }
}

fn collect_video_paths(root: &Path) -> VideoScanOutcome {
    let limits = ScanLimits::from_env();
    collect_video_paths_with_limits(root, max_scan_videos_from_env(), limits.max_depth)
}

async fn api_inspect_video(
    State(state): State<AppState>,
    Json(payload): Json<VideoInspectRequest>,
) -> impl IntoResponse {
    let raw = payload.path.trim();
    if raw.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "Đường dẫn tệp video không được để trống." })),
        )
            .into_response();
    }

    let canonical = match fs::canonicalize(raw) {
        Ok(p) => p,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": "Không tìm thấy tệp video theo đường dẫn đã nhập." })),
            )
                .into_response();
        }
    };

    if let Err(err) = state.ensure_within_allowed_root(&canonical) {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({ "error": err })),
        )
            .into_response();
    }

    if !canonical.is_file() || !is_supported_video(&canonical) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "Đường dẫn không phải tệp video được hỗ trợ (MP4, MOV, M4V, MKV, WebM, AVI, 3GP)." })),
        )
            .into_response();
    }

    let res = tokio::task::spawn_blocking(move || inspect_video_metadata(&canonical)).await;
    match res {
        Ok(Ok(summary)) => Json(summary).into_response(),
        Ok(Err(err)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": err })),
        )
            .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": format!("Lỗi nội bộ khi kiểm tra video: {err}") })),
        )
            .into_response(),
    }
}

async fn api_strip_video(
    State(state): State<AppState>,
    Json(payload): Json<VideoStripRequest>,
) -> impl IntoResponse {
    let raw = payload.path.trim();
    if raw.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "Đường dẫn video hoặc thư mục không được để trống." })),
        )
            .into_response();
    }

    let canonical = match fs::canonicalize(raw) {
        Ok(p) => p,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": "Không tìm thấy tệp video hoặc thư mục theo đường dẫn đã nhập." })),
            )
                .into_response();
        }
    };

    if let Err(err) = state.ensure_within_allowed_root(&canonical) {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({ "error": err })),
        )
            .into_response();
    }

    let is_single_file = canonical.is_file();
    if !canonical.is_dir() && !(is_single_file && is_supported_video(&canonical)) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "Đường dẫn phải là thư mục hoặc tệp video hợp lệ (MP4, MOV, M4V, MKV, WebM, AVI, 3GP)." })),
        )
            .into_response();
    }

    let canonical_for_scan = canonical.clone();
    let video_scan = match tokio::task::spawn_blocking(move || collect_video_paths(&canonical_for_scan)).await {
        Ok(scan) => scan,
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": "Lỗi nội bộ khi quét danh sách video." })),
            )
                .into_response();
        }
    };
    let scan_truncated = video_scan.truncated;
    let scan_total_found = video_scan.total_found;
    let scan_max_videos = video_scan.max_videos;
    let targets = video_scan.paths;
    if targets.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "Không tìm thấy tệp video nào được hỗ trợ trong đường dẫn này." })),
        )
            .into_response();
    }

    let custom_name = if is_single_file {
        payload.custom_name.clone()
    } else {
        None
    };
    let reencode = payload.reencode;

    let work = tokio::task::spawn_blocking(move || {
        let mut items = Vec::new();
        let mut errors = Vec::new();
        let mut indexed = Vec::new();

        for src_path in targets {
            let src_str = src_path.to_string_lossy().into_owned();
            match strip_video_metadata_copy_with_options(&src_path, custom_name.as_deref(), reencode) {
                Ok(result) => {
                    let id = next_unique_id("vidclean");
                    let filename = result
                        .path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let size_bytes = fs::metadata(&result.path).map(|m| m.len()).unwrap_or(0);
                    let after = inspect_video_metadata(&result.path).ok();
                    let saved_path = result.path.to_string_lossy().into_owned();
                    let download_url = format!("/api/video/{id}/download");
                    let copy_url = format!("/api/video/{id}/copy-clipboard");

                    indexed.push(IndexedVideo {
                        id: id.clone(),
                        filename: filename.clone(),
                        disk_path: result.path,
                    });
                    items.push(VideoStripItem {
                        id,
                        source_path: src_str,
                        filename,
                        saved_path,
                        download_url,
                        copy_url,
                        size_bytes,
                        method: result.method,
                        warning: result.warning,
                        after,
                    });
                }
                Err(err) => {
                    errors.push(VideoStripError {
                        source_path: src_str,
                        error: err,
                    });
                }
            }
        }
        (items, errors, indexed)
    })
    .await;

    let (items, errors, indexed) = match work {
        Ok(res) => res,
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": format!("Lỗi nội bộ khi xóa metadata video: {err}") })),
            )
                .into_response();
        }
    };

    if !indexed.is_empty() {
        if let Ok(mut guard) = state.videos.write() {
            guard.extend(indexed);
        }
    }

    let warnings = items.iter().filter(|it| it.warning.is_some()).count();
    let mut resp = Json(VideoStripResponse {
        count: items.len(),
        failed: errors.len(),
        warnings,
        truncated: scan_truncated,
        total_found: scan_total_found,
        max_videos: scan_max_videos,
        items,
        errors,
    })
    .into_response();
    if scan_truncated {
        resp.headers_mut().insert(
            HeaderName::from_static("x-exif-map-video-truncated"),
            HeaderValue::from_static("true"),
        );
    }
    resp
}


fn default_strip_meta_true() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct VideoCensorApiRequest {
    path: String,
    regions: Vec<VideoCensorRegion>,
    #[serde(default = "default_strip_meta_true")]
    strip_metadata: bool,
    #[serde(default)]
    custom_name: Option<String>,
}

async fn api_censor_video(
    State(state): State<AppState>,
    Json(payload): Json<VideoCensorApiRequest>,
) -> impl IntoResponse {
    let raw = payload.path.trim();
    if raw.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "Đường dẫn tệp video không được để trống." })),
        )
            .into_response();
    }
    if payload.regions.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "Chưa vẽ vùng che mờ nào trên video." })),
        )
            .into_response();
    }

    let canonical = match fs::canonicalize(raw) {
        Ok(p) => p,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": "Không tìm thấy tệp video theo đường dẫn đã nhập." })),
            )
                .into_response();
        }
    };

    if let Err(err) = state.ensure_within_allowed_root(&canonical) {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({ "error": err })),
        )
            .into_response();
    }

    if !canonical.is_file() || !is_supported_video(&canonical) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "Đường dẫn không phải tệp video hợp lệ (MP4, MOV, M4V, MKV, WebM, AVI, 3GP)." })),
        )
            .into_response();
    }

    let regions = payload.regions;
    let strip_meta = payload.strip_metadata;
    let custom_name = payload.custom_name;
    let src_str = canonical.to_string_lossy().into_owned();

    let work = tokio::task::spawn_blocking(move || {
        censor_video_copy(&canonical, &regions, strip_meta, custom_name.as_deref())
    })
    .await;

    let result = match work {
        Ok(Ok(r)) => r,
        Ok(Err(err)) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": err })),
            )
                .into_response();
        }
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": format!("Lỗi nội bộ khi xuất video che mờ: {err}") })),
            )
                .into_response();
        }
    };

    let id = next_unique_id("vidcensor");
    let filename = result
        .path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let size_bytes = fs::metadata(&result.path).map(|m| m.len()).unwrap_or(0);
    let after = inspect_video_metadata(&result.path).ok();
    let saved_path = result.path.to_string_lossy().into_owned();
    let download_url = format!("/api/video/{id}/download");
    let copy_url = format!("/api/video/{id}/copy-clipboard");

    if let Ok(mut guard) = state.videos.write() {
        guard.push(IndexedVideo {
            id: id.clone(),
            filename: filename.clone(),
            disk_path: result.path,
        });
    }

    Json(VideoStripItem {
        id,
        source_path: src_str,
        filename,
        saved_path,
        download_url,
        copy_url,
        size_bytes,
        method: result.method,
        warning: result.warning,
        after,
    })
    .into_response()
}

/// Tạo giá trị header `Content-Disposition` chuẩn RFC 5987 (hỗ trợ tên tệp tiếng Việt UTF-8 trên mọi trình duyệt).
fn build_content_disposition(filename: &str) -> String {
    let sanitized: String = filename
        .chars()
        .filter(|c| !c.is_control())
        .map(|c| {
            if matches!(c, '/' | '\\' | '"' | ';') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let clean = if sanitized.trim().is_empty() {
        "download".to_string()
    } else {
        sanitized
    };
    let ascii_fallback: String = clean
        .chars()
        .map(|c| if c.is_ascii_graphic() || c == ' ' { c } else { '_' })
        .collect();
    let mut encoded = String::with_capacity(clean.len() * 2);
    for &b in clean.as_bytes() {
        let is_attr_char = b.is_ascii_alphanumeric()
            || matches!(b, b'!' | b'#' | b'$' | b'&' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~');
        if is_attr_char {
            encoded.push(b as char);
        } else {
            let _ = write!(&mut encoded, "%{b:02X}");
        }
    }
    format!("attachment; filename=\"{ascii_fallback}\"; filename*=UTF-8''{encoded}")
}

/// Truyền tệp dạng streaming từng chunk (không nạp toàn bộ tệp hàng GB vào RAM).
async fn stream_file_response(
    path: &Path,
    mime: &'static str,
    download_name: Option<&str>,
) -> Response {
    let Ok(file) = tokio::fs::File::open(path).await else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "Không thể mở tệp để truyền tải").into_response();
    };
    let content_len = file.metadata().await.ok().map(|m| m.len());
    let stream = ReaderStream::new(file);
    let mut resp = Body::from_stream(stream).into_response();
    let headers = resp.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    if let Some(len) = content_len {
        if let Ok(v) = HeaderValue::from_str(&len.to_string()) {
            headers.insert(header::CONTENT_LENGTH, v);
        }
    }
    if let Some(name) = download_name {
        let disp = build_content_disposition(name);
        if let Ok(v) = HeaderValue::from_str(&disp) {
            headers.insert(header::CONTENT_DISPOSITION, v);
        }
    }
    resp
}

async fn api_download_video(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Query(params): Query<FilenameQueryParams>,
) -> impl IntoResponse {
    let found = state.videos.read().ok().and_then(|g| {
        g.iter()
            .find(|v| v.id == id)
            .map(|v| (v.disk_path.clone(), v.filename.clone()))
    });

    let Some((path, filename)) = found else {
        return (StatusCode::NOT_FOUND, "Not Found").into_response();
    };

    let mime = guess_mime(&path);
    let final_name = params
        .filename
        .as_deref()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or(&filename)
        .to_string();
    stream_file_response(&path, mime, Some(&final_name)).await
}

async fn api_copy_video_to_clipboard(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> impl IntoResponse {
    let found = state.videos.read().ok().and_then(|g| {
        g.iter()
            .find(|v| v.id == id)
            .map(|v| (v.disk_path.clone(), v.filename.clone()))
    });

    let Some((path, filename)) = found else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "Không tìm thấy video đã xử lý trong phiên hiện tại." })),
        )
            .into_response();
    };

    match copy_file_to_clipboard(&path) {
        Ok(()) => Json(serde_json::json!({
            "ok": true,
            "filename": filename,
            "path": path.to_string_lossy()
        }))
        .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": err })),
        )
            .into_response(),
    }
}

async fn api_start_ocr(State(state): State<AppState>) -> impl IntoResponse {
    // Khóa atomic ocr_progress.write() suốt bước kiểm tra -> chiếm quyền chạy để loại bỏ TOCTOU khi 2 request đến cùng lúc.
    // (Thứ tự lock luôn giữ ocr_progress -> photos.read() chỉ tại đây; mọi chỗ khác đều đã thả photos trước khi chạm ocr_progress nên không deadlock.)
    let (jobs, start_gen, start_run_gen) = {
        let mut prog = match state.ocr_progress.write() {
            Ok(g) => g,
            Err(_) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({ "error": "Lỗi khóa trạng thái OCR." })),
                )
                    .into_response();
            }
        };
        if prog.running {
            return (StatusCode::ACCEPTED, Json(prog.clone())).into_response();
        }
        let jobs: Vec<(String, PathBuf)> = state
            .photos
            .read()
            .map(|g| {
                g.iter()
                    .map(|p| (p.id.clone(), p.disk_path.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let total = jobs.len();
        *prog = OcrProgress {
            running: total > 0,
            stopped: false,
            done: 0,
            total,
            from_cache: 0,
            errors: 0,
        };
        if total == 0 {
            return (StatusCode::OK, Json(prog.clone())).into_response();
        }
        let cache_gen = state.ocr_cache_generation.load(Ordering::Acquire);
        let run_gen = state.ocr_run_generation.load(Ordering::Acquire);
        (jobs, cache_gen, run_gen)
    };

    let bg_state = state.clone();
    tokio::task::spawn_blocking(move || {
        let mut cache = bg_state
            .ocr_cache
            .read()
            .map(|g| g.clone())
            .unwrap_or_default();
        let mut pending_entries: Vec<(PathBuf, String)> = Vec::new();
        let mut last_flush = Instant::now();
        let mut cancelled = false;
        let mut preserve_cache_on_stop = false;

        for (id, path) in jobs {
            // Nếu người dùng đã bấm "Xóa cache", dừng ngay và hủy mọi kết quả chờ lưu
            if bg_state.ocr_cache_generation.load(Ordering::Acquire) != start_gen {
                pending_entries.clear();
                cancelled = true;
                break;
            }
            // Nếu người dùng bấm "Dừng OCR" (hoặc quét thư mục mới), dừng mềm và vẫn giữ lại kết quả đã quét vào cache
            if bg_state.ocr_run_generation.load(Ordering::Acquire) != start_run_gen {
                cancelled = true;
                preserve_cache_on_stop = true;
                break;
            }

            let (text_opt, status, hit_cache, had_error) = if let Some(cached) = cache.get_valid(&path) {
                (
                    if cached.is_empty() { None } else { Some(cached) },
                    "cached".to_string(),
                    true,
                    false,
                )
            } else {
                match ocr::recognize_text(&path) {
                    Ok(text) => {
                        cache.insert(&path, text.clone());
                        pending_entries.push((path.clone(), text.clone()));
                        (
                            if text.is_empty() { None } else { Some(text) },
                            "done".to_string(),
                            false,
                            false,
                        )
                    }
                    Err(_) => (None, "error".to_string(), false, true),
                }
            };

            // Kiểm tra lại thế hệ ngay trước khi ghi vào state.photos & ocr_progress (vì recognize_text có thể mất 1-2s)
            if let Ok(mut photos) = bg_state.photos.write() {
                if bg_state.ocr_cache_generation.load(Ordering::Acquire) != start_gen {
                    pending_entries.clear();
                    cancelled = true;
                    break;
                }
                if bg_state.ocr_run_generation.load(Ordering::Acquire) != start_run_gen {
                    cancelled = true;
                    preserve_cache_on_stop = true;
                    break;
                }
                if let Some(item) = photos.iter_mut().find(|p| p.id == id) {
                    if !had_error {
                        item.record.ocr_text = text_opt;
                    }
                    item.record.ocr_status = status;
                }
            }

            if let Ok(mut prog) = bg_state.ocr_progress.write() {
                if bg_state.ocr_cache_generation.load(Ordering::Acquire) != start_gen {
                    pending_entries.clear();
                    cancelled = true;
                    break;
                }
                if bg_state.ocr_run_generation.load(Ordering::Acquire) != start_run_gen {
                    cancelled = true;
                    preserve_cache_on_stop = true;
                    break;
                }
                prog.done += 1;
                if hit_cache {
                    prog.from_cache += 1;
                }
                if had_error {
                    prog.errors += 1;
                }
            }

            // Debounce lưu định kỳ: ghi sau mỗi 25 ảnh mới HOẶC mỗi 5 giây để giảm tần suất ghi đĩa trên thư mục lớn
            if !pending_entries.is_empty()
                && (pending_entries.len() >= OCR_FLUSH_MAX_PENDING
                    || last_flush.elapsed() >= OCR_FLUSH_INTERVAL)
            {
                if !flush_ocr_entries_if_generation_matches(
                    &bg_state,
                    start_gen,
                    &mut pending_entries,
                ) {
                    cancelled = true;
                    break;
                }
                last_flush = Instant::now();
            }
        }

        if (!cancelled || preserve_cache_on_stop) && !pending_entries.is_empty() {
            let _ = flush_ocr_entries_if_generation_matches(
                &bg_state,
                start_gen,
                &mut pending_entries,
            );
        }

        // Chỉ tắt cờ running nếu cả 2 thế hệ chưa đổi (tránh ghi đè đợt OCR mới)
        if !cancelled {
            if let Ok(mut prog) = bg_state.ocr_progress.write() {
                if bg_state.ocr_cache_generation.load(Ordering::Acquire) == start_gen
                    && bg_state.ocr_run_generation.load(Ordering::Acquire) == start_run_gen
                {
                    prog.running = false;
                }
            }
        }
    });

    let current = state
        .ocr_progress
        .read()
        .map(|g| g.clone())
        .unwrap_or_default();
    (StatusCode::ACCEPTED, Json(current)).into_response()
}

/// Dừng mềm tác vụ OCR đang chạy mà KHÔNG xóa các kết quả OCR đã nhận diện hay cache RAM/đĩa.
async fn api_stop_ocr(State(state): State<AppState>) -> impl IntoResponse {
    state.ocr_run_generation.fetch_add(1, Ordering::AcqRel);
    let (was_running, snapshot) = match state.ocr_progress.write() {
        Ok(mut prog) => {
            let was_running = prog.running;
            prog.running = false;
            if was_running {
                prog.stopped = true;
            }
            (was_running, prog.clone())
        }
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": "Lỗi khóa trạng thái OCR." })),
            )
                .into_response();
        }
    };

    Json(serde_json::json!({
        "stopped": was_running,
        "progress": snapshot
    }))
    .into_response()
}

async fn api_ocr_status(State(state): State<AppState>) -> impl IntoResponse {
    let progress = state
        .ocr_progress
        .read()
        .map(|g| g.clone())
        .unwrap_or_default();
    let photos = state
        .photos
        .read()
        .map(|g| g.iter().map(|p| p.record.clone()).collect())
        .unwrap_or_default();
    Json(OcrStatusResponse { progress, photos })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OcrCacheStatusResponse {
    persist_disk: bool,
    mode: &'static str,
    entries_count: usize,
    cache_path: String,
    key_storage: &'static str,
    disk_file_exists: bool,
    legacy_plaintext_found: bool,
    legacy_plaintext_paths: Vec<String>,
    legacy_file_name: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OcrCacheModeResponse {
    #[serde(flatten)]
    status: OcrCacheStatusResponse,
    #[serde(skip_serializing_if = "Option::is_none")]
    corrupt_backup_path: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OcrCacheModeRequest {
    persist: bool,
    #[serde(default)]
    remove_disk: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OcrCacheClearRequest {
    #[serde(default)]
    remove_legacy: bool,
}

fn build_ocr_cache_status(state: &AppState) -> OcrCacheStatusResponse {
    let persist_disk = state.ocr_persist_disk.load(Ordering::Relaxed);
    let entries_count = state.ocr_cache.read().map(|g| g.len()).unwrap_or(0);
    let path_opt = state.resolve_ocr_cache_path().ok();
    let disk_file_exists = path_opt.as_ref().map(|p| p.is_file()).unwrap_or(false);
    let cache_path = path_opt
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let extra_dir = state.last_scanned_dir.read().ok().and_then(|g| g.clone());
    let legacy_paths: Vec<String> = ocr::legacy_plaintext_paths_in(extra_dir.as_deref())
        .into_iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();

    OcrCacheStatusResponse {
        persist_disk,
        mode: if persist_disk {
            "encrypted_disk"
        } else {
            "memory"
        },
        entries_count,
        cache_path,
        key_storage: ocr::key_storage_description(),
        disk_file_exists,
        legacy_plaintext_found: !legacy_paths.is_empty(),
        legacy_plaintext_paths: legacy_paths,
        legacy_file_name: ocr::LEGACY_OCR_CACHE_FILE,
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CapabilitiesResponse {
    exiftool_available: bool,
    ffmpeg_available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    exiftool_warning: Option<String>,
    os: &'static str,
    local_only: bool,
    root_scoped: bool,
}

fn build_capabilities_response(root_scoped: bool) -> CapabilitiesResponse {
    CapabilitiesResponse {
        exiftool_available: writer::is_exiftool_available(),
        ffmpeg_available: writer::is_ffmpeg_available(),
        exiftool_warning: writer::exiftool_version_warning(),
        os: env::consts::OS,
        local_only: true,
        root_scoped,
    }
}

async fn api_capabilities(State(state): State<AppState>) -> impl IntoResponse {
    let root_scoped = state.allowed_root.is_some();
    match tokio::task::spawn_blocking(move || build_capabilities_response(root_scoped)).await {
        Ok(resp) => Json(resp).into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": "Không thể kiểm tra công cụ hệ thống." })),
        )
            .into_response(),
    }
}

async fn api_refresh_capabilities(State(state): State<AppState>) -> impl IntoResponse {
    let root_scoped = state.allowed_root.is_some();
    match tokio::task::spawn_blocking(move || {
        writer::refresh_tool_capabilities();
        build_capabilities_response(root_scoped)
    })
    .await
    {
        Ok(resp) => Json(resp).into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": "Không thể làm mới trạng thái công cụ hệ thống." })),
        )
            .into_response(),
    }
}

async fn api_ocr_cache_status(State(state): State<AppState>) -> impl IntoResponse {
    let st = state.clone();
    match tokio::task::spawn_blocking(move || build_ocr_cache_status(&st)).await {
        Ok(resp) => Json(resp).into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": "Không thể kiểm tra trạng thái cache OCR." })),
        )
            .into_response(),
    }
}

async fn api_ocr_cache_set_mode(
    State(state): State<AppState>,
    Json(payload): Json<OcrCacheModeRequest>,
) -> impl IntoResponse {
    let want_persist = payload.persist;
    let remove_disk = payload.remove_disk;
    let st = state.clone();

    let work = tokio::task::spawn_blocking(move || -> Result<OcrCacheModeResponse, String> {
        let _disk_guard = st
            .ocr_disk_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut corrupt_backup_path = None;
        if want_persist {
            let cache_path = st.resolve_ocr_cache_path()?;
            // Đồng bộ với CLI: giữ nguyên file nếu lỗi khóa Keychain/DPAPI (fail-closed),
            // nhưng nếu đúng khóa mà ciphertext hỏng thì sao lưu sang .bak thay vì chặn người dùng.
            let (disk_cache, backup_opt) = OcrCache::try_load_or_backup(&cache_path, &ocr::OsKeyProvider)?;
            corrupt_backup_path = backup_opt.map(|p| p.to_string_lossy().into_owned());
            let merged = {
                let mut guard = st
                    .ocr_cache
                    .write()
                    .map_err(|_| "Lỗi khóa bộ nhớ cache OCR.".to_string())?;
                guard.merge_from(&disk_cache);
                guard.clone()
            };
            // Luôn kiểm tra và lưu ngay bản mã hóa AEAD (xác thực quyền Keychain/DPAPI tức thì)
            merged.save_encrypted(&cache_path)?;
            st.ocr_persist_disk.store(true, Ordering::Relaxed);
        } else {
            // Xóa file trên đĩa xong mới tắt cờ để nếu remove_disk lỗi thì trạng thái vẫn nhất quán
            if remove_disk {
                let cache_path = st.resolve_ocr_cache_path()?;
                let _ = ocr::remove_disk_cache(&cache_path)?;
            }
            st.ocr_persist_disk.store(false, Ordering::Relaxed);
        }
        Ok(OcrCacheModeResponse {
            status: build_ocr_cache_status(&st),
            corrupt_backup_path,
        })
    })
    .await;

    match work {
        Ok(Ok(status)) => Json(status).into_response(),
        Ok(Err(err)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": err })),
        )
            .into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": "Lỗi tác vụ nền khi đổi chế độ cache OCR." })),
        )
            .into_response(),
    }
}

async fn api_ocr_cache_clear(
    State(state): State<AppState>,
    Json(payload): Json<OcrCacheClearRequest>,
) -> impl IntoResponse {
    let st = state.clone();
    let remove_legacy = payload.remove_legacy;

    let work = tokio::task::spawn_blocking(
        move || -> Result<(OcrCacheStatusResponse, bool, bool, bool), String> {
            let _disk_guard = st
                .ocr_disk_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());

            // Tăng cả 2 thế hệ trước khi xóa để dừng ngay mọi đợt OCR đang chạy song song
            st.ocr_cache_generation.fetch_add(1, Ordering::AcqRel);
            st.ocr_run_generation.fetch_add(1, Ordering::AcqRel);
            let ocr_was_running = st.ocr_progress.read().map(|p| p.running).unwrap_or(false);

            // 1. Xóa sạch cache dedup trên RAM
            if let Ok(mut guard) = st.ocr_cache.write() {
                guard.clear();
            }
            // 2. Xóa sạch toàn bộ bản sao ocr_text đang giữ trong state.photos (tránh lộ qua /api/photos, /api/search, UI)
            if let Ok(mut photos) = st.photos.write() {
                for item in photos.iter_mut() {
                    item.record.ocr_text = None;
                    item.record.ocr_status = "pending".to_string();
                }
            }
            // 3. Reset tiến độ OCR về 0/0
            if let Ok(mut prog) = st.ocr_progress.write() {
                *prog = OcrProgress::default();
            }

            let disk_removed = match st.resolve_ocr_cache_path() {
                Ok(p) => ocr::remove_disk_cache(&p)?,
                Err(_) => false,
            };
            let extra_dir = st.last_scanned_dir.read().ok().and_then(|g| g.clone());
            let legacy_removed = if remove_legacy {
                ocr::remove_legacy_plaintext_in(extra_dir.as_deref())?
            } else {
                false
            };
            Ok((
                build_ocr_cache_status(&st),
                disk_removed,
                legacy_removed,
                ocr_was_running,
            ))
        },
    )
    .await;

    match work {
        Ok(Ok((status, disk_removed, legacy_removed, ocr_was_running))) => Json(serde_json::json!({
            "status": status,
            "diskRemoved": disk_removed,
            "legacyRemoved": legacy_removed,
            "clearedWhileOcrRunning": ocr_was_running
        }))
        .into_response(),
        Ok(Err(err)) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": err })),
        )
            .into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": "Lỗi tác vụ nền khi xóa cache OCR." })),
        )
            .into_response(),
    }
}

async fn api_search_photos(
    State(state): State<AppState>,
    Query(params): Query<SearchParams>,
) -> impl IntoResponse {
    let needle = normalize_vi(params.q.as_deref().unwrap_or("").trim());
    let records: Vec<PhotoRecord> = state
        .photos
        .read()
        .map(|g| {
            g.iter()
                .map(|p| p.record.clone())
                .filter(|r| {
                    if needle.is_empty() {
                        return true;
                    }
                    let hay = format!(
                        "{} {} {} {} {}",
                        r.filename,
                        r.path,
                        r.camera_make.as_deref().unwrap_or(""),
                        r.camera_model.as_deref().unwrap_or(""),
                        r.ocr_text.as_deref().unwrap_or("")
                    );
                    normalize_vi(&hay).contains(&needle)
                })
                .collect()
        })
        .unwrap_or_default();
    Json(records)
}

async fn api_list_photos(State(state): State<AppState>) -> impl IntoResponse {
    let records: Vec<PhotoRecord> = state
        .photos
        .read()
        .map(|g| g.iter().map(|p| p.record.clone()).collect())
        .unwrap_or_default();
    Json(records)
}

async fn api_serve_photo(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> impl IntoResponse {
    let disk_path = state
        .photos
        .read()
        .ok()
        .and_then(|g| g.iter().find(|p| p.id == id).map(|p| p.disk_path.clone()));

    let Some(path) = disk_path else {
        return (StatusCode::NOT_FOUND, "Not Found").into_response();
    };

    let mime = guess_mime(&path);
    stream_file_response(&path, mime, None).await
}


#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WriteMetadataResponse {
    saved_path: String,
    download_url: String,
    photo: PhotoRecord,
}

async fn api_write_metadata_copy(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Json(patch): Json<MetadataPatch>,
) -> impl IntoResponse {
    let src_path = state
        .photos
        .read()
        .ok()
        .and_then(|g| g.iter().find(|p| p.id == id).map(|p| p.disk_path.clone()));

    let Some(src_path) = src_path else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "Không tìm thấy ảnh trong phiên hiện tại." })),
        )
            .into_response();
    };

    let new_id = next_unique_id("edited");
    let id_for_bg = new_id.clone();
    let work = tokio::task::spawn_blocking(move || -> Result<(PathBuf, PhotoRecord), String> {
        let dst_path = write_metadata_copy(&src_path, &patch)?;
        let record = read_photo_record(&id_for_bg, &dst_path);
        Ok((dst_path, record))
    })
    .await;

    let (dst_path, record) = match work {
        Ok(Ok(pair)) => pair,
        Ok(Err(err)) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": err })),
            )
                .into_response();
        }
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": "Lỗi tác vụ nền khi ghi bản sao EXIF." })),
            )
                .into_response();
        }
    };
    let saved_path = dst_path.to_string_lossy().into_owned();
    let download_url = format!("/api/photo/{new_id}/download");

    if let Ok(mut guard) = state.photos.write() {
        guard.push(IndexedPhoto {
            id: new_id,
            disk_path: dst_path,
            record: record.clone(),
        });
    }

    Json(WriteMetadataResponse {
        saved_path,
        download_url,
        photo: record,
    })
    .into_response()
}

#[derive(Deserialize)]
struct StripBatchRequest {
    ids: Vec<String>,
}

#[derive(Deserialize)]
struct FilenameQueryParams {
    filename: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StripSingleResponse {
    saved_path: String,
    download_url: String,
    photo: PhotoRecord,
    method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    warning: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StripBatchItem {
    source_id: String,
    saved_path: String,
    download_url: String,
    photo: PhotoRecord,
    method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    warning: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StripBatchError {
    source_id: String,
    error: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StripBatchResponse {
    count: usize,
    failed: usize,
    warnings: usize,
    items: Vec<StripBatchItem>,
    errors: Vec<StripBatchError>,
}

fn next_unique_id(prefix: &str) -> String {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = COPY_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}-{ms}-{seq}")
}

async fn api_strip_metadata_copy(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Query(params): Query<FilenameQueryParams>,
) -> impl IntoResponse {
    let src_path = state
        .photos
        .read()
        .ok()
        .and_then(|g| g.iter().find(|p| p.id == id).map(|p| p.disk_path.clone()));

    let Some(src_path) = src_path else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "Không tìm thấy ảnh trong phiên hiện tại." })),
        )
            .into_response();
    };

    let custom_name = params.filename;
    let new_id = next_unique_id("clean");
    let new_id_for_work = new_id.clone();
    let work = tokio::task::spawn_blocking(move || {
        let result = strip_metadata_copy(&src_path, custom_name.as_deref())?;
        let record = read_photo_record(&new_id_for_work, &result.path);
        Ok::<_, String>((result, record))
    })
    .await;

    let (result, record) = match work {
        Ok(Ok(pair)) => pair,
        Ok(Err(err)) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": err })),
            )
                .into_response();
        }
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": "Lỗi tác vụ nền khi xóa EXIF ảnh." })),
            )
                .into_response();
        }
    };
    let saved_path = result.path.to_string_lossy().into_owned();
    let download_url = format!("/api/photo/{new_id}/download");

    if let Ok(mut guard) = state.photos.write() {
        guard.push(IndexedPhoto {
            id: new_id,
            disk_path: result.path,
            record: record.clone(),
        });
    }

    Json(StripSingleResponse {
        saved_path,
        download_url,
        photo: record,
        method: result.method,
        warning: result.warning,
    })
    .into_response()
}

async fn api_strip_metadata_batch(
    State(state): State<AppState>,
    Json(payload): Json<StripBatchRequest>,
) -> impl IntoResponse {
    if payload.ids.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "Chưa chọn ảnh nào để xóa EXIF." })),
        )
            .into_response();
    }

    let targets: Vec<(String, Option<PathBuf>)> = state
        .photos
        .read()
        .map(|g| {
            payload
                .ids
                .iter()
                .map(|id| {
                    let found = g.iter().find(|p| &p.id == id).map(|p| p.disk_path.clone());
                    (id.clone(), found)
                })
                .collect()
        })
        .unwrap_or_default();

    let work = tokio::task::spawn_blocking(move || {
        let mut items = Vec::new();
        let mut errors = Vec::new();
        let mut new_indexed = Vec::new();

        for (source_id, path_opt) in targets {
            let Some(src_path) = path_opt else {
                errors.push(StripBatchError {
                    source_id,
                    error: "Không tìm thấy ảnh trong phiên hiện tại.".to_string(),
                });
                continue;
            };

            match strip_metadata_copy(&src_path, None) {
                Ok(result) => {
                    let new_id = next_unique_id("clean");
                    let record = read_photo_record(&new_id, &result.path);
                    let saved_path = result.path.to_string_lossy().into_owned();
                    let download_url = format!("/api/photo/{new_id}/download");

                    new_indexed.push(IndexedPhoto {
                        id: new_id,
                        disk_path: result.path,
                        record: record.clone(),
                    });
                    items.push(StripBatchItem {
                        source_id,
                        saved_path,
                        download_url,
                        photo: record,
                        method: result.method,
                        warning: result.warning,
                    });
                }
                Err(err) => {
                    errors.push(StripBatchError {
                        source_id,
                        error: err,
                    });
                }
            }
        }

        (items, errors, new_indexed)
    })
    .await;

    let (items, errors, new_indexed) = match work {
        Ok(res) => res,
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": "Lỗi tác vụ nền khi xóa EXIF hàng loạt." })),
            )
                .into_response();
        }
    };

    if !new_indexed.is_empty() {
        if let Ok(mut guard) = state.photos.write() {
            guard.extend(new_indexed);
        }
    }

    let warnings = items.iter().filter(|it| it.warning.is_some()).count();

    Json(StripBatchResponse {
        count: items.len(),
        failed: errors.len(),
        warnings,
        items,
        errors,
    })
    .into_response()
}

async fn api_download_photo(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Query(params): Query<FilenameQueryParams>,
) -> impl IntoResponse {
    let found = state.photos.read().ok().and_then(|g| {
        g.iter()
            .find(|p| p.id == id)
            .map(|p| (p.disk_path.clone(), p.record.filename.clone()))
    });

    let Some((path, filename)) = found else {
        return (StatusCode::NOT_FOUND, "Not Found").into_response();
    };

    let mime = guess_mime(&path);
    let final_name = params
        .filename
        .as_deref()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or(&filename)
        .to_string();
    stream_file_response(&path, mime, Some(&final_name)).await
}

async fn api_copy_photo_to_clipboard(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> impl IntoResponse {
    let found = state.photos.read().ok().and_then(|g| {
        g.iter()
            .find(|p| p.id == id)
            .map(|p| (p.disk_path.clone(), p.record.filename.clone()))
    });

    let Some((path, filename)) = found else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "Không tìm thấy ảnh trong phiên hiện tại." })),
        )
            .into_response();
    };

    match copy_file_to_clipboard(&path) {
        Ok(()) => Json(serde_json::json!({
            "ok": true,
            "filename": filename,
            "path": path.to_string_lossy()
        }))
        .into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": err })),
        )
            .into_response(),
    }
}

async fn api_copy_uploaded_to_clipboard(
    State(state): State<AppState>,
    Query(params): Query<FilenameQueryParams>,
    body: Bytes,
) -> impl IntoResponse {
    if body.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "Dữ liệu ảnh trống." })),
        )
            .into_response();
    }

    let raw_name = params.filename.as_deref().unwrap_or("exif_map_copy.jpg");
    let safe_name: String = Path::new(raw_name)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("exif_map_copy.jpg")
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .collect();

    let clip_dir = state.clipboard_temp_dir.clone();
    let name_bg = safe_name.clone();
    let work = tokio::task::spawn_blocking(move || -> Result<PathBuf, String> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
            match fs::symlink_metadata(&clip_dir) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        return Err("Thư mục tạm clipboard không hợp lệ hoặc là symlink.".to_string());
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    fs::DirBuilder::new()
                        .mode(0o700)
                        .create(&clip_dir)
                        .map_err(|err| format!("Không thể tạo thư mục tạm clipboard: {err}"))?;
                }
                Err(e) => {
                    return Err(format!("Không thể kiểm tra thư mục tạm clipboard: {e}"));
                }
            }
            let _ = fs::set_permissions(&clip_dir, fs::Permissions::from_mode(0o700));
        }
        #[cfg(not(unix))]
        {
            writer::ensure_safe_output_dir(&clip_dir)?;
        }
        // Dọn các tệp tạm clipboard cũ trong cùng phiên trước khi ghi tệp mới để giảm thời gian lưu tạm
        let req_sub_dir = clip_dir.join(next_unique_id("c"));
        if let Ok(entries) = fs::read_dir(&clip_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p == req_sub_dir {
                    continue;
                }
                if p.is_dir() {
                    let _ = fs::remove_dir_all(p);
                } else if p.is_file() {
                    let _ = fs::remove_file(p);
                }
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            let mut db = fs::DirBuilder::new();
            db.mode(0o700).recursive(true);
            db.create(&req_sub_dir)
                .map_err(|e| format!("Không thể tạo thư mục tạm clipboard phiên hiện tại: {e}"))?;
        }
        #[cfg(not(unix))]
        {
            fs::create_dir_all(&req_sub_dir)
                .map_err(|e| format!("Không thể tạo thư mục tạm clipboard phiên hiện tại: {e}"))?;
        }
        let dst_path = req_sub_dir.join(&name_bg);
        {
            use std::io::Write;
            let mut opts = fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut f = opts
                .open(&dst_path)
                .map_err(|e| format!("Không thể tạo tệp tạm clipboard an toàn: {e}"))?;
            if let Err(e) = f.write_all(&body) {
                let _ = fs::remove_file(&dst_path);
                return Err(format!("Không thể ghi tệp tạm clipboard: {e}"));
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&dst_path, fs::Permissions::from_mode(0o600));
        }
        if let Err(e) = copy_file_to_clipboard(&dst_path) {
            let _ = fs::remove_file(&dst_path);
            return Err(e);
        }
        Ok(dst_path)
    })
    .await;

    match work {
        Ok(Ok(dst_path)) => Json(serde_json::json!({
            "ok": true,
            "filename": safe_name,
            "path": dst_path.to_string_lossy()
        }))
        .into_response(),
        Ok(Err(err)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": err })),
        )
            .into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": "Lỗi tác vụ nền khi sao chép tệp vào clipboard." })),
        )
            .into_response(),
    }
}

#[derive(Deserialize, Default)]
struct GeoJsonQuery {
    include_path: Option<String>,
    include_ocr: Option<String>,
}

fn parse_truthy_param(val: Option<&str>) -> bool {
    matches!(
        val.map(|s| s.trim().to_ascii_lowercase()).as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
}

async fn api_geojson(
    State(state): State<AppState>,
    Query(query): Query<GeoJsonQuery>,
) -> impl IntoResponse {
    let opts = GeoJsonOptions {
        include_path: parse_truthy_param(query.include_path.as_deref()),
        include_ocr: parse_truthy_param(query.include_ocr.as_deref()),
    };
    let features: Vec<Feature> = state
        .photos
        .read()
        .map(|g| {
            g.iter()
                .filter_map(|p| record_to_feature(&p.record, opts))
                .collect()
        })
        .unwrap_or_default();

    Json(FeatureCollection {
        kind: "FeatureCollection",
        features,
    })
}

fn run_cli(
    input_arg: &str,
    output_arg: Option<&str>,
    ocr_query: Option<String>,
    persist_ocr_cache: bool,
    geojson_opts: GeoJsonOptions,
) {
    let input_path = Path::new(input_arg);
    if !input_path.exists() {
        eprintln!("Lỗi: Không tìm thấy đường dẫn '{}'", input_path.display());
        process::exit(1);
    }

    let initial_cache_path = if persist_ocr_cache {
        match ocr::default_encrypted_cache_path() {
            Ok(p) => Some(p),
            Err(err) => {
                eprintln!("⚠️ Không thể xác định thư mục cache OCR mã hóa ({err}); chạy chế độ chỉ lưu RAM.");
                None
            }
        }
    } else {
        None
    };

    // Bảo vệ tệp cache cũ: nếu lỗi khóa (Keychain/DPAPI từ chối) -> giữ nguyên tệp cũ và chạy RAM-only;
    // nếu khóa mở được nhưng tệp cache hỏng -> sao lưu sang `.bak` trước khi tạo mới.
    let (mut cache, cache_path_opt) = match initial_cache_path {
        Some(p) => match OcrCache::try_load_or_backup(&p, &ocr::OsKeyProvider) {
            Ok((loaded, Some(bak_path))) => {
                eprintln!(
                    "⚠️ Tệp cache OCR mã hóa bị lỗi giải mã; đã sao lưu bản cũ sang '{}' và tạo cache mới.",
                    bak_path.display()
                );
                (loaded, Some(p))
            }
            Ok((loaded, None)) => (loaded, Some(p)),
            Err(err) => {
                eprintln!(
                    "⚠️ Không thể mở khóa cache OCR mã hóa ({err}). Tệp cache cũ được giữ nguyên; chạy phiên này ở chế độ Chỉ lưu RAM."
                );
                (OcrCache::default(), None)
            }
        },
        None => (OcrCache::default(), None),
    };
    let mut unsaved_ocr_count = 0usize;
    let mut last_flush = Instant::now();
    let needle = ocr_query.as_deref().map(normalize_vi);

    let limits = ScanLimits::from_env();
    let scan_outcome = collect_image_paths_with_limits(input_path, limits);
    if scan_outcome.truncated {
        eprintln!(
            "⚠️ Đạt giới hạn quét tối đa {} ảnh (EXIF_MAP_MAX_SCAN_FILES). Một số ảnh còn lại chưa được quét.",
            limits.max_files
        );
    }
    if scan_outcome.skipped_oversize > 0 {
        eprintln!(
            "⚠️ Đã bỏ qua {} tệp vượt ngưỡng dung lượng {} MB (EXIF_MAP_MAX_IMAGE_BYTES).",
            scan_outcome.skipped_oversize,
            limits.max_image_bytes / (1024 * 1024)
        );
    }
    let image_paths = scan_outcome.paths;
    let total_files = image_paths.len();
    let mut features = Vec::new();
    let mut skipped = 0usize;

    for (idx, path) in image_paths.iter().enumerate() {
        let mut rec = read_photo_record(&format!("cli-{idx}"), path);

        if let Some(ref q) = needle {
            let text = if let Some(cached) = cache.get_valid(path) {
                cached
            } else {
                match ocr::recognize_text(path) {
                    Ok(t) => {
                        cache.insert(path, t.clone());
                        unsaved_ocr_count += 1;
                        if unsaved_ocr_count >= OCR_FLUSH_MAX_PENDING
                            || last_flush.elapsed() >= OCR_FLUSH_INTERVAL
                        {
                            if let Some(ref p) = cache_path_opt {
                                if let Err(err) = cache.save_encrypted(p) {
                                    eprintln!("⚠️ Không thể lưu định kỳ cache OCR mã hóa: {err}");
                                }
                            }
                            unsaved_ocr_count = 0;
                            last_flush = Instant::now();
                        }
                        t
                    }
                    Err(_) => String::new(),
                }
            };
            if !normalize_vi(&text).contains(q) {
                skipped += 1;
                continue;
            }
            rec.ocr_text = if text.is_empty() { None } else { Some(text) };
        }

        match record_to_feature(&rec, geojson_opts) {
            Some(f) => features.push(f),
            None => skipped += 1,
        }
    }

    if unsaved_ocr_count > 0 {
        if let Some(ref p) = cache_path_opt {
            if let Err(err) = cache.save_encrypted(p) {
                eprintln!("⚠️ Không thể lưu cache OCR mã hóa: {err}");
            }
        }
    }

    let collection = FeatureCollection {
        kind: "FeatureCollection",
        features,
    };

    let json = serde_json::to_string_pretty(&collection).expect("Lỗi serialize GeoJSON");
    if let Some(output_path) = output_arg {
        fs::write(output_path, &json).expect("Lỗi ghi tệp GeoJSON");
        restrict_private_file_permissions(Path::new(output_path));
        eprintln!(
            "Đã xuất {} điểm GPS vào '{}' (quét {} ảnh, bỏ qua {} ảnh).",
            collection.features.len(),
            output_path,
            total_files,
            skipped
        );
    } else {
        println!("{json}");
        eprintln!(
            "Đã xuất {} điểm GPS (quét {} ảnh, bỏ qua {} ảnh).",
            collection.features.len(),
            total_files,
            skipped
        );
    }
}

fn record_to_feature(rec: &PhotoRecord, opts: GeoJsonOptions) -> Option<Feature> {
    let (lat, lon) = (rec.lat?, rec.lon?);
    let mut coordinates = vec![lon, lat];
    if let Some(alt) = rec.altitude {
        coordinates.push(alt);
    }
    Some(Feature {
        kind: "Feature",
        geometry: Geometry {
            kind: "Point",
            coordinates,
        },
        properties: Properties {
            filename: rec.filename.clone(),
            path: if opts.include_path {
                Some(rec.path.clone())
            } else {
                None
            },
            datetime: rec.datetime.clone(),
            camera_make: rec.camera_make.clone(),
            camera_model: rec.camera_model.clone(),
            altitude: rec.altitude,
            ocr_text: if opts.include_ocr {
                rec.ocr_text.clone()
            } else {
                None
            },
        },
    })
}

#[allow(dead_code)]
fn collect_image_paths(input: &Path) -> Vec<PathBuf> {
    collect_image_paths_with_limits(input, ScanLimits::from_env()).paths
}

fn collect_image_paths_with_limits(input: &Path, limits: ScanLimits) -> CollectImagesOutcome {
    if input.is_file() {
        let size = fs::metadata(input).map(|m| m.len()).unwrap_or(0);
        if size > limits.max_image_bytes {
            return CollectImagesOutcome {
                paths: Vec::new(),
                truncated: false,
                skipped_oversize: 1,
            };
        }
        return CollectImagesOutcome {
            paths: vec![input.to_path_buf()],
            truncated: false,
            skipped_oversize: 0,
        };
    }

    let mut paths = Vec::new();
    let mut truncated = false;
    let mut skipped_oversize = 0usize;

    let walker = WalkDir::new(input)
        .max_depth(limits.max_depth)
        .into_iter()
        .filter_entry(|e| {
            if e.depth() > 0 && e.file_type().is_dir() {
                if let Some(name) = e.file_name().to_str() {
                    if name.eq_ignore_ascii_case("exif_map_clean")
                        || name.eq_ignore_ascii_case("exif_map_edited")
                    {
                        return false;
                    }
                }
            }
            true
        });

    for entry in walker.filter_map(Result::ok) {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.into_path();
        if !is_supported_image(&path) {
            continue;
        }
        let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        if size > limits.max_image_bytes {
            skipped_oversize += 1;
            continue;
        }
        if paths.len() >= limits.max_files {
            truncated = true;
            break;
        }
        paths.push(path);
    }

    CollectImagesOutcome {
        paths,
        truncated,
        skipped_oversize,
    }
}

fn is_supported_image(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| SUPPORTED_EXTS.contains(&ext.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

fn guess_mime(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => "image/png",
        Some("webp") => "image/webp",
        Some("tif" | "tiff") => "image/tiff",
        Some("avif") => "image/avif",
        Some("heic" | "heif") => "image/heic",
        Some("mp4" | "m4v") => "video/mp4",
        Some("mov") => "video/quicktime",
        Some("mkv") => "video/x-matroska",
        Some("webm") => "video/webm",
        Some("avi") => "video/x-msvideo",
        Some("3gp") => "video/3gpp",
        _ => "image/jpeg",
    }
}

fn read_photo_record(id: &str, path: &Path) -> PhotoRecord {
    let size_bytes = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let filename = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();

    let mut rec = PhotoRecord {
        id: id.to_string(),
        filename,
        path: path.to_string_lossy().into_owned(),
        size_bytes,
        thumb_url: format!("/api/photo/{id}"),
        lat: None,
        lon: None,
        altitude: None,
        datetime: None,
        camera_make: None,
        camera_model: None,
        focal_length: None,
        f_number: None,
        iso: None,
        ocr_text: None,
        ocr_status: "pending".to_string(),
    };

    let Ok(file) = File::open(path) else {
        return rec;
    };
    let mut reader = BufReader::new(file);
    let Ok(exif) = Reader::new().read_from_container(&mut reader) else {
        return rec;
    };

    if let (Some(lat_dms), Some(lon_dms)) = (
        extract_dms(&exif, Tag::GPSLatitude),
        extract_dms(&exif, Tag::GPSLongitude),
    ) {
        let lat_ref = extract_ascii_ref(&exif, Tag::GPSLatitudeRef).unwrap_or('N');
        let lon_ref = extract_ascii_ref(&exif, Tag::GPSLongitudeRef).unwrap_or('E');
        if let (Some(lat), Some(lon)) = (
            dms_to_decimal(lat_dms, lat_ref == 'S'),
            dms_to_decimal(lon_dms, lon_ref == 'W'),
        ) {
            if (-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon) {
                rec.lat = Some(lat);
                rec.lon = Some(lon);
            }
        }
    }

    rec.altitude = extract_altitude(&exif);
    rec.datetime = extract_string(&exif, Tag::DateTimeOriginal)
        .or_else(|| extract_string(&exif, Tag::DateTime));
    rec.camera_make = extract_string(&exif, Tag::Make);
    rec.camera_model = extract_string(&exif, Tag::Model);
    rec.focal_length = extract_string(&exif, Tag::FocalLength);
    rec.f_number = extract_string(&exif, Tag::FNumber);
    rec.iso = exif
        .get_field(Tag::PhotographicSensitivity, In::PRIMARY)
        .and_then(|f| f.value.get_uint(0));

    rec
}

fn rational_to_f64(r: &Rational) -> Option<f64> {
    if r.denom == 0 {
        None
    } else {
        Some(r.num as f64 / r.denom as f64)
    }
}

fn dms_to_decimal(dms: &[Rational], is_negative: bool) -> Option<f64> {
    if dms.len() < 3 {
        return None;
    }
    let degrees = rational_to_f64(&dms[0])?;
    let minutes = rational_to_f64(&dms[1])?;
    let seconds = rational_to_f64(&dms[2])?;
    let decimal = degrees + (minutes / 60.0) + (seconds / 3600.0);
    Some(if is_negative { -decimal } else { decimal })
}

fn extract_dms(exif: &Exif, tag: Tag) -> Option<&[Rational]> {
    let field = exif.get_field(tag, In::PRIMARY)?;
    match &field.value {
        Value::Rational(v) if v.len() >= 3 => Some(v.as_slice()),
        _ => None,
    }
}

fn extract_ascii_ref(exif: &Exif, tag: Tag) -> Option<char> {
    let field = exif.get_field(tag, In::PRIMARY)?;
    match &field.value {
        Value::Ascii(vecs) => vecs
            .first()
            .and_then(|v| v.first())
            .map(|&b| (b as char).to_ascii_uppercase()),
        _ => None,
    }
}

fn extract_altitude(exif: &Exif) -> Option<f64> {
    let alt_field = exif.get_field(Tag::GPSAltitude, In::PRIMARY)?;
    let alt = match &alt_field.value {
        Value::Rational(v) => v.first().and_then(rational_to_f64),
        _ => None,
    }?;

    let below_sea_level = exif
        .get_field(Tag::GPSAltitudeRef, In::PRIMARY)
        .and_then(|f| match &f.value {
            Value::Byte(v) => v.first().copied(),
            _ => None,
        })
        == Some(1);

    Some(if below_sea_level { -alt } else { alt })
}

fn extract_string(exif: &Exif, tag: Tag) -> Option<String> {
    let field = exif.get_field(tag, In::PRIMARY)?;
    let cleaned = field.display_value().to_string();
    let trimmed = cleaned.trim().trim_matches('"').trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_dms_to_decimal_hanoi() {
        let lat_dms = [
            Rational { num: 21, denom: 1 },
            Rational { num: 1, denom: 1 },
            Rational { num: 44, denom: 1 },
        ];
        let lat = dms_to_decimal(&lat_dms, false).unwrap();
        assert!((lat - 21.02889).abs() < 1e-4);
    }

    #[test]
    fn test_dms_zero_denominator_returns_none() {
        let dms = [
            Rational { num: 10, denom: 0 },
            Rational { num: 0, denom: 1 },
            Rational { num: 0, denom: 1 },
        ];
        assert!(dms_to_decimal(&dms, false).is_none());
    }

    #[test]
    fn test_constant_time_eq_and_random_token() {
        let t1 = generate_random_token();
        let t2 = generate_random_token();
        assert_eq!(t1.len(), 64);
        assert_ne!(t1, t2);
        assert!(constant_time_eq(t1.as_bytes(), t1.as_bytes()));
        assert!(!constant_time_eq(t1.as_bytes(), t2.as_bytes()));
        assert!(!constant_time_eq(b"abc", b"abcd"));
    }

    async fn send_raw_http(port: u16, raw_req: String) -> String {
        use std::io::{Read, Write};
        use std::net::TcpStream;
        tokio::task::spawn_blocking(move || {
            let mut stream = TcpStream::connect(format!("127.0.0.1:{port}"))
                .expect("Không thể kết nối server test");
            stream
                .write_all(raw_req.as_bytes())
                .expect("Không thể gửi request");
            let mut resp = Vec::new();
            stream
                .read_to_end(&mut resp)
                .expect("Không thể đọc response");
            String::from_utf8_lossy(&resp).into_owned()
        })
        .await
        .expect("Lỗi task TCP test")
    }

    #[tokio::test]
    async fn test_api_security_middleware() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Không thể bind cổng ngẫu nhiên");
        let port = listener.local_addr().unwrap().port();
        let token = generate_random_token();
        let state = AppState::new(port, token.clone());
        let boot_state = state.security.boot.clone();
        let boot_secret = boot_state.current_secret();
        let ui_cookie = state.security.ui_cookie_token.clone();
        let media_cookie = state.security.media_cookie_token.clone();
        let app = build_router(state);

        let server_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let r_bad_host = send_raw_http(
            port,
            format!("GET /api/photos HTTP/1.1\r\nHost: evil.com:{port}\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(r_bad_host.starts_with("HTTP/1.1 403"));

        let r_bad_origin = send_raw_http(
            port,
            format!("GET /api/photos HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: https://evil.com\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(r_bad_origin.starts_with("HTTP/1.1 403"));

        let r_cross_site = send_raw_http(
            port,
            format!("GET /api/photos HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nSec-Fetch-Site: cross-site\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(r_cross_site.starts_with("HTTP/1.1 403"));

        let body = r#"{"folder":"/duong/dan/khong/ton/tai"}"#;
        let r_no_token = send_raw_http(
            port,
            format!("POST /api/scan HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()),
        )
        .await;
        assert!(r_no_token.starts_with("HTTP/1.1 401"));

        let r_ok_post = send_raw_http(
            port,
            format!("POST /api/scan HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nX-Exif-Map-Token: {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()),
        )
        .await;
        assert!(r_ok_post.starts_with("HTTP/1.1 400"));
        assert!(r_ok_post.to_ascii_lowercase().contains("x-content-type-options: nosniff"));
        assert!(r_ok_post.to_ascii_lowercase().contains("cache-control: no-store"));

        let r_get_no_token = send_raw_http(
            port,
            format!("GET /api/photos HTTP/1.1\r\nHost: localhost:{port}\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(r_get_no_token.starts_with("HTTP/1.1 401"));

        let r_ok_get = send_raw_http(
            port,
            format!("GET /api/photos HTTP/1.1\r\nHost: localhost:{port}\r\nX-Exif-Map-Token: {token}\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(r_ok_get.starts_with("HTTP/1.1 200"));
        assert!(r_ok_get.to_ascii_lowercase().contains("x-content-type-options: nosniff"));
        assert!(r_ok_get.to_ascii_lowercase().contains("cache-control: no-store"));

        let r_index_evil_host = send_raw_http(
            port,
            format!("GET / HTTP/1.1\r\nHost: evil.com:{port}\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(r_index_evil_host.starts_with("HTTP/1.1 403"));

        // GET / không có ?boot= hoặc cookie phiên -> phải chặn 403 và không lộ token
        let r_index_no_boot = send_raw_http(
            port,
            format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(r_index_no_boot.starts_with("HTTP/1.1 403"));
        assert!(!r_index_no_boot.contains(&token));
        assert!(!r_index_no_boot.to_ascii_lowercase().contains("set-cookie:"));

        // GET / với ?boot= sai -> 403
        let r_index_bad_boot = send_raw_http(
            port,
            format!("GET /?boot=wrong_secret HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(r_index_bad_boot.starts_with("HTTP/1.1 403"));
        assert!(!r_index_bad_boot.contains(&token));

        // GET / với ?boot= hợp lệ lần 1 -> 200 + cấp token & 2 cookie tách biệt + Referrer-Policy
        let r_index = send_raw_http(
            port,
            format!("GET /?boot={boot_secret} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(r_index.starts_with("HTTP/1.1 200"));
        let r_index_lc = r_index.to_ascii_lowercase();
        assert!(r_index_lc.contains("content-security-policy:"));
        assert!(r_index_lc.contains("referrer-policy: no-referrer"));
        assert!(r_index_lc.contains("set-cookie: exif_map_ui="));
        assert!(r_index_lc.contains("set-cookie: exif_map_session="));
        assert!(r_index.contains(&token));
        assert!(!r_index.contains(TOKEN_PLACEHOLDER));
        assert!(!r_index.contains(CSP_NONCE_PLACEHOLDER));

        // Kiểm tra Max-Age=3600 (60 phút)
        assert!(r_index_lc.contains("max-age=3600"));

        // Dùng lại ?boot= lần 2 (không có cookie UI) -> phải bị chặn 403 (dùng 1 lần)
        let r_boot_replay = send_raw_http(
            port,
            format!("GET /?boot={boot_secret} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(r_boot_replay.starts_with("HTTP/1.1 403"));
        assert!(!r_boot_replay.contains(&token));

        // Cấp lại link ?boot= mới từ Terminal (Enter) -> không cần restart vẫn mở lại được 200
        let reissued_boot = boot_state.reissue();
        assert_ne!(reissued_boot, boot_secret);
        let r_boot_reissued = send_raw_http(
            port,
            format!("GET /?boot={reissued_boot} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(r_boot_reissued.starts_with("HTTP/1.1 200"));
        assert!(r_boot_reissued.contains(&token));

        // Cookie media exif_map_session KHÔNG được phép đọc / lấy token -> 403
        let r_media_cookie_on_root = send_raw_http(
            port,
            format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: exif_map_session={media_cookie}\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(r_media_cookie_on_root.starts_with("HTTP/1.1 403"));
        assert!(!r_media_cookie_on_root.contains(&token));

        // Tải lại GET / với cookie UI exif_map_ui hợp lệ -> 200
        let r_index_reload = send_raw_http(
            port,
            format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: exif_map_ui={ui_cookie}\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(r_index_reload.starts_with("HTTP/1.1 200"));
        assert!(r_index_reload.contains(&token));

        // Sliding session cookie: gọi API hợp lệ với X-Exif-Map-Token phải tự động gia hạn cả 2 cookie 60 phút
        let r_api_slide = send_raw_http(
            port,
            format!("GET /api/photos HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Exif-Map-Token: {token}\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(r_api_slide.starts_with("HTTP/1.1 200"));
        let r_api_slide_lc = r_api_slide.to_ascii_lowercase();
        assert!(r_api_slide_lc.contains("set-cookie: exif_map_ui="));
        assert!(r_api_slide_lc.contains("set-cookie: exif_map_session="));
        assert!(r_api_slide_lc.contains("max-age=3600"));

        let r_vendor = send_raw_http(
            port,
            format!("GET /vendor/leaflet.js HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(r_vendor.starts_with("HTTP/1.1 200"));

        server_handle.abort();
    }

    #[tokio::test]
    async fn test_video_api_security_and_non_destructive_strip() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Không thể bind cổng ngẫu nhiên");
        let port = listener.local_addr().unwrap().port();
        let token = generate_random_token();
        let app = build_router(AppState::new(port, token.clone()));

        let server_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // Tạo tệp MP4 giả trong thư mục tạm để test end-to-end
        let tmp_dir = std::env::temp_dir().join(format!("exif_map_vid_test_{}", next_unique_id("t")));
        fs::create_dir_all(&tmp_dir).unwrap();
        let src_mp4 = tmp_dir.join("sample_clip.mp4");

        let mut mp4 = Vec::new();
        let push_box = |dst: &mut Vec<u8>, tag: &[u8; 4], payload: &[u8]| {
            let sz = (8 + payload.len()) as u32;
            dst.extend_from_slice(&sz.to_be_bytes());
            dst.extend_from_slice(tag);
            dst.extend_from_slice(payload);
        };
        push_box(&mut mp4, b"ftyp", b"isom\x00\x00\x02\x00isommp41");
        let mut udta = Vec::new();
        push_box(&mut udta, &[0xA9, b'x', b'y', b'z'], b"\x00\x12\x15\xC7+21.0285+105.8542/");
        let mut moov = Vec::new();
        let mut mvhd = vec![0u8; 100];
        mvhd[4..8].copy_from_slice(&3_875_500_800u32.to_be_bytes());
        push_box(&mut moov, b"mvhd", &mvhd);
        push_box(&mut moov, b"udta", &udta);
        push_box(&mut mp4, b"moov", &moov);
        push_box(&mut mp4, b"mdat", b"RAW_VIDEO_FRAMES_123456");
        fs::write(&src_mp4, &mp4).unwrap();

        let body = serde_json::json!({ "path": src_mp4.to_string_lossy() }).to_string();

        // Thiếu token -> 401
        let r_unauth = send_raw_http(
            port,
            format!(
                "POST /api/video/strip HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            ),
        )
        .await;
        assert!(r_unauth.starts_with("HTTP/1.1 401"));

        // Đủ token + Host + Origin -> 200 và tạo bản sao sạch trong exif_map_clean/
        let r_ok = send_raw_http(
            port,
            format!(
                "POST /api/video/strip HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nX-Exif-Map-Token: {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            ),
        )
        .await;
        assert!(r_ok.starts_with("HTTP/1.1 200"), "Nhận phản hồi bất ngờ: {r_ok}");
        assert!(r_ok.contains("exif_map_clean"));

        // File gốc phải còn nguyên GPS (không bao giờ bị ghi đè)
        let orig_after = fs::read(&src_mp4).unwrap();
        assert_eq!(orig_after, mp4);

        let _ = fs::remove_dir_all(&tmp_dir);
        server_handle.abort();
    }


    #[tokio::test]
    async fn test_video_censor_api_security_checks() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Không thể bind cổng ngẫu nhiên");
        let port = listener.local_addr().unwrap().port();
        let token = generate_random_token();
        let app = build_router(AppState::new(port, token.clone()));

        let server_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let body = r#"{"path":"/khong/ton/tai.mp4","regions":[{"style":"pixel","blockSize":22,"startTime":0,"endTime":1,"keyframes":[{"t":0,"x":0.1,"y":0.1,"w":0.2,"h":0.2}]}]}"#;

        // Thiếu token -> 401
        let r_unauth = send_raw_http(
            port,
            format!(
                "POST /api/video/censor HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            ),
        )
        .await;
        assert!(r_unauth.starts_with("HTTP/1.1 401"));

        // Đủ token nhưng đường dẫn không tồn tại -> 400
        let r_bad_path = send_raw_http(
            port,
            format!(
                "POST /api/video/censor HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nX-Exif-Map-Token: {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            ),
        )
        .await;
        assert!(r_bad_path.starts_with("HTTP/1.1 400"));

        server_handle.abort();
    }

    #[tokio::test]
    async fn test_ocr_cache_api_defaults_to_memory_and_enforces_token() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = generate_random_token();

        // Cách ly hoàn toàn vào thư mục tạm — không bao giờ đụng tới ~/Library/Caches/exif_map/ocr_cache.enc thật
        let temp_dir = env::temp_dir().join(format!(
            "exif_map_test_cache_{}_{}",
            process::id(),
            &token[..8]
        ));
        fs::create_dir_all(&temp_dir).unwrap();
        let temp_cache_file = temp_dir.join("ocr_cache.enc");
        fs::write(&temp_cache_file, b"sentinel_test_blob").unwrap();

        let state = AppState::new(port, token.clone()).with_ocr_cache_path(temp_cache_file.clone());
        // Nạp sẵn 1 ảnh có chữ OCR nhạy cảm & tiến độ 5/10 để kiểm chứng P0 clear xóa sạch RAM + reset progress
        if let Ok(mut photos) = state.photos.write() {
            photos.push(IndexedPhoto {
                id: "local-0".to_string(),
                disk_path: temp_dir.join("cccd.jpg"),
                record: PhotoRecord {
                    id: "local-0".to_string(),
                    filename: "cccd.jpg".to_string(),
                    path: "cccd.jpg".to_string(),
                    size_bytes: 123,
                    thumb_url: "/api/photo/local-0".to_string(),
                    lat: None,
                    lon: None,
                    altitude: None,
                    datetime: None,
                    camera_make: None,
                    camera_model: None,
                    focal_length: None,
                    f_number: None,
                    iso: None,
                    ocr_text: Some("CCCD 012345678901".to_string()),
                    ocr_status: "done".to_string(),
                },
            });
        }
        if let Ok(mut prog) = state.ocr_progress.write() {
            prog.done = 5;
            prog.total = 10;
        }
        let app = build_router(state);

        let server_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // 1. GET /api/ocr/cache/status thiếu token -> 401; đủ token -> trả trạng thái chỉ lưu RAM & báo rõ còn tệp trên đĩa
        let r_status_unauth = send_raw_http(
            port,
            format!(
                "GET /api/ocr/cache/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(r_status_unauth.starts_with("HTTP/1.1 401"));

        let r_status = send_raw_http(
            port,
            format!(
                "GET /api/ocr/cache/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Exif-Map-Token: {token}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(r_status.starts_with("HTTP/1.1 200"));
        assert!(r_status.contains("\"persistDisk\":false"));
        assert!(r_status.contains("\"mode\":\"memory\""));
        assert!(r_status.contains("\"diskFileExists\":true"));

        // 2. POST đổi chế độ thiếu token -> 401
        let mode_body = r#"{"persist":false}"#;
        let r_unauth = send_raw_http(
            port,
            format!(
                "POST /api/ocr/cache/mode HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{mode_body}",
                mode_body.len()
            ),
        )
        .await;
        assert!(r_unauth.starts_with("HTTP/1.1 401"));

        // 3. POST tắt lưu đĩa kèm removeDisk:true -> xóa tệp tạm trên đĩa (P1)
        let mode_del_body = r#"{"persist":false,"removeDisk":true}"#;
        let r_mode_del = send_raw_http(
            port,
            format!(
                "POST /api/ocr/cache/mode HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nX-Exif-Map-Token: {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{mode_del_body}",
                mode_del_body.len()
            ),
        )
        .await;
        assert!(r_mode_del.starts_with("HTTP/1.1 200"));
        assert!(r_mode_del.contains("\"diskFileExists\":false"));
        assert!(!temp_cache_file.exists());

        // Tạo lại tệp tạm rồi kiểm tra POST /api/ocr/cache/clear (P0: xóa cả RAM photos.ocr_text + reset progress + xóa đĩa)
        fs::write(&temp_cache_file, b"sentinel_test_blob_2").unwrap();
        let clear_body = r#"{"removeLegacy":false}"#;
        let r_clear = send_raw_http(
            port,
            format!(
                "POST /api/ocr/cache/clear HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nX-Exif-Map-Token: {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{clear_body}",
                clear_body.len()
            ),
        )
        .await;
        assert!(r_clear.starts_with("HTTP/1.1 200"));
        assert!(r_clear.contains("\"entriesCount\":0"));
        assert!(r_clear.contains("\"diskRemoved\":true"));
        assert!(!temp_cache_file.exists(), "Tệp cache tạm của test phải đã bị xóa");

        // Xác minh P0: /api/photos, /api/search và /api/ocr/status không còn chữ nhạy cảm & progress đã reset 0/0
        let r_photos = send_raw_http(
            port,
            format!(
                "GET /api/photos HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Exif-Map-Token: {token}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(r_photos.starts_with("HTTP/1.1 200"));
        assert!(!r_photos.contains("012345678901"), "ocr_text trong state.photos phải đã bị xóa sạch");
        assert!(r_photos.contains("\"ocrStatus\":\"pending\""));

        let r_search = send_raw_http(
            port,
            format!(
                "GET /api/search?q=012345678901 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Exif-Map-Token: {token}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(r_search.starts_with("HTTP/1.1 200"));
        assert!(!r_search.contains("cccd.jpg"), "Tìm kiếm không được ra chữ OCR sau khi đã xóa cache");

        let r_ocr_st = send_raw_http(
            port,
            format!(
                "GET /api/ocr/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Exif-Map-Token: {token}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(r_ocr_st.starts_with("HTTP/1.1 200"));
        assert!(r_ocr_st.contains("\"done\":0"));
        assert!(r_ocr_st.contains("\"total\":0"));

        server_handle.abort();
        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_ocr_cache_generation_prevents_resurrection_after_clear() {
        let token = generate_random_token();
        let temp_dir = env::temp_dir().join(format!(
            "exif_map_test_gen_{}_{}",
            process::id(),
            &token[..8]
        ));
        fs::create_dir_all(&temp_dir).unwrap();
        let dummy_img = temp_dir.join("sample.jpg");
        fs::write(&dummy_img, b"fake_jpg_bytes").unwrap();
        let temp_cache_file = temp_dir.join("ocr_cache.enc");

        let state = AppState::new_with_ocr_persist(3030, token, true)
            .with_ocr_cache_path(temp_cache_file.clone());
        let start_gen = state.ocr_cache_generation.load(Ordering::Acquire);

        // Giả lập người dùng bấm "Xóa cache" giữa lúc đợt OCR đang chạy
        state.ocr_cache_generation.fetch_add(1, Ordering::AcqRel);

        let mut pending = vec![(dummy_img, "Nội dung nhạy cảm cần xóa".to_string())];
        let flushed = flush_ocr_entries_if_generation_matches(&state, start_gen, &mut pending);

        assert!(!flushed, "Đợt OCR cũ không được phép ghi lại sau khi người dùng đã xóa cache");
        assert!(pending.is_empty());
        assert_eq!(state.ocr_cache.read().unwrap().len(), 0);
        assert!(
            !temp_cache_file.exists(),
            "Không được tạo lại tệp cache mã hóa trên đĩa sau khi đã xóa"
        );

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn test_capabilities_endpoint_returns_tool_flags() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = generate_random_token();
        let app = build_router(AppState::new(port, token.clone()));
        let server_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let r_unauth = send_raw_http(
            port,
            format!(
                "GET /api/capabilities HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(r_unauth.starts_with("HTTP/1.1 401"));

        let resp = send_raw_http(
            port,
            format!(
                "GET /api/capabilities HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Exif-Map-Token: {token}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 200"));
        assert!(resp.contains("\"exiftoolAvailable\":"));
        assert!(resp.contains("\"ffmpegAvailable\":"));
        assert!(resp.contains("\"localOnly\":true"));

        server_handle.abort();
    }

    #[tokio::test]
    async fn test_ocr_start_concurrent_posts_only_run_once() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = generate_random_token();
        let state = AppState::new(port, token.clone());
        let tmp_dir = env::temp_dir().join(format!("exif_map_ocr_race_{}", next_unique_id("r")));
        fs::create_dir_all(&tmp_dir).unwrap();
        let img_path = tmp_dir.join("cached.jpg");
        fs::write(&img_path, b"dummy").unwrap();
        if let Ok(mut cache) = state.ocr_cache.write() {
            cache.insert(&img_path, "Cached text".to_string());
        }
        if let Ok(mut photos) = state.photos.write() {
            photos.push(IndexedPhoto {
                id: "race-0".to_string(),
                disk_path: img_path.clone(),
                record: PhotoRecord {
                    id: "race-0".to_string(),
                    filename: "cached.jpg".to_string(),
                    path: "cached.jpg".to_string(),
                    size_bytes: 5,
                    thumb_url: "/api/photo/race-0".to_string(),
                    lat: None,
                    lon: None,
                    altitude: None,
                    datetime: None,
                    camera_make: None,
                    camera_model: None,
                    focal_length: None,
                    f_number: None,
                    iso: None,
                    ocr_text: None,
                    ocr_status: "pending".to_string(),
                },
            });
        }
        let state_check = state.clone();
        let app = build_router(state);
        let server_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let req = format!(
            "POST /api/ocr/start HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Exif-Map-Token: {token}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let (r1, r2) = tokio::join!(
            send_raw_http(port, req.clone()),
            send_raw_http(port, req)
        );
        assert!(r1.starts_with("HTTP/1.1 202"));
        assert!(r2.starts_with("HTTP/1.1 202"));

        // Đợi tác vụ nền xử lý ảnh cached hoàn tất và xác nhận done không bị cộng đôi thành 2
        for _ in 0..30 {
            if !state_check.ocr_progress.read().unwrap().running {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let prog = state_check.ocr_progress.read().unwrap().clone();
        assert_eq!(prog.total, 1);
        assert!(prog.done <= 1, "Hai POST song song không được cộng trùng tiến độ: done={}", prog.done);

        server_handle.abort();
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_collect_image_paths_skips_output_directories() {
        let dir = env::temp_dir().join(format!("exif_map_skip_out_{}", next_unique_id("s")));
        fs::create_dir_all(dir.join("exif_map_clean")).unwrap();
        fs::create_dir_all(dir.join("exif_map_edited")).unwrap();
        fs::create_dir_all(dir.join("album")).unwrap();

        fs::write(dir.join("orig.jpg"), b"1").unwrap();
        fs::write(dir.join("album/sub.heic"), b"2").unwrap();
        fs::write(dir.join("exif_map_clean/orig_clean.jpg"), b"3").unwrap();
        fs::write(dir.join("exif_map_edited/orig_exif.jpg"), b"4").unwrap();

        let found = collect_image_paths(&dir);
        assert_eq!(found.len(), 2, "Phải bỏ qua exif_map_clean và exif_map_edited: {:?}", found);
        assert!(found.iter().all(|p| !p.to_string_lossy().contains("exif_map_clean")));
        assert!(found.iter().all(|p| !p.to_string_lossy().contains("exif_map_edited")));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_build_content_disposition_rfc5987_vietnamese() {
        let header = build_content_disposition("Ảnh Hà Nội 2026.jpg");
        assert!(header.starts_with("attachment; filename=\""));
        assert!(header.contains("filename*=UTF-8''"));
        assert!(header.contains("%E1%BA%A2nh"));
    }

    #[test]
    fn test_parse_launch_args_handles_server_and_cli_flag_orders() {
        let to_vec = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();

        assert_eq!(
            parse_launch_args(&to_vec(&[])),
            Ok(LaunchMode::Server {
                port: 3030,
                persist_ocr_cache: false,
                allowed_root: None,
                no_open: false,
            })
        );
        assert_eq!(
            parse_launch_args(&to_vec(&["--persist-ocr-cache", "--root", "/tmp/photos", "--no-open"])),
            Ok(LaunchMode::Server {
                port: 3030,
                persist_ocr_cache: true,
                allowed_root: Some("/tmp/photos".to_string()),
                no_open: true,
            })
        );
        assert_eq!(
            parse_launch_args(&to_vec(&["--serve", "8080", "--persist-ocr-cache"])),
            Ok(LaunchMode::Server {
                port: 8080,
                persist_ocr_cache: true,
                allowed_root: None,
                no_open: false,
            })
        );
        // Lỗi P2 cũ: đặt --persist-ocr-cache trước đường dẫn giờ phải vào đúng chế độ CLI
        assert_eq!(
            parse_launch_args(&to_vec(&["--persist-ocr-cache", "/duong/dan/anh"])),
            Ok(LaunchMode::Cli {
                input: "/duong/dan/anh".to_string(),
                output: None,
                ocr_query: None,
                persist_ocr_cache: true,
                include_path: false,
                include_ocr: false,
            })
        );
        assert_eq!(
            parse_launch_args(&to_vec(&[
                "/duong/dan/anh",
                "out.geojson",
                "--ocr",
                "hà nội",
                "--persist-ocr-cache",
                "--include-path",
                "--include-ocr"
            ])),
            Ok(LaunchMode::Cli {
                input: "/duong/dan/anh".to_string(),
                output: Some("out.geojson".to_string()),
                ocr_query: Some("hà nội".to_string()),
                persist_ocr_cache: true,
                include_path: true,
                include_ocr: true,
            })
        );
        assert!(parse_launch_args(&to_vec(&["/duong/dan/anh", "--root", "/tmp"])).is_err());
        assert!(parse_launch_args(&to_vec(&["/duong/dan/anh", "--no-open"])).is_err());
        assert_eq!(parse_launch_args(&to_vec(&["--help"])), Ok(LaunchMode::Help));
    }

    #[tokio::test]
    async fn test_media_endpoints_require_session_cookie_or_token() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = generate_random_token();
        let state = AppState::new(port, token.clone());
        let boot_secret = state.security.boot.current_secret();
        let media_cookie = state.security.media_cookie_token.clone();

        let tmp_dir = env::temp_dir().join(format!("exif_map_media_auth_{}", next_unique_id("m")));
        fs::create_dir_all(&tmp_dir).unwrap();
        let img_path = tmp_dir.join("sample.jpg");
        fs::write(&img_path, b"FAKE_JPEG_TEST_BYTES").unwrap();

        if let Ok(mut photos) = state.photos.write() {
            photos.push(IndexedPhoto {
                id: "media-0".to_string(),
                disk_path: img_path.clone(),
                record: PhotoRecord {
                    id: "media-0".to_string(),
                    filename: "sample.jpg".to_string(),
                    path: "sample.jpg".to_string(),
                    size_bytes: 20,
                    thumb_url: "/api/photo/media-0".to_string(),
                    lat: None,
                    lon: None,
                    altitude: None,
                    datetime: None,
                    camera_make: None,
                    camera_model: None,
                    focal_length: None,
                    f_number: None,
                    iso: None,
                    ocr_text: None,
                    ocr_status: "pending".to_string(),
                },
            });
        }

        let app = build_router(state);
        let server_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // 1. GET /?boot=... phải cấp cookie phiên HttpOnly; SameSite=Strict; Path=/
        let r_index = send_raw_http(
            port,
            format!("GET /?boot={boot_secret} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(r_index.starts_with("HTTP/1.1 200"));
        let r_index_lc = r_index.to_ascii_lowercase();
        assert!(r_index_lc.contains("set-cookie: exif_map_session="));
        assert!(r_index_lc.contains("httponly"));
        assert!(r_index_lc.contains("samesite=strict"));
        assert!(r_index_lc.contains("path=/"));

        // 2. GET /api/photo/media-0 không có cookie lẫn token -> 401 (đã bỏ ngoại lệ mở)
        let r_no_auth = send_raw_http(
            port,
            format!("GET /api/photo/media-0 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(r_no_auth.starts_with("HTTP/1.1 401"));

        // 3. GET /api/photo/media-0/download với cookie sai -> 401
        let r_bad_cookie = send_raw_http(
            port,
            format!(
                "GET /api/photo/media-0/download HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: exif_map_session=wrong\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(r_bad_cookie.starts_with("HTTP/1.1 401"));

        // 4. GET /api/photos chỉ có cookie phiên (thiếu X-Exif-Map-Token) -> vẫn 401
        let r_json_cookie_only = send_raw_http(
            port,
            format!(
                "GET /api/photos HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: exif_map_session={media_cookie}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(r_json_cookie_only.starts_with("HTTP/1.1 401"));

        // 5. GET /api/photo/media-0 với cookie phiên hợp lệ -> 200
        let r_ok_cookie = send_raw_http(
            port,
            format!(
                "GET /api/photo/media-0 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nCookie: foo=bar; exif_map_session={media_cookie}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(r_ok_cookie.starts_with("HTTP/1.1 200"));

        // 6. GET /api/photo/media-0/download với X-Exif-Map-Token hợp lệ -> 200
        let r_ok_header = send_raw_http(
            port,
            format!(
                "GET /api/photo/media-0/download HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Exif-Map-Token: {token}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(r_ok_header.starts_with("HTTP/1.1 200"));

        // 7. Sec-Fetch-Site: cross-site vẫn bị chặn 403 dù có cookie
        let r_cross_site = send_raw_http(
            port,
            format!(
                "GET /api/photo/media-0 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nSec-Fetch-Site: cross-site\r\nCookie: exif_map_session={media_cookie}\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(r_cross_site.starts_with("HTTP/1.1 403"));

        server_handle.abort();
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_collect_image_paths_enforces_max_files_depth_and_size() {
        let dir = env::temp_dir().join(format!("exif_map_limits_{}", next_unique_id("l")));
        fs::create_dir_all(dir.join("lv1/lv2")).unwrap();

        fs::write(dir.join("a.jpg"), vec![1u8; 100]).unwrap();
        fs::write(dir.join("b.jpg"), vec![2u8; 100]).unwrap();
        fs::write(dir.join("c.jpg"), vec![3u8; 100]).unwrap();
        fs::write(dir.join("huge.jpg"), vec![4u8; 2048]).unwrap();
        fs::write(dir.join("lv1/lv2/deep.jpg"), vec![5u8; 100]).unwrap();

        let tight = ScanLimits {
            max_files: 2,
            max_depth: 2,
            max_image_bytes: 1024,
        };
        let out_tight = collect_image_paths_with_limits(&dir, tight);
        assert_eq!(out_tight.paths.len(), 2);
        assert!(out_tight.truncated, "Phải báo truncated khi đạt ngưỡng max_files");

        let loose = ScanLimits {
            max_files: 20,
            max_depth: 2,
            max_image_bytes: 1024,
        };
        let out_loose = collect_image_paths_with_limits(&dir, loose);
        assert!(!out_loose.truncated);
        assert_eq!(out_loose.skipped_oversize, 1, "Phải bỏ qua đúng 1 ảnh vượt max_image_bytes");
        assert_eq!(
            out_loose.paths.len(),
            3,
            "Chỉ lấy 3 ảnh trong depth <= 2 và <= 1024 byte: {:?}",
            out_loose.paths
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_ocr_stop_preserves_cache_and_halts_running_progress() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = generate_random_token();
        let state = AppState::new(port, token.clone());

        let tmp_dir = env::temp_dir().join(format!("exif_map_ocr_stop_{}", next_unique_id("st")));
        fs::create_dir_all(&tmp_dir).unwrap();
        let img_path = tmp_dir.join("keep.jpg");
        fs::write(&img_path, b"dummy").unwrap();
        if let Ok(mut cache) = state.ocr_cache.write() {
            cache.insert(&img_path, "Giữ nguyên sau khi dừng".to_string());
        }
        if let Ok(mut prog) = state.ocr_progress.write() {
            prog.running = true;
            prog.done = 3;
            prog.total = 10;
        }
        let state_check = state.clone();
        let app = build_router(state);
        let server_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // Thiếu token -> 401
        let r_unauth = send_raw_http(
            port,
            format!(
                "POST /api/ocr/stop HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(r_unauth.starts_with("HTTP/1.1 401"));

        // Đủ token -> 200, dừng trạng thái running nhưng KHÔNG xóa cache RAM
        let r_ok = send_raw_http(
            port,
            format!(
                "POST /api/ocr/stop HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nX-Exif-Map-Token: {token}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(r_ok.starts_with("HTTP/1.1 200"));
        assert!(r_ok.contains("\"stopped\":true"));
        assert!(r_ok.contains("\"running\":false"));

        let prog = state_check.ocr_progress.read().unwrap().clone();
        assert!(!prog.running);
        assert!(prog.stopped);
        assert_eq!(prog.done, 3);
        assert_eq!(
            state_check.ocr_cache.read().unwrap().len(),
            1,
            "Dừng OCR không được xóa cache RAM"
        );
        assert_eq!(state_check.ocr_run_generation.load(Ordering::Acquire), 1);

        server_handle.abort();
        let _ = fs::remove_dir_all(&tmp_dir);
    }


    #[test]
    fn test_index_html_placeholders_appear_exactly_once() {
        assert_eq!(
            INDEX_HTML.matches(TOKEN_PLACEHOLDER).count(),
            1,
            "Placeholder token phải xuất hiện đúng 1 lần trong thẻ <meta>, không được lặp lại trong JS"
        );
        assert_eq!(
            INDEX_HTML.matches(CSP_NONCE_PLACEHOLDER).count(),
            1,
            "Placeholder CSP nonce phải xuất hiện đúng 1 lần trong web/index.html"
        );
        let fake_token = "a".repeat(64);
        let rendered = INDEX_HTML
            .replace(TOKEN_PLACEHOLDER, &fake_token)
            .replace(CSP_NONCE_PLACEHOLDER, "nonce123");
        assert!(
            !rendered.contains(TOKEN_PLACEHOLDER),
            "HTML sau render không được còn placeholder token"
        );
        assert!(
            rendered.contains("'__EXIF_MAP_' + 'TOKEN__'"),
            "getApiToken() phải tách chuỗi so sánh để không bị .replace() thay nhầm thành token thật"
        );
    }

    #[test]
    fn test_geojson_privacy_defaults_and_opt_in() {
        let rec = PhotoRecord {
            id: "p1".to_string(),
            filename: "demo.jpg".to_string(),
            path: "/Users/alice/Secret/demo.jpg".to_string(),
            size_bytes: 1234,
            thumb_url: "/api/photo/p1".to_string(),
            lat: Some(21.0285),
            lon: Some(105.8542),
            altitude: Some(12.0),
            datetime: Some("2026-01-01T10:00:00".to_string()),
            camera_make: Some("Canon".to_string()),
            camera_model: Some("EOS R6".to_string()),
            focal_length: None,
            f_number: None,
            iso: None,
            ocr_text: Some("CCCD 012345678901".to_string()),
            ocr_status: "done".to_string(),
        };

        let default_feat = record_to_feature(&rec, GeoJsonOptions::default()).unwrap();
        let default_json = serde_json::to_string(&default_feat).unwrap();
        assert!(!default_json.contains("/Users/alice/Secret/demo.jpg"));
        assert!(!default_json.contains("CCCD 012345678901"));
        assert!(default_json.contains("demo.jpg"));

        let opt_in_feat = record_to_feature(
            &rec,
            GeoJsonOptions {
                include_path: true,
                include_ocr: true,
            },
        )
        .unwrap();
        let opt_in_json = serde_json::to_string(&opt_in_feat).unwrap();
        assert!(opt_in_json.contains("/Users/alice/Secret/demo.jpg"));
        assert!(opt_in_json.contains("CCCD 012345678901"));
    }

    #[test]
    fn test_allowed_root_enforces_path_boundary() {
        let root = PathBuf::from("/tmp/exif_map_allowed_root");
        let inside = root.join("sub").join("a.jpg");
        let outside = PathBuf::from("/tmp/other_dir/b.jpg");
        assert!(ensure_path_within_root(&inside, Some(&root)).is_ok());
        assert!(ensure_path_within_root(&outside, Some(&root)).is_err());
        assert!(ensure_path_within_root(&outside, None).is_ok());
    }

    #[test]
    fn test_boot_state_lifecycle_invalid_expired_valid_already_used_and_reissue() {
        let s = BootState::new("secret-token".to_string());
        assert_eq!(
            s.try_consume(Some("wrong-token"), BOOT_SECRET_TTL),
            BootConsumeOutcome::Invalid
        );
        assert_eq!(
            s.try_consume(None, BOOT_SECRET_TTL),
            BootConsumeOutcome::Invalid
        );
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(
            s.try_consume(Some("secret-token"), Duration::from_millis(1)),
            BootConsumeOutcome::Expired
        );
        // Nhánh Expired không tiêu thụ mã, nên khi còn trong TTL chuẩn vẫn tiêu thụ được đúng 1 lần
        assert_eq!(
            s.try_consume(Some("secret-token"), BOOT_SECRET_TTL),
            BootConsumeOutcome::Valid
        );
        assert_eq!(
            s.try_consume(Some("secret-token"), BOOT_SECRET_TTL),
            BootConsumeOutcome::AlreadyUsed
        );
        let next = s.reissue();
        assert_ne!(next, "secret-token");
        assert_eq!(
            s.try_consume(Some(&next), BOOT_SECRET_TTL),
            BootConsumeOutcome::Valid
        );
        assert_eq!(
            s.try_consume(Some(&next), BOOT_SECRET_TTL),
            BootConsumeOutcome::AlreadyUsed
        );
    }

    #[test]
    fn test_parse_clipboard_dir_pid_and_video_cap() {
        assert_eq!(parse_clipboard_dir_pid("exif_map_clip_4242_abcdef"), Some(4242));
        assert_eq!(parse_clipboard_dir_pid("exif_map_clipboard"), None);

        let tmp = env::temp_dir().join(format!("exif_map_vid_cap_{}", next_unique_id("v")));
        fs::create_dir_all(&tmp).unwrap();
        for i in 0..5 {
            fs::write(tmp.join(format!("clip_{i}.mp4")), b"fake").unwrap();
        }
        let capped = collect_video_paths_with_limits(&tmp, 3, 4);
        assert_eq!(capped.paths.len(), 3);
        assert!(capped.truncated);
        assert_eq!(capped.total_found, 5);
        assert_eq!(capped.max_videos, 3);
        let _ = fs::remove_dir_all(&tmp);
    }
}
