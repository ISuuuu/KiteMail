use std::collections::{HashMap, HashSet};

use futures::StreamExt;
use mail_parser::{MessageParser, MimeHeaders};

use super::bodystructure::{
    decode_binary_section, decode_text_section, plan_bodystructure_fetch, section_path_for,
    BodyStructureFetchPlan,
};
use super::connect::{connect_imap, imap_timeout, imap_timeout_with, verify_uid_validity};
use super::{
    html_to_readable_text, ImapSession, ATTACHMENT_FETCH_TIMEOUT, BODY_FETCH_TIMEOUT, IO_TIMEOUT,
};
use crate::cache::CachedAttachmentInput;
use crate::config::AccountConfig;
use crate::receipt::ReceiptRequest;
use crate::{FetchedMessageBody, AUTO_CACHE_ATTACHMENT_MAX_BYTES};

/// 只拉分段正文时额外请求的信头字段：一键退订、发件人校验结论、已读回执请求
/// （含 Message-ID）与仿冒判定所需的 From / Reply-To。
pub(super) const PARTIAL_FETCH_HEADER_FIELDS: &str = "BODY.PEEK[HEADER.FIELDS (FROM MESSAGE-ID LIST-UNSUBSCRIBE LIST-UNSUBSCRIBE-POST AUTHENTICATION-RESULTS DISPOSITION-NOTIFICATION-TO RETURN-PATH ORIGINAL-RECIPIENT REPLY-TO)]";

#[derive(Default)]
pub(super) struct ParsedHeaderMetadata {
    pub(super) unsubscribe_url: Option<String>,
    pub(super) unsubscribe_one_click: bool,
    pub(super) auth_results: Option<String>,
    pub(super) receipt: Option<ReceiptRequest>,
    pub(super) sender_check: Option<crate::verify::SenderCheck>,
    pub(super) fallback_from: Option<String>,
}

pub(super) fn parse_header_metadata(
    header_bytes: &[u8],
    trusted_receivers: &[String],
) -> ParsedHeaderMetadata {
    if header_bytes.is_empty() {
        return ParsedHeaderMetadata::default();
    }
    let mut msg_bytes = Vec::with_capacity(header_bytes.len() + 4);
    msg_bytes.extend_from_slice(header_bytes);
    if !header_bytes.ends_with(b"\r\n\r\n") {
        msg_bytes.extend_from_slice(b"\r\n\r\n");
    }
    let Some(parsed) = MessageParser::default().parse(&msg_bytes) else {
        return ParsedHeaderMetadata::default();
    };
    let unsubscribe_url =
        raw_header_value(parsed.header_raw("List-Unsubscribe").unwrap_or_default())
            .and_then(crate::cache::extract_unsubscribe_url);
    let unsubscribe_one_click = raw_header_value(
        parsed
            .header_raw("List-Unsubscribe-Post")
            .unwrap_or_default(),
    )
    .map(crate::cache::is_one_click_post)
    .unwrap_or(false);
    let auth_results = raw_header_value(
        parsed
            .header_raw("Authentication-Results")
            .unwrap_or_default(),
    )
    .map(str::to_string)
    .filter(|v| !v.is_empty());
    let receipt = crate::receipt::detect(&parsed);
    // 发件人仿冒判定：与回执共用同一套原始信头提取，抓取时算好随正文落库。
    let sender_check = Some(crate::verify::check_headers(
        &crate::verify::headers_from_message(&parsed),
        trusted_receivers,
    ));
    let fallback_from = parsed
        .from()
        .and_then(|addrs| addrs.first())
        .and_then(|addr| addr.address())
        .map(str::to_string)
        .filter(|s| !s.trim().is_empty());
    ParsedHeaderMetadata {
        unsubscribe_url,
        unsubscribe_one_click,
        auth_results,
        receipt,
        sender_check,
        fallback_from,
    }
}

