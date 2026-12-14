use chacha20poly1305::{
    aead::{Aead, KeyInit, Payload},
    ChaCha20Poly1305, Nonce,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
#[cfg(any(target_os = "macos", target_os = "windows"))]
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;

/// Tên file cache plaintext cũ từng lưu ở thư mục chạy lệnh (chỉ dùng để phát hiện & nhắc xóa).
pub const LEGACY_OCR_CACHE_FILE: &str = ".exif_map_ocr_cache.json";

/// Biến môi trường tùy chọn cho phép đổi thư mục lưu cache OCR mã hóa (hữu ích khi test hoặc tùy biến).
pub const OCR_CACHE_DIR_ENV: &str = "EXIF_MAP_OCR_CACHE_DIR";

/// Header định dạng file cache OCR đã mã hóa AEAD (đồng thời gắn làm AAD để chống giả mạo header).
const CACHE_MAGIC: &[u8; 12] = b"EXIFMAP_OCR1";
const NONCE_LEN: usize = 12;
const POLY1305_TAG_LEN: usize = 16;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OcrCacheEntry {
    pub size_bytes: u64,
    pub modified_secs: u64,
    pub text: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OcrCache {
    pub entries: HashMap<String, OcrCacheEntry>,
}

impl OcrCache {
    /// Đọc cache OCR đã mã hóa AEAD từ đĩa. Nếu tệp chưa tồn tại thì trả về cache rỗng.
    /// Không bao giờ âm thầm đọc/ghi plaintext JSON.
    pub fn load_encrypted(cache_path: &Path) -> Result<Self, String> {
        if !cache_path.exists() {
            return Ok(Self::default());
        }
        let blob = fs::read(cache_path)
            .map_err(|e| format!("Không thể đọc tệp cache OCR mã hóa: {e}"))?;
        let key = load_or_create_master_key()?;
        let plaintext = decrypt_cache_bytes(&blob, &key)?;
        serde_json::from_slice(&plaintext)
            .map_err(|e| format!("Dữ liệu cache OCR sau giải mã bị hỏng: {e}"))
    }

    /// Mã hóa AEAD (ChaCha20-Poly1305, nonce ngẫu nhiên mới mỗi lần ghi) và lưu nguyên tử với quyền 0600.
    pub fn save_encrypted(&self, cache_path: &Path) -> Result<(), String> {
        let plaintext = serde_json::to_vec(self)
            .map_err(|e| format!("Lỗi serialize OCR cache: {e}"))?;
        let key = load_or_create_master_key()?;
        let blob = encrypt_cache_bytes(&plaintext, &key)?;
        write_private_atomic(cache_path, &blob)
    }

    /// Gộp các mục từ cache khác (ưu tiên giữ mục mới hơn nếu trùng đường dẫn).
    pub fn merge_from(&mut self, other: &OcrCache) {
        for (k, v) in &other.entries {
            self.entries
                .entry(k.clone())
                .or_insert_with(|| v.clone());
        }
    }

    /// Xóa toàn bộ mục cache đang giữ trên RAM.
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Số lượng ảnh đang có trong cache OCR.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Trả về văn bản OCR đã lưu nếu kích thước và thời gian sửa đổi file không đổi.
    pub fn get_valid(&self, image_path: &Path) -> Option<String> {
        let key = canonical_key(image_path);
        let (size_bytes, modified_secs) = file_signature(image_path)?;
        let entry = self.entries.get(&key)?;
        if entry.size_bytes == size_bytes && entry.modified_secs == modified_secs {
            Some(entry.text.clone())
        } else {
            None
        }
    }

    pub fn insert(&mut self, image_path: &Path, text: String) {
        if let Some((size_bytes, modified_secs)) = file_signature(image_path) {
            let key = canonical_key(image_path);
            self.entries.insert(
                key,
                OcrCacheEntry {
                    size_bytes,
                    modified_secs,
                    text,
                },
            );
        }
    }
}

/// Đường dẫn lưu file cache OCR mã hóa trong thư mục Cache chuẩn của hệ điều hành
/// (KHÔNG bao giờ nằm ở thư mục dự án / thư mục chạy lệnh).
pub fn default_encrypted_cache_path() -> Result<PathBuf, String> {
    Ok(default_cache_dir()?.join("ocr_cache.enc"))
}

fn default_cache_dir() -> Result<PathBuf, String> {
    if let Some(custom) = std::env::var_os(OCR_CACHE_DIR_ENV) {
        if !custom.is_empty() {
            return Ok(PathBuf::from(custom));
        }
    }

    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME")
            .ok_or_else(|| "Không xác định được biến môi trường HOME trên macOS.".to_string())?;
        Ok(PathBuf::from(home).join("Library").join("Caches").join("exif_map"))
    }

    #[cfg(target_os = "windows")]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            return Ok(PathBuf::from(local).join("exif_map").join("cache"));
        }
        let profile = std::env::var_os("USERPROFILE")
            .ok_or_else(|| "Không xác định được LOCALAPPDATA hoặc USERPROFILE trên Windows.".to_string())?;
        Ok(PathBuf::from(profile)
            .join("AppData")
            .join("Local")
            .join("exif_map")
            .join("cache"))
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME") {
            if !xdg.is_empty() {
                return Ok(PathBuf::from(xdg).join("exif_map"));
            }
        }
        let home = std::env::var_os("HOME")
            .ok_or_else(|| "Không xác định được biến môi trường HOME trên Linux.".to_string())?;
        Ok(PathBuf::from(home).join(".cache").join("exif_map"))
    }
}

