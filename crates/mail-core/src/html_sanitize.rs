//! HTML/CSS display sanitization, tracking-parameter stripping, and readable-text extraction.

/// Convert HTML-only messages into readable plain text while stripping scripts/styles.
pub fn html_to_readable_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 2);
    let mut in_tag = false;
    let mut skip_block = false;
    let mut tag_buf = String::new();

    for ch in html.chars() {
        if ch == '<' {
            in_tag = true;
            tag_buf.clear();
            continue;
        }
        if ch == '>' && in_tag {
            in_tag = false;
            let lower = tag_buf.trim().to_ascii_lowercase();
            // Skip HTML comments (`<!-- ... -->`).
            if lower.starts_with("!--") {
                continue;
            }
            if lower.starts_with("script")
                || lower.starts_with("style")
                || lower.starts_with("head") && !lower.starts_with("header")
            {
                skip_block = true;
            } else if lower.starts_with("/script")
                || lower.starts_with("/style")
                || lower.starts_with("/head") && !lower.starts_with("/header")
            {
                skip_block = false;
            } else if is_block_break_tag(&lower) && !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            continue;
        }
        if in_tag {
            tag_buf.push(ch);
            continue;
        }
        if !skip_block {
            out.push(ch);
        }
    }

    let decoded = out
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'");

    // Trim trailing spaces per line and collapse 3+ consecutive blank lines into 2.
    let mut normalized = String::with_capacity(decoded.len());
    let mut empty_run = 0usize;
    for line in decoded.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            empty_run += 1;
            if empty_run <= 1 && !normalized.is_empty() {
                normalized.push('\n');
            }
        } else {
            if !normalized.is_empty() {
                normalized.push('\n');
            }
            normalized.push_str(trimmed);
            empty_run = 0;
        }
    }
    normalized
}

fn is_block_break_tag(lower: &str) -> bool {
    let name = lower
        .split(|c: char| c.is_whitespace() || c == '/')
        .find(|s| !s.is_empty())
        .unwrap_or("");
    let is_closing = lower.starts_with('/');
    matches!(
        (is_closing, name),
        (_, "br" | "hr")
            | (
                true,
                "p" | "div"
                    | "li"
                    | "tr"
                    | "table"
                    | "blockquote"
                    | "section"
                    | "article"
                    | "h1"
                    | "h2"
                    | "h3"
                    | "h4"
                    | "h5"
                    | "h6"
            )
            | (
                false,
                "p" | "div" | "tr" | "li" | "blockquote" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
            )
    )
}

/// Strip redirectors (up to 4 layers) and common tracking query parameters from
/// `http(s)://` URLs while preserving legitimate parameters and URL fragments.
pub fn strip_tracking_params(raw_url: &str) -> String {
    crate::link_clean::clean_link(raw_url)
}

fn clean_anchor_tag_href(raw_tag: &str) -> String {
    let lower = raw_tag.to_ascii_lowercase();
    let Some(href_pos) = lower.find("href") else {
        return raw_tag.to_string();
    };
    let after_href = &raw_tag[href_pos + 4..];
    let eq_offset = match after_href.find('=') {
        Some(idx) if after_href[..idx].trim().is_empty() => idx,
        _ => return raw_tag.to_string(),
    };
    let rest = &after_href[eq_offset + 1..];
    let ws_len = rest.len() - rest.trim_start().len();
    let val_start_slice = &rest[ws_len..];
    let (quote, inner_start_in_rest, inner_end_in_rest) =
        if let Some(stripped) = val_start_slice.strip_prefix('"') {
            let Some(end_q) = stripped.find('"') else {
                return raw_tag.to_string();
            };
            (Some('"'), ws_len + 1, ws_len + 1 + end_q)
        } else if let Some(stripped) = val_start_slice.strip_prefix('\'') {
            let Some(end_q) = stripped.find('\'') else {
                return raw_tag.to_string();
            };
            (Some('\''), ws_len + 1, ws_len + 1 + end_q)
        } else {
            let end_u = val_start_slice
                .find(|c: char| c.is_whitespace() || c == '>')
                .unwrap_or(val_start_slice.len());
            (None, ws_len, ws_len + end_u)
        };
    let abs_start = href_pos + 4 + eq_offset + 1 + inner_start_in_rest;
    let abs_end = href_pos + 4 + eq_offset + 1 + inner_end_in_rest;
    let _ = quote;
    let orig_url = &raw_tag[abs_start..abs_end];
    let cleaned = strip_tracking_params(orig_url);
    if cleaned == orig_url {
        return raw_tag.to_string();
    }
    let mut out = String::with_capacity(raw_tag.len());
    out.push_str(&raw_tag[..abs_start]);
    out.push_str(&cleaned);
    out.push_str(&raw_tag[abs_end..]);
    out
}

fn extract_style_attr(inner: &str) -> Option<&str> {
    let lower = inner.to_ascii_lowercase();
    let mut search_from = 0usize;
    while let Some(rel) = lower[search_from..].find("style") {
        let pos = search_from + rel;
        let before_ok = pos == 0 || inner.as_bytes()[pos - 1].is_ascii_whitespace();
        let after = pos + 5;
        if before_ok {
            let rest = &inner[after..];
            let trimmed = rest.trim_start();
            if let Some(after_eq) = trimmed.strip_prefix('=') {
                let after_eq = after_eq.trim_start();
                if let Some(q) = after_eq.bytes().next().filter(|&b| b == b'"' || b == b'\'') {
                    let content = &after_eq[1..];
                    if let Some(end) = content.find(q as char) {
                        return Some(&content[..end]);
                    }
                }
            }
        }
        search_from = after;
    }
    None
}

fn style_prop<'a>(style: &'a str, prop: &str) -> Option<&'a str> {
    for decl in style.split(';') {
        let Some((name, val)) = decl.split_once(':') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case(prop) {
            return Some(val.trim());
        }
    }
    None
}

fn is_void_html_tag(tag: &str) -> bool {
    matches!(
        tag,
        "br" | "img" | "hr" | "meta" | "link" | "input" | "wbr" | "col" | "area" | "base"
    )
}

fn has_hidden_attribute(inner: &str) -> bool {
    let bytes = inner.as_bytes();
    let mut i = 0usize;
    // Skip tag name.
    while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] == b'/' {
            break;
        }
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let name = &inner[name_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let has_eq = i < bytes.len() && bytes[i] == b'=';
        if has_eq {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let quote = bytes[i];
                i += 1;
                while i < bytes.len() && bytes[i] != quote {
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
            } else {
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
            }
        }
        if name.eq_ignore_ascii_case("hidden") {
            return true;
        }
    }
    false
}

fn css_zero_value(val: &str) -> bool {
    let v = val.trim().trim_end_matches("!important").trim();
    matches!(
        v.to_ascii_lowercase().as_str(),
        "0" | "0px" | "0em" | "0rem" | "0pt" | "0%"
    )
}

fn is_hidden_html_element(inner: &str) -> bool {
    if has_hidden_attribute(inner) {
        return true;
    }
    let Some(style) = extract_style_attr(inner) else {
        return false;
    };
    if let Some(display) = style_prop(style, "display") {
        let v = display.trim().trim_end_matches("!important").trim();
        if v.eq_ignore_ascii_case("none") {
            return true;
        }
    }
    if let Some(vis) = style_prop(style, "visibility") {
        let v = vis.trim().trim_end_matches("!important").trim();
        if v.eq_ignore_ascii_case("hidden") {
            return true;
        }
    }
    if style_prop(style, "font-size").is_some_and(css_zero_value)
        && (style_prop(style, "max-height").is_some_and(css_zero_value)
            || style_prop(style, "opacity").is_some_and(css_zero_value))
    {
        return true;
    }
    false
}

