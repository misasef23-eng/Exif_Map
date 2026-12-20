use exif::Reader as ExifReader;
use little_exif::exif_tag::ExifTag;
use little_exif::metadata::Metadata;
use little_exif::rational::uR64;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MetadataPatch {
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub altitude: Option<f64>,
    pub datetime: Option<String>,
    pub camera_make: Option<String>,
    pub camera_model: Option<String>,
    #[serde(default)]
    pub output_name: Option<String>,
}

#[derive(Debug, Clone)]
pub struct StripResult {
    pub path: PathBuf,
    pub method: String,
    pub warning: Option<String>,
}

/// Tạo bản sao mới trong thư mục con `exif_map_edited/` và ghi EXIF bằng `little_exif`.
/// File gốc luôn được giữ nguyên 100%, không bao giờ bị ghi đè.
pub fn write_metadata_copy(src_path: &Path, patch: &MetadataPatch) -> Result<PathBuf, String> {
    if !src_path.exists() {
        return Err("Không tìm thấy tệp ảnh gốc.".to_string());
    }

    let dst_path =
        next_copy_path_in_dir(src_path, "exif_map_edited", "exif", patch.output_name.as_deref())?;
    if let Some(parent) = dst_path.parent() {
        ensure_safe_output_dir(parent)?;
    }

    fs::copy(src_path, &dst_path).map_err(|e| format!("Không thể sao chép tệp ảnh gốc: {e}"))?;
    restrict_private_file_permissions(&dst_path);

    // Đọc EXIF hiện có để giữ nguyên các thẻ không sửa (ống kính, ISO, tốc độ màn trập...)
    let mut metadata = Metadata::new_from_path(&dst_path).unwrap_or_else(|_| Metadata::new());

    if let (Some(lat), Some(lon)) = (patch.lat, patch.lon) {
        if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
            let _ = fs::remove_file(&dst_path);
            return Err("Tọa độ GPS không hợp lệ (lat: -90..90, lon: -180..180).".to_string());
        }
        let lat_ref = if lat < 0.0 { "S" } else { "N" };
        let lon_ref = if lon < 0.0 { "W" } else { "E" };
        metadata.set_tag(ExifTag::GPSLatitudeRef(lat_ref.to_string()));
        metadata.set_tag(ExifTag::GPSLatitude(decimal_to_dms_ur64(lat)));
        metadata.set_tag(ExifTag::GPSLongitudeRef(lon_ref.to_string()));
        metadata.set_tag(ExifTag::GPSLongitude(decimal_to_dms_ur64(lon)));
    }

    if let Some(alt) = patch.altitude {
        if alt.is_finite() {
            let alt_ref: u8 = if alt < 0.0 { 1 } else { 0 };
            let scaled = (alt.abs() * 100.0).round() as u32;
            metadata.set_tag(ExifTag::GPSAltitudeRef(vec![alt_ref]));
            metadata.set_tag(ExifTag::GPSAltitude(vec![uR64 {
                nominator: scaled,
                denominator: 100,
            }]));
        }
    }

    if let Some(ref dt_raw) = patch.datetime {
        if let Some(exif_dt) = normalize_exif_datetime(dt_raw) {
            metadata.set_tag(ExifTag::DateTimeOriginal(exif_dt));
        }
    }

    if let Some(ref make) = patch.camera_make {
        let trimmed = make.trim();
        if !trimmed.is_empty() {
            metadata.set_tag(ExifTag::Make(trimmed.to_string()));
        }
    }

    if let Some(ref model) = patch.camera_model {
        let trimmed = model.trim();
        if !trimmed.is_empty() {
            metadata.set_tag(ExifTag::Model(trimmed.to_string()));
        }
    }

    if let Err(err) = metadata.write_to_file(&dst_path) {
        let _ = fs::remove_file(&dst_path);
        return Err(format!("Lỗi ghi EXIF bằng little_exif: {err}"));
    }
    restrict_private_file_permissions(&dst_path);

    Ok(dst_path)
}

const TOOL_CACHE_TTL: Duration = Duration::from_secs(30);
const MIN_SAFE_EXIFTOOL_VERSION: (u32, u32) = (12, 24);

#[derive(Clone)]
struct CachedTool {
    checked_at: Instant,
    path: Option<PathBuf>,
    warning: Option<String>,
}

static EXIFTOOL_CACHE: OnceLock<Mutex<Option<CachedTool>>> = OnceLock::new();
static FFMPEG_CACHE: OnceLock<Mutex<Option<CachedTool>>> = OnceLock::new();
static FFPROBE_CACHE: OnceLock<Mutex<Option<CachedTool>>> = OnceLock::new();

/// Chạy tiến trình ngoài với giới hạn thời gian và đọc stdout/stderr song song tránh treo pipe.
fn run_command_with_timeout(
    cmd: &mut Command,
    timeout: Duration,
    label: &str,
) -> Result<Output, String> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Không thể khởi chạy {label}: {e}"))?;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let out_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut s) = stdout_pipe {
            let _ = s.read_to_end(&mut buf);
        }
        buf
    });
    let err_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut s) = stderr_pipe {
            let _ = s.read_to_end(&mut buf);
        }
        buf
    });

    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if started.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = out_handle.join();
                    let _ = err_handle.join();
                    return Err(format!(
                        "Quá thời gian chờ ({} giây) khi chạy {label}.",
                        timeout.as_secs()
                    ));
                }
                thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_handle.join();
                let _ = err_handle.join();
                return Err(format!("Lỗi theo dõi tiến trình {label}: {e}"));
            }
        }
    };

    let stdout = out_handle.join().unwrap_or_default();
    let stderr = err_handle.join().unwrap_or_default();
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// Giới hạn quyền thư mục đầu ra nhạy cảm về `0700` (chỉ chủ sở hữu truy cập) trên Unix.
/// Bỏ qua lỗi mềm trên hệ thống tệp không hỗ trợ quyền POSIX (như ổ USB FAT32/exFAT).
fn restrict_private_dir_permissions(dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
}

/// Giới hạn quyền tệp đầu ra nhạy cảm về `0600` (chỉ chủ sở hữu đọc/ghi) trên Unix.
/// Bỏ qua lỗi mềm trên hệ thống tệp không hỗ trợ quyền POSIX (như ổ USB FAT32/exFAT).
pub fn restrict_private_file_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

/// Ghi tệp mới với quyền riêng tư `0600` ngay từ lúc tạo trên Unix (tránh cửa sổ TOCTOU).
fn write_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    f.write_all(bytes)?;
    restrict_private_file_permissions(path);
    Ok(())
}

/// Tạo thư mục đầu ra (`exif_map_clean` / `exif_map_edited`) một cách an toàn:
/// từ chối nếu thư mục đích là liên kết tượng trưng (symlink) để chống ghi đè ra ngoài ý muốn,
/// và áp dụng quyền riêng tư `0700` trên Unix.
pub fn ensure_safe_output_dir(dir: &Path) -> Result<(), String> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "Từ chối ghi vào '{}' vì phát hiện liên kết tượng trưng (symlink).",
                    dir.display()
                ));
            }
            if !meta.is_dir() {
                return Err(format!(
                    "Đường dẫn đầu ra '{}' tồn tại nhưng không phải là thư mục.",
                    dir.display()
                ));
            }
            restrict_private_dir_permissions(dir);
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(dir)
                    .map_err(|err| {
                        format!("Không thể tạo thư mục đầu ra '{}': {err}", dir.display())
                    })?;
            }
            #[cfg(not(unix))]
            {
                fs::create_dir_all(dir).map_err(|err| {
                    format!("Không thể tạo thư mục đầu ra '{}': {err}", dir.display())
                })?;
            }
            restrict_private_dir_permissions(dir);
            Ok(())
        }
        Err(e) => Err(format!(
            "Không thể kiểm tra thư mục đầu ra '{}': {e}",
            dir.display()
        )),
    }
}

/// Phân tích chuỗi phiên bản từ `exiftool -ver` (VD: `"12.76"` -> `Some((12, 76))`).
fn parse_exiftool_version(raw: &str) -> Option<(u32, u32)> {
    let trimmed = raw.trim();
    let mut parts = trimmed.split('.');
    let major: u32 = parts.next()?.trim().parse().ok()?;
    let minor_raw = parts.next().unwrap_or("0");
    let minor_digits: String = minor_raw
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    let minor: u32 = if minor_digits.is_empty() {
        0
    } else {
        minor_digits.parse().ok()?
    };
    Some((major, minor))
}

