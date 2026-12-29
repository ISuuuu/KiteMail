use super::identity::{
    default_alias_identity_for_account, matching_recipient_alias_for_account,
    resolve_new_compose_account_id,
};
use super::*;

#[test]
fn split_and_reattach_keep_signature_and_quote_intact() {
    let sep = "\n--- 原始邮件 ---\n";
    let body = "你好，请查看。 \n\n--\nAlice\n--- 原始邮件 ---\nOn Mon, Bob wrote:\n> Hi";
    let (main, tail) = split_compose_body_for_translation(body, Some(sep));
    assert_eq!(main, "你好，请查看。 ");
    assert!(tail.contains("--\nAlice"));
    assert!(tail.contains("--- 原始邮件 ---\nOn Mon, Bob wrote:\n> Hi"));
    let rebuilt = reattach_compose_tail("Hello, please check.", &tail);
    assert!(rebuilt.starts_with("Hello, please check.\n\n--\nAlice"));
    assert!(rebuilt.contains("--- 原始邮件 ---\nOn Mon, Bob wrote:\n> Hi"));
}

#[test]
fn default_alias_and_recipient_alias_resolution() {
    use kitemail_mail_core::config::SendAsAlias;

    let acc = AccountConfig {
        id: 1,
        email: "main@example.com".to_string(),
        aliases: vec![
            SendAsAlias {
                name: "Sales".to_string(),
                email: "sales@example.com".to_string(),
                reply_to: "reply-sales@example.com".to_string(),
                is_default: false,
            },
            SendAsAlias {
                name: "Support".to_string(),
                email: "support@example.com".to_string(),
                reply_to: "reply-support@example.com".to_string(),
                is_default: true,
            },
        ],
        ..Default::default()
    };

    assert_eq!(
        default_alias_identity_for_account(&acc),
        Some((
            "Support <support@example.com>".to_string(),
            "reply-support@example.com".to_string()
        ))
    );
    assert_eq!(
        matching_recipient_alias_for_account(&acc, "Other <other@example.com>, sales@example.com"),
        Some((
            "Sales <sales@example.com>".to_string(),
            "reply-sales@example.com".to_string()
        ))
    );
    assert_eq!(
        matching_recipient_alias_for_account(&acc, "someone@example.com"),
        None
    );
}

#[test]
fn resolve_new_compose_account_uses_viewed_account_when_default_from_empty() {
    let acc1 = AccountConfig {
        id: 1,
        email: "a@example.com".to_string(),
        enabled: true,
        ..Default::default()
    };
    let acc2 = AccountConfig {
        id: 2,
        email: "b@example.com".to_string(),
        enabled: true,
        ..Default::default()
    };
    let accounts = vec![acc1, acc2];

    let mut folders_by_account = BTreeMap::new();
    folders_by_account.insert(
        2,
        vec![FolderSummary {
            id: 20,
            account_id: 2,
            name: "INBOX".to_string(),
            path: "INBOX".to_string(),
            unread_count: 0,
            total_count: 1,
            has_more_remote: false,
        }],
    );

    // 1. 当前选中账号文件夹 -> 自动使用该账号
    assert_eq!(
        resolve_new_compose_account_id(
            &accounts,
            "",
            CurrentView::AccountFolder,
            20,
            &folders_by_account,
            None,
            &[],
            &HashSet::new(),
        ),
        2
    );

    // 2. 统一收件箱下选中了属于账号 2 的邮件 -> 自动使用账号 2
    let mut detail = MessageDetail {
        id: 99,
        account_id: 2,
        folder_id: 20,
        folder_path: "INBOX".to_string(),
        uid: 1,
        rfc_message_id: String::new(),
        sender: "s@example.com".to_string(),
        recipients: "b@example.com".to_string(),
        cc: String::new(),
        subject: "Hi".to_string(),
        date_ts: 0,
        date_display: String::new(),
        body_text: String::new(),
        body_html: None,
        flagged: false,
        attachments: Vec::new(),
        thread_messages: Vec::new(),
        unsubscribe_url: None,
        unsubscribe_one_click: false,
        auth_results: None,
        receipt: None,
        receipt_answer: None,
        sender_check: None,
        pgp_status: Default::default(),
        invite: None,
    };
    assert_eq!(
        resolve_new_compose_account_id(
            &accounts,
            "",
            CurrentView::UnifiedInbox,
            0,
            &folders_by_account,
            Some(&detail),
            &[],
            &HashSet::new(),
        ),
        2
    );

    // 3. 显式配置了 compose_default_from -> 优先使用配置值
    detail.account_id = 2;
    assert_eq!(
        resolve_new_compose_account_id(
            &accounts,
            "a@example.com",
            CurrentView::UnifiedInbox,
            0,
            &folders_by_account,
            Some(&detail),
            &[],
            &HashSet::new(),
        ),
        1
    );

    // 4. 无选中且无默认配置 -> 回落首个启用账号
    assert_eq!(
        resolve_new_compose_account_id(
            &accounts,
            "",
            CurrentView::UnifiedInbox,
            0,
            &folders_by_account,
            None,
            &[],
            &HashSet::new(),
        ),
        1
    );
}