/// Sanitize HTML email bodies for safe native display:
/// strips `<script>`, `<style>`, `<head>`, `<iframe>`, `<object>`, HTML comments,
/// and elements hidden via `hidden` / `display: none` / `visibility: hidden`,
/// optionally removes `<img>` elements referencing remote `http(s)://` URLs,
/// and optionally strips tracking parameters from `<a href="...">` links.
/// Returns `(sanitized_html, blocked_remote_image_count)`.
pub fn sanitize_html_for_display_with_options(
    html: &str,
    block_remote_images: bool,
    clean_links: bool,
) -> (String, usize) {
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    let mut skip_block: Option<&'static str> = None;
    let mut hidden_stack: Vec<String> = Vec::new();
    let mut tag_buf = String::new();
    let mut blocked_images = 0usize;

    for ch in html.chars() {
        if ch == '<' {
            in_tag = true;
            tag_buf.clear();
            continue;
        }
        if ch == '>' && in_tag {
            in_tag = false;
            let trimmed = tag_buf.trim();
            let is_closing = trimmed.starts_with('/');
            let after_slash = if is_closing {
                trimmed[1..].trim_start()
            } else {
                trimmed
            };
            let name_end = after_slash
                .find(|c: char| c.is_ascii_whitespace() || c == '/')
                .unwrap_or(after_slash.len());
            let tag_name_owned = after_slash[..name_end].to_ascii_lowercase();
            let tag_name = tag_name_owned.as_str();
            let attrs = if is_closing {
                ""
            } else {
                &after_slash[name_end..]
            };
            let self_closing = trimmed.ends_with('/') || is_void_html_tag(tag_name);

            if trimmed.starts_with("!--") {
                continue;
            }
            if let Some(active) = skip_block {
                if is_closing && tag_name == active {
                    skip_block = None;
                }
                continue;
            }
            if !hidden_stack.is_empty() {
                if is_closing {
                    if let Some(pos) = hidden_stack.iter().rposition(|t| t == tag_name) {
                        hidden_stack.truncate(pos);
                        continue;
                    }
                    if matches!(
                        tag_name,
                        "body"
                            | "html"
                            | "table"
                            | "thead"
                            | "tbody"
                            | "tfoot"
                            | "tr"
                            | "td"
                            | "th"
                    ) {
                        hidden_stack.clear();
                        // Container closed before malformed hidden tag; fall through to emit `</tag>`.
                    } else {
                        continue;
                    }
                } else {
                    let auto_closed = match hidden_stack.last().map(String::as_str) {
                        Some("p") => matches!(
                            tag_name,
                            "p" | "div"
                                | "table"
                                | "h1"
                                | "h2"
                                | "h3"
                                | "h4"
                                | "h5"
                                | "h6"
                                | "ul"
                                | "ol"
                                | "blockquote"
                                | "hr"
                                | "pre"
                                | "section"
                                | "article"
                                | "header"
                                | "footer"
                        ),
                        Some("td" | "th") => matches!(tag_name, "td" | "th" | "tr"),
                        Some("tr") => tag_name == "tr",
                        _ => false,
                    };
                    if auto_closed {
                        hidden_stack.pop();
                        if !hidden_stack.is_empty() {
                            if !self_closing && !tag_name.is_empty() {
                                hidden_stack.push(tag_name.to_string());
                            }
                            continue;
                        }
                        // Unclosed hidden tag was terminated by sibling/block boundary; fall through.
                    } else {
                        if !self_closing && !tag_name.is_empty() {
                            hidden_stack.push(tag_name.to_string());
                        }
                        continue;
                    }
                }
            }
            if !is_closing && matches!(tag_name, "script" | "style" | "head" | "iframe" | "object")
            {
                skip_block = Some(match tag_name {
                    "script" => "script",
                    "style" => "style",
                    "head" => "head",
                    "iframe" => "iframe",
                    _ => "object",
                });
                continue;
            }
            if !is_closing && !tag_name.is_empty() && is_hidden_html_element(trimmed) {
                if !self_closing {
                    hidden_stack.push(tag_name.to_string());
                }
                continue;
            }
            if tag_name == "link" {
                if !is_closing && block_remote_images && link_attrs_have_remote_url(attrs) {
                    blocked_images += 1;
                }
                continue;
            }
            if !is_closing && block_remote_images {
                if tag_name == "img" && img_attrs_have_remote_url(attrs) {
                    blocked_images += 1;
                    continue;
                }
                if tag_name == "source" && source_attrs_have_remote_url(attrs) {
                    blocked_images += 1;
                    continue;
                }
                if tag_name == "input" && input_image_attrs_have_remote_url(attrs) {
                    blocked_images += 1;
                    continue;
                }
                if matches!(tag_name, "image" | "feimage") && svg_image_attrs_have_remote_url(attrs)
                {
                    blocked_images += 1;
                    continue;
                }
            }
            out.push('<');
            if clean_links && !is_closing && tag_name == "a" {
                out.push_str(&clean_anchor_tag_href(trimmed));
            } else {
                out.push_str(trimmed);
            }
            out.push('>');
            continue;
        }
        if in_tag {
            tag_buf.push(ch);
            continue;
        }
        if skip_block.is_none() && hidden_stack.is_empty() {
            out.push(ch);
        }
    }

    (normalize_layout_tables_for_display(&out), blocked_images)
}