/// Parse complete RFC 822 message bytes into [`FetchedMessageBody`], caching all
/// attachments within the payload.
pub(crate) fn parse_rfc822_message(
    bytes: &[u8],
    trusted_receivers: &[String],
) -> Result<FetchedMessageBody, String> {
    let parsed = MessageParser::default()
        .parse(bytes)
        .ok_or_else(|| "解析邮件 MIME 内容失败".to_string())?;

    let body_html = parsed
        .body_html(0)
        .map(|h| crate::mime::resolve_cid_inline_images(&parsed, h.into_owned()));
    let body_text = if let Some(text) = parsed.body_text(0) {
        text.into_owned()
    } else if let Some(ref html) = body_html {
        html_to_readable_text(html)
    } else {
        "(此邮件无可读正文)".to_string()
    };

    let mut attachments = Vec::new();
    for att in parsed.attachments() {
        let filename = att
            .attachment_name()
            .unwrap_or("attachment.bin")
            .to_string();
        let mime_type = att
            .content_type()
            .map(|ct| match ct.subtype() {
                Some(sub) => format!("{}/{}", ct.ctype(), sub),
                None => ct.ctype().to_string(),
            })
            .unwrap_or_else(|| "application/octet-stream".to_string());
        attachments.push(CachedAttachmentInput::downloaded(
            filename,
            mime_type,
            att.contents().to_vec(),
        ));
    }

    let unsubscribe_url =
        raw_header_value(parsed.header_raw("List-Unsubscribe").unwrap_or_default())
            .and_then(crate::cache::extract_unsubscribe_url);
    let unsubscribe_one_click = raw_header_value(
        parsed
            .header_raw("List-Unsubscribe-Post")
            .unwrap_or_default(),
    )
    .map(crate::cache::is_one_click_post)
    .unwrap_or(false);
    let auth_results = raw_header_value(
        parsed
            .header_raw("Authentication-Results")
            .unwrap_or_default(),
    )
    .map(str::to_string)
    .filter(|v| !v.is_empty());
    let receipt = crate::receipt::detect(&parsed);
    let sender_check = Some(crate::verify::check_headers(
        &crate::verify::headers_from_message(&parsed),
        trusted_receivers,
    ));

    Ok(FetchedMessageBody {
        body_text,
        body_html,
        attachments,
        unsubscribe_url,
        unsubscribe_one_click,
        auth_results,
        receipt,
        sender_check,
        pgp_status: None,
    })
}

/// Fetch message body and auto-cached attachments for `uid` in `folder_path` using
/// `BODY.PEEK` so server `\Seen` flags are only updated explicitly by `SetSeen`.
///
/// `pgp_decrypt` 来自全局 OpenPGP 偏好：命中 PGP/MIME 或内联 armor 且开关开启时，
/// 调用本机 GnuPG 解密/验签并把结果写入 `FetchedMessageBody::pgp_status`。
pub async fn fetch_message_body(
    account: &AccountConfig,
    password: &str,
    folder_path: &str,
    uid: u32,
    pgp_decrypt: bool,
    expected_uid_validity: Option<u32>,
) -> Result<FetchedMessageBody, String> {
    fetch_message_body_with_passphrase(
        account,
        password,
        folder_path,
        uid,
        pgp_decrypt,
        expected_uid_validity,
        None,
    )
    .await
}