#[test]
fn ready_cloud_account_predicate_supports_all_four_providers() {
    use kitemail_mail_core::cloud_storage::is_cloud_account_configured;

    let nextcloud = config::CloudStorageAccount {
        id: 1,
        provider: "Nextcloud".to_string(),
        name: "NC".to_string(),
        server_url: "https://cloud.example.com".to_string(),
        username: "alice".to_string(),
        bucket_or_path: "/Mail".to_string(),
        enabled: true,
    };
    let webdav = config::CloudStorageAccount {
        id: 2,
        provider: "WebDAV".to_string(),
        name: "DAV".to_string(),
        server_url: "https://dav.example.com".to_string(),
        username: "alice".to_string(),
        bucket_or_path: "/Mail|https://dl.example.com".to_string(),
        enabled: true,
    };
    let s3 = config::CloudStorageAccount {
        id: 3,
        provider: "S3".to_string(),
        name: "S3".to_string(),
        server_url: "https://s3.example.com".to_string(),
        username: "AKIAEXAMPLE".to_string(),
        bucket_or_path: "my-bucket@us-east-1/mail".to_string(),
        enabled: true,
    };
    let dropbox = config::CloudStorageAccount {
        id: 4,
        provider: "Dropbox".to_string(),
        name: "Dropbox".to_string(),
        server_url: String::new(),
        username: "dbx_app_key".to_string(),
        bucket_or_path: "/Mail".to_string(),
        enabled: true,
    };

    assert!(is_cloud_account_configured(&nextcloud));
    assert!(is_cloud_account_configured(&webdav));
    assert!(is_cloud_account_configured(&s3));
    assert!(is_cloud_account_configured(&dropbox));

    let mut s3_missing_bucket = s3.clone();
    s3_missing_bucket.bucket_or_path.clear();
    assert!(!is_cloud_account_configured(&s3_missing_bucket));

    let mut dropbox_missing_app_key = dropbox.clone();
    dropbox_missing_app_key.username.clear();
    assert!(!is_cloud_account_configured(&dropbox_missing_app_key));

    let mut webdav_bad_url = webdav.clone();
    webdav_bad_url.server_url = "http://dav.example.com".to_string();
    assert!(!is_cloud_account_configured(&webdav_bad_url));

    let mut disabled_nextcloud = nextcloud.clone();
    disabled_nextcloud.enabled = false;
    let accounts = [disabled_nextcloud, webdav, s3, dropbox];
    let selected = accounts
        .iter()
        .find(|a| a.enabled && is_cloud_account_configured(a));
    assert_eq!(selected.map(|a| a.id), Some(2));
}

#[test]
fn snapshot_hash_prevents_false_dirty_on_unedited_signature_or_reply_and_detects_edits() {
    use super::drafts::{compose_dirty_against_snapshot, compute_compose_snapshot_hash};

    let attachments: Vec<String> = Vec::new();
    let inline_images: Vec<ComposeInlineImage> = Vec::new();
    let base = compute_compose_snapshot_hash(
        1,
        "",
        "",
        "alice@example.com",
        "",
        "",
        "Re: 周报",
        "<div><br></div><div data-km-sig=\"1\">Bob</div>",
        &attachments,
        &inline_images,
    );

    // 刚打开带签名/引用的回复未编辑时：虽然表单非空，但快照哈希一致，不判定为未保存修改。
    assert!(!compose_dirty_against_snapshot(true, Some(base), base));

    // 编辑任意字段（主题/正文/附件/内联图片等）后哈希变化，判定为脏。
    let edited_body = compute_compose_snapshot_hash(
        1,
        "",
        "",
        "alice@example.com",
        "",
        "",
        "Re: 周报",
        "<div>收到，马上处理。</div><div data-km-sig=\"1\">Bob</div>",
        &attachments,
        &inline_images,
    );
    assert!(compose_dirty_against_snapshot(
        true,
        Some(base),
        edited_body
    ));

    let edited_att = compute_compose_snapshot_hash(
        1,
        "",
        "",
        "alice@example.com",
        "",
        "",
        "Re: 周报",
        "<div><br></div><div data-km-sig=\"1\">Bob</div>",
        &["/tmp/a.pdf".to_string()],
        &inline_images,
    );
    assert!(compose_dirty_against_snapshot(true, Some(base), edited_att));

    let edited_inline = compute_compose_snapshot_hash(
        1,
        "",
        "",
        "alice@example.com",
        "",
        "",
        "Re: 周报",
        "<div><br></div><div data-km-sig=\"1\">Bob</div>",
        &attachments,
        &[ComposeInlineImage {
            id: 1,
            filename: "截图-1.png".to_string(),
            mime: "image/png".to_string(),
            bytes: vec![1, 2, 3, 4],
        }],
    );
    assert!(compose_dirty_against_snapshot(
        true,
        Some(base),
        edited_inline
    ));

    // 删空所有内容后不弹出放弃确认。
    assert!(!compose_dirty_against_snapshot(
        false,
        Some(base),
        edited_body
    ));

    // 无基线快照且有内容时按脏处理（例如失败恢复场景）。
    assert!(compose_dirty_against_snapshot(true, None, base));
}

