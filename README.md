# Exif_Map

Ứng dụng **Rust local server ([`axum`](https://docs.rs/axum/latest/axum/)) + Web UI bản đồ tràn viền** giúp quản lý thư viện ảnh EXIF & video theo nguyên tắc **không sửa file gốc** (mọi bản sửa, xóa metadata hay che mờ đều lưu sang bản sao mới), nhận diện chữ trong ảnh bằng **OCR gốc của hệ điều hành (có cache)**, tự động gom cụm ảnh theo tọa độ GPS kiểu Apple Photos và xuất dữ liệu **GeoJSON (RFC 7946)**.

![Giao diện bản đồ Exif_Map](assets/demo.jpg)

![Chi tiết EXIF metadata và vị trí trên bản đồ vệ tinh](assets/demo_exif_detail.jpg)

## Tính năng chính

* **Bản đồ tràn viền kiểu Apple Photos:** Hiển thị ảnh dưới dạng ghim vuông bo góc viền trắng có mũi nhọn; các ảnh gần nhau tự động gom cụm kèm bộ đếm số lượng ảnh và tách cụm mượt mà khi phóng to.
* **OCR gốc hệ điều hành + Cache 2 chế độ an toàn riêng tư (v0.7.5):** Nhận diện chữ trong ảnh trực tiếp trên máy (macOS **Apple Vision `vi-VN` + `en-US`**, Windows **`Windows.Media.Ocr`**, Linux **Tesseract**):
  1. **Mặc định — Chỉ lưu trên RAM (Zero-disk):** Không ghi bất kỳ chữ nhạy cảm nào ra ổ cứng; tắt server là sạch 100%. *(Đánh đổi: mỗi lần mở lại sẽ phải chạy OCR lại từ đầu — với Apple Vision trên thư mục nhiều ảnh có thể mất vài phút; tích ô **Lưu cache OCR mã hóa** ngay dưới nút **OCR** trong bảng bên trái hoặc chạy với `--persist-ocr-cache` nếu muốn giữ lại).*
  2. **Tùy chọn — Lưu đĩa mã hóa AEAD (`--persist-ocr-cache` hoặc bật ngay trên Web UI):** Mã hóa bằng **ChaCha20-Poly1305** (nonce ngẫu nhiên mới mỗi lần ghi, **lưu định kỳ mỗi 25 ảnh mới hoặc mỗi 5 giây** để vừa không mất tiến độ vừa tránh ghi đè quá dày trên thư mục lớn), lưu ở thư mục Cache chuẩn hệ điều hành (`~/Library/Caches/exif_map/ocr_cache.enc`, quyền `0700`/`0600`; đổi được bằng `EXIF_MAP_OCR_CACHE_DIR`). Khi tắt lưu đĩa sẽ hỏi xóa luôn tệp cũ trên ổ cứng (hoặc báo rõ nếu giữ lại); nút **Xóa cache** xóa sạch cả RAM, danh sách ảnh đang mở, dừng ngay đợt OCR đang chạy và xóa tệp trên đĩa.
* **Tìm kiếm nội dung chữ trong ảnh (hỗ trợ không dấu tiếng Việt):** Nhập `"nội dung A"` hoặc `"noi dung a"` vào ô tìm kiếm để lọc ngay những ảnh chứa chữ tương ứng và cập nhật đồng bộ các ghim trên bản đồ.
* **Không sửa file gốc (Non-destructive):** Ngăn kéo kính mờ thu gọn được ở cạnh trái hỗ trợ xem dạng lưới/danh sách, lọc theo trạng thái GPS (`Tất cả`, `Có GPS`, `Không GPS`, `Đã chọn`, `Có chữ OCR`), lọc theo mẫu máy ảnh và sắp xếp theo thời gian chụp. Không bao giờ sửa đổi, di chuyển hay xóa tệp ảnh/video gốc.
* **Kéo thả trực tiếp:** Kéo thả từng ảnh hoặc cả thư mục (bao gồm thư mục con) vào ngăn kéo hoặc thả thẳng lên bất kỳ vị trí nào trên bản đồ.
* **Đa định dạng ảnh:** Hỗ trợ JPEG, TIFF, HEIC/HEIF, PNG, WebP, AVIF thông qua [`kamadak-exif`](https://docs.rs/kamadak-exif).
* **Nhập / Sửa EXIF xuất bản sao mới ([`little_exif`](https://crates.io/crates/little_exif)):** Chỉnh sửa tọa độ GPS (nhập tay hoặc **chấm trực tiếp trên bản đồ**), độ cao, ngày giờ chụp (`DateTimeOriginal`), hãng và mẫu máy (`Make`, `Model`) rồi lưu thành bản sao mới trong thư mục `exif_map_edited/` — giữ nguyên 100% ảnh gốc.
* **Xóa sạch EXIF (1 ảnh & hàng loạt) xuất bản sao sạch:** Xuất bản sao vào `exif_map_clean/` theo 3 lớp an toàn (giữ nguyên 100% ảnh gốc):
  1. **Tự động ưu tiên `exiftool -all=`** (nếu máy có cài [`exiftool`](https://exiftool.org/)) để xóa triệt để EXIF/XMP/IPTC/MakerNote trên mọi định dạng, đặc biệt là ảnh iPhone **HEIC/HEIF**, **TIFF**, **AVIF**.
  2. **Bộ cắt Whitelist lossless thuần Rust/JS** cho **JPEG** (chỉ giữ marker hiển thị, cắt APP lạ, MPF, COM và dữ liệu thừa sau EOI), **PNG** (kiểm tra CRC, giữ APNG, cắt C2PA/chunk lạ và dữ liệu thừa sau IEND) và **WebP** (chunk RIFF `EXIF`/`XMP ` + xóa cờ `VP8X`) — không nén lại pixel. Hậu kiểm bắt buộc bằng `verify_no_exif` (kiểm tra cả chữ ký XMP/IPTC trên cả HEIC/TIFF/AVIF).
  3. **Chế độ Xóa tuyệt đối (Re-encode)** tích hợp sẵn ngay trên giao diện: vẽ lại pixel thuần (chấp nhận nén nhẹ) để đảm bảo sạch 100% không còn bất kỳ byte metadata ẩn nào cho ảnh nhạy cảm (với HEIC trên macOS, dùng Safari nếu không cài `exiftool`).
* **Xóa sạch Metadata Video (Lossless — v0.6.0):** Hỗ trợ MP4, MOV, M4V, MKV, WebM, AVI, 3GP — giữ nguyên 100% video gốc và lưu bản sao sạch vào `exif_map_clean/`:
  1. **Trực tiếp trên trình duyệt (MP4/MOV/M4V/3GP):** Kéo thả để soi nhanh GPS/ngày quay/hộp metadata (`udta`, `meta`, `uuid`, `XMP_`, `©xyz`) bằng `file.slice()` và xóa sạch lossless tại chỗ (chuyển hộp metadata thành hộp `free` toàn byte `0`, đặt `creation_time`/`modification_time` về `0`, giữ nguyên offset `stco`/`co64` không nén lại khung hình).
  2. **Qua Server Rust cục bộ (không giới hạn dung lượng GB):** Ưu tiên `ffmpeg` remux lossless (`-map 0:v? -map 0:a? -map 0:s? -map_metadata -1 -map_chapters -1 -fflags +bitexact -c copy`) cắt sạch cả track ẩn (`tmcd`, `gpmd`) trên mọi định dạng; tự động fallback sang bộ xử lý ISO-BMFF thuần Rust cho MP4/MOV/M4V/3GP nếu chưa cài `ffmpeg`.
* **Che mờ Video theo từng khung hình hoặc từng X giây (v0.7.0):** Kéo trực tiếp khung che lên video với 3 kiểu che an toàn (**Mosaic chống đọc ngược**, **Che đặc 100%**, **Mờ mịn**):
  1. **Điều khiển bước nhảy tiện lợi:** Chuyển đổi nhanh giữa chế độ **Từng khung hình** (`24/30/60 fps`, phím `←`/`→`) và **Từng X giây** (chọn nhanh `0.5s`, `1s`, `2s`, `5s` hoặc nhập số giây `X` tùy ý).
  2. **Bám vật thể di chuyển (Keyframe):** Di chuyển/đổi cỡ khung tại mốc thời gian mới sẽ tự chốt Keyframe và nội suy mượt giữa các mốc; nút **Nhân đôi → Bước sau** (phím `D`) giúp che liên tiếp cực nhanh.
  3. **Xuất 2 chế độ (giữ nguyên video gốc):** Xuất trực tiếp ngoại tuyến ngay trên trình duyệt (không cần `ffmpeg`), hoặc xuất MP4 H.264 giữ nguyên âm thanh gốc (`-c:a copy`) vào `exif_map_edited/` qua Server Rust + `ffmpeg`, kèm tùy chọn xóa luôn metadata GPS/thiết bị.
* **Đặt tên tệp tùy chỉnh, Copy ảnh kèm EXIF & Che mờ Pixel (Mosaic):** Đặt tên tệp tùy ý trước khi tải/lưu bản sao, sao chép tệp ảnh giữ nguyên 100% EXIF vào clipboard hệ điều hành (macOS/Windows/Linux) và vẽ hiệu ứng che mờ ô vuông (cọ tự do hoặc khung chữ nhật, chỉnh kích thước ô pixel, hoàn tác, tùy chọn giữ/xóa EXIF).
* **Xuất chuẩn GeoJSON (RFC 7946):** Xem trước mã JSON, sao chép nhanh hoặc tải tệp `exif_map.geojson` theo đúng thứ tự tọa độ `[kinh_độ, vĩ_độ]` (kèm `độ_cao` và `ocr_text` nếu có).

## Lưu ý đóng gói & biên dịch (v0.7.5)

* Tên package trong `Cargo.toml` đã chuẩn hóa theo quy ước Rust thành `exif_map`, nên file biên dịch bản release sẽ là `target/release/exif_map` (thay vì `Exif_Map`).
* Khi đẩy dự án lên Git, nên dùng `git` trên terminal (tránh dùng nút *Add files via upload* trên web GitHub vì Finder trên macOS mặc định ẩn tệp chấm `.gitignore`), chạy `cargo test` để tạo `Cargo.lock` và **commit kèm cả `.gitignore` lẫn `Cargo.lock`** để đảm bảo build tái lập và không đẩy nhầm `target/` hay ảnh bản sao.

## Yêu cầu hệ thống

* **Rust & Cargo:** Phiên bản `1.75` trở lên (yêu cầu của `axum 0.8`).
* **OCR hệ điều hành:**
  * **macOS:** Có sẵn Apple Vision + `swift` (cài Xcode Command Line Tools nếu chưa có: `xcode-select --install`).
  * **Windows:** Windows 10/11 có sẵn `Windows.Media.Ocr` qua PowerShell.
  * **Linux:** Cài `tesseract-ocr` và gói ngôn ngữ tiếng Việt (`sudo apt install tesseract-ocr tesseract-ocr-vie`).
* **Video lossless đa định dạng (tùy chọn, khuyên dùng):** Cài `ffmpeg` (`brew install ffmpeg` trên macOS) để hỗ trợ thêm MKV/WebM/AVI và cắt bỏ hoàn toàn track dữ liệu phụ (`tmcd`, `gpmd`). Nếu chưa cài, ứng dụng vẫn xóa sạch lossless MP4/MOV/M4V/3GP bằng bộ xử lý thuần Rust/JS tích hợp sẵn.
* **Trình duyệt hiện đại:** Chrome, Edge, Safari hoặc Firefox.

## Cấu trúc dự án

```text
Exif_Map/
├── .gitignore        # Chặn commit nhầm cache OCR, /target và thư mục bản sao đầu ra
├── Cargo.toml        # Khai báo package exif_map (v0.7.5, binary release: target/release/exif_map) và các crate phụ thuộc
├── README.md         # Tài liệu hướng dẫn chi tiết
├── assets/
│   ├── demo.jpg              # Ảnh minh họa giao diện bản đồ tổng quan Exif_Map
│   └── demo_exif_detail.jpg  # Ảnh demo thực tế xem chi tiết EXIF trên nền vệ tinh
├── src/
│   ├── main.rs       # Máy chủ cục bộ Axum (không sửa file gốc), middleware bảo mật, API ảnh/video/OCR + CLI
│   ├── ocr.rs        # Module OCR gốc hệ điều hành (macOS Vision / Windows WinRT qua env var / Linux Tesseract) + cache AEAD ChaCha20-Poly1305
│   └── writer.rs     # Module ghi/xóa EXIF Whitelist, xóa metadata & che mờ video, copy clipboard
└── web/
    ├── index.html    # Giao diện Web UI tự lưu trữ (nhúng vào binary bằng include_str!)
    └── vendor/       # Thư viện offline cục bộ (tailwind.js, leaflet.js, leaflet.css, lucide.min.js)
```

## Cài đặt & Cách chạy

### 1. Chạy chế độ Web UI (mặc định)

Mở terminal trong thư mục `Exif_Map/` và chạy:

```bash
cargo run
```

Mở trình duyệt tại `http://127.0.0.1:3030` (hoặc đổi cổng bằng `cargo run -- --serve 8080`). Trong thanh quản lý bên trái:
1. Nhập đường dẫn thư mục ảnh trên máy (ví dụ `/Users/ban/Pictures/Travel`) rồi bấm **Quét**.
2. Bấm **OCR** để chạy nhận diện chữ nền. Mặc định kết quả chỉ giữ trên **RAM** (tắt server sẽ xóa sạch và lần sau phải OCR lại). Nếu muốn giữ lại giữa các lần mở, tích ô **Lưu cache OCR mã hóa** ngay dưới nút **OCR** hoặc khởi chạy với `cargo run -- --persist-ocr-cache`.
3. Gõ từ khóa cần tìm (có dấu hoặc không dấu) vào ô tìm kiếm để lọc ảnh và ghim bản đồ.

### 2. Chạy chế độ dòng lệnh (CLI)

Quét toàn bộ thư mục ảnh và xuất GeoJSON:

```bash
cargo run -- ./photos map.geojson
```

Quét thư mục ảnh và **chỉ xuất những ảnh có chứa chữ `"nội dung A"`** (tự động dùng OCR cache):

```bash
cargo run -- ./photos filtered.geojson --ocr "nội dung A"
```

### 3. Biên dịch bản tối ưu (Release) & Chạy test

```bash
cargo build --release
cargo test
```

## API của Rust Local Server

| Method | Endpoint | Mô tả |
| :--- | :--- | :--- |
| `GET` | `/` | Trả về giao diện Web UI (`web/index.html`). |
| `POST` | `/api/scan` | Nhận JSON `{ "folder": "/duong/dan" }`, quét EXIF (không sửa file gốc), nạp OCR từ cache và trả header `X-Exif-Map-Exiftool`. |
| `POST` | `/api/ocr/start` | Khởi chạy tác vụ nền quét OCR hệ điều hành cho toàn bộ ảnh chưa có trong cache (tự lưu định kỳ mỗi 25 ảnh hoặc 5 giây khi bật lưu đĩa mã hóa). |
| `GET` | `/api/ocr/status` | Trả về tiến độ quét OCR (`done`, `total`, `fromCache`, `errors`) kèm danh sách ảnh đã cập nhật `ocrText`. |
| `GET` | `/api/ocr/cache/status` | Trả về trạng thái chế độ cache OCR hiện tại (`memory` / `encrypted_disk`), số mục đã lưu, cờ `diskFileExists`, đường dẫn và phát hiện file cache cũ. |
| `POST` | `/api/ocr/cache/mode` | Bật/tắt chế độ lưu đĩa mã hóa AEAD (`{ "persist": true|false, "removeDisk": true|false }`, yêu cầu `X-Exif-Map-Token`). |
| `POST` | `/api/ocr/cache/clear` | Xóa sạch cache OCR trên RAM, xóa `ocrText` trong danh sách ảnh, reset tiến độ, dừng ngay đợt OCR đang chạy và xóa `ocr_cache.enc` (tùy chọn `removeLegacy: true`). |
| `GET` | `/api/search?q=...` | Tìm kiếm ảnh theo tên, máy ảnh hoặc chữ OCR (hỗ trợ tiếng Việt không dấu). |
| `GET` | `/api/photos` | Trả về danh sách ảnh trong phiên hiện tại. |
| `GET` | `/api/photo/{id}` | Trả về nội dung tệp ảnh theo `id` đã lập chỉ mục (chặn truy cập đường dẫn tùy ý). |
| `POST` | `/api/photo/{id}/metadata` | Ghi EXIF mới (GPS, độ cao, timeline, Make/Model, tùy chọn `outputName`) bằng `little_exif` vào bản sao mới trong `exif_map_edited/` (không sửa file gốc). |
| `POST` | `/api/photo/{id}/strip?filename=...` | Xóa sạch EXIF của 1 ảnh (ưu tiên `exiftool -all=`, fallback lossless JPEG/PNG/WebP hoặc `little_exif` kèm cảnh báo) và lưu bản sao vào `exif_map_clean/`. |
| `POST` | `/api/photos/strip-batch` | Nhận JSON `{ "ids": [...] }`, xóa sạch EXIF hàng loạt vào `exif_map_clean/` và trả về số lượng cảnh báo nếu có. |
| `GET` | `/api/photo/{id}/download?filename=...` | Tải tệp ảnh về máy (hỗ trợ đặt tên tệp tùy chỉnh qua tham số `filename`). |
| `POST` | `/api/photo/{id}/copy-clipboard` | Sao chép trực tiếp tệp ảnh (giữ nguyên 100% EXIF/GPS) vào clipboard hệ điều hành để dán nhanh bằng `Cmd+V` / `Ctrl+V`. |
| `POST` | `/api/clipboard/copy-file?filename=...` | Nhận bytes ảnh nguyên bản từ trình duyệt và sao chép tệp vào clipboard hệ điều hành giữ nguyên 100% metadata. |
| `GET` | `/api/geojson` | Xuất toàn bộ ảnh có GPS trong phiên dưới dạng GeoJSON `FeatureCollection`. |
| `POST` | `/api/video/inspect` | Nhận JSON `{ "path": "/duong/dan/clip.mov" }`, soi nhanh GPS, ngày quay, hộp metadata và track ẩn của video (không sửa file gốc). |
| `POST` | `/api/video/censor` | Nhận JSON `{ "path", "regions", "stripMetadata", "customName" }`, dựng bộ lọc FFmpeg che mờ (Mosaic/Che đặc/Mờ mịn + nội suy Keyframe) xuất bản sao MP4 vào `exif_map_edited/` (giữ nguyên video gốc). |
| `POST` | `/api/video/strip` | Nhận JSON `{ "path": "/duong/dan", "customName": "..." }`, xóa sạch metadata cho 1 video hoặc cả thư mục video (ưu tiên `ffmpeg` lossless, fallback thuần Rust MP4/MOV) và lưu bản sao vào `exif_map_clean/`. |
| `GET` | `/api/video/{id}/download?filename=...` | Tải bản sao video sạch về máy. |
| `POST` | `/api/video/{id}/copy-clipboard` | Sao chép trực tiếp tệp video sạch vào clipboard hệ điều hành để dán nhanh bằng `Cmd+V` / `Ctrl+V`. |

## Ví dụ đầu ra GeoJSON

```json
{
  "type": "FeatureCollection",
  "features": [
    {
      "type": "Feature",
      "geometry": {
        "type": "Point",
        "coordinates": [105.8525, 21.02889, 15.9]
      },
      "properties": {
        "filename": "hoan_kiem_hoang_hon.jpg",
        "path": "sample_album/hanoi/hoan_kiem_hoang_hon.jpg",
        "datetime": "2026-10-15 17:42:10",
        "camera_make": "NIKON CORPORATION",
        "camera_model": "Nikon Z6 II",
        "altitude": 15.9,
        "ocr_text": "Hồ Hoàn Kiếm — Tháp Rùa Hà Nội"
      }
    }
  ]
}
```

## Lưu ý

* **Bảo mật cục bộ & Không phụ thuộc CDN:** Toàn bộ thư viện giao diện (Tailwind, Leaflet, Lucide) được đóng gói sẵn trong `web/vendor/` và nhúng trực tiếp vào binary Rust (không tải script hay font từ bên thứ ba). Máy chủ áp dụng `Content-Security-Policy` kèm `nonce` ngẫu nhiên, kiểm tra `Host`/`Origin`/`Sec-Fetch-Site` và xác thực `X-Exif-Map-Token` 256-bit cho mọi API ghi/quét.
* **Mặc định Xóa tuyệt đối (Re-encode):** Tùy chọn **Xóa tuyệt đối (Re-encode)** được bật sẵn để vẽ lại pixel thuần (sạch 100% EXIF/XMP/IPTC/MakerNote cho ảnh nhạy cảm); bạn có thể bỏ tích nếu muốn xuất bản sao lossless không nén lại.
* **An toàn dữ liệu:** Ứng dụng không bao giờ sửa hay xóa ảnh/video gốc; mọi bản sửa metadata, xóa EXIF hay che mờ đều lưu sang bản sao mới trong `exif_map_edited/` hoặc `exif_map_clean/`.
* **Bảo mật & Giới hạn của Cache OCR (Threat Model):**
  * **Mặc định chỉ lưu RAM:** Không ghi bất kỳ nội dung OCR nào ra ổ cứng. Đánh đổi là mỗi lần tắt mở lại server sẽ phải OCR lại từ đầu (nhất là Apple Vision trên macOS chạy khá chậm với nhiều ảnh). Để giữ lại cache giữa các lần mở, bật công tắc **Lưu cache OCR mã hóa** ngay dưới nút **OCR** trong bảng bên trái hoặc chạy với cờ `--persist-ocr-cache`.
  * **Phạm vi bảo vệ của chế độ Lưu đĩa mã hóa (AEAD ChaCha20-Poly1305):** Giúp bảo vệ nội dung chữ nhạy cảm khi sao lưu ổ cứng (Time Machine / cloud backup), tránh đẩy nhầm lên Git/thư mục dự án, và chặn các tài khoản khác trên cùng máy đọc file (quyền `0700`/`0600`). Tuy nhiên, **mã hóa này KHÔNG chống được phần mềm độc hại đang chạy dưới chính tài khoản người dùng của bạn** — vì trên macOS tiến trình cùng user gọi `/usr/bin/security` vẫn có thể đọc lại khóa từ Keychain mà không bị hỏi, trên Windows tiến trình cùng user gọi được DPAPI `CurrentUser`, và trên Linux khóa nằm ở tệp `$XDG_DATA_HOME/exif_map/ocr_cache.key` quyền `0600`.
  * **Hành vi khi bấm "Xóa cache" hoặc tắt lưu đĩa:** Bấm **Xóa cache** sẽ xóa sạch cả cache RAM, chữ OCR trong danh sách ảnh/tìm kiếm, reset thanh tiến độ, dừng ngay đợt OCR đang chạy và xóa tệp `ocr_cache.enc`. Khi bỏ tích **Lưu cache OCR mã hóa**, giao diện sẽ hỏi bạn có muốn xóa luôn tệp `ocr_cache.enc` cũ trên đĩa hay giữ lại (và hiển thị nhãn cảnh báo rõ nếu còn tệp trên đĩa). Mục khóa trong Keychain/DPAPI vẫn được giữ lại (không chứa dữ liệu ảnh, giúp lần sau bật đỡ hỏi quyền lại); nếu muốn xóa hẳn trên macOS, chạy: `security delete-generic-password -s exif_map.ocr_cache -a default`.
  * **Lưu ý nền tảng về thư mục Cache:** Trên macOS, `~/Library/Caches/exif_map/` thuộc thư mục Cache nên hệ điều hành có quyền tự dọn khi ổ cứng sắp đầy (chỉ mất cache, không ảnh hưởng ảnh gốc). Trên Windows, thao tác ghi đè tệp cache dùng `remove_file` + `rename` nên không atomic tuyệt đối nếu máy mất điện đúng khoảnh khắc ghi đè (trên macOS/Linux là atomic hoàn toàn).
* **Ảnh bị mất EXIF:** Các ảnh gửi qua Zalo, Messenger, Facebook thường bị xóa EXIF nên sẽ hiển thị ở mục **Không GPS**, nhưng vẫn được quét OCR và tìm kiếm chữ bình thường.
* **Thứ tự tọa độ:** Chuẩn GeoJSON (RFC 7946) luôn đặt `[longitude, latitude]` (kinh độ trước, vĩ độ sau).
* **Cảnh báo quyền riêng tư với HEIC, TIFF, AVIF:** Nếu máy chưa cài `exiftool`, ứng dụng sẽ fallback sang `little_exif` cho các định dạng HEIC/HEIF, TIFF và AVIF — cách này có thể chưa xóa sạch hoàn toàn các trường nằm ngoài khối EXIF chuẩn như **XMP, IPTC hoặc MakerNote** (ứng dụng sẽ hiện cảnh báo màu vàng khi gặp trường hợp này). Với ảnh nhạy cảm, hãy **bật tùy chọn "Xóa tuyệt đối (Re-encode)"** ngay trên giao diện, hoặc cài sẵn `exiftool` (`brew install exiftool` trên macOS, `winget install OliverBetz.ExifTool` trên Windows, `sudo apt install libimage-exiftool-perl` trên Linux) để hệ thống tự động gọi `exiftool -all=` và kiểm tra lại trước khi chia sẻ.