/// 带瞬时 OpenPGP 私钥口令的正文与自动附件抓取（使用 `BODY.PEEK`）。
pub async fn fetch_message_body_with_passphrase(
    account: &AccountConfig,
    password: &str,
    folder_path: &str,
    uid: u32,
    pgp_decrypt: bool,
    expected_uid_validity: Option<u32>,
    pgp_passphrase: Option<&str>,
) -> Result<FetchedMessageBody, String> {
    let trusted_receivers =
        crate::verify::trusted_receiver_domains(&crate::verify::account_receiver_domains(account));
    let mut session = connect_imap(account, password).await?;
    let mailbox = imap_timeout_with(
        BODY_FETCH_TIMEOUT,
        &format!("打开文件夹 {folder_path}"),
        session.select(folder_path),
    )
    .await?;
    verify_uid_validity(&mailbox, expected_uid_validity)?;

    // 先查 RFC822.SIZE + BODYSTRUCTURE：<= 2 MB 时整封拉取更省往返；
    // > 2 MB 时仅拉正文、内联图与 <= 2 MB 小附件，大附件只存元数据，点击时再按需下载。
    let probe = tokio::time::timeout(IO_TIMEOUT, async {
        let mut fetches = session
            .uid_fetch(uid.to_string(), "(RFC822.SIZE BODYSTRUCTURE)")
            .await
            .map_err(|e| format!("探测邮件结构失败 (UID {uid}): {e}"))?;
        let mut size_opt: Option<u32> = None;
        let mut plan_opt: Option<BodyStructureFetchPlan> = None;
        while let Some(fetch_res) = fetches.next().await {
            if let Ok(fetch) = fetch_res {
                if size_opt.is_none() {
                    size_opt = fetch.size;
                }
                if plan_opt.is_none() {
                    if let Some(bs) = fetch.bodystructure() {
                        plan_opt = Some(plan_bodystructure_fetch(bs));
                    }
                }
            }
        }
        Ok::<(Option<u32>, Option<BodyStructureFetchPlan>), String>((size_opt, plan_opt))
    })
    .await;

    let (size_opt, plan_opt) = match probe {
        Ok(Ok(pair)) => pair,
        _ => (None, None),
    };

    let fetch_full = size_opt.is_some_and(|s| (s as usize) <= AUTO_CACHE_ATTACHMENT_MAX_BYTES)
        || plan_opt
            .as_ref()
            .is_none_or(|p| p.body_parts.is_empty() || !p.has_deferred_attachments())
        || (plan_opt.as_ref().is_some_and(|p| p.is_pgp_mime)
            && size_opt.is_none_or(|s| (s as usize) <= crate::pgp::MAX_PGP_PAYLOAD_BYTES));

    if !fetch_full {
        if let Some(plan) = plan_opt {
            let mut body_and_att_items: Vec<String> = Vec::new();
            let mut seen_sections: HashSet<String> = HashSet::new();
            for s in plan
                .body_parts
                .iter()
                .map(|p| p.section.as_str())
                .chain(plan.inline_cids.iter().map(|c| c.section.as_str()))
                .chain(
                    plan.attachments
                        .iter()
                        .filter(|a| a.download_now)
                        .map(|a| a.section.as_str()),
                )
            {
                if seen_sections.insert(s.to_string()) {
                    body_and_att_items.push(format!("BODY.PEEK[{s}]"));
                }
            }
            let mut items_with_headers = vec![PARTIAL_FETCH_HEADER_FIELDS.to_string()];
            items_with_headers.extend(body_and_att_items.iter().cloned());

            let fetch_has_any_body = |fetches: &[async_imap::types::Fetch]| -> bool {
                plan.body_parts.iter().any(|bp| {
                    fetches.iter().any(|f| {
                        section_path_for(&bp.section)
                            .and_then(|path| f.section(&path))
                            .or_else(|| (bp.section == "1").then(|| f.text()).flatten())
                            .is_some()
                    })
                })
            };

            let mut fetches = uid_fetch_sections(&mut session, uid, &items_with_headers)
                .await
                .ok()
                .unwrap_or_default();
            if !fetch_has_any_body(&fetches) {
                // 部分 IMAP 服务器不支持在复合 FETCH 中混合 HEADER.FIELDS 与分段路径，
                // 先降级为纯正文/内联图/小附件分段请求，避免直接整封下载数十 MB 邮件。
                if let Ok(plain_fetches) =
                    uid_fetch_sections(&mut session, uid, &body_and_att_items).await
                {
                    fetches = plain_fetches;
                }
            }

            if !fetches.is_empty() {
                let find_section = |section: &str| -> Option<&[u8]> {
                    let path = section_path_for(section);
                    fetches.iter().find_map(|f| {
                        path.as_ref()
                            .and_then(|p| f.section(p))
                            .or_else(|| (section == "1").then(|| f.text()).flatten())
                    })
                };
                let header_bytes = fetches.iter().find_map(|f| f.header()).unwrap_or(&[]);

                let mut plain_text: Option<String> = None;
                let mut html_body: Option<String> = None;
                for part in &plan.body_parts {
                    let Some(raw) = find_section(&part.section) else {
                        continue;
                    };
                    let is_html = part.mime_type == "text/html";
                    let decoded = decode_text_section(
                        raw,
                        &part.mime_type,
                        part.charset.as_deref(),
                        &part.transfer_encoding,
                        is_html,
                    );
                    if let Some(content) = decoded {
                        if is_html && html_body.is_none() {
                            html_body = Some(content);
                        } else if !is_html && plain_text.is_none() {
                            plain_text = Some(content);
                        }
                    }
                }

                if plain_text.is_some() || html_body.is_some() {
                    let mut cid_map: HashMap<String, String> = HashMap::new();
                    for inline in &plan.inline_cids {
                        let Some(raw) = find_section(&inline.section) else {
                            continue;
                        };
                        let bytes = decode_binary_section(
                            raw,
                            &inline.mime_type,
                            &inline.transfer_encoding,
                        );
                        if bytes.is_empty() {
                            continue;
                        }
                        use base64::Engine as _;
                        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                        cid_map.insert(
                            inline.cid.clone(),
                            format!("data:{};base64,{b64}", inline.mime_type),
                        );
                    }
                    let body_html = html_body.map(|h| crate::mime::replace_cid_urls(h, &cid_map));
                    let body_text = if let Some(text) = plain_text {
                        text
                    } else if let Some(ref html) = body_html {
                        html_to_readable_text(html)
                    } else {
                        "(此邮件无可读正文)".to_string()
                    };

                    let mut attachments = Vec::with_capacity(plan.attachments.len());
                    for att in &plan.attachments {
                        if att.download_now {
                            if let Some(raw) = find_section(&att.section) {
                                let bytes = decode_binary_section(
                                    raw,
                                    &att.mime_type,
                                    &att.transfer_encoding,
                                );
                                attachments.push(CachedAttachmentInput::downloaded(
                                    att.filename.clone(),
                                    att.mime_type.clone(),
                                    bytes,
                                ));
                                continue;
                            }
                        }
                        attachments.push(CachedAttachmentInput {
                            filename: att.filename.clone(),
                            mime_type: att.mime_type.clone(),
                            size_bytes: att.estimated_size,
                            content: None,
                            remote_part: att.section.clone(),
                            transfer_encoding: att.transfer_encoding.clone(),
                        });
                    }

                    let ParsedHeaderMetadata {
                        unsubscribe_url,
                        unsubscribe_one_click,
                        auth_results,
                        receipt,
                        sender_check,
                        fallback_from,
                    } = parse_header_metadata(header_bytes, &trusted_receivers);
                    let _ = tokio::time::timeout(IO_TIMEOUT, session.logout()).await;
                    let mut fetched = FetchedMessageBody {
                        body_text,
                        body_html,
                        attachments,
                        unsubscribe_url,
                        unsubscribe_one_click,
                        auth_results,
                        receipt,
                        sender_check,
                        pgp_status: None,
                    };
                    // 按段拉取拿不到完整原文，传入信头提取的发件人地址供内联 PGP 校验身份。
                    crate::pgp::apply_inbound_with_sender_and_passphrase_async(
                        &mut fetched,
                        None,
                        fallback_from.as_deref(),
                        pgp_decrypt,
                        pgp_passphrase,
                    )
                    .await;
                    return Ok(fetched);
                }
            }
        }
    }

    // 回退路径（<= 2 MB 小邮件、无 BODYSTRUCTURE 或按段拉取未解析出正文）：整封 PEEK 拉取。
    let raw_body = tokio::time::timeout(BODY_FETCH_TIMEOUT, async {
        let mut fetches = session
            .uid_fetch(uid.to_string(), "BODY.PEEK[]")
            .await
            .map_err(|e| format!("拉取邮件正文失败 (UID {uid}): {e}"))?;
        let mut raw_body: Option<Vec<u8>> = None;
        while let Some(fetch_res) = fetches.next().await {
            if let Ok(fetch) = fetch_res {
                if let Some(body) = fetch.body() {
                    raw_body = Some(body.to_vec());
                    break;
                }
            }
        }
        Ok::<Option<Vec<u8>>, String>(raw_body)
    })
    .await
    .map_err(|_| format!("拉取邮件正文超时 (UID {uid})"))??;
    let _ = tokio::time::timeout(IO_TIMEOUT, session.logout()).await;

    let bytes = raw_body.ok_or_else(|| format!("服务器未返回 UID {uid} 的邮件内容"))?;
    let mut fetched = parse_rfc822_message(&bytes, &trusted_receivers)?;
    // 有完整原文：PGP/MIME（multipart/encrypted）与内联 armor 都能检测。
    crate::pgp::apply_inbound_with_sender_and_passphrase_async(
        &mut fetched,
        Some(&bytes),
        None,
        pgp_decrypt,
        pgp_passphrase,
    )
    .await;
    Ok(fetched)
}