/// Unwrap email layout `<table>` wrappers into `<div>` blocks so GPUI's
/// `TextViewState::html` preserves line breaks across nested blocks, while
/// keeping multi-column leaf data tables intact (turning inner `<p>`/`<div>`
/// into `<br>` inside their cells).
fn normalize_layout_tables_for_display(html: &str) -> String {
    #[derive(Clone, Copy)]
    enum TokenKind<'a> {
        Text(&'a str),
        Tag {
            raw: &'a str,
            name_end: usize,
            is_closing: bool,
        },
    }

    let mut tokens: Vec<TokenKind<'_>> = Vec::new();
    let mut pos = 0usize;
    let bytes = html.as_bytes();
    while pos < bytes.len() {
        let Some(rel_lt) = html[pos..].find('<') else {
            tokens.push(TokenKind::Text(&html[pos..]));
            break;
        };
        let lt = pos + rel_lt;
        if lt > pos {
            tokens.push(TokenKind::Text(&html[pos..lt]));
        }
        let Some(rel_gt) = html[lt + 1..].find('>') else {
            tokens.push(TokenKind::Text(&html[lt..]));
            break;
        };
        let gt = lt + 1 + rel_gt;
        let inner = html[lt + 1..gt].trim();
        let is_closing = inner.starts_with('/');
        let name_slice = inner.trim_start_matches('/');
        let name_end = name_slice
            .find(|c: char| c.is_whitespace() || c == '/')
            .unwrap_or(name_slice.len());
        tokens.push(TokenKind::Tag {
            raw: &html[lt..=gt],
            name_end,
            is_closing,
        });
        pos = gt + 1;
    }

    struct TableMeta {
        open_idx: usize,
        is_presentation: bool,
        has_nested_table: bool,
        cur_row_cols: usize,
        max_cols: usize,
    }

    let mut is_layout_table = vec![false; tokens.len()];
    let mut table_of_token: Vec<Option<usize>> = vec![None; tokens.len()];
    let mut stack: Vec<TableMeta> = Vec::new();

    for (idx, tok) in tokens.iter().enumerate() {
        let TokenKind::Tag {
            raw,
            name_end,
            is_closing,
        } = *tok
        else {
            continue;
        };
        let inner = raw[1..raw.len() - 1].trim();
        let name_slice = inner.trim_start_matches('/');
        let tag = name_slice[..name_end].to_ascii_lowercase();

        if !is_closing && tag == "table" {
            if let Some(parent) = stack.last_mut() {
                parent.has_nested_table = true;
            }
            let lower = inner.to_ascii_lowercase();
            let is_presentation = lower.contains("role=\"presentation\"")
                || lower.contains("role='presentation'")
                || lower.contains("role=presentation")
                || lower.contains("role=\"none\"")
                || lower.contains("role='none'");
            table_of_token[idx] = Some(idx);
            stack.push(TableMeta {
                open_idx: idx,
                is_presentation,
                has_nested_table: false,
                cur_row_cols: 0,
                max_cols: 0,
            });
        } else if is_closing && tag == "table" {
            if let Some(meta) = stack.pop() {
                let max_cols = meta.max_cols.max(meta.cur_row_cols);
                let layout = meta.is_presentation || meta.has_nested_table || max_cols <= 1;
                is_layout_table[meta.open_idx] = layout;
                is_layout_table[idx] = layout;
                table_of_token[idx] = Some(meta.open_idx);
            }
        } else if let Some(top) = stack.last_mut() {
            table_of_token[idx] = Some(top.open_idx);
            if !is_closing && tag == "tr" {
                top.max_cols = top.max_cols.max(top.cur_row_cols);
                top.cur_row_cols = 0;
            } else if is_closing && tag == "tr" {
                top.max_cols = top.max_cols.max(top.cur_row_cols);
                top.cur_row_cols = 0;
            } else if !is_closing && (tag == "td" || tag == "th") {
                top.cur_row_cols += 1;
            }
        }
    }
    // Unclosed tables default to layout unwrapping.
    for meta in stack {
        is_layout_table[meta.open_idx] = true;
    }

    fn has_bold_font_weight(style: &str) -> bool {
        let Some(val) = style_prop(style, "font-weight") else {
            return false;
        };
        let v = val.trim().trim_end_matches("!important").trim();
        if v.eq_ignore_ascii_case("bold") || v.eq_ignore_ascii_case("bolder") {
            return true;
        }
        v.parse::<u32>().is_ok_and(|n| n >= 600)
    }

    fn large_font_heading(style: &str) -> Option<&'static str> {
        let val = style_prop(style, "font-size")?;
        let v = val.trim().trim_end_matches("!important").trim();
        let lower = v.to_ascii_lowercase();
        let px = if let Some(num) = lower.strip_suffix("px") {
            num.trim().parse::<f32>().ok()?
        } else if let Some(num) = lower.strip_suffix("pt") {
            num.trim().parse::<f32>().ok()? * 1.333
        } else {
            return None;
        };
        if px >= 20.0 {
            Some("h3")
        } else if px >= 17.0 {
            Some("h4")
        } else {
            None
        }
    }

    struct OpenTagState {
        orig_tag: String,
        heading: Option<&'static str>,
        bold: bool,
    }

    let mut out = String::with_capacity(html.len());
    let mut in_data_cell = false;
    let mut data_cell_has_content = false;
    let mut open_tags: Vec<OpenTagState> = Vec::new();

    for (idx, tok) in tokens.iter().enumerate() {
        match *tok {
            TokenKind::Text(t) => {
                if in_data_cell && !t.trim().is_empty() {
                    data_cell_has_content = true;
                }
                out.push_str(t);
            }
            TokenKind::Tag {
                raw,
                name_end,
                is_closing,
            } => {
                let inner = raw[1..raw.len() - 1].trim();
                let name_slice = inner.trim_start_matches('/');
                let tag = name_slice[..name_end].to_ascii_lowercase();
                let self_closing = inner.ends_with('/') || is_void_html_tag(&tag);

                if tag == "center" {
                    out.push_str(if is_closing { "</div>" } else { "<div>" });
                    continue;
                }

                if let Some(open_idx) = table_of_token[idx] {
                    if is_layout_table[open_idx] {
                        match tag.as_str() {
                            "table" | "tr" | "td" | "th" => {
                                if is_closing {
                                    if let Some(pos) =
                                        open_tags.iter().rposition(|s| s.orig_tag == tag)
                                    {
                                        let state = open_tags.remove(pos);
                                        if state.bold {
                                            out.push_str("</b>");
                                        }
                                    }
                                    out.push_str("</div>");
                                } else {
                                    let bold =
                                        extract_style_attr(inner).is_some_and(has_bold_font_weight);
                                    out.push_str("<div>");
                                    if !self_closing {
                                        if bold {
                                            out.push_str("<b>");
                                        }
                                        open_tags.push(OpenTagState {
                                            orig_tag: tag,
                                            heading: None,
                                            bold,
                                        });
                                    }
                                }
                                continue;
                            }
                            "thead" | "tbody" | "tfoot" => continue,
                            _ => {}
                        }
                    } else {
                        // Data table: keep <table>/<tr>/<td>/<th>, but turn block
                        // wrappers inside cells into <br> so cell lines don't merge.
                        match tag.as_str() {
                            "td" | "th" => {
                                in_data_cell = !is_closing;
                                data_cell_has_content = false;
                            }
                            "div" | "p" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
                                if in_data_cell =>
                            {
                                if is_closing {
                                    if let Some(pos) =
                                        open_tags.iter().rposition(|s| s.orig_tag == tag)
                                    {
                                        let state = open_tags.remove(pos);
                                        if state.bold {
                                            out.push_str("</b>");
                                        }
                                    }
                                    if data_cell_has_content {
                                        out.push_str("<br>");
                                        data_cell_has_content = false;
                                    }
                                } else if !self_closing {
                                    let bold = tag.starts_with('h')
                                        || extract_style_attr(inner)
                                            .is_some_and(has_bold_font_weight);
                                    if bold {
                                        out.push_str("<b>");
                                    }
                                    open_tags.push(OpenTagState {
                                        orig_tag: tag,
                                        heading: None,
                                        bold,
                                    });
                                }
                                continue;
                            }
                            _ => {}
                        }
                    }
                }

                if is_closing {
                    if let Some(pos) = open_tags.iter().rposition(|s| s.orig_tag == tag) {
                        let state = open_tags.remove(pos);
                        if state.bold {
                            out.push_str("</b>");
                        }
                        if let Some(h) = state.heading {
                            out.push_str(&format!("</{h}>"));
                            continue;
                        }
                    }
                    out.push_str(raw);
                } else {
                    let style = extract_style_attr(inner);
                    let heading = if !in_data_cell && matches!(tag.as_str(), "div" | "p") {
                        style.and_then(large_font_heading)
                    } else {
                        None
                    };
                    let already_bold = matches!(
                        tag.as_str(),
                        "b" | "strong" | "th" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
                    );
                    let bold = heading.is_none()
                        && !already_bold
                        && style.is_some_and(has_bold_font_weight);

                    if let Some(h) = heading {
                        out.push_str(&format!("<{h}>"));
                    } else {
                        out.push_str(raw);
                    }
                    if !self_closing {
                        if bold {
                            out.push_str("<b>");
                        }
                        open_tags.push(OpenTagState {
                            orig_tag: tag,
                            heading,
                            bold,
                        });
                    }
                }
            }
        }
    }

    out
}

