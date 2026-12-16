use async_imap::imap_proto::types::{
    BodyContentCommon, BodyContentSinglePart, BodyParams, BodyStructure, ContentEncoding,
    SectionPath,
};
use mail_parser::MessageParser;

use super::MAX_INLINE_CID_BYTES;
use crate::AUTO_CACHE_ATTACHMENT_MAX_BYTES;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PlannedBodyPart {
    pub(super) section: String,
    pub(super) mime_type: String,
    pub(super) charset: Option<String>,
    pub(super) transfer_encoding: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PlannedInlineCid {
    pub(super) section: String,
    pub(super) cid: String,
    pub(super) mime_type: String,
    pub(super) transfer_encoding: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PlannedAttachment {
    pub(super) section: String,
    pub(super) filename: String,
    pub(super) mime_type: String,
    pub(super) estimated_size: usize,
    pub(super) transfer_encoding: String,
    pub(super) download_now: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct BodyStructureFetchPlan {
    pub(super) body_parts: Vec<PlannedBodyPart>,
    pub(super) inline_cids: Vec<PlannedInlineCid>,
    pub(super) attachments: Vec<PlannedAttachment>,
    pub(super) is_pgp_mime: bool,
}

impl BodyStructureFetchPlan {
    pub(super) fn has_deferred_attachments(&self) -> bool {
        self.attachments.iter().any(|a| !a.download_now)
    }
}

fn estimated_decoded_size(
    common: &BodyContentCommon<'_>,
    other: &BodyContentSinglePart<'_>,
) -> usize {
    if let Some(size) = common
        .disposition
        .as_ref()
        .and_then(|d| body_param_value(&d.params, "size"))
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&s| s > 0)
    {
        return size;
    }
    let octets = other.octets as usize;
    match other.transfer_encoding {
        ContentEncoding::Base64 => {
            // Base64 按 RFC 2045 每 76 字符插入一对 `\r\n`（约占 2/78）。
            let effective = octets.saturating_sub((octets / 78) * 2);
            effective / 4 * 3
        }
        _ => octets,
    }
}

fn encoding_str(enc: &ContentEncoding<'_>) -> String {
    match enc {
        ContentEncoding::SevenBit => "7bit".to_string(),
        ContentEncoding::EightBit => "8bit".to_string(),
        ContentEncoding::Binary => "binary".to_string(),
        ContentEncoding::Base64 => "base64".to_string(),
        ContentEncoding::QuotedPrintable => "quoted-printable".to_string(),
        ContentEncoding::Other(s) => s.to_string(),
    }
}

fn decode_mime_param(raw: &str) -> String {
    let cleaned = raw.replace(['\r', '\n'], "").trim().to_string();
    if !cleaned.contains("=?") {
        return cleaned;
    }
    let synthetic = format!("Subject: {cleaned}\r\n\r\n");
    MessageParser::default()
        .parse(synthetic.as_bytes())
        .and_then(|msg| msg.subject().map(str::to_string))
        .unwrap_or(cleaned)
}

fn body_param_value(params: &BodyParams<'_>, key: &str) -> Option<String> {
    params.as_ref()?.iter().find_map(|(k, v)| {
        k.eq_ignore_ascii_case(key)
            .then(|| decode_mime_param(v.as_ref()))
            .filter(|s| !s.is_empty())
    })
}

fn percent_decode_bytes(raw: &str) -> Vec<u8> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn decode_charset_octets(bytes: &[u8], charset: Option<&str>) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    let use_utf8 = charset.is_none_or(|cs| {
        let c = cs.trim();
        c.is_empty() || c.eq_ignore_ascii_case("utf-8") || c.eq_ignore_ascii_case("us-ascii")
    });
    let text = if use_utf8 {
        String::from_utf8_lossy(bytes).into_owned()
    } else {
        use base64::Engine as _;
        let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
        decode_text_section(b64.as_bytes(), "text/plain", charset, "base64", false)
            .unwrap_or_else(|| String::from_utf8_lossy(bytes).into_owned())
    };
    text.replace(['\r', '\n'], "").trim().to_string()
}

pub(super) fn decode_rfc2231_param(params: &BodyParams<'_>, base_key: &str) -> Option<String> {
    let list = params.as_ref()?;
    let prefix = format!("{base_key}*");
    let mut segments: Vec<(usize, bool, &str)> = Vec::new();
    for (k, v) in list {
        let raw_k = k.as_ref();
        if raw_k.len() <= prefix.len()
            || !raw_k
                .as_bytes()
                .get(..prefix.len())
                .is_some_and(|b| b.eq_ignore_ascii_case(prefix.as_bytes()))
        {
            continue;
        }
        let Some(suffix) = raw_k.get(prefix.len()..) else {
            continue;
        };
        let (digits, encoded) = match suffix.strip_suffix('*') {
            Some(d) => (d, true),
            None => (suffix, false),
        };
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(idx) = digits.parse::<usize>() {
                segments.push((idx, encoded, v.as_ref()));
            }
        }
    }
    if !segments.is_empty() {
        segments.sort_by_key(|(idx, _, _)| *idx);
        let mut charset: Option<String> = None;
        let mut octets: Vec<u8> = Vec::new();
        for (pos, (_idx, encoded, val)) in segments.into_iter().enumerate() {
            if encoded {
                let raw_part = if pos == 0 {
                    let mut parts = val.splitn(3, '\'');
                    match (parts.next(), parts.next(), parts.next()) {
                        (Some(cs), Some(_lang), Some(rest)) => {
                            let cs = cs.trim();
                            if !cs.is_empty() {
                                charset = Some(cs.to_string());
                            }
                            rest
                        }
                        _ => val,
                    }
                } else {
                    val
                };
                octets.extend_from_slice(&percent_decode_bytes(raw_part));
            } else {
                octets.extend_from_slice(val.as_bytes());
            }
        }
        let decoded = decode_charset_octets(&octets, charset.as_deref());
        if !decoded.is_empty() {
            return Some(decoded);
        }
    }

    if let Some((_, v)) = list
        .iter()
        .find(|(k, _)| k.as_ref().eq_ignore_ascii_case(&prefix))
    {
        let val = v.as_ref();
        let mut parts = val.splitn(3, '\'');
        let (charset, rest) = match (parts.next(), parts.next(), parts.next()) {
            (Some(cs), Some(_lang), Some(rest)) => {
                let cs = cs.trim();
                ((!cs.is_empty()).then_some(cs), rest)
            }
            _ => (None, val),
        };
        let octets = percent_decode_bytes(rest);
        let decoded = decode_charset_octets(&octets, charset);
        if !decoded.is_empty() {
            return Some(decoded);
        }
    }

    body_param_value(params, base_key)
}