/// On-demand download of a single MIME attachment section via `BODY.PEEK[{section}]`,
/// falling back to `BODY.PEEK[]` filename matching when the section fetch fails.
#[allow(clippy::too_many_arguments)]
pub async fn fetch_attachment_section(
    account: &AccountConfig,
    password: &str,
    folder_path: &str,
    uid: u32,
    section: &str,
    transfer_encoding: &str,
    fallback_filename: &str,
    expected_uid_validity: Option<u32>,
) -> Result<Vec<u8>, String> {
    let mut session = connect_imap(account, password).await?;
    let mailbox = imap_timeout(
        &format!("打开文件夹 {folder_path}"),
        session.select(folder_path),
    )
    .await?;
    verify_uid_validity(&mailbox, expected_uid_validity)?;

    if !section.trim().is_empty() {
        if let Some(target_path) = section_path_for(section) {
            let query = format!("BODY.PEEK[{section}]");
            let fetched = tokio::time::timeout(ATTACHMENT_FETCH_TIMEOUT, async {
                let mut fetches = session
                    .uid_fetch(uid.to_string(), &query)
                    .await
                    .map_err(|e| format!("按段下载附件失败 (UID {uid}, section {section}): {e}"))?;
                let mut bytes_opt: Option<Vec<u8>> = None;
                while let Some(fetch_res) = fetches.next().await {
                    if let Ok(fetch) = fetch_res {
                        if let Some(raw) = fetch.section(&target_path) {
                            bytes_opt = Some(raw.to_vec());
                            break;
                        }
                    }
                }
                Ok::<Option<Vec<u8>>, String>(bytes_opt)
            })
            .await;

            if let Ok(Ok(Some(raw))) = fetched {
                let decoded =
                    decode_binary_section(&raw, "application/octet-stream", transfer_encoding);
                let _ = tokio::time::timeout(IO_TIMEOUT, session.logout()).await;
                return Ok(decoded);
            }
        }
    }

    let raw_full = tokio::time::timeout(ATTACHMENT_FETCH_TIMEOUT, async {
        let mut fetches = session
            .uid_fetch(uid.to_string(), "BODY.PEEK[]")
            .await
            .map_err(|e| format!("整封下载附件失败 (UID {uid}): {e}"))?;
        let mut raw_body: Option<Vec<u8>> = None;
        while let Some(fetch_res) = fetches.next().await {
            if let Ok(fetch) = fetch_res {
                if let Some(body) = fetch.body() {
                    raw_body = Some(body.to_vec());
                    break;
                }
            }
        }
        Ok::<Option<Vec<u8>>, String>(raw_body)
    })
    .await
    .map_err(|_| format!("下载附件超时 (UID {uid})"))??;
    let _ = tokio::time::timeout(IO_TIMEOUT, session.logout()).await;

    let bytes = raw_full.ok_or_else(|| format!("服务器未返回 UID {uid} 的邮件内容"))?;
    let parsed = MessageParser::default()
        .parse(&bytes)
        .ok_or_else(|| "解析附件所属 MIME 邮件失败".to_string())?;
    select_fallback_attachment(&parsed, fallback_filename)
        .ok_or_else(|| format!("未在邮件 UID {uid} 中找到附件 {fallback_filename}"))
}

