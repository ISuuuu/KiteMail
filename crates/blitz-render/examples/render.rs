//! 离屏渲染示例：把一段 HTML 渲染成 PNG，并打印内容高度、链接与被拦截资源。
//!
//! 用法：
//!   cargo run -p blitz-render --example render -- [html文件] [输出png] [图片URL=图片路径 ...]
//!
//! 不传参数时使用内置样例，输出到 target/blitz-render-sample.png。

use std::path::Path;
use std::time::Instant;

use blitz_render::{InlineImage, RenderLimits, RenderRequest, ViewportSpec};

const SAMPLE: &str = r#"<!doctype html>
<html>
<head>
<style>
  body { margin: 0; padding: 24px; font-family: "Segoe UI", "Microsoft YaHei", sans-serif; color: #202124; }
  h1 { font-size: 20px; margin: 0 0 12px; }
  .card { border: 1px solid #dadce0; border-radius: 8px; padding: 16px; }
  a { color: #1a73e8; }
  table { border-collapse: collapse; width: 100%; margin-top: 12px; }
  td { border: 1px solid #dadce0; padding: 6px 8px; font-size: 13px; }
</style>
</head>
<body>
  <h1>KiteMail 通知：本周构建结果</h1>
  <div class="card">
    <p>你好，这是 Blitz 离屏渲染的样例正文，包含中文、emoji 🚀 和 <a href="https://example.com/build">构建链接</a>。</p>
    <table>
      <tr><td>分支</td><td>main</td></tr>
      <tr><td>状态</td><td>通过 ✅</td></tr>
    </table>
  </div>
</body>
</html>"#;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);

    let html = match args.next() {
        Some(path) => std::fs::read_to_string(&path)?,
        None => SAMPLE.to_owned(),
    };
    let output_path = args
        .next()
        .unwrap_or_else(|| "target/blitz-render-sample.png".to_owned());

    let mut images = Vec::new();
    for spec in args {
        let Some((url, path)) = spec.split_once('=') else {
            eprintln!("忽略无法识别的参数：{spec}（期望 图片URL=图片路径）");
            continue;
        };
        let extension = Path::new(path)
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let mime = match extension.as_str() {
            "png" => "image/png",
            "jpg" | "jpeg" => "image/jpeg",
            "gif" => "image/gif",
            "webp" => "image/webp",
            "bmp" => "image/bmp",
            other => {
                eprintln!("忽略未知扩展名的图片：{path}（{other}）");
                continue;
            }
        };
        images.push(InlineImage {
            url: url.to_owned(),
            mime: mime.to_owned(),
            bytes: std::fs::read(path)?,
        });
    }

    let request = RenderRequest {
        html,
        viewport: ViewportSpec {
            width: 900,
            height: 1400,
            ..Default::default()
        },
        images,
        limits: RenderLimits::default(),
    };

    let started = Instant::now();
    let result = blitz_render::render(&request)?;
    let elapsed = started.elapsed();

    println!("渲染耗时 {:.1} ms", elapsed.as_secs_f64() * 1000.0);
    println!(
        "画布 {}x{}，内容高度 {:.1} CSS px",
        result.width, result.height, result.content_height
    );
    println!(
        "链接 {} 个，被拦截资源 {} 个",
        result.links.len(),
        result.blocked_resources.len()
    );
    for link in &result.links {
        println!(
            "  链接 ({:.1}, {:.1}) {:.1}x{:.1} -> {}",
            link.x, link.y, link.width, link.height, link.href
        );
    }
    for item in &result.blocked_resources {
        println!("  拦截 {:?} -> {}", item.reason, item.url);
    }

    let total = result.width as usize * result.height as usize;
    let opaque = result.pixels.chunks_exact(4).filter(|px| px[3] > 0).count();
    println!(
        "非透明像素 {opaque}/{total}（{:.1}%）",
        100.0 * opaque as f64 / total as f64
    );

    if let Some(dir) = Path::new(&output_path).parent() {
        std::fs::create_dir_all(dir)?;
    }
    image::save_buffer_with_format(
        &output_path,
        &composite_over_white(&result.pixels),
        result.width,
        result.height,
        image::ExtendedColorType::Rgba8,
        image::ImageFormat::Png,
    )?;
    println!("已写入 {output_path}");

    Ok(())
}

/// 把预乘 alpha 的 RGBA 合成到白底上，方便直接查看。
fn composite_over_white(pixels: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(pixels.len());
    for px in pixels.chunks_exact(4) {
        let remain = 255 - px[3] as u32;
        for channel in &px[0..3] {
            output.push(((*channel as u32 * 255 + 255 * remain) / 255) as u8);
        }
        output.push(255);
    }
    output
}