/// Mô tả nơi lưu khóa mã hóa tương ứng với hệ điều hành hiện tại.
pub fn key_storage_description() -> &'static str {
    if cfg!(target_os = "macos") {
        "macOS Keychain + ChaCha20-Poly1305"
    } else if cfg!(target_os = "windows") {
        "Windows DPAPI (CurrentUser) + ChaCha20-Poly1305"
    } else {
        "Khóa 0600 tách thư mục + ChaCha20-Poly1305"
    }
}

/// Xóa tệp cache OCR mã hóa trên đĩa (nếu có). Trả về `true` nếu đã xóa tệp tồn tại.
pub fn remove_disk_cache(cache_path: &Path) -> Result<bool, String> {
    if !cache_path.exists() {
        return Ok(false);
    }
    fs::remove_file(cache_path).map_err(|e| format!("Không thể xóa tệp cache OCR trên đĩa: {e}"))?;
    Ok(true)
}

/// Kiểm tra xem có còn file cache cũ không mã hóa (`.exif_map_ocr_cache.json`) ở thư mục hiện tại không.
pub fn legacy_plaintext_exists() -> bool {
    Path::new(LEGACY_OCR_CACHE_FILE).is_file()
}

/// Xóa file cache cũ không mã hóa ở thư mục hiện tại (nếu người dùng xác nhận).
pub fn remove_legacy_plaintext() -> Result<bool, String> {
    let p = Path::new(LEGACY_OCR_CACHE_FILE);
    if !p.exists() {
        return Ok(false);
    }
    fs::remove_file(p).map_err(|e| format!("Không thể xóa tệp cache cũ '{LEGACY_OCR_CACHE_FILE}': {e}"))?;
    Ok(true)
}