async fn uid_fetch_sections(
    session: &mut ImapSession,
    uid: u32,
    items: &[String],
) -> Result<Vec<async_imap::types::Fetch>, String> {
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let query = format!("({})", items.join(" "));
    tokio::time::timeout(BODY_FETCH_TIMEOUT, async {
        let mut fetches = session
            .uid_fetch(uid.to_string(), &query)
            .await
            .map_err(|e| format!("按段拉取邮件正文失败 (UID {uid}): {e}"))?;
        let mut collected = Vec::new();
        while let Some(item) = fetches.next().await {
            if let Ok(fetch) = item {
                collected.push(fetch);
            }
        }
        Ok::<Vec<async_imap::types::Fetch>, String>(collected)
    })
    .await
    .map_err(|_| format!("按段拉取邮件正文超时 (UID {uid})"))?
}

pub(super) fn select_fallback_attachment(
    parsed: &mail_parser::Message<'_>,
    fallback_filename: &str,
) -> Option<Vec<u8>> {
    let all_atts: Vec<_> = parsed.attachments().collect();
    if let Some(found) = all_atts
        .iter()
        .find(|att| att.attachment_name() == Some(fallback_filename))
    {
        return Some(found.contents().to_vec());
    }
    let target_trim = fallback_filename.trim();
    if let Some(found) = all_atts.iter().find(|att| {
        att.attachment_name()
            .is_some_and(|name| name.trim().eq_ignore_ascii_case(target_trim))
    }) {
        return Some(found.contents().to_vec());
    }
    let target_sanitized = crate::cache::sanitize_filename(fallback_filename);
    if let Some(found) = all_atts.iter().find(|att| {
        att.attachment_name().is_some_and(|name| {
            crate::cache::sanitize_filename(name).eq_ignore_ascii_case(&target_sanitized)
        })
    }) {
        return Some(found.contents().to_vec());
    }
    if all_atts.len() == 1 {
        return Some(all_atts[0].contents().to_vec());
    }
    None
}

