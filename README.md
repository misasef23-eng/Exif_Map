# Exif_Map

Ứng dụng **Rust local server ([`axum`](https://docs.rs/axum/latest/axum/)) + Web UI bản đồ tràn viền** giúp quản lý thư viện ảnh EXIF & video theo nguyên tắc **không sửa file gốc** (mọi bản sửa, xóa metadata hay che mờ đều lưu sang bản sao mới), nhận diện chữ trong ảnh bằng **OCR gốc của hệ điều hành (có cache)**, tự động gom cụm ảnh theo tọa độ GPS kiểu Apple Photos và xuất dữ liệu **GeoJSON (RFC 7946)**.

![Giao diện bản đồ Exif_Map](assets/demo.jpg)

![Chi tiết EXIF metadata và vị trí trên bản đồ vệ tinh](assets/demo_exif_detail.jpg)

![Chi tiết EXIF, Cắt ảnh, Che mờ Pixel và Chế độ tối trên Exif_Map v0.8.0](assets/demo_v080_detail.jpg)

## Tính năng chính

* **Chế độ tối (Dark Mode), Cắt ảnh & Xem trước Trước/Sau:** Công tắc Sáng/Tối đồng bộ toàn giao diện; tab **Cắt ảnh** (khung tự do, `1:1`, `4:3`, `16:9`, `3:4`, `9:16`, xoay hướng, nhập px) kèm xem trước **Khung cắt / Sau khi cắt / Ảnh gốc** và **Sau che mờ / Ảnh gốc**. Mặc định **không giữ EXIF/GPS** khi xuất bản sao cắt ảnh, che mờ ảnh hoặc che mờ video.
* **Trình xem trước Video & Che mờ Video 3 bước:** Trình phát video nội tuyến tối giản với phím tắt kiểu YouTube (`Space`/`K`, `J`/`L` ±5s, `<`/`>` đổi tốc độ `0.25×–2×`, `M` tắt tiếng), xem trước **Video gốc / Sau xóa EXIF**, tự động đồng bộ video giữa tab **Xóa EXIF** và **Che mờ Video**, và quy trình che mờ 3 bước mặc định áp dụng **Cả video**.
* **Bản đồ tràn viền kiểu Apple Photos:** Hiển thị ảnh dưới dạng ghim vuông bo góc viền trắng có mũi nhọn; các ảnh gần nhau tự động gom cụm kèm bộ đếm số lượng ảnh và tách cụm mượt mà khi phóng to.
* **Thanh Mức độ an toàn trực quan & gọn gàng (v0.7.9):** Mặc định thu gọn thành thanh trạng thái 1 dòng kèm dải màu xanh/đỏ/xám để không che danh sách ảnh; bấm vào để mở checklist bằng ngôn ngữ dễ hiểu kèm nút thao tác nhanh 1 chạm (**Bật ngay** Xóa tuyệt đối, **Ngoại tuyến**, **Xóa đĩa**...). Tự động đồng bộ 3 trạng thái (**Xanh lá `✓`** = an toàn, **Đỏ `!`** = cần lưu ý, **Xám `?`** = chưa kết nối máy chủ để kiểm tra) ở bảng bên trái, cửa sổ chi tiết ảnh và công cụ Video.
* **Bản đồ nền đa lớp + Tùy chọn Ngoại tuyến 100% (v0.7.9):** Mặc định hiển thị bản đồ nền **Địa hình** (Esri `server.arcgisonline.com`) trực quan đẹp mắt; có sẵn nút **Ngoại tuyến** trên thanh bản đồ (và nút chuyển nhanh ngay trong bảng *Mức độ an toàn*) để tắt hoàn toàn việc gọi máy chủ bản đồ ngoài khi xử lý ảnh có tọa độ bí mật.
* **OCR gốc hệ điều hành + Nút Dừng mềm + Cache 2 chế độ an toàn riêng tư (v0.7.9):** Nhận diện chữ trong ảnh trực tiếp trên máy (macOS **Apple Vision `vi-VN` + `en-US`**, Windows **`Windows.Media.Ocr`**, Linux **Tesseract**):
  1. **Mặc định — Chỉ lưu trên RAM (Zero-disk):** Không ghi bất kỳ chữ nhạy cảm nào ra ổ cứng; tắt server là sạch 100%. *(Đánh đổi: mỗi lần mở lại sẽ phải chạy OCR lại từ đầu — với Apple Vision trên thư mục nhiều ảnh có thể mất vài phút; tích ô **Lưu cache OCR mã hóa** ngay dưới nút **OCR** trong bảng bên trái hoặc chạy với `--persist-ocr-cache` nếu muốn giữ lại).*
  2. **Tùy chọn — Lưu đĩa mã hóa AEAD (`--persist-ocr-cache` hoặc bật ngay trên Web UI):** Mã hóa bằng **ChaCha20-Poly1305** (nonce ngẫu nhiên mới mỗi lần ghi, **lưu định kỳ mỗi 25 ảnh mới hoặc mỗi 5 giây** để vừa không mất tiến độ vừa tránh ghi đè quá dày trên thư mục lớn), lưu ở thư mục Cache chuẩn hệ điều hành (`~/Library/Caches/exif_map/ocr_cache.enc`, quyền `0700`/`0600`; đổi được bằng `EXIF_MAP_OCR_CACHE_DIR`). Khi tắt lưu đĩa sẽ hỏi xóa luôn tệp cũ trên ổ cứng (hoặc báo rõ nếu giữ lại); nút **Dừng** (`POST /api/ocr/stop`) cho phép dừng mềm tác vụ OCR đang chạy mà **vẫn giữ nguyên** các ảnh đã nhận diện và cache; còn nút **Xóa cache** xóa sạch cả RAM, danh sách ảnh đang mở, dừng sau ảnh đang xử lý dở (kết quả dở dang bị hủy) và xóa tệp trên đĩa.
* **Tìm kiếm nội dung chữ trong ảnh (hỗ trợ không dấu tiếng Việt):** Nhập `"nội dung A"` hoặc `"noi dung a"` vào ô tìm kiếm để lọc ngay những ảnh chứa chữ tương ứng và cập nhật đồng bộ các ghim trên bản đồ.
* **Không sửa file gốc (Non-destructive):** Ngăn kéo kính mờ thu gọn được ở cạnh trái hỗ trợ xem dạng lưới/danh sách, lọc theo trạng thái GPS (`Tất cả`, `Có GPS`, `Không GPS`, `Đã chọn`, `Có chữ OCR`), lọc theo mẫu máy ảnh và sắp xếp theo thời gian chụp. Không bao giờ sửa đổi, di chuyển hay xóa tệp ảnh/video gốc.
* **Kéo thả trực tiếp:** Kéo thả từng ảnh hoặc cả thư mục (bao gồm thư mục con) vào ngăn kéo hoặc thả thẳng lên bất kỳ vị trí nào trên bản đồ.
* **Đa định dạng ảnh:** Hỗ trợ JPEG, TIFF, HEIC/HEIF, PNG, WebP, AVIF thông qua [`kamadak-exif`](https://docs.rs/kamadak-exif).
* **Nhập / Sửa EXIF xuất bản sao mới ([`little_exif`](https://crates.io/crates/little_exif)):** Chỉnh sửa tọa độ GPS (nhập tay hoặc **chấm trực tiếp trên bản đồ**), độ cao, ngày giờ chụp (`DateTimeOriginal`), hãng và mẫu máy (`Make`, `Model`) rồi lưu thành bản sao mới trong thư mục `exif_map_edited/` — giữ nguyên 100% ảnh gốc.
* **Xóa sạch EXIF (1 ảnh & hàng loạt) xuất bản sao sạch:** Xuất bản sao vào `exif_map_clean/` theo 3 lớp an toàn (giữ nguyên 100% ảnh gốc):
  1. **Tự động ưu tiên `exiftool -all=`** (nếu máy có cài [`exiftool`](https://exiftool.org/)) để xóa triệt để EXIF/XMP/IPTC/MakerNote trên mọi định dạng, đặc biệt là ảnh iPhone **HEIC/HEIF**, **TIFF**, **AVIF**.
  2. **Bộ cắt Whitelist lossless thuần Rust/JS** cho **JPEG** (chỉ giữ đúng 14 byte `APP0 JFIF` sạch không thumbnail, bỏ `JFXX`, kiểm tra đúng 12 byte `APP14 Adobe`, cắt `MPF`, `APP3..15`, `COM` và dữ liệu thừa sau `EOI`; giữ `ICC_PROFILE` mặc định để không lệch màu Display P3 và chỉ tạo mới duy nhất thẻ `Orientation` 32 byte khi ảnh gốc bị xoay để ảnh chụp dọc không bị lật ngang), **PNG** (kiểm tra CRC, giữ APNG, cắt C2PA/chunk lạ và dữ liệu thừa sau `IEND`) và **WebP** (chunk RIFF `EXIF`/`XMP ` + xóa cờ `VP8X`) — không nén lại pixel. Hậu kiểm bắt buộc bằng `verify_no_exif` (kiểm tra lại phân đoạn JPEG, hộp ISO-BMFF trên HEIC/AVIF và quét chữ ký XMP/IPTC).
  3. **Chế độ Xóa tuyệt đối (Re-encode)** tích hợp sẵn ngay trên giao diện: vẽ lại pixel thuần (chấp nhận nén nhẹ) để đảm bảo sạch 100% không còn bất kỳ byte metadata ẩn nào cho ảnh nhạy cảm (với HEIC trên macOS, dùng Safari nếu không cài `exiftool`).
* **Xóa sạch Metadata Video (Lossless — v0.6.0):** Hỗ trợ MP4, MOV, M4V, MKV, WebM, AVI, 3GP — giữ nguyên 100% video gốc và lưu bản sao sạch vào `exif_map_clean/`:
  1. **Trực tiếp trên trình duyệt (MP4/MOV/M4V/3GP):** Kéo thả để soi nhanh GPS/ngày quay/hộp metadata (`udta`, `meta`, `uuid`, `XMP_`, `©xyz`) bằng `file.slice()` và xóa sạch lossless tại chỗ (chuyển hộp metadata thành hộp `free` toàn byte `0`, đặt `creation_time`/`modification_time` về `0`, giữ nguyên offset `stco`/`co64` không nén lại khung hình).
  2. **Qua Server Rust cục bộ (streaming tải về từng chunk, fail-closed):** Ưu tiên `ffmpeg` remux lossless (`-map 0:v? -map 0:a? -map 0:s? -map_metadata -1 -map_chapters -1 -fflags +bitexact -c copy`) cắt sạch cả track ẩn (`tmcd`, `gpmd`, `mebx`) kèm hậu kiểm bắt buộc (`verify_video_clean`). Nhánh thuần Rust cho MP4/MOV/M4V/3GP sẽ **từ chối xuất (fail-closed)** nếu phát hiện còn track telemetry ẩn. *(Mặc định chạy copy lossless để giữ 100% chất lượng gốc và tức thì; khi cần ẩn danh tối đa để xóa luôn chữ ký encoder `x264`/gói SEI nằm sâu trong bitstream, có thể tick thêm tùy chọn nâng cao **Re-encode lại video** ngay trên giao diện — dùng `ffmpeg` `libx264` với `-x264-params write_sei=0` và `-bsf:v filter_units=remove_types=6`).* 
* **Che mờ Video theo từng khung hình hoặc từng X giây (v0.7.0):** Kéo trực tiếp khung che lên video với 3 kiểu che an toàn (**Mosaic chống đọc ngược**, **Che đặc 100%**, **Mờ mịn**):
  1. **Điều khiển bước nhảy tiện lợi:** Chuyển đổi nhanh giữa chế độ **Từng khung hình** (`24/30/60 fps`, phím `←`/`→`) và **Từng X giây** (chọn nhanh `0.5s`, `1s`, `2s`, `5s` hoặc nhập số giây `X` tùy ý).
  2. **Bám vật thể di chuyển (Keyframe):** Di chuyển/đổi cỡ khung tại mốc thời gian mới sẽ tự chốt Keyframe và nội suy mượt giữa các mốc; nút **Nhân đôi → Bước sau** (phím `D`) giúp che liên tiếp cực nhanh.
  3. **Xuất 2 chế độ (giữ nguyên video gốc):** Xuất trực tiếp ngoại tuyến ngay trên trình duyệt (không cần `ffmpeg`), hoặc xuất MP4 H.264 giữ nguyên âm thanh gốc (`-c:a copy`) vào `exif_map_edited/` qua Server Rust + `ffmpeg`, kèm tùy chọn xóa luôn metadata GPS/thiết bị.
* **Đặt tên tệp tùy chỉnh, Copy ảnh kèm EXIF & Che mờ Pixel (Mosaic):** Đặt tên tệp tùy ý trước khi tải/lưu bản sao, sao chép tệp ảnh giữ nguyên 100% EXIF vào clipboard hệ điều hành (macOS/Windows/Linux) và vẽ hiệu ứng che mờ ô vuông (cọ tự do hoặc khung chữ nhật, chỉnh kích thước ô pixel, hoàn tác, tùy chọn giữ/xóa EXIF).
* **Xuất chuẩn GeoJSON (RFC 7946):** Xem trước mã JSON, sao chép nhanh hoặc tải tệp `exif_map.geojson` theo đúng thứ tự tọa độ `[kinh_độ, vĩ_độ]` (kèm `độ_cao` và `ocr_text` nếu có).

## Lưu ý đóng gói & biên dịch (v0.8.9)

* Tên package trong `Cargo.toml` đã chuẩn hóa theo quy ước Rust thành `exif_map`, nên file biên dịch bản release sẽ là `target/release/exif_map` (thay vì `Exif_Map`).
* Khi đẩy dự án lên Git, nên dùng `git` trên terminal (tránh dùng nút *Add files via upload* trên web GitHub vì Finder trên macOS mặc định ẩn tệp chấm `.gitignore`), chạy `cargo test` để tạo `Cargo.lock` và **commit kèm cả `.gitignore` lẫn `Cargo.lock`** để đảm bảo build tái lập và không đẩy nhầm `target/` hay ảnh bản sao.

## Yêu cầu hệ thống

* **Rust & Cargo:** Phiên bản `1.88` trở lên (khuyến nghị dùng đúng phiên bản được pin trong `rust-toolchain.toml`).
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
├── .github/workflows/ci.yml  # GitHub Actions 3 HĐH (Ubuntu, macOS, Windows) chạy cargo check, clippy & cargo test
├── LICENSE           # Giấy phép mã nguồn mở MIT
├── Cargo.toml        # Khai báo package exif_map (v0.8.9, binary release: target/release/exif_map) và các crate phụ thuộc
├── README.md         # Tài liệu hướng dẫn chi tiết
├── assets/
│   ├── demo.jpg              # Ảnh minh họa giao diện bản đồ tổng quan Exif_Map
│   ├── demo_exif_detail.jpg  # Ảnh demo thực tế xem chi tiết EXIF trên nền vệ tinh
│   └── demo_v080_detail.jpg  # Ảnh demo giao diện v0.8.0 (xem EXIF, Cắt ảnh, Che mờ Pixel, công tắc Sáng/Tối)
├── src/
│   ├── main.rs       # Máy chủ cục bộ Axum (không sửa file gốc), middleware bảo mật, API ảnh/video/OCR + CLI
│   ├── ocr.rs        # Module OCR gốc hệ điều hành (macOS Vision / Windows WinRT qua env var / Linux Tesseract) + cache AEAD ChaCha20-Poly1305
│   └── writer.rs     # Module ghi/xóa EXIF Whitelist, xóa metadata & che mờ video, copy clipboard
└── web/
    ├── index.html    # Giao diện Web UI tự lưu trữ (nhúng vào binary bằng include_str!)
    └── vendor/       # Thư viện offline cục bộ (tailwind.js, leaflet.js, leaflet.css, lucide.min.js) + SHA256SUMS
```

## Cài đặt & Cách chạy

### 1. Chạy chế độ Web UI (mặc định)

Mở terminal trong thư mục `Exif_Map/` và chạy:

```bash
cargo run
```

Server sẽ tự mở trình duyệt mặc định kèm liên kết khởi chạy dùng một lần `http://127.0.0.1:3030/?boot=<mã_256_bit>` (truy cập trần `http://127.0.0.1:3030` sẽ bị chặn `403 Forbidden` để bảo vệ phiên trên máy dùng chung). Tùy chọn khởi chạy: `--serve <port>`, `--root <thu_muc_goc>` (khuyến nghị để giới hạn thư mục đầu vào được phép quét/xử lý; bản sao sạch vẫn ghi cạnh tệp gốc trong `exif_map_clean/` hoặc `exif_map_edited/`), `--no-open` (không tự mở trình duyệt), `--persist-ocr-cache`. Ở chế độ CLI: thêm `--include-path` hoặc `--include-ocr` nếu muốn kèm 2 trường này vào GeoJSON (mặc định bị ẩn để bảo vệ riêng tư). Trong thanh quản lý bên trái:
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
| `GET` | `/` | Trả về giao diện Web UI (`web/index.html`) sau khi xác thực mã `?boot=` dùng 1 lần (hiệu lực 120 giây; nhấn `Enter` trong Terminal để cấp lại mà không mất cache RAM) hoặc cookie UI; đồng thời cấp 2 cookie tách biệt: `exif_map_ui` (`HttpOnly; SameSite=Strict; Path=/; Max-Age=3600`) và `exif_map_session` (`HttpOnly; SameSite=Strict; Path=/api/; Max-Age=3600`). |
| `POST` | `/api/scan` | Nhận JSON `{ "folder": "/duong/dan" }`, quét EXIF có giới hạn tài nguyên (chống quá tải RAM/CPU, không sửa file gốc), nạp OCR từ cache và trả header `X-Exif-Map-Exiftool`, `X-Exif-Map-Scan-Truncated`, `X-Exif-Map-Scan-Max-Files`, `X-Exif-Map-Scan-Skipped-Oversize`. |
| `POST` | `/api/ocr/start` | Khởi chạy tác vụ nền quét OCR hệ điều hành tuần tự từng ảnh (tự lưu định kỳ mỗi 25 ảnh hoặc 5 giây khi bật lưu đĩa mã hóa). |
| `POST` | `/api/ocr/stop` | Dừng mềm tác vụ OCR đang chạy sau ảnh hiện tại mà **không** xóa các kết quả đã nhận diện hay cache RAM/đĩa. |
| `GET` | `/api/ocr/status` | Trả về tiến độ quét OCR (`running`, `stopped`, `done`, `total`, `fromCache`, `errors`) kèm danh sách ảnh đã cập nhật `ocrText`. |
| `GET` | `/api/capabilities` | Trả về trạng thái công cụ hệ thống (`exiftoolAvailable`, `ffmpegAvailable`, `exiftoolWarning`, `os`, `localOnly`, `rootScoped`) — yêu cầu `X-Exif-Map-Token`. |
| `POST` | `/api/capabilities/refresh` | Làm mới ngay trạng thái `exiftool` (yêu cầu `>= 12.24`) và `ffmpeg` mà không cần khởi động lại server. |
| `GET` | `/api/ocr/cache/status` | Trả về trạng thái chế độ cache OCR hiện tại (`memory` / `encrypted_disk`), số mục đã lưu, cờ `diskFileExists`, đường dẫn và phát hiện file cache cũ. |
| `POST` | `/api/ocr/cache/mode` | Bật/tắt chế độ lưu đĩa mã hóa AEAD (`{ "persist": true|false, "removeDisk": true|false }`, yêu cầu `X-Exif-Map-Token`). |
| `POST` | `/api/ocr/cache/clear` | Xóa sạch cache OCR trên RAM, xóa `ocrText` trong danh sách ảnh, reset tiến độ, dừng sau ảnh đang xử lý dở và xóa `ocr_cache.enc` (tùy chọn `removeLegacy: true`). |
| `GET` | `/api/search?q=...` | Tìm kiếm ảnh theo tên, máy ảnh hoặc chữ OCR (hỗ trợ tiếng Việt không dấu). |
| `GET` | `/api/photos` | Trả về danh sách ảnh trong phiên hiện tại. |
| `GET` | `/api/photo/{id}` | Trả về nội dung tệp ảnh theo `id` đã lập chỉ mục — yêu cầu cookie phiên `exif_map_session` (`HttpOnly; SameSite=Strict`) hoặc `X-Exif-Map-Token`. |
| `POST` | `/api/photo/{id}/metadata` | Ghi EXIF mới (GPS, độ cao, timeline, Make/Model, tùy chọn `outputName`) bằng `little_exif` vào bản sao mới trong `exif_map_edited/` (không sửa file gốc). |
| `POST` | `/api/photo/{id}/strip?filename=...` | Xóa sạch EXIF của 1 ảnh (ưu tiên `exiftool -all=`, fallback lossless JPEG/PNG/WebP hoặc `little_exif` kèm cảnh báo) và lưu bản sao vào `exif_map_clean/`. |
| `POST` | `/api/photos/strip-batch` | Nhận JSON `{ "ids": [...] }`, xóa sạch EXIF hàng loạt vào `exif_map_clean/` và trả về số lượng cảnh báo nếu có. |
| `GET` | `/api/photo/{id}/download?filename=...` | Tải tệp ảnh về máy theo luồng (streaming + RFC 5987, yêu cầu cookie phiên hoặc `X-Exif-Map-Token`). |
| `POST` | `/api/photo/{id}/copy-clipboard` | Sao chép trực tiếp tệp ảnh (giữ nguyên 100% EXIF/GPS) vào clipboard hệ điều hành để dán nhanh bằng `Cmd+V` / `Ctrl+V`. |
| `POST` | `/api/clipboard/copy-file?filename=...` | Nhận bytes ảnh nguyên bản từ trình duyệt và sao chép tệp vào clipboard hệ điều hành giữ nguyên 100% metadata. |
| `GET` | `/api/geojson` | Xuất toàn bộ ảnh có GPS trong phiên dưới dạng GeoJSON `FeatureCollection`. |
| `POST` | `/api/video/inspect` | Nhận JSON `{ "path": "/duong/dan/clip.mov" }`, soi nhanh GPS, ngày quay, hộp metadata và track ẩn của video (không sửa file gốc). |
| `POST` | `/api/video/censor` | Nhận JSON `{ "path", "regions", "stripMetadata", "customName" }`, dựng bộ lọc FFmpeg che mờ (Mosaic/Che đặc/Mờ mịn + nội suy Keyframe) xuất bản sao MP4 vào `exif_map_edited/` (giữ nguyên video gốc). |
| `POST` | `/api/video/strip` | Nhận JSON `{ "path": "/duong/dan", "customName": "..." }`, xóa sạch metadata cho 1 video hoặc cả thư mục video (ưu tiên `ffmpeg` lossless, fallback thuần Rust MP4/MOV) và lưu bản sao vào `exif_map_clean/`. |
| `GET` | `/api/video/{id}/download?filename=...` | Tải bản sao video sạch về máy theo luồng (yêu cầu cookie phiên hoặc `X-Exif-Map-Token`). |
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

* **Bảo mật cục bộ nhiều lớp & Tùy chọn Ngoại tuyến (v0.8.9):** Toàn bộ thư viện giao diện (`Tailwind CSS Play bundle`, `Leaflet 1.9.4`, `Lucide 0.460.0`) được đóng gói sẵn trong `web/vendor/` kèm kiểm tra SHA-256 trong CI và nhúng trực tiếp vào binary Rust (riêng bản đồ nền mặc định tải tile từ Esri `server.arcgisonline.com` và có thể chuyển sang bản đồ vector **Ngoại tuyến** 100% bất kỳ lúc nào). Máy chủ chỉ bind `127.0.0.1`, áp dụng `Content-Security-Policy` kèm `nonce`, `Referrer-Policy: no-referrer`, kiểm tra `Host`/`Origin`/`Sec-Fetch-Site`. Trang `/` yêu cầu mã khởi chạy `?boot=<256-bit>` **dùng 1 lần có thời hạn 120 giây** (tự xóa khỏi thanh địa chỉ sau khi nạp; có thể nhấn `Enter` trong cửa sổ Terminal — hoặc gửi `kill -USR1 <pid>` trên macOS/Linux khi chạy nền — để cấp lại link mới mà không cần khởi động lại hay mất cache OCR trên RAM) hoặc cookie giao diện `exif_map_ui` (`HttpOnly; SameSite=Strict; Path=/; Max-Age=3600`), tách biệt hoàn toàn với cookie media `exif_map_session` (`Path=/api/; Max-Age=3600`) — cookie media không thể đọc lại `/` hay lấy token API; cả 2 cookie tự động gia hạn trượt (sliding 60 phút) khi phiên làm việc còn tương tác API hợp lệ. Hỗ trợ cờ `--root <thu_muc>` để giới hạn phạm vi đọc của server, `-protocol_whitelist file` cho `ffmpeg`/`ffprobe`, dò đường dẫn tuyệt đối chống PATH hijacking, và ẩn mặc định `path`/`ocr_text` khi xuất GeoJSON.
* **Giới hạn tài nguyên quét thư mục (v0.8.9):** Để tránh treo CPU/RAM trên thư mục quá lớn, `/api/scan` và CLI áp dụng giới hạn mặc định: tối đa `10.000` ảnh (`EXIF_MAP_MAX_SCAN_FILES`), độ sâu thư mục `16` cấp (`EXIF_MAP_MAX_SCAN_DEPTH`), dung lượng tối đa mỗi ảnh `128 MiB` (`EXIF_MAP_MAX_IMAGE_BYTES`), và chặn chạy nhiều lệnh quét đè nhau cùng lúc (`429`). Riêng `/api/video/strip` chạy quét trong `spawn_blocking` với ngưỡng mặc định `2.000` video (`EXIF_MAP_MAX_SCAN_VIDEOS`) kèm ngân sách đếm thêm tối đa `5 giây` sau khi chạm ngưỡng để ước lượng số tệp còn lại mà không làm treo server. Khi chạm giới hạn ảnh hoặc video, giao diện hiển thị cảnh báo rõ ràng kèm số tệp chưa xử lý thay vì âm thầm cắt bớt.
* **Quyền riêng tư thư mục & tệp đầu ra `0700`/`0600` trên Unix (v0.7.9):** Thư mục đầu ra `exif_map_clean/` và `exif_map_edited/` được tạo với quyền `0700` (chống symlink), mọi tệp bản sao ảnh/video mới và tệp GeoJSON xuất từ CLI được siết quyền `0600` trên macOS/Linux (tự bỏ qua mềm nếu lưu lên ổ đĩa không hỗ trợ POSIX như FAT32/exFAT).
* **Tệp tạm Clipboard & Xóa sạch khi tắt server:** Khi dùng chức năng **Copy ảnh** cho tệp kéo thả trên trình duyệt (`/api/clipboard/copy-file`), hệ điều hành cần một tệp tạm cục bộ để dán nguyên tệp ảnh kèm EXIF; ứng dụng lưu vào thư mục ngẫu nhiên riêng từng phiên quyền `0700` (tệp `0600`), tự xóa tệp trước đó khi copy tệp mới, tự dọn thư mục cũ `exif_map_clipboard` lúc khởi động và xóa sạch toàn bộ khi tắt server (`Ctrl+C`).
* **Phiên bản `exiftool` tối thiểu & chống lặp thư mục đầu ra:** Ứng dụng chỉ chấp nhận `exiftool >= 12.24` (từ chối bản cũ có lỗ hổng RCE `CVE-2021-22204`), đặt giới hạn thời gian (timeout) cho mọi tiến trình ngoài (`exiftool`, `ffmpeg`, `ffprobe`, OCR), chống ghi qua symlink vào `exif_map_clean/` & `exif_map_edited/`, và tự động bỏ qua 2 thư mục đầu ra này khi quét lại ảnh.
* **Mặc định Xóa tuyệt đối (Re-encode):** Tùy chọn **Xóa tuyệt đối (Re-encode)** được bật sẵn để vẽ lại pixel thuần (sạch 100% EXIF/XMP/IPTC/MakerNote cho ảnh nhạy cảm); bạn có thể bỏ tích nếu muốn xuất bản sao lossless không nén lại.
* **An toàn dữ liệu:** Ứng dụng không bao giờ sửa hay xóa ảnh/video gốc; mọi bản sửa metadata, xóa EXIF hay che mờ đều lưu sang bản sao mới trong `exif_map_edited/` hoặc `exif_map_clean/`.
* **Bảo mật & Giới hạn của Cache OCR (Threat Model):**
  * **Mặc định chỉ lưu RAM:** Không ghi bất kỳ nội dung OCR nào ra ổ cứng. Đánh đổi là mỗi lần tắt mở lại server sẽ phải OCR lại từ đầu (nhất là Apple Vision trên macOS chạy khá chậm với nhiều ảnh). Để giữ lại cache giữa các lần mở, bật công tắc **Lưu cache OCR mã hóa** ngay dưới nút **OCR** trong bảng bên trái hoặc chạy với cờ `--persist-ocr-cache`.
  * **Phạm vi bảo vệ của chế độ Lưu đĩa mã hóa (AEAD ChaCha20-Poly1305):** Giúp bảo vệ nội dung chữ nhạy cảm khi sao lưu ổ cứng (Time Machine / cloud backup), tránh đẩy nhầm lên Git/thư mục dự án, và chặn các tài khoản khác trên cùng máy đọc file (quyền `0700`/`0600`). Tuy nhiên, **mã hóa này KHÔNG chống được phần mềm độc hại đang chạy dưới chính tài khoản người dùng của bạn** — vì trên macOS tiến trình cùng user gọi `/usr/bin/security` vẫn có thể đọc lại khóa từ Keychain mà không bị hỏi, trên Windows tiến trình cùng user gọi được DPAPI `CurrentUser`, và trên Linux khóa nằm ở tệp `$XDG_DATA_HOME/exif_map/ocr_cache.key` quyền `0600`.
  * **Hành vi khi bấm "Xóa cache" hoặc tắt lưu đĩa:** Bấm **Xóa cache** sẽ xóa sạch cả cache RAM, chữ OCR trong danh sách ảnh/tìm kiếm, reset thanh tiến độ, dừng sau ảnh đang xử lý dở (kết quả dở dang bị hủy, không lưu) và xóa tệp `ocr_cache.enc`. Khi bỏ tích **Lưu cache OCR mã hóa**, giao diện sẽ hỏi bạn có muốn xóa luôn tệp `ocr_cache.enc` cũ trên đĩa hay giữ lại (và hiển thị nhãn cảnh báo rõ nếu còn tệp trên đĩa). Mục khóa trong Keychain/DPAPI vẫn được giữ lại (không chứa dữ liệu ảnh, giúp lần sau bật đỡ hỏi quyền lại); nếu muốn xóa hẳn trên macOS, chạy: `security delete-generic-password -s exif_map.ocr_cache -a default`.
  * **Lưu ý nền tảng về thư mục Cache:** Trên macOS, `~/Library/Caches/exif_map/` thuộc thư mục Cache nên hệ điều hành có quyền tự dọn khi ổ cứng sắp đầy (chỉ mất cache, không ảnh hưởng ảnh gốc). Trên cả macOS, Linux và Windows, thao tác ghi tệp cache dùng tệp tạm + `fsync` + `fs::rename` trực tiếp (Windows dùng `MoveFileExW` ghi đè nguyên tử không xóa file cũ trước).
* **Ảnh bị mất EXIF:** Các ảnh gửi qua Zalo, Messenger, Facebook thường bị xóa EXIF nên sẽ hiển thị ở mục **Không GPS**, nhưng vẫn được quét OCR và tìm kiếm chữ bình thường.
* **Thứ tự tọa độ:** Chuẩn GeoJSON (RFC 7946) luôn đặt `[longitude, latitude]` (kinh độ trước, vĩ độ sau).
* **Cảnh báo quyền riêng tư với HEIC, TIFF, AVIF:** Nếu máy chưa cài `exiftool`, ứng dụng sẽ fallback sang `little_exif` cho các định dạng HEIC/HEIF, TIFF và AVIF — cách này có thể chưa xóa sạch hoàn toàn các trường nằm ngoài khối EXIF chuẩn như **XMP, IPTC hoặc MakerNote** (ứng dụng sẽ hiện cảnh báo màu vàng khi gặp trường hợp này). Với ảnh nhạy cảm, hãy **bật tùy chọn "Xóa tuyệt đối (Re-encode)"** ngay trên giao diện, hoặc cài sẵn `exiftool` (`brew install exiftool` trên macOS, `winget install OliverBetz.ExifTool` trên Windows, `sudo apt install libimage-exiftool-perl` trên Linux) để hệ thống tự động gọi `exiftool -all=` và kiểm tra lại trước khi chia sẻ.