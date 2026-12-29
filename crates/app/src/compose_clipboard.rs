//! 写信剪贴板多格式图片转码缩放与粘贴路径分类模块。
//!
//! 负责：
//! - 将 Win32 `CF_DIB` / `CF_DIBV5` 原始位图补齐 `BITMAPFILEHEADER` 转为标准 BMP；
//! - Windows 原生剪贴板读取（按 `PNG` 注册格式 → `CF_DIBV5` → `CF_DIB` 优先级）；
//! - 静态图片（BMP/PNG/JPEG/WebP）按 1600px 长边等比缩放并统一/兼容编码，动图 GIF 保留原字节；
//! - 将粘贴的本地路径按「空 / 纯目录 / 纯图片 / 普通或混合附件」分类；
//! - 校验剪贴板纯文本是否为单个干净的 `http://` / `https://` URL（供选字成链使用）。

use std::io::Cursor;
use std::path::{Path, PathBuf};

use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat};

/// 写信内联图片允许的最大长边像素（对齐 Linux 原版 hyprlab/hylki 的 1600px 上限）。
pub(crate) const MAX_INLINE_IMAGE_DIMENSION: u32 = 1600;
/// 单张内联图片编码后的最大字节数（8 MB）。
pub(crate) const MAX_INLINE_IMAGE_BYTES: usize = 8 * 1024 * 1024;
/// 剪贴板读取原始位图的防御性上限（64 MB，避免恶意超大 DIB 撑爆内存）。
pub(crate) const MAX_RAW_CLIPBOARD_IMAGE_BYTES: usize = 64 * 1024 * 1024;

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NormalizedClipboardImage {
    pub(crate) mime: &'static str,
    pub(crate) ext: &'static str,
    pub(crate) bytes: Vec<u8>,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) downscaled: bool,
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ClipboardImageError {
    Empty,
    TooLarge,
    UnsupportedFormat,
    DecodeFailed(String),
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PastedPathsPlan {
    /// 全部是目录（无可挂载文件）。
    OnlyDirectories { dir_count: usize },
    /// 仅包含 1..N 张受支持的本地图片文件（png/jpg/jpeg/webp/gif），可按当前模式插入内联图或附件。
    ImagesOnly {
        paths: Vec<PathBuf>,
        skipped_dirs: usize,
    },
    /// 包含普通文件，或图片与普通文件混合 → 统一按普通附件挂载。
    Attachments {
        paths: Vec<PathBuf>,
        skipped_dirs: usize,
    },
    /// 空路径列表。
    Empty,
}

/// 判断给定路径是否为受支持的内联位图扩展名（png/jpg/jpeg/webp/gif）。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn is_supported_inline_image_path(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "webp" | "gif"
    )
}

/// 将粘贴的文件路径列表按「目录 / 纯图片 / 普通或混合附件」分类。
/// 传入自定义 `is_dir` 闭包便于单元测试离线验证。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn classify_pasted_paths<F>(paths: &[PathBuf], is_dir: F) -> PastedPathsPlan
where
    F: Fn(&Path) -> bool,
{
    if paths.is_empty() {
        return PastedPathsPlan::Empty;
    }
    let mut dir_count = 0usize;
    let mut files = Vec::new();
    for path in paths {
        if is_dir(path) {
            dir_count += 1;
        } else {
            files.push(path.clone());
        }
    }
    if files.is_empty() {
        return PastedPathsPlan::OnlyDirectories { dir_count };
    }
    if files.iter().all(|p| is_supported_inline_image_path(p)) {
        PastedPathsPlan::ImagesOnly {
            paths: files,
            skipped_dirs: dir_count,
        }
    } else {
        PastedPathsPlan::Attachments {
            paths: files,
            skipped_dirs: dir_count,
        }
    }
}

fn encode_png(img: &DynamicImage) -> Result<Vec<u8>, ClipboardImageError> {
    let mut buf = Vec::new();
    img.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
        .map_err(|e| ClipboardImageError::DecodeFailed(e.to_string()))?;
    Ok(buf)
}