fn is_exiftool_version_safe(raw: &str) -> bool {
    parse_exiftool_version(raw)
        .map(|ver| ver >= MIN_SAFE_EXIFTOOL_VERSION)
        .unwrap_or(false)
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Tìm đường dẫn tuyệt đối của binary trong `PATH`, bỏ qua mọi thư mục tương đối (như `.`)
/// để chống PATH hijacking khi chạy trong thư mục không tin cậy.
/// Tìm đường dẫn tuyệt đối của binary trong `PATH` hiện tại, bỏ qua mọi thư mục tương đối (như `.`).
pub(crate) fn resolve_trusted_executable(program: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    resolve_executable_in_path_from(program, &path_var)
}

fn resolve_executable_in_path_from(program: &str, path_var: &std::ffi::OsStr) -> Option<PathBuf> {
    for dir in std::env::split_paths(path_var) {
        if !dir.is_absolute() {
            continue;
        }
        #[cfg(target_os = "windows")]
        {
            let candidates = [
                dir.join(program),
                dir.join(format!("{program}.exe")),
                dir.join(format!("{program}.cmd")),
                dir.join(format!("{program}.bat")),
            ];
            for cand in candidates {
                if is_executable_file(&cand) {
                    return Some(cand);
                }
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            let cand = dir.join(program);
            if is_executable_file(&cand) {
                return Some(cand);
            }
        }
    }
    None
}

fn probe_exiftool() -> CachedTool {
    let now = Instant::now();
    let Some(path_var) = std::env::var_os("PATH") else {
        return CachedTool {
            checked_at: now,
            path: None,
            warning: None,
        };
    };
    let Some(bin) = resolve_executable_in_path_from("exiftool", &path_var) else {
        return CachedTool {
            checked_at: now,
            path: None,
            warning: None,
        };
    };
    let mut cmd = Command::new(&bin);
    cmd.arg("-ver");
    match run_command_with_timeout(&mut cmd, Duration::from_secs(5), "exiftool -ver") {
        Ok(out) if out.status.success() => {
            let ver_str = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if is_exiftool_version_safe(&ver_str) {
                CachedTool {
                    checked_at: now,
                    path: Some(bin),
                    warning: None,
                }
            } else {
                CachedTool {
                    checked_at: now,
                    path: None,
                    warning: Some(format!(
                        "Phát hiện exiftool bản cũ ({ver_str} < 12.24, có lỗ hổng CVE-2021-22204) nên hệ thống từ chối sử dụng. Hãy nâng cấp exiftool lên >= 12.24."
                    )),
                }
            }
        }
        _ => CachedTool {
            checked_at: now,
            path: None,
            warning: None,
        },
    }
}

fn probe_simple_binary(program: &str, version_arg: &str) -> CachedTool {
    let now = Instant::now();
    let Some(path_var) = std::env::var_os("PATH") else {
        return CachedTool {
            checked_at: now,
            path: None,
            warning: None,
        };
    };
    let Some(bin) = resolve_executable_in_path_from(program, &path_var) else {
        return CachedTool {
            checked_at: now,
            path: None,
            warning: None,
        };
    };
    let mut cmd = Command::new(&bin);
    cmd.arg(version_arg);
    let ok = run_command_with_timeout(&mut cmd, Duration::from_secs(5), program)
        .map(|o| o.status.success())
        .unwrap_or(false);
    CachedTool {
        checked_at: now,
        path: if ok { Some(bin) } else { None },
        warning: None,
    }
}

fn get_or_refresh_cached_tool(
    slot: &OnceLock<Mutex<Option<CachedTool>>>,
    probe: impl FnOnce() -> CachedTool,
) -> CachedTool {
    let mutex = slot.get_or_init(|| Mutex::new(None));
    let mut guard = mutex.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(ref cached) = *guard {
        if cached.checked_at.elapsed() < TOOL_CACHE_TTL {
            return cached.clone();
        }
    }
    let fresh = probe();
    *guard = Some(fresh.clone());
    fresh
}

pub fn refresh_tool_capabilities() {
    for slot in [&EXIFTOOL_CACHE, &FFMPEG_CACHE, &FFPROBE_CACHE] {
        if let Some(mutex) = slot.get() {
            if let Ok(mut guard) = mutex.lock() {
                *guard = None;
            }
        }
    }
}

pub fn exiftool_version_warning() -> Option<String> {
    get_or_refresh_cached_tool(&EXIFTOOL_CACHE, probe_exiftool).warning
}

fn exiftool_binary() -> Option<PathBuf> {
    get_or_refresh_cached_tool(&EXIFTOOL_CACHE, probe_exiftool).path
}

fn ffmpeg_binary() -> Option<PathBuf> {
    get_or_refresh_cached_tool(&FFMPEG_CACHE, || probe_simple_binary("ffmpeg", "-version")).path
}

fn ffprobe_binary() -> Option<PathBuf> {
    get_or_refresh_cached_tool(&FFPROBE_CACHE, || probe_simple_binary("ffprobe", "-version")).path
}

fn exiftool_install_hint() -> &'static str {
    if cfg!(target_os = "macos") {
        "`brew install exiftool`"
    } else if cfg!(target_os = "windows") {
        "`winget install OliverBetz.ExifTool` (hoặc tải từ exiftool.org)"
    } else {
        "`sudo apt install libimage-exiftool-perl` (hoặc gói `exiftool` của Linux)"
    }
}

/// Các thẻ cấu trúc bắt buộc để hiển thị đúng ảnh TIFF thuần (không chứa thông tin riêng tư).
fn is_structural_tiff_tag(tag: exif::Tag) -> bool {
    tag.0 == exif::Context::Tiff
        && matches!(
            tag.1,
            0x00FE // NewSubfileType
            | 0x00FF // SubfileType
            | 0x0100 // ImageWidth
            | 0x0101 // ImageLength
            | 0x0102 // BitsPerSample
            | 0x0103 // Compression
            | 0x0106 // PhotometricInterpretation
            | 0x0111 // StripOffsets
            | 0x0112 // Orientation
            | 0x0115 // SamplesPerPixel
            | 0x0116 // RowsPerStrip
            | 0x0117 // StripByteCounts
            | 0x011A // XResolution
            | 0x011B // YResolution
            | 0x011C // PlanarConfiguration
            | 0x0124 // T4Options
            | 0x0125 // T6Options
            | 0x0128 // ResolutionUnit
            | 0x012D // TransferFunction
            | 0x013D // Predictor
            | 0x013E // WhitePoint
            | 0x013F // PrimaryChromaticities
            | 0x0140 // ColorMap
            | 0x0142 // TileWidth
            | 0x0143 // TileLength
            | 0x0144 // TileOffsets
            | 0x0145 // TileByteCounts
            | 0x0152 // ExtraSamples
            | 0x0153 // SampleFormat
            | 0x0201 // JPEGInterchangeFormat
            | 0x0202 // JPEGInterchangeFormatLength
            | 0x0211 // YCbCrCoefficients
            | 0x0212 // YCbCrSubSampling
            | 0x0213 // YCbCrPositioning
            | 0x0214 // ReferenceBlackWhite
            | 0x8773 // InterColorProfile (ICC)
        )
}

fn read_isobmff_box_header(file: &mut File, pos: u64, limit: u64) -> Result<(u64, u64, [u8; 4]), String> {
    if limit.saturating_sub(pos) < 8 {
        return Err("Cấu trúc hộp ISO-BMFF bị cắt cụt.".to_string());
    }
    file.seek(SeekFrom::Start(pos))
        .map_err(|e| format!("Lỗi seek ISO-BMFF: {e}"))?;
    let mut hdr = [0u8; 8];
    file.read_exact(&mut hdr)
        .map_err(|e| format!("Lỗi đọc header hộp ISO-BMFF: {e}"))?;
    let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
    let box_type = [hdr[4], hdr[5], hdr[6], hdr[7]];

    let (payload_start, box_end) = match size32 {
        0 => (pos + 8, limit),
        1 => {
            if limit.saturating_sub(pos) < 16 {
                return Err("Hộp ISO-BMFF extended size bị cắt cụt.".to_string());
            }
            let mut ext = [0u8; 8];
            file.read_exact(&mut ext)
                .map_err(|e| format!("Lỗi đọc kích thước 64-bit ISO-BMFF: {e}"))?;
            let size64 = u64::from_be_bytes(ext);
            if size64 < 16 {
                return Err("Kích thước hộp 64-bit ISO-BMFF không hợp lệ.".to_string());
            }
            let end = pos
                .checked_add(size64)
                .ok_or_else(|| "Tràn số kích thước hộp ISO-BMFF.".to_string())?;
            (pos + 16, end)
        }
        2..=7 => return Err("Kích thước hộp ISO-BMFF nhỏ hơn 8 byte.".to_string()),
        n => {
            let end = pos
                .checked_add(n as u64)
                .ok_or_else(|| "Tràn số kích thước hộp ISO-BMFF.".to_string())?;
            (pos + 8, end)
        }
    };

    if box_end > limit || box_end < payload_start {
        return Err("Hộp ISO-BMFF vượt quá biên tệp.".to_string());
    }
    Ok((payload_start, box_end, box_type))
}

fn is_isobmff_image_brand(brand: &[u8]) -> bool {
    matches!(
        brand,
        b"avif"
            | b"avis"
            | b"heic"
            | b"heix"
            | b"hevc"
            | b"hevx"
            | b"heim"
            | b"heis"
            | b"hevm"
            | b"hevs"
            | b"mif1"
            | b"msf1"
    )
}

/// Kiểm tra trực tiếp cấu trúc ISO-BMFF cho ảnh AVIF/HEIC/HEIF (kể cả AVIF chỉ có brand `avif`/`avis`
/// không có `mif1` mà `kamadak-exif` bỏ qua). Chạy streaming (bỏ qua `mdat` bằng `Seek`, RAM O(1)).
fn verify_isobmff_image_no_exif(path: &Path) -> Result<(), String> {
    let mut file = File::open(path)
        .map_err(|e| format!("Không thể mở tệp ảnh ISO-BMFF để kiểm tra hậu xử lý: {e}"))?;
    let file_len = file
        .metadata()
        .map_err(|e| format!("Không thể đọc kích thước tệp ISO-BMFF: {e}"))?
        .len();
    if file_len < 12 {
        return Err("Tệp ảnh HEIF/AVIF quá nhỏ hoặc bị hỏng.".to_string());
    }

    let mut pos = 0u64;
    let mut saw_image_ftyp = false;
    let mut box_count = 0usize;

    while pos < file_len {
        box_count += 1;
        if box_count > 4096 {
            return Err("Cấu trúc hộp ISO-BMFF có quá nhiều hộp bất thường.".to_string());
        }
        let (payload_start, box_end, box_type) = read_isobmff_box_header(&mut file, pos, file_len)?;
        let payload_len = box_end - payload_start;

        match &box_type {
            b"ftyp" => {
                if payload_len < 8 || payload_len > 4096 {
                    return Err("Hộp ftyp của ảnh HEIF/AVIF không hợp lệ.".to_string());
                }
                let mut ftyp_data = vec![0u8; payload_len as usize];
                file.seek(SeekFrom::Start(payload_start))
                    .map_err(|e| format!("Lỗi seek ftyp: {e}"))?;
                file.read_exact(&mut ftyp_data)
                    .map_err(|e| format!("Lỗi đọc ftyp: {e}"))?;
                if is_isobmff_image_brand(&ftyp_data[0..4]) {
                    saw_image_ftyp = true;
                }
                for chunk in ftyp_data[8..].chunks_exact(4) {
                    if is_isobmff_image_brand(chunk) {
                        saw_image_ftyp = true;
                    }
                }
            }
            b"Exif" | b"uuid" => {
                return Err(format!(
                    "Kiểm tra hậu xử lý thất bại: vẫn còn hộp '{}' trong ảnh HEIF/AVIF.",
                    String::from_utf8_lossy(&box_type)
                ));
            }
            b"meta" => {
                // `meta` là FullBox: 4 byte version + flags ngay sau header
                if payload_len < 4 {
                    return Err("Hộp meta trong ảnh HEIF/AVIF bị cắt cụt.".to_string());
                }
                let mut child_pos = payload_start + 4;
                let mut child_count = 0usize;
                while child_pos < box_end {
                    child_count += 1;
                    if child_count > 4096 {
                        return Err("Hộp meta có quá nhiều hộp con bất thường.".to_string());
                    }
                    let (c_start, c_end, c_type) =
                        read_isobmff_box_header(&mut file, child_pos, box_end)?;
                    match &c_type {
                        b"Exif" | b"uuid" => {
                            return Err(format!(
                                "Kiểm tra hậu xử lý thất bại: vẫn còn hộp metadata '{}' trong meta của HEIF/AVIF.",
                                String::from_utf8_lossy(&c_type)
                            ));
                        }
                        b"iinf" => {
                            let iinf_len = c_end - c_start;
                            if iinf_len < 6 {
                                return Err("Hộp iinf trong ảnh HEIF/AVIF bị cắt cụt.".to_string());
                            }
                            let mut ver_hdr = [0u8; 4];
                            file.seek(SeekFrom::Start(c_start))
                                .map_err(|e| format!("Lỗi seek iinf: {e}"))?;
                            file.read_exact(&mut ver_hdr)
                                .map_err(|e| format!("Lỗi đọc header iinf: {e}"))?;
                            let iinf_version = ver_hdr[0];
                            let mut infe_pos = c_start + if iinf_version == 0 { 6 } else { 8 };
                            if infe_pos > c_end {
                                return Err("Hộp iinf trong ảnh HEIF/AVIF không hợp lệ.".to_string());
                            }
                            while infe_pos < c_end {
                                let (in_start, in_end, in_type) =
                                    read_isobmff_box_header(&mut file, infe_pos, c_end)?;
                                if &in_type == b"infe" {
                                    let in_len = (in_end - in_start).min(4096) as usize;
                                    let mut infe_data = vec![0u8; in_len];
                                    file.seek(SeekFrom::Start(in_start))
                                        .map_err(|e| format!("Lỗi seek infe: {e}"))?;
                                    file.read_exact(&mut infe_data)
                                        .map_err(|e| format!("Lỗi đọc infe: {e}"))?;
                                    if infe_data.len() >= 4 {
                                        let infe_ver = infe_data[0];
                                        if infe_ver >= 2 {
                                            let type_off = if infe_ver == 2 { 8 } else { 10 };
                                            if infe_data.len() >= type_off + 4 {
                                                let item_type = &infe_data[type_off..type_off + 4];
                                                if item_type == b"Exif" {
                                                    return Err("Kiểm tra hậu xử lý thất bại: vẫn còn item EXIF trong hộp meta/iinf của ảnh HEIF/AVIF.".to_string());
                                                }
                                                if item_type == b"mime"
                                                    && infe_data[type_off + 4..]
                                                        .windows(b"application/rdf+xml".len())
                                                        .any(|w| w == b"application/rdf+xml")
                                                {
                                                    return Err("Kiểm tra hậu xử lý thất bại: vẫn còn item XMP (application/rdf+xml) trong hộp meta/iinf của ảnh HEIF/AVIF.".to_string());
                                                }
                                            }
                                        } else if infe_data.windows(4).any(|w| w == b"Exif")
                                            || infe_data
                                                .windows(b"application/rdf+xml".len())
                                                .any(|w| w == b"application/rdf+xml")
                                        {
                                            return Err("Kiểm tra hậu xử lý thất bại: vẫn còn item EXIF/XMP trong hộp meta/iinf của ảnh HEIF/AVIF.".to_string());
                                        }
                                    }
                                }
                                infe_pos = in_end;
                            }
                        }
                        _ => {}
                    }
                    child_pos = c_end;
                }
            }
            _ => {}
        }

        pos = box_end;
    }

    if !saw_image_ftyp {
        return Err("Kiểm tra hậu xử lý thất bại: không tìm thấy hộp ftyp ảnh HEIF/AVIF hợp lệ.".to_string());
    }
    Ok(())
}

/// Quét streaming theo cửa sổ trượt 64KB (tốn cố định ~64KB RAM kể cả với ảnh TIFF hàng trăm MB).
fn scan_file_for_forbidden_signatures(path: &Path, forbidden: &[&[u8]]) -> Result<(), String> {
    let mut file = File::open(path)
        .map_err(|e| format!("Không thể mở bản sao sạch để kiểm tra XMP/IPTC: {e}"))?;
    let max_sig_len = forbidden.iter().map(|s| s.len()).max().unwrap_or(0);
    if max_sig_len == 0 {
        return Ok(());
    }
    let overlap = max_sig_len.saturating_sub(1);
    const CHUNK_SIZE: usize = 64 * 1024;
    let mut buf = vec![0u8; overlap + CHUNK_SIZE];
    let mut carry = 0usize;

    loop {
        let n = file
            .read(&mut buf[carry..carry + CHUNK_SIZE])
            .map_err(|e| format!("Không thể đọc bản sao sạch để kiểm tra XMP/IPTC: {e}"))?;
        if n == 0 {
            break;
        }
        let valid_len = carry + n;
        {
            let valid = &buf[..valid_len];
            for sig in forbidden {
                if valid.windows(sig.len()).any(|win| win == *sig) {
                    return Err(format!(
                        "Kiểm tra hậu xử lý thất bại: vẫn còn dấu vết metadata '{}' trong bản sao sạch.",
                        String::from_utf8_lossy(sig)
                    ));
                }
            }
        }
        if valid_len >= overlap && overlap > 0 {
            let start = valid_len - overlap;
            buf.copy_within(start..valid_len, 0);
            carry = overlap;
        } else {
            carry = valid_len;
        }
    }
    Ok(())
}

/// Kiểm tra hậu xử lý (fail-closed): đọc lại bản sao sạch bằng `kamadak-exif` (phân biệt `Error::NotFound`
/// với lỗi parse/container hỏng), kiểm tra trực tiếp hộp `ftyp`/`meta`/`iinf` cho AVIF/HEIC/HEIF,
/// kiểm tra thẻ phi cấu trúc cho TIFF, và quét streaming 64KB tìm chữ ký XMP/IPTC
/// (`http://ns.adobe.com/xap/`, `<x:xmpmeta`, `Photoshop 3.0`) trên JPEG/PNG/WebP/HEIC/HEIF/TIFF/AVIF.
pub fn verify_no_exif(path: &Path) -> Result<(), String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();

    let file =
        File::open(path).map_err(|e| format!("Không thể mở bản sao sạch để kiểm tra EXIF: {e}"))?;
    let mut reader = BufReader::new(file);

    match ExifReader::new().read_from_container(&mut reader) {
        Ok(exif_data) => {
            if matches!(ext.as_str(), "tif" | "tiff") {
                for field in exif_data.fields() {
                    if !is_structural_tiff_tag(field.tag) {
                        return Err(format!(
                            "Kiểm tra hậu xử lý thất bại: vẫn còn thẻ metadata TIFF/EXIF ({}) trong bản sao sạch.",
                            field.tag
                        ));
                    }
                }
            } else if matches!(ext.as_str(), "jpg" | "jpeg") {
                // JPEG chỉ được phép giữ duy nhất thẻ cấu trúc Orientation (1..=8) để ảnh dọc không bị lật ngang
                for field in exif_data.fields() {
                    if field.tag != exif::Tag::Orientation {
                        return Err(format!(
                            "Kiểm tra hậu xử lý thất bại: vẫn còn thẻ EXIF ({}) trong bản sao sạch.",
                            field.tag
                        ));
                    }
                }
            } else if let Some(first) = exif_data.fields().next() {
                return Err(format!(
                    "Kiểm tra hậu xử lý thất bại: vẫn còn thẻ EXIF ({}) trong bản sao sạch.",
                    first.tag
                ));
            }
        }
        Err(exif::Error::NotFound(_)) => {
            // Container hợp lệ và không còn thẻ EXIF nào — tiếp tục kiểm tra các tầng sau
        }
        Err(exif_err) => {
            if matches!(ext.as_str(), "avif" | "heic" | "heif") {
                // AVIF không có brand `mif1` khiến kamadak-exif trả InvalidFormat -> kiểm tra trực tiếp ISO-BMFF
                verify_isobmff_image_no_exif(path)?;
            } else {
                return Err(format!(
                    "Kiểm tra hậu xử lý thất bại: không thể xác minh container ảnh sạch EXIF ({exif_err})."
                ));
            }
        }
    }

    if matches!(ext.as_str(), "avif" | "heic" | "heif") {
        verify_isobmff_image_no_exif(path)?;
    }
    if matches!(ext.as_str(), "jpg" | "jpeg") {
        verify_jpeg_segments_clean(path)?;
    }

    if matches!(
        ext.as_str(),
        "jpg" | "jpeg" | "png" | "webp" | "heic" | "heif" | "tif" | "tiff" | "avif"
    ) {
        const FORBIDDEN_SIGS: &[&[u8]] = &[
            b"http://ns.adobe.com/xap/",
            b"<x:xmpmeta",
            b"Photoshop 3.0",
        ];
        scan_file_for_forbidden_signatures(path, FORBIDDEN_SIGS)?;
    }
    Ok(())
}

/// Thử gọi `exiftool -all= -overwrite_original` lên bản sao (dùng đường dẫn tuyệt đối đã cache).
fn try_strip_with_exiftool(dst_path: &Path) -> bool {
    let Some(bin) = exiftool_binary() else {
        return false;
    };
    let mut cmd = Command::new(&bin);
    cmd.args(["-all=", "-overwrite_original"]).arg(dst_path);
    run_command_with_timeout(&mut cmd, Duration::from_secs(60), "exiftool")
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Tạo bản sao sạch không còn EXIF/GPS/XMP/IPTC trong thư mục con `exif_map_clean/`.
/// Với JPEG/PNG dùng bộ cắt Whitelist lossless thuần Rust (loại bỏ cả APP lạ, C2PA, trailer sau EOI/IEND);
/// với định dạng khác ưu tiên `exiftool -all=`, fallback lossless WebP hoặc `little_exif` (kèm cảnh báo).
/// Luôn kiểm tra hậu xử lý bằng `verify_no_exif`. File gốc luôn giữ nguyên 100%.
pub fn strip_metadata_copy(
    src_path: &Path,
    custom_name: Option<&str>,
) -> Result<StripResult, String> {
    if !src_path.exists() {
        return Err("Không tìm thấy tệp ảnh gốc.".to_string());
    }

    let dst_path = next_copy_path_in_dir(src_path, "exif_map_clean", "clean", custom_name)?;
    if let Some(parent) = dst_path.parent() {
        ensure_safe_output_dir(parent)?;
    }

    let ext = src_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();

    let result = match ext.as_str() {
        "jpg" | "jpeg" => {
            let bytes =
                fs::read(src_path).map_err(|e| format!("Không thể đọc tệp ảnh JPEG gốc: {e}"))?;
            let cleaned = strip_jpeg_metadata(&bytes)?;
            write_private_file(&dst_path, &cleaned)
                .map_err(|e| format!("Không thể ghi bản sao sạch JPEG: {e}"))?;
            StripResult {
                path: dst_path.clone(),
                method: "whitelist_jpeg".to_string(),
                warning: None,
            }
        }
        "png" => {
            let bytes =
                fs::read(src_path).map_err(|e| format!("Không thể đọc tệp ảnh PNG gốc: {e}"))?;
            let cleaned = strip_png_metadata(&bytes)?;
            write_private_file(&dst_path, &cleaned)
                .map_err(|e| format!("Không thể ghi bản sao sạch PNG: {e}"))?;
            StripResult {
                path: dst_path.clone(),
                method: "whitelist_png".to_string(),
                warning: None,
            }
        }
        "webp" => {
            fs::copy(src_path, &dst_path)
                .map_err(|e| format!("Không thể sao chép tệp ảnh gốc: {e}"))?;
            restrict_private_file_permissions(&dst_path);
            if try_strip_with_exiftool(&dst_path) {
                StripResult {
                    path: dst_path.clone(),
                    method: "exiftool".to_string(),
                    warning: None,
                }
            } else {
                let bytes = fs::read(src_path)
                    .map_err(|e| format!("Không thể đọc tệp ảnh WebP gốc: {e}"))?;
                let cleaned = match strip_webp_metadata(&bytes) {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = fs::remove_file(&dst_path);
                        return Err(e);
                    }
                };
                write_private_file(&dst_path, &cleaned)
                    .map_err(|e| format!("Không thể ghi bản sao sạch WebP: {e}"))?;
                StripResult {
                    path: dst_path.clone(),
                    method: "lossless_webp".to_string(),
                    warning: None,
                }
            }
        }
        _ => {
            fs::copy(src_path, &dst_path)
                .map_err(|e| format!("Không thể sao chép tệp ảnh gốc: {e}"))?;
            restrict_private_file_permissions(&dst_path);
            if try_strip_with_exiftool(&dst_path) {
                StripResult {
                    path: dst_path.clone(),
                    method: "exiftool".to_string(),
                    warning: None,
                }
            } else {
                if let Err(err) = Metadata::new().write_to_file(&dst_path) {
                    let _ = fs::remove_file(&dst_path);
                    let ext_label = if ext.is_empty() { "này" } else { ext.as_str() };
                    let hint = exiftool_install_hint();
                    return Err(format!(
                        "Định dạng .{ext_label} chưa thể xóa EXIF lossless khi máy chưa cài exiftool (little_exif: {err}). Hãy cài {hint} để xóa sạch lossless, hoặc bật 'Xóa tuyệt đối (Re-encode)'."
                    ));
                }
                let hint = exiftool_install_hint();
                StripResult {
                    path: dst_path.clone(),
                    method: "little_exif".to_string(),
                    warning: Some(format!(
                        "Máy chưa cài exiftool; đã dùng little_exif nên một số thẻ ẩn trên HEIC/TIFF/AVIF có thể chưa xóa hết. Với ảnh nhạy cảm, hãy bật 'Xóa tuyệt đối (Re-encode)' hoặc cài {hint}."
                    )),
                }
            }
        }
    };

    if let Err(err) = verify_no_exif(&result.path) {
        let _ = fs::remove_file(&result.path);
        return Err(err);
    }
    restrict_private_file_permissions(&result.path);

    Ok(result)
}

/// Xóa metadata JPEG không nén lại theo hướng WHITELIST (mặc định giữ ICC_PROFILE để không lệch màu).
pub fn strip_jpeg_metadata(bytes: &[u8]) -> Result<Vec<u8>, String> {
    strip_jpeg_metadata_with_options(bytes, true)
}

