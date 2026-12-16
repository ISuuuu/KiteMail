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