/// Mã hóa dữ liệu cache bằng ChaCha20-Poly1305 với nonce 96-bit ngẫu nhiên mới mỗi lần ghi.
/// Định dạng đầu ra: `EXIFMAP_OCR1 (12B) || nonce (12B) || ciphertext || poly1305_tag (16B)`.
pub fn encrypt_cache_bytes(plaintext: &[u8], key: &[u8; 32]) -> Result<Vec<u8>, String> {
    let cipher = ChaCha20Poly1305::new_from_slice(key)
        .map_err(|_| "Khóa mã hóa OCR cache không hợp lệ.".to_string())?;
    let mut nonce_bytes = [0u8; NONCE_LEN];
    getrandom::getrandom(&mut nonce_bytes)
        .map_err(|e| format!("Không thể sinh nonce ngẫu nhiên an toàn: {e}"))?;
    let nonce = Nonce::from_slice(&nonce_bytes);
    let ciphertext = cipher
        .encrypt(
            nonce,
            Payload {
                msg: plaintext,
                aad: CACHE_MAGIC,
            },
        )
        .map_err(|_| "Lỗi mã hóa ChaCha20-Poly1305 cho OCR cache.".to_string())?;

    let mut out = Vec::with_capacity(CACHE_MAGIC.len() + NONCE_LEN + ciphertext.len());
    out.extend_from_slice(CACHE_MAGIC);
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

/// Giải mã và xác thực tính toàn vẹn (AEAD) cho dữ liệu cache OCR.
pub fn decrypt_cache_bytes(blob: &[u8], key: &[u8; 32]) -> Result<Vec<u8>, String> {
    let min_len = CACHE_MAGIC.len() + NONCE_LEN + POLY1305_TAG_LEN;
    if blob.len() < min_len || &blob[..CACHE_MAGIC.len()] != CACHE_MAGIC {
        return Err("Tệp cache OCR không đúng định dạng mã hóa hợp lệ.".to_string());
    }
    let cipher = ChaCha20Poly1305::new_from_slice(key)
        .map_err(|_| "Khóa giải mã OCR cache không hợp lệ.".to_string())?;
    let nonce = Nonce::from_slice(&blob[CACHE_MAGIC.len()..CACHE_MAGIC.len() + NONCE_LEN]);
    let ciphertext = &blob[CACHE_MAGIC.len() + NONCE_LEN..];
    cipher
        .decrypt(
            nonce,
            Payload {
                msg: ciphertext,
                aad: CACHE_MAGIC,
            },
        )
        .map_err(|_| {
            "Không thể giải mã cache OCR (sai khóa hoặc tệp đã bị thay đổi). Hãy xóa cache và quét lại.".to_string()
        })
}

fn create_private_dir(dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir)
        .map_err(|e| format!("Không thể tạo thư mục cache '{}': {e}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "Đường dẫn cache OCR không có thư mục cha hợp lệ.".to_string())?;
    create_private_dir(parent)?;

    let mut rand_suffix = [0u8; 4];
    let _ = getrandom::getrandom(&mut rand_suffix);
    let tmp_name = format!(
        ".{}.tmp.{:02x}{:02x}{:02x}{:02x}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("ocr_cache"),
        rand_suffix[0],
        rand_suffix[1],
        rand_suffix[2],
        rand_suffix[3]
    );
    let tmp_path = parent.join(tmp_name);

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }

    let mut file = opts
        .open(&tmp_path)
        .map_err(|e| format!("Không thể tạo tệp tạm ghi cache OCR: {e}"))?;
    if let Err(e) = file.write_all(bytes).and_then(|_| file.sync_all()) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("Lỗi ghi dữ liệu cache OCR mã hóa: {e}"));
    }
    drop(file);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600));
    }

    // Trên Windows, fs::rename có thể báo lỗi nếu tệp đích đã tồn tại -> xóa tệp cũ trước khi rename
    #[cfg(target_os = "windows")]
    if path.exists() {
        let _ = fs::remove_file(path);
    }

    fs::rename(&tmp_path, path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!("Không thể hoàn tất lưu tệp cache OCR: {e}")
    })
}