/// 从原始头字段文本（含 `字段名:` 前缀）中剥出值部分。
fn raw_header_value(raw: &str) -> Option<&str> {
    let idx = raw.find(':')?;
    Some(raw[idx + 1..].trim())
}

/// Fetch the complete raw RFC 822 bytes for `uid` in `folder_path` via
/// `UID FETCH (BODY.PEEK[])` — PEEK 不改变服务器端 `\Seen` 标记（.eml 导出后端）。
pub async fn fetch_raw_message(
    account: &AccountConfig,
    password: &str,
    folder_path: &str,
    uid: u32,
    expected_uid_validity: Option<u32>,
) -> Result<Vec<u8>, String> {
    let mut session = connect_imap(account, password).await?;
    let mailbox = imap_timeout(
        &format!("打开文件夹 {folder_path}"),
        session.select(folder_path),
    )
    .await?;
    verify_uid_validity(&mailbox, expected_uid_validity)?;

    let raw_body = imap_timeout_with(
        BODY_FETCH_TIMEOUT,
        &format!("拉取邮件原文 (UID {uid})"),
        async {
            let mut fetches = session
                .uid_fetch(uid.to_string(), "(BODY.PEEK[])")
                .await
                .map_err(|e| format!("{e}"))?;

            let mut raw_body: Option<Vec<u8>> = None;
            while let Some(fetch_res) = fetches.next().await {
                if let Ok(fetch) = fetch_res {
                    if let Some(body) = fetch.body() {
                        raw_body = Some(body.to_vec());
                        break;
                    }
                }
            }
            Ok::<Option<Vec<u8>>, String>(raw_body)
        },
    )
    .await?;
    let _ = imap_timeout("IMAP 登出", session.logout()).await;

    raw_body.ok_or_else(|| format!("服务器未返回 UID {uid} 的原始邮件内容"))
}
