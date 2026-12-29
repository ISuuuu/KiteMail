//! 写信正文的四种格式（富文本 / Markdown / HTML / 纯文本）互转。
//!
//! WP-10-3：Windows 版正文编辑区是一个多行文本框（`gpui-kit` 只提供
//! `Textarea`，没有原版 GTK 版的所见即所得 `RichEditor`），所以「格式」在
//! 这里表现为**同一个正文的四种表示**：切换格式时把当前正文转换到目标表示，
//! 用户因此能够在不离开写信器的情况下对照「写出来的样子」和「发出去的样子」。
//!
//! 转换一律经过 HTML 中转（四种表示都能写出、也都能读回的公共形态），
//! 与原版 `src/ui/compose/format.rs::on_load_as` 的做法一致。
//!
//! 这里实现的是**邮件写信场景够用**的 CommonMark 子集 + 常见 HTML 标签子集，
//! 不追求完整的 CommonMark 兼容（表格、脚注、定义列表等留给原版
//! `src/mail/markdown/` 的完整移植，见 WP-12）。

use std::fmt::Write as _;

use markup5ever_rcdom::{Handle, NodeData};

use crate::html_sanitize::{self, CssSanitizeMode};

/// 写信正文的四种格式。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ComposeFormat {
    /// 富文本：按语法边写边排版，发出的是 HTML。
    #[default]
    Rich,
    /// Markdown：写 Markdown 源，发出的是排版后的邮件。
    Markdown,
    /// HTML：手写邮件的 HTML 源。
    Html,
    /// 纯文本：完全不排版，语法标记原样保留。
    Plain,
}

impl ComposeFormat {
    /// 四种格式的展示顺序（与原版菜单一致）。
    pub const ALL: [ComposeFormat; 4] = [
        ComposeFormat::Rich,
        ComposeFormat::Markdown,
        ComposeFormat::Html,
        ComposeFormat::Plain,
    ];

    /// 界面上显示的格式名。
    pub fn label(self) -> &'static str {
        match self {
            Self::Rich => "富文本",
            Self::Markdown => "Markdown",
            Self::Html => "HTML 源码",
            Self::Plain => "纯文本",
        }
    }

    /// 格式切换菜单里一行说明。
    pub fn hint(self) -> &'static str {
        match self {
            Self::Rich => "边写边排版，发出的是 HTML",
            Self::Markdown => "按 Markdown 语法书写，发出的是排版后的邮件",
            Self::Html => "直接手写邮件的 HTML 源码",
            Self::Plain => "完全不排版，语法标记原样保留",
        }
    }

    /// 是否提供加粗 / 斜体 / 列表等语法插入按钮。
    ///
    /// 富文本与 Markdown 共用同一套 Markdown 语法工具条；HTML 源码与纯文本
    /// 模式直接编辑正文。
    pub fn has_format_toolbar(self) -> bool {
        matches!(self, Self::Rich | Self::Markdown)
    }

    /// 存档 / 配置里使用的稳定标识。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rich => "rich",
            Self::Markdown => "markdown",
            Self::Html => "html",
            Self::Plain => "plain",
        }
    }

    /// 由 [`Self::as_str`] 的标识还原，未知值退回默认格式。
    pub fn from_str_lossy(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "markdown" | "md" => Self::Markdown,
            "html" => Self::Html,
            "plain" | "text" => Self::Plain,
            _ => Self::Rich,
        }
    }
}

/// 把正文从一种格式转换到另一种格式。
///
/// `body` 是当前编辑区里的原文；返回目标格式下的文本。同一格式之间是恒等转换。
pub fn convert(body: &str, from: ComposeFormat, to: ComposeFormat) -> String {
    if from == to {
        return body.to_string();
    }
    // 统一先归一到 HTML（四种格式的共同中转形态），再落到目标格式。
    let html = match from {
        ComposeFormat::Markdown => markdown_to_html(body),
        ComposeFormat::Plain => plain_to_html(body),
        // 旧草稿和从其他模式切来的富文本可直接保存 HTML。
        // 手输正文使用工具条插入的标记，并保留手动换行。
        ComposeFormat::Rich => {
            if looks_like_html(body) {
                body.to_string()
            } else {
                render_markdown(body, true)
            }
        }
        ComposeFormat::Html => body.to_string(),
    };
    match to {
        // 富文本编辑区与 Markdown 共用 Markdown 语法：从 HTML 切过来时先转成
        // Markdown 文本，避免把裸 HTML 留在编辑区里与 `**` 等标记混写。
        ComposeFormat::Rich => {
            if from == ComposeFormat::Markdown {
                body.to_string()
            } else {
                html_to_markdown(&html)
            }
        }
        ComposeFormat::Html => html,
        ComposeFormat::Markdown => html_to_markdown(&html),
        ComposeFormat::Plain => html_to_plain(&html),
    }
}

/// 粗略判断一段正文是不是 HTML（用于富文本模式的兜底）。
pub fn looks_like_html(body: &str) -> bool {
    let trimmed = body.trim_start();
    if !trimmed.starts_with('<') {
        return false;
    }
    // `<` 后面紧跟标签名或 `/` 才算标签，避免把 "<3"、"a < b" 当成 HTML。
    let rest = &trimmed[1..];
    let mut chars = rest.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() => true,
        Some('/') | Some('!') => true,
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Markdown -> HTML
// ---------------------------------------------------------------------------

/// 行内元素占位符的私有区字符（处理代码段时先取出，避免二次解析）。
const PLACEHOLDER: char = '\u{E000}';

/// 把 Markdown 原文转成邮件可用的 HTML（块级 + 行内，CommonMark 常用子集）。
pub fn markdown_to_html(md: &str) -> String {
    render_markdown(md, false)
}

fn render_markdown(md: &str, hard_breaks: bool) -> String {
    let normalized = md.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    let mut out = String::new();
    let mut i = 0usize;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim_start();

        // 围栏代码块。
        if let Some(fence) = fence_open(trimmed) {
            i += 1;
            let mut code = String::new();
            while i < lines.len() && !is_fence_close(lines[i].trim_start(), fence) {
                code.push_str(lines[i]);
                code.push('\n');
                i += 1;
            }
            // 吃掉收尾围栏。
            if i < lines.len() {
                i += 1;
            }
            out.push_str("<pre style=\"margin:0 0 12px;padding:8px 10px;background:#f4f4f5;border-radius:4px;overflow:auto\"><code>");
            out.push_str(&escape_html(&code));
            out.push_str("</code></pre>\n");
            continue;
        }

        // 水平分割线。
        if is_hr(trimmed) {
            out.push_str("<hr>\n");
            i += 1;
            continue;
        }

        // GFM 表格：表头行 + 分隔行（可选后续数据行）。
        if let Some(table) = parse_table_start(&lines, i) {
            i = table.body_start;
            let mut body_rows: Vec<Vec<String>> = Vec::new();
            while i < lines.len() {
                let cur = lines[i];
                let t = cur.trim_start();
                if t.is_empty()
                    || !t.contains('|')
                    || fence_open(t).is_some()
                    || is_hr(t)
                    || heading(t).is_some()
                    || t.starts_with('>')
                    || bullet_item(t).is_some()
                    || ordered_item(t).is_some()
                {
                    break;
                }
                body_rows.push(split_table_row(cur));
                i += 1;
            }
            let col_count = table.headers.len();
            out.push_str(
                "<table style=\"border-collapse:collapse;margin:0 0 12px\">\n<thead>\n<tr>",
            );
            for (col, cell) in table.headers.iter().enumerate() {
                let align = table.aligns.get(col).copied().flatten().unwrap_or("left");
                let _ = write!(
                    out,
                    "<th style=\"border:1px solid #d4d4d8;padding:6px 10px;background:#f4f4f5;text-align:{align}\">{}</th>",
                    inline(cell)
                );
            }
            out.push_str("</tr>\n</thead>\n");
            if !body_rows.is_empty() {
                out.push_str("<tbody>\n");
                for row in &body_rows {
                    out.push_str("<tr>");
                    for col in 0..col_count {
                        let cell = row.get(col).map(String::as_str).unwrap_or("");
                        let align = table.aligns.get(col).copied().flatten().unwrap_or("left");
                        let _ = write!(
                            out,
                            "<td style=\"border:1px solid #d4d4d8;padding:6px 10px;text-align:{align}\">{}</td>",
                            inline(cell)
                        );
                    }
                    out.push_str("</tr>\n");
                }
                out.push_str("</tbody>\n");
            }
            out.push_str("</table>\n");
            continue;
        }

        // 标题。
        if let Some((level, text)) = heading(trimmed) {
            out.push_str(&format!("<h{level}>{}</h{level}>\n", inline(text)));
            i += 1;
            continue;
        }

        // 引用块：把连续的 `>` 行收集起来递归转换。
        if trimmed.starts_with('>') {
            let mut inner = String::new();
            while i < lines.len() {
                let cur = lines[i].trim_start();
                if !cur.starts_with('>') {
                    break;
                }
                let stripped = cur[1..].strip_prefix(' ').unwrap_or(&cur[1..]);
                inner.push_str(stripped);
                inner.push('\n');
                i += 1;
            }
            out.push_str("<blockquote style=\"margin:0 0 12px;padding-left:10px;border-left:3px solid #d4d4d8;color:#52525b\">");
            out.push_str(render_markdown(inner.trim_end(), hard_breaks).trim_end());
            out.push_str("</blockquote>\n");
            continue;
        }

        // 无序列表。
        if bullet_item(trimmed).is_some() {
            out.push_str("<ul style=\"margin:0 0 12px;padding-left:22px\">\n");
            while i < lines.len() {
                let cur = lines[i].trim_start();
                match bullet_item(cur) {
                    Some(text) => {
                        out.push_str(&format!("<li>{}</li>\n", inline(text)));
                        i += 1;
                    }
                    None => break,
                }
            }
            out.push_str("</ul>\n");
            continue;
        }

        // 有序列表。
        if ordered_item(trimmed).is_some() {
            out.push_str("<ol style=\"margin:0 0 12px;padding-left:22px\">\n");
            while i < lines.len() {
                let cur = lines[i].trim_start();
                match ordered_item(cur) {
                    Some(text) => {
                        out.push_str(&format!("<li>{}</li>\n", inline(text)));
                        i += 1;
                    }
                    None => break,
                }
            }
            out.push_str("</ol>\n");
            continue;
        }

        // 空行：跳过。
        if trimmed.is_empty() {
            i += 1;
            continue;
        }

        // 段落：收集到空行或下一个块级元素开头为止。
        let mut para = String::new();
        while i < lines.len() {
            let cur = lines[i];
            let t = cur.trim_start();
            if t.is_empty()
                || fence_open(t).is_some()
                || is_hr(t)
                || parse_table_start(&lines, i).is_some()
                || heading(t).is_some()
                || t.starts_with('>')
                || bullet_item(t).is_some()
                || ordered_item(t).is_some()
            {
                break;
            }
            if !para.is_empty() {
                para.push('\n');
            }
            para.push_str(cur.trim_end());
            i += 1;
        }
        let para = inline(&para);
        let para = if hard_breaks {
            para.replace('\n', "<br>")
        } else {
            para
        };
        out.push_str(&format!("<p style=\"margin:0 0 12px\">{para}</p>\n"));
    }
    out.trim_end().to_string()
}