#[test]
fn esc_layers_close_in_expected_priority_order() {
    use super::drafts::{next_compose_esc_action, ComposeEscAction};

    assert_eq!(
        next_compose_esc_action(true, true, true, true, true, true, true, true, true, true),
        ComposeEscAction::ConfirmDiscardHide
    );
    assert_eq!(
        next_compose_esc_action(false, true, true, true, true, true, true, true, true, true),
        ComposeEscAction::CloseInlineImagePreview
    );
    assert_eq!(
        next_compose_esc_action(false, false, true, true, true, true, true, true, true, true),
        ComposeEscAction::CloseContactPicker
    );
    assert_eq!(
        next_compose_esc_action(false, false, false, true, true, true, true, true, true, true),
        ComposeEscAction::CloseLinkBar
    );
    assert_eq!(
        next_compose_esc_action(false, false, false, false, true, true, true, true, true, true),
        ComposeEscAction::CloseSchedule
    );
    assert_eq!(
        next_compose_esc_action(false, false, false, false, false, true, true, true, true, true),
        ComposeEscAction::CloseTemplateSave
    );
    assert_eq!(
        next_compose_esc_action(false, false, false, false, false, false, true, true, true, true),
        ComposeEscAction::DismissAttachmentReminder
    );
    assert_eq!(
        next_compose_esc_action(false, false, false, false, false, false, false, true, true, true),
        ComposeEscAction::DismissCloudPrompt
    );
    assert_eq!(
        next_compose_esc_action(false, false, false, false, false, false, false, false, true, true),
        ComposeEscAction::DismissTranslation
    );
    assert_eq!(
        next_compose_esc_action(
            false, false, false, false, false, false, false, false, false, true
        ),
        ComposeEscAction::ConfirmDiscardShow
    );
    assert_eq!(
        next_compose_esc_action(
            false, false, false, false, false, false, false, false, false, false
        ),
        ComposeEscAction::Discard
    );
}

#[test]
fn toggle_recipient_pill_for_contact_adds_dedups_and_ignores_empty() {
    let mut pills = Vec::new();
    let alice = KnownContact {
        name: "Alice".to_string(),
        email: "alice@example.com".to_string(),
        ..KnownContact::default()
    };
    let alice_upper = KnownContact {
        name: "Alice Upper".to_string(),
        email: "  ALICE@EXAMPLE.COM  ".to_string(),
        ..KnownContact::default()
    };
    let empty_email = KnownContact {
        name: "No Mail".to_string(),
        email: "   ".to_string(),
        ..KnownContact::default()
    };

    // 空邮箱直接忽略且不修改胶囊列表。
    assert!(!toggle_recipient_pill_for_contact(&mut pills, &empty_email));
    assert!(pills.is_empty());

    // 添加带显示名联系人。
    assert!(toggle_recipient_pill_for_contact(&mut pills, &alice));
    assert_eq!(pills.len(), 1);
    assert_eq!(pills[0].label, "Alice");
    assert_eq!(pills[0].address, "alice@example.com");
    assert!(pills[0].valid);

    // 大小写不敏感匹配并切换移除（不重复添加）。
    assert!(toggle_recipient_pill_for_contact(&mut pills, &alice_upper));
    assert!(pills.is_empty());

    // 无显示名联系人以邮箱作为标签追加。
    let bare = KnownContact {
        name: String::new(),
        email: "bob@example.com".to_string(),
        ..KnownContact::default()
    };
    assert!(toggle_recipient_pill_for_contact(&mut pills, &bare));
    assert_eq!(pills.len(), 1);
    assert_eq!(pills[0].label, "bob@example.com");
    assert_eq!(pills[0].address, "bob@example.com");
    assert!(pills[0].valid);
}

#[test]
fn scheduled_send_preserves_schedule_across_attachment_and_empty_subject_confirmations() {
    use super::send::{evaluate_pre_send_confirmation, resolve_forced_send_options};

    let ts = 1_900_000_000i64;
    let custom_tpl = "=== {name} 于 {date} 写道 ===";

    // 自定义回复头之后的引用正文含关键词时，不应误报遗漏附件。
    let quoted_only_body =
        "好的，已知晓。\n\n=== Alice 于 2026-01-01 写道 ===\nPlease see attached file.";
    let first = evaluate_pre_send_confirmation(
        true,
        true,
        false,
        "",
        quoted_only_body,
        "attached,附件",
        custom_tpl,
        Some(ts),
    );
    // 主题为空时触发空主题二次确认并保留原定时时间。
    assert_eq!(
        first,
        Some(ComposeAttachmentReminder {
            kind: ComposeSendConfirmKind::EmptySubject,
            schedule_at: Some(ts),
        })
    );
    assert_eq!(
        resolve_forced_send_options(first.as_ref()),
        (false, false, Some(ts))
    );

    // 用户自己的新正文提及附件且主题也为空：先提醒遗漏附件，确认后再进入空主题确认，且全程保留 schedule_at。
    let body_with_kw = "请查收附件。\n\n=== Alice 于 2026-01-01 写道 ===\nhi";
    let missing_att = evaluate_pre_send_confirmation(
        true,
        true,
        false,
        "   ",
        body_with_kw,
        "attached,附件",
        custom_tpl,
        Some(ts),
    );
    assert_eq!(
        missing_att,
        Some(ComposeAttachmentReminder {
            kind: ComposeSendConfirmKind::MissingAttachment {
                keyword: "附件".to_string(),
            },
            schedule_at: Some(ts),
        })
    );
    let (check_att, check_subj, kept_ts) = resolve_forced_send_options(missing_att.as_ref());
    assert_eq!((check_att, check_subj, kept_ts), (false, true, Some(ts)));

    let empty_subj = evaluate_pre_send_confirmation(
        check_att,
        check_subj,
        false,
        "   ",
        body_with_kw,
        "attached,附件",
        custom_tpl,
        kept_ts,
    );
    assert_eq!(
        empty_subj,
        Some(ComposeAttachmentReminder {
            kind: ComposeSendConfirmKind::EmptySubject,
            schedule_at: Some(ts),
        })
    );
    assert_eq!(
        resolve_forced_send_options(empty_subj.as_ref()),
        (false, false, Some(ts))
    );
}