/// Sanitize HTML email bodies for safe native display (legacy default without link cleaning).
pub fn sanitize_html_for_display(html: &str, block_remote_images: bool) -> (String, usize) {
    sanitize_html_for_display_with_options(html, block_remote_images, false)
}

fn find_tag_end_quote_aware(html: &str, start: usize) -> Option<usize> {
    let bytes = html.as_bytes();
    let mut quote: Option<u8> = None;
    let mut i = start;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some(i + 1),
            None => {}
        }
        i += 1;
    }
    None
}

fn find_closing_raw_tag_end(html: &str, from: usize, close_prefix: &[u8]) -> Option<usize> {
    let bytes = html.as_bytes();
    let mut i = from;
    while i + close_prefix.len() <= bytes.len() {
        if bytes[i] == b'<' && bytes[i..i + close_prefix.len()].eq_ignore_ascii_case(close_prefix) {
            let next = bytes.get(i + close_prefix.len()).copied();
            if next.is_some_and(|c| c.is_ascii_whitespace() || c == b'>' || c == b'/') {
                if let Some(gt) = bytes[i + close_prefix.len()..]
                    .iter()
                    .position(|&b| b == b'>')
                {
                    return Some(i + close_prefix.len() + gt + 1);
                }
            }
        }
        i += 1;
    }
    None
}

fn decode_html_entities_for_attr(raw: &str) -> String {
    if !raw.contains('&') {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        if bytes[i] == b'&' {
            if let Some(ch_and_end) = try_decode_html_entity(raw, i) {
                out.push(ch_and_end.0);
                i = ch_and_end.1;
                continue;
            }
        }
        let ch = raw[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn try_decode_html_entity(raw: &str, amp_pos: usize) -> Option<(char, usize)> {
    let rest = &raw[amp_pos + 1..];
    if let Some(hex_or_dec) = rest.strip_prefix('#') {
        let (is_hex, digits_str) = if let Some(h) = hex_or_dec
            .strip_prefix('x')
            .or_else(|| hex_or_dec.strip_prefix('X'))
        {
            (true, h)
        } else {
            (false, hex_or_dec)
        };
        let mut digit_end = 0usize;
        for b in digits_str.bytes() {
            let valid = if is_hex {
                b.is_ascii_hexdigit()
            } else {
                b.is_ascii_digit()
            };
            if valid {
                digit_end += 1;
            } else {
                break;
            }
        }
        if digit_end == 0 {
            return None;
        }
        let trimmed_digits = digits_str[..digit_end].trim_start_matches('0');
        let radix = if is_hex { 16 } else { 10 };
        let code = if trimmed_digits.is_empty() || trimmed_digits.len() > 8 {
            return None;
        } else {
            u32::from_str_radix(trimmed_digits, radix).ok()?
        };
        let ch = char::from_u32(code).filter(|c| *c != '\0')?;
        let after_digits = digits_str.as_bytes().get(digit_end).copied() == Some(b';');
        let consumed = amp_pos + 2 + usize::from(is_hex) + digit_end + usize::from(after_digits);
        return Some((ch, consumed));
    }
    let semi = rest.find(';')?;
    if semi == 0 || semi > 16 {
        return None;
    }
    let name = &rest[..semi];
    let ch = match name.to_ascii_lowercase().as_str() {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => ' ',
        "colon" => ':',
        "sol" => '/',
        "tab" => '\t',
        "newline" => '\n',
        _ => return None,
    };
    Some((ch, amp_pos + 1 + semi + 1))
}

fn is_remote_url_token(url: &str) -> bool {
    let cleaned: String = url
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r' | '\x00'..='\x1f' | '\x7f'))
        .collect();
    let b = cleaned.trim_start().as_bytes();
    (b.len() >= 7 && b[..7].eq_ignore_ascii_case(b"http://"))
        || (b.len() >= 8 && b[..8].eq_ignore_ascii_case(b"https://"))
        || b.starts_with(b"//")
}

fn srcset_has_remote_url(val: &str) -> bool {
    val.split(',').any(|part| {
        part.split_whitespace()
            .next()
            .is_some_and(is_remote_url_token)
    })
}

fn decode_css_escapes(raw: &str) -> String {
    if !raw.contains('\\') {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        let rest = &raw[idx + 1..];
        if rest.is_empty() {
            break;
        }
        let mut hex_len = 0usize;
        for b in rest.bytes().take(6) {
            if b.is_ascii_hexdigit() {
                hex_len += 1;
            } else {
                break;
            }
        }
        if hex_len > 0 {
            if let Ok(code) = u32::from_str_radix(&rest[..hex_len], 16) {
                if let Some(decoded) = char::from_u32(code).filter(|c| *c != '\0') {
                    out.push(decoded);
                    for _ in 0..hex_len {
                        chars.next();
                    }
                    if chars
                        .peek()
                        .is_some_and(|(_, next_ch)| next_ch.is_ascii_whitespace())
                    {
                        chars.next();
                    }
                    continue;
                }
            }
        }
        if let Some((_, escaped)) = chars.next() {
            out.push(escaped);
        }
    }
    out
}

/// 扫描 CSS（`<style>` 内容或 `style` 属性值），跳过 `/* ... */` 注释，
/// 将引用远程 `http(s)://` / `//` 的 `url(...)` 替换为 `none`，并拦截远程 `@import`。
fn sanitize_css_remote_urls(css: &str) -> (String, usize) {
    let mut out = String::with_capacity(css.len());
    let mut blocked = 0usize;
    let bytes = css.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        // 保留 CSS 注释原文，避免注释内的示例触发误报。
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            let end = css[i + 2..]
                .find("*/")
                .map(|rel| i + 2 + rel + 2)
                .unwrap_or(len);
            out.push_str(&css[i..end]);
            i = end;
            continue;
        }

        // 拦截 @import url(...) 或 @import "..."（含 @\import / @\69mport 等 CSS 转义形式）。
        if bytes[i] == b'@' {
            if let Some((kw, after_kw)) = read_css_ident(css, i + 1) {
                if kw == "import"
                    && bytes.get(after_kw).is_some_and(|b| {
                        b.is_ascii_whitespace() || *b == b'"' || *b == b'\'' || *b == b'/'
                    })
                {
                    let rule_end = find_css_statement_end(css, after_kw).unwrap_or(len);
                    let stmt_body = &css[after_kw..rule_end];
                    if css_import_has_remote_url(stmt_body) {
                        blocked += 1;
                        i = rule_end;
                        continue;
                    }
                }
            }
        }

        // 检测 `image-set(...)` / `-webkit-image-set(...)`（含裸字符串与 CSS 转义形式）。
        if let Some((fn_name, inner_start, inner_end, call_end)) = match_css_func_call(css, i) {
            if fn_name == "url" {
                let raw_arg = css[inner_start..inner_end].trim();
                let unquoted = strip_matching_css_quotes(raw_arg);
                let decoded_arg = decode_css_escapes(unquoted);
                if is_remote_url_token(&decoded_arg) {
                    out.push_str("none");
                    blocked += 1;
                } else {
                    out.push_str(&css[i..call_end]);
                }
                i = call_end;
                continue;
            }
            if fn_name == "image-set" || fn_name == "-webkit-image-set" {
                let inner = &css[inner_start..inner_end];
                let (clean_inner, inner_blocked) = sanitize_css_remote_urls(inner);
                let has_remote_str = image_set_has_remote_string(&clean_inner);
                if inner_blocked > 0 || has_remote_str {
                    out.push_str("none");
                    blocked += if inner_blocked > 0 { inner_blocked } else { 1 };
                } else {
                    out.push_str(&css[i..call_end]);
                }
                i = call_end;
                continue;
            }
        }

        let ch = css[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    (out, blocked)
}

fn find_css_statement_end(css: &str, start: usize) -> Option<usize> {
    let bytes = css.as_bytes();
    let mut quote: Option<u8> = None;
    let mut i = start;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(_) if b == b'\\' && i + 1 < bytes.len() => i += 2,
            Some(q) if b == q => {
                quote = None;
                i += 1;
            }
            Some(_) => i += 1,
            None if i + 1 < bytes.len() && b == b'/' && bytes[i + 1] == b'*' => {
                i = css[i + 2..]
                    .find("*/")
                    .map(|rel| i + 2 + rel + 2)
                    .unwrap_or(bytes.len());
            }
            None if b == b'"' || b == b'\'' => {
                quote = Some(b);
                i += 1;
            }
            None if b == b';' => return Some(i + 1),
            None if b == b'\n' => return Some(i),
            None => i += 1,
        }
    }
    None
}

fn skip_leading_css_ws_and_comments(mut s: &str) -> &str {
    loop {
        s = s.trim_start();
        if let Some(after) = s.strip_prefix("/*") {
            if let Some(end) = after.find("*/") {
                s = &after[end + 2..];
                continue;
            }
            return "";
        }
        return s;
    }
}

fn css_import_has_remote_url(body: &str) -> bool {
    let trimmed = skip_leading_css_ws_and_comments(body);
    if let Some((_, inner_start, inner_end, _)) = match_css_url_call(trimmed, 0) {
        let arg = strip_matching_css_quotes(trimmed[inner_start..inner_end].trim());
        return is_remote_url_token(&decode_css_escapes(arg));
    }
    if trimmed.starts_with('"') || trimmed.starts_with('\'') {
        let q = trimmed.as_bytes()[0];
        let mut i = 1usize;
        let bytes = trimmed.as_bytes();
        while i < bytes.len() {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if bytes[i] == q {
                return is_remote_url_token(&decode_css_escapes(&trimmed[1..i]));
            }
            i += 1;
        }
    }
    false
}

fn image_set_has_remote_string(inner: &str) -> bool {
    let bytes = inner.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' || b == b'\'' {
            let before = inner[..i].trim_end();
            let in_type = before.to_ascii_lowercase().ends_with("type(");
            let mut j = i + 1;
            while j < bytes.len() {
                if bytes[j] == b'\\' && j + 1 < bytes.len() {
                    j += 2;
                    continue;
                }
                if bytes[j] == b {
                    break;
                }
                j += 1;
            }
            let lit = &inner[i + 1..j.min(bytes.len())];
            if !in_type && is_remote_url_token(&decode_css_escapes(lit)) {
                return true;
            }
            i = (j + 1).min(bytes.len());
            continue;
        }
        i += 1;
    }
    false
}