/// 围栏代码块的开头：返回围栏字符（`` ` `` 或 `~`）与长度。
fn fence_open(line: &str) -> Option<char> {
    ['`', '~']
        .into_iter()
        .find(|&ch| line.len() >= 3 && line.chars().take(3).all(|c| c == ch))
}

/// 是否是该围栏代码块的收尾行。
fn is_fence_close(line: &str, fence: char) -> bool {
    !line.is_empty() && line.chars().all(|c| c == fence) && line.chars().count() >= 3
}

/// 水平分割线（`---` / `***` / `___`，至少三个）。
fn is_hr(line: &str) -> bool {
    let compact: String = line.chars().filter(|c| !c.is_whitespace()).collect();
    compact.len() >= 3
        && ['-', '*', '_']
            .iter()
            .any(|ch| compact.chars().all(|c| c == *ch))
}

/// 拆分一行 Markdown 表格单元格（忽略反斜杠转义的 `\|`）。
fn split_table_row(line: &str) -> Vec<String> {
    let mut s = line.trim();
    if let Some(rest) = s.strip_prefix('|') {
        s = rest;
    }
    if let Some(rest) = s.strip_suffix('|') {
        // 避免去掉转义的 `\|`。
        let backslashes = rest.bytes().rev().take_while(|&b| b == b'\\').count();
        if backslashes % 2 == 0 {
            s = rest;
        }
    }
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(&'|') = chars.peek() {
                chars.next();
                cur.push('|');
                continue;
            }
        }
        if ch == '|' {
            cells.push(cur.trim().to_string());
            cur.clear();
        } else {
            cur.push(ch);
        }
    }
    cells.push(cur.trim().to_string());
    cells
}

/// 解析 GFM 表格分隔行（如 `| --- | :---: | ---: |`），返回每列对齐方式。
fn parse_table_separator(line: &str) -> Option<Vec<Option<&'static str>>> {
    let trimmed = line.trim();
    if !trimmed.contains('|') {
        return None;
    }
    let cells = split_table_row(trimmed);
    if cells.is_empty() {
        return None;
    }
    let mut aligns = Vec::with_capacity(cells.len());
    for cell in cells {
        if cell.is_empty() {
            return None;
        }
        let left_colon = cell.starts_with(':');
        let right_colon = cell.ends_with(':');
        let inner = cell.strip_prefix(':').unwrap_or(&cell);
        let dashes = inner.strip_suffix(':').unwrap_or(inner);
        if dashes.is_empty() || !dashes.bytes().all(|b| b == b'-') {
            return None;
        }
        let align = match (left_colon, right_colon) {
            (true, true) => Some("center"),
            (true, false) => Some("left"),
            (false, true) => Some("right"),
            (false, false) => None,
        };
        aligns.push(align);
    }
    Some(aligns)
}

struct TableStart {
    headers: Vec<String>,
    aligns: Vec<Option<&'static str>>,
    body_start: usize,
}

/// 检测 `lines[idx]` 是否是 GFM 表格开头（表头行 + 分隔行），成功时返回表头、列对齐与数据行起始下标。
fn parse_table_start(lines: &[&str], idx: usize) -> Option<TableStart> {
    let header_line = lines.get(idx)?;
    let sep_line = lines.get(idx + 1)?;
    if !header_line.contains('|') {
        return None;
    }
    let aligns = parse_table_separator(sep_line)?;
    let headers = split_table_row(header_line);
    if headers.len() != aligns.len() || headers.is_empty() {
        return None;
    }
    Some(TableStart {
        headers,
        aligns,
        body_start: idx + 2,
    })
}

/// 写信 Markdown 图片 URI 白名单：在 `html_sanitize::is_safe_markdown_image_uri`
/// （`http://` / `https://` / 安全位图 `data:image/*`）之外，额外允许本地内联图片占位协议
/// `kitemail-inline://<id>`（仅限安全标识符字符）。
fn is_safe_markdown_image_src(raw: &str) -> bool {
    if html_sanitize::is_safe_markdown_image_uri(raw) {
        return true;
    }
    let trimmed = raw.trim();
    const SCHEME: &str = "kitemail-inline://";
    let Some(prefix) = trimmed.get(..SCHEME.len()) else {
        return false;
    };
    if !prefix.eq_ignore_ascii_case(SCHEME) {
        return false;
    }
    let id = &trimmed[SCHEME.len()..];
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// ATX 标题：`## 文本`。
fn heading(line: &str) -> Option<(usize, &str)> {
    let level = line.chars().take_while(|c| *c == '#').count();
    if level == 0 || level > 6 {
        return None;
    }
    let rest = &line[level..];
    let text = rest.strip_prefix(' ').unwrap_or(rest);
    if rest.is_empty() {
        return Some((level, ""));
    }
    if !rest.starts_with(' ') {
        return None;
    }
    Some((level, text.trim_end()))
}

/// 无序列表项：返回去掉标记后的文本。
fn bullet_item(line: &str) -> Option<&str> {
    let rest = line
        .strip_prefix("- ")
        .or_else(|| line.strip_prefix("* "))
        .or_else(|| line.strip_prefix("+ "));
    rest.map(|text| text.trim_end())
}

/// 有序列表项：返回去掉 `1.` / `1)` 标记后的文本。
fn ordered_item(line: &str) -> Option<&str> {
    let digits = line.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits == 0 || digits > 9 {
        return None;
    }
    let rest = &line[digits..];
    let rest = rest
        .strip_prefix(". ")
        .or_else(|| rest.strip_prefix(") "))?;
    Some(rest.trim_end())
}

/// 行内元素转换：代码段 / 图片 / 链接 / 加粗 / 斜体 / 删除线 / 自动链接。
fn inline(text: &str) -> String {
    // 先把代码段抽出来占位，避免其中的 `*`、`_` 被当成强调标记。
    let mut codes: Vec<String> = Vec::new();
    let mut staged = String::new();
    let chars: Vec<char> = text.chars().collect();
    let mut idx = 0usize;
    while idx < chars.len() {
        if chars[idx] == '`' {
            let run = chars[idx..].iter().take_while(|c| **c == '`').count();
            let ticks = "`".repeat(run);
            let tail: String = chars[idx + run..].iter().collect();
            if let Some(end) = tail.find(&ticks) {
                let code: String = chars[idx + run..idx + run + tail[..end].chars().count()]
                    .iter()
                    .collect();
                staged.push(PLACEHOLDER);
                staged.push_str(&codes.len().to_string());
                staged.push(PLACEHOLDER);
                codes.push(format!(
                    "<code style=\"padding:1px 4px;background:#f4f4f5;border-radius:3px\">{}</code>",
                    escape_html(&code)
                ));
                idx = idx + run + tail[..end].chars().count() + run;
                continue;
            }
        }
        staged.push(chars[idx]);
        idx += 1;
    }

    let escaped = escape_html(&staged);
    let mut out = escaped;

    // 图片 ![alt](src) 先于链接处理，并把生成的标签放进 codes 占位，
    // 避免后续 replace_wrapped(..., "_", ...) 破坏 URL 或属性中的下划线。
    out = replace_pairs(&out, "![", "](", ")", |alt, src| {
        let trimmed = src.trim();
        if is_safe_markdown_image_src(trimmed) {
            let html = format!("<img src=\"{}\" alt=\"{}\">", trimmed, alt.trim());
            let idx = codes.len();
            codes.push(html);
            format!("{PLACEHOLDER}{idx}{PLACEHOLDER}")
        } else {
            alt.trim().to_string()
        }
    });
    out = replace_pairs(&out, "[", "](", ")", |label, href| {
        let trimmed = href.trim();
        if html_sanitize::is_safe_http_mailto_uri(trimmed, true) {
            let open_tag = format!("<a href=\"{trimmed}\">");
            let idx = codes.len();
            codes.push(open_tag);
            format!("{PLACEHOLDER}{idx}{PLACEHOLDER}{}</a>", label.trim())
        } else {
            label.trim().to_string()
        }
    });
    out = replace_wrapped(&out, "**", "<strong>", "</strong>");
    out = replace_wrapped(&out, "__", "<strong>", "</strong>");
    out = replace_wrapped(&out, "~~", "<s>", "</s>");
    out = replace_wrapped(&out, "*", "<em>", "</em>");
    out = replace_wrapped(&out, "_", "<em>", "</em>");

    // 还原占位的代码段。
    let mut restored = String::new();
    let mut iter = out.chars().peekable();
    while let Some(c) = iter.next() {
        if c == PLACEHOLDER {
            let mut num = String::new();
            while let Some(&next) = iter.peek() {
                if next == PLACEHOLDER {
                    iter.next();
                    break;
                }
                num.push(next);
                iter.next();
            }
            if let Ok(n) = num.parse::<usize>() {
                if let Some(html) = codes.get(n) {
                    restored.push_str(html);
                    continue;
                }
            }
            restored.push(c);
            restored.push_str(&num);
            continue;
        }
        restored.push(c);
    }
    restored
}

/// 把 `open ... mid ... close` 形式的成对语法转换成标签（用于 `[文字](链接)`）。
fn replace_pairs(
    text: &str,
    open: &str,
    mid: &str,
    close: &str,
    mut build: impl FnMut(&str, &str) -> String,
) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find(open) {
        let after_open = &rest[start + open.len()..];
        let Some(mid_at) = after_open.find(mid) else {
            break;
        };
        let inner = &after_open[..mid_at];
        let after_mid = &after_open[mid_at + mid.len()..];
        let Some(close_at) = after_mid.find(close) else {
            break;
        };
        let target = &after_mid[..close_at];
        if inner.trim().is_empty() || target.trim().is_empty() {
            break;
        }
        out.push_str(&rest[..start]);
        out.push_str(&build(inner, target));
        rest = &after_mid[close_at + close.len()..];
    }
    out.push_str(rest);
    out
}

/// 把成对的强调标记转换成标签（`**粗**` -> `<strong>粗</strong>`）。
fn replace_wrapped(text: &str, marker: &str, open: &str, close: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find(marker) {
        let after = &rest[start + marker.len()..];
        let Some(end) = after.find(marker) else {
            break;
        };
        let inner = &after[..end];
        if inner.trim().is_empty() {
            // `**` 后面紧跟另一个 `**`：原样保留，继续往后找。
            out.push_str(&rest[..start + marker.len()]);
            rest = after;
            continue;
        }
        out.push_str(&rest[..start]);
        out.push_str(open);
        out.push_str(inner);
        out.push_str(close);
        rest = &after[end + marker.len()..];
    }
    out.push_str(rest);
    out
}

// ---------------------------------------------------------------------------
// HTML -> Markdown / 纯文本
// ---------------------------------------------------------------------------

/// 把 HTML 转回 Markdown 源码。
pub fn html_to_markdown(html: &str) -> String {
    let mut writer = BlockWriter::new(MarkdownSink::default());
    scan_html(html, &mut writer);
    writer.finish()
}

/// 把 HTML 压平成纯文本（保留段落与换行，去掉所有标签）。
pub fn html_to_plain(html: &str) -> String {
    let mut writer = BlockWriter::new(PlainSink::default());
    scan_html(html, &mut writer);
    writer.finish()
}