fn encode_hex_32(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn decode_hex_32(hex: &str) -> Option<[u8; 32]> {
    let trimmed = hex.trim();
    if trimmed.len() != 64 {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let mut out = [0u8; 32];
    for i in 0..32 {
        let hi = (bytes[i * 2] as char).to_digit(16)? as u8;
        let lo = (bytes[i * 2 + 1] as char).to_digit(16)? as u8;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

fn generate_random_key() -> Result<[u8; 32], String> {
    let mut key = [0u8; 32];
    getrandom::getrandom(&mut key)
        .map_err(|e| format!("Không thể sinh khóa mã hóa 256-bit ngẫu nhiên: {e}"))?;
    Ok(key)
}

/// Lấy hoặc tạo khóa 256-bit bảo vệ cache OCR theo cơ chế bảo mật gốc của hệ điều hành:
/// - macOS: lưu trong macOS Keychain (truyền lệnh qua stdin `security -i` để khóa không lộ trong `ps`).
/// - Windows: mã hóa khóa bằng Windows DPAPI (CurrentUser) rồi lưu blob `.key.dpapi`.
/// - Linux: lưu tệp khóa quyền 0600 ở `$XDG_DATA_HOME/exif_map/ocr_cache.key` (tách khỏi thư mục cache).
static MASTER_KEY_CACHE: OnceLock<Mutex<Option<[u8; 32]>>> = OnceLock::new();

fn load_or_create_master_key() -> Result<[u8; 32], String> {
    let lock = MASTER_KEY_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = lock.lock() {
        if let Some(cached) = *guard {
            return Ok(cached);
        }
    }
    let key = load_or_create_master_key_uncached()?;
    if let Ok(mut guard) = lock.lock() {
        *guard = Some(key);
    }
    Ok(key)
}

fn load_or_create_master_key_uncached() -> Result<[u8; 32], String> {
    #[cfg(target_os = "macos")]
    {
        const SERVICE: &str = "exif_map.ocr_cache";
        const ACCOUNT: &str = "default";

        let find = Command::new("/usr/bin/security")
            .args(["find-generic-password", "-s", SERVICE, "-a", ACCOUNT, "-w"])
            .output()
            .map_err(|e| format!("Không thể truy cập macOS Keychain (/usr/bin/security): {e}"))?;

        if find.status.success() {
            let secret = String::from_utf8_lossy(&find.stdout);
            if let Some(key) = decode_hex_32(&secret) {
                return Ok(key);
            }
        }

        let key = generate_random_key()?;
        let hex_key = encode_hex_32(&key);
        let mut child = Command::new("/usr/bin/security")
            .arg("-i")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("Không thể mở macOS Keychain để lưu khóa mã hóa: {e}"))?;

        if let Some(mut stdin) = child.stdin.take() {
            writeln!(
                stdin,
                "add-generic-password -U -s {SERVICE} -a {ACCOUNT} -w {hex_key}"
            )
            .map_err(|e| format!("Lỗi truyền khóa vào macOS Keychain: {e}"))?;
        }

        let out = child
            .wait_with_output()
            .map_err(|e| format!("Lỗi chờ macOS Keychain lưu khóa: {e}"))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(format!(
                "Không thể lưu khóa mã hóa vào macOS Keychain ({stderr}). Vui lòng dùng chế độ Chỉ lưu RAM hoặc mở khóa Keychain."
            ));
        }
        Ok(key)
    }

    #[cfg(target_os = "windows")]
    {
        let key_path = default_cache_dir()?.join("ocr_cache.key.dpapi");
        if key_path.is_file() {
            let b64_blob = fs::read_to_string(&key_path)
                .map_err(|e| format!("Không thể đọc tệp khóa DPAPI: {e}"))?;
            let ps_unprotect = r#"
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Security
$b64 = [Console]::In.ReadToEnd().Trim()
$enc = [Convert]::FromBase64String($b64)
$raw = [System.Security.Cryptography.ProtectedData]::Unprotect($enc, $null, [System.Security.Cryptography.DataProtectionScope]::CurrentUser)
Write-Output ([BitConverter]::ToString($raw).Replace('-', '').ToLowerInvariant())
"#;
            let mut child = Command::new("powershell")
                .args(["-NoProfile", "-NonInteractive", "-Command", ps_unprotect])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| format!("Không thể chạy PowerShell DPAPI để giải mã khóa: {e}"))?;
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(b64_blob.as_bytes());
            }
            let out = child
                .wait_with_output()
                .map_err(|e| format!("Lỗi chờ PowerShell DPAPI: {e}"))?;
            if out.status.success() {
                let hex = String::from_utf8_lossy(&out.stdout);
                if let Some(key) = decode_hex_32(&hex) {
                    return Ok(key);
                }
            }
        }

        let key = generate_random_key()?;
        let hex_key = encode_hex_32(&key);
        let ps_protect = r#"
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Security
$hex = [Console]::In.ReadToEnd().Trim()
$raw = New-Object byte[] 32
for ($i = 0; $i -lt 32; $i++) { $raw[$i] = [Convert]::ToByte($hex.Substring($i * 2, 2), 16) }
$enc = [System.Security.Cryptography.ProtectedData]::Protect($raw, $null, [System.Security.Cryptography.DataProtectionScope]::CurrentUser)
Write-Output ([Convert]::ToBase64String($enc))
"#;
        let mut child = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", ps_protect])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("Không thể chạy PowerShell DPAPI để tạo khóa: {e}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(hex_key.as_bytes());
        }
        let out = child
            .wait_with_output()
            .map_err(|e| format!("Lỗi chờ PowerShell DPAPI bảo vệ khóa: {e}"))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(format!(
                "Không thể tạo khóa mã hóa Windows DPAPI ({stderr}). Vui lòng dùng chế độ Chỉ lưu RAM."
            ));
        }
        let b64 = String::from_utf8_lossy(&out.stdout).trim().to_string();
        write_private_atomic(&key_path, b64.as_bytes())?;
        Ok(key)
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let key_dir = if let Some(xdg_data) = std::env::var_os("XDG_DATA_HOME") {
            if !xdg_data.is_empty() {
                PathBuf::from(xdg_data).join("exif_map")
            } else {
                let home = std::env::var_os("HOME")
                    .ok_or_else(|| "Không xác định được biến môi trường HOME trên Linux.".to_string())?;
                PathBuf::from(home).join(".local").join("share").join("exif_map")
            }
        } else {
            let home = std::env::var_os("HOME")
                .ok_or_else(|| "Không xác định được biến môi trường HOME trên Linux.".to_string())?;
            PathBuf::from(home).join(".local").join("share").join("exif_map")
        };

        let key_path = key_dir.join("ocr_cache.key");
        if key_path.is_file() {
            let hex = fs::read_to_string(&key_path)
                .map_err(|e| format!("Không thể đọc tệp khóa OCR cache: {e}"))?;
            if let Some(key) = decode_hex_32(&hex) {
                return Ok(key);
            }
        }

        let key = generate_random_key()?;
        let hex_key = encode_hex_32(&key);
        write_private_atomic(&key_path, hex_key.as_bytes())?;
        Ok(key)
    }
}