/// Tạo phân đoạn APP1 EXIF tối giản (36 byte) chỉ chứa duy nhất 1 thẻ `Orientation` (2..=8)
/// mà không sao chép bất kỳ byte nào từ tệp gốc, giúp ảnh chụp dọc không bị xoay ngang khi xóa lossless.
fn build_minimal_orientation_app1(orientation: u8) -> [u8; 36] {
    [
        0xFF, 0xE1, // APP1 marker
        0x00, 0x22, // length = 34 (2 + 32)
        b'E', b'x', b'i', b'f', 0x00, 0x00, // Exif header
        b'M', b'M', 0x00, 0x2A, 0x00, 0x00, 0x00, 0x08, // TIFF big-endian, IFD0 at offset 8
        0x00, 0x01, // 1 IFD0 entry
        0x01, 0x12, // Tag: Orientation (0x0112)
        0x00, 0x03, // Type: SHORT (3)
        0x00, 0x00, 0x00, 0x01, // Count: 1
        0x00, orientation, 0x00, 0x00, // Value (big-endian u16 left-aligned)
        0x00, 0x00, 0x00, 0x00, // Next IFD offset = 0
    ]
}

fn extract_jpeg_orientation(bytes: &[u8]) -> Option<u8> {
    let mut cursor = std::io::Cursor::new(bytes);
    let exif_data = ExifReader::new().read_from_container(&mut cursor).ok()?;
    let field = exif_data.get_field(exif::Tag::Orientation, exif::In::PRIMARY)?;
    let val = field.value.get_uint(0)?;
    if (2..=8).contains(&val) {
        Some(val as u8)
    } else {
        None
    }
}

/// Kiểm tra cấu trúc phân đoạn JPEG hậu xử lý: từ chối APP0 có thumbnail/JFXX,
/// APP14 không đúng chuẩn Adobe 12 byte, APP2 không phải ICC_PROFILE, mọi APP3..13/15, COM,
/// và dữ liệu thừa bám đuôi sau EOI.
fn verify_jpeg_segments_clean(path: &Path) -> Result<(), String> {
    let bytes = fs::read(path)
        .map_err(|e| format!("Không thể đọc bản sao JPEG để kiểm tra phân đoạn: {e}"))?;
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return Err("Kiểm tra hậu xử lý thất bại: bản sao JPEG thiếu header SOI.".to_string());
    }
    let mut i = 2usize;
    let mut found_eoi = false;
    while i < bytes.len() {
        if bytes[i] != 0xFF {
            return Err("Kiểm tra hậu xử lý thất bại: cấu trúc marker JPEG không hợp lệ.".to_string());
        }
        while i < bytes.len() && bytes[i] == 0xFF {
            i += 1;
        }
        if i >= bytes.len() {
            return Err("Kiểm tra hậu xử lý thất bại: JPEG bị cắt cụt.".to_string());
        }
        let marker = bytes[i];
        i += 1;
        if marker == 0xD9 {
            found_eoi = true;
            if i != bytes.len() {
                return Err("Kiểm tra hậu xử lý thất bại: vẫn còn dữ liệu thừa sau marker EOI trong JPEG.".to_string());
            }
            break;
        }
        if marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            continue;
        }
        if i + 2 > bytes.len() {
            return Err("Kiểm tra hậu xử lý thất bại: độ dài phân đoạn JPEG bị cắt cụt.".to_string());
        }
        let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
        if seg_len < 2 || i + seg_len > bytes.len() {
            return Err("Kiểm tra hậu xử lý thất bại: độ dài phân đoạn JPEG không hợp lệ.".to_string());
        }
        let seg_end = i + seg_len;
        let payload = &bytes[i + 2..seg_end];

        if marker == 0xDA {
            i = seg_end;
            let mut next_marker_pos = None;
            while i < bytes.len() {
                if bytes[i] == 0xFF {
                    let ff_pos = i;
                    while i < bytes.len() && bytes[i] == 0xFF {
                        i += 1;
                    }
                    if i >= bytes.len() {
                        break;
                    }
                    let nb = bytes[i];
                    if nb == 0x00 || (0xD0..=0xD7).contains(&nb) {
                        i += 1;
                        continue;
                    }
                    next_marker_pos = Some(ff_pos);
                    break;
                }
                i += 1;
            }
            i = next_marker_pos.ok_or_else(|| {
                "Kiểm tra hậu xử lý thất bại: thiếu EOI sau luồng nén JPEG.".to_string()
            })?;
            continue;
        }

        match marker {
            0xE0 => {
                let valid_jfif = payload.len() == 14
                    && payload.starts_with(b"JFIF\0")
                    && payload[12] == 0
                    && payload[13] == 0;
                if !valid_jfif {
                    return Err("Kiểm tra hậu xử lý thất bại: phân đoạn APP0 chứa thumbnail hoặc dữ liệu không phải JFIF chuẩn.".to_string());
                }
            }
            0xE1 => {
                // Chỉ chấp nhận APP1 tối giản đúng 32 byte chứa duy nhất Orientation (hoặc đã được kamadak-exif kiểm tra ở trên)
                if payload.len() != 32 || !payload.starts_with(b"Exif\0\0") {
                    return Err("Kiểm tra hậu xử lý thất bại: vẫn còn phân đoạn APP1 chứa metadata trong JPEG.".to_string());
                }
            }
            0xE2 => {
                if !payload.starts_with(b"ICC_PROFILE\0") || payload.starts_with(b"MPF\0") {
                    return Err("Kiểm tra hậu xử lý thất bại: vẫn còn phân đoạn APP2 phi ICC trong JPEG.".to_string());
                }
            }
            0xEE => {
                if payload.len() != 12 || !payload.starts_with(b"Adobe\0") {
                    return Err("Kiểm tra hậu xử lý thất bại: phân đoạn APP14 không phải chuẩn Adobe 12 byte.".to_string());
                }
            }
            0xE3..=0xED | 0xEF | 0xFE => {
                return Err(format!(
                    "Kiểm tra hậu xử lý thất bại: vẫn còn phân đoạn metadata 0xFF{marker:02X} trong JPEG."
                ));
            }
            _ => {}
        }
        i = seg_end;
    }
    if !found_eoi {
        return Err("Kiểm tra hậu xử lý thất bại: JPEG thiếu marker EOI.".to_string());
    }
    Ok(())
}

/// Xóa metadata JPEG theo hướng WHITELIST nghiêm ngặt:
/// - Giữ: SOI, APP0 JFIF chuẩn 14 byte (cắt sạch thumbnail nhúng & bỏ JFXX), APP14 Adobe chuẩn 12 byte,
///   APP2 ICC_PROFILE (nếu `keep_icc == true`), các marker cấu trúc ảnh, SOS, EOI.
/// - Bảo toàn duy nhất thẻ Orientation (2..=8) bằng phân đoạn APP1 tổng hợp 36 byte (0 byte từ file gốc)
///   để ảnh chụp dọc không bị xoay ngang.
/// - Bỏ: mọi APP1 gốc (EXIF/GPS/XMP/MakerNote), APP2 MPF, APP3..APP13, APP15, COM và dữ liệu thừa sau EOI.
pub fn strip_jpeg_metadata_with_options(bytes: &[u8], keep_icc: bool) -> Result<Vec<u8>, String> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return Err("Tệp JPEG không hợp lệ (thiếu header SOI 0xFFD8).".to_string());
    }

    let preserved_orientation = extract_jpeg_orientation(bytes);

    let mut out = Vec::with_capacity(bytes.len());
    out.extend_from_slice(&[0xFF, 0xD8]);
    let mut orientation_written = false;

    let mut i = 2usize;
    let mut found_sos = false;
    let mut found_eoi = false;

    while i < bytes.len() {
        if bytes[i] != 0xFF {
            return Err(format!(
                "Cấu trúc JPEG không hợp lệ tại vị trí byte {i} (mong đợi marker 0xFF)."
            ));
        }

        while i < bytes.len() && bytes[i] == 0xFF {
            i += 1;
        }
        if i >= bytes.len() {
            return Err("Tệp JPEG bị cắt cụt tại marker cuối.".to_string());
        }

        let marker = bytes[i];
        i += 1;

        if marker == 0xD9 {
            out.extend_from_slice(&[0xFF, 0xD9]);
            found_eoi = true;
            break;
        }

        if marker == 0x00 || marker == 0xD8 {
            return Err(format!(
                "Marker JPEG không hợp lệ (0xFF{marker:02X}) ngoài dữ liệu nén."
            ));
        }

        if marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            out.extend_from_slice(&[0xFF, marker]);
            continue;
        }

        if i + 2 > bytes.len() {
            return Err(format!(
                "Tệp JPEG bị cắt cụt ở độ dài phân đoạn 0xFF{marker:02X}."
            ));
        }
        let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
        if seg_len < 2 || i + seg_len > bytes.len() {
            return Err(format!(
                "Độ dài phân đoạn JPEG 0xFF{marker:02X} không hợp lệ ({seg_len} byte)."
            ));
        }

        let seg_end = i + seg_len;
        let payload = &bytes[i + 2..seg_end];

        if marker == 0xDA {
            if !orientation_written {
                if let Some(orient) = preserved_orientation {
                    out.extend_from_slice(&build_minimal_orientation_app1(orient));
                    orientation_written = true;
                }
            }
            found_sos = true;
            out.extend_from_slice(&[0xFF, 0xDA]);
            out.extend_from_slice(&bytes[i..seg_end]);
            i = seg_end;

            let scan_start = i;
            let mut next_marker_pos: Option<usize> = None;

            while i < bytes.len() {
                if bytes[i] == 0xFF {
                    let ff_pos = i;
                    while i < bytes.len() && bytes[i] == 0xFF {
                        i += 1;
                    }
                    if i >= bytes.len() {
                        return Err(
                            "Tệp JPEG bị cắt cụt trong dữ liệu nén (thiếu marker EOI).".to_string()
                        );
                    }
                    let next_byte = bytes[i];
                    if next_byte == 0x00 || (0xD0..=0xD7).contains(&next_byte) {
                        i += 1;
                        continue;
                    }
                    next_marker_pos = Some(ff_pos);
                    break;
                }
                i += 1;
            }

            let Some(scan_end) = next_marker_pos else {
                return Err("Tệp JPEG bị thiếu marker EOI kết thúc luồng nén.".to_string());
            };
            out.extend_from_slice(&bytes[scan_start..scan_end]);
            i = scan_end;
            continue;
        }

        if marker == 0xE0 {
            // Chỉ giữ APP0 JFIF chuẩn đúng 14 byte, cắt sạch thumbnail nhúng (Xthumbnail/Ythumbnail) và bỏ mọi JFXX/payload lạ
            if payload.len() >= 14 && payload.starts_with(b"JFIF\0") {
                let mut clean_jfif = [0u8; 14];
                clean_jfif.copy_from_slice(&payload[..14]);
                clean_jfif[12] = 0; // Xthumbnail = 0
                clean_jfif[13] = 0; // Ythumbnail = 0
                out.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x10]);
                out.extend_from_slice(&clean_jfif);
            }
            if !orientation_written {
                if let Some(orient) = preserved_orientation {
                    out.extend_from_slice(&build_minimal_orientation_app1(orient));
                    orientation_written = true;
                }
            }
            i = seg_end;
            continue;
        }

        if !orientation_written {
            if let Some(orient) = preserved_orientation {
                out.extend_from_slice(&build_minimal_orientation_app1(orient));
                orientation_written = true;
            }
        }

        let keep = match marker {
            0xEE => payload.len() == 12 && payload.starts_with(b"Adobe\0"),
            0xE2 => {
                keep_icc
                    && payload.starts_with(b"ICC_PROFILE\0")
                    && !payload.starts_with(b"MPF\0")
            }
            0xC0..=0xC3
            | 0xC4
            | 0xC5..=0xC7
            | 0xC9..=0xCB
            | 0xCC
            | 0xCD..=0xCF
            | 0xDB..=0xDF => true,
            _ => false,
        };

        if keep {
            out.extend_from_slice(&[0xFF, marker]);
            out.extend_from_slice(&bytes[i..seg_end]);
        }

        i = seg_end;
    }

    if !found_sos || !found_eoi {
        return Err("Tệp JPEG không hoàn chỉnh (thiếu phân đoạn ảnh SOS hoặc marker EOI).".to_string());
    }

    Ok(out)
}

/// Tính CRC-32 chuẩn IEEE 802.3 cho chunk PNG.
fn png_crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

/// Xóa metadata PNG không nén lại theo hướng WHITELIST (mặc định giữ iCCP).
pub fn strip_png_metadata(bytes: &[u8]) -> Result<Vec<u8>, String> {
    strip_png_metadata_with_options(bytes, true)
}

/// Xóa metadata PNG theo hướng WHITELIST + kiểm tra độ dài và CRC-32 từng chunk.
pub fn strip_png_metadata_with_options(bytes: &[u8], keep_icc: bool) -> Result<Vec<u8>, String> {
    const PNG_SIG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    if bytes.len() < 8 || bytes[..8] != PNG_SIG {
        return Err("Tệp PNG không hợp lệ (thiếu chữ ký PNG 8 byte).".to_string());
    }

    let mut out = Vec::with_capacity(bytes.len());
    out.extend_from_slice(&PNG_SIG);

    let mut i = 8usize;
    let mut seen_ihdr = false;
    let mut found_iend = false;

    while i < bytes.len() {
        if i + 12 > bytes.len() {
            return Err("Tệp PNG bị cắt cụt ở phần đầu chunk.".to_string());
        }

        let data_len =
            u32::from_be_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]]) as usize;
        let chunk_type = &bytes[i + 4..i + 8];

        let Some(chunk_end) = i.checked_add(12).and_then(|v| v.checked_add(data_len)) else {
            return Err("Độ dài chunk PNG bị tràn số.".to_string());
        };
        if chunk_end > bytes.len() {
            return Err(format!(
                "Chunk PNG '{}' có độ dài ({data_len} byte) vượt quá kích thước tệp.",
                String::from_utf8_lossy(chunk_type)
            ));
        }

        let stored_crc = u32::from_be_bytes([
            bytes[chunk_end - 4],
            bytes[chunk_end - 3],
            bytes[chunk_end - 2],
            bytes[chunk_end - 1],
        ]);
        let computed_crc = png_crc32(&bytes[i + 4..chunk_end - 4]);
        if stored_crc != computed_crc {
            return Err(format!(
                "Chunk PNG '{}' bị hỏng CRC (lưu: 0x{stored_crc:08X}, tính được: 0x{computed_crc:08X}).",
                String::from_utf8_lossy(chunk_type)
            ));
        }

        if !seen_ihdr {
            if chunk_type != b"IHDR" {
                return Err("Tệp PNG không hợp lệ (chunk đầu tiên không phải IHDR).".to_string());
            }
            seen_ihdr = true;
        }

        let keep = match chunk_type {
            b"IHDR" | b"PLTE" | b"IDAT" | b"IEND" => true,
            b"tRNS" | b"gAMA" | b"cHRM" | b"sRGB" | b"sBIT" | b"bKGD" | b"pHYs" | b"cICP" => true,
            b"iCCP" => keep_icc,
            b"acTL" | b"fcTL" | b"fdAT" => true,
            _ => false,
        };

        if keep {
            out.extend_from_slice(&bytes[i..chunk_end]);
        }

        i = chunk_end;

        if chunk_type == b"IEND" {
            found_iend = true;
            break;
        }
    }

    if !seen_ihdr || !found_iend {
        return Err("Tệp PNG không hoàn chỉnh (thiếu IHDR hoặc IEND).".to_string());
    }

    Ok(out)
}

/// Xóa không nén lại (lossless) các chunk EXIF và XMP trong ảnh WebP (RIFF),
/// đồng thời xóa cờ bit EXIF (0x08) và XMP (0x04) trong chunk VP8X nếu có.
pub fn strip_webp_metadata(bytes: &[u8]) -> Result<Vec<u8>, String> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return Err("Tệp WebP không hợp lệ (thiếu header RIFF/WEBP).".to_string());
    }

    let mut out = Vec::with_capacity(bytes.len());
    out.extend_from_slice(&bytes[..12]);
    let mut i = 12usize;

    while i + 8 <= bytes.len() {
        let fourcc = &bytes[i..i + 4];
        let chunk_size =
            u32::from_le_bytes([bytes[i + 4], bytes[i + 5], bytes[i + 6], bytes[i + 7]]) as usize;
        let padded_size = chunk_size.saturating_add(chunk_size & 1);
        let Some(chunk_end) = i.checked_add(8).and_then(|v| v.checked_add(padded_size)) else {
            out.extend_from_slice(&bytes[i..]);
            break;
        };
        if chunk_end > bytes.len() {
            out.extend_from_slice(&bytes[i..]);
            break;
        }

        if fourcc == b"EXIF" || fourcc == b"XMP " {
            i = chunk_end;
            continue;
        }

        if fourcc == b"VP8X" && chunk_size >= 10 {
            let mut vp8x = bytes[i..chunk_end].to_vec();
            vp8x[8] &= !(0x08 | 0x04);
            out.extend_from_slice(&vp8x);
        } else {
            out.extend_from_slice(&bytes[i..chunk_end]);
        }

        i = chunk_end;
    }

    let riff_size = (out.len().saturating_sub(8)) as u32;
    out[4..8].copy_from_slice(&riff_size.to_le_bytes());
    Ok(out)
}

fn sanitize_custom_stem(raw: &str, ext: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let cleaned: String = trimmed
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let lower_ext = format!(".{}", ext.to_ascii_lowercase());
    let without_ext = if cleaned.to_ascii_lowercase().ends_with(&lower_ext) {
        &cleaned[..cleaned.len() - lower_ext.len()]
    } else {
        cleaned.as_str()
    };
    let final_stem = without_ext.trim().trim_matches('.');
    if final_stem.is_empty() {
        None
    } else {
        Some(final_stem.to_string())
    }
}