/// 解析实际投递使用的干净 `text/plain` 正文：
/// - 若存在非空 `body_html`（富文本 / Markdown / HTML 模式），优先用 `html_to_plain(html)` 生成纯文本，
///   彻底避免将 Markdown 源码、`kitemail-inline://` 占位符或草稿物化后的 `data:image/...;base64,...` 写入 `text/plain`；
/// - 若 `body_html` 为 `None`（纯文本模式）或 `html_to_plain` 结果空白，则回退 `body_text`。
pub fn resolve_delivery_plain_text(body_text: &str, body_html: Option<&str>) -> String {
    if let Some(html) = body_html.filter(|h| !h.trim().is_empty()) {
        let plain = html_to_plain(html);
        if !plain.trim().is_empty() {
            return plain;
        }
        let raw_lower = body_text.to_ascii_lowercase();
        if looks_like_html(body_text)
            || raw_lower.contains("data:image/")
            || raw_lower.contains("kitemail-inline://")
        {
            return String::new();
        }
    }
    body_text.to_string()
}

/// 严格判断字符串是否以已知 HTML 标签开头，避免将 `<alice@example.com>` 等尖括号文本误判为 HTML。
fn looks_like_known_html_markup(s: &str) -> bool {
    let trimmed = s.trim_start();
    if !trimmed.starts_with('<') {
        return false;
    }
    let rest = &trimmed[1..];
    let rest = rest.strip_prefix('/').unwrap_or(rest);
    if rest.to_ascii_lowercase().starts_with("!doctype") {
        return true;
    }
    let name_end = rest
        .find(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/')
        .unwrap_or(rest.len());
    let tag = rest[..name_end].to_ascii_lowercase();
    matches!(
        tag.as_str(),
        "html"
            | "head"
            | "body"
            | "div"
            | "p"
            | "span"
            | "br"
            | "hr"
            | "img"
            | "a"
            | "b"
            | "strong"
            | "i"
            | "em"
            | "u"
            | "s"
            | "strike"
            | "del"
            | "ul"
            | "ol"
            | "li"
            | "blockquote"
            | "pre"
            | "code"
            | "table"
            | "thead"
            | "tbody"
            | "tfoot"
            | "tr"
            | "th"
            | "td"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "font"
            | "section"
            | "article"
            | "header"
            | "footer"
            | "main"
            | "figure"
            | "figcaption"
    )
}

/// 将历史草稿 / 模板 / 发件箱正文按记录的 `body_format` 无损升格为可载入富文本编辑器的 HTML。
///
/// - 空串或纯空白返回空串；
/// - `"html"`：直接返回（调用方进入编辑器前经 DOMPurify 清洗）；
/// - `"markdown"` | `"md"`：`markdown_to_html(body)`；
/// - `"plain"` | `"text"`：`plain_to_html(body)`；
/// - `"rich"` | `""` | 其他：若 `looks_like_known_html_markup(body)` 直接返回，否则用 `render_markdown(body, true)`（保留旧版 GPUI 写信器的单换行语义）。
pub fn upgrade_legacy_compose_body_to_html(body: &str, legacy_format: &str) -> String {
    if body.trim().is_empty() {
        return String::new();
    }
    match legacy_format.trim().to_ascii_lowercase().as_str() {
        "html" => body.to_string(),
        "markdown" | "md" => markdown_to_html(body),
        "plain" | "text" => plain_to_html(body),
        _ => {
            if looks_like_known_html_markup(body) {
                body.to_string()
            } else {
                render_markdown(body, true)
            }
        }
    }
}

fn is_forbidden_outbound_tag(tag_lower: &str) -> bool {
    matches!(
        tag_lower,
        "script"
            | "style"
            | "iframe"
            | "object"
            | "embed"
            | "applet"
            | "form"
            | "input"
            | "button"
            | "textarea"
            | "select"
            | "meta"
            | "link"
            | "base"
    )
}

fn is_safe_outbound_uri(raw: &str) -> bool {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control() && !c.is_whitespace())
        .collect();
    if cleaned.is_empty() {
        return false;
    }
    let lower = cleaned.to_ascii_lowercase();
    if lower.starts_with('#')
        || lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("mailto:")
        || lower.starts_with("cid:")
        || lower.starts_with("kitemail-inline://")
    {
        return true;
    }
    if let Some(rest) = lower.strip_prefix("data:image/") {
        return rest.starts_with("png;base64,")
            || rest.starts_with("jpeg;base64,")
            || rest.starts_with("jpg;base64,")
            || rest.starts_with("gif;base64,")
            || rest.starts_with("webp;base64,")
            || rest.starts_with("bmp;base64,");
    }
    false
}

/// 清理编辑器导出的内部属性（如 `data-km-inline-id`、`data-km-sig`、`data-km-quote`），
/// 并执行出站危险标签/事件属性/不安全 URI 过滤；空内容（不含 `<img`/`<hr`/`<table`）返回 `None`。
pub fn normalize_outbound_compose_html(html: &str) -> Option<String> {
    if html.trim().is_empty() {
        return None;
    }
    let dom = html_sanitize::parse_html_fragment(html);
    let root_children = html_sanitize::fragment_root_children(&dom);
    let mut has_rich_void_or_table = false;
    let mut cleaned = String::with_capacity(html.len());
    for child in &root_children {
        serialize_without_internal_compose_attrs(
            child,
            &mut cleaned,
            &mut has_rich_void_or_table,
            0,
        );
    }
    drop(root_children);
    html_sanitize::drop_rcdom(dom);
    let plain = html_to_plain(&cleaned);
    if plain.trim().is_empty() && !has_rich_void_or_table {
        return None;
    }
    Some(cleaned)
}

fn serialize_without_internal_compose_attrs(
    node: &Handle,
    out: &mut String,
    has_rich_void_or_table: &mut bool,
    depth: usize,
) {
    if depth >= html_sanitize::MAX_DOM_DEPTH {
        return;
    }
    match &node.data {
        NodeData::Text { contents } => {
            out.push_str(&html_sanitize::escape_html_text(&contents.borrow()));
        }
        NodeData::Element { name, attrs, .. } => {
            let local = name.local.as_ref();
            let local_lower = local.to_ascii_lowercase();
            if is_forbidden_outbound_tag(&local_lower) {
                return;
            }
            if matches!(local_lower.as_str(), "img" | "hr" | "table") {
                *has_rich_void_or_table = true;
            }
            out.push('<');
            out.push_str(local);
            for attr in attrs.borrow().iter() {
                let attr_name = html_sanitize::attr_name_str(attr);
                let attr_lower = attr_name.to_ascii_lowercase();
                if matches!(
                    attr_lower.as_str(),
                    "data-km-inline-id" | "data-km-sig" | "data-km-quote" | "srcdoc"
                ) || html_sanitize::is_event_handler_attr(&attr_lower)
                {
                    continue;
                }
                if matches!(
                    attr_lower.as_str(),
                    "href" | "src" | "action" | "formaction" | "xlink:href"
                ) && !is_safe_outbound_uri(&attr.value)
                {
                    continue;
                }
                out.push(' ');
                out.push_str(&attr_name);
                out.push_str("=\"");
                out.push_str(&html_sanitize::escape_html_attr(&attr.value));
                out.push('"');
            }
            out.push('>');
            if html_sanitize::is_void_html_tag(&local_lower) {
                return;
            }
            for child in node.children.borrow().iter() {
                serialize_without_internal_compose_attrs(
                    child,
                    out,
                    has_rich_void_or_table,
                    depth + 1,
                );
            }
            let _ = write!(out, "</{local}>");
        }
        _ => {
            for child in node.children.borrow().iter() {
                serialize_without_internal_compose_attrs(
                    child,
                    out,
                    has_rich_void_or_table,
                    depth + 1,
                );
            }
        }
    }
}

/// 把纯文本折成 HTML（空行分段，段内换行用 `<br>`）。
pub fn plain_to_html(text: &str) -> String {
    let normalized = text.replace("\r\n", "\n");
    let mut out = String::new();
    for block in normalized.split("\n\n") {
        let block = block.trim_matches('\n');
        if block.trim().is_empty() {
            continue;
        }
        let body = escape_html(block).replace('\n', "<br>");
        out.push_str(&format!("<p style=\"margin:0 0 12px\">{body}</p>\n"));
    }
    out.trim_end().to_string()
}

/// 输出目标（Markdown 源码或纯文本）的差异只在这几个钩子上。
trait Sink {
    fn text(&mut self, text: &str);
    fn newline(&mut self);
    /// 结构性换行（列表项之间、块内换行），不带 Markdown 的硬换行空格。
    fn newline_break(&mut self);
    fn blank_line(&mut self);
    fn open_inline(&mut self, kind: InlineKind);
    fn close_inline(&mut self, kind: InlineKind);
    fn open_block(&mut self, kind: BlockKind);
    fn close_block(&mut self, kind: BlockKind);
    fn image(&mut self, alt: &str, src: &str);
    fn table(&mut self, rows: &[Vec<String>]);
    fn is_markdown(&self) -> bool;
    fn finish(self: Box<Self>) -> String;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InlineKind {
    Strong,
    Em,
    Strike,
    Code,
    Link,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BlockKind {
    Heading(usize),
    BulletList,
    OrderedList,
    /// 列表项；`true` 表示它属于有序列表。
    Item(bool),
    Quote,
    Pre,
    Rule,
}

/// 逐块输出的游标：负责在块与块之间补空行，避免出现连续三行空白。
struct BlockWriter {
    sink: Box<dyn Sink>,
    /// 上一个输出字符是否是换行，用于判断当前是否已经在行首。
    at_line_start: bool,
}

impl BlockWriter {
    fn new(sink: impl Sink + 'static) -> Self {
        Self {
            sink: Box::new(sink),
            at_line_start: true,
        }
    }

    fn text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.sink.text(text);
        self.at_line_start = text.ends_with('\n');
    }

    fn block_boundary(&mut self) {
        if !self.at_line_start {
            self.sink.blank_line();
            self.at_line_start = true;
        }
    }

    /// 只保证当前在行首（换一行但不空行，列表项之间用这个）。
    fn line_start(&mut self) {
        if !self.at_line_start {
            self.sink.newline_break();
            self.at_line_start = true;
        }
    }

    fn finish(mut self) -> String {
        self.block_boundary();
        self.sink.finish()
    }
}

/// Markdown 输出：强调用标记符号，块用 `- ` / `1. ` / `> ` / 围栏。
#[derive(Default)]
struct MarkdownSink {
    out: String,
    /// 当前是否在引用块内（引用块里的每行都要带 `> `）。
    quote_depth: usize,
}

impl MarkdownSink {
    fn ensure_line_start(&mut self) {
        if !self.out.is_empty() && !self.out.ends_with('\n') {
            self.out.push('\n');
            self.push_quote_prefix();
        }
    }

    fn push_quote_prefix(&mut self) {
        for _ in 0..self.quote_depth {
            self.out.push_str("> ");
        }
    }
}

impl Sink for MarkdownSink {
    fn text(&mut self, text: &str) {
        self.out.push_str(text);
    }

    fn newline(&mut self) {
        // 行内换行在 Markdown 里是行尾两个空格 + 换行。
        if self.out.ends_with('\n') {
            return;
        }
        self.out.push_str("  \n");
        self.push_quote_prefix();
    }

    fn newline_break(&mut self) {
        if self.out.ends_with('\n') {
            return;
        }
        self.out.push('\n');
        self.push_quote_prefix();
    }