fn encode_jpeg(img: &DynamicImage, quality: u8) -> Result<Vec<u8>, ClipboardImageError> {
    let mut buf = Vec::new();
    let rgb = img.to_rgb8();
    let mut encoder = JpegEncoder::new_with_quality(&mut buf, quality);
    encoder
        .encode_image(&rgb)
        .map_err(|e| ClipboardImageError::DecodeFailed(e.to_string()))?;
    Ok(buf)
}

/// 规范化图片字节：
/// - `image/gif`：校验魔数与大小（≤ 8 MB），保留原始动图字节不做静态重编码；
/// - `image/bmp`：解码 BMP 并重编码为 PNG，若长边 > 1600px 则等比缩放（Triangle 滤波）；
/// - `image/png` / `image/jpeg` / `image/webp`：解码宽高，若长边 > 1600px 则等比缩放
///   （PNG 保留透明通道，JPEG 按质量 88 重编码，WebP 缩放后编码为 PNG 保证所有邮箱客户端兼容）；
///   未超 1600px 且 ≤ 8 MB 时直接保留原字节零损耗。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn normalize_inline_image_bytes(
    mime: &str,
    raw_bytes: &[u8],
) -> Result<NormalizedClipboardImage, ClipboardImageError> {
    if raw_bytes.is_empty() {
        return Err(ClipboardImageError::Empty);
    }
    if raw_bytes.len() > MAX_RAW_CLIPBOARD_IMAGE_BYTES {
        return Err(ClipboardImageError::TooLarge);
    }
    let normalized_mime = mime.trim().to_ascii_lowercase();
    match normalized_mime.as_str() {
        "image/gif" => {
            if raw_bytes.len() < 10
                || (!raw_bytes.starts_with(b"GIF87a") && !raw_bytes.starts_with(b"GIF89a"))
            {
                return Err(ClipboardImageError::DecodeFailed(
                    "invalid GIF header".to_string(),
                ));
            }
            if raw_bytes.len() > MAX_INLINE_IMAGE_BYTES {
                return Err(ClipboardImageError::TooLarge);
            }
            let width = u16::from_le_bytes([raw_bytes[6], raw_bytes[7]]) as u32;
            let height = u16::from_le_bytes([raw_bytes[8], raw_bytes[9]]) as u32;
            Ok(NormalizedClipboardImage {
                mime: "image/gif",
                ext: "gif",
                bytes: raw_bytes.to_vec(),
                width,
                height,
                downscaled: false,
            })
        }
        "image/bmp" => {
            let mut img = image::load_from_memory_with_format(raw_bytes, ImageFormat::Bmp)
                .map_err(|e| ClipboardImageError::DecodeFailed(e.to_string()))?;
            let downscaled = if img.width().max(img.height()) > MAX_INLINE_IMAGE_DIMENSION {
                img = img.resize(
                    MAX_INLINE_IMAGE_DIMENSION,
                    MAX_INLINE_IMAGE_DIMENSION,
                    FilterType::Triangle,
                );
                true
            } else {
                false
            };
            let bytes = encode_png(&img)?;
            if bytes.len() > MAX_INLINE_IMAGE_BYTES {
                return Err(ClipboardImageError::TooLarge);
            }
            Ok(NormalizedClipboardImage {
                mime: "image/png",
                ext: "png",
                bytes,
                width: img.width(),
                height: img.height(),
                downscaled,
            })
        }
        "image/png" | "image/jpeg" | "image/jpg" | "image/webp" => {
            let (format, orig_mime, orig_ext) = match normalized_mime.as_str() {
                "image/png" => (ImageFormat::Png, "image/png", "png"),
                "image/webp" => (ImageFormat::WebP, "image/webp", "webp"),
                _ => (ImageFormat::Jpeg, "image/jpeg", "jpg"),
            };
            let mut img = image::load_from_memory_with_format(raw_bytes, format)
                .map_err(|e| ClipboardImageError::DecodeFailed(e.to_string()))?;
            let needs_downscale = img.width().max(img.height()) > MAX_INLINE_IMAGE_DIMENSION;
            if !needs_downscale && raw_bytes.len() <= MAX_INLINE_IMAGE_BYTES {
                return Ok(NormalizedClipboardImage {
                    mime: orig_mime,
                    ext: orig_ext,
                    bytes: raw_bytes.to_vec(),
                    width: img.width(),
                    height: img.height(),
                    downscaled: false,
                });
            }
            if needs_downscale {
                img = img.resize(
                    MAX_INLINE_IMAGE_DIMENSION,
                    MAX_INLINE_IMAGE_DIMENSION,
                    FilterType::Triangle,
                );
            }
            let (out_mime, out_ext, bytes) = if format == ImageFormat::Jpeg {
                ("image/jpeg", "jpg", encode_jpeg(&img, 88)?)
            } else {
                // PNG 保留透明通道；WebP 缩放/重编码后输出 PNG 保证所有邮箱客户端兼容。
                ("image/png", "png", encode_png(&img)?)
            };
            if bytes.len() > MAX_INLINE_IMAGE_BYTES {
                return Err(ClipboardImageError::TooLarge);
            }
            Ok(NormalizedClipboardImage {
                mime: out_mime,
                ext: out_ext,
                bytes,
                width: img.width(),
                height: img.height(),
                downscaled: needs_downscale,
            })
        }
        _ => Err(ClipboardImageError::UnsupportedFormat),
    }
}