#[test]
fn cloud_prompt_cumulative_size_and_attachment_sync_helpers() {
    use super::cloud::{
        cumulative_attachments_bytes, intersect_cloud_prompt_with_attachments,
        remove_attachment_from_cloud_prompt,
    };
    use std::collections::HashMap;

    let mut sizes = HashMap::new();
    sizes.insert("a.bin".to_string(), 12 * 1024 * 1024);
    sizes.insert("b.bin".to_string(), 10 * 1024 * 1024);

    let attachments = vec![
        "a.bin".to_string(),
        "b.bin".to_string(),
        "a.bin".to_string(),
    ];
    assert_eq!(
        cumulative_attachments_bytes(&attachments, &sizes),
        22 * 1024 * 1024
    );

    let mut prompt = Some(vec!["a.bin".to_string(), "b.bin".to_string()]);
    remove_attachment_from_cloud_prompt(&mut prompt, "a.bin");
    assert_eq!(prompt.as_deref(), Some(&["b.bin".to_string()][..]));

    // 若确认前列表中还有未同步的已删附件，交集过滤仅保留当前仍挂载的附件。
    let confirmed = intersect_cloud_prompt_with_attachments(
        vec!["a.bin".to_string(), "b.bin".to_string()],
        &["b.bin".to_string()],
    );
    assert_eq!(confirmed, vec!["b.bin".to_string()]);

    remove_attachment_from_cloud_prompt(&mut prompt, "b.bin");
    assert_eq!(prompt, None);
}

#[test]
fn inline_image_insert_validation_and_exact_placeholder_removal() {
    let mut images = Vec::new();
    let mut next_id = 1u32;

    // 拦截 SVG、空字节、超 8MB
    assert!(push_compose_inline_image(
        &mut images,
        &mut next_id,
        "a.svg".to_string(),
        "a".to_string(),
        "image/svg+xml",
        b"<svg/>".to_vec(),
    )
    .is_err());
    assert!(push_compose_inline_image(
        &mut images,
        &mut next_id,
        "empty.png".to_string(),
        "empty".to_string(),
        "image/png",
        Vec::new(),
    )
    .is_err());
    assert!(push_compose_inline_image(
        &mut images,
        &mut next_id,
        "big.png".to_string(),
        "big".to_string(),
        "image/png",
        vec![0u8; MAX_COMPOSE_INLINE_IMAGE_BYTES + 1],
    )
    .is_err());
    assert!(images.is_empty());
    assert_eq!(next_id, 1);

    // 正常插入（alt 中的 Markdown 定界符会被清洗）
    let (id1, p1) = push_compose_inline_image(
        &mut images,
        &mut next_id,
        "截图-1.png".to_string(),
        "截图-1".to_string(),
        "image/png",
        vec![1, 2, 3],
    )
    .unwrap();
    assert_eq!(id1, 1);
    assert_eq!(p1, "![截图-1](kitemail-inline://1)");

    let (id2, p2) = push_compose_inline_image(
        &mut images,
        &mut next_id,
        "photo(1).webp".to_string(),
        "photo[1](x)".to_string(),
        "image/webp",
        vec![4, 5, 6],
    )
    .unwrap();
    assert_eq!(id2, 2);
    assert_eq!(p2, "![photo1x](kitemail-inline://2)");

    // 精确移除 id=1，不影响 id=10、id=2 与跨行/非法括号文本
    let body = format!(
        "前文 {p1} 中间 ![十号](kitemail-inline://10) {p2}\n![broken]\n文本](kitemail-inline://1)"
    );
    let stripped = strip_inline_image_placeholders(&body, 1);
    assert!(
        !stripped.contains("![截图-1](kitemail-inline://1)"),
        "{stripped}"
    );
    assert!(
        stripped.contains("![十号](kitemail-inline://10)"),
        "{stripped}"
    );
    assert!(stripped.contains(&p2), "{stripped}");
    assert!(
        stripped.contains("文本](kitemail-inline://1)"),
        "{stripped}"
    );
}