    fn blank_line(&mut self) {
        while self.out.ends_with('\n') || self.out.ends_with(' ') {
            self.out.pop();
        }
        if !self.out.is_empty() {
            self.out.push_str("\n\n");
            self.push_quote_prefix();
        }
    }

    fn open_inline(&mut self, kind: InlineKind) {
        self.out.push_str(match kind {
            InlineKind::Strong => "**",
            InlineKind::Em => "*",
            InlineKind::Strike => "~~",
            InlineKind::Code => "`",
            InlineKind::Link => "[",
        });
    }

    fn close_inline(&mut self, kind: InlineKind) {
        self.out.push_str(match kind {
            InlineKind::Strong => "**",
            InlineKind::Em => "*",
            InlineKind::Strike => "~~",
            InlineKind::Code => "`",
            InlineKind::Link => "]",
        });
    }

    fn open_block(&mut self, kind: BlockKind) {
        match kind {
            BlockKind::Heading(level) => {
                self.ensure_line_start();
                self.out.push_str(&"#".repeat(level));
                self.out.push(' ');
            }
            BlockKind::Item(ordered) => {
                self.ensure_line_start();
                let marker = if ordered { "1. " } else { "- " };
                self.out.push_str(marker);
            }
            BlockKind::Quote => {
                self.ensure_line_start();
                self.quote_depth += 1;
                self.out.push_str("> ");
            }
            BlockKind::Rule => {
                self.ensure_line_start();
                self.out.push_str("---");
            }
            BlockKind::Pre => {
                self.ensure_line_start();
                self.out.push_str("```\n");
            }
            BlockKind::BulletList | BlockKind::OrderedList => {}
        }
    }

    fn close_block(&mut self, kind: BlockKind) {
        match kind {
            BlockKind::Pre => {
                self.ensure_line_start();
                self.out.push_str("```\n");
            }
            BlockKind::Heading(_) | BlockKind::Item(_) => self.ensure_line_start(),
            BlockKind::Quote => {
                self.quote_depth = self.quote_depth.saturating_sub(1);
                self.ensure_line_start();
            }
            BlockKind::BulletList | BlockKind::OrderedList | BlockKind::Rule => {}
        }
    }

    fn image(&mut self, alt: &str, src: &str) {
        self.out.push_str(&format!("![{alt}]({src})"));
    }

    fn table(&mut self, rows: &[Vec<String>]) {
        let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
        if cols == 0 || rows.is_empty() {
            return;
        }
        let format_row = |row: &[String]| {
            let mut line = String::from("|");
            for col in 0..cols {
                let raw = row.get(col).map(String::as_str).unwrap_or("");
                let escaped = raw.replace('|', "\\|");
                line.push(' ');
                line.push_str(&escaped);
                line.push_str(" |");
            }
            line
        };
        self.ensure_line_start();
        self.out.push_str(&format_row(&rows[0]));
        self.out.push('\n');
        self.push_quote_prefix();
        self.out.push('|');
        for _ in 0..cols {
            self.out.push_str(" --- |");
        }
        for row in &rows[1..] {
            self.out.push('\n');
            self.push_quote_prefix();
            self.out.push_str(&format_row(row));
        }
    }

    fn is_markdown(&self) -> bool {
        true
    }

    fn finish(mut self: Box<Self>) -> String {
        while self.out.ends_with('\n') || self.out.ends_with(' ') {
            self.out.pop();
        }
        self.out
    }
}

/// 纯文本输出：没有标记符号，块之间用空行分隔。
#[derive(Default)]
struct PlainSink {
    out: String,
}

impl PlainSink {
    fn ensure_line_start(&mut self) {
        if !self.out.is_empty() && !self.out.ends_with('\n') {
            self.out.push('\n');
        }
    }
}

impl Sink for PlainSink {
    fn text(&mut self, text: &str) {
        self.out.push_str(text);
    }

    fn newline(&mut self) {
        self.ensure_line_start();
    }

    fn newline_break(&mut self) {
        self.ensure_line_start();
    }

    fn blank_line(&mut self) {
        while self.out.ends_with('\n') || self.out.ends_with(' ') {
            self.out.pop();
        }
        if !self.out.is_empty() {
            self.out.push_str("\n\n");
        }
    }

    fn open_inline(&mut self, _kind: InlineKind) {}

    fn close_inline(&mut self, _kind: InlineKind) {}

    fn open_block(&mut self, kind: BlockKind) {
        match kind {
            BlockKind::Item(_) => {
                self.ensure_line_start();
                self.out.push_str("- ");
            }
            BlockKind::Quote => {
                self.ensure_line_start();
                self.out.push_str("> ");
            }
            BlockKind::BulletList
            | BlockKind::OrderedList
            | BlockKind::Pre
            | BlockKind::Heading(_)
            | BlockKind::Rule => {}
        }
    }

    fn close_block(&mut self, kind: BlockKind) {
        match kind {
            BlockKind::Heading(_) | BlockKind::Item(_) => self.ensure_line_start(),
            BlockKind::Rule => {
                self.ensure_line_start();
                self.out.push_str("---");
            }
            _ => {}
        }
    }

    fn image(&mut self, alt: &str, _src: &str) {
        self.out.push_str(alt);
    }

    fn table(&mut self, rows: &[Vec<String>]) {
        for (idx, row) in rows.iter().enumerate() {
            if idx > 0 {
                self.ensure_line_start();
            }
            self.out.push_str(&row.join("\t"));
        }
    }

    fn is_markdown(&self) -> bool {
        false
    }

    fn finish(mut self: Box<Self>) -> String {
        while self.out.ends_with('\n') || self.out.ends_with(' ') {
            self.out.pop();
        }
        self.out
    }
}

/// 基于 HTML5 DOM 扫描 HTML：只认识写信场景里会出现的标签，脚本/样式等非正文块整块丢弃，
/// 其余未知标签保留其文本。
fn scan_html(html: &str, writer: &mut BlockWriter) {
    struct WalkState {
        pre_depth: usize,
        list_stack: Vec<bool>,
    }

    fn walk(
        node: &Handle,
        writer: &mut BlockWriter,
        state: &mut WalkState,
        remaining_depth: usize,
    ) {
        if remaining_depth == 0 {
            return;
        }
        match &node.data {
            NodeData::Document | NodeData::Doctype { .. } => {
                for child in node.children.borrow().iter() {
                    walk(child, writer, state, remaining_depth - 1);
                }
            }
            NodeData::Comment { .. } | NodeData::ProcessingInstruction { .. } => {}
            NodeData::Text { contents } => {
                let raw = contents.borrow();
                let text = if state.pre_depth == 0 {
                    collapse_whitespace(&raw)
                } else {
                    raw.replace('\u{00A0}', " ")
                };
                if !text.is_empty() {
                    writer.text(&text);
                }
            }
            NodeData::Element { name, attrs, .. } => {
                let tag = name.local.as_ref().to_ascii_lowercase();
                if matches!(
                    tag.as_str(),
                    "script"
                        | "style"
                        | "head"
                        | "noscript"
                        | "template"
                        | "svg"
                        | "math"
                        | "iframe"
                        | "object"
                ) {
                    return;
                }
                match tag.as_str() {
                    "p" | "div" | "section" | "article" => {
                        writer.block_boundary();
                        for child in node.children.borrow().iter() {
                            walk(child, writer, state, remaining_depth - 1);
                        }
                        writer.block_boundary();
                    }
                    "br" => {
                        writer.sink.newline();
                        writer.at_line_start = true;
                    }
                    "hr" => {
                        writer.block_boundary();
                        writer.sink.open_block(BlockKind::Rule);
                        writer.sink.close_block(BlockKind::Rule);
                        writer.at_line_start = false;
                        writer.block_boundary();
                    }
                    "table" => {
                        let as_md = writer.sink.is_markdown();
                        let mut rows: Vec<Vec<String>> = Vec::new();
                        collect_table_rows(node, &mut rows, as_md, remaining_depth - 1);
                        if !rows.is_empty() {
                            writer.block_boundary();
                            writer.sink.table(&rows);
                            writer.at_line_start = false;
                            writer.block_boundary();
                        }
                    }
                    "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                        writer.block_boundary();
                        let level = tag[1..].parse::<usize>().unwrap_or(1);
                        writer.sink.open_block(BlockKind::Heading(level));
                        writer.at_line_start = true;
                        for child in node.children.borrow().iter() {
                            walk(child, writer, state, remaining_depth - 1);
                        }
                        writer.sink.close_block(BlockKind::Heading(level));
                        writer.block_boundary();
                    }
                    "ul" => {
                        writer.block_boundary();
                        state.list_stack.push(false);
                        writer.sink.open_block(BlockKind::BulletList);
                        for child in node.children.borrow().iter() {
                            walk(child, writer, state, remaining_depth - 1);
                        }
                        state.list_stack.pop();
                        writer.sink.close_block(BlockKind::BulletList);
                        writer.block_boundary();
                    }
                    "ol" => {
                        writer.block_boundary();
                        state.list_stack.push(true);
                        writer.sink.open_block(BlockKind::OrderedList);
                        for child in node.children.borrow().iter() {
                            walk(child, writer, state, remaining_depth - 1);
                        }
                        state.list_stack.pop();
                        writer.sink.close_block(BlockKind::OrderedList);
                        writer.block_boundary();
                    }
                    "li" => {
                        let ordered = *state.list_stack.last().unwrap_or(&false);
                        writer.line_start();
                        writer.sink.open_block(BlockKind::Item(ordered));
                        writer.at_line_start = false;
                        for child in node.children.borrow().iter() {
                            walk(child, writer, state, remaining_depth - 1);
                        }
                        writer.sink.close_block(BlockKind::Item(ordered));
                        writer.at_line_start = true;
                    }
                    "blockquote" => {
                        writer.block_boundary();
                        writer.sink.open_block(BlockKind::Quote);
                        writer.at_line_start = false;
                        for child in node.children.borrow().iter() {
                            walk(child, writer, state, remaining_depth - 1);
                        }
                        writer.sink.close_block(BlockKind::Quote);
                        writer.block_boundary();
                    }
                    "pre" => {
                        writer.block_boundary();
                        writer.sink.open_block(BlockKind::Pre);
                        writer.at_line_start = true;
                        state.pre_depth += 1;
                        for child in node.children.borrow().iter() {
                            walk(child, writer, state, remaining_depth - 1);
                        }
                        state.pre_depth = state.pre_depth.saturating_sub(1);
                        writer.sink.close_block(BlockKind::Pre);
                        writer.block_boundary();
                    }
                    "strong" | "b" => {
                        writer.sink.open_inline(InlineKind::Strong);
                        for child in node.children.borrow().iter() {
                            walk(child, writer, state, remaining_depth - 1);
                        }
                        writer.sink.close_inline(InlineKind::Strong);
                    }
                    "em" | "i" => {
                        writer.sink.open_inline(InlineKind::Em);
                        for child in node.children.borrow().iter() {
                            walk(child, writer, state, remaining_depth - 1);
                        }
                        writer.sink.close_inline(InlineKind::Em);
                    }
                    "s" | "del" | "strike" => {
                        writer.sink.open_inline(InlineKind::Strike);
                        for child in node.children.borrow().iter() {
                            walk(child, writer, state, remaining_depth - 1);
                        }
                        writer.sink.close_inline(InlineKind::Strike);
                    }
                    "code" if state.pre_depth == 0 => {
                        writer.sink.open_inline(InlineKind::Code);
                        for child in node.children.borrow().iter() {
                            walk(child, writer, state, remaining_depth - 1);
                        }
                        writer.sink.close_inline(InlineKind::Code);
                    }
                    "a" => {
                        let href =
                            html_sanitize::find_attr(&attrs.borrow(), "href").map(str::to_string);
                        writer.sink.open_inline(InlineKind::Link);
                        for child in node.children.borrow().iter() {
                            walk(child, writer, state, remaining_depth - 1);
                        }
                        writer.sink.close_inline(InlineKind::Link);
                        if let Some(href) = href {
                            if !href.is_empty() {
                                writer.sink.text(&format!("({href})"));
                            }
                        }
                    }
                    "img" => {
                        let attrs_ref = attrs.borrow();
                        let src = html_sanitize::find_attr(&attrs_ref, "src").unwrap_or_default();
                        let alt = html_sanitize::find_attr(&attrs_ref, "alt").unwrap_or_default();
                        writer.sink.image(alt, src);
                    }
                    _ => {
                        for child in node.children.borrow().iter() {
                            walk(child, writer, state, remaining_depth - 1);
                        }
                    }
                }
            }
        }
    }