/// 将 Win32 `CF_DIB` / `CF_DIBV5` 原始内存块补齐 14 字节 `BITMAPFILEHEADER` 转为标准 BMP 字节流。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn dib_to_bmp_bytes(dib: &[u8]) -> Option<Vec<u8>> {
    const FILE_HEADER_LEN: usize = 14;
    const MIN_INFO_HEADER_LEN: usize = 40;
    const BI_BITFIELDS: u32 = 3;

    if dib.len() < MIN_INFO_HEADER_LEN || dib.len() > MAX_RAW_CLIPBOARD_IMAGE_BYTES {
        return None;
    }
    let header_size = u32::from_le_bytes(dib[0..4].try_into().ok()?) as usize;
    if header_size < MIN_INFO_HEADER_LEN || header_size > dib.len() {
        return None;
    }
    let bit_count = u16::from_le_bytes(dib[14..16].try_into().ok()?);
    let compression = u32::from_le_bytes(dib[16..20].try_into().ok()?);
    let colors_used = u32::from_le_bytes(dib[32..36].try_into().ok()?);

    // 仅在 BITMAPINFOHEADER（40 字节）且压缩类型为 BI_BITFIELDS 时额外跟随 12 字节 RGB 掩码；
    // V2/V3/V4/V5 头（header_size >= 52）本身已包含色彩掩码字段，不可重复累加 12 字节。
    let extra_masks_len = if header_size == MIN_INFO_HEADER_LEN && compression == BI_BITFIELDS {
        12usize
    } else {
        0usize
    };
    let palette_len = if (1..=8).contains(&bit_count) {
        let entries = if colors_used == 0 {
            1usize.checked_shl(u32::from(bit_count))?
        } else {
            colors_used as usize
        };
        entries.checked_mul(4)?
    } else {
        0usize
    };

    let dib_pixel_offset = header_size
        .checked_add(extra_masks_len)?
        .checked_add(palette_len)?;
    if dib_pixel_offset > dib.len() {
        return None;
    }
    let pixel_offset = u32::try_from(FILE_HEADER_LEN.checked_add(dib_pixel_offset)?).ok()?;
    let file_size = u32::try_from(FILE_HEADER_LEN.checked_add(dib.len())?).ok()?;

    let mut bmp = Vec::with_capacity(file_size as usize);
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&file_size.to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&pixel_offset.to_le_bytes());
    bmp.extend_from_slice(dib);
    Some(bmp)
}