fn canonical_key(path: &Path) -> String {
    fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn file_signature(path: &Path) -> Option<(u64, u64)> {
    let meta = fs::metadata(path).ok()?;
    let modified_secs = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    Some((meta.len(), modified_secs))
}

/// Nhận diện chữ trong ảnh bằng OCR gốc của hệ điều hành (không sửa file gốc).
/// - macOS: Apple Vision (VNRecognizeTextRequest, hỗ trợ vi-VN & en-US)
/// - Windows: Windows.Media.Ocr (WinRT có sẵn trên Windows 10/11)
/// - Linux: Tesseract CLI (vie+eng)
pub fn recognize_text(image_path: &Path) -> Result<String, String> {
    #[cfg(target_os = "macos")]
    {
        recognize_macos_vision(image_path)
    }

    #[cfg(target_os = "windows")]
    {
        recognize_windows_ocr(image_path)
    }

    #[cfg(target_os = "linux")]
    {
        recognize_linux_tesseract(image_path)
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        let _ = image_path;
        Err("Hệ điều hành hiện tại chưa được hỗ trợ OCR gốc.".to_string())
    }
}

#[cfg(target_os = "macos")]
fn recognize_macos_vision(image_path: &Path) -> Result<String, String> {
    const SWIFT_VISION_SCRIPT: &str = r#"
import Foundation
import Vision
import ImageIO

guard CommandLine.arguments.count > 1 else { exit(1) }
let path = CommandLine.arguments[1]
let url = URL(fileURLWithPath: path)
guard let source = CGImageSourceCreateWithURL(url as CFURL, nil),
      let cgImage = CGImageSourceCreateImageAtIndex(source, 0, nil) else {
    fputs("Cannot decode image\n", stderr)
    exit(2)
}

let request = VNRecognizeTextRequest()
request.recognitionLevel = .accurate
request.usesLanguageCorrection = true
request.recognitionLanguages = ["vi-VN", "en-US"]

let handler = VNImageRequestHandler(cgImage: cgImage, options: [:])
do {
    try handler.perform([request])
    let lines = (request.results ?? []).compactMap { $0.topCandidates(1).first?.string }
    print(lines.joined(separator: "\n"))
} catch {
    fputs("\(error)\n", stderr)
    exit(3)
}
"#;

    let output = Command::new("/usr/bin/swift")
        .arg("-e")
        .arg(SWIFT_VISION_SCRIPT)
        .arg(image_path)
        .output()
        .map_err(|e| format!("Không thể chạy macOS Vision qua swift: {e}"))?;

    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if err.is_empty() {
            "macOS Vision trả về lỗi khi nhận diện ảnh.".to_string()
        } else {
            err
        });
    }

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Script PowerShell nhận đường dẫn ảnh qua biến môi trường `EXIF_MAP_OCR_PATH`
/// (không dùng `param(...)` với `-Command` vì PowerShell `-Command` nối chuỗi tham số chứ không bind `param`).
/// Dùng `-LiteralPath` để an toàn tuyệt đối với tên file chứa dấu cách, tiếng Việt hoặc ký tự `[ ]`.
#[allow(dead_code)]
fn windows_ocr_powershell_script() -> &'static str {
    r#"