    let mut state = WalkState {
        pre_depth: 0,
        list_stack: Vec::new(),
    };
    let dom = html_sanitize::parse_html_document(html);
    walk(
        &dom.document,
        writer,
        &mut state,
        html_sanitize::MAX_DOM_DEPTH,
    );
}

fn render_table_cell(cell_node: &Handle, as_markdown: bool, remaining_depth: usize) -> String {
    fn walk_cell(
        node: &Handle,
        writer: &mut BlockWriter,
        pre_depth: &mut usize,
        remaining_depth: usize,
    ) {
        if remaining_depth == 0 {
            return;
        }
        match &node.data {
            NodeData::Document | NodeData::Doctype { .. } => {
                for child in node.children.borrow().iter() {
                    walk_cell(child, writer, pre_depth, remaining_depth - 1);
                }
            }
            NodeData::Comment { .. } | NodeData::ProcessingInstruction { .. } => {}
            NodeData::Text { contents } => {
                let raw = contents.borrow();
                let text = if *pre_depth == 0 {
                    collapse_whitespace(&raw)
                } else {
                    raw.replace('\u{00A0}', " ")
                };
                if !text.is_empty() {
                    writer.text(&text);
                }
            }
            NodeData::Element { name, attrs, .. } => {
                let tag = name.local.as_ref().to_ascii_lowercase();
                if matches!(
                    tag.as_str(),
                    "script"
                        | "style"
                        | "head"
                        | "noscript"
                        | "template"
                        | "svg"
                        | "math"
                        | "iframe"
                        | "object"
                ) {
                    return;
                }
                match tag.as_str() {
                    "br" => writer.text(" "),
                    "p" | "div" | "section" | "article" => {
                        for child in node.children.borrow().iter() {
                            walk_cell(child, writer, pre_depth, remaining_depth - 1);
                        }
                        writer.text(" ");
                    }
                    "strong" | "b" => {
                        writer.sink.open_inline(InlineKind::Strong);
                        for child in node.children.borrow().iter() {
                            walk_cell(child, writer, pre_depth, remaining_depth - 1);
                        }
                        writer.sink.close_inline(InlineKind::Strong);
                    }
                    "em" | "i" => {
                        writer.sink.open_inline(InlineKind::Em);
                        for child in node.children.borrow().iter() {
                            walk_cell(child, writer, pre_depth, remaining_depth - 1);
                        }
                        writer.sink.close_inline(InlineKind::Em);
                    }
                    "s" | "del" | "strike" => {
                        writer.sink.open_inline(InlineKind::Strike);
                        for child in node.children.borrow().iter() {
                            walk_cell(child, writer, pre_depth, remaining_depth - 1);
                        }
                        writer.sink.close_inline(InlineKind::Strike);
                    }
                    "code" => {
                        writer.sink.open_inline(InlineKind::Code);
                        *pre_depth += 1;
                        for child in node.children.borrow().iter() {
                            walk_cell(child, writer, pre_depth, remaining_depth - 1);
                        }
                        *pre_depth = pre_depth.saturating_sub(1);
                        writer.sink.close_inline(InlineKind::Code);
                    }
                    "a" => {
                        let href =
                            html_sanitize::find_attr(&attrs.borrow(), "href").map(str::to_string);
                        writer.sink.open_inline(InlineKind::Link);
                        for child in node.children.borrow().iter() {
                            walk_cell(child, writer, pre_depth, remaining_depth - 1);
                        }
                        writer.sink.close_inline(InlineKind::Link);
                        if let Some(href) = href {
                            if !href.is_empty() {
                                writer.sink.text(&format!("({href})"));
                            }
                        }
                    }
                    "img" => {
                        let attrs_ref = attrs.borrow();
                        let src = html_sanitize::find_attr(&attrs_ref, "src").unwrap_or_default();
                        let alt = html_sanitize::find_attr(&attrs_ref, "alt").unwrap_or_default();
                        writer.sink.image(alt, src);
                    }
                    _ => {
                        for child in node.children.borrow().iter() {
                            walk_cell(child, writer, pre_depth, remaining_depth - 1);
                        }
                    }
                }
            }
        }
    }

    let mut cell_writer = if as_markdown {
        BlockWriter::new(MarkdownSink::default())
    } else {
        BlockWriter::new(PlainSink::default())
    };
    let mut pre_depth = 0usize;
    for child in cell_node.children.borrow().iter() {
        walk_cell(
            child,
            &mut cell_writer,
            &mut pre_depth,
            remaining_depth.saturating_sub(1),
        );
    }
    cell_writer
        .finish()
        .replace(['\r', '\n'], " ")
        .trim()
        .to_string()
}

fn collect_table_rows(
    node: &Handle,
    rows: &mut Vec<Vec<String>>,
    as_markdown: bool,
    remaining_depth: usize,
) {
    if remaining_depth == 0 {
        return;
    }
    for child in node.children.borrow().iter() {
        if let NodeData::Element { name, .. } = &child.data {
            let tag = name.local.as_ref().to_ascii_lowercase();
            match tag.as_str() {
                "thead" | "tbody" | "tfoot" => {
                    collect_table_rows(child, rows, as_markdown, remaining_depth - 1);
                }
                "tr" => {
                    let mut cells = Vec::new();
                    for cell in child.children.borrow().iter() {
                        if let NodeData::Element {
                            name: cell_name, ..
                        } = &cell.data
                        {
                            let cell_tag = cell_name.local.as_ref().to_ascii_lowercase();
                            if matches!(cell_tag.as_str(), "th" | "td") {
                                cells.push(render_table_cell(
                                    cell,
                                    as_markdown,
                                    remaining_depth - 1,
                                ));
                            }
                        }
                    }
                    if !cells.is_empty() {
                        rows.push(cells);
                    }
                }
                _ => {}
            }
        }
    }
}

/// HTML 空白折叠：连续空白合成一个空格。
fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last_space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !last_space {
                out.push(' ');
                last_space = true;
            }
        } else {
            out.push(ch);
            last_space = false;
        }
    }
    out
}

/// HTML 转义（`& < > "`）。
fn escape_html(text: &str) -> String {
    html_sanitize::escape_html_attr(text)
}

fn is_safe_embed_srcset(val: &str) -> bool {
    let mut rest = val;
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == ',');
        if rest.is_empty() {
            return true;
        }
        let is_data = rest.len() >= 5 && rest[..5].eq_ignore_ascii_case("data:");
        let url_end = if is_data {
            rest.find(|c: char| c.is_ascii_whitespace())
                .unwrap_or(rest.len())
        } else {
            rest.find(|c: char| c.is_ascii_whitespace() || c == ',')
                .unwrap_or(rest.len())
        };
        let url = &rest[..url_end];
        if !html_sanitize::is_safe_embed_attr_uri("src", url) {
            return false;
        }
        rest = &rest[url_end..];
        if let Some(comma) = rest.find(',') {
            rest = &rest[comma + 1..];
        } else {
            return true;
        }
    }
}

fn write_embeddable_attrs(out: &mut String, attrs: &[html5ever::Attribute]) {
    for attr in attrs {
        let name = html_sanitize::attr_name_str(attr);
        let name_lower = name.to_ascii_lowercase();
        if html_sanitize::is_event_handler_attr(&name_lower) || name_lower == "srcdoc" {
            continue;
        }
        let val = attr.value.as_ref();
        if matches!(
            name_lower.as_str(),
            "href" | "src" | "action" | "formaction" | "poster" | "background" | "xlink:href"
        ) && !html_sanitize::is_safe_embed_attr_uri(&name_lower, val)
        {
            continue;
        }
        if name_lower == "srcset" && !is_safe_embed_srcset(val) {
            continue;
        }
        if name_lower == "style" {
            if html_sanitize::has_dangerous_inline_css(val) {
                continue;
            }
            let (sanitized_style, _) = html_sanitize::sanitize_css(val, CssSanitizeMode::EmbedSafe);
            let _ = write!(
                out,
                " style=\"{}\"",
                html_sanitize::escape_html_attr(&sanitized_style)
            );
            continue;
        }
        let _ = write!(
            out,
            " {}=\"{}\"",
            name,
            html_sanitize::escape_html_attr(val)
        );
    }
}

fn serialize_embeddable_node(
    node: &Handle,
    out: &mut String,
    emit_doctype: bool,
    remaining_depth: usize,
) {
    if remaining_depth == 0 {
        return;
    }
    match &node.data {
        NodeData::Document => {
            for child in node.children.borrow().iter() {
                serialize_embeddable_node(child, out, emit_doctype, remaining_depth - 1);
            }
        }
        NodeData::Doctype { name, .. } => {
            if emit_doctype && !name.is_empty() {
                let _ = write!(out, "<!DOCTYPE {}>", name.as_ref());
            }
        }
        NodeData::Text { contents } => {
            out.push_str(&html_sanitize::escape_html_text(&contents.borrow()));
        }
        NodeData::Comment { .. } | NodeData::ProcessingInstruction { .. } => {}
        NodeData::Element { name, attrs, .. } => {
            let tag_local = name.local.as_ref();
            let tag_lower = tag_local.to_ascii_lowercase();
            if matches!(
                tag_lower.as_str(),
                "script"
                    | "iframe"
                    | "form"
                    | "object"
                    | "embed"
                    | "template"
                    | "noscript"
                    | "svg"
                    | "math"
                    | "base"
                    | "meta"
                    | "link"
            ) {
                return;
            }
            let attrs_ref = attrs.borrow();
            if tag_lower == "style" {
                out.push_str("<style");
                write_embeddable_attrs(out, &attrs_ref);
                out.push('>');
                let raw_css = html_sanitize::collect_text_content(node);
                let (clean_css, _) =
                    html_sanitize::sanitize_css(&raw_css, CssSanitizeMode::EmbedSafe);
                out.push_str(&html_sanitize::escape_css_for_style_tag(&clean_css));
                out.push_str("</style>");
                return;
            }
            out.push('<');
            out.push_str(tag_local);
            write_embeddable_attrs(out, &attrs_ref);
            out.push('>');
            if !html_sanitize::is_void_html_tag(&tag_lower) {
                for child in node.children.borrow().iter() {
                    serialize_embeddable_node(child, out, emit_doctype, remaining_depth - 1);
                }
                out.push_str("</");
                out.push_str(tag_local);
                out.push('>');
            }
        }
    }
}