/// 判断一段剪贴板纯文本是否为单个干净的 `http://` 或 `https://` URL（不含空白与换行），
/// 用于「选中文字后粘贴 URL 自动包裹为 Markdown 链接」。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn extract_single_http_url(text: &str) -> Option<&str> {
    let trimmed = text.trim();
    let has_http_scheme = trimmed
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
        || trimmed
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("https://"));
    if !has_http_scheme || trimmed.len() <= 10 {
        return None;
    }
    if trimmed
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '\'' | ')'))
    {
        return None;
    }
    Some(trimmed)
}

/// 校验 PNG 魔数并按 chunk 结构裁剪到 `IEND` 结束位置（去除 Windows 剪贴板 `GlobalSize` 的尾随填充字节）。
#[cfg(any(windows, test))]
fn trim_valid_png_bytes(raw: &[u8]) -> Option<Vec<u8>> {
    const PNG_SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if raw.len() < PNG_SIG.len() || &raw[..PNG_SIG.len()] != PNG_SIG {
        return None;
    }
    let mut offset = PNG_SIG.len();
    while offset + 12 <= raw.len() {
        let data_len = u32::from_be_bytes([
            raw[offset],
            raw[offset + 1],
            raw[offset + 2],
            raw[offset + 3],
        ]) as usize;
        let chunk_type = &raw[offset + 4..offset + 8];
        let chunk_end = offset.checked_add(12)?.checked_add(data_len)?;
        if chunk_end > raw.len() {
            return None;
        }
        if chunk_type == b"IEND" {
            return Some(raw[..chunk_end].to_vec());
        }
        offset = chunk_end;
    }
    None
}

