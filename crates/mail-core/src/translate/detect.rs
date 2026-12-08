//! 离线语种检测（基于 `whatlang`），仅在判断阅读器是否提示“此邮件为外语”和
//! 写信器智能推荐目标语言时运行在本地，不会把任何正文发送到远端。

use super::base;

/// 提取 HTML 或纯文本的可见自然语言正文：跳过 `<blockquote>`、`<style>`、
/// `<script>` 块与 `>` 引用行，解码常见实体。
pub(crate) fn visible_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len() / 2);
    let mut in_tag = false;
    let mut tag = String::new();
    let mut skip_depth = 0usize;
    for c in input.chars() {
        if in_tag {
            if c == '>' {
                in_tag = false;
                let t = tag.trim().to_ascii_lowercase();
                let name: String = t
                    .trim_start_matches('/')
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric())
                    .collect();
                if matches!(name.as_str(), "blockquote" | "style" | "script") {
                    if t.starts_with('/') {
                        skip_depth = skip_depth.saturating_sub(1);
                    } else {
                        skip_depth += 1;
                    }
                }
                out.push(' ');
                tag.clear();
            } else {
                tag.push(c);
            }
        } else if c == '<' {
            in_tag = true;
        } else if skip_depth == 0 {
            out.push(c);
        }
    }
    let out = out
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&");
    out.lines()
        .filter(|l| !l.trim_start().starts_with('>'))
        .collect::<Vec<_>>()
        .join("\n")
}

fn is_cjk_char(c: char) -> bool {
    matches!(
        c as u32,
        0x3040..=0x30FF // 平假名 / 片假名
        | 0x3400..=0x4DBF // CJK 扩展 A
        | 0x4E00..=0x9FFF // CJK 统一汉字
        | 0xAC00..=0xD7AF // 韩文音节
        | 0xF900..=0xFAFF // CJK 兼容汉字
    )
}

/// 离线识别文本语种，返回本模块统一的语言码（无法可靠判断则返回 `None`）。
pub fn detect(input: &str) -> Option<String> {
    let text = visible_text(input);
    let text: String = text.chars().take(4000).collect();
    let cjk_count = text.chars().filter(|&c| is_cjk_char(c)).count();
    let alpha_count = text.chars().filter(|c| c.is_alphabetic()).count();
    // 汉字/假名/谚文单字信息密度高，12 字即可稳定识别；拉丁等拼音文字需至少 35 个字母。
    if cjk_count < 12 && alpha_count < 35 {
        return None;
    }
    let info = whatlang::detect(&text)?;
    if !info.is_reliable() {
        return None;
    }
    let code = match info.lang().code() {
        "ara" => "ar",
        "bul" => "bg",
        "cat" => "ca",
        "ces" => "cs",
        "cmn" => "zh-Hans",
        "dan" => "da",
        "deu" => "de",
        "ell" => "el",
        "eng" => "en",
        "est" => "et",
        "fin" => "fi",
        "fra" => "fr",
        "heb" => "he",
        "hin" => "hi",
        "hrv" => "hr",
        "hun" => "hu",
        "ind" => "id",
        "ita" => "it",
        "jpn" => "ja",
        "kor" => "ko",
        "lav" => "lv",
        "lit" => "lt",
        "nld" => "nl",
        "nob" => "nb",
        "pol" => "pl",
        "por" => "pt",
        "ron" => "ro",
        "rus" => "ru",
        "slk" => "sk",
        "slv" => "sl",
        "spa" => "es",
        "srp" => "sr",
        "swe" => "sv",
        "tha" => "th",
        "tur" => "tr",
        "ukr" => "uk",
        "vie" => "vi",
        other => other,
    };
    Some(code.to_string())
}

/// 判断检测出的语言与目标语言是否属于不同语种（忽略地区变体差异）。
pub fn differs(detected: &str, target: &str) -> bool {
    base(detected) != base(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_detect_identifies_languages_and_ignores_quotes() {
        let de =
            "<p>Vielen Dank für Ihre Nachricht. Wir melden uns so bald wie möglich bei Ihnen, \
                  spätestens aber bis Ende der Woche.</p>";
        assert_eq!(detect(de).as_deref(), Some("de"));

        let zh = "<p>您好，请查收本季度项目进度报告，如有任何问题请随时与我联系。</p>";
        assert_eq!(detect(zh).as_deref(), Some("zh-Hans"));

        let reply = format!(
            "<p>Thanks, that works for me. I will bring the printed plans and the budget, and we can go through \
             both before lunch. See you on Friday at the office then.</p><blockquote>{de}{de}{de}</blockquote>"
        );
        assert_eq!(detect(&reply).as_deref(), Some("en"));
        assert_eq!(detect("<p>OK</p>"), None);
        assert!(differs("de", "en"));
        assert!(!differs("zh-Hans", "zh-Hant"));
        assert!(!differs("pt", "pt-BR"));
    }
}