fn strip_matching_css_quotes(s: &str) -> &str {
    let b = s.as_bytes();
    if b.len() >= 2
        && ((b[0] == b'"' && b[b.len() - 1] == b'"') || (b[0] == b'\'' && b[b.len() - 1] == b'\''))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

fn read_css_ident(css: &str, start: usize) -> Option<(String, usize)> {
    let bytes = css.as_bytes();
    let mut i = start;
    let mut ident = String::new();
    while i < bytes.len() && ident.len() < 24 {
        let b = bytes[i];
        if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' {
            ident.push(b.to_ascii_lowercase() as char);
            i += 1;
        } else if b == b'\\' {
            let rest = &css[i + 1..];
            if rest.is_empty() || rest.starts_with('\n') || rest.starts_with('\r') {
                return None;
            }
            let mut hex_len = 0usize;
            for hb in rest.bytes().take(6) {
                if hb.is_ascii_hexdigit() {
                    hex_len += 1;
                } else {
                    break;
                }
            }
            if hex_len > 0 {
                let hex_str = &rest[..hex_len];
                let code = u32::from_str_radix(hex_str, 16).ok()?;
                let ch = char::from_u32(code).filter(|c| *c != '\0')?;
                ident.push(ch.to_ascii_lowercase());
                i += 1 + hex_len;
                if i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
            } else {
                let ch = rest.chars().next()?;
                ident.push(ch.to_ascii_lowercase());
                i += 1 + ch.len_utf8();
            }
        } else {
            break;
        }
    }
    if ident.is_empty() {
        None
    } else {
        Some((ident, i))
    }
}

fn match_css_func_call(css: &str, start: usize) -> Option<(String, usize, usize, usize)> {
    let bytes = css.as_bytes();
    if start > 0
        && (bytes[start - 1].is_ascii_alphanumeric()
            || bytes[start - 1] == b'-'
            || bytes[start - 1] == b'_')
    {
        return None;
    }
    let (ident, mut i) = read_css_ident(css, start)?;
    if !matches!(ident.as_str(), "url" | "image-set" | "-webkit-image-set") {
        return None;
    }
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if bytes.get(i).copied() != Some(b'(') {
        return None;
    }
    let inner_start = i + 1;
    let mut j = inner_start;
    let mut quote: Option<u8> = None;
    let mut depth = 1usize;
    while j < bytes.len() {
        let b = bytes[j];
        match quote {
            Some(_) if b == b'\\' && j + 1 < bytes.len() => j += 2,
            Some(q) if b == q => {
                quote = None;
                j += 1;
            }
            Some(_) => j += 1,
            None if b == b'"' || b == b'\'' => {
                quote = Some(b);
                j += 1;
            }
            None if b == b'(' => {
                depth += 1;
                j += 1;
            }
            None if b == b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some((ident, inner_start, j, j + 1));
                }
                j += 1;
            }
            None => j += 1,
        }
    }
    None
}

fn match_css_url_call(css: &str, start: usize) -> Option<(usize, usize, usize, usize)> {
    let (ident, inner_start, inner_end, call_end) = match_css_func_call(css, start)?;
    if ident == "url" {
        Some((
            inner_start.saturating_sub(1),
            inner_start,
            inner_end,
            call_end,
        ))
    } else {
        None
    }
}

struct ParsedAttr<'a> {
    raw_span: &'a str,
    name_lower: String,
    decoded_val: String,
}

fn parse_tag_attrs(attrs: &str) -> Vec<ParsedAttr<'_>> {
    let bytes = attrs.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut out = Vec::new();

    while i < len {
        while i < len && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= len {
            break;
        }
        let attr_start = i;
        let name_start = i;
        while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' && bytes[i] != b'/' {
            i += 1;
        }
        let name_lower = attrs[name_start..i].to_ascii_lowercase();
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let raw_val = if i < len && bytes[i] == b'=' {
            i += 1;
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < len && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let quote = bytes[i];
                i += 1;
                let v_start = i;
                while i < len && bytes[i] != quote {
                    i += 1;
                }
                let v = &attrs[v_start..i];
                if i < len {
                    i += 1;
                }
                v
            } else {
                let v_start = i;
                while i < len && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                &attrs[v_start..i]
            }
        } else {
            ""
        };
        out.push(ParsedAttr {
            raw_span: &attrs[attr_start..i],
            name_lower,
            decoded_val: decode_html_entities_for_attr(raw_val),
        });
    }
    out
}

