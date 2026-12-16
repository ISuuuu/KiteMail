use super::*;
use crate::config::{AccountConfig, SpecialFoldersConfig};

fn sample_header(uid: u32, msg_id: &str, subject: &str, unread: bool) -> CachedHeaderInput {
    CachedHeaderInput {
        uid,
        message_id: msg_id.to_string(),
        in_reply_to: String::new(),
        references_header: String::new(),
        sender: "Alice <alice@example.com>".to_string(),
        recipients: "bob@example.com".to_string(),
        cc: String::new(),
        subject: subject.to_string(),
        preview: "preview".to_string(),
        date_ts: 1_700_000_000 + i64::from(uid),
        date_display: "10:00".to_string(),
        unread,
        flagged: false,
        has_attachment: false,
    }
}

fn remote_folder(name: &str, path: &str) -> RemoteFolder {
    RemoteFolder {
        name: name.to_string(),
        path: path.to_string(),
        unread_count: 0,
        total_count: 0,
    }
}

#[test]
fn custom_special_folders_drive_unified_queries_unread_roles_and_attachments() {
    let mut cache = CacheStore::open_in_memory().unwrap();
    let folders = cache
        .sync_folders_with_flags(
            1,
            &[
                (remote_folder("收件箱", "INBOX"), true),
                (remote_folder("Archive", "Archive"), false),
                (remote_folder("Vault", "Custom/Vault"), false),
                (remote_folder("Sent", "Sent"), false),
                (remote_folder("OutboxSent", "OutboxSent"), false),
                (remote_folder("BinCustom", "BinCustom"), false),
                (remote_folder("SpamCustom", "SpamCustom"), false),
            ],
        )
        .unwrap();
    let id_of = |path: &str| folders.iter().find(|f| f.path == path).unwrap().id;

    cache
        .commit_folder_headers(
            1,
            id_of("INBOX"),
            1,
            &[sample_header(1, "<inbox@t>", "Inbox Mail", true)],
            None,
        )
        .unwrap();
    cache
        .commit_folder_headers(
            1,
            id_of("Custom/Vault"),
            1,
            &[sample_header(2, "<vault@t>", "Vault Mail", false)],
            None,
        )
        .unwrap();
    cache
        .commit_folder_headers(
            1,
            id_of("Archive"),
            1,
            &[sample_header(
                3,
                "<heur-arch@t>",
                "Heuristic Archive",
                false,
            )],
            None,
        )
        .unwrap();
    cache
        .commit_folder_headers(
            1,
            id_of("OutboxSent"),
            1,
            &[sample_header(
                4,
                "<outboxsent@t>",
                "Custom Sent Mail",
                false,
            )],
            None,
        )
        .unwrap();
    cache
        .commit_folder_headers(
            1,
            id_of("Sent"),
            1,
            &[sample_header(5, "<heur-sent@t>", "Heuristic Sent", false)],
            None,
        )
        .unwrap();
    cache
        .commit_folder_headers(
            1,
            id_of("BinCustom"),
            1,
            &[sample_header(6, "<bin@t>", "Custom Trash Unread", true)],
            None,
        )
        .unwrap();
    cache
        .commit_folder_headers(
            1,
            id_of("SpamCustom"),
            1,
            &[sample_header(7, "<spam@t>", "Custom Junk Unread", true)],
            None,
        )
        .unwrap();

    let custom_vault_msg_id = cache
        .list_messages_page(id_of("Custom/Vault"), "", 0, 10)
        .unwrap()
        .items[0]
        .id;
    cache
        .store_message_body(
            custom_vault_msg_id,
            "body",
            &[CachedAttachmentInput::downloaded(
                "vault.pdf",
                "application/pdf",
                b"pdf".to_vec(),
            )],
        )
        .unwrap();

    let mut acc = AccountConfig {
        id: 1,
        email: "u@example.com".to_string(),
        special_folders: SpecialFoldersConfig {
            sent: "OutboxSent".to_string(),
            archive: "Custom/Vault".to_string(),
            trash: "BinCustom".to_string(),
            junk: "SpamCustom".to_string(),
            ..Default::default()
        },
        ..Default::default()
    };
    cache
        .sync_account_registry(std::slice::from_ref(&acc))
        .unwrap();

    // 文件夹角色解析命中自定义目录。
    assert_eq!(
        cache.find_archive_folder(1).unwrap().map(|(_, p)| p),
        Some("Custom/Vault".to_string())
    );
    assert_eq!(
        cache.find_sent_folder(1).unwrap().map(|(_, p)| p),
        Some("OutboxSent".to_string())
    );
    assert_eq!(
        cache.find_trash_folder(1).unwrap().map(|(_, p)| p),
        Some("BinCustom".to_string())
    );
    assert_eq!(
        cache.find_spam_folder(1).unwrap().map(|(_, p)| p),
        Some("SpamCustom".to_string())
    );

    // 统一归档 / 已发送 / 回收站 / 垃圾邮件视图仅命中自定义路径。
    let archived = cache
        .list_archived_messages_for_accounts(
            &[1],
            "",
            QuickFilterSet::default(),
            MessageSort::DateNewest,
            0,
            10,
        )
        .unwrap();
    assert_eq!(
        archived
            .items
            .iter()
            .map(|m| m.subject.as_str())
            .collect::<Vec<_>>(),
        vec!["Vault Mail"]
    );

    let sent = cache
        .list_sent_messages_for_accounts(
            &[1],
            "",
            QuickFilterSet::default(),
            MessageSort::DateNewest,
            0,
            10,
        )
        .unwrap();
    assert_eq!(
        sent.items
            .iter()
            .map(|m| m.subject.as_str())
            .collect::<Vec<_>>(),
        vec!["Custom Sent Mail"]
    );

    let trash = cache
        .list_trash_messages_for_accounts(
            &[1],
            "",
            QuickFilterSet::default(),
            MessageSort::DateNewest,
            0,
            10,
        )
        .unwrap();
    assert_eq!(
        trash
            .items
            .iter()
            .map(|m| m.subject.as_str())
            .collect::<Vec<_>>(),
        vec!["Custom Trash Unread"]
    );

    let junk = cache
        .list_junk_messages_for_accounts(
            &[1],
            "",
            QuickFilterSet::default(),
            MessageSort::DateNewest,
            0,
            10,
        )
        .unwrap();
    assert_eq!(
        junk.items
            .iter()
            .map(|m| m.subject.as_str())
            .collect::<Vec<_>>(),
        vec!["Custom Junk Unread"]
    );

    // 统一未读视图排除自定义回收站与垃圾邮件目录。
    let unread = cache
        .list_unread_messages_for_accounts(
            &[1],
            "",
            QuickFilterSet::default(),
            MessageSort::DateNewest,
            0,
            10,
        )
        .unwrap();
    assert_eq!(
        unread
            .items
            .iter()
            .map(|m| m.subject.as_str())
            .collect::<Vec<_>>(),
        vec!["Inbox Mail"]
    );

    // 附件总览的角色解析命中自定义归档目录。
    let attachments = cache.list_cached_attachments("", 0, 10).unwrap();
    assert_eq!(attachments.len(), 1);
    assert_eq!(attachments[0].folder_role.as_deref(), Some("archive"));

    // 配置不存在的路径时回落到启发式目录。
    acc.special_folders.archive = "Missing/Archive".to_string();
    acc.special_folders.sent = String::new();
    cache.sync_account_registry(&[acc]).unwrap();
    assert_eq!(
        cache.find_archive_folder(1).unwrap().map(|(_, p)| p),
        Some("Archive".to_string())
    );
    assert_eq!(
        cache.find_sent_folder(1).unwrap().map(|(_, p)| p),
        Some("Sent".to_string())
    );
}