fn extract_bs_filename(
    common: &BodyContentCommon<'_>,
    fallback_idx: usize,
    default_ext: &str,
) -> String {
    common
        .disposition
        .as_ref()
        .and_then(|d| decode_rfc2231_param(&d.params, "filename"))
        .or_else(|| decode_rfc2231_param(&common.ty.params, "name"))
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("attachment-{fallback_idx}{default_ext}"))
}

pub(super) fn plan_bodystructure_fetch(bs: &BodyStructure<'_>) -> BodyStructureFetchPlan {
    fn walk(bs: &BodyStructure<'_>, section: &str, plan: &mut BodyStructureFetchPlan) {
        match bs {
            BodyStructure::Multipart { bodies, .. } => {
                for (i, child) in bodies.iter().enumerate() {
                    let child_section = if section.is_empty() {
                        format!("{}", i + 1)
                    } else {
                        format!("{section}.{}", i + 1)
                    };
                    walk(child, &child_section, plan);
                }
            }
            BodyStructure::Text { common, other, .. } => {
                let is_att_disp = common
                    .disposition
                    .as_ref()
                    .is_some_and(|d| d.ty.eq_ignore_ascii_case("attachment"));
                let is_plain = common.ty.ty.eq_ignore_ascii_case("text")
                    && common.ty.subtype.eq_ignore_ascii_case("plain");
                let is_html = common.ty.ty.eq_ignore_ascii_case("text")
                    && common.ty.subtype.eq_ignore_ascii_case("html");
                let is_calendar = common.ty.ty.eq_ignore_ascii_case("text")
                    && common.ty.subtype.eq_ignore_ascii_case("calendar");
                let mime_type = format!(
                    "{}/{}",
                    common.ty.ty.to_ascii_lowercase(),
                    common.ty.subtype.to_ascii_lowercase()
                );

                if !is_att_disp && (is_plain || is_html) && !is_calendar {
                    plan.body_parts.push(PlannedBodyPart {
                        section: section.to_string(),
                        mime_type,
                        charset: body_param_value(&common.ty.params, "charset"),
                        transfer_encoding: encoding_str(&other.transfer_encoding),
                    });
                } else if is_att_disp || is_calendar {
                    let size = estimated_decoded_size(common, other);
                    let default_ext = if is_calendar { ".ics" } else { ".txt" };
                    let filename =
                        extract_bs_filename(common, plan.attachments.len() + 1, default_ext);
                    plan.attachments.push(PlannedAttachment {
                        section: section.to_string(),
                        filename,
                        mime_type,
                        estimated_size: size,
                        transfer_encoding: encoding_str(&other.transfer_encoding),
                        download_now: size <= AUTO_CACHE_ATTACHMENT_MAX_BYTES,
                    });
                }
            }
            BodyStructure::Basic { common, other, .. }
            | BodyStructure::Message { common, other, .. } => {
                let mime_type = format!(
                    "{}/{}",
                    common.ty.ty.to_ascii_lowercase(),
                    common.ty.subtype.to_ascii_lowercase()
                );
                if mime_type == "message/disposition-notification" {
                    return;
                }
                let is_att_disp = common
                    .disposition
                    .as_ref()
                    .is_some_and(|d| d.ty.eq_ignore_ascii_case("attachment"));
                let is_image = common.ty.ty.eq_ignore_ascii_case("image");
                let cid = other
                    .id
                    .as_deref()
                    .map(str::trim)
                    .map(|s| {
                        s.trim_matches(|c| c == '<' || c == '>')
                            .to_ascii_lowercase()
                    })
                    .filter(|s| !s.is_empty());
                let size = estimated_decoded_size(common, other);

                if let Some(cid) = cid {
                    if !is_att_disp && (is_image || mime_type == "application/octet-stream") {
                        if size <= MAX_INLINE_CID_BYTES {
                            plan.inline_cids.push(PlannedInlineCid {
                                section: section.to_string(),
                                cid,
                                mime_type,
                                transfer_encoding: encoding_str(&other.transfer_encoding),
                            });
                        }
                        return;
                    }
                }

                let default_ext = match mime_type.as_str() {
                    "message/rfc822" => ".eml",
                    _ => ".bin",
                };
                let filename = extract_bs_filename(common, plan.attachments.len() + 1, default_ext);
                plan.attachments.push(PlannedAttachment {
                    section: section.to_string(),
                    filename,
                    mime_type,
                    estimated_size: size,
                    transfer_encoding: encoding_str(&other.transfer_encoding),
                    download_now: size <= AUTO_CACHE_ATTACHMENT_MAX_BYTES,
                });
            }
        }
    }

    let mut plan = BodyStructureFetchPlan::default();
    if let BodyStructure::Multipart { common, .. } = bs {
        if common.ty.ty.eq_ignore_ascii_case("multipart") {
            let proto = body_param_value(&common.ty.params, "protocol")
                .map(|p| p.trim().trim_matches('"').trim().to_ascii_lowercase());
            let is_encrypted = common.ty.subtype.eq_ignore_ascii_case("encrypted")
                && proto
                    .as_deref()
                    .is_none_or(|p| p == "application/pgp-encrypted");
            let is_signed = common.ty.subtype.eq_ignore_ascii_case("signed")
                && proto
                    .as_deref()
                    .is_none_or(|p| p == "application/pgp-signature");
            if is_encrypted || is_signed {
                plan.is_pgp_mime = true;
            }
        }
    }
    let root_section = if matches!(bs, BodyStructure::Multipart { .. }) {
        ""
    } else {
        "1"
    };
    walk(bs, root_section, &mut plan);
    if !plan.is_pgp_mime
        && matches!(
            bs,
            BodyStructure::Multipart { common, .. }
                if common.ty.ty.eq_ignore_ascii_case("multipart")
                    && common.ty.subtype.eq_ignore_ascii_case("mixed")
        )
        && plan.attachments.iter().any(|a| {
            a.mime_type
                .eq_ignore_ascii_case("application/pgp-encrypted")
        })
    {
        plan.is_pgp_mime = true;
    }
    plan
}