fn escape_html_attr_double_quoted(val: &str) -> String {
    let mut out = String::with_capacity(val.len());
    for ch in val.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

fn img_attrs_have_remote_url(attrs: &str) -> bool {
    for attr in parse_tag_attrs(attrs) {
        match attr.name_lower.as_str() {
            "src" | "data-src" | "data-original" | "lowsrc" | "dynsrc" | "background" => {
                if is_remote_url_token(&attr.decoded_val) {
                    return true;
                }
            }
            "srcset" => {
                if srcset_has_remote_url(&attr.decoded_val) {
                    return true;
                }
            }
            "style" => {
                if sanitize_css_remote_urls(&attr.decoded_val).1 > 0 {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn source_attrs_have_remote_url(attrs: &str) -> bool {
    for attr in parse_tag_attrs(attrs) {
        match attr.name_lower.as_str() {
            "src" | "data-src" => {
                if is_remote_url_token(&attr.decoded_val) {
                    return true;
                }
            }
            "srcset" => {
                if srcset_has_remote_url(&attr.decoded_val) {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn link_attrs_have_remote_url(attrs: &str) -> bool {
    for attr in parse_tag_attrs(attrs) {
        match attr.name_lower.as_str() {
            "href" => {
                if is_remote_url_token(&attr.decoded_val) {
                    return true;
                }
            }
            "imagesrcset" => {
                if srcset_has_remote_url(&attr.decoded_val) {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn input_image_attrs_have_remote_url(attrs: &str) -> bool {
    let parsed = parse_tag_attrs(attrs);
    let is_image_type = parsed.iter().any(|attr| {
        attr.name_lower == "type" && attr.decoded_val.trim().eq_ignore_ascii_case("image")
    });
    if !is_image_type {
        return false;
    }
    parsed.iter().any(|attr| {
        matches!(
            attr.name_lower.as_str(),
            "src" | "data-src" | "data-original" | "lowsrc"
        ) && is_remote_url_token(&attr.decoded_val)
    })
}

fn svg_image_attrs_have_remote_url(attrs: &str) -> bool {
    for attr in parse_tag_attrs(attrs) {
        match attr.name_lower.as_str() {
            "href" | "xlink:href" | "src" | "data-src" => {
                if is_remote_url_token(&attr.decoded_val) {
                    return true;
                }
            }
            "style" => {
                if sanitize_css_remote_urls(&attr.decoded_val).1 > 0 {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn rewrite_tag_remote_css_and_background(
    raw_tag: &str,
    trimmed_inner: &str,
    name_end: usize,
) -> (String, usize) {
    let tag_head = &trimmed_inner[..name_end];
    let attrs_raw = &trimmed_inner[name_end..];
    let self_closing = attrs_raw.trim_end().ends_with('/');
    let attrs_slice = if self_closing {
        attrs_raw.trim_end().strip_suffix('/').unwrap_or(attrs_raw)
    } else {
        attrs_raw
    };
    let parsed = parse_tag_attrs(attrs_slice);
    let mut changed = false;
    let mut blocked = 0usize;
    let mut kept_attrs: Vec<String> = Vec::with_capacity(parsed.len());

    let is_video = tag_head.eq_ignore_ascii_case("video");
    for attr in parsed {
        if attr.name_lower == "background" && is_remote_url_token(&attr.decoded_val) {
            changed = true;
            blocked += 1;
            continue;
        }
        if is_video
            && matches!(attr.name_lower.as_str(), "poster" | "src" | "data-src")
            && is_remote_url_token(&attr.decoded_val)
        {
            changed = true;
            blocked += 1;
            continue;
        }
        if attr.name_lower == "style" {
            let (clean_css, n) = sanitize_css_remote_urls(&attr.decoded_val);
            if n > 0 {
                changed = true;
                blocked += n;
                kept_attrs.push(format!(
                    "style=\"{}\"",
                    escape_html_attr_double_quoted(&clean_css)
                ));
                continue;
            }
        }
        kept_attrs.push(attr.raw_span.to_string());
    }

    if !changed {
        return (raw_tag.to_string(), 0);
    }
    let mut rebuilt = String::with_capacity(raw_tag.len());
    rebuilt.push('<');
    rebuilt.push_str(tag_head);
    for attr in kept_attrs {
        rebuilt.push(' ');
        rebuilt.push_str(&attr);
    }
    if self_closing {
        rebuilt.push_str(" /");
    }
    rebuilt.push('>');
    (rebuilt, blocked)
}

/// Strip remote `<img>`, `<source srcset>`, `<svg><image>`, remote `background` attributes,
/// remote CSS `url(...)` / `@import` inside `style`/`<style>`, and `<script>` blocks from HTML
/// while preserving `<head>`, safe `<style>`, `<table>`, safe inline styles, and `data:`/`cid:`
/// images for sandboxed WebView2 thread rendering.
pub fn strip_remote_images_for_webview(html: &str) -> (String, usize) {
    let mut out = String::with_capacity(html.len());
    let mut blocked_count = 0usize;
    let mut dropped_svg_image_depth = 0usize;
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut pos = 0usize;

    while pos < len {
        let Some(rel) = html[pos..].find('<') else {
            out.push_str(&html[pos..]);
            break;
        };
        out.push_str(&html[pos..pos + rel]);
        let tag_start = pos + rel;

        if html[tag_start..].starts_with("<!--") {
            if let Some(end_rel) = html[tag_start + 4..].find("-->") {
                let end = tag_start + 4 + end_rel + 3;
                out.push_str(&html[tag_start..end]);
                pos = end;
            } else {
                out.push_str(&html[tag_start..]);
                break;
            }
            continue;
        }

        if bytes
            .get(tag_start + 1)
            .is_some_and(|b| *b == b'!' || *b == b'?')
        {
            if let Some(tag_end) = find_tag_end_quote_aware(html, tag_start + 1) {
                out.push_str(&html[tag_start..tag_end]);
                pos = tag_end;
            } else {
                out.push_str(&html[tag_start..]);
                break;
            }
            continue;
        }

        let Some(tag_end) = find_tag_end_quote_aware(html, tag_start + 1) else {
            out.push_str(&html[tag_start..]);
            break;
        };

        let inner = &html[tag_start + 1..tag_end - 1];
        let trimmed = inner.trim_start();
        if trimmed.starts_with('/') {
            let close_name = trimmed[1..]
                .trim_start()
                .split(|c: char| c.is_ascii_whitespace() || c == '/')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            if matches!(close_name.as_str(), "image" | "feimage") && dropped_svg_image_depth > 0 {
                dropped_svg_image_depth -= 1;
                pos = tag_end;
                continue;
            }
            if close_name == "link" {
                pos = tag_end;
                continue;
            }
            out.push_str(&html[tag_start..tag_end]);
            pos = tag_end;
            continue;
        }

        let name_end = trimmed
            .find(|c: char| c.is_ascii_whitespace() || c == '/')
            .unwrap_or(trimmed.len());
        let tag_name = trimmed[..name_end].to_ascii_lowercase();
        let attrs = &trimmed[name_end..];
        let self_closing = trimmed.trim_end().ends_with('/');

        if tag_name == "script" {
            pos = find_closing_raw_tag_end(html, tag_end, b"</script").unwrap_or(len);
            continue;
        }

        if tag_name == "style" {
            if let Some(close_end) = find_closing_raw_tag_end(html, tag_end, b"</style") {
                let close_start = html[tag_end..close_end]
                    .rfind('<')
                    .map(|r| tag_end + r)
                    .unwrap_or(close_end);
                let css_body = &html[tag_end..close_start];
                let (clean_css, css_blocked) = sanitize_css_remote_urls(css_body);
                blocked_count += css_blocked;
                out.push_str(&html[tag_start..tag_end]);
                out.push_str(&clean_css);
                out.push_str(&html[close_start..close_end]);
                pos = close_end;
            } else {
                let (clean_css, css_blocked) = sanitize_css_remote_urls(&html[tag_end..]);
                blocked_count += css_blocked;
                out.push_str(&html[tag_start..tag_end]);
                out.push_str(&clean_css);
                break;
            }
            continue;
        }

        if tag_name == "link" {
            if link_attrs_have_remote_url(attrs) {
                blocked_count += 1;
            }
            pos = tag_end;
            continue;
        }

        if tag_name == "img" && img_attrs_have_remote_url(attrs) {
            blocked_count += 1;
            pos = tag_end;
            continue;
        }

        if tag_name == "input" && input_image_attrs_have_remote_url(attrs) {
            blocked_count += 1;
            pos = tag_end;
            continue;
        }

        if tag_name == "source" && source_attrs_have_remote_url(attrs) {
            blocked_count += 1;
            pos = tag_end;
            continue;
        }

        if matches!(tag_name.as_str(), "image" | "feimage")
            && svg_image_attrs_have_remote_url(attrs)
        {
            blocked_count += 1;
            if !self_closing {
                dropped_svg_image_depth += 1;
            }
            pos = tag_end;
            continue;
        }

        let (rewritten_tag, tag_blocked) =
            rewrite_tag_remote_css_and_background(&html[tag_start..tag_end], trimmed, name_end);
        blocked_count += tag_blocked;
        out.push_str(&rewritten_tag);
        pos = tag_end;
    }

    (out, blocked_count)
}

/// Convert plain text into escaped HTML paragraphs so it can be rendered in a
/// selectable rich-text view without accidental Markdown interpretation.
pub fn plain_text_to_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 32);
    for para in text.split("\n\n") {
        out.push_str("<p>");
        let mut first_line = true;
        for line in para.lines() {
            if !first_line {
                out.push_str("<br>");
            }
            first_line = false;
            for ch in line.chars() {
                match ch {
                    '&' => out.push_str("&amp;"),
                    '<' => out.push_str("&lt;"),
                    '>' => out.push_str("&gt;"),
                    _ => out.push(ch),
                }
            }
        }
        out.push_str("</p>");
    }
    if out.is_empty() {
        "<p></p>".to_string()
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_stripping_preserves_readable_lines() {
        let html = "<html><head><style>body{color:red}</style></head><body><p>你好，世界</p><p>第二行 &amp; 测试</p></body></html>";
        let text = html_to_readable_text(html);
        assert!(text.contains("你好，世界"));
        assert!(text.contains("第二行 & 测试"));
        assert!(!text.contains("color:red"));
    }

    #[test]
    fn html_stripping_separates_adjacent_blocks_and_table_rows() {
        let html = "<div>You authored the thread.</div><p>Message ID: &lt;abc@github.com&gt;</p>";
        let text = html_to_readable_text(html);
        assert_eq!(
            text,
            "You authored the thread.\nMessage ID: <abc@github.com>"
        );
    }

    #[test]
    fn sanitize_html_blocks_remote_images_and_scripts() {
        let raw = "<html><head><style>x{}</style></head><body><script>alert(1)</script><p>正文</p><img src=\"https://tracker.example/p.png\"></body></html>";
        let (clean, blocked) = sanitize_html_for_display(raw, true);
        assert_eq!(blocked, 1);
        assert!(clean.contains("<p>正文</p>"));
        assert!(!clean.contains("alert(1)"));
        assert!(!clean.contains("tracker.example"));

        let (allowed, blocked2) = sanitize_html_for_display(raw, false);
        assert_eq!(blocked2, 0);
        assert!(allowed.contains("tracker.example"));
    }

    #[test]
    fn plain_text_to_html_escapes_special_chars() {
        assert_eq!(
            plain_text_to_html("a < b & c\nline2"),
            "<p>a &lt; b &amp; c<br>line2</p>"
        );
    }

    #[test]
    fn strip_tracking_params_keeps_legit_params_and_cleans_html_links() {
        assert_eq!(
            strip_tracking_params(
                "https://example.com/post?id=42&utm_source=mail&fbclid=xyz#section"
            ),
            "https://example.com/post?id=42#section"
        );
        assert_eq!(
            strip_tracking_params("https://example.com/post?gclid=123&utm_medium=email"),
            "https://example.com/post"
        );
        assert_eq!(
            strip_tracking_params("mailto:alice@example.com"),
            "mailto:alice@example.com"
        );

        let raw = r#"<p><a href="https://example.com/doc?page=2&utm_campaign=spring&msclkid=9">Link</a></p>"#;
        let (cleaned, _) = sanitize_html_for_display_with_options(raw, true, true);
        assert!(cleaned.contains("https://example.com/doc?page=2\""));
        assert!(!cleaned.contains("utm_campaign"));
        assert!(!cleaned.contains("msclkid"));
    }

    #[test]
    fn unwraps_layout_tables_and_preserves_data_table_cell_breaks() {
        let raw = r#"<table role="presentation"><tbody><tr><td><h3>Title</h3><center>Sub</center><table><tr><th>Status</th><th>Job</th></tr><tr><td>Fail</td><td><div>Build</div><div>1m</div></td></tr></table></td></tr></tbody></table>"#;
        let (cleaned, _) = sanitize_html_for_display_with_options(raw, false, false);
        assert!(cleaned.contains("<h3>Title</h3>"));
        assert!(cleaned.contains("<div>Sub</div>"));
        assert!(cleaned.contains("<table><tr><th>Status</th><th>Job</th></tr>"));
        assert!(cleaned.contains("<td>Build<br>1m<br></td>"));
    }

    #[test]
    fn maps_inline_font_weight_and_large_font_size() {
        let raw = r#"<div style="font-size: 20px; font-weight: 600;">Heading</div><p style="font-size: 18px;">Subhead</p><span style="font-weight: bold;">Bold</span><table><tr><th>A</th><th>B</th></tr><tr><td>1</td><td><div style="font-weight: 700;">Build</div><div>1m</div></td></tr></table>"#;
        let (cleaned, _) = sanitize_html_for_display_with_options(raw, false, false);
        assert!(cleaned.contains("<h3>Heading</h3>"), "got: {cleaned}");
        assert!(cleaned.contains("<h4>Subhead</h4>"), "got: {cleaned}");
        assert!(
            cleaned.contains(r#"<span style="font-weight: bold;"><b>Bold</b></span>"#),
            "got: {cleaned}"
        );
        assert!(
            cleaned.contains("<td><b>Build</b><br>1m<br></td>"),
            "got: {cleaned}"
        );
    }

    #[test]
    fn sanitize_html_strips_hidden_preheader_elements() {
        let raw = r#"<div style="display:none;max-height:0px;overflow:hidden;"><span>Hidden preheader</span></div><div style="visibility: hidden !important;">Also hidden</div><p hidden>Attr hidden</p><div style="font-size:0;opacity:0;">Zero hidden</div><p style="display:block;">Visible body</p>"#;
        let (clean, _) = sanitize_html_for_display_with_options(raw, false, false);
        assert!(!clean.contains("Hidden preheader"), "got: {clean}");
        assert!(!clean.contains("Also hidden"), "got: {clean}");
        assert!(!clean.contains("Attr hidden"), "got: {clean}");
        assert!(!clean.contains("Zero hidden"), "got: {clean}");
        assert!(clean.contains("Visible body"), "got: {clean}");
    }

    #[test]
    fn sanitize_html_recovers_from_unclosed_hidden_tags_at_boundaries() {
        let raw = concat!(
            r#"<table><tr><td><div style="display:none">Preheader<span>unclosed</td><td><p>Cell body</p></td></tr></table>"#,
            r#"<p style="display:none">Hidden p<p>Next p</p>"#,
            r#"<div style="display:none"><span>unclosed inner</div><p>After outer div</p>"#,
        );
        let (clean, _) = sanitize_html_for_display_with_options(raw, false, false);
        assert!(!clean.contains("Preheader"), "got: {clean}");
        assert!(!clean.contains("unclosed"), "got: {clean}");
        assert!(!clean.contains("Hidden p"), "got: {clean}");
        assert!(clean.contains("Cell body"), "got: {clean}");
        assert!(clean.contains("<p>Next p</p>"), "got: {clean}");
        assert!(clean.contains("<p>After outer div</p>"), "got: {clean}");
    }

    #[test]
    fn strip_remote_images_for_webview_preserves_styles_tables_and_inline_images() {
        let raw = concat!(
            "<html><head><style>.card { color: red; } /* <img src=\"https://fake\"> */</style></head>",
            "<body><!-- <img src=\"https://comment.example/a.png\"> -->",
            "<script>alert(1)</script>",
            "<table width=\"600\"><tr><td>",
            "<img alt=\"1 > 0\" SRC=\"HTTPS://tracker.example/pixel.png\" />",
            "<img srcset=\"data:image/png;base64,AAA 1x, https://cdn.example/b.png 2x\">",
            "<img alt=\"https://safe-alt.example\" src=\"data:image/png;base64,BBB\">",
            "<img src=\"cid:logo@example.com\">",
            "<p style=\"color: blue\">正文</p>",
            "</td></tr></table></body></html>"
        );
        let (stripped, blocked) = strip_remote_images_for_webview(raw);
        assert_eq!(blocked, 2, "stripped: {stripped}");
        assert!(stripped.contains("<style>.card { color: red; }"));
        assert!(stripped.contains("<table width=\"600\">"));
        assert!(stripped.contains("<p style=\"color: blue\">正文</p>"));
        assert!(stripped.contains("src=\"data:image/png;base64,BBB\""));
        assert!(stripped.contains("src=\"cid:logo@example.com\""));
        assert!(!stripped.contains("tracker.example"));
        assert!(!stripped.contains("cdn.example/b.png"));
        assert!(!stripped.contains("<script>"));
    }

    #[test]
    fn strip_remote_images_blocks_entities_css_background_source_and_svg_image() {
        let raw = concat!(
            "<html><head><style>",
            ".bg { background-image: url(\"https://tracker.example/style.png\"); }",
            "/* url(https://comment.example/ignored.png) */",
            ".safe { background-image: url(data:image/png;base64,AAA); }",
            "</style></head><body>",
            "<img src=\"&#104;&#116;&#116;&#112;&#115;&#58;//tracker.example/ent.png\">",
            "<img src=\"ht&#9;tp://tracker.example/tab.png\">",
            "<div style=\"background-image: url(&#x68;ttps://tracker.example/inline.png); color: red\">hi</div>",
            "<table background=\"https://tracker.example/tbl.png\"><tr><td background=\"//tracker.example/td.png\">ok</td></tr></table>",
            "<picture><source srcset=\"https://tracker.example/hi.webp 2x\"><img src=\"cid:logo@example.com\"></picture>",
            "<svg><image href=\"https://tracker.example/svg.png\" /><image xlink:href=\"data:image/png;base64,BBB\" /></svg>",
            "</body></html>"
        );
        let (stripped, blocked) = super::strip_remote_images_for_webview(raw);
        assert_eq!(blocked, 8, "stripped: {stripped}");
        assert!(
            !stripped.contains("tracker.example"),
            "stripped: {stripped}"
        );
        assert!(stripped.contains("url(data:image/png;base64,AAA)"));
        assert!(stripped.contains("/* url(https://comment.example/ignored.png) */"));
        assert!(stripped.contains("color: red"));
        assert!(stripped.contains("src=\"cid:logo@example.com\""));
        assert!(stripped.contains("xlink:href=\"data:image/png;base64,BBB\""));
        assert!(stripped.contains("<td>ok</td>"));
    }

    #[test]
    fn strip_remote_images_and_display_sanitizer_block_css_escapes_links_inputs_video_feimage_and_entities(
    ) {
        let raw = concat!(
            "<html><head>",
            "<link rel=\"dns-prefetch\" href=\"//dns.tracker.example\">",
            "<style>",
            "@\\import \"https://css.tracker.example/a.css\";",
            ".a { background: u\\rl(https://css.tracker.example/b.png); }",
            ".b { background-image: image-set(\"https://css.tracker.example/c.png\" 1x); }",
            ".c { background-image: image-set(\"data:image/png;base64,AAA\" 1x); }",
            "</style></head><body>",
            "<input type=\"image\" src=\"https://form.tracker.example/btn.png\">",
            "<video poster=\"https://vid.tracker.example/p.jpg\"><source src=\"https://vid.tracker.example/v.mp4\">Video</video>",
            "<svg><feImage href=\"https://svg.tracker.example/f.png\" /></svg>",
            "</body></html>"
        );
        let (stripped, blocked) = super::strip_remote_images_for_webview(raw);
        assert_eq!(blocked, 8, "stripped: {stripped}");
        assert!(!stripped.contains("tracker.example"), "{stripped}");
        assert!(!stripped.contains("<link"), "{stripped}");
        assert!(!stripped.contains("poster="), "{stripped}");
        assert!(!stripped.contains("feImage"), "{stripped}");
        assert!(
            stripped.contains("image-set(\"data:image/png;base64,AAA\" 1x)"),
            "{stripped}"
        );
        assert!(stripped.contains("Video</video>"), "{stripped}");

        let display_raw = concat!(
            "<link rel=\"dns-prefetch\" href=\"//dns.tracker.example\">",
            "<img src=\"//proto.tracker.example/p.png\">",
            "<img src=\"&#0000000000104;ttps://ent.tracker.example/e.png\">",
            "<img src=\"data:image/png;base64,BBB\">",
            "<p>Body</p>"
        );
        let (clean, disp_blocked) =
            super::sanitize_html_for_display_with_options(display_raw, true, false);
        assert_eq!(disp_blocked, 3, "clean: {clean}");
        assert!(!clean.contains("tracker.example"), "{clean}");
        assert!(!clean.contains("<link"), "{clean}");
        assert!(clean.contains("data:image/png;base64,BBB"), "{clean}");
        assert!(clean.contains("<p>Body</p>"), "{clean}");
    }
}