fn next_copy_path_in_dir(
    src_path: &Path,
    dir_name: &str,
    suffix: &str,
    custom_name: Option<&str>,
) -> Result<PathBuf, String> {
    let parent = src_path.parent().unwrap_or_else(|| Path::new("."));
    let out_dir = parent.join(dir_name);
    let stem = src_path
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(|| "Tên tệp ảnh không hợp lệ.".to_string())?;
    let ext = src_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("jpg");

    let base_name = custom_name
        .and_then(|raw| sanitize_custom_stem(raw, ext))
        .unwrap_or_else(|| format!("{stem}_{suffix}"));

    let mut candidate = out_dir.join(format!("{base_name}.{ext}"));
    let mut counter = 2u32;
    while candidate.symlink_metadata().is_ok() {
        candidate = out_dir.join(format!("{base_name}_{counter}.{ext}"));
        counter += 1;
    }
    Ok(candidate)
}

pub fn decimal_to_dms_ur64(decimal: f64) -> Vec<uR64> {
    let abs = decimal.abs();
    let deg = abs.floor() as u32;
    let rem_min = (abs - deg as f64) * 60.0;
    let min = rem_min.floor() as u32;
    let sec = (rem_min - min as f64) * 60.0;
    let sec_scaled = (sec * 10_000.0).round() as u32;

    vec![
        uR64 {
            nominator: deg,
            denominator: 1,
        },
        uR64 {
            nominator: min,
            denominator: 1,
        },
        uR64 {
            nominator: sec_scaled,
            denominator: 10_000,
        },
    ]
}

pub fn normalize_exif_datetime(raw: &str) -> Option<String> {
    let s = raw.trim().replace('T', " ");
    if s.len() < 10 {
        return None;
    }
    let parts: Vec<&str> = s.split_whitespace().collect();
    let date = parts[0].replace('-', ":");
    if date.len() != 10 {
        return None;
    }
    let time = match parts.get(1) {
        Some(t) if t.len() == 5 => format!("{t}:00"),
        Some(t) if t.len() >= 8 => t[..8].to_string(),
        _ => "00:00:00".to_string(),
    };
    Some(format!("{date} {time}"))
}

/// Mã hóa phần trăm (percent-encoding chuẩn RFC 8089 / RFC 3986) cho đường dẫn trong `file://` URI,
/// loại bỏ nguy cơ chèn dòng/ký tự điều khiển và hỗ trợ tên tệp có khoảng trắng, `#`, `?`, `%`, tiếng Việt UTF-8.
#[allow(dead_code)]
fn encode_file_uri_path(raw_bytes: &[u8]) -> String {
    let mut out = String::with_capacity(raw_bytes.len() + 16);
    for &b in raw_bytes {
        let unreserved = b.is_ascii_alphanumeric()
            || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/');
        if unreserved {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn copy_file_to_clipboard(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Err("Không tìm thấy tệp ảnh để sao chép vào clipboard.".to_string());
    }
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());

    #[cfg(target_os = "macos")]
    {
        let osascript_bin = resolve_trusted_executable("osascript")
            .ok_or_else(|| "Không tìm thấy lệnh hệ thống osascript trong PATH.".to_string())?;
        let mut cmd = Command::new(&osascript_bin);
        cmd.arg("-e")
            .arg("on run argv\nset the clipboard to (POSIX file (item 1 of argv))\nend run")
            .arg("--")
            .arg(canonical.as_os_str());
        let output = run_command_with_timeout(&mut cmd, Duration::from_secs(15), "osascript")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!("Lỗi sao chép clipboard macOS: {}", stderr.trim()));
        }
        return Ok(());
    }

    #[cfg(target_os = "windows")]
    {
        let raw = canonical.to_string_lossy();
        let clean = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
        let ps_bin = resolve_trusted_executable("powershell")
            .ok_or_else(|| "Không tìm thấy PowerShell trong PATH hệ thống.".to_string())?;
        let mut cmd = Command::new(&ps_bin);
        cmd.args([
            "-NoProfile",
            "-STA",
            "-Command",
            "Set-Clipboard -LiteralPath $env:EXIF_MAP_CLIP_PATH",
        ]);
        cmd.env("EXIF_MAP_CLIP_PATH", clean);
        let output = run_command_with_timeout(&mut cmd, Duration::from_secs(15), "PowerShell Set-Clipboard")?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!("Lỗi sao chép clipboard Windows: {}", stderr.trim()));
        }
        return Ok(());
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        use std::os::unix::ffi::OsStrExt;
        let encoded_path = encode_file_uri_path(canonical.as_os_str().as_bytes());
        let uri = format!("file://{encoded_path}\r\n");
        let candidates: &[(&str, &[&str])] = &[
            ("wl-copy", &["--type", "text/uri-list"]),
            ("xclip", &["-selection", "clipboard", "-t", "text/uri-list"]),
        ];
        for (bin, args) in candidates {
            let Some(resolved_bin) = resolve_trusted_executable(bin) else {
                continue;
            };
            if let Ok(mut child) = Command::new(&resolved_bin)
                .args(*args)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(uri.as_bytes());
                }
                if let Ok(status) = child.wait() {
                    if status.success() {
                        return Ok(());
                    }
                }
            }
        }
        Err("Cần cài đặt `wl-copy` (Wayland) hoặc `xclip` (X11) để sao chép tệp ảnh vào clipboard trên Linux.".to_string())
    }
}

// =========================================================================
// Xóa & kiểm tra metadata Video (MP4, MOV, M4V, MKV, WebM, AVI, 3GP)
// Ưu tiên ffmpeg lossless remux (-map_metadata -1 -c copy); fallback bộ xử lý
// ISO-BMFF thuần Rust cho MP4/MOV/M4V/3GP (zero-fill in-place giữ nguyên stco/co64).
// File video gốc luôn được giữ nguyên 100%, bản sao lưu tại `exif_map_clean/`.
// =========================================================================

pub const SUPPORTED_VIDEO_EXTS: &[&str] = &["mp4", "mov", "m4v", "mkv", "webm", "avi", "3gp"];

pub fn is_supported_video(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| {
            let lower = e.to_ascii_lowercase();
            SUPPORTED_VIDEO_EXTS.contains(&lower.as_str())
        })
        .unwrap_or(false)
}

fn is_iso_bmff_ext(ext: &str) -> bool {
    matches!(ext, "mp4" | "mov" | "m4v" | "3gp")
}

pub fn is_ffmpeg_available() -> bool {
    ffmpeg_binary().is_some()
}

pub fn is_exiftool_available() -> bool {
    exiftool_binary().is_some()
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoMetadataSummary {
    pub filename: String,
    pub path: String,
    pub format: String,
    pub size_bytes: u64,
    pub has_gps: bool,
    pub gps_raw: Option<String>,
    pub creation_time: Option<String>,
    pub metadata_boxes: Vec<String>,
    pub telemetry_tracks: Vec<String>,
    pub details: Vec<(String, String)>,
    pub ffmpeg_available: bool,
    pub exiftool_available: bool,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Default)]
pub struct Mp4StripReport {
    pub boxes_cleared: usize,
    pub timestamps_zeroed: usize,
    pub telemetry_tracks: Vec<String>,
}

/// Đổi dấu thời gian MP4/QuickTime (số giây kể từ 1904-01-01 00:00:00 UTC) sang chuỗi dễ đọc.
pub fn format_mac_epoch(secs: u64) -> Option<String> {
    if secs == 0 {
        return None;
    }
    const MAC_TO_UNIX_EPOCH: i64 = 2_082_844_800;
    let unix_secs = (secs as i64).checked_sub(MAC_TO_UNIX_EPOCH)?;
    let days = unix_secs.div_euclid(86_400);
    let rem = unix_secs.rem_euclid(86_400);
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;

    // Thuật toán civil_from_days (Howard Hinnant) không cần crate bên ngoài
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    if !(1970..=2200).contains(&year) {
        return None;
    }
    Some(format!("{year:04}-{m:02}-{d:02} {hour:02}:{min:02}:{sec:02} UTC"))
}

/// Tìm chuỗi tọa độ GPS chuẩn ISO 6709 trong dữ liệu hộp MP4/QuickTime (VD: `+21.0285+105.8542/`).
fn extract_iso6709_gps(bytes: &[u8]) -> Option<String> {
    for i in 0..bytes.len() {
        if bytes[i] != b'+' && bytes[i] != b'-' {
            continue;
        }
        let mut j = i + 1;
        let mut lat_digits = 0usize;
        let mut lat_dot = false;
        while j < bytes.len() && (bytes[j].is_ascii_digit() || bytes[j] == b'.') {
            if bytes[j] == b'.' {
                if lat_dot {
                    break;
                }
                lat_dot = true;
            } else {
                lat_digits += 1;
            }
            j += 1;
        }
        if !lat_dot || lat_digits < 3 || j >= bytes.len() || (bytes[j] != b'+' && bytes[j] != b'-') {
            continue;
        }
        j += 1;
        let mut lon_digits = 0usize;
        let mut lon_dot = false;
        while j < bytes.len() && (bytes[j].is_ascii_digit() || bytes[j] == b'.') {
            if bytes[j] == b'.' {
                if lon_dot {
                    break;
                }
                lon_dot = true;
            } else {
                lon_digits += 1;
            }
            j += 1;
        }
        if !lon_dot || lon_digits < 3 {
            continue;
        }
        // Cho phép kèm độ cao tùy chọn (+015.0) và dấu '/' kết thúc
        if j < bytes.len() && (bytes[j] == b'+' || bytes[j] == b'-') {
            let mut k = j + 1;
            while k < bytes.len() && (bytes[k].is_ascii_digit() || bytes[k] == b'.') {
                k += 1;
            }
            j = k;
        }
        if j < bytes.len() && bytes[j] == b'/' {
            j += 1;
        }
        if let Ok(s) = std::str::from_utf8(&bytes[i..j]) {
            return Some(s.to_string());
        }
    }
    None
}

fn format_box_name(box_type: &[u8; 4]) -> String {
    if box_type[0] == 0xA9 {
        let rest: String = box_type[1..]
            .iter()
            .map(|&b| if b.is_ascii_graphic() { b as char } else { '?' })
            .collect();
        return format!("©{rest}");
    }
    box_type
        .iter()
        .map(|&b| {
            if b.is_ascii_graphic() || b == b' ' {
                b as char
            } else {
                '?'
            }
        })
        .collect::<String>()
        .trim()
        .to_string()
}

fn is_mp4_container_box(box_type: &[u8; 4]) -> bool {
    matches!(
        box_type,
        b"moov" | b"trak" | b"mdia" | b"minf" | b"edts" | b"dinf" | b"moof" | b"traf"
    )
}

fn is_mp4_metadata_box(box_type: &[u8; 4]) -> bool {
    box_type[0] == 0xA9
        || matches!(
            box_type,
            b"udta"
                | b"meta"
                | b"uuid"
                | b"XMP_"
                | b"cprt"
                | b"auth"
                | b"titl"
                | b"dscp"
                | b"perf"
                | b"gnre"
                | b"yrrc"
                | b"loci"
        )
}

fn read_mp4_box_header<S: Read + Seek>(
    stream: &mut S,
    offset: u64,
    end: u64,
) -> Result<(u64, [u8; 4], u64), String> {
    if offset + 8 > end {
        return Err("Cấu trúc hộp MP4/MOV bị cắt cụt (thiếu header 8 byte).".to_string());
    }
    stream
        .seek(SeekFrom::Start(offset))
        .map_err(|e| format!("Lỗi seek trong tệp MP4/MOV: {e}"))?;
    let mut hdr = [0u8; 8];
    stream
        .read_exact(&mut hdr)
        .map_err(|e| format!("Không thể đọc header hộp MP4/MOV: {e}"))?;
    let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
    let box_type = [hdr[4], hdr[5], hdr[6], hdr[7]];

    if size32 == 1 {
        if offset + 16 > end {
            return Err("Hộp MP4/MOV dạng 64-bit bị cắt cụt.".to_string());
        }
        let mut ext_hdr = [0u8; 8];
        stream
            .read_exact(&mut ext_hdr)
            .map_err(|e| format!("Không thể đọc kích thước 64-bit của hộp MP4/MOV: {e}"))?;
        let size64 = u64::from_be_bytes(ext_hdr);
        if size64 < 16 || size64 > end - offset {
            return Err("Kích thước 64-bit của hộp MP4/MOV không hợp lệ.".to_string());
        }
        Ok((size64, box_type, 16))
    } else if size32 == 0 {
        Ok((end - offset, box_type, 8))
    } else {
        let size = size32 as u64;
        if size < 8 || size > end - offset {
            return Err(format!(
                "Kích thước hộp '{}' không hợp lệ ({size} byte).",
                format_box_name(&box_type)
            ));
        }
        Ok((size, box_type, 8))
    }
}

fn write_zero_bytes<S: Write>(stream: &mut S, mut remaining: u64) -> Result<(), String> {
    const ZEROS: [u8; 8192] = [0u8; 8192];
    while remaining > 0 {
        let chunk = (remaining as usize).min(ZEROS.len());
        stream
            .write_all(&ZEROS[..chunk])
            .map_err(|e| format!("Không thể ghi đè byte 0 lên vùng metadata: {e}"))?;
        remaining -= chunk as u64;
    }
    Ok(())
}

fn push_unique(list: &mut Vec<String>, val: String) {
    if !list.iter().any(|x| x == &val) {
        list.push(val);
    }
}

/// Duyệt cây hộp ISO-BMFF và vô hiệu hóa tại chỗ các hộp metadata (`udta`, `meta`, `uuid`,
/// `XMP_`, `cprt`, `loci`, `©*`) bằng hộp `free` chứa toàn byte 0 cùng độ dài,
/// đồng thời đặt `creation_time`/`modification_time` về 0 trong `mvhd`/`tkhd`/`mdhd`.
/// Giữ nguyên 100% vị trí byte của `mdat`, `stco`, `co64` nên không cần nén lại video.
fn strip_mp4_range<S: Read + Write + Seek>(
    stream: &mut S,
    start: u64,
    end: u64,
    depth: usize,
    report: &mut Mp4StripReport,
    saw_valid_root: &mut bool,
) -> Result<(), String> {
    if depth > 12 {
        return Err("Cấu trúc hộp MP4/MOV lồng nhau quá sâu (nghi tệp hỏng).".to_string());
    }
    let mut offset = start;
    while offset < end {
        let (box_size, box_type, header_len) = read_mp4_box_header(stream, offset, end)?;
        let payload_start = offset + header_len;
        let payload_len = box_size - header_len;

        if depth == 0 && matches!(&box_type, b"ftyp" | b"moov") {
            *saw_valid_root = true;
        }

        if is_mp4_metadata_box(&box_type) {
            stream
                .seek(SeekFrom::Start(offset + 4))
                .map_err(|e| format!("Lỗi seek đổi tên hộp metadata: {e}"))?;
            stream
                .write_all(b"free")
                .map_err(|e| format!("Lỗi ghi tên hộp free: {e}"))?;
            stream
                .seek(SeekFrom::Start(payload_start))
                .map_err(|e| format!("Lỗi seek xóa payload hộp metadata: {e}"))?;
            write_zero_bytes(stream, payload_len)?;
            report.boxes_cleared += 1;
        } else if matches!(&box_type, b"mvhd" | b"tkhd" | b"mdhd") {
            if payload_len >= 12 {
                stream
                    .seek(SeekFrom::Start(payload_start))
                    .map_err(|e| format!("Lỗi seek đọc phiên bản header thời gian: {e}"))?;
                let mut ver = [0u8; 1];
                stream
                    .read_exact(&mut ver)
                    .map_err(|e| format!("Lỗi đọc phiên bản header thời gian: {e}"))?;
                if ver[0] == 0 {
                    stream
                        .seek(SeekFrom::Start(payload_start + 4))
                        .map_err(|e| format!("Lỗi seek xóa thời gian v0: {e}"))?;
                    stream
                        .write_all(&[0u8; 8])
                        .map_err(|e| format!("Lỗi ghi 0 thời gian v0: {e}"))?;
                    report.timestamps_zeroed += 1;
                } else if ver[0] == 1 && payload_len >= 20 {
                    stream
                        .seek(SeekFrom::Start(payload_start + 4))
                        .map_err(|e| format!("Lỗi seek xóa thời gian v1: {e}"))?;
                    stream
                        .write_all(&[0u8; 16])
                        .map_err(|e| format!("Lỗi ghi 0 thời gian v1: {e}"))?;
                    report.timestamps_zeroed += 1;
                }
            }
        } else if &box_type == b"hdlr" && payload_len >= 12 {
            stream
                .seek(SeekFrom::Start(payload_start + 8))
                .map_err(|e| format!("Lỗi seek đọc hdlr: {e}"))?;
            let mut handler = [0u8; 4];
            stream
                .read_exact(&mut handler)
                .map_err(|e| format!("Lỗi đọc loại track hdlr: {e}"))?;
            if matches!(&handler, b"tmcd" | b"meta" | b"mebx" | b"gpmd" | b"camm") {
                push_unique(&mut report.telemetry_tracks, format_box_name(&handler));
            }
        } else if is_mp4_container_box(&box_type) {
            strip_mp4_range(
                stream,
                payload_start,
                offset + box_size,
                depth + 1,
                report,
                saw_valid_root,
            )?;
        }

        offset += box_size;
    }

    if depth == 0 && !*saw_valid_root {
        return Err("Tệp không phải định dạng MP4/MOV/M4V/3GP hợp lệ (thiếu hộp ftyp/moov).".to_string());
    }
    Ok(())
}