/// 仅 Windows：直接读取 Win32 剪贴板图片（按优先级：`PNG` 注册格式 → `CF_DIBV5`(17) → `CF_DIB`(8)），
/// 补齐 `gpui-pre-windows` 忽略 `CF_DIBV5` 及先遇到 `CF_DIB` 丢弃 `PNG` 的缺口。
#[cfg(windows)]
#[allow(dead_code)]
pub(crate) fn read_windows_clipboard_image(
) -> Option<Result<(&'static str, Vec<u8>), ClipboardImageError>> {
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
        RegisterClipboardFormatW,
    };
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

    const CF_DIB: u32 = 8;
    const CF_DIBV5: u32 = 17;

    struct ClipboardGuard;
    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }

    fn read_format_bytes<T>(
        format: u32,
        transform: impl FnOnce(&[u8]) -> Option<T>,
    ) -> Option<Result<T, ClipboardImageError>> {
        if unsafe { IsClipboardFormatAvailable(format) }.is_err() {
            return None;
        }
        let Ok(handle) = (unsafe { GetClipboardData(format) }) else {
            return None;
        };
        let hglobal = HGLOBAL(handle.0);
        let size = unsafe { GlobalSize(hglobal) };
        if size == 0 {
            return None;
        }
        if size > MAX_RAW_CLIPBOARD_IMAGE_BYTES {
            return Some(Err(ClipboardImageError::TooLarge));
        }
        let ptr = unsafe { GlobalLock(hglobal) };
        if ptr.is_null() {
            return None;
        }
        let slice = unsafe { std::slice::from_raw_parts(ptr as *const u8, size) };
        let parsed = transform(slice);
        unsafe {
            let _ = GlobalUnlock(hglobal);
        }
        parsed.map(Ok)
    }

    let png_format = unsafe { RegisterClipboardFormatW(windows::core::w!("PNG")) };
    let has_png = png_format != 0 && unsafe { IsClipboardFormatAvailable(png_format) }.is_ok();
    let has_dibv5 = unsafe { IsClipboardFormatAvailable(CF_DIBV5) }.is_ok();
    let has_dib = unsafe { IsClipboardFormatAvailable(CF_DIB) }.is_ok();
    if !has_png && !has_dibv5 && !has_dib {
        return None;
    }

    if unsafe { OpenClipboard(None) }.is_err() {
        return None;
    }
    let _guard = ClipboardGuard;

    if has_png {
        match read_format_bytes(png_format, trim_valid_png_bytes) {
            Some(Ok(bytes)) => return Some(Ok(("image/png", bytes))),
            Some(Err(err)) => return Some(Err(err)),
            None => {}
        }
    }
    if has_dibv5 {
        match read_format_bytes(CF_DIBV5, dib_to_bmp_bytes) {
            Some(Ok(bmp)) => return Some(Ok(("image/bmp", bmp))),
            Some(Err(err)) => return Some(Err(err)),
            None => {}
        }
    }
    if has_dib {
        match read_format_bytes(CF_DIB, dib_to_bmp_bytes) {
            Some(Ok(bmp)) => return Some(Ok(("image/bmp", bmp))),
            Some(Err(err)) => return Some(Err(err)),
            None => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgba};

    /// 构造 `BITMAPINFOHEADER`（40 字节）24bpp BI_RGB DIB（4×4，每行 12 字节已 4 字节对齐）。
    fn make_dib_v1_24bpp(width: i32, height: i32) -> Vec<u8> {
        let abs_w = width.unsigned_abs() as usize;
        let abs_h = height.unsigned_abs() as usize;
        let stride = (abs_w * 3).div_ceil(4) * 4;
        let pixel_bytes = stride * abs_h;
        let mut dib = Vec::with_capacity(40 + pixel_bytes);
        dib.extend_from_slice(&40u32.to_le_bytes()); // biSize
        dib.extend_from_slice(&width.to_le_bytes()); // biWidth
        dib.extend_from_slice(&height.to_le_bytes()); // biHeight
        dib.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
        dib.extend_from_slice(&24u16.to_le_bytes()); // biBitCount
        dib.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
        dib.extend_from_slice(&(pixel_bytes as u32).to_le_bytes()); // biSizeImage
        dib.extend_from_slice(&0i32.to_le_bytes()); // biXPelsPerMeter
        dib.extend_from_slice(&0i32.to_le_bytes()); // biYPelsPerMeter
        dib.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
        dib.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant
        for y in 0..abs_h {
            for x in 0..abs_w {
                dib.push((x * 60) as u8); // B
                dib.push((y * 60) as u8); // G
                dib.push(200); // R
            }
            dib.resize(40 + (y + 1) * stride, 0);
        }
        dib
    }

    /// 构造 `BITMAPINFOHEADER`（40 字节）32bpp BI_BITFIELDS DIB（额外跟 12 字节 RGB 掩码）。
    fn make_dib_v1_32bpp_bitfields(width: i32, height: i32) -> Vec<u8> {
        let abs_w = width.unsigned_abs() as usize;
        let abs_h = height.unsigned_abs() as usize;
        let pixel_bytes = abs_w * abs_h * 4;
        let mut dib = Vec::with_capacity(40 + 12 + pixel_bytes);
        dib.extend_from_slice(&40u32.to_le_bytes()); // biSize
        dib.extend_from_slice(&width.to_le_bytes()); // biWidth
        dib.extend_from_slice(&height.to_le_bytes()); // biHeight
        dib.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
        dib.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
        dib.extend_from_slice(&3u32.to_le_bytes()); // biCompression = BI_BITFIELDS
        dib.extend_from_slice(&(pixel_bytes as u32).to_le_bytes()); // biSizeImage
        dib.extend_from_slice(&0i32.to_le_bytes());
        dib.extend_from_slice(&0i32.to_le_bytes());
        dib.extend_from_slice(&0u32.to_le_bytes());
        dib.extend_from_slice(&0u32.to_le_bytes());
        // 12 字节 RGB 掩码（BGRA 小端布局）
        dib.extend_from_slice(&0x00FF_0000u32.to_le_bytes()); // R
        dib.extend_from_slice(&0x0000_FF00u32.to_le_bytes()); // G
        dib.extend_from_slice(&0x0000_00FFu32.to_le_bytes()); // B
        for y in 0..abs_h {
            for x in 0..abs_w {
                dib.extend_from_slice(&[(x * 40) as u8, (y * 40) as u8, 220, 255]);
            }
        }
        dib
    }

    /// 构造 `BITMAPV5HEADER`（124 字节）32bpp BI_BITFIELDS DIB（掩码已内嵌于头内，不应再加 12 字节）。
    fn make_dib_v5_32bpp_bitfields(width: i32, height: i32) -> Vec<u8> {
        let abs_w = width.unsigned_abs() as usize;
        let abs_h = height.unsigned_abs() as usize;
        let pixel_bytes = abs_w * abs_h * 4;
        let mut dib = vec![0u8; 124];
        dib[0..4].copy_from_slice(&124u32.to_le_bytes()); // bV5Size
        dib[4..8].copy_from_slice(&width.to_le_bytes()); // bV5Width
        dib[8..12].copy_from_slice(&height.to_le_bytes()); // bV5Height
        dib[12..14].copy_from_slice(&1u16.to_le_bytes()); // bV5Planes
        dib[14..16].copy_from_slice(&32u16.to_le_bytes()); // bV5BitCount
        dib[16..20].copy_from_slice(&3u32.to_le_bytes()); // bV5Compression = BI_BITFIELDS
        dib[20..24].copy_from_slice(&(pixel_bytes as u32).to_le_bytes()); // bV5SizeImage
        dib[40..44].copy_from_slice(&0x00FF_0000u32.to_le_bytes()); // bV5RedMask
        dib[44..48].copy_from_slice(&0x0000_FF00u32.to_le_bytes()); // bV5GreenMask
        dib[48..52].copy_from_slice(&0x0000_00FFu32.to_le_bytes()); // bV5BlueMask
        dib[52..56].copy_from_slice(&0xFF00_0000u32.to_le_bytes()); // bV5AlphaMask
        dib[56..60].copy_from_slice(b"BGRs"); // LCS_sRGB
        for y in 0..abs_h {
            for x in 0..abs_w {
                dib.extend_from_slice(&[30, (y * 50) as u8, (x * 50) as u8, 255]);
            }
        }
        dib
    }

    fn make_png_bytes(width: u32, height: u32) -> Vec<u8> {
        let img: ImageBuffer<Rgba<u8>, Vec<u8>> = ImageBuffer::from_fn(width, height, |x, y| {
            Rgba([(x % 256) as u8, (y % 256) as u8, 128, 255])
        });
        let dyn_img = DynamicImage::ImageRgba8(img);
        encode_png(&dyn_img).expect("encode test png")
    }

    #[test]
    fn dib_v1_24bpp_converts_to_png() {
        let dib = make_dib_v1_24bpp(4, 4);
        let bmp = dib_to_bmp_bytes(&dib).expect("valid v1 24bpp dib");
        assert_eq!(&bmp[0..2], b"BM");
        assert_eq!(u32::from_le_bytes(bmp[10..14].try_into().unwrap()), 54);
        let normalized = normalize_inline_image_bytes("image/bmp", &bmp).expect("normalize bmp");
        assert_eq!(normalized.mime, "image/png");
        assert_eq!(normalized.ext, "png");
        assert_eq!(normalized.width, 4);
        assert_eq!(normalized.height, 4);
        assert!(!normalized.downscaled);
        assert!(normalized.bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        // 确认转码后右下角像素（bottom-up BMP 的第 0 行 y=0, x=3 -> R=200, G=0, B=180）无错位。
        let decoded = image::load_from_memory(&normalized.bytes)
            .expect("decode output png")
            .to_rgba8();
        let px = decoded.get_pixel(3, 3);
        assert_eq!([px[0], px[1], px[2]], [200, 0, 180]);
    }

    #[test]
    fn dib_v1_32bpp_bitfields_adds_12_byte_mask_offset_and_converts() {
        let dib = make_dib_v1_32bpp_bitfields(4, 4);
        let bmp = dib_to_bmp_bytes(&dib).expect("valid v1 32bpp bitfields dib");
        // 14 (BITMAPFILEHEADER) + 40 (BITMAPINFOHEADER) + 12 (RGB masks) = 66
        assert_eq!(u32::from_le_bytes(bmp[10..14].try_into().unwrap()), 66);
        let normalized = normalize_inline_image_bytes("image/bmp", &bmp).expect("normalize bmp");
        assert_eq!(normalized.mime, "image/png");
        assert_eq!(normalized.width, 4);
        assert_eq!(normalized.height, 4);
        let decoded = image::load_from_memory(&normalized.bytes)
            .expect("decode output png")
            .to_rgba8();
        // bottom-up BMP 第 0 行 (x=2, y=0) 对应输出 (2, 3) -> B=80, G=0, R=220
        let px = decoded.get_pixel(2, 3);
        assert_eq!([px[0], px[1], px[2]], [220, 0, 80]);
    }

    #[test]
    fn dib_v5_32bpp_does_not_double_count_mask_offset_and_converts() {
        let dib = make_dib_v5_32bpp_bitfields(4, 4);
        let bmp = dib_to_bmp_bytes(&dib).expect("valid v5 32bpp dib");
        // 14 (BITMAPFILEHEADER) + 124 (BITMAPV5HEADER) = 138（绝不能再加 12）
        assert_eq!(u32::from_le_bytes(bmp[10..14].try_into().unwrap()), 138);
        let normalized = normalize_inline_image_bytes("image/bmp", &bmp).expect("normalize bmp");
        assert_eq!(normalized.mime, "image/png");
        assert_eq!(normalized.width, 4);
        assert_eq!(normalized.height, 4);
        let decoded = image::load_from_memory(&normalized.bytes)
            .expect("decode output png")
            .to_rgba8();
        // bottom-up BMP 第 0 行 (x=3, y=0) 对应输出 (3, 3) -> B=30, G=0, R=150, A=255
        let px = decoded.get_pixel(3, 3);
        assert_eq!([px[0], px[1], px[2], px[3]], [150, 0, 30, 255]);
    }

    #[test]
    fn dib_rejects_short_or_corrupt_headers() {
        assert!(dib_to_bmp_bytes(&[0u8; 39]).is_none());
        let mut bad_header_size = vec![0u8; 40];
        bad_header_size[0..4].copy_from_slice(&36u32.to_le_bytes());
        assert!(dib_to_bmp_bytes(&bad_header_size).is_none());

        let mut overflowing_palette = vec![0u8; 40];
        overflowing_palette[0..4].copy_from_slice(&40u32.to_le_bytes());
        overflowing_palette[14..16].copy_from_slice(&8u16.to_le_bytes());
        overflowing_palette[32..36].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(dib_to_bmp_bytes(&overflowing_palette).is_none());
    }

    #[test]
    fn png_large_downscales_and_small_preserves_bytes() {
        let large_png = make_png_bytes(2000, 1000);
        let normalized_large =
            normalize_inline_image_bytes("image/png", &large_png).expect("normalize large png");
        assert_eq!(normalized_large.mime, "image/png");
        assert_eq!(normalized_large.ext, "png");
        assert_eq!(normalized_large.width, 1600);
        assert_eq!(normalized_large.height, 800);
        assert!(normalized_large.downscaled);

        let small_png = make_png_bytes(400, 300);
        let normalized_small =
            normalize_inline_image_bytes("image/png", &small_png).expect("normalize small png");
        assert_eq!(normalized_small.mime, "image/png");
        assert_eq!(normalized_small.ext, "png");
        assert_eq!(normalized_small.width, 400);
        assert_eq!(normalized_small.height, 300);
        assert!(!normalized_small.downscaled);
        assert_eq!(normalized_small.bytes, small_png);
    }

    #[test]
    fn gif_preserves_raw_bytes_and_validates_errors() {
        let mut gif = Vec::new();
        gif.extend_from_slice(b"GIF89a");
        gif.extend_from_slice(&12u16.to_le_bytes());
        gif.extend_from_slice(&8u16.to_le_bytes());
        gif.extend_from_slice(&[0x00, 0x00, 0x00, 0x3b]);
        let normalized = normalize_inline_image_bytes("image/gif", &gif).expect("normalize gif");
        assert_eq!(normalized.mime, "image/gif");
        assert_eq!(normalized.ext, "gif");
        assert_eq!(normalized.width, 12);
        assert_eq!(normalized.height, 8);
        assert!(!normalized.downscaled);
        assert_eq!(normalized.bytes, gif);

        assert_eq!(
            normalize_inline_image_bytes("image/png", &[]),
            Err(ClipboardImageError::Empty)
        );
        assert_eq!(
            normalize_inline_image_bytes("image/svg+xml", b"<svg/>"),
            Err(ClipboardImageError::UnsupportedFormat)
        );
        assert!(matches!(
            normalize_inline_image_bytes("image/gif", b"NOTAGIF12345"),
            Err(ClipboardImageError::DecodeFailed(_))
        ));
    }

    #[test]
    fn classify_pasted_paths_covers_all_branches() {
        let p = PathBuf::from;
        let is_dir = |path: &Path| path.to_string_lossy().ends_with("_dir");

        assert_eq!(classify_pasted_paths(&[], is_dir), PastedPathsPlan::Empty);

        assert_eq!(
            classify_pasted_paths(&[p("a_dir"), p("b_dir")], is_dir),
            PastedPathsPlan::OnlyDirectories { dir_count: 2 }
        );

        assert_eq!(
            classify_pasted_paths(&[p("shot.PNG")], is_dir),
            PastedPathsPlan::ImagesOnly {
                paths: vec![p("shot.PNG")],
                skipped_dirs: 0
            }
        );

        assert_eq!(
            classify_pasted_paths(&[p("a.jpg"), p("b.webp"), p("c.gif")], is_dir),
            PastedPathsPlan::ImagesOnly {
                paths: vec![p("a.jpg"), p("b.webp"), p("c.gif")],
                skipped_dirs: 0
            }
        );

        assert_eq!(
            classify_pasted_paths(&[p("a.png"), p("sub_dir")], is_dir),
            PastedPathsPlan::ImagesOnly {
                paths: vec![p("a.png")],
                skipped_dirs: 1
            }
        );

        assert_eq!(
            classify_pasted_paths(&[p("report.pdf")], is_dir),
            PastedPathsPlan::Attachments {
                paths: vec![p("report.pdf")],
                skipped_dirs: 0
            }
        );

        assert_eq!(
            classify_pasted_paths(&[p("photo.jpeg"), p("notes.txt"), p("folder_dir")], is_dir),
            PastedPathsPlan::Attachments {
                paths: vec![p("photo.jpeg"), p("notes.txt")],
                skipped_dirs: 1
            }
        );
    }

    #[test]
    fn extract_single_http_url_validates_strictly() {
        assert_eq!(
            extract_single_http_url("  https://example.com/path?a=1&b=2  "),
            Some("https://example.com/path?a=1&b=2")
        );
        assert_eq!(
            extract_single_http_url("http://example.org"),
            Some("http://example.org")
        );
        assert_eq!(extract_single_http_url("http://a.b"), None);
        assert_eq!(
            extract_single_http_url("https://example.com\nhttps://evil.com"),
            None
        );
        assert_eq!(extract_single_http_url("see https://example.com now"), None);
        assert_eq!(extract_single_http_url("https://example.com/(a)"), None);
        assert_eq!(extract_single_http_url("https://example.com/<tag>"), None);
        assert_eq!(extract_single_http_url("https://example.com/\"q"), None);
        assert_eq!(extract_single_http_url("https://example.com/'q"), None);
        assert_eq!(extract_single_http_url("javascript:alert(1)"), None);
        assert_eq!(extract_single_http_url("file:///C:/secret.txt"), None);
    }

    #[test]
    fn trim_valid_png_bytes_strips_trailing_padding() {
        let mut padded = make_png_bytes(2, 2);
        let expected = padded.clone();
        padded.extend_from_slice(&[0u8; 64]);
        assert_eq!(trim_valid_png_bytes(&padded), Some(expected));
        assert_eq!(trim_valid_png_bytes(b"not a png"), None);
    }
}