$ErrorActionPreference = 'Stop'
$imgPath = $env:EXIF_MAP_OCR_PATH
if ([string]::IsNullOrWhiteSpace($imgPath)) {
    [Console]::Error.WriteLine('Thieu bien moi truong EXIF_MAP_OCR_PATH')
    exit 1
}
Add-Type -AssemblyName System.Runtime.WindowsRuntime
$null = [Windows.Storage.StorageFile, Windows.Storage, ContentType=WindowsRuntime]
$null = [Windows.Graphics.Imaging.BitmapDecoder, Windows.Graphics.Imaging, ContentType=WindowsRuntime]
$null = [Windows.Media.Ocr.OcrEngine, Windows.Foundation, ContentType=WindowsRuntime]
$asTaskGeneric = ([System.WindowsRuntimeSystemExtensions].GetMethods() | Where-Object {
    $_.Name -eq 'AsTask' -and $_.GetParameters().Count -eq 1 -and $_.GetParameters()[0].ParameterType.Name -eq 'IAsyncOperation`1'
})[0]
function Await($WinRtTask, $ResultType) {
    $asTask = $asTaskGeneric.MakeGenericMethod($ResultType)
    $netTask = $asTask.Invoke($null, @($WinRtTask))
    $netTask.Wait(-1) | Out-Null
    return $netTask.Result
}
$fullPath = (Resolve-Path -LiteralPath $imgPath).Path
$file = Await ([Windows.Storage.StorageFile]::GetFileFromPathAsync($fullPath)) ([Windows.Storage.StorageFile])
$stream = Await ($file.OpenAsync([Windows.Storage.FileAccessMode]::Read)) ([Windows.Storage.Streams.IRandomAccessStream])
$decoder = Await ([Windows.Graphics.Imaging.BitmapDecoder]::CreateAsync($stream)) ([Windows.Graphics.Imaging.BitmapDecoder])
$bitmap = Await ($decoder.GetSoftwareBitmapAsync()) ([Windows.Graphics.Imaging.SoftwareBitmap])
$engine = [Windows.Media.Ocr.OcrEngine]::TryCreateFromUserProfileLanguages()
if ($null -eq $engine) {
    [Console]::Error.WriteLine('Chua cai goi ngon ngu Windows OCR (Settings > Time & Language > Language).')
    exit 4
}
$result = Await ($engine.RecognizeAsync($bitmap)) ([Windows.Media.Ocr.OcrResult])
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
Write-Output $result.Text
"#
}

