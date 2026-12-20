use chacha20poly1305::{
    aead::{Aead, KeyInit, Payload},
    ChaCha20Poly1305, Nonce,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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

/// Nguồn cung cấp khóa mã hóa 256-bit cho cache OCR (tách trait để kiểm thử đầy đủ bằng khóa giả).
pub trait KeyProvider {
    fn load_or_create_key(&self) -> Result<[u8; 32], String>;
}

/// Nguồn khóa mặc định theo cơ chế bảo mật hệ điều hành (macOS Keychain / Windows DPAPI / Linux 0600).
#[derive(Debug, Default, Clone, Copy)]
pub struct OsKeyProvider;

impl KeyProvider for OsKeyProvider {
    fn load_or_create_key(&self) -> Result<[u8; 32], String> {
        load_or_create_master_key()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OcrCache {
    pub entries: HashMap<String, OcrCacheEntry>,
}

impl OcrCache {
    /// Đọc cache OCR đã mã hóa AEAD từ đĩa bằng nguồn khóa mặc định của hệ điều hành.
    /// Nếu tệp chưa tồn tại thì trả về cache rỗng. Không bao giờ âm thầm đọc/ghi plaintext JSON.
    pub fn load_encrypted(cache_path: &Path) -> Result<Self, String> {
        Self::load_encrypted_with_provider(cache_path, &OsKeyProvider)
    }

    /// Đọc cache OCR đã mã hóa AEAD bằng `KeyProvider` chỉ định.
    pub fn load_encrypted_with_provider(
        cache_path: &Path,
        provider: &dyn KeyProvider,
    ) -> Result<Self, String> {
        if !cache_path.exists() {
            return Ok(Self::default());
        }
        let key = provider.load_or_create_key()?;
        let blob = fs::read(cache_path)
            .map_err(|e| format!("Không thể đọc tệp cache OCR mã hóa: {e}"))?;
        let plaintext = decrypt_cache_bytes(&blob, &key)?;
        serde_json::from_slice(&plaintext)
            .map_err(|e| format!("Dữ liệu cache OCR sau giải mã bị hỏng: {e}"))
    }

    /// Dùng cho CLI / khôi phục an toàn:
    /// - Trước hết lấy khóa qua `provider`: nếu Keychain bị từ chối hoặc khóa lỗi thì trả `Err` ngay
    ///   và **không đụng tới tệp cũ**.
    /// - Nếu lấy khóa thành công nhưng tệp `ocr_cache.enc` bị hỏng/không giải mã được, tự sao lưu
    ///   tệp cũ sang `ocr_cache.enc.bak` trước khi trả về cache mới (không bao giờ ghi đè mất dấu).
    pub fn try_load_or_backup(
        cache_path: &Path,
        provider: &dyn KeyProvider,
    ) -> Result<(Self, Option<PathBuf>), String> {
        let key = provider.load_or_create_key()?;
        if !cache_path.exists() {
            return Ok((Self::default(), None));
        }
        let blob = fs::read(cache_path)
            .map_err(|e| format!("Không thể đọc tệp cache OCR mã hóa: {e}"))?;
        match decrypt_cache_bytes(&blob, &key).and_then(|pt| {
            serde_json::from_slice::<Self>(&pt)
                .map_err(|e| format!("Dữ liệu cache OCR sau giải mã bị hỏng: {e}"))
        }) {
            Ok(loaded) => Ok((loaded, None)),
            Err(_corrupt_err) => {
                let bak = backup_unreadable_cache(cache_path)?;
                Ok((Self::default(), bak))
            }
        }
    }

    /// Mã hóa AEAD (ChaCha20-Poly1305, nonce ngẫu nhiên mới mỗi lần ghi) và lưu với quyền 0600.
    pub fn save_encrypted(&self, cache_path: &Path) -> Result<(), String> {
        self.save_encrypted_with_provider(cache_path, &OsKeyProvider)
    }

    /// Mã hóa AEAD và lưu tệp cache bằng `KeyProvider` chỉ định.
    pub fn save_encrypted_with_provider(
        &self,
        cache_path: &Path,
        provider: &dyn KeyProvider,
    ) -> Result<(), String> {
        let plaintext = serde_json::to_vec(self)
            .map_err(|e| format!("Lỗi serialize OCR cache: {e}"))?;
        let key = provider.load_or_create_key()?;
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

/// Đổi tên tệp cache bị hỏng sang `ocr_cache.enc.bak` (hoặc thêm hậu tố thời gian nếu `.bak` đã tồn tại)
/// để không bao giờ âm thầm ghi đè mất dữ liệu cũ của người dùng.
pub fn backup_unreadable_cache(cache_path: &Path) -> Result<Option<PathBuf>, String> {
    if !cache_path.exists() {
        return Ok(None);
    }
    let base_name = cache_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("ocr_cache.enc");
    let mut bak_path = cache_path.with_file_name(format!("{base_name}.bak"));
    if bak_path.exists() {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        bak_path = cache_path.with_file_name(format!("{base_name}.bak.{secs}"));
    }
    fs::rename(cache_path, &bak_path).map_err(|e| {
        format!(
            "Không thể sao lưu tệp cache cũ '{}' sang '{}': {e}",
            cache_path.display(),
            bak_path.display()
        )
    })?;
    Ok(Some(bak_path))
}

/// Trả về danh sách đường dẫn đầy đủ của các file cache cũ không mã hóa (`.exif_map_ocr_cache.json`)
/// tìm thấy ở thư mục chạy lệnh và thư mục ảnh đang quét (nếu có), đã khử trùng lặp.
pub fn legacy_plaintext_paths_in(extra_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut seen = Vec::new();

    let mut candidates = Vec::new();
    if let Ok(cwd) = env::current_dir() {
        candidates.push(cwd.join(LEGACY_OCR_CACHE_FILE));
    } else {
        candidates.push(PathBuf::from(LEGACY_OCR_CACHE_FILE));
    }
    if let Some(dir) = extra_dir {
        let abs_dir = if dir.is_absolute() {
            dir.to_path_buf()
        } else if let Ok(cwd) = env::current_dir() {
            cwd.join(dir)
        } else {
            dir.to_path_buf()
        };
        candidates.push(abs_dir.join(LEGACY_OCR_CACHE_FILE));
    }

    for p in candidates {
        if !p.is_file() {
            continue;
        }
        let canon = fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
        if !seen.iter().any(|s| s == &canon) {
            seen.push(canon);
            found.push(p);
        }
    }
    found
}

/// Kiểm tra xem có còn file cache cũ không mã hóa (`.exif_map_ocr_cache.json`) ở thư mục hiện tại không.
pub fn legacy_plaintext_exists() -> bool {
    legacy_plaintext_exists_in(None)
}

/// Kiểm tra file cache cũ không mã hóa ở thư mục chạy lệnh lẫn thư mục ảnh đang quét (nếu có).
pub fn legacy_plaintext_exists_in(extra_dir: Option<&Path>) -> bool {
    !legacy_plaintext_paths_in(extra_dir).is_empty()
}

/// Xóa toàn bộ file cache cũ không mã hóa tìm thấy ở thư mục chạy lệnh và thư mục ảnh đang quét.
pub fn remove_legacy_plaintext_in(extra_dir: Option<&Path>) -> Result<bool, String> {
    let paths = legacy_plaintext_paths_in(extra_dir);
    if paths.is_empty() {
        return Ok(false);
    }
    for p in paths {
        fs::remove_file(&p).map_err(|e| {
            format!(
                "Không thể xóa tệp cache cũ '{}': {e}",
                p.display()
            )
        })?;
    }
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

    // Trên cả Unix và Windows (MoveFileExW MOVEFILE_REPLACE_EXISTING), fs::rename thay thế tệp đích trực tiếp không cần xóa trước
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
    for (dst, pair) in out.iter_mut().zip(bytes.as_chunks::<2>().0) {
        let hi = (pair[0] as char).to_digit(16)? as u8;
        let lo = (pair[1] as char).to_digit(16)? as u8;
        *dst = (hi << 4) | lo;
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

/// Chạy lệnh ngoài có giới hạn thời gian (timeout) và đọc đồng thời stdout/stderr trên 2 luồng
/// để tránh treo tiến trình hoặc deadlock bộ đệm pipe khi gặp tệp ảnh hỏng.
fn run_command_output_with_timeout(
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

/// Phân biệt chính xác lỗi "chưa tồn tại mục khóa trong macOS Keychain" (exit code 44 / `errSecItemNotFound`)
/// với các lỗi khác (Keychain bị khóa, người dùng bấm Deny, lỗi hệ thống) để KHÔNG BAO GIỜ âm thầm ghi đè khóa cũ.
#[allow(dead_code)]
fn is_macos_keychain_not_found(exit_code: Option<i32>, stderr: &str) -> bool {
    exit_code == Some(44) || stderr.to_ascii_lowercase().contains("could not be found")
}

fn load_or_create_master_key() -> Result<[u8; 32], String> {
    let lock = MASTER_KEY_CACHE.get_or_init(|| Mutex::new(None));
    // Giữ Mutex xuyên suốt bước kiểm tra và nạp/tạo khóa để đảm bảo không bao giờ sinh 2 khóa song song
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(cached) = *guard {
        return Ok(cached);
    }
    let key = load_or_create_master_key_uncached()?;
    *guard = Some(key);
    Ok(key)
}

fn load_or_create_master_key_uncached() -> Result<[u8; 32], String> {
    #[cfg(target_os = "macos")]
    {
        const SERVICE: &str = "exif_map.ocr_cache";
        const ACCOUNT: &str = "default";

        let mut find_cmd = Command::new("/usr/bin/security");
        find_cmd.args(["find-generic-password", "-s", SERVICE, "-a", ACCOUNT, "-w"]);
        let find = run_command_output_with_timeout(
            &mut find_cmd,
            Duration::from_secs(15),
            "macOS Keychain (/usr/bin/security)",
        )?;

        if find.status.success() {
            let secret = String::from_utf8_lossy(&find.stdout);
            return decode_hex_32(&secret).ok_or_else(|| {
                "Khóa OCR cache trong macOS Keychain bị hỏng định dạng. Từ chối tự ý ghi đè để tránh mất cache cũ — hãy kiểm tra hoặc xóa mục 'exif_map.ocr_cache' trong Keychain Access.".to_string()
            });
        }

        let find_stderr = String::from_utf8_lossy(&find.stderr).trim().to_string();
        if !is_macos_keychain_not_found(find.status.code(), &find_stderr) {
            return Err(format!(
                "Không thể đọc khóa từ macOS Keychain (mã {:?}: {}). Từ chối tạo khóa mới để bảo vệ tệp cache cũ — vui lòng mở khóa Keychain hoặc bấm Allow.",
                find.status.code(),
                find_stderr
            ));
        }

        // Chỉ tạo khóa mới khi chắc chắn chưa có mục khóa; KHÔNG dùng cờ -U để không bao giờ ghi đè ngầm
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
                "add-generic-password -s {SERVICE} -a {ACCOUNT} -w {hex_key}"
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
            let ps_bin = crate::writer::resolve_trusted_executable("powershell")
                .ok_or_else(|| "Không tìm thấy Windows PowerShell trong PATH hệ thống.".to_string())?;
            let mut child = Command::new(&ps_bin)
                .args(["-NoProfile", "-NonInteractive", "-Command", ps_unprotect])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| format!("Không thể chạy Windows PowerShell DPAPI để giải mã khóa: {e}"))?;
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(b64_blob.as_bytes());
            }
            let out = child
                .wait_with_output()
                .map_err(|e| format!("Lỗi chờ PowerShell DPAPI: {e}"))?;
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                return Err(format!(
                    "Không thể giải mã tệp khóa DPAPI hiện có ({stderr}). Từ chối tạo khóa mới để tránh làm hỏng tệp cache cũ."
                ));
            }
            let hex = String::from_utf8_lossy(&out.stdout);
            return decode_hex_32(&hex).ok_or_else(|| {
                "Tệp khóa DPAPI hiện có bị hỏng định dạng. Từ chối tự ý ghi đè để tránh mất dữ liệu cache cũ.".to_string()
            });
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
        let ps_bin = crate::writer::resolve_trusted_executable("powershell")
            .ok_or_else(|| "Không tìm thấy Windows PowerShell trong PATH hệ thống.".to_string())?;
        let mut child = Command::new(&ps_bin)
            .args(["-NoProfile", "-NonInteractive", "-Command", ps_protect])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("Không thể chạy Windows PowerShell DPAPI để tạo khóa: {e}"))?;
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
            return decode_hex_32(&hex).ok_or_else(|| {
                "Tệp khóa OCR cache hiện có bị hỏng định dạng. Từ chối tự ý ghi đè để tránh mất dữ liệu cache cũ.".to_string()
            });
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

    let mut cmd = Command::new("/usr/bin/swift");
    cmd.arg("-e").arg(SWIFT_VISION_SCRIPT).arg(image_path);
    let output = run_command_output_with_timeout(
        &mut cmd,
        Duration::from_secs(60),
        "macOS Vision OCR (swift)",
    )?;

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
    let ps_bin = crate::writer::resolve_trusted_executable("powershell")
        .ok_or_else(|| "Không tìm thấy Windows PowerShell trong PATH hệ thống.".to_string())?;
    let mut cmd = Command::new(&ps_bin);
    cmd.env("EXIF_MAP_OCR_PATH", image_path).args([
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        windows_ocr_powershell_script(),
    ]);
    let output = run_command_output_with_timeout(
        &mut cmd,
        Duration::from_secs(60),
        "Windows OCR (PowerShell)",
    )?;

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
    let tesseract_bin = crate::writer::resolve_trusted_executable("tesseract")
        .ok_or_else(|| "Chưa tìm thấy `tesseract` trong PATH hệ thống.".to_string())?;
    let mut cmd = Command::new(&tesseract_bin);
    cmd.arg(image_path)
        .arg("stdout")
        .args(["-l", "vie+eng", "--psm", "3"]);
    let output = run_command_output_with_timeout(
        &mut cmd,
        Duration::from_secs(60),
        "Linux Tesseract OCR",
    )?;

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

    struct StaticKeyProvider([u8; 32]);
    impl KeyProvider for StaticKeyProvider {
        fn load_or_create_key(&self) -> Result<[u8; 32], String> {
            Ok(self.0)
        }
    }

    struct FailingKeyProvider;
    impl KeyProvider for FailingKeyProvider {
        fn load_or_create_key(&self) -> Result<[u8; 32], String> {
            Err("Keychain bị từ chối bởi người dùng".to_string())
        }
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

    #[test]
    fn test_is_macos_keychain_not_found_distinguishes_missing_from_denied() {
        assert!(is_macos_keychain_not_found(Some(44), ""));
        assert!(is_macos_keychain_not_found(
            Some(1),
            "security: SecKeychainSearchCopyNext: The specified item could not be found in the keychain."
        ));
        assert!(!is_macos_keychain_not_found(
            Some(128),
            "security: SecKeychainItemCopyContent: User interaction is not allowed."
        ));
        assert!(!is_macos_keychain_not_found(Some(36), "Keychain is locked."));
        assert!(!is_macos_keychain_not_found(None, ""));
    }

    #[test]
    fn test_save_and_load_encrypted_with_key_provider_roundtrip_and_permissions() {
        let mut nonce = [0u8; 4];
        let _ = getrandom::getrandom(&mut nonce);
        let temp_dir = std::env::temp_dir().join(format!(
            "exif_map_ocr_roundtrip_{}_{:02x}{:02x}{:02x}{:02x}",
            std::process::id(),
            nonce[0],
            nonce[1],
            nonce[2],
            nonce[3]
        ));
        fs::create_dir_all(&temp_dir).unwrap();
        let img_path = temp_dir.join("cccd_sample.jpg");
        fs::write(&img_path, b"fake_image_bytes").unwrap();
        let cache_file = temp_dir.join("private_dir").join("ocr_cache.enc");

        let good_provider = StaticKeyProvider([0x5Au8; 32]);
        let bad_provider = StaticKeyProvider([0xA5u8; 32]);

        let mut cache = OcrCache::default();
        cache.insert(&img_path, "CCCD 001099012345 — Bí mật".to_string());
        cache
            .save_encrypted_with_provider(&cache_file, &good_provider)
            .expect("Lưu tệp cache mã hóa phải thành công");

        // Không được chứa bất kỳ chuỗi plaintext nào trên đĩa
        let raw_disk = fs::read(&cache_file).unwrap();
        assert!(!raw_disk.windows(b"001099012345".len()).any(|w| w == b"001099012345"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = fs::metadata(&cache_file).unwrap().permissions().mode() & 0o777;
            let dir_mode = fs::metadata(cache_file.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(file_mode, 0o600, "Tệp cache OCR phải có quyền 0600");
            assert_eq!(dir_mode, 0o700, "Thư mục cache OCR phải có quyền 0700");
        }

        // Nạp lại đúng khóa -> khớp 100%
        let loaded = OcrCache::load_encrypted_with_provider(&cache_file, &good_provider)
            .expect("Đọc lại cache bằng đúng khóa phải thành công");
        assert_eq!(
            loaded.get_valid(&img_path).as_deref(),
            Some("CCCD 001099012345 — Bí mật")
        );

        // Nạp sai khóa -> phải báo lỗi
        assert!(OcrCache::load_encrypted_with_provider(&cache_file, &bad_provider).is_err());

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_try_load_or_backup_preserves_corrupt_file_and_does_not_touch_on_key_error() {
        let mut nonce = [0u8; 4];
        let _ = getrandom::getrandom(&mut nonce);
        let temp_dir = std::env::temp_dir().join(format!(
            "exif_map_ocr_backup_{}_{:02x}{:02x}{:02x}{:02x}",
            std::process::id(),
            nonce[0],
            nonce[1],
            nonce[2],
            nonce[3]
        ));
        fs::create_dir_all(&temp_dir).unwrap();
        let cache_file = temp_dir.join("ocr_cache.enc");
        fs::write(&cache_file, b"EXIFMAP_OCR1corrupted_ciphertext_payload").unwrap();

        // 1. Lỗi khóa (ví dụ người dùng bấm Deny Keychain) -> trả Err và giữ nguyên tệp gốc
        assert!(OcrCache::try_load_or_backup(&cache_file, &FailingKeyProvider).is_err());
        assert!(cache_file.exists(), "Không được động vào tệp cache khi chưa lấy được khóa");

        // 2. Lấy khóa thành công nhưng tệp hỏng -> sao lưu sang .bak và trả về cache mới sạch
        let good_provider = StaticKeyProvider([0x33u8; 32]);
        let (fresh, bak_opt) = OcrCache::try_load_or_backup(&cache_file, &good_provider)
            .expect("Sao lưu tệp hỏng và khởi tạo cache mới phải thành công");
        assert_eq!(fresh.len(), 0);
        let bak_path = bak_opt.expect("Phải trả về đường dẫn tệp .bak đã sao lưu");
        assert!(bak_path.exists(), "Tệp sao lưu .bak phải tồn tại");
        assert!(!cache_file.exists(), "Tệp gốc hỏng đã được đổi tên sang .bak");

        let _ = fs::remove_dir_all(&temp_dir);
    }
}
