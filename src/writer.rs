use exif::Reader as ExifReader;
use little_exif::exif_tag::ExifTag;
use little_exif::metadata::Metadata;
use little_exif::rational::uR64;
use serde::Deserialize;
use std::fs::{self, File};
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::process::Command;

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
        fs::create_dir_all(parent)
            .map_err(|e| format!("Không thể tạo thư mục lưu bản sao: {e}"))?;
    }

    fs::copy(src_path, &dst_path).map_err(|e| format!("Không thể sao chép tệp ảnh gốc: {e}"))?;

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

    Ok(dst_path)
}

/// Kiểm tra hậu xử lý: đọc lại bản sao sạch bằng `kamadak-exif` (xác nhận 0 thẻ EXIF)
/// và quét chữ ký XMP/IPTC (`http://ns.adobe.com/xap/`, `<x:xmpmeta`, `Photoshop 3.0`)
/// đối với JPEG/PNG/WebP để đảm bảo không sót metadata ẩn.
pub fn verify_no_exif(path: &Path) -> Result<(), String> {
    let file =
        File::open(path).map_err(|e| format!("Không thể mở bản sao sạch để kiểm tra EXIF: {e}"))?;
    let mut reader = BufReader::new(file);
    if let Ok(exif_data) = ExifReader::new().read_from_container(&mut reader) {
        if let Some(first) = exif_data.fields().next() {
            return Err(format!(
                "Kiểm tra hậu xử lý thất bại: vẫn còn thẻ EXIF ({}) trong bản sao sạch.",
                first.tag
            ));
        }
    }

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    if matches!(ext.as_str(), "jpg" | "jpeg" | "png" | "webp") {
        let bytes = fs::read(path)
            .map_err(|e| format!("Không thể đọc bản sao sạch để kiểm tra XMP/IPTC: {e}"))?;
        let forbidden: &[&[u8]] = &[
            b"http://ns.adobe.com/xap/",
            b"<x:xmpmeta",
            b"Photoshop 3.0",
        ];
        for sig in forbidden {
            if bytes.windows(sig.len()).any(|win| win == *sig) {
                return Err(format!(
                    "Kiểm tra hậu xử lý thất bại: vẫn còn dấu vết metadata '{}' trong bản sao sạch.",
                    String::from_utf8_lossy(sig)
                ));
            }
        }
    }
    Ok(())
}

/// Thử gọi `exiftool -all= -overwrite_original` lên bản sao (nếu máy có cài exiftool).
fn try_strip_with_exiftool(dst_path: &Path) -> bool {
    Command::new("exiftool")
        .args(["-all=", "-overwrite_original"])
        .arg(dst_path)
        .output()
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
        fs::create_dir_all(parent)
            .map_err(|e| format!("Không thể tạo thư mục lưu bản sao sạch: {e}"))?;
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
            fs::write(&dst_path, cleaned)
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
            fs::write(&dst_path, cleaned)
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
                fs::write(&dst_path, cleaned)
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
            if try_strip_with_exiftool(&dst_path) {
                StripResult {
                    path: dst_path.clone(),
                    method: "exiftool".to_string(),
                    warning: None,
                }
            } else {
                if let Err(err) = Metadata::new().write_to_file(&dst_path) {
                    let _ = fs::remove_file(&dst_path);
                    return Err(format!("Lỗi xóa EXIF bằng little_exif: {err}"));
                }
                StripResult {
                    path: dst_path.clone(),
                    method: "little_exif".to_string(),
                    warning: Some(
                        "Máy chưa cài exiftool; đã dùng little_exif nên XMP/IPTC/MakerNote trên HEIC/TIFF/AVIF có thể chưa xóa hết. Với ảnh nhạy cảm, hãy bật 'Xóa tuyệt đối (Re-encode)' hoặc cài exiftool.".to_string(),
                    ),
                }
            }
        }
    };

    if let Err(err) = verify_no_exif(&result.path) {
        let _ = fs::remove_file(&result.path);
        return Err(err);
    }

    Ok(result)
}

/// Xóa metadata JPEG không nén lại theo hướng WHITELIST (mặc định giữ ICC_PROFILE để không lệch màu).
pub fn strip_jpeg_metadata(bytes: &[u8]) -> Result<Vec<u8>, String> {
    strip_jpeg_metadata_with_options(bytes, true)
}

/// Xóa metadata JPEG theo hướng WHITELIST:
/// - Giữ: SOI, APP0 (JFIF), APP14 (Adobe CMYK/YCCK), APP2 ICC_PROFILE (nếu `keep_icc == true`),
///   các marker cấu trúc ảnh (DQT, DHT, DAC, SOF0..SOF15, DRI, DNL, DHP, EXP, SOS, RST0..7, EOI).
/// - Bỏ: mọi APPn khác (APP1, APP2 MPF/khác, APP3..APP13, APP15), COM, và mọi dữ liệu thừa sau EOI.
/// - Duyệt chính xác luồng dữ liệu nén sau mỗi SOS (hỗ trợ cả JPEG Progressive nhiều SOS).
pub fn strip_jpeg_metadata_with_options(bytes: &[u8], keep_icc: bool) -> Result<Vec<u8>, String> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return Err("Tệp JPEG không hợp lệ (thiếu header SOI 0xFFD8).".to_string());
    }

    let mut out = Vec::with_capacity(bytes.len());
    out.extend_from_slice(&[0xFF, 0xD8]);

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

        let keep = match marker {
            0xE0 | 0xEE => true,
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
    while candidate.exists() {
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

pub fn copy_file_to_clipboard(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Err("Không tìm thấy tệp ảnh để sao chép vào clipboard.".to_string());
    }
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());

    #[cfg(target_os = "macos")]
    {
        let escaped = canonical
            .to_string_lossy()
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        let script = format!("set the clipboard to (POSIX file \"{escaped}\")");
        let output = Command::new("osascript")
            .arg("-e")
            .arg(&script)
            .output()
            .map_err(|e| format!("Không thể chạy osascript: {e}"))?;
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
        let escaped = clean.replace('\'', "''");
        let ps_cmd = format!("Set-Clipboard -LiteralPath '{escaped}'");
        let output = Command::new("powershell")
            .args(["-NoProfile", "-STA", "-Command", &ps_cmd])
            .output()
            .map_err(|e| format!("Không thể chạy PowerShell Set-Clipboard: {e}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!("Lỗi sao chép clipboard Windows: {}", stderr.trim()));
        }
        return Ok(());
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        use std::io::Write;
        use std::process::Stdio;
        let uri = format!("file://{}\n", canonical.to_string_lossy());
        let candidates: &[(&str, &[&str])] = &[
            ("wl-copy", &["--type", "text/uri-list"]),
            ("xclip", &["-selection", "clipboard", "-t", "text/uri-list"]),
        ];
        for (bin, args) in candidates {
            if let Ok(mut child) = Command::new(bin)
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
        jpeg.extend_from_slice(&make_jpeg_seg(0xE0, b"JFIF\0\x01\x01"));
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
}