#[cfg(target_os = "windows")]
fn recognize_windows_ocr(image_path: &Path) -> Result<String, String> {
    let output = Command::new("powershell")
        .env("EXIF_MAP_OCR_PATH", image_path)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            windows_ocr_powershell_script(),
        ])
        .output()
        .map_err(|e| format!("Không thể chạy Windows OCR qua PowerShell: {e}"))?;

    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if err.is_empty() {
            "Windows OCR trả về lỗi khi nhận diện ảnh.".to_string()
        } else {
            err
        });
    }

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[cfg(target_os = "linux")]
fn recognize_linux_tesseract(image_path: &Path) -> Result<String, String> {
    let output = Command::new("tesseract")
        .arg(image_path)
        .arg("stdout")
        .args(["-l", "vie+eng", "--psm", "3"])
        .output()
        .map_err(|e| format!("Không thể chạy tesseract (hãy cài tesseract-ocr): {e}"))?;

    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if err.is_empty() {
            "Tesseract trả về lỗi khi nhận diện ảnh.".to_string()
        } else {
            err
        });
    }

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Chuẩn hóa chuỗi tiếng Việt về chữ thường không dấu để tìm kiếm OCR linh hoạt.
pub fn normalize_vi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.to_lowercase().chars() {
        let mapped = match ch {
            'à' | 'á' | 'ạ' | 'ả' | 'ã' | 'â' | 'ầ' | 'ấ' | 'ậ' | 'ẩ' | 'ẫ' | 'ă' | 'ằ' | 'ắ'
            | 'ặ' | 'ẳ' | 'ẵ' => 'a',
            'è' | 'é' | 'ẹ' | 'ẻ' | 'ẽ' | 'ê' | 'ề' | 'ế' | 'ệ' | 'ể' | 'ễ' => 'e',
            'ì' | 'í' | 'ị' | 'ỉ' | 'ĩ' => 'i',
            'ò' | 'ó' | 'ọ' | 'ỏ' | 'õ' | 'ô' | 'ồ' | 'ố' | 'ộ' | 'ổ' | 'ỗ' | 'ơ' | 'ờ' | 'ớ'
            | 'ợ' | 'ở' | 'ỡ' => 'o',
            'ù' | 'ú' | 'ụ' | 'ủ' | 'ũ' | 'ư' | 'ừ' | 'ứ' | 'ự' | 'ử' | 'ữ' => 'u',
            'ỳ' | 'ý' | 'ỵ' | 'ỷ' | 'ỹ' => 'y',
            'đ' => 'd',
            other => other,
        };
        out.push(mapped);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_vi_matches_without_accents() {
        assert_eq!(normalize_vi("Nội Dung A — Đà Nẵng"), "noi dung a — da nang");
        assert!(normalize_vi("Tháp Rùa Hồ Hoàn Kiếm").contains(&normalize_vi("thap rua")));
    }

    #[test]
    fn test_windows_ocr_script_uses_env_var_and_literal_path() {
        let script = windows_ocr_powershell_script();
        assert!(
            !script.contains("param("),
            "Không được dùng param(...) khi gọi PowerShell bằng -Command"
        );
        assert!(script.contains("$env:EXIF_MAP_OCR_PATH"));
        assert!(script.contains("Resolve-Path -LiteralPath"));
    }

    #[test]
    fn test_encrypted_cache_roundtrip_fresh_nonce_and_tamper_detection() {
        let key = [0x42u8; 32];
        let wrong_key = [0x24u8; 32];
        let secret = br#"{"entries":{"/Users/me/cccd.jpg":{"size_bytes":123,"modified_secs":456,"text":"CCCD 012345678901 Nguyen Van A"}}}"#;

        let blob1 = encrypt_cache_bytes(secret, &key).expect("Mã hóa lần 1 phải thành công");
        let blob2 = encrypt_cache_bytes(secret, &key).expect("Mã hóa lần 2 phải thành công");

        // Nonce ngẫu nhiên mới mỗi lần ghi -> ciphertext phải khác nhau
        assert_ne!(blob1, blob2);
        // Bản mã không bao giờ chứa chuỗi nhạy cảm dạng plaintext
        assert!(!blob1.windows(b"012345678901".len()).any(|w| w == b"012345678901"));
        assert!(!blob1.windows(b"Nguyen Van A".len()).any(|w| w == b"Nguyen Van A"));

        // Giải mã đúng khóa khớp 100%
        let decoded = decrypt_cache_bytes(&blob1, &key).expect("Giải mã đúng khóa phải thành công");
        assert_eq!(decoded, secret);

        // Sai khóa -> phải thất bại
        assert!(decrypt_cache_bytes(&blob1, &wrong_key).is_err());

        // Bị sửa 1 bit ở ciphertext -> AEAD phải phát hiện và từ chối
        let mut tampered_ct = blob1.clone();
        let last = tampered_ct.len() - 1;
        tampered_ct[last] ^= 0x01;
        assert!(decrypt_cache_bytes(&tampered_ct, &key).is_err());

        // Bị sửa header magic -> từ chối
        let mut tampered_hdr = blob1.clone();
        tampered_hdr[0] ^= 0x01;
        assert!(decrypt_cache_bytes(&tampered_hdr, &key).is_err());
    }

    #[test]
    fn test_default_encrypted_cache_path_uses_os_cache_dir_not_cwd() {
        let path = default_encrypted_cache_path().expect("Phải xác định được thư mục Cache OS");
        assert!(path.is_absolute(), "Đường dẫn cache OCR phải là đường dẫn tuyệt đối");
        assert_eq!(
            path.file_name().and_then(|s| s.to_str()),
            Some("ocr_cache.enc")
        );
        assert!(path.to_string_lossy().contains("exif_map"));
    }
}