/// Xóa sạch metadata trong buffer MP4/MOV/M4V/3GP thuần Rust (lossless, giữ nguyên độ dài tệp).
#[allow(dead_code)]
pub fn strip_mp4_metadata_lossless(bytes: &[u8]) -> Result<(Vec<u8>, Mp4StripReport), String> {
    if bytes.len() < 8 {
        return Err("Tệp MP4/MOV quá ngắn hoặc bị hỏng.".to_string());
    }
    let mut buf = bytes.to_vec();
    let len = buf.len() as u64;
    let mut report = Mp4StripReport::default();
    let mut saw_valid_root = false;
    {
        let mut cursor = Cursor::new(&mut buf);
        strip_mp4_range(&mut cursor, 0, len, 0, &mut report, &mut saw_valid_root)?;
    }
    Ok((buf, report))
}

fn strip_mp4_file_lossless(dst_path: &Path) -> Result<Mp4StripReport, String> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(dst_path)
        .map_err(|e| format!("Không thể mở bản sao video để xóa metadata: {e}"))?;
    let len = file
        .metadata()
        .map_err(|e| format!("Không thể đọc kích thước bản sao video: {e}"))?
        .len();
    if len < 8 {
        return Err("Tệp video quá ngắn hoặc bị hỏng.".to_string());
    }
    let mut report = Mp4StripReport::default();
    let mut saw_valid_root = false;
    strip_mp4_range(&mut file, 0, len, 0, &mut report, &mut saw_valid_root)?;
    file.flush()
        .map_err(|e| format!("Lỗi đồng bộ dữ liệu bản sao video xuống ổ đĩa: {e}"))?;
    Ok(report)
}

fn inspect_mp4_range<S: Read + Seek>(
    stream: &mut S,
    start: u64,
    end: u64,
    depth: usize,
    summary: &mut VideoMetadataSummary,
) -> Result<(), String> {
    if depth > 12 {
        return Ok(());
    }
    let mut offset = start;
    while offset < end {
        let Ok((box_size, box_type, header_len)) = read_mp4_box_header(stream, offset, end) else {
            break;
        };
        let payload_start = offset + header_len;
        let payload_len = box_size - header_len;

        if is_mp4_metadata_box(&box_type) {
            let name = format_box_name(&box_type);
            push_unique(&mut summary.metadata_boxes, name);
            let read_len = (payload_len as usize).min(65_536);
            if read_len > 0 {
                let mut sample = vec![0u8; read_len];
                if stream.seek(SeekFrom::Start(payload_start)).is_ok()
                    && stream.read_exact(&mut sample).is_ok()
                {
                    if summary.gps_raw.is_none() {
                        if let Some(gps) = extract_iso6709_gps(&sample) {
                            summary.has_gps = true;
                            summary.gps_raw = Some(gps);
                        }
                    }
                    let text_hints: &[(&[u8], &str)] = &[
                        (b"http://ns.adobe.com/xap/", "Chứa gói Adobe XMP"),
                        (b"com.apple.quicktime.make", "Chứa hãng máy Apple QuickTime"),
                        (b"com.apple.quicktime.model", "Chứa model thiết bị Apple"),
                        (b"com.apple.quicktime.software", "Chứa phiên bản hệ điều hành/phần mềm"),
                        (b"com.apple.quicktime.location", "Chứa thẻ vị trí Apple QuickTime"),
                    ];
                    for (needle, label) in text_hints {
                        if sample.windows(needle.len()).any(|w| w == *needle)
                            && !summary.details.iter().any(|(_, v)| v == label)
                        {
                            summary.details.push(("Phát hiện".to_string(), (*label).to_string()));
                        }
                    }
                }
            }
        } else if &box_type == b"mvhd" && payload_len >= 12 && summary.creation_time.is_none() {
            if stream.seek(SeekFrom::Start(payload_start)).is_ok() {
                let mut head = [0u8; 20];
                let to_read = (payload_len as usize).min(20);
                if stream.read_exact(&mut head[..to_read]).is_ok() {
                    let secs = if head[0] == 0 {
                        u32::from_be_bytes([head[4], head[5], head[6], head[7]]) as u64
                    } else if head[0] == 1 && to_read >= 12 {
                        u64::from_be_bytes([
                            head[4], head[5], head[6], head[7], head[8], head[9], head[10], head[11],
                        ])
                    } else {
                        0
                    };
                    if let Some(dt) = format_mac_epoch(secs) {
                        summary.creation_time = Some(dt);
                    }
                }
            }
        } else if &box_type == b"hdlr" && payload_len >= 12 {
            if stream.seek(SeekFrom::Start(payload_start + 8)).is_ok() {
                let mut handler = [0u8; 4];
                if stream.read_exact(&mut handler).is_ok()
                    && matches!(&handler, b"tmcd" | b"meta" | b"mebx" | b"gpmd" | b"camm")
                {
                    push_unique(&mut summary.telemetry_tracks, format_box_name(&handler));
                }
            }
        } else if is_mp4_container_box(&box_type) {
            let _ = inspect_mp4_range(stream, payload_start, offset + box_size, depth + 1, summary);
        }

        offset += box_size;
    }
    Ok(())
}

/// Bổ sung thẻ metadata chi tiết từ `ffprobe` (nếu có) cho mọi định dạng video (MP4/MOV/MKV/WebM/AVI).
fn enrich_summary_with_ffprobe(path: &Path, summary: &mut VideoMetadataSummary) {
    let Some(ffprobe_bin) = ffprobe_binary() else {
        return;
    };
    let mut cmd = Command::new(&ffprobe_bin);
    cmd.args([
        "-v",
        "quiet",
        "-protocol_whitelist",
        "file",
        "-print_format",
        "json",
        "-show_format",
        "-show_streams",
        "-i",
    ])
    .arg(path);
    let Ok(output) = run_command_with_timeout(&mut cmd, Duration::from_secs(30), "ffprobe") else {
        return;
    };
    if !output.status.success() {
        return;
    }
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(&output.stdout) else {
        return;
    };

    if let Some(tags) = val
        .get("format")
        .and_then(|f| f.get("tags"))
        .and_then(|t| t.as_object())
    {
        for (k, v) in tags {
            let Some(v_str) = v.as_str() else {
                continue;
            };
            let trimmed = v_str.trim();
            if trimmed.is_empty() {
                continue;
            }
            let lower_k = k.to_ascii_lowercase();
            if (lower_k.contains("location") || lower_k.contains("gps")) && summary.gps_raw.is_none() {
                summary.has_gps = true;
                summary.gps_raw = Some(trimmed.to_string());
            }
            if lower_k.contains("creation_time") && summary.creation_time.is_none() {
                summary.creation_time = Some(trimmed.to_string());
            }
            if !summary.details.iter().any(|(ek, _)| ek == k) && summary.details.len() < 20 {
                summary.details.push((k.clone(), trimmed.to_string()));
            }
        }
    }

    if let Some(streams) = val.get("streams").and_then(|s| s.as_array()) {
        for s in streams {
            let codec_type = s.get("codec_type").and_then(|c| c.as_str()).unwrap_or("");
            if codec_type == "data" {
                let tag_name = s
                    .get("codec_tag_string")
                    .and_then(|c| c.as_str())
                    .filter(|t| !t.is_empty())
                    .unwrap_or("data");
                push_unique(&mut summary.telemetry_tracks, tag_name.to_string());
            }
        }
    }
}

/// Kiểm tra metadata hiện có trong tệp video (chỉ đọc, bỏ qua `mdat` nên rất nhanh ngay cả với video vài GB).
pub fn inspect_video_metadata(path: &Path) -> Result<VideoMetadataSummary, String> {
    if !path.exists() || !path.is_file() {
        return Err("Không tìm thấy tệp video.".to_string());
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    if !SUPPORTED_VIDEO_EXTS.contains(&ext.as_str()) {
        return Err(format!(
            "Định dạng video '.{ext}' chưa được hỗ trợ (hỗ trợ: {}).",
            SUPPORTED_VIDEO_EXTS.join(", ")
        ));
    }

    let size_bytes = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let filename = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ffmpeg_available = is_ffmpeg_available();
    let exiftool_available = is_exiftool_available();

    let mut summary = VideoMetadataSummary {
        filename,
        path: path.to_string_lossy().into_owned(),
        format: ext.to_ascii_uppercase(),
        size_bytes,
        has_gps: false,
        gps_raw: None,
        creation_time: None,
        metadata_boxes: Vec::new(),
        telemetry_tracks: Vec::new(),
        details: Vec::new(),
        ffmpeg_available,
        exiftool_available,
    };

    if is_iso_bmff_ext(&ext) {
        if let Ok(mut file) = File::open(path) {
            let _ = inspect_mp4_range(&mut file, 0, size_bytes, 0, &mut summary);
        }
    }

    if ffmpeg_available {
        enrich_summary_with_ffprobe(path, &mut summary);
    }

    Ok(summary)
}

/// Xóa sạch metadata của video không làm giảm chất lượng (lossless) và lưu bản sao mới vào `exif_map_clean/`.
/// - Tầng 1: `ffmpeg` remux không nén lại (`-map 0:v? -map 0:a? -map 0:s? -map_metadata -1 -map_chapters -1 -fflags +bitexact -c copy`), cắt bỏ cả track timecode/GPS ẩn (`tmcd`, `gpmd`).
/// - Tầng 2 (khi chưa cài `ffmpeg`): Bộ xử lý ISO-BMFF thuần Rust cho MP4/MOV/M4V/3GP (vô hiệu hóa hộp `udta`/`meta`/`uuid`/`XMP_`/`©*` thành `free` toàn byte 0 và đặt thời gian về 0).
/// File gốc luôn giữ nguyên 100%, không bao giờ bị ghi đè.
/// Hậu kiểm bắt buộc (fail-closed) cho bản sao video sạch:
/// kiểm tra lại GPS, hộp metadata, dấu thời gian tạo và track telemetry ẩn (`gpmd`, `mebx`, `tmcd`...).
pub fn verify_video_clean(path: &Path) -> Result<(), String> {
    let summary = inspect_video_metadata(path)?;
    let mut issues = Vec::new();
    if summary.has_gps {
        issues.push("vẫn còn thẻ GPS".to_string());
    }
    if !summary.metadata_boxes.is_empty() {
        issues.push(format!(
            "vẫn còn hộp metadata ({})",
            summary.metadata_boxes.join(", ")
        ));
    }
    if summary.creation_time.is_some() {
        issues.push("vẫn còn dấu thời gian quay (creation_time)".to_string());
    }
    if !summary.telemetry_tracks.is_empty() {
        issues.push(format!(
            "vẫn còn track dữ liệu phụ/telemetry ({})",
            summary.telemetry_tracks.join(", ")
        ));
    }
    if !issues.is_empty() {
        return Err(format!(
            "Hậu kiểm bản sao video thất bại (đã hủy tệp đầu ra để tránh rò rỉ): {}.",
            issues.join("; ")
        ));
    }
    Ok(())
}

#[cfg(test)]
pub fn strip_video_metadata_copy(
    src_path: &Path,
    custom_name: Option<&str>,
) -> Result<StripResult, String> {
    strip_video_metadata_copy_with_options(src_path, custom_name, false)
}

pub fn strip_video_metadata_copy_with_options(
    src_path: &Path,
    custom_name: Option<&str>,
    reencode_bitstream: bool,
) -> Result<StripResult, String> {
    if !src_path.exists() || !src_path.is_file() {
        return Err("Không tìm thấy tệp video gốc.".to_string());
    }
    let ext = src_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    if !SUPPORTED_VIDEO_EXTS.contains(&ext.as_str()) {
        return Err(format!(
            "Định dạng video '.{ext}' chưa được hỗ trợ (hỗ trợ: {}).",
            SUPPORTED_VIDEO_EXTS.join(", ")
        ));
    }

    if reencode_bitstream {
        let ffmpeg_bin = ffmpeg_binary().ok_or_else(|| {
            "Chế độ Re-encode sạch bitstream yêu cầu cài đặt `ffmpeg` (macOS: `brew install ffmpeg`, Windows: `winget install Gyan.FFmpeg`, Linux: `sudo apt install ffmpeg`).".to_string()
        })?;
        let parent_dir = src_path
            .parent()
            .ok_or_else(|| "Không xác định được thư mục chứa video gốc.".to_string())?;
        let out_dir = parent_dir.join("exif_map_clean");
        ensure_safe_output_dir(&out_dir)?;

        let src_stem = src_path
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("video");
        let base_name = custom_name
            .and_then(|raw| sanitize_custom_stem(raw, "mp4"))
            .unwrap_or_else(|| format!("{src_stem}_clean_reencode"));
        let mut dst_path = out_dir.join(format!("{base_name}.mp4"));
        let mut n: u32 = 2;
        while dst_path.symlink_metadata().is_ok() {
            dst_path = out_dir.join(format!("{base_name}_{n}.mp4"));
            n += 1;
        }

        let mut cmd = Command::new(&ffmpeg_bin);
        cmd.args(["-n", "-v", "error", "-protocol_whitelist", "file", "-i"])
            .arg(src_path)
            .args([
                "-map",
                "0:v:0?",
                "-map",
                "0:a:0?",
                "-map_metadata",
                "-1",
                "-map_chapters",
                "-1",
                "-fflags",
                "+bitexact",
                "-flags:v",
                "+bitexact",
                "-flags:a",
                "+bitexact",
                "-c:v",
                "libx264",
                "-preset",
                "medium",
                "-crf",
                "20",
                "-pix_fmt",
                "yuv420p",
                "-x264-params",
                "write_sei=0",
                "-bsf:v",
                "filter_units=remove_types=6",
                "-c:a",
                "aac",
                "-b:a",
                "192k",
                "-movflags",
                "+faststart",
            ])
            .arg(&dst_path);

        let output = run_command_with_timeout(&mut cmd, Duration::from_secs(900), "ffmpeg re-encode")?;
        let ok_file = output.status.success()
            && fs::metadata(&dst_path).map(|m| m.len() > 0).unwrap_or(false);
        if !ok_file {
            let _ = fs::remove_file(&dst_path);
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!("Re-encode video bằng ffmpeg thất bại: {}", stderr.trim()));
        }
        if let Err(err) = strip_mp4_file_lossless(&dst_path) {
            let _ = fs::remove_file(&dst_path);
            return Err(format!("Hậu xử lý MP4 sau re-encode thất bại: {err}"));
        }
        if let Err(err) = verify_video_clean(&dst_path) {
            let _ = fs::remove_file(&dst_path);
            return Err(err);
        }
        restrict_private_file_permissions(&dst_path);
        return Ok(StripResult {
            path: dst_path,
            method: "ffmpeg_reencode".to_string(),
            warning: None,
        });
    }

    let dst_path = next_copy_path_in_dir(src_path, "exif_map_clean", "clean", custom_name)?;
    if let Some(parent) = dst_path.parent() {
        ensure_safe_output_dir(parent)?;
    }

    // Tầng 1: Ưu tiên ffmpeg lossless remux (sạch nhất, hỗ trợ cả MP4/MOV/MKV/WebM/AVI và cắt track dữ liệu ẩn)
    if let Some(ffmpeg_bin) = ffmpeg_binary() {
        let mut cmd = Command::new(&ffmpeg_bin);
        cmd.args(["-n", "-v", "error", "-protocol_whitelist", "file", "-i"])
            .arg(src_path)
            .args([
                "-map",
                "0:v?",
                "-map",
                "0:a?",
                "-map",
                "0:s?",
                "-map_metadata",
                "-1",
                "-map_chapters",
                "-1",
                "-fflags",
                "+bitexact",
                "-flags:v",
                "+bitexact",
                "-flags:a",
                "+bitexact",
                "-c",
                "copy",
            ]);
        if is_iso_bmff_ext(&ext) {
            cmd.args(["-movflags", "+faststart"]);
        }
        cmd.arg(&dst_path);

        if let Ok(output) = run_command_with_timeout(&mut cmd, Duration::from_secs(300), "ffmpeg") {
            let ok_file = output.status.success()
                && fs::metadata(&dst_path).map(|m| m.len() > 0).unwrap_or(false);
            if ok_file {
                // Khóa kép cho MP4/MOV: quét thêm 1 lượt thuần Rust (không bỏ qua lỗi) + hậu kiểm fail-closed
                if is_iso_bmff_ext(&ext) {
                    if let Err(err) = strip_mp4_file_lossless(&dst_path) {
                        let _ = fs::remove_file(&dst_path);
                        return Err(format!("Hậu xử lý MP4/MOV sau ffmpeg thất bại: {err}"));
                    }
                }
                if let Err(err) = verify_video_clean(&dst_path) {
                    let _ = fs::remove_file(&dst_path);
                    return Err(err);
                }
                restrict_private_file_permissions(&dst_path);
                return Ok(StripResult {
                    path: dst_path,
                    method: "ffmpeg_lossless".to_string(),
                    warning: None,
                });
            }
            let _ = fs::remove_file(&dst_path);
        }
    }

    // Tầng 2: Bộ xử lý ISO-BMFF thuần Rust cho MP4/MOV/M4V/3GP (fail-closed: từ chối nếu còn track telemetry ẩn)
    if is_iso_bmff_ext(&ext) {
        fs::copy(src_path, &dst_path)
            .map_err(|e| format!("Không thể sao chép tệp video gốc: {e}"))?;
        restrict_private_file_permissions(&dst_path);
        let report = match strip_mp4_file_lossless(&dst_path) {
            Ok(r) => r,
            Err(err) => {
                let _ = fs::remove_file(&dst_path);
                return Err(err);
            }
        };
        if !report.telemetry_tracks.is_empty() {
            let _ = fs::remove_file(&dst_path);
            return Err(format!(
                "Từ chối xuất bản sao (fail-closed): video chứa track dữ liệu phụ/telemetry ({}) có thể mang chuỗi tọa độ GPS hoặc timecode mà bộ xử lý thuần Rust không thể cắt bỏ. Hãy cài đặt ffmpeg (macOS: `brew install ffmpeg`, Windows: `winget install Gyan.FFmpeg`, Linux: `sudo apt install ffmpeg`) để cắt sạch toàn diện.",
                report.telemetry_tracks.join(", ")
            ));
        }
        if let Err(err) = verify_video_clean(&dst_path) {
            let _ = fs::remove_file(&dst_path);
            return Err(err);
        }
        restrict_private_file_permissions(&dst_path);
        return Ok(StripResult {
            path: dst_path,
            method: "lossless_mp4".to_string(),
            warning: None,
        });
    }

    // Định dạng MKV/WebM/AVI cần ffmpeg để remux sạch không giảm chất lượng
    Err(format!(
        "Định dạng video '.{ext}' cần công cụ ffmpeg để xóa metadata không nén lại (lossless). Trên macOS, chạy lệnh: brew install ffmpeg"
    ))
}