#[test]
fn disk_cache_reads_updated_accounts_toml_special_folders() {
    let dir = std::env::temp_dir().join(format!(
        "kitemail-s06-disk-cache-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let mut acc = AccountConfig {
        id: 1,
        email: "disk@example.com".to_string(),
        ..Default::default()
    };
    config::save_accounts_in(&dir, std::slice::from_ref(&acc)).unwrap();

    let mut cache = CacheStore::open_for_data_dir(&dir).unwrap();
    let folders = cache
        .sync_folders_with_flags(
            1,
            &[
                (remote_folder("收件箱", "INBOX"), true),
                (remote_folder("Vault", "Custom/Vault"), false),
                (remote_folder("Dispatched", "Custom/OutboxCopy"), false),
            ],
        )
        .unwrap();
    let vault_id = folders
        .iter()
        .find(|f| f.path == "Custom/Vault")
        .unwrap()
        .id;
    let sent_id = folders
        .iter()
        .find(|f| f.path == "Custom/OutboxCopy")
        .unwrap()
        .id;
    cache
        .commit_folder_headers(
            1,
            vault_id,
            1,
            &[sample_header(10, "<disk-vault@t>", "Disk Vault", false)],
            None,
        )
        .unwrap();
    cache
        .commit_folder_headers(
            1,
            sent_id,
            1,
            &[sample_header(11, "<disk-sent@t>", "Disk Sent", false)],
            None,
        )
        .unwrap();

    // 初始未配置特殊目录时，统一查询不命中 Custom/Vault / Custom/OutboxCopy。
    assert_eq!(cache.find_archive_folder(1).unwrap(), None);
    assert_eq!(cache.find_sent_folder(1).unwrap(), None);

    // 外部写入 accounts.toml（模拟侧栏右键或账号页更新）后，已打开的 CacheStore 与只读实例都能立即生效。
    acc.special_folders.archive = "Custom/Vault".to_string();
    acc.special_folders.sent = "Custom/OutboxCopy".to_string();
    config::upsert_account_in(&dir, acc).unwrap();

    assert_eq!(
        cache.find_archive_folder(1).unwrap().map(|(_, p)| p),
        Some("Custom/Vault".to_string())
    );
    assert_eq!(
        cache.find_sent_folder(1).unwrap().map(|(_, p)| p),
        Some("Custom/OutboxCopy".to_string())
    );

    let ro = CacheStore::open_for_data_dir_read_only(&dir).unwrap();
    let archived = ro
        .list_archived_messages_for_accounts(
            &[1],
            "",
            QuickFilterSet::default(),
            MessageSort::DateNewest,
            0,
            10,
        )
        .unwrap();
    assert_eq!(archived.total, 1);
    assert_eq!(archived.items[0].subject, "Disk Vault");

    let sent = ro
        .list_sent_messages_for_accounts(
            &[1],
            "",
            QuickFilterSet::default(),
            MessageSort::DateNewest,
            0,
            10,
        )
        .unwrap();
    assert_eq!(sent.total, 1);
    assert_eq!(sent.items[0].subject, "Disk Sent");

    drop(ro);
    cache.checkpoint_and_close_all();
    let _ = std::fs::remove_dir_all(&dir);
}