/// 基于 HTML5 DOM 净化内嵌 HTML 片段：移除 `<script>` / `<iframe>` / `<form>` / `<base>` / `<meta>` / `<link>` /
/// `<svg>` / `<math>` / `<template>` / `<noscript>`，净化 `<style>`，
/// 剥离 `on*` 事件属性与危险 URI（`javascript:` / `vbscript:` / 非图片 `data:` 等）。
pub fn sanitize_embeddable_html(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    if html_sanitize::contains_document_shell(html) {
        let dom = html_sanitize::parse_html_document(html);
        serialize_embeddable_node(&dom.document, &mut out, true, html_sanitize::MAX_DOM_DEPTH);
    } else {
        let dom = html_sanitize::parse_html_fragment(html);
        for child in html_sanitize::fragment_root_children(&dom) {
            serialize_embeddable_node(&child, &mut out, false, html_sanitize::MAX_DOM_DEPTH);
        }
    }
    out
}

fn has_body_tag(html: &str) -> bool {
    let lower = html.to_ascii_lowercase();
    let mut from = 0usize;
    while let Some(rel) = lower[from..].find("<body") {
        let after = from + rel + 5;
        if lower[after..]
            .chars()
            .next()
            .is_some_and(|c| c == '>' || c.is_ascii_whitespace() || c == '/')
        {
            return true;
        }
        from = after;
    }
    false
}

/// 从完整邮件 HTML 中提取可安全嵌入到另一封邮件正文中的片段：
/// 保留 `<style>...</style>`（常见于 `<head>` 内），并提取 `<body>...</body>`
/// 内容（保留 `<body>` 上的内联 `style` 属性），避免出现嵌套 `<html>/<body>`。
pub fn extract_embeddable_html(raw_html: &str) -> String {
    let trimmed = raw_html.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if !html_sanitize::contains_document_shell(trimmed) {
        return sanitize_embeddable_html(trimmed);
    }

    fn find_element(node: &Handle, target: &str, depth: usize) -> Option<Handle> {
        if depth == 0 {
            return None;
        }
        if let NodeData::Element { name, .. } = &node.data {
            if name.local.as_ref().eq_ignore_ascii_case(target) {
                return Some(node.clone());
            }
        }
        for child in node.children.borrow().iter() {
            if let Some(found) = find_element(child, target, depth - 1) {
                return Some(found);
            }
        }
        None
    }

    fn collect_head_styles(node: &Handle, out: &mut String, depth: usize) {
        if depth == 0 {
            return;
        }
        if let NodeData::Element { name, .. } = &node.data {
            let tag = name.local.as_ref().to_ascii_lowercase();
            if tag == "style" {
                serialize_embeddable_node(node, out, false, depth);
                out.push('\n');
                return;
            }
            if matches!(
                tag.as_str(),
                "script" | "noscript" | "template" | "svg" | "math"
            ) {
                return;
            }
        }
        for child in node.children.borrow().iter() {
            collect_head_styles(child, out, depth - 1);
        }
    }

    let dom = html_sanitize::parse_html_document(trimmed);
    let has_explicit_body = has_body_tag(trimmed);
    let mut out = String::with_capacity(trimmed.len());

    if let Some(head) = find_element(&dom.document, "head", 8) {
        collect_head_styles(&head, &mut out, html_sanitize::MAX_DOM_DEPTH);
    }

    if let Some(body) = find_element(&dom.document, "body", 8) {
        let body_style = if let NodeData::Element { attrs, .. } = &body.data {
            html_sanitize::find_attr(&attrs.borrow(), "style")
                .map(str::trim)
                .filter(|s| !s.is_empty() && !html_sanitize::has_dangerous_inline_css(s))
                .map(|s| html_sanitize::sanitize_css(s, CssSanitizeMode::EmbedSafe).0)
                .filter(|s| !s.trim().is_empty())
        } else {
            None
        };
        let mut body_inner = String::new();
        for child in body.children.borrow().iter() {
            serialize_embeddable_node(child, &mut body_inner, false, html_sanitize::MAX_DOM_DEPTH);
        }
        let body_inner = body_inner.trim();
        if let Some(style) = body_style {
            let _ = write!(
                out,
                "<div style=\"{}\">{body_inner}</div>",
                html_sanitize::escape_html_attr(&style)
            );
        } else if has_explicit_body {
            let _ = write!(out, "<div>{body_inner}</div>");
        } else {
            out.push_str(body_inner);
        }
    }

    out
}

/// 将写信编辑区的正文（附言 + 纯文本引用）与原邮件完整 HTML 合并：
/// - 在 `body` 中按行定位 `separator`（如 `------------------ 转发邮件 ------------------`）；
/// - `separator` 之前的用户附言（含上方签名）按当前 `format` 转成 HTML；
/// - `separator` 及紧随的信头行渲染为结构化引用头，后接原邮件 `quoted_html`；
/// - 若用户已在编辑区删除 `separator`，则退化为普通的 `convert(body, format, ComposeFormat::Html)`。
pub fn compose_with_quoted_html(
    body: &str,
    format: ComposeFormat,
    separator: &str,
    quoted_html: &str,
    is_forward: bool,
    trailing_signature: Option<&str>,
) -> String {
    let sep_trimmed = separator.trim();
    if format == ComposeFormat::Plain || sep_trimmed.is_empty() || quoted_html.trim().is_empty() {
        return convert(body, format, ComposeFormat::Html);
    }

    // 按行查找分隔行在 body 中的字节起止位置。
    let mut offset = 0usize;
    let mut sep_byte_start = None;
    for raw_line in body.split_inclusive('\n') {
        let line = raw_line.trim_end_matches(['\r', '\n']);
        if line.trim() == sep_trimmed {
            sep_byte_start = Some(offset);
            break;
        }
        offset += raw_line.len();
    }
    if sep_byte_start.is_none() && body.trim() == sep_trimmed {
        sep_byte_start = Some(0);
    }

    let Some(sep_start) = sep_byte_start else {
        return convert(body, format, ComposeFormat::Html);
    };

    let before = body[..sep_start].trim_end_matches(['\r', '\n']);
    let after = &body[sep_start..];

    let before_html = if before.trim().is_empty() {
        String::new()
    } else {
        convert(before, format, ComposeFormat::Html)
    };

    // 收集分隔行及其紧随的非空信头行（发件人 / 时间 / 主题），遇到空行即止。
    let mut header_lines: Vec<&str> = Vec::new();
    for raw_line in after.lines().take(12) {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            break;
        }
        header_lines.push(trimmed);
    }
    let header_inner = header_lines
        .iter()
        .map(|l| escape_html(l))
        .collect::<Vec<_>>()
        .join("<br>");
    let header_html = format!(
        "<div class=\"kitemail-quote-header\" style=\"margin:16px 0 12px 0;padding-top:12px;border-top:1px solid #d0d7de;color:#57606a;font-size:12px;line-height:1.5;\">{header_inner}</div>"
    );

    let embedded_html = extract_embeddable_html(quoted_html);
    let quoted_block = if is_forward {
        format!("<div class=\"kitemail-forward-body\">{embedded_html}</div>")
    } else {
        format!(
            "<blockquote type=\"cite\" style=\"margin:8px 0 0 0;padding-left:12px;border-left:2px solid #d0d7de;\">{embedded_html}</blockquote>"
        )
    };

    let trailing_sig_html = trailing_signature
        .map(str::trim)
        .filter(|sig| !sig.is_empty() && after.trim_end().ends_with(sig))
        .map(|sig| {
            format!(
                "<div class=\"kitemail-signature\" style=\"margin-top:16px;\">{}</div>",
                convert(sig, format, ComposeFormat::Html)
            )
        })
        .unwrap_or_default();

    format!("{before_html}{header_html}{quoted_block}{trailing_sig_html}")
}