// =========================================================================
// Che mờ Video (Pixel Mosaic / Che đặc 100% / Gaussian Blur) theo từng khung hình
// hoặc từng X giây với hỗ trợ nội suy Keyframe qua FFmpeg (giữ nguyên video gốc).
// =========================================================================

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoCensorKeyframe {
    pub t: f64,
    /// Tọa độ chuẩn hóa [0.0..1.0] theo khung hiển thị video
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoCensorRegion {
    /// "pixel" | "solid" | "blur"
    pub style: String,
    #[serde(default = "default_censor_block_size")]
    pub block_size: u32,
    pub start_time: f64,
    pub end_time: f64,
    #[serde(default = "default_true")]
    pub interpolate: bool,
    pub keyframes: Vec<VideoCensorKeyframe>,
}

fn default_censor_block_size() -> u32 {
    22
}

/// Đọc kích thước hiển thị thực (đã tính xoay 90°/270° của video dọc iPhone/Android) bằng `ffprobe`.
pub fn probe_video_dimensions(path: &Path) -> Result<(u32, u32), String> {
    let ffprobe_bin = ffprobe_binary().ok_or_else(|| {
        "Không tìm thấy ffprobe trong PATH hệ thống. Hãy cài đặt ffmpeg để xử lý video.".to_string()
    })?;
    let mut cmd = Command::new(&ffprobe_bin);
    cmd.args([
        "-v",
        "quiet",
        "-protocol_whitelist",
        "file",
        "-print_format",
        "json",
        "-show_streams",
        "-select_streams",
        "v:0",
        "-i",
    ])
    .arg(path);
    let output = run_command_with_timeout(&mut cmd, Duration::from_secs(30), "ffprobe")?;

    if !output.status.success() {
        return Err("ffprobe không đọc được luồng hình ảnh của video.".to_string());
    }

    let val: serde_json::Value = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("Lỗi phân tích kết quả ffprobe: {e}"))?;
    let stream = val
        .get("streams")
        .and_then(|s| s.as_array())
        .and_then(|a| a.first())
        .ok_or_else(|| "Video không có luồng hình ảnh hợp lệ.".to_string())?;

    let mut width = stream
        .get("width")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    let mut height = stream
        .get("height")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    if width < 4 || height < 4 {
        return Err("Kích thước khung hình video không hợp lệ.".to_string());
    }

    // Kiểm tra góc xoay hiển thị (video dọc quay bằng điện thoại thường xoay ±90°)
    let mut rotation: i64 = stream
        .get("tags")
        .and_then(|t| t.get("rotate"))
        .and_then(|r| r.as_str())
        .and_then(|s| s.trim().parse::<i64>().ok())
        .unwrap_or(0);
    if rotation == 0 {
        if let Some(side_list) = stream.get("side_data_list").and_then(|s| s.as_array()) {
            for sd in side_list {
                if let Some(rot) = sd.get("rotation").and_then(|r| r.as_i64()) {
                    rotation = rot;
                    break;
                }
            }
        }
    }
    let abs_rot = rotation.abs() % 360;
    if abs_rot == 90 || abs_rot == 270 {
        std::mem::swap(&mut width, &mut height);
    }

    Ok((width, height))
}

fn clamp_even(v: u32, min_v: u32, max_v: u32) -> u32 {
    let clamped = v.clamp(min_v, max_v);
    if clamped % 2 == 1 && clamped > min_v {
        clamped - 1
    } else {
        clamped
    }
}

fn norm_box_to_pixels(
    kf: &VideoCensorKeyframe,
    vid_w: u32,
    vid_h: u32,
) -> (u32, u32, u32, u32) {
    let nx = kf.x.clamp(0.0, 1.0);
    let ny = kf.y.clamp(0.0, 1.0);
    let nw = kf.w.clamp(0.0, 1.0 - nx);
    let nh = kf.h.clamp(0.0, 1.0 - ny);

    let max_w = vid_w.max(4);
    let max_h = vid_h.max(4);
    let w = clamp_even((nw * vid_w as f64).round() as u32, 4, max_w);
    let h = clamp_even((nh * vid_h as f64).round() as u32, 4, max_h);
    let x = ((nx * vid_w as f64).round() as u32).min(vid_w.saturating_sub(w));
    let y = ((ny * vid_h as f64).round() as u32).min(vid_h.saturating_sub(h));
    (x, y, w, h)
}

/// Tạo chuỗi `filter_complex` cho FFmpeg hỗ trợ 3 kiểu che mờ (`pixel` mosaic chống đọc ngược,
/// `solid` che đặc 100%, `blur` Gaussian) kèm nội suy tuyến tính mượt giữa các Keyframe.
pub fn build_ffmpeg_censor_filtergraph(
    vid_w: u32,
    vid_h: u32,
    regions: &[VideoCensorRegion],
) -> Result<String, String> {
    if vid_w < 4 || vid_h < 4 {
        return Err("Kích thước video không hợp lệ.".to_string());
    }
    if regions.is_empty() {
        return Err("Chưa có vùng che mờ nào để xuất video.".to_string());
    }

    let mut steps: Vec<String> = Vec::new();
    let mut cur_label = "[0:v]".to_string();
    let mut seg_idx: usize = 0;

    for reg in regions {
        if !reg.start_time.is_finite() || !reg.end_time.is_finite() || reg.end_time <= reg.start_time {
            continue;
        }
        let mut kfs: Vec<VideoCensorKeyframe> = reg
            .keyframes
            .iter()
            .filter(|k| {
                k.t.is_finite()
                    && k.x.is_finite()
                    && k.y.is_finite()
                    && k.w.is_finite()
                    && k.h.is_finite()
                    && k.w > 0.002
                    && k.h > 0.002
            })
            .cloned()
            .collect();
        if kfs.is_empty() {
            continue;
        }
        kfs.sort_by(|a, b| a.t.partial_cmp(&b.t).unwrap_or(std::cmp::Ordering::Equal));

        let style = reg.style.trim().to_ascii_lowercase();
        let blk = reg.block_size.clamp(12, 80);

        // Chuyển danh sách keyframe thành các đoạn (t0, t1, x_expr, y_expr, w_px, h_px)
        struct SegSpec {
            t0: f64,
            t1: f64,
            x_expr: String,
            y_expr: String,
            w: u32,
            h: u32,
        }
        let mut segs: Vec<SegSpec> = Vec::new();

        if kfs.len() == 1 {
            let (x, y, w, h) = norm_box_to_pixels(&kfs[0], vid_w, vid_h);
            segs.push(SegSpec {
                t0: reg.start_time.max(0.0),
                t1: reg.end_time,
                x_expr: format!("{x}"),
                y_expr: format!("{y}"),
                w,
                h,
            });
        } else {
            // Đoạn trước keyframe đầu tiên (nếu start_time < kfs[0].t)
            if reg.start_time + 0.001 < kfs[0].t {
                let (x, y, w, h) = norm_box_to_pixels(&kfs[0], vid_w, vid_h);
                segs.push(SegSpec {
                    t0: reg.start_time.max(0.0),
                    t1: kfs[0].t.min(reg.end_time),
                    x_expr: format!("{x}"),
                    y_expr: format!("{y}"),
                    w,
                    h,
                });
            }

            // Các đoạn giữa từng cặp keyframe liên tiếp
            for pair in kfs.windows(2) {
                let a = &pair[0];
                let b = &pair[1];
                let t0 = a.t.max(reg.start_time).max(0.0);
                let t1 = b.t.min(reg.end_time);
                if t1 <= t0 + 0.0005 {
                    continue;
                }
                let (x0, y0, w0, h0) = norm_box_to_pixels(a, vid_w, vid_h);
                let (x1, y1, w1, h1) = norm_box_to_pixels(b, vid_w, vid_h);
                let w = clamp_even(w0.max(w1), 4, vid_w);
                let h = clamp_even(h0.max(h1), 4, vid_h);
                let max_x = vid_w.saturating_sub(w);
                let max_y = vid_h.saturating_sub(h);
                let cx0 = x0.min(max_x);
                let cy0 = y0.min(max_y);
                let cx1 = x1.min(max_x);
                let cy1 = y1.min(max_y);

                let (x_expr, y_expr) = if reg.interpolate && (cx0 != cx1 || cy0 != cy1) {
                    let dt = (b.t - a.t).max(0.001);
                    let dx = cx1 as i64 - cx0 as i64;
                    let dy = cy1 as i64 - cy0 as i64;
                    (
                        format!(
                            "'clip({cx0}+({dx})*(t-{:.4})/{:.4}\\,0\\,{max_x})'",
                            a.t, dt
                        ),
                        format!(
                            "'clip({cy0}+({dy})*(t-{:.4})/{:.4}\\,0\\,{max_y})'",
                            a.t, dt
                        ),
                    )
                } else {
                    (format!("{cx0}"), format!("{cy0}"))
                };

                segs.push(SegSpec {
                    t0,
                    t1,
                    x_expr,
                    y_expr,
                    w,
                    h,
                });
            }

            // Đoạn sau keyframe cuối cùng (nếu end_time > last.t)
            if let Some(last) = kfs.last() {
                if reg.end_time > last.t + 0.001 {
                    let (x, y, w, h) = norm_box_to_pixels(last, vid_w, vid_h);
                    segs.push(SegSpec {
                        t0: last.t.max(reg.start_time).max(0.0),
                        t1: reg.end_time,
                        x_expr: format!("{x}"),
                        y_expr: format!("{y}"),
                        w,
                        h,
                    });
                }
            }
        }

        for seg in segs {
            if seg.t1 <= seg.t0 + 0.0005 {
                continue;
            }
            let next_label = format!("[vc{seg_idx}]");
            let enable_expr = format!("between(t\\,{:.4}\\,{:.4})", seg.t0, seg.t1);

            if style == "solid" {
                let s_lbl = format!("[vcs{seg_idx}]");
                steps.push(format!(
                    "color=c=0x0f172a:s={}x{}{s_lbl};{cur_label}{s_lbl}overlay=x={}:y={}:enable='{enable_expr}':shortest=1{next_label}",
                    seg.w, seg.h, seg.x_expr, seg.y_expr
                ));
            } else if style == "blur" {
                let b_lbl = format!("[vcb{seg_idx}]");
                let m_lbl = format!("[vcm{seg_idx}]");
                let p_lbl = format!("[vcp{seg_idx}]");
                let sigma = ((blk as f64) * 0.65).clamp(6.0, 40.0);
                steps.push(format!(
                    "{cur_label}split=2{b_lbl}{m_lbl};{m_lbl}crop=w={}:h={}:x={}:y={},gblur=sigma={sigma:.1}{p_lbl};{b_lbl}{p_lbl}overlay=x={}:y={}:enable='{enable_expr}'{next_label}",
                    seg.w, seg.h, seg.x_expr, seg.y_expr, seg.x_expr, seg.y_expr
                ));
            } else {
                // Mặc định "pixel": thu nhỏ bằng flags=area (trộn màu chống phục hồi chữ) rồi phóng bằng flags=neighbor
                let b_lbl = format!("[vcb{seg_idx}]");
                let m_lbl = format!("[vcm{seg_idx}]");
                let p_lbl = format!("[vcp{seg_idx}]");
                steps.push(format!(
                    "{cur_label}split=2{b_lbl}{m_lbl};{m_lbl}crop=w={}:h={}:x={}:y={},scale=max(2\\,iw/{blk}):max(2\\,ih/{blk}):flags=area,scale={}:{}:flags=neighbor{p_lbl};{b_lbl}{p_lbl}overlay=x={}:y={}:enable='{enable_expr}'{next_label}",
                    seg.w, seg.h, seg.x_expr, seg.y_expr, seg.w, seg.h, seg.x_expr, seg.y_expr
                ));
            }

            cur_label = next_label;
            seg_idx += 1;
        }
    }

    if seg_idx == 0 {
        return Err("Không có vùng che mờ hợp lệ nào (kiểm tra lại khoảng thời gian và kích thước vùng).".to_string());
    }

    // Đổi nhãn cuối thành [vout] chuẩn
    let last_tag = format!("[vc{}]", seg_idx - 1);
    let mut graph = steps.join(";");
    if let Some(pos) = graph.rfind(&last_tag) {
        graph.replace_range(pos..pos + last_tag.len(), "[vout]");
    }
    Ok(graph)
}