#[test]
fn inline_image_placeholder_resolves_through_markdown_to_cid() {
    let png_bytes = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3, 4];
    let images = vec![
        ComposeInlineImage {
            id: 1,
            filename: "截图-1.png".to_string(),
            mime: "image/png".to_string(),
            bytes: png_bytes.clone(),
        },
        ComposeInlineImage {
            id: 2,
            filename: "截图-2.png".to_string(),
            mime: "image/png".to_string(),
            bytes: png_bytes,
        },
    ];

    let md = "你好：\n\n![图一](kitemail-inline://1)\n\n![图二](kitemail-inline://2)\n\n`![示例](kitemail-inline://1)`";
    let raw_html = kitemail_mail_core::markup::markdown_to_html(md);
    assert!(raw_html.contains("kitemail-inline://1"), "{raw_html}");
    let resolved = resolve_inline_images_in_html(&raw_html, &images);
    assert!(resolved.contains("data:image/png;base64,"), "{resolved}");
    // 行内代码中的占位符示例保持原样
    assert!(
        resolved.contains("<code>") || resolved.contains("<code "),
        "{resolved}"
    );
    assert!(
        resolved.contains("![示例](kitemail-inline://1)</code>"),
        "{resolved}"
    );

    let (cid_html, inline_parts) = kitemail_mail_core::inline::extract_data_images(&resolved);
    // 相同字节只作为一张 cid 附件发送，正文两处 img 均引用 cid:
    assert_eq!(inline_parts.len(), 1, "{cid_html}");
    assert_eq!(inline_parts[0].mime, "image/png");
    assert_eq!(cid_html.matches("cid:").count(), 2, "{cid_html}");
}

#[test]
fn inline_image_snapshot_hash_tracks_id_filename_and_size() {
    use super::drafts::compute_compose_snapshot_hash;

    let img_a = ComposeInlineImage {
        id: 1,
        filename: "a.png".to_string(),
        mime: "image/png".to_string(),
        bytes: vec![1, 2, 3],
    };
    let h1 = compute_compose_snapshot_hash(
        1,
        "",
        "",
        "a@b.com",
        "",
        "",
        "s",
        "b",
        &[],
        std::slice::from_ref(&img_a),
    );
    let h_diff_id = compute_compose_snapshot_hash(
        1,
        "",
        "",
        "a@b.com",
        "",
        "",
        "s",
        "b",
        &[],
        &[ComposeInlineImage {
            id: 2,
            ..img_a.clone()
        }],
    );
    let h_diff_name = compute_compose_snapshot_hash(
        1,
        "",
        "",
        "a@b.com",
        "",
        "",
        "s",
        "b",
        &[],
        &[ComposeInlineImage {
            filename: "b.png".to_string(),
            ..img_a.clone()
        }],
    );
    let h_diff_len = compute_compose_snapshot_hash(
        1,
        "",
        "",
        "a@b.com",
        "",
        "",
        "s",
        "b",
        &[],
        &[ComposeInlineImage {
            bytes: vec![1, 2, 3, 4],
            ..img_a
        }],
    );
    assert_ne!(h1, h_diff_id);
    assert_ne!(h1, h_diff_name);
    assert_ne!(h1, h_diff_len);
}

#[test]
fn compose_markup_hr_table_and_inline_image_sizes() {
    assert_eq!(ComposeMarkup::HorizontalRule.editor_command(), Some("hr"));
    assert_eq!(ComposeMarkup::Table.editor_command(), Some("table"));
    assert_eq!(ComposeMarkup::InlineImage.editor_command(), None);
    assert_eq!(format_inline_image_size(512), "512 B");
    assert_eq!(format_inline_image_size(1025), "2 KB");
    assert_eq!(format_inline_image_size(2 * 1024 * 1024), "2.0 MB");
}

#[test]
fn html_mode_inline_image_insert_resolve_and_strip_exact_id() {
    let mut images = Vec::new();
    let mut next_id = 1u32;
    let (id1, tag1) = push_compose_inline_image_for_format(
        &mut images,
        &mut next_id,
        "a.png".to_string(),
        "图 \"1\" & <x>".to_string(),
        "image/png",
        vec![1, 2, 3],
        ComposeFormat::Html,
    )
    .expect("insert id 1");
    assert_eq!(id1, 1);
    assert_eq!(
        tag1,
        "<img src=\"kitemail-inline://1\" alt=\"图 &quot;1&quot; &amp; &lt;x&gt;\">"
    );
    // 再插一个 id=10 验证精确剥离不会误删
    let mut next_id_10 = 10u32;
    let (id10, tag10) = push_compose_inline_image_for_format(
        &mut images,
        &mut next_id_10,
        "b.png".to_string(),
        "图10".to_string(),
        "image/png",
        vec![4, 5, 6],
        ComposeFormat::Html,
    )
    .expect("insert id 10");
    assert_eq!(id10, 10);

    let body = format!(
        "<p>{tag1}<img alt='x' src='kitemail-inline://1'/><img src=kitemail-inline://1>{tag10}![md](kitemail-inline://1)![md10](kitemail-inline://10)</p>"
    );
    let resolved = resolve_inline_images_in_html(&body, &images);
    let (_, cid_images) = kitemail_mail_core::inline::extract_data_images(&resolved);
    assert_eq!(cid_images.len(), 2);

    let stripped = strip_inline_image_placeholders(&body, 1);
    assert!(!stripped.contains("kitemail-inline://1\""), "{stripped}");
    assert!(!stripped.contains("kitemail-inline://1'"), "{stripped}");
    assert!(!stripped.contains("src=kitemail-inline://1>"), "{stripped}");
    assert!(
        !stripped.contains("![md](kitemail-inline://1)"),
        "{stripped}"
    );
    assert!(stripped.contains(&tag10), "{stripped}");
    assert!(
        stripped.contains("![md10](kitemail-inline://10)"),
        "{stripped}"
    );
}