#[cfg(test)]
fn decode_entities(text: &str) -> String {
    html_sanitize::decode_html_entities(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_bold_and_italic_become_tags() {
        let html = markdown_to_html("这是 **粗** 与 *斜* 和 `代码`");
        assert!(html.contains("<strong>粗</strong>"), "{html}");
        assert!(html.contains("<em>斜</em>"), "{html}");
        assert!(html.contains("<code"), "{html}");
        assert!(html.contains("代码</code>"), "{html}");
    }

    #[test]
    fn markdown_code_span_keeps_markers_literal() {
        let html = markdown_to_html("`**not bold**`");
        assert!(html.contains("**not bold**"), "{html}");
        assert!(!html.contains("<strong>"), "{html}");
    }

    #[test]
    fn markdown_lists_and_quote() {
        let html = markdown_to_html("- 一\n- 二\n\n1. 甲\n2. 乙\n\n> 引用");
        assert!(html.contains("<ul"), "{html}");
        assert!(html.contains("<li>一</li>"), "{html}");
        assert!(html.contains("<ol"), "{html}");
        assert!(html.contains("<li>乙</li>"), "{html}");
        assert!(html.contains("<blockquote"), "{html}");
        assert!(html.contains("引用"), "{html}");
    }

    #[test]
    fn markdown_fence_and_heading() {
        let html = markdown_to_html("## 标题\n\n```\nlet a = 1 < 2;\n```\n\n---");
        assert!(html.contains("<h2>标题</h2>"), "{html}");
        assert!(html.contains("let a = 1 &lt; 2;"), "{html}");
        assert!(html.contains("<hr>"), "{html}");
    }

    #[test]
    fn markdown_link_and_image() {
        let html = markdown_to_html("[点我](https://a.com) ![图](https://b.com/x.png)");
        assert!(
            html.contains("<a href=\"https://a.com\">点我</a>"),
            "{html}"
        );
        assert!(
            html.contains("<img src=\"https://b.com/x.png\" alt=\"图\">"),
            "{html}"
        );
    }

    #[test]
    fn html_to_markdown_round_trips_common_blocks() {
        let md = "# 标题\n\n这是 **粗** 与 *斜*\n\n- 一\n- 二\n\n> 引用\n\n```\ncode\n```";
        let html = markdown_to_html(md);
        let back = html_to_markdown(&html);
        assert!(back.contains("# 标题"), "{back}");
        assert!(back.contains("**粗**"), "{back}");
        assert!(back.contains("*斜*"), "{back}");
        assert!(back.contains("- 一"), "{back}");
        assert!(back.contains("> 引用"), "{back}");
        assert!(back.contains("```"), "{back}");
    }

    #[test]
    fn html_to_plain_strips_tags_and_keeps_breaks() {
        let plain = html_to_plain("<p>第一段</p><p>第二<br>行 &amp; 尾巴</p>");
        assert!(plain.contains("第一段"), "{plain}");
        assert!(plain.contains("第二"), "{plain}");
        assert!(plain.contains("行 & 尾巴"), "{plain}");
        assert!(!plain.contains('<'), "{plain}");
    }

    #[test]
    fn plain_to_html_keeps_paragraphs() {
        let html = plain_to_html("第一段\n\n第二段\n第二行");
        assert_eq!(html.matches("<p ").count(), 2, "{html}");
        assert!(html.contains("第二段<br>第二行"), "{html}");
    }

    #[test]
    fn convert_between_all_four_formats_keeps_text() {
        let md = "**重点** 内容";
        let html = convert(md, ComposeFormat::Markdown, ComposeFormat::Html);
        assert!(html.contains("<strong>重点</strong>"), "{html}");
        let rich = convert(md, ComposeFormat::Markdown, ComposeFormat::Rich);
        assert_eq!(rich, md);
        let rich_html = convert(&rich, ComposeFormat::Rich, ComposeFormat::Html);
        assert!(rich_html.contains("<strong>重点</strong>"), "{rich_html}");
        let back = convert(&html, ComposeFormat::Rich, ComposeFormat::Markdown);
        assert!(back.contains("**重点**"), "{back}");
        let plain = convert(&html, ComposeFormat::Html, ComposeFormat::Plain);
        assert_eq!(plain, "重点 内容");
        let same = convert(md, ComposeFormat::Markdown, ComposeFormat::Markdown);
        assert_eq!(same, md);
    }

    #[test]
    fn html_to_rich_roundtrip_avoids_raw_html_mixing_with_markdown() {
        let html = "<p><strong>重点</strong> 与 <em>斜体</em></p>";
        let rich = convert(html, ComposeFormat::Html, ComposeFormat::Rich);
        assert!(!rich.contains("<p>"), "{rich}");
        assert!(rich.contains("**重点**"), "{rich}");
        assert!(rich.contains("*斜体*"), "{rich}");
        let back = convert(&rich, ComposeFormat::Rich, ComposeFormat::Html);
        assert!(back.contains("<strong>重点</strong>"), "{back}");
        assert!(back.contains("<em>斜体</em>"), "{back}");
        assert!(!back.contains("**"), "{back}");
    }

    #[test]
    fn rich_format_renders_toolbar_markup_and_preserves_line_breaks() {
        let html = convert("第一行\n**重点**", ComposeFormat::Rich, ComposeFormat::Html);
        assert!(html.contains("第一行<br><strong>重点</strong>"), "{html}");

        let legacy = "<p><strong>旧草稿</strong></p>";
        assert_eq!(
            convert(legacy, ComposeFormat::Rich, ComposeFormat::Html),
            legacy
        );
        assert_eq!(
            convert("**原样**", ComposeFormat::Plain, ComposeFormat::Plain),
            "**原样**"
        );
    }

    #[test]
    fn looks_like_html_detects_tags_only() {
        assert!(looks_like_html("<p>x</p>"));
        assert!(looks_like_html("  <br>"));
        assert!(!looks_like_html("<3 你"));
        assert!(!looks_like_html("a < b"));
        assert!(!looks_like_html("普通文本"));
    }

    #[test]
    fn entities_decode() {
        assert_eq!(
            decode_entities("a &amp; b &#65; &#x42; &nbsp;c"),
            "a & b A B  c"
        );
        assert_eq!(decode_entities("100% & 完成"), "100% & 完成");
    }

    #[test]
    fn extract_embeddable_html_keeps_head_styles_and_body_content() {
        let raw = "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><style>.btn{color:green;}</style></head><body style=\"margin:0\"><table class=\"btn\"><tr><td>View</td></tr></table></body></html>";
        let out = extract_embeddable_html(raw);
        assert!(out.contains("<style>.btn{color:green;}</style>"), "{out}");
        assert!(
            out.contains("<div style=\"margin:0\"><table class=\"btn\">"),
            "{out}"
        );
        assert!(!out.contains("<!DOCTYPE"), "{out}");
        assert!(!out.contains("<html"), "{out}");
        assert!(!out.contains("<body"), "{out}");
    }

    #[test]
    fn compose_with_quoted_html_preserves_original_html_for_forward_and_reply() {
        let sep = "------------------ 转发邮件 ------------------";
        let body = format!(
            "请查收以下通知\n\n{sep}\n发件人：GitHub <notifications@github.com>\n时间：11-26 20:02\n主题：Run failed\n\n纯文本兜底"
        );
        let orig_html = "<html><head><style>.card{border:1px solid #ccc;}</style></head><body><div class=\"card\"><a href=\"https://github.com\">View workflow run</a></div></body></html>";

        let fwd_html =
            compose_with_quoted_html(&body, ComposeFormat::Rich, sep, orig_html, true, None);
        assert!(fwd_html.contains("请查收以下通知"), "{fwd_html}");
        assert!(fwd_html.contains("kitemail-quote-header"), "{fwd_html}");
        assert!(
            fwd_html.contains("发件人：GitHub &lt;notifications@github.com&gt;"),
            "{fwd_html}"
        );
        assert!(
            fwd_html.contains("<style>.card{border:1px solid #ccc;}</style>"),
            "{fwd_html}"
        );
        assert!(
            fwd_html.contains(
                "<div class=\"card\"><a href=\"https://github.com\">View workflow run</a></div>"
            ),
            "{fwd_html}"
        );
        assert!(!fwd_html.contains("纯文本兜底"), "{fwd_html}");

        let reply_html =
            compose_with_quoted_html(&body, ComposeFormat::Rich, sep, orig_html, false, None);
        assert!(
            reply_html.contains("<blockquote type=\"cite\""),
            "{reply_html}"
        );

        // 若用户删除了分隔线，则退化为普通正文转换。
        let no_sep = compose_with_quoted_html(
            "仅保留自己的话",
            ComposeFormat::Rich,
            sep,
            orig_html,
            true,
            None,
        );
        assert!(no_sep.contains("仅保留自己的话"), "{no_sep}");
        assert!(!no_sep.contains("View workflow run"), "{no_sep}");
    }

    #[test]
    fn compose_with_quoted_html_keeps_trailing_signature() {
        let sep = "------------------ 转发邮件 ------------------";
        let sig = "-- \nAlice";
        let body = format!("请查收\n\n{sep}\n发件人：Bob\n\n原正文\n\n{sig}");
        let out = compose_with_quoted_html(
            &body,
            ComposeFormat::Rich,
            sep,
            "<p>原HTML</p>",
            true,
            Some(sig),
        );
        assert!(out.contains("<p>原HTML</p>"), "{out}");
        assert!(out.contains("kitemail-signature"), "{out}");
        assert!(out.contains("Alice"), "{out}");
    }

    #[test]
    fn extract_embeddable_html_sanitizes_active_tags_events_and_uris() {
        let malicious = r#"<!DOCTYPE html><html><head><base href="https://evil.com/"><meta http-equiv="refresh" content="0;url=https://evil.com"><style>.ok{color:red;}</style></head><body onload="alert(1)"><p onclick="evil()">Hi</p><script>alert(1)</script><iframe src="https://evil.com"></iframe><form action="https://evil.com"><input></form><a href="javascript:alert(1)">bad</a><a href="https://safe.example">ok</a><img src="data:text/html,<script>1</script>" onerror="alert(1)"><img src="data:image/png;base64,AAAA"></body></html>"#;
        let out = extract_embeddable_html(malicious);
        assert!(out.contains("<style>.ok{color:red;}</style>"), "{out}");
        assert!(out.contains("https://safe.example"), "{out}");
        assert!(out.contains("data:image/png;base64,AAAA"), "{out}");
        assert!(!out.contains("<script"), "{out}");
        assert!(!out.contains("<iframe"), "{out}");
        assert!(!out.contains("<form"), "{out}");
        assert!(!out.contains("<base"), "{out}");
        assert!(!out.contains("<meta"), "{out}");
        assert!(!out.contains("onclick"), "{out}");
        assert!(!out.contains("onload"), "{out}");
        assert!(!out.contains("onerror"), "{out}");
        assert!(!out.contains("javascript:"), "{out}");
        assert!(!out.contains("data:text/html"), "{out}");
    }

    #[test]
    fn markdown_links_and_images_restrict_schemes() {
        let md = "[ok](https://a.com) [mail](mailto:a@b.com) [xss](javascript:alert(1)) [obf](&#106;avascript:alert(1)) ![ok](data:image/png;base64,AA) ![bad](javascript:alert(1)) ![svg](data:image/svg+xml,<svg/>)";
        let html = markdown_to_html(md);
        assert!(html.contains("<a href=\"https://a.com\">ok</a>"), "{html}");
        assert!(
            html.contains("<a href=\"mailto:a@b.com\">mail</a>"),
            "{html}"
        );
        assert!(
            html.contains("<img src=\"data:image/png;base64,AA\" alt=\"ok\">"),
            "{html}"
        );
        assert!(!html.contains("javascript:"), "{html}");
        assert!(!html.contains("data:image/svg"), "{html}");
        assert!(html.contains("xss"), "{html}");
        assert!(html.contains("bad"), "{html}");
    }

    #[test]
    fn sanitize_embeddable_html_blocks_slash_attrs_foreign_tags_and_css_tricks() {
        let html = concat!(
            "<img/onerror=\"alert(1)\" src=\"https://safe.example/a.png\">",
            "<a/href=\"javascript:alert(1)\">x</a>",
            "<script/>alert(1)</script>",
            "<svg><script>alert(2)</script></svg><svg/>",
            "<math><mi>x</mi></math>",
            "<link rel=\"dns-prefetch\" href=\"//evil.example\">",
            "<template><img src=\"x\" onerror=\"alert(3)\"></template>",
            "<noscript><meta http-equiv=\"refresh\" content=\"0;url=https://evil.example\"></noscript>",
            "<style>@import \"https://evil.example/a.css\"; .a{background:url(https://evil.example/bg.png);position:fixed;color:green;}</style >",
            "<p style=\"background:url(java&#0000000000115cript&colon;alert(1))\">s1</p>",
            "<p style=\"width:ex\\70 ression(alert(1))\">s2</p>",
            "<p style=\"position:fixed;color:blue\">s3</p>",
            "<p style=\"background:url(&#106avascript:alert(1))\">s4</p>"
        );
        let out = sanitize_embeddable_html(html);
        assert!(!out.contains("onerror"), "{out}");
        assert!(!out.contains("javascript:"), "{out}");
        assert!(!out.contains("alert(1)"), "{out}");
        assert!(!out.contains("alert(2)"), "{out}");
        assert!(!out.contains("alert(3)"), "{out}");
        assert!(!out.contains("<svg"), "{out}");
        assert!(!out.contains("<math"), "{out}");
        assert!(!out.contains("<link"), "{out}");
        assert!(!out.contains("<template"), "{out}");
        assert!(!out.contains("<noscript"), "{out}");
        assert!(!out.contains("@import"), "{out}");
        assert!(!out.contains("evil.example"), "{out}");
        assert!(!out.contains("fixed"), "{out}");
        assert!(!out.contains("expression"), "{out}");
        assert!(out.contains("color:green;"), "{out}");
        assert!(out.contains("position: static"), "{out}");
        assert!(out.contains("color:blue"), "{out}");
        assert!(out.contains("https://safe.example/a.png"), "{out}");
    }

    #[test]
    fn sanitize_embeddable_html_prevents_style_tag_breakout_and_unsafe_srcset() {
        let html = concat!(
            "<style></st@import \"https://evil.example/x.css\";yle><script>alert(1)</script></style>",
            "<style>.p{position/*c*/:fixed;color:red;}</style>",
            "<img srcset=\"data:image/svg+xml;base64,PHN2Zz4= 1x\">",
            "<img srcset=\"data:image/png;base64,AAAA 1x, https://safe.example/b.png 2x\">"
        );
        let out = sanitize_embeddable_html(html);
        assert!(!out.contains("</style><script>"), "{out}");
        assert!(!out.contains("<script>"), "{out}");
        assert!(!out.contains("position/*c*/:fixed"), "{out}");
        assert!(out.contains("position: static"), "{out}");
        assert!(!out.contains("image/svg+xml"), "{out}");
        assert!(out.contains("https://safe.example/b.png 2x"), "{out}");
    }

    #[test]
    fn markdown_preserves_underscores_in_urls() {
        let md = "[my_link](https://example.com/a_b_c) ![alt_1_2](https://example.com/x_y_z.png)";
        let html = markdown_to_html(md);
        assert!(
            html.contains("<a href=\"https://example.com/a_b_c\">"),
            "{html}"
        );
        assert!(
            html.contains("<img src=\"https://example.com/x_y_z.png\" alt=\"alt_1_2\">"),
            "{html}"
        );
        assert!(!html.contains("a<em>b</em>c"), "{html}");
        assert!(!html.contains("x<em>y</em>z"), "{html}");
    }

    #[test]
    fn markdown_table_renders_and_round_trips() {
        let md = "| 名称 | 数值 | 备注 |\n| --- | ---: | :---: |\n| **A** | 10 | `x` |\n| B\\|2 | <script> | [链接](https://a.com) |";
        let html = markdown_to_html(md);
        assert!(html.contains("<table "), "{html}");
        assert!(html.contains("border-collapse:collapse"), "{html}");
        assert!(html.contains("<thead>"), "{html}");
        assert!(html.contains("<tbody>"), "{html}");
        assert!(html.contains("<th "), "{html}");
        assert!(html.contains("<td "), "{html}");
        assert!(html.contains("text-align:right"), "{html}");
        assert!(html.contains("text-align:center"), "{html}");
        assert!(html.contains("<strong>A</strong>"), "{html}");
        assert!(html.contains("x</code>"), "{html}");
        assert!(html.contains("&lt;script&gt;"), "{html}");
        assert!(!html.contains("<script>"), "{html}");
        assert!(html.contains("B|2"), "{html}");
        assert!(
            html.contains("<a href=\"https://a.com\">链接</a>"),
            "{html}"
        );

        let back = html_to_markdown(&html);
        assert!(back.contains("| 名称 | 数值 | 备注 |"), "{back}");
        assert!(back.contains("| --- | --- | --- |"), "{back}");
        assert!(back.contains("| **A** | 10 | `x` |"), "{back}");
        assert!(
            back.contains("| B\\|2 | <script> | [链接](https://a.com) |"),
            "{back}"
        );

        let plain = html_to_plain(&html);
        assert!(plain.contains("名称\t数值\t备注"), "{plain}");
        assert!(plain.contains("A\t10\tx"), "{plain}");
    }

    #[test]
    fn markdown_table_without_trailing_blank_line_stops_paragraph() {
        let md = "前文\n| 列1 | 列2 |\n| --- | --- |\n| 值1 | 值2 |\n\n后文";
        let html = markdown_to_html(md);
        assert!(
            html.contains("<p style=\"margin:0 0 12px\">前文</p>"),
            "{html}"
        );
        assert!(html.contains("<table "), "{html}");
        assert!(html.contains("值1</td>"), "{html}");
        assert!(
            html.contains("<p style=\"margin:0 0 12px\">后文</p>"),
            "{html}"
        );
    }

    #[test]
    fn markdown_hr_round_trips_with_blank_lines() {
        let md = "第一段\n\n---\n\n第二段";
        let html = markdown_to_html(md);
        assert!(html.contains("<hr>"), "{html}");
        let back = html_to_markdown(&html);
        assert_eq!(back, "第一段\n\n---\n\n第二段");
    }

    #[test]
    fn markdown_inline_placeholder_scheme_allowed_and_dangerous_blocked() {
        let md = "![截图](kitemail-inline://paste_01-a.png) ![png](data:image/png;base64,AA==) ![bad](javascript:alert(1)) ![vb](vbscript:msgbox(1)) ![svg](data:image/svg+xml;base64,AA==) ![inject](kitemail-inline://a\"onerror=\"alert(1))";
        let html = markdown_to_html(md);
        assert!(
            html.contains("<img src=\"kitemail-inline://paste_01-a.png\" alt=\"截图\">"),
            "{html}"
        );
        assert!(
            html.contains("<img src=\"data:image/png;base64,AA==\" alt=\"png\">"),
            "{html}"
        );
        assert!(!html.contains("javascript:"), "{html}");
        assert!(!html.contains("vbscript:"), "{html}");
        assert!(!html.contains("image/svg+xml"), "{html}");
        assert!(!html.contains("onerror"), "{html}");
        assert!(!html.contains("a<em>"), "{html}");

        // 往返 HTML -> Markdown 应保留占位符。
        let back = html_to_markdown(&html);
        assert!(
            back.contains("![截图](kitemail-inline://paste_01-a.png)"),
            "{back}"
        );
    }

    #[test]
    fn resolve_delivery_plain_text_strips_inline_uris_and_falls_back_for_plain() {
        let raw_md = "你好 **世界** ![截图-1](data:image/png;base64,AAAA) ![草稿图](kitemail-inline://paste-1.png)";
        let html = markdown_to_html(raw_md);
        let delivered = resolve_delivery_plain_text(raw_md, Some(&html));
        assert!(delivered.contains("你好"), "{delivered}");
        assert!(delivered.contains("世界"), "{delivered}");
        assert!(delivered.contains("截图-1"), "{delivered}");
        assert!(delivered.contains("草稿图"), "{delivered}");
        assert!(!delivered.contains("data:"), "{delivered}");
        assert!(!delivered.contains("kitemail-inline://"), "{delivered}");
        assert!(!delivered.contains("**"), "{delivered}");
        assert!(!delivered.contains("<strong"), "{delivered}");

        // 纯文本模式原样返回 body_text。
        assert_eq!(resolve_delivery_plain_text(raw_md, None), raw_md);

        // HTML 为空白或仅含无文本图片标签时回退 body_text。
        assert_eq!(
            resolve_delivery_plain_text("回退文本", Some("   ")),
            "回退文本"
        );
        assert_eq!(
            resolve_delivery_plain_text(
                "回退文本",
                Some(r#"<img src="data:image/png;base64,AA==" alt="">"#)
            ),
            "回退文本"
        );
        // 纯图无 alt 且 body_text 为物化后的 HTML/Base64 时，严禁把原始 HTML 或 Base64 写入 text/plain。
        let img_html =
            r#"<div><img src="data:image/png;base64,AAAA" data-km-inline-id="1" alt=""></div>"#;
        assert_eq!(resolve_delivery_plain_text(img_html, Some(img_html)), "");
    }

    #[test]
    fn upgrade_legacy_compose_body_handles_all_formats() {
        assert_eq!(upgrade_legacy_compose_body_to_html("   \n ", "plain"), "");
        assert_eq!(
            upgrade_legacy_compose_body_to_html("<p>Hi</p>", "html"),
            "<p>Hi</p>"
        );
        let md_html = upgrade_legacy_compose_body_to_html("**加粗**\n\n第二段", "markdown");
        assert!(md_html.contains("<strong>加粗</strong>"), "{md_html}");
        assert!(md_html.contains("第二段"), "{md_html}");
        let plain_html = upgrade_legacy_compose_body_to_html("第一行\n第二行", "plain");
        assert!(plain_html.contains("第一行<br>第二行"), "{plain_html}");
        let rich_md_html = upgrade_legacy_compose_body_to_html("第一行\n**重点**", "rich");
        assert!(rich_md_html.contains("<br>"), "{rich_md_html}");
        assert!(
            rich_md_html.contains("<strong>重点</strong>"),
            "{rich_md_html}"
        );
        assert_eq!(
            upgrade_legacy_compose_body_to_html("<div><b>Hi</b></div>", "rich"),
            "<div><b>Hi</b></div>"
        );
        assert_eq!(
            upgrade_legacy_compose_body_to_html("<div><br></div>", ""),
            "<div><br></div>"
        );
        // 尖括号邮箱开头不应被误判为 HTML 导致丢字和丢换行。
        let email_angle =
            upgrade_legacy_compose_body_to_html("<alice@example.com> 你好\n第二行", "rich");
        assert!(
            email_angle.contains("&lt;alice@example.com&gt;") && email_angle.contains("<br>"),
            "{email_angle}"
        );
    }

    #[test]
    fn normalize_outbound_compose_html_strips_internal_attrs_and_checks_empty() {
        assert_eq!(normalize_outbound_compose_html(""), None);
        assert_eq!(normalize_outbound_compose_html("<div><br></div>"), None);
        assert_eq!(normalize_outbound_compose_html("<p>   &nbsp;  </p>"), None);
        let img_only = normalize_outbound_compose_html(
            r#"<div><img src="kitemail-inline://1" data-km-inline-id="1" alt="图"></div>"#,
        )
        .expect("image-only mail should not be empty");
        assert!(!img_only.contains("data-km-inline-id"), "{img_only}");
        assert!(img_only.contains("kitemail-inline://1"), "{img_only}");

        let with_markers = normalize_outbound_compose_html(
            r#"<div>正文</div><div class="kitemail-sig" data-km-sig="1">签名</div><div data-km-quote="1">引用</div>"#,
        )
        .expect("should keep content");
        assert!(!with_markers.contains("data-km-sig"), "{with_markers}");
        assert!(!with_markers.contains("data-km-quote"), "{with_markers}");
        assert!(with_markers.contains("正文"), "{with_markers}");
        assert!(with_markers.contains("kitemail-sig"), "{with_markers}");

        // 出站安全清洗：剥除危险标签、样式块、事件属性与不安全 URI。
        let dirty = concat!(
            r#"<div>安全"#,
            r#"<script>alert(1)</script>"#,
            r#"<style>div > p { color: red; }</style>"#,
            r#"<iframe src="https://evil.example"></iframe>"#,
            r#"<img src="data:image/png;base64,AA==" onerror="alert(2)">"#,
            r#"<a href="javascript:alert(3)">bad</a>"#,
            r#"<a href="https://example.com">ok</a>"#,
            r#"<a href="mailto:a@b.com">mail</a>"#,
            r#"</div>"#,
        );
        let cleaned = normalize_outbound_compose_html(dirty).expect("safe content remains");
        assert!(!cleaned.contains("<script"), "{cleaned}");
        assert!(!cleaned.contains("alert(1)"), "{cleaned}");
        assert!(!cleaned.contains("<style"), "{cleaned}");
        assert!(!cleaned.contains("<iframe"), "{cleaned}");
        assert!(!cleaned.contains("onerror"), "{cleaned}");
        assert!(!cleaned.contains("javascript:"), "{cleaned}");
        assert!(cleaned.contains("data:image/png;base64,AA=="), "{cleaned}");
        assert!(cleaned.contains("https://example.com"), "{cleaned}");
        assert!(cleaned.contains("mailto:a@b.com"), "{cleaned}");
    }
}