/// Xuất bản sao video đã che mờ (H.264 MP4, giữ nguyên âm thanh gốc `-c:a copy`) vào thư mục `exif_map_edited/`.
/// File video gốc luôn giữ nguyên 100%, không bao giờ bị ghi đè.
pub fn censor_video_copy(
    src_path: &Path,
    regions: &[VideoCensorRegion],
    strip_metadata: bool,
    custom_name: Option<&str>,
) -> Result<StripResult, String> {
    if !src_path.exists() || !src_path.is_file() {
        return Err("Không tìm thấy tệp video gốc.".to_string());
    }
    if !is_supported_video(src_path) {
        return Err("Định dạng video chưa được hỗ trợ.".to_string());
    }
    if !is_ffmpeg_available() {
        return Err(
            "Chức năng xuất MP4 gốc trên Server cần cài ffmpeg (trên macOS chạy: brew install ffmpeg). Bạn vẫn có thể dùng nút 'Xuất trực tiếp trên trình duyệt' không cần ffmpeg."
                .to_string(),
        );
    }

    let (vid_w, vid_h) = probe_video_dimensions(src_path)?;
    let filter_complex = build_ffmpeg_censor_filtergraph(vid_w, vid_h, regions)?;

    // Luôn xuất đuôi .mp4 chuẩn để tương thích mọi thiết bị (iOS/macOS/Windows/Zalo/Messenger)
    let base_stem = src_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("video");
    let custom_stem = custom_name
        .and_then(|raw| sanitize_custom_stem(raw, "mp4"));
    let parent_dir = src_path.parent().unwrap_or_else(|| Path::new("."));
    let out_dir = parent_dir.join("exif_map_edited");
    ensure_safe_output_dir(&out_dir)?;

    let desired_stem = custom_stem.unwrap_or_else(|| format!("{base_stem}_mosaic"));
    let mut dst_path = out_dir.join(format!("{desired_stem}.mp4"));
    let mut n: u32 = 2;
    while dst_path.symlink_metadata().is_ok() {
        dst_path = out_dir.join(format!("{desired_stem}_{n}.mp4"));
        n += 1;
    }

    let ffmpeg_bin = ffmpeg_binary().ok_or_else(|| {
        "Không tìm thấy ffmpeg trong PATH hệ thống. Hãy cài đặt ffmpeg để xuất video che mờ.".to_string()
    })?;
    let mut cmd = Command::new(&ffmpeg_bin);
    cmd.args(["-n", "-v", "error", "-protocol_whitelist", "file", "-i"])
        .arg(src_path)
        .args(["-filter_complex", &filter_complex, "-map", "[vout]", "-map", "0:a?"]);

    if strip_metadata {
        cmd.args([
            "-map_metadata",
            "-1",
            "-map_chapters",
            "-1",
            "-fflags",
            "+bitexact",
            "-flags:v",
            "+bitexact",
            "-flags:a",
            "+bitexact",
        ]);
    } else {
        cmd.args(["-map_metadata", "0"]);
    }

    cmd.args([
        "-c:v",
        "libx264",
        "-crf",
        "18",
        "-preset",
        "fast",
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "copy",
        "-movflags",
        "+faststart",
    ])
    .arg(&dst_path);

    let output = run_command_with_timeout(&mut cmd, Duration::from_secs(900), "ffmpeg censor")?;

    if !output.status.success() || !fs::metadata(&dst_path).map(|m| m.len() > 0).unwrap_or(false) {
        let _ = fs::remove_file(&dst_path);
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "FFmpeg gặp lỗi khi xuất video che mờ: {}",
            stderr.trim()
        ));
    }

    if strip_metadata {
        if let Err(err) = strip_mp4_file_lossless(&dst_path) {
            let _ = fs::remove_file(&dst_path);
            return Err(format!("Hậu xử lý metadata sau khi che mờ video thất bại: {err}"));
        }
        if let Err(err) = verify_video_clean(&dst_path) {
            let _ = fs::remove_file(&dst_path);
            return Err(err);
        }
    }

    restrict_private_file_permissions(&dst_path);
    Ok(StripResult {
        path: dst_path,
        method: if strip_metadata {
            "ffmpeg_censor_clean".to_string()
        } else {
            "ffmpeg_censor".to_string()
        },
        warning: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_jpeg_seg(marker: u8, payload: &[u8]) -> Vec<u8> {
        let seg_len = (payload.len() + 2) as u16;
        let mut out = Vec::with_capacity(4 + payload.len());
        out.push(0xFF);
        out.push(marker);
        out.extend_from_slice(&seg_len.to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    fn make_png_chunk(chunk_type: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + data.len());
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(chunk_type);
        out.extend_from_slice(data);
        let crc = png_crc32(&out[4..]);
        out.extend_from_slice(&crc.to_be_bytes());
        out
    }

    #[test]
    fn test_decimal_to_dms_ur64_hanoi() {
        let dms = decimal_to_dms_ur64(21.02889);
        assert_eq!(dms[0].nominator, 21);
        assert_eq!(dms[1].nominator, 1);
        let sec = dms[2].nominator as f64 / dms[2].denominator as f64;
        assert!((sec - 44.0).abs() < 0.05);
    }

    #[test]
    fn test_normalize_exif_datetime() {
        assert_eq!(
            normalize_exif_datetime("2026-10-22T14:46"),
            Some("2026:10:22 14:46:00".to_string())
        );
        assert_eq!(
            normalize_exif_datetime("2026-10-22 14:46:46"),
            Some("2026:10:22 14:46:46".to_string())
        );
    }

    #[test]
    fn test_strip_jpeg_whitelist_and_trailing_data() {
        let mut jpeg = Vec::new();
        jpeg.extend_from_slice(&[0xFF, 0xD8]);
        jpeg.extend_from_slice(&make_jpeg_seg(0xE0, b"JFIF\0\x01\x01\x00\x00\x01\x00\x01\x00\x00"));
        jpeg.extend_from_slice(&make_jpeg_seg(0xE1, b"Exif\0\0GPS_SECRET"));
        jpeg.extend_from_slice(&make_jpeg_seg(0xE2, b"MPF\0TRAILER_THUMB"));
        jpeg.extend_from_slice(&make_jpeg_seg(0xE2, b"ICC_PROFILE\0\x01\x01COLOR"));
        jpeg.extend_from_slice(&make_jpeg_seg(0xE3, b"META_APP3"));
        jpeg.extend_from_slice(&make_jpeg_seg(0xED, b"Photoshop 3.0"));
        jpeg.extend_from_slice(&make_jpeg_seg(0xEE, b"Adobe\0d\0\0\0\0\x01"));
        jpeg.extend_from_slice(&make_jpeg_seg(0xFE, b"secret comment"));
        jpeg.extend_from_slice(&make_jpeg_seg(0xDB, &[0, 1, 2, 3]));
        jpeg.extend_from_slice(&make_jpeg_seg(0xC0, &[8, 0, 1, 0, 1, 1]));
        jpeg.extend_from_slice(&make_jpeg_seg(0xDA, &[1, 1, 0, 0, 63, 0]));
        jpeg.extend_from_slice(&[0x12, 0xFF, 0x00, 0x34, 0xFF, 0xD0, 0x56]);
        jpeg.extend_from_slice(&[0xFF, 0xD9]);
        jpeg.extend_from_slice(b"SAMSUNG_EMBEDDED_MOTION_PHOTO_DATA");

        let cleaned_keep_icc = strip_jpeg_metadata(&jpeg).unwrap();
        assert!(cleaned_keep_icc.windows(4).any(|w| w == b"JFIF"));
        assert!(cleaned_keep_icc.windows(5).any(|w| w == b"Adobe"));
        assert!(cleaned_keep_icc.windows(11).any(|w| w == b"ICC_PROFILE"));
        assert!(!cleaned_keep_icc.windows(4).any(|w| w == b"Exif"));
        assert!(!cleaned_keep_icc.windows(3).any(|w| w == b"MPF"));
        assert!(!cleaned_keep_icc.windows(9).any(|w| w == b"META_APP3"));
        assert!(!cleaned_keep_icc.windows(9).any(|w| w == b"Photoshop"));
        assert!(!cleaned_keep_icc.windows(6).any(|w| w == b"secret"));
        assert!(!cleaned_keep_icc.windows(7).any(|w| w == b"SAMSUNG"));
        assert_eq!(&cleaned_keep_icc[cleaned_keep_icc.len() - 2..], &[0xFF, 0xD9]);

        let cleaned_no_icc = strip_jpeg_metadata_with_options(&jpeg, false).unwrap();
        assert!(!cleaned_no_icc.windows(11).any(|w| w == b"ICC_PROFILE"));
        assert!(cleaned_no_icc.windows(4).any(|w| w == b"JFIF"));
    }

    #[test]
    fn test_strip_jpeg_progressive_multiple_sos() {
        let mut jpeg = Vec::new();
        jpeg.extend_from_slice(&[0xFF, 0xD8]);
        jpeg.extend_from_slice(&make_jpeg_seg(0xE1, b"Exif\0\0DROPME"));
        jpeg.extend_from_slice(&make_jpeg_seg(0xC2, &[8, 0, 2, 0, 2, 1]));
        jpeg.extend_from_slice(&make_jpeg_seg(0xDA, &[1, 1, 0, 0, 0, 0]));
        jpeg.extend_from_slice(&[0xAA, 0xFF, 0x00, 0xBB]);
        jpeg.extend_from_slice(&make_jpeg_seg(0xC4, &[0x10, 0x01]));
        jpeg.extend_from_slice(&make_jpeg_seg(0xDA, &[1, 1, 0, 1, 63, 0]));
        jpeg.extend_from_slice(&[0xCC, 0xFF, 0xD1, 0xDD]);
        jpeg.extend_from_slice(&[0xFF, 0xD9]);

        let cleaned = strip_jpeg_metadata(&jpeg).unwrap();
        assert!(!cleaned.windows(6).any(|w| w == b"DROPME"));
        assert!(cleaned.windows(4).any(|w| w == [0xAA, 0xFF, 0x00, 0xBB]));
        assert!(cleaned.windows(4).any(|w| w == [0xCC, 0xFF, 0xD1, 0xDD]));
        assert_eq!(&cleaned[cleaned.len() - 2..], &[0xFF, 0xD9]);
    }

    #[test]
    fn test_strip_jpeg_corrupt_returns_err() {
        assert!(strip_jpeg_metadata(b"NOT_A_JPEG").is_err());
        let mut truncated = vec![0xFF, 0xD8];
        truncated.extend_from_slice(&make_jpeg_seg(0xDA, &[1, 1, 0, 0, 63, 0]));
        truncated.extend_from_slice(&[0x11, 0x22, 0x33]);
        assert!(strip_jpeg_metadata(&truncated).is_err());
        let bad_len = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x99, 0x01, 0x02];
        assert!(strip_jpeg_metadata(&bad_len).is_err());
    }

    #[test]
    fn test_strip_png_whitelist_apng_and_trailing_data() {
        const PNG_SIG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        let mut png = Vec::new();
        png.extend_from_slice(&PNG_SIG);
        png.extend_from_slice(&make_png_chunk(b"IHDR", &[0; 13]));
        png.extend_from_slice(&make_png_chunk(b"sRGB", &[0]));
        png.extend_from_slice(&make_png_chunk(b"iCCP", b"sRGB\0\0DATA"));
        png.extend_from_slice(&make_png_chunk(b"acTL", &[0, 0, 0, 2, 0, 0, 0, 0]));
        png.extend_from_slice(&make_png_chunk(b"fcTL", &[0; 26]));
        png.extend_from_slice(&make_png_chunk(b"eXIf", b"II*\0"));
        png.extend_from_slice(&make_png_chunk(b"tEXt", b"Author\0Secret"));
        png.extend_from_slice(&make_png_chunk(b"caBX", b"C2PA_CREDENTIAL"));
        png.extend_from_slice(&make_png_chunk(b"tIME", &[7, 234, 1, 1, 0, 0, 0]));
        png.extend_from_slice(&make_png_chunk(b"IDAT", &[1, 2, 3, 4]));
        png.extend_from_slice(&make_png_chunk(b"fdAT", &[0, 0, 0, 1, 9, 9]));
        png.extend_from_slice(&make_png_chunk(b"IEND", &[]));
        png.extend_from_slice(b"TRAILING_SECRET_AFTER_IEND");

        let cleaned = strip_png_metadata(&png).unwrap();
        assert!(cleaned.windows(4).any(|w| w == b"IHDR"));
        assert!(cleaned.windows(4).any(|w| w == b"sRGB"));
        assert!(cleaned.windows(4).any(|w| w == b"iCCP"));
        assert!(cleaned.windows(4).any(|w| w == b"acTL"));
        assert!(cleaned.windows(4).any(|w| w == b"fcTL"));
        assert!(cleaned.windows(4).any(|w| w == b"fdAT"));
        assert!(cleaned.windows(4).any(|w| w == b"IDAT"));
        assert!(cleaned.windows(4).any(|w| w == b"IEND"));
        assert!(!cleaned.windows(4).any(|w| w == b"eXIf"));
        assert!(!cleaned.windows(4).any(|w| w == b"tEXt"));
        assert!(!cleaned.windows(4).any(|w| w == b"caBX"));
        assert!(!cleaned.windows(4).any(|w| w == b"tIME"));
        assert!(!cleaned.windows(8).any(|w| w == b"TRAILING"));

        let cleaned_no_icc = strip_png_metadata_with_options(&png, false).unwrap();
        assert!(!cleaned_no_icc.windows(4).any(|w| w == b"iCCP"));
    }

    #[test]
    fn test_strip_png_bad_crc_returns_err() {
        const PNG_SIG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        let mut png = Vec::new();
        png.extend_from_slice(&PNG_SIG);
        let mut ihdr = make_png_chunk(b"IHDR", &[0; 13]);
        let last = ihdr.len() - 1;
        ihdr[last] ^= 0xFF;
        png.extend_from_slice(&ihdr);
        png.extend_from_slice(&make_png_chunk(b"IEND", &[]));

        let err = strip_png_metadata(&png).unwrap_err();
        assert!(err.contains("CRC"), "Mong đợi lỗi CRC, nhận được: {err}");
    }

    #[test]
    fn test_strip_webp_metadata_removes_exif_and_xmp_and_clears_vp8x_flags() {
        let mut webp = Vec::new();
        webp.extend_from_slice(b"RIFF");
        webp.extend_from_slice(&0u32.to_le_bytes());
        webp.extend_from_slice(b"WEBP");
        webp.extend_from_slice(b"VP8X");
        webp.extend_from_slice(&10u32.to_le_bytes());
        webp.extend_from_slice(&[0x1C, 0, 0, 0, 1, 0, 0, 1, 0, 0]);
        webp.extend_from_slice(b"VP8L");
        webp.extend_from_slice(&4u32.to_le_bytes());
        webp.extend_from_slice(&[1, 2, 3, 4]);
        webp.extend_from_slice(b"EXIF");
        webp.extend_from_slice(&3u32.to_le_bytes());
        webp.extend_from_slice(&[b'E', b'x', b'i', 0]);
        webp.extend_from_slice(b"XMP ");
        webp.extend_from_slice(&4u32.to_le_bytes());
        webp.extend_from_slice(b"<x/>");
        let total = (webp.len() - 8) as u32;
        webp[4..8].copy_from_slice(&total.to_le_bytes());

        let cleaned = strip_webp_metadata(&webp).unwrap();
        assert_eq!(&cleaned[0..4], b"RIFF");
        assert_eq!(&cleaned[8..12], b"WEBP");
        assert!(!cleaned.windows(4).any(|win| win == b"EXIF" || win == b"XMP "));
        assert_eq!(cleaned[20], 0x10);
        let new_riff_size =
            u32::from_le_bytes([cleaned[4], cleaned[5], cleaned[6], cleaned[7]]) as usize;
        assert_eq!(new_riff_size, cleaned.len() - 8);
    }

    fn make_mp4_box(box_type: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let size = (8 + payload.len()) as u32;
        let mut out = Vec::with_capacity(size as usize);
        out.extend_from_slice(&size.to_be_bytes());
        out.extend_from_slice(box_type);
        out.extend_from_slice(payload);
        out
    }

    fn build_synthetic_mp4() -> Vec<u8> {
        // ftyp
        let ftyp = make_mp4_box(b"ftyp", b"isom\x00\x00\x02\x00isommp41");

        // mvhd v0 với creation_time = 2026-10-22 (Mac epoch ~ 3_875_500_800) & modification_time khác 0
        let mut mvhd_payload = vec![0u8; 100];
        mvhd_payload[0] = 0; // version 0
        let mac_ts: u32 = 3_875_500_800;
        mvhd_payload[4..8].copy_from_slice(&mac_ts.to_be_bytes());
        mvhd_payload[8..12].copy_from_slice(&mac_ts.to_be_bytes());
        let mvhd = make_mp4_box(b"mvhd", &mvhd_payload);

        // tkhd v1 (64-bit timestamps)
        let mut tkhd_payload = vec![0u8; 96];
        tkhd_payload[0] = 1; // version 1
        let mac_ts64: u64 = 3_875_500_800;
        tkhd_payload[4..12].copy_from_slice(&mac_ts64.to_be_bytes());
        tkhd_payload[12..20].copy_from_slice(&mac_ts64.to_be_bytes());
        let tkhd = make_mp4_box(b"tkhd", &tkhd_payload);

        // hdlr giả dạng track timecode tmcd
        let mut hdlr_payload = vec![0u8; 24];
        hdlr_payload[8..12].copy_from_slice(b"tmcd");
        let hdlr = make_mp4_box(b"hdlr", &hdlr_payload);
        let mdia = make_mp4_box(b"mdia", &hdlr);

        let mut trak_payload = Vec::new();
        trak_payload.extend_from_slice(&tkhd);
        trak_payload.extend_from_slice(&mdia);
        let trak = make_mp4_box(b"trak", &trak_payload);

        // udta chứa GPS ISO6709 + Apple QuickTime tags
        let gps_box = make_mp4_box(&[0xA9, b'x', b'y', b'z'], b"\x00\x12\x15\xC7+21.0285+105.8542/");
        let udta = make_mp4_box(b"udta", &gps_box);

        // meta chứa thông tin thiết bị
        let meta = make_mp4_box(b"meta", b"\x00\x00\x00\x00com.apple.quicktime.model=iPhone16Pro");

        // uuid chứa Adobe XMP
        let uuid = make_mp4_box(b"uuid", b"http://ns.adobe.com/xap/1.0/SECRET_CREATOR");

        let mut moov_payload = Vec::new();
        moov_payload.extend_from_slice(&mvhd);
        moov_payload.extend_from_slice(&trak);
        moov_payload.extend_from_slice(&udta);
        moov_payload.extend_from_slice(&meta);
        let moov = make_mp4_box(b"moov", &moov_payload);

        let mdat = make_mp4_box(b"mdat", b"VIDEO_FRAME_PAYLOAD_KEEP_100_PERCENT");

        let mut mp4 = Vec::new();
        mp4.extend_from_slice(&ftyp);
        mp4.extend_from_slice(&moov);
        mp4.extend_from_slice(&uuid);
        mp4.extend_from_slice(&mdat);
        mp4
    }

    #[test]
    fn test_format_mac_epoch_and_iso6709_gps() {
        assert_eq!(format_mac_epoch(0), None);
        assert_eq!(
            format_mac_epoch(2_082_844_800),
            Some("1970-01-01 00:00:00 UTC".to_string())
        );
        assert_eq!(
            extract_iso6709_gps(b"prefix +21.0285+105.8542+015.0/ suffix"),
            Some("+21.0285+105.8542+015.0/".to_string())
        );
    }

    #[test]
    fn test_strip_mp4_metadata_lossless_preserves_length_and_mdat_offset() {
        let mp4 = build_synthetic_mp4();
        let mdat_pos_before = mp4
            .windows(4)
            .position(|w| w == b"mdat")
            .expect("Phải có hộp mdat");

        let (cleaned, report) = strip_mp4_metadata_lossless(&mp4).unwrap();

        // Độ dài và vị trí hộp mdat phải giữ nguyên tuyệt đối để stco/co64 không sai lệch
        assert_eq!(cleaned.len(), mp4.len());
        let mdat_pos_after = cleaned
            .windows(4)
            .position(|w| w == b"mdat")
            .expect("Phải còn hộp mdat");
        assert_eq!(mdat_pos_before, mdat_pos_after);
        assert!(cleaned
            .windows(36)
            .any(|w| w == b"VIDEO_FRAME_PAYLOAD_KEEP_100_PERCENT"));

        // Mọi dữ liệu nhạy cảm phải bị xóa sạch
        assert!(!cleaned.windows(8).any(|w| w == b"+21.0285"));
        assert!(!cleaned.windows(9).any(|w| w == b"iPhone16P"));
        assert!(!cleaned.windows(14).any(|w| w == b"SECRET_CREATOR"));
        assert!(!cleaned.windows(4).any(|w| w == b"udta" || w == b"meta" || w == b"uuid"));

        // Báo cáo phải đếm đúng số hộp đã xóa, số timestamp đã đặt về 0 và phát hiện track tmcd
        assert_eq!(report.boxes_cleared, 3);
        assert_eq!(report.timestamps_zeroed, 2);
        assert_eq!(report.telemetry_tracks, vec!["tmcd".to_string()]);

        // Kiểm tra lại mvhd timestamp đã về 0
        let mvhd_pos = cleaned.windows(4).position(|w| w == b"mvhd").unwrap();
        assert_eq!(&cleaned[mvhd_pos + 8..mvhd_pos + 16], &[0u8; 8]);
    }

    #[test]
    fn test_strip_mp4_corrupt_returns_err() {
        assert!(strip_mp4_metadata_lossless(b"NOT_MP4").is_err());
        assert!(strip_mp4_metadata_lossless(b"\x00\x00\x00\x99ftypisom").is_err());
        // Hộp hợp lệ về kích thước nhưng không có ftyp/moov
        let junk = make_mp4_box(b"free", b"hello");
        assert!(strip_mp4_metadata_lossless(&junk).is_err());
    }


    #[test]
    fn test_build_ffmpeg_censor_filtergraph_static_and_keyframes() {
        let regions = vec![
            VideoCensorRegion {
                style: "pixel".to_string(),
                block_size: 24,
                start_time: 0.5,
                end_time: 2.0,
                interpolate: true,
                keyframes: vec![
                    VideoCensorKeyframe { t: 0.5, x: 0.1, y: 0.2, w: 0.25, h: 0.15 },
                    VideoCensorKeyframe { t: 2.0, x: 0.5, y: 0.4, w: 0.25, h: 0.15 },
                ],
            },
            VideoCensorRegion {
                style: "solid".to_string(),
                block_size: 20,
                start_time: 1.0,
                end_time: 3.0,
                interpolate: false,
                keyframes: vec![
                    VideoCensorKeyframe { t: 1.0, x: 0.0, y: 0.0, w: 0.2, h: 0.1 },
                ],
            },
            VideoCensorRegion {
                style: "blur".to_string(),
                block_size: 30,
                start_time: 0.0,
                end_time: 1.5,
                interpolate: true,
                keyframes: vec![
                    VideoCensorKeyframe { t: 0.0, x: 0.6, y: 0.6, w: 0.2, h: 0.2 },
                ],
            },
        ];

        let graph = build_ffmpeg_censor_filtergraph(1280, 720, &regions).unwrap();
        assert!(graph.contains("flags=area"));
        assert!(graph.contains("flags=neighbor"));
        assert!(graph.contains("clip("));
        assert!(graph.contains("color=c=0x0f172a"));
        assert!(graph.contains("gblur=sigma="));
        assert!(graph.ends_with("[vout]"));
    }

    #[test]
    fn test_build_ffmpeg_censor_filtergraph_empty_returns_err() {
        assert!(build_ffmpeg_censor_filtergraph(1280, 720, &[]).is_err());
        let bad = vec![VideoCensorRegion {
            style: "pixel".to_string(),
            block_size: 20,
            start_time: 2.0,
            end_time: 1.0,
            interpolate: true,
            keyframes: vec![VideoCensorKeyframe { t: 1.0, x: 0.1, y: 0.1, w: 0.2, h: 0.2 }],
        }];
        assert!(build_ffmpeg_censor_filtergraph(1280, 720, &bad).is_err());
    }

    fn make_isobmff_box(box_type: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let size = (8 + payload.len()) as u32;
        let mut out = Vec::with_capacity(size as usize);
        out.extend_from_slice(&size.to_be_bytes());
        out.extend_from_slice(box_type);
        out.extend_from_slice(payload);
        out
    }

    fn make_minimal_tiff(with_gps_and_make: bool) -> Vec<u8> {
        let mut out = Vec::new();
        // Little-endian TIFF header: "II", magic 42, IFD0 offset = 8
        out.extend_from_slice(b"II");
        out.extend_from_slice(&42u16.to_le_bytes());
        out.extend_from_slice(&8u32.to_le_bytes());

        let count: u16 = if with_gps_and_make { 4 } else { 2 };
        out.extend_from_slice(&count.to_le_bytes());

        // Tag 0x0100 ImageWidth = 1 (LONG)
        out.extend_from_slice(&0x0100u16.to_le_bytes());
        out.extend_from_slice(&4u16.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());

        // Tag 0x0101 ImageLength = 1 (LONG)
        out.extend_from_slice(&0x0101u16.to_le_bytes());
        out.extend_from_slice(&4u16.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());

        if with_gps_and_make {
            // Tag 0x010F Make = "ABC\0" (ASCII, 4 bytes inline)
            out.extend_from_slice(&0x010Fu16.to_le_bytes());
            out.extend_from_slice(&2u16.to_le_bytes());
            out.extend_from_slice(&4u32.to_le_bytes());
            out.extend_from_slice(b"ABC\0");

            // Tag 0x8825 GPSIFDPointer -> offset = 8 + 2 + 4*12 + 4 = 62
            let gps_offset: u32 = 8 + 2 + 4 * 12 + 4;
            out.extend_from_slice(&0x8825u16.to_le_bytes());
            out.extend_from_slice(&4u16.to_le_bytes());
            out.extend_from_slice(&1u32.to_le_bytes());
            out.extend_from_slice(&gps_offset.to_le_bytes());
        }

        // Next IFD = 0
        out.extend_from_slice(&0u32.to_le_bytes());

        if with_gps_and_make {
            // GPS IFD: 1 entry (GPSLatitudeRef = "N\0")
            out.extend_from_slice(&1u16.to_le_bytes());
            out.extend_from_slice(&0x0001u16.to_le_bytes());
            out.extend_from_slice(&2u16.to_le_bytes());
            out.extend_from_slice(&2u32.to_le_bytes());
            out.extend_from_slice(b"N\0\0\0");
            out.extend_from_slice(&0u32.to_le_bytes());
        }

        out
    }

    fn make_minimal_avif(item_type: &[u8; 4], extra_payload: &[u8]) -> Vec<u8> {
        let mut ftyp_payload = Vec::new();
        ftyp_payload.extend_from_slice(b"avif"); // major brand (không có mif1!)
        ftyp_payload.extend_from_slice(&0u32.to_be_bytes());
        ftyp_payload.extend_from_slice(b"avif");
        let ftyp = make_isobmff_box(b"ftyp", &ftyp_payload);

        // infe v2: version(1)=2, flags(3)=0, item_id(2)=1, item_protection(2)=0, item_type(4), item_name/mime
        let mut infe_payload = vec![2, 0, 0, 0, 0, 1, 0, 0];
        infe_payload.extend_from_slice(item_type);
        infe_payload.extend_from_slice(extra_payload);
        let infe = make_isobmff_box(b"infe", &infe_payload);

        // iinf v0: version(1)=0, flags(3)=0, entry_count(2)=1, infe
        let mut iinf_payload = vec![0, 0, 0, 0, 0, 1];
        iinf_payload.extend_from_slice(&infe);
        let iinf = make_isobmff_box(b"iinf", &iinf_payload);

        // meta FullBox: version(1)=0, flags(3)=0, iinf
        let mut meta_payload = vec![0, 0, 0, 0];
        meta_payload.extend_from_slice(&iinf);
        let meta = make_isobmff_box(b"meta", &meta_payload);

        let mdat = make_isobmff_box(b"mdat", &[0x11, 0x22, 0x33, 0x44]);

        let mut out = Vec::new();
        out.extend_from_slice(&ftyp);
        out.extend_from_slice(&meta);
        out.extend_from_slice(&mdat);
        out
    }

    #[test]
    fn test_verify_no_exif_fail_closed_on_corrupt_files() {
        let dir = std::env::temp_dir().join(format!("exif_map_fail_closed_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);

        for ext in ["jpg", "png", "tiff", "heic", "avif"] {
            let corrupt = dir.join(format!("corrupt.{ext}"));
            fs::write(&corrupt, b"NOT_A_VALID_IMAGE_CONTAINER_12345").unwrap();
            assert!(
                verify_no_exif(&corrupt).is_err(),
                "verify_no_exif phải fail-closed khi file .{ext} hỏng hoặc không parse được"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_verify_no_exif_tiff_with_gps_fails_and_structural_tiff_passes() {
        let dir = std::env::temp_dir().join(format!("exif_map_tiff_verify_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);

        let dirty_tiff = dir.join("gps.tiff");
        fs::write(&dirty_tiff, make_minimal_tiff(true)).unwrap();
        let err = verify_no_exif(&dirty_tiff).expect_err("TIFF còn Make/GPS phải bị chặn");
        assert!(err.contains("TIFF/EXIF"), "Lỗi phải chỉ rõ thẻ TIFF/EXIF: {err}");

        let clean_tiff = dir.join("clean.tiff");
        fs::write(&clean_tiff, make_minimal_tiff(false)).unwrap();
        assert!(
            verify_no_exif(&clean_tiff).is_ok(),
            "TIFF chỉ chứa thẻ cấu trúc (ImageWidth/ImageLength) phải qua kiểm tra"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_verify_no_exif_avif_without_mif1_catches_exif_and_xmp_items() {
        let dir = std::env::temp_dir().join(format!("exif_map_avif_verify_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);

        let avif_with_exif = dir.join("with_exif.avif");
        fs::write(&avif_with_exif, make_minimal_avif(b"Exif", b"Exif\0")).unwrap();
        let err = verify_no_exif(&avif_with_exif)
            .expect_err("AVIF không có brand mif1 nhưng còn item Exif phải bị chặn");
        assert!(err.contains("EXIF"), "Lỗi phải chỉ rõ item EXIF: {err}");

        let avif_with_xmp = dir.join("with_xmp.avif");
        fs::write(
            &avif_with_xmp,
            make_minimal_avif(b"mime", b"xmp\0application/rdf+xml\0"),
        )
        .unwrap();
        let err_xmp = verify_no_exif(&avif_with_xmp)
            .expect_err("AVIF còn item mime application/rdf+xml phải bị chặn");
        assert!(err_xmp.contains("XMP"), "Lỗi phải chỉ rõ item XMP: {err_xmp}");

        let clean_avif = dir.join("clean.avif");
        fs::write(&clean_avif, make_minimal_avif(b"av01", b"Image\0")).unwrap();
        assert!(
            verify_no_exif(&clean_avif).is_ok(),
            "AVIF sạch (chỉ có item av01, không có Exif/XMP/uuid) phải qua kiểm tra"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_streaming_signature_scan_catches_64kb_boundary_crossing() {
        let dir = std::env::temp_dir().join(format!("exif_map_stream_scan_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);

        // Tạo ảnh TIFF hợp lệ về cấu trúc, nối padding để chữ ký `<x:xmpmeta` nằm vắt ngang mốc 65536 byte
        let mut data = make_minimal_tiff(false);
        let boundary_pos = 64 * 1024 - 4;
        data.resize(boundary_pos, 0x20);
        data.extend_from_slice(b"<x:xmpmeta>gps-leak</x:xmpmeta>");
        data.extend_from_slice(&vec![0x20; 1024]);

        let tiff_path = dir.join("boundary.tiff");
        fs::write(&tiff_path, &data).unwrap();
        let err = verify_no_exif(&tiff_path)
            .expect_err("Bộ quét streaming 64KB phải bắt được chữ ký XMP nằm vắt ngang ranh giới chunk");
        assert!(err.contains("<x:xmpmeta"), "Lỗi phải chỉ rõ chữ ký XMP: {err}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_resolve_executable_ignores_relative_path_entries() {
        let dir = std::env::temp_dir().join(format!("exif_map_path_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let fake_bin = dir.join("exif_map_dummy_tool");
        fs::write(&fake_bin, b"#!/bin/sh
exit 0
").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&fake_bin).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&fake_bin, perms).unwrap();
        }

        // PATH chỉ gồm thư mục tương đối -> phải bị từ chối hoàn toàn
        let rel_only = std::env::join_paths([Path::new("."), Path::new("relative/bin")]).unwrap();
        assert!(resolve_executable_in_path_from("exif_map_dummy_tool", &rel_only).is_none());

        // PATH có `.` đứng trước thư mục tuyệt đối -> phải bỏ qua `.` và lấy đúng đường dẫn tuyệt đối
        let mixed = std::env::join_paths([Path::new("."), dir.as_path()]).unwrap();
        let resolved = resolve_executable_in_path_from("exif_map_dummy_tool", &mixed)
            .expect("Phải tìm được binary trong thư mục tuyệt đối");
        assert!(resolved.is_absolute());
        assert_eq!(resolved, fake_bin);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_exiftool_version_min_12_24_rejects_cve_2021_22204() {
        assert!(!is_exiftool_version_safe("12.23"));
        assert!(!is_exiftool_version_safe("11.88"));
        assert!(!is_exiftool_version_safe("invalid"));
        assert!(is_exiftool_version_safe("12.24"));
        assert!(is_exiftool_version_safe("12.76\n"));
        assert!(is_exiftool_version_safe("13.00"));
    }

    #[test]
    fn test_verify_video_clean_rejects_telemetry_track_fail_closed() {
        let dir = std::env::temp_dir().join(format!("exif_map_vid_verify_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let mp4_path = dir.join("has_tmcd.mp4");
        // build_synthetic_mp4() chứa track tmcd -> sau strip_mp4_metadata_lossless vẫn còn tmcd -> verify_video_clean phải fail-closed
        let (cleaned, _report) = strip_mp4_metadata_lossless(&build_synthetic_mp4()).unwrap();
        fs::write(&mp4_path, &cleaned).unwrap();

        let err = verify_video_clean(&mp4_path)
            .expect_err("verify_video_clean phải từ chối khi còn track telemetry/tmcd");
        assert!(err.contains("tmcd"), "Thông báo lỗi phải chỉ rõ track tmcd: {err}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn test_ensure_safe_output_dir_rejects_symlink() {
        use std::os::unix::fs::symlink;
        let dir = std::env::temp_dir().join(format!("exif_map_symlink_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let real_target = dir.join("outside_target");
        fs::create_dir_all(&real_target).unwrap();
        let link_path = dir.join("exif_map_clean");
        symlink(&real_target, &link_path).unwrap();

        let err = ensure_safe_output_dir(&link_path)
            .expect_err("Phải từ chối ghi vào thư mục đầu ra nếu là symlink");
        assert!(err.contains("symlink"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn test_output_dir_and_files_enforce_private_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("exif_map_perm_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let out_dir = dir.join("exif_map_clean");
        ensure_safe_output_dir(&out_dir).expect("Phải tạo được thư mục đầu ra an toàn");
        let dir_mode = fs::metadata(&out_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "Thư mục đầu ra phải có quyền 0700");

        let out_file = out_dir.join("private_out.jpg");
        write_private_file(&out_file, b"hello").expect("Phải ghi được tệp riêng tư");
        let file_mode = fs::metadata(&out_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600, "Tệp đầu ra phải có quyền 0600");

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn test_write_private_file_rejects_dangling_symlink() {
        use std::os::unix::fs::symlink;
        let dir = std::env::temp_dir().join(format!("exif_map_file_symlink_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let outside_target = dir.join("should_not_be_created.jpg");
        let dangling_link = dir.join("dangling_out.jpg");
        symlink(&outside_target, &dangling_link).unwrap();

        let err = write_private_file(&dangling_link, b"secret")
            .expect_err("Phải từ chối ghi qua symlink treo ở cấp tệp");
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert!(!outside_target.exists(), "Không được tạo tệp đích ngoài ý muốn");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_strip_jpeg_removes_jfif_thumbnail_invalid_app14_and_preserves_orientation() {
        // Tạo JPEG giả lập có:
        // - APP0 JFIF kèm thumbnail 2x1 RGB (6 byte)
        // - APP0 JFXX (phải bị xóa)
        // - APP1 EXIF chứa Orientation = 6 (90° CW)
        // - APP14 lạ không phải Adobe 12 byte (phải bị xóa)
        // - Dữ liệu nén giả + EOI + dữ liệu thừa bám đuôi (phải bị xóa)
        let mut jpeg = Vec::new();
        jpeg.extend_from_slice(&[0xFF, 0xD8]); // SOI

        // APP0 JFIF with 2x1 RGB thumbnail (14 + 6 = 20 payload bytes -> len = 22)
        jpeg.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x16]);
        jpeg.extend_from_slice(b"JFIF\0");
        jpeg.extend_from_slice(&[0x01, 0x01, 0x00, 0x00, 0x01, 0x00, 0x01, 0x02, 0x01]);
        jpeg.extend_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]); // embedded thumbnail

        // APP0 JFXX (must be stripped)
        jpeg.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x09]);
        jpeg.extend_from_slice(b"JFXX\0\x10\x99");

        // APP1 with Orientation = 6
        jpeg.extend_from_slice(&build_minimal_orientation_app1(6));

        // Invalid APP14 (not Adobe\0 12-byte)
        jpeg.extend_from_slice(&[0xFF, 0xEE, 0x00, 0x08]);
        jpeg.extend_from_slice(b"SNEAKY");

        // Minimal SOS + EOI + trailing garbage
        jpeg.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x04, 0x00, 0x00, 0x12, 0x34, 0xFF, 0xD9]);
        jpeg.extend_from_slice(b"TRAILING_SECRET");

        let cleaned = strip_jpeg_metadata(&jpeg).expect("Phải cắt JPEG thành công");
        assert!(!cleaned.windows(6).any(|w| w == b"SNEAKY"), "APP14 lạ phải bị xóa");
        assert!(!cleaned.windows(4).any(|w| w == b"JFXX"), "APP0 JFXX phải bị xóa");
        assert!(!cleaned.windows(15).any(|w| w == b"TRAILING_SECRET"), "Dữ liệu sau EOI phải bị xóa");
        assert_eq!(
            extract_jpeg_orientation(&cleaned),
            Some(6),
            "Thẻ Orientation = 6 phải được bảo toàn để ảnh chụp dọc không bị xoay ngang"
        );

        let dir = std::env::temp_dir().join(format!("exif_map_jpeg_clean_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("out.jpg");
        write_private_file(&p, &cleaned).unwrap();
        verify_no_exif(&p).expect("Bản JPEG sạch có Orientation tối giản phải qua verify_no_exif");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_encode_file_uri_path() {
        let encoded = encode_file_uri_path("/tmp/ảnh có dấu #1?a%20b\n".as_bytes());
        assert!(!encoded.contains(' '));
        assert!(!encoded.contains('#'));
        assert!(!encoded.contains('?'));
        assert!(!encoded.contains('\n'));
        assert!(encoded.starts_with("/tmp/"));
        assert!(encoded.contains("%231%3Fa%2520b%0A"));
    }

}