#[test]
fn inline_images_round_trip_through_draft_materialize_and_hydrate() {
    let png_bytes = vec![0x89, b'P', b'N', b'G', 1, 2, 3, 4];
    let images = vec![ComposeInlineImage {
        id: 7,
        filename: "shot.png".to_string(),
        mime: "image/png".to_string(),
        bytes: png_bytes.clone(),
    }];

    // Markdown 模式往返 + SVG 不被还原
    let md_body =
        "前文 ![截图](kitemail-inline://7) ![svg](data:image/svg+xml;base64,PHN2Zy8+) 后文";
    let saved_md = materialize_inline_images_for_draft(md_body, ComposeFormat::Markdown, &images);
    assert!(saved_md.contains("data:image/png;base64,"), "{saved_md}");
    assert!(!saved_md.contains("kitemail-inline://7"), "{saved_md}");

    let (hydrated_md, restored_md, next_md) =
        hydrate_inline_images_from_draft(&saved_md, ComposeFormat::Markdown);
    assert_eq!(next_md, 2);
    assert_eq!(restored_md.len(), 1);
    assert_eq!(restored_md[0].id, 1);
    assert_eq!(restored_md[0].mime, "image/png");
    assert_eq!(restored_md[0].bytes, png_bytes);
    assert!(
        hydrated_md.contains("![截图](kitemail-inline://1)"),
        "{hydrated_md}"
    );
    assert!(
        hydrated_md.contains("data:image/svg+xml;base64,PHN2Zy8+"),
        "{hydrated_md}"
    );

    // HTML 模式往返 + SVG 不被还原
    let html_body =
        "<p><img src=\"kitemail-inline://7\" alt=\"截图\"><img src=\"data:image/svg+xml;base64,PHN2Zy8+\"></p>";
    let saved_html = materialize_inline_images_for_draft(html_body, ComposeFormat::Html, &images);
    assert!(
        saved_html.contains("src=\"data:image/png;base64,"),
        "{saved_html}"
    );
    let (hydrated_html, restored_html, next_html) =
        hydrate_inline_images_from_draft(&saved_html, ComposeFormat::Html);
    assert_eq!(next_html, 2);
    assert_eq!(restored_html.len(), 1);
    assert_eq!(restored_html[0].bytes, png_bytes);
    assert!(
        hydrated_html.contains("src=\"kitemail-inline://1\""),
        "{hydrated_html}"
    );
    assert!(
        hydrated_html.contains("data:image/svg+xml;base64,PHN2Zy8+"),
        "{hydrated_html}"
    );

    // Plain 模式直接透传，不解析 data URI
    let (plain_out, plain_imgs, plain_next) =
        hydrate_inline_images_from_draft(&saved_md, ComposeFormat::Plain);
    assert_eq!(plain_out, saved_md);
    assert!(plain_imgs.is_empty());
    assert_eq!(plain_next, 1);
}

#[test]
fn trim_valid_png_bytes_trims_trailing_padding_and_rejects_invalid_data() {
    let mut valid = Vec::from(b"\x89PNG\r\n\x1a\n".as_slice());
    // IHDR chunk (0 data bytes for minimal structural test)
    valid.extend_from_slice(&0u32.to_be_bytes());
    valid.extend_from_slice(b"IHDR");
    valid.extend_from_slice(&[0, 0, 0, 0]);
    // IEND chunk (0 data bytes)
    valid.extend_from_slice(&0u32.to_be_bytes());
    valid.extend_from_slice(b"IEND");
    valid.extend_from_slice(&[0xae, 0x42, 0x60, 0x82]);
    let expected_len = valid.len();

    // 追加 Windows GlobalSize 可能带的尾随填充字节
    let mut padded = valid.clone();
    padded.extend_from_slice(&[0u8; 23]);
    assert_eq!(trim_valid_png_bytes(&padded), Some(valid));
    assert_eq!(expected_len, 8 + 12 + 12);

    // 非 PNG 头 / 缺少 IEND / chunk 越界
    assert!(trim_valid_png_bytes(b"not a png at all").is_none());
    assert!(trim_valid_png_bytes(&padded[..expected_len - 1]).is_none());
    let mut truncated = Vec::from(b"\x89PNG\r\n\x1a\n".as_slice());
    truncated.extend_from_slice(&100u32.to_be_bytes());
    truncated.extend_from_slice(b"IHDR");
    truncated.extend_from_slice(&[0u8; 4]);
    assert!(trim_valid_png_bytes(&truncated).is_none());
}