pub(super) fn section_path_for(section: &str) -> Option<SectionPath> {
    let nums: Option<Vec<u32>> = section
        .trim()
        .split('.')
        .filter(|s| !s.is_empty())
        .map(|s| s.parse::<u32>().ok())
        .collect();
    let nums = nums?;
    if nums.is_empty() {
        None
    } else {
        Some(SectionPath::Part(nums, None))
    }
}

pub(super) fn decode_text_section(
    raw: &[u8],
    mime_type: &str,
    charset: Option<&str>,
    transfer_encoding: &str,
    is_html: bool,
) -> Option<String> {
    let mut mime_bytes = Vec::with_capacity(raw.len() + 128);
    let safe_ct = mime_type.replace(['\r', '\n'], "");
    if let Some(cs) = charset.filter(|s| !s.trim().is_empty()) {
        let safe_cs = cs.replace(['\r', '\n', '"'], "");
        mime_bytes.extend_from_slice(
            format!("Content-Type: {safe_ct}; charset=\"{safe_cs}\"\r\n").as_bytes(),
        );
    } else {
        mime_bytes.extend_from_slice(format!("Content-Type: {safe_ct}\r\n").as_bytes());
    }
    if !transfer_encoding.trim().is_empty() {
        let safe_te = transfer_encoding.replace(['\r', '\n'], "");
        mime_bytes
            .extend_from_slice(format!("Content-Transfer-Encoding: {safe_te}\r\n").as_bytes());
    }
    mime_bytes.extend_from_slice(b"\r\n");
    mime_bytes.extend_from_slice(raw);

    let parsed = MessageParser::default().parse(&mime_bytes)?;
    if is_html {
        parsed.body_html(0).map(|h| h.into_owned())
    } else {
        parsed.body_text(0).map(|t| t.into_owned())
    }
}

pub(super) fn decode_binary_section(
    raw: &[u8],
    mime_type: &str,
    transfer_encoding: &str,
) -> Vec<u8> {
    let enc = transfer_encoding.trim().to_ascii_lowercase();
    if enc.is_empty() || matches!(enc.as_str(), "7bit" | "8bit" | "binary") {
        return raw.to_vec();
    }
    let mut mime_bytes = Vec::with_capacity(raw.len() + 128);
    let safe_ct = mime_type.replace(['\r', '\n'], "");
    let safe_te = transfer_encoding.replace(['\r', '\n'], "");
    mime_bytes.extend_from_slice(
        format!("Content-Type: {safe_ct}\r\nContent-Transfer-Encoding: {safe_te}\r\n\r\n")
            .as_bytes(),
    );
    mime_bytes.extend_from_slice(raw);
    MessageParser::default()
        .parse(&mime_bytes)
        .and_then(|parsed| parsed.parts.first().map(|p| p.contents().to_vec()))
        .filter(|bytes| !bytes.is_empty() || raw.is_empty())
        .unwrap_or_else(|| raw.to_vec())
}
