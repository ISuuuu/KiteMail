//! 调用方内存图片的校验与登记。

use std::collections::HashMap;
use std::sync::Arc;

use blitz_traits::net::Url;

use crate::{InlineImage, RenderLimits};

/// 单次渲染最多记录多少条被拦截的资源，避免超大邮件把诊断列表撑爆。
pub(crate) const MAX_BLOCKED: usize = 64;

/// 资源被拦截的原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockedReason {
    /// scheme 不在白名单里（http、https、file、ftp 等）。
    SchemeNotAllowed,
    /// 调用方没有提供这个 URL 对应的内存图片。
    NotProvided,
    /// 声明的 mime 与图片头不一致。
    MimeMismatch {
        /// 调用方声明的 mime。
        declared: String,
        /// 图片头识别出的 mime。
        actual: String,
    },
    /// 图片格式不在白名单里（例如 svg）。
    UnsupportedFormat,
    /// 单张或总量超过字节预算。
    ImageTooLarge,
    /// 像素尺寸超过预算。
    PixelBudgetExceeded,
    /// URL 无法解析或图片头读不出尺寸。
    InvalidImage,
}

/// 一条被拦截的资源。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockedResource {
    /// 被拦截的 URL。
    pub url: String,
    /// 原因。
    pub reason: BlockedReason,
}

/// 校验调用方传入的图片，返回可加载的图片表和被拒绝的资源。
pub(crate) fn prepare(
    images: &[InlineImage],
    limits: &RenderLimits,
) -> (HashMap<String, Arc<Vec<u8>>>, Vec<BlockedResource>) {
    let mut prepared = HashMap::new();
    let mut blocked = Vec::new();
    let mut total_bytes = 0usize;

    for image in images {
        match validate(image, limits, &mut total_bytes) {
            Ok(url) => {
                prepared.insert(url, Arc::new(image.bytes.clone()));
            }
            Err(reason) => push_blocked(
                &mut blocked,
                BlockedResource {
                    url: image.url.clone(),
                    reason,
                },
            ),
        }
    }

    (prepared, blocked)
}

fn validate(
    image: &InlineImage,
    limits: &RenderLimits,
    total_bytes: &mut usize,
) -> Result<String, BlockedReason> {
    let url = Url::parse(&image.url).map_err(|_| BlockedReason::InvalidImage)?;
    if !is_allowed_scheme(&url) {
        return Err(BlockedReason::SchemeNotAllowed);
    }

    let bytes = image.bytes.as_slice();
    if bytes.is_empty() {
        return Err(BlockedReason::InvalidImage);
    }
    if bytes.len() > limits.max_image_bytes {
        return Err(BlockedReason::ImageTooLarge);
    }
    *total_bytes += bytes.len();
    if *total_bytes > limits.max_total_image_bytes {
        return Err(BlockedReason::ImageTooLarge);
    }

    let Some(actual) = sniff_mime(bytes) else {
        return Err(BlockedReason::UnsupportedFormat);
    };
    let declared = normalize_mime(&image.mime);
    if declared != actual {
        return Err(BlockedReason::MimeMismatch {
            declared: image.mime.clone(),
            actual: actual.to_owned(),
        });
    }

    let size = imagesize::blob_size(bytes).map_err(|_| BlockedReason::InvalidImage)?;
    let (width, height) = (size.width as u64, size.height as u64);
    if width == 0 || height == 0 {
        return Err(BlockedReason::InvalidImage);
    }
    if width > limits.max_image_dimension as u64
        || height > limits.max_image_dimension as u64
        || width * height > limits.max_image_pixels
    {
        return Err(BlockedReason::PixelBudgetExceeded);
    }

    Ok(url.to_string())
}

/// 只有内联来源允许，其余 scheme 一律拦截。
pub(crate) fn is_allowed_scheme(url: &Url) -> bool {
    matches!(url.scheme(), "cid" | "data" | "inline")
}

fn push_blocked(blocked: &mut Vec<BlockedResource>, resource: BlockedResource) {
    if blocked.len() < MAX_BLOCKED {
        blocked.push(resource);
    }
}

/// 按图片头识别格式，返回规范 mime。
fn sniff_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("image/jpeg");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.starts_with(b"BM") {
        return Some("image/bmp");
    }
    None
}

fn normalize_mime(mime: &str) -> String {
    let base = mime
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match base.as_str() {
        "image/jpg" | "image/pjpeg" => "image/jpeg".to_owned(),
        "image/x-png" => "image/png".to_owned(),
        _ => base,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG_HEADER: &[u8] = b"\x89PNG\r\n\x1a\n";

    fn limits() -> RenderLimits {
        RenderLimits::default()
    }

    #[test]
    fn accepts_inline_png_with_matching_mime() {
        let image = InlineImage {
            url: "cid:logo@kitemail".to_owned(),
            mime: "image/png".to_owned(),
            bytes: png_bytes(4, 4),
        };
        let (prepared, blocked) = prepare(&[image], &limits());
        assert_eq!(prepared.len(), 1);
        assert!(blocked.is_empty());
    }

    #[test]
    fn blocks_remote_and_file_urls() {
        let images = vec![
            InlineImage {
                url: "https://example.com/a.png".to_owned(),
                mime: "image/png".to_owned(),
                bytes: png_bytes(4, 4),
            },
            InlineImage {
                url: "file:///C:/a.png".to_owned(),
                mime: "image/png".to_owned(),
                bytes: png_bytes(4, 4),
            },
        ];
        let (prepared, blocked) = prepare(&images, &limits());
        assert!(prepared.is_empty());
        assert_eq!(blocked.len(), 2);
        assert!(blocked
            .iter()
            .all(|item| item.reason == BlockedReason::SchemeNotAllowed));
    }

    #[test]
    fn blocks_mime_mismatch_and_unsupported_format() {
        let images = vec![
            InlineImage {
                url: "cid:a".to_owned(),
                mime: "image/jpeg".to_owned(),
                bytes: png_bytes(4, 4),
            },
            InlineImage {
                url: "cid:b".to_owned(),
                mime: "image/svg+xml".to_owned(),
                bytes: b"<svg></svg>".to_vec(),
            },
        ];
        let (prepared, blocked) = prepare(&images, &limits());
        assert!(prepared.is_empty());
        assert_eq!(
            blocked[0].reason,
            BlockedReason::MimeMismatch {
                declared: "image/jpeg".to_owned(),
                actual: "image/png".to_owned(),
            }
        );
        assert_eq!(blocked[1].reason, BlockedReason::UnsupportedFormat);
    }

    #[test]
    fn blocks_oversized_images() {
        let mut limits = limits();
        limits.max_image_bytes = 16;
        let image = InlineImage {
            url: "cid:a".to_owned(),
            mime: "image/png".to_owned(),
            bytes: png_bytes(4, 4),
        };
        let (prepared, blocked) = prepare(&[image], &limits);
        assert!(prepared.is_empty());
        assert_eq!(blocked[0].reason, BlockedReason::ImageTooLarge);
    }

    fn png_bytes(width: u32, height: u32) -> Vec<u8> {
        // 只拼出 PNG 签名 + IHDR，足够让 mime 识别和尺寸校验通过。
        let mut bytes = PNG_HEADER.to_vec();
        bytes.extend_from_slice(&13u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
        bytes
    }
}