#[test]
fn build_markdown_link_paste_wraps_single_line_selection_only() {
    assert_eq!(
        build_markdown_link_paste(
            ComposeFormat::Markdown,
            "KiteMail",
            "  https://example.com/docs  ",
        ),
        Some("[KiteMail](https://example.com/docs)".to_string())
    );
    assert_eq!(
        build_markdown_link_paste(ComposeFormat::Rich, "官网", "http://example.org"),
        Some("[官网](http://example.org)".to_string())
    );
    // HTML 源码与纯文本模式不自动包裹为 Markdown 链接。
    assert_eq!(
        build_markdown_link_paste(ComposeFormat::Html, "链接", "https://example.org/a"),
        None
    );
    assert_eq!(
        build_markdown_link_paste(ComposeFormat::Plain, "KiteMail", "https://example.com"),
        None
    );
    // 空选区、空白选区、多行选区均不包裹。
    assert_eq!(
        build_markdown_link_paste(ComposeFormat::Markdown, "", "https://example.com"),
        None
    );
    assert_eq!(
        build_markdown_link_paste(ComposeFormat::Markdown, "   ", "https://example.com"),
        None
    );
    assert_eq!(
        build_markdown_link_paste(
            ComposeFormat::Markdown,
            "第一行\n第二行",
            "https://example.com"
        ),
        None
    );
    assert_eq!(
        build_markdown_link_paste(ComposeFormat::Markdown, "a\rb", "https://example.com"),
        None
    );
    // 非 http(s) 或多行/含空白文本不包裹。
    assert_eq!(
        build_markdown_link_paste(ComposeFormat::Markdown, "KiteMail", "javascript:alert(1)"),
        None
    );
    assert_eq!(
        build_markdown_link_paste(
            ComposeFormat::Markdown,
            "KiteMail",
            "https://a.com https://b.com"
        ),
        None
    );
    assert_eq!(
        build_markdown_link_paste(ComposeFormat::Markdown, "KiteMail", "https://a.com\nfoo"),
        None
    );
}

#[test]
fn classify_clipboard_image_format_maps_supported_formats() {
    use gpui_kit::ImageFormat;
    assert_eq!(
        classify_clipboard_image_format(ImageFormat::Png),
        Some("image/png")
    );
    assert_eq!(
        classify_clipboard_image_format(ImageFormat::Jpeg),
        Some("image/jpeg")
    );
    assert_eq!(
        classify_clipboard_image_format(ImageFormat::Gif),
        Some("image/gif")
    );
    assert_eq!(
        classify_clipboard_image_format(ImageFormat::Webp),
        Some("image/webp")
    );
    assert_eq!(
        classify_clipboard_image_format(ImageFormat::Bmp),
        Some("image/bmp")
    );
    assert_eq!(classify_clipboard_image_format(ImageFormat::Svg), None);
    assert_eq!(classify_clipboard_image_format(ImageFormat::Tiff), None);
}

#[test]
fn inline_image_temp_attachment_path_and_filename_resolution() {
    let temp_root = std::path::Path::new("C:/temp-root");
    let path = build_inline_image_temp_attachment_path(temp_root, 42, 7, "报表:Q4/终稿?.png");
    assert_eq!(
        path.parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str()),
        Some("kitemail-compose-att")
    );
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap();
    assert!(file_name.starts_with("42-7-"), "{file_name}");
    assert!(!file_name.contains(':'), "{file_name}");
    assert!(!file_name.contains('/'), "{file_name}");
    assert!(!file_name.contains('?'), "{file_name}");
    assert!(file_name.ends_with(".png"), "{file_name}");

    let reserved = build_inline_image_temp_attachment_path(temp_root, 3, 1, "CON.png");
    assert_eq!(
        reserved.file_name().and_then(|n| n.to_str()),
        Some("3-1-_CON.png")
    );

    // 未转码保留原文件名；MIME 变更（如 webp 缩放转 png）同步更新扩展名。
    assert_eq!(
        resolve_normalized_inline_filename(
            "cover.webp",
            "cover",
            "image/webp",
            "image/webp",
            "webp"
        ),
        "cover.webp"
    );
    assert_eq!(
        resolve_normalized_inline_filename("cover.webp", "cover", "image/webp", "image/png", "png"),
        "cover.png"
    );
    assert_eq!(
        resolve_normalized_inline_filename("raw.bmp", "", "image/bmp", "image/png", "png"),
        "image.png"
    );
}

#[test]
fn inline_image_convert_helpers_clean_placeholder_and_cloud_prompt() {
    use super::cloud::remove_attachment_from_cloud_prompt;

    // 模拟内联图转附件后移除 id=2 占位符，保留其他占位符。
    let body = "说明 ![图2](kitemail-inline://2) 与 ![图20](kitemail-inline://20)";
    let cleaned = strip_inline_image_placeholders(body, 2);
    assert!(!cleaned.contains("kitemail-inline://2)"), "{cleaned}");
    assert!(cleaned.contains("kitemail-inline://20)"), "{cleaned}");

    // 模拟附件转内联图后从 cloud_prompt 精确移除对应路径。
    let mut prompt = Some(vec![
        "C:/pics/a.png".to_string(),
        "C:/docs/report.pdf".to_string(),
    ]);
    remove_attachment_from_cloud_prompt(&mut prompt, "C:/pics/a.png");
    assert_eq!(
        prompt.as_deref(),
        Some(&["C:/docs/report.pdf".to_string()][..])
    );
    remove_attachment_from_cloud_prompt(&mut prompt, "C:/docs/report.pdf");
    assert_eq!(prompt, None);
}

#[test]
fn template_and_send_materialize_hydrate_round_trip_preserves_images() {
    let png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 9, 8, 7, 6];
    let images = vec![ComposeInlineImage {
        id: 3,
        filename: "logo.png".to_string(),
        mime: "image/png".to_string(),
        bytes: png.clone(),
    }];

    // 富文本 / Markdown 模板及发送草稿入队物化 -> 撤销/套用还原完整保留字节。
    let raw_rich = "您好，\n\n![logo](kitemail-inline://3)\n\n谢谢！";
    let stored = materialize_inline_images_for_draft(raw_rich, ComposeFormat::Rich, &images);
    assert!(stored.contains("data:image/png;base64,"), "{stored}");
    assert!(!stored.contains("kitemail-inline://3"), "{stored}");

    let (restored_body, restored_images, next_id) =
        hydrate_inline_images_from_draft(&stored, ComposeFormat::Rich);
    assert_eq!(next_id, 2);
    assert_eq!(restored_images.len(), 1);
    assert_eq!(restored_images[0].bytes, png);
    assert_eq!(restored_images[0].mime, "image/png");
    assert!(
        restored_body.contains("![logo](kitemail-inline://1)"),
        "{restored_body}"
    );
    assert!(
        !restored_body.contains("data:image/png;base64,"),
        "{restored_body}"
    );
}

#[test]
fn swap_html_signature_block_replaces_inserts_and_clears() {
    let sig_a = r#"<div class="kitemail-sig" data-km-sig="1"><div>Alice</div></div>"#;
    let sig_b = r#"<div class="kitemail-sig" data-km-sig="1">Bob</div>"#;
    let quote =
        r#"<div class="kitemail-quote-wrap" data-km-quote="1"><blockquote>orig</blockquote></div>"#;

    let with_sig = format!("<div>正文</div>{sig_a}{quote}");
    assert_eq!(
        swap_html_signature_block(&with_sig, sig_b, true),
        format!("<div>正文</div>{sig_b}{quote}")
    );
    assert_eq!(
        swap_html_signature_block(&with_sig, "", true),
        format!("<div>正文</div>{quote}")
    );

    let no_sig = format!("<div>正文</div>{quote}");
    let inserted_above = swap_html_signature_block(&no_sig, sig_b, true);
    assert!(inserted_above.find(sig_b).unwrap() < inserted_above.find(quote).unwrap());
    let inserted_below = swap_html_signature_block(&no_sig, sig_b, false);
    assert!(inserted_below.find(sig_b).unwrap() > inserted_below.find(quote).unwrap());
}

#[test]
fn split_compose_html_for_translation_preserves_signature_and_quote() {
    let html = r#"<div>你好</div><div class="kitemail-sig" data-km-sig="1">Alice</div><div class="kitemail-quote-wrap" data-km-quote="1"><blockquote>Hi</blockquote></div>"#;
    let (main, tail) = split_compose_html_for_translation(html);
    assert_eq!(main, "<div>你好</div>");
    assert!(tail.starts_with(r#"<div class="kitemail-sig""#), "{tail}");
    assert!(tail.contains("data-km-quote=\"1\""), "{tail}");

    let plain_html = "<p>Hello world</p>";
    assert_eq!(
        split_compose_html_for_translation(plain_html),
        (plain_html.to_string(), String::new())
    );
}

#[test]
fn hydrate_inline_images_from_html_supports_multiple_quotes_and_attr_order() {
    let uri = "data:image/png;base64,iVBORw0KGgo=";
    let html = format!(r#"<div><img alt="a" src="{uri}"><img src='{uri}' alt='b'></div>"#);
    let (out, images, next_id) = hydrate_inline_images_from_html(&html);
    assert_eq!(images.len(), 2);
    assert_eq!(next_id, 3);
    assert!(out.contains("src=\"kitemail-inline://1\""), "{out}");
    assert!(out.contains("src='kitemail-inline://2'"), "{out}");
    assert!(!out.contains("data:image/png;base64,"), "{out}");
}

#[test]
fn validate_compose_link_url_allows_safe_schemes_only() {
    assert_eq!(
        validate_compose_link_url("https://example.com/a"),
        Some("https://example.com/a".to_string())
    );
    assert_eq!(
        validate_compose_link_url("http://example.com"),
        Some("http://example.com".to_string())
    );
    assert_eq!(
        validate_compose_link_url("mailto:a@b.com"),
        Some("mailto:a@b.com".to_string())
    );
    assert_eq!(validate_compose_link_url("javascript:alert(1)"), None);
    assert_eq!(validate_compose_link_url("data:text/html,hi"), None);
    assert_eq!(validate_compose_link_url("https://"), None);
    assert_eq!(validate_compose_link_url("https://a b.com"), None);
    assert_eq!(validate_compose_link_url("   "), None);
}

#[test]
fn build_quoted_compose_html_places_signature_above_or_below_quote() {
    let sig = r#"<div class="kitemail-sig" data-km-sig="1">Sig</div>"#;
    let above = drafts::build_quoted_compose_html("On Mon <a@b>", "<p>Hi</p>", sig, true);
    assert!(above.contains("On Mon &lt;a@b&gt;"), "{above}");
    assert!(above.find(sig).unwrap() < above.find("data-km-quote=\"1\"").unwrap());

    let below = drafts::build_quoted_compose_html("On Mon", "<p>Hi</p>", sig, false);
    assert!(below.find(sig).unwrap() > below.find("data-km-quote=\"1\"").unwrap());
}
