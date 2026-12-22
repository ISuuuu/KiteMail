use super::super::id_codec::decode_scoped_id;
use super::folders::infer_folder_role;
use super::tags_rules::PENDING_TAG_TRANSFER_TTL_SECS;
use super::AccountDb;
use crate::cache::{CachedHeaderInput, RemoteFolder};
use rusqlite::params;

fn mk_header(uid: u32, message_id: &str, subject: &str) -> CachedHeaderInput {
    CachedHeaderInput {
        uid,
        message_id: message_id.to_string(),
        in_reply_to: String::new(),
        references_header: String::new(),
        sender: "Alice <alice@example.com>".to_string(),
        recipients: "bob@example.com".to_string(),
        cc: String::new(),
        subject: subject.to_string(),
        preview: "preview".to_string(),
        date_ts: 1_700_000_000 + i64::from(uid),
        date_display: "10:00".to_string(),
        unread: false,
        flagged: false,
        has_attachment: false,
    }
}

#[test]
fn infer_folder_role_detects_archive_variants() {
    assert_eq!(
        infer_folder_role("本地归档", "Custom/Archive-CN", false).as_deref(),
        Some("archive")
    );
    assert_eq!(
        infer_folder_role("归档文件夹", "Folder123", false).as_deref(),
        Some("archive")
    );
    assert_eq!(
        infer_folder_role("Archive", "INBOX.Archive", false).as_deref(),
        Some("archive")
    );
    assert_eq!(
        infer_folder_role("All Mail", "[Gmail]/All Mail", false).as_deref(),
        Some("archive")
    );
    assert_eq!(
        infer_folder_role("所有邮件", "[Gmail]/所有邮件", false).as_deref(),
        Some("archive")
    );
    assert_eq!(infer_folder_role("工作", "Work", false), None);
}

#[test]
fn pending_tag_transfers_restore_and_consume_on_target_sync() {
    let mut db = AccountDb::open_in_memory(1, 1).unwrap();
    let folders = db
        .sync_folders_with_flags(&[
            (
                RemoteFolder {
                    name: "收件箱".to_string(),
                    path: "INBOX".to_string(),
                    unread_count: 0,
                    total_count: 0,
                },
                true,
            ),
            (
                RemoteFolder {
                    name: "归档".to_string(),
                    path: "Archive".to_string(),
                    unread_count: 0,
                    total_count: 0,
                },
                false,
            ),
        ])
        .unwrap();
    let (_, inbox_local_id) = decode_scoped_id(folders[0].id).unwrap();
    let (_, archive_local_id) = decode_scoped_id(folders[1].id).unwrap();

    let src_header = mk_header(10, "<Move-Tag-1@Example.COM>", "重要邮件");
    db.commit_folder_headers_with_remote_at(
        inbox_local_id,
        1,
        &[(src_header, String::new())],
        None,
        1_700_000_100,
    )
    .unwrap();
    let src_local_id: u32 = db
        .mail_conn
        .query_row(
            "SELECT id FROM messages WHERE folder_id = ?1 AND uid = 10",
            params![inbox_local_id],
            |r| r.get(0),
        )
        .unwrap();
    db.set_message_tags(src_local_id, &["重要".to_string(), "待办".to_string()])
        .unwrap();

    // 模拟移动成功清理旧行前暂存标签并删除源行。
    db.record_pending_tag_transfer_from_message(src_local_id, "Archive")
        .unwrap();
    db.remove_message(src_local_id).unwrap();

    let pending_count: i64 = db
        .mail_conn
        .query_row("SELECT COUNT(*) FROM pending_tag_transfers", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(pending_count, 1);

    // 同步目标文件夹（不同 UID，大小写不同的 Message-ID）。
    let dst_header = mk_header(99, "<move-tag-1@example.com>", "重要邮件");
    db.commit_folder_headers_with_remote_at(
        archive_local_id,
        2,
        &[(dst_header, "remote-99".to_string())],
        None,
        1_700_000_200,
    )
    .unwrap();

    let restored_tags: String = db
        .mail_conn
        .query_row(
            "SELECT tags FROM messages WHERE folder_id = ?1 AND uid = 99",
            params![archive_local_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(restored_tags, "重要,待办");

    // 消费后暂存行必须被删除。
    let pending_after: i64 = db
        .mail_conn
        .query_row("SELECT COUNT(*) FROM pending_tag_transfers", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(pending_after, 0);
}

#[test]
fn pending_tag_transfers_merges_existing_tags_and_prunes_expired() {
    let mut db = AccountDb::open_in_memory(1, 1).unwrap();
    let folders = db
        .sync_folders_with_flags(&[(
            RemoteFolder {
                name: "归档".to_string(),
                path: "Archive".to_string(),
                unread_count: 0,
                total_count: 0,
            },
            false,
        )])
        .unwrap();
    let (_, archive_local_id) = decode_scoped_id(folders[0].id).unwrap();

    // 目标文件夹已有该邮件并带有一个已有标签。
    let existing_header = mk_header(50, "<merge@example.com>", "合并标签测试");
    db.commit_folder_headers_with_remote_at(
        archive_local_id,
        1,
        &[(existing_header.clone(), String::new())],
        None,
        1_700_000_100,
    )
    .unwrap();
    let existing_local_id: u32 = db
        .mail_conn
        .query_row(
            "SELECT id FROM messages WHERE folder_id = ?1 AND uid = 50",
            params![archive_local_id],
            |r| r.get(0),
        )
        .unwrap();
    db.set_message_tags(existing_local_id, &["已有标签".to_string()])
        .unwrap();

    // 一条过期暂存 + 一条有效暂存（包含重复标签）。
    db.record_pending_tag_transfer_at("Archive", "<expired@example.com>", "旧标签", 1_000)
        .unwrap();
    let now_ts = 1_000 + PENDING_TAG_TRANSFER_TTL_SECS + 100;
    db.record_pending_tag_transfer_at(
        "Archive",
        "<MERGE@example.com>",
        "已有标签,迁移标签",
        now_ts,
    )
    .unwrap();

    let remaining_before_sync: i64 = db
        .mail_conn
        .query_row("SELECT COUNT(*) FROM pending_tag_transfers", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(remaining_before_sync, 1);

    // 同步目标文件夹应保留已有标签并合并迁移标签。
    db.commit_folder_headers_with_remote_at(
        archive_local_id,
        1,
        &[(existing_header, String::new())],
        None,
        now_ts + 5,
    )
    .unwrap();

    let merged_tags: String = db
        .mail_conn
        .query_row(
            "SELECT tags FROM messages WHERE id = ?1",
            params![existing_local_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(merged_tags, "已有标签,迁移标签");

    // 单独验证清理过期接口。
    db.record_pending_tag_transfer_at("Archive", "<stale@example.com>", "待清理", 500)
        .unwrap();
    let pruned = db
        .cleanup_expired_pending_tag_transfers_at(500 + PENDING_TAG_TRANSFER_TTL_SECS)
        .unwrap();
    assert_eq!(pruned, 1);
}

#[test]
fn sort_sql_orders_due_recipients_and_replied_correctly() {
    let mut db = AccountDb::open_in_memory(1, 1).unwrap();
    let folders = db
        .sync_folders_with_flags(&[(
            RemoteFolder {
                name: "收件箱".to_string(),
                path: "INBOX".to_string(),
                unread_count: 0,
                total_count: 0,
            },
            false,
        )])
        .unwrap();
    let inbox_ext_id = folders[0].id;
    let (_, inbox_local_id) = decode_scoped_id(inbox_ext_id).unwrap();

    let mut h1 = mk_header(1, "<m1@x.com>", "S1");
    h1.recipients = "zoe@x.com".to_string();
    h1.date_ts = 100;
    let mut h2 = mk_header(2, "<m2@x.com>", "S2");
    h2.recipients = "alice@x.com".to_string();
    h2.date_ts = 200;
    let mut h3 = mk_header(3, "<m3@x.com>", "S3");
    h3.recipients = "bob@x.com".to_string();
    h3.date_ts = 300;
    db.commit_folder_headers_with_remote_at(
        inbox_local_id,
        1,
        &[
            (h1, String::new()),
            (h2, String::new()),
            (h3, String::new()),
        ],
        None,
        1_700_000_100,
    )
    .unwrap();

    let id_for_uid = |uid: u32| -> u32 {
        db.mail_conn
            .query_row(
                "SELECT id FROM messages WHERE folder_id = ?1 AND uid = ?2",
                params![inbox_local_id, uid],
                |r| r.get(0),
            )
            .unwrap()
    };
    let id1 = id_for_uid(1);
    let id2 = id_for_uid(2);
    let id3 = id_for_uid(3);
    db.snooze_message(id1, 2_000_000_000).unwrap();
    db.snooze_message(id3, 1_800_000_000).unwrap();
    db.mail_conn
        .execute(
            "UPDATE messages SET answered = 1 WHERE id = ?1",
            params![id2],
        )
        .unwrap();

    let uids_for = |sort| -> Vec<u32> {
        let req = super::FolderPageRequest {
            query: "",
            quick_filters: crate::QuickFilterSet::default(),
            sort,
            own_emails: &[],
            contact_emails_lower: &[],
            offset: 0,
            limit: 10,
        };
        db.list_messages_page_with_options(inbox_local_id, inbox_ext_id, &req)
            .unwrap()
            .items
            .into_iter()
            .map(|m| m.uid)
            .collect()
    };

    assert_eq!(uids_for(crate::MessageSort::DueAsc), vec![3, 1, 2]);
    assert_eq!(uids_for(crate::MessageSort::DueDesc), vec![1, 3, 2]);
    assert_eq!(uids_for(crate::MessageSort::RecipientsAsc), vec![2, 3, 1]);
    assert_eq!(uids_for(crate::MessageSort::RecipientsDesc), vec![1, 3, 2]);
    assert_eq!(uids_for(crate::MessageSort::RepliedFirst), vec![2, 3, 1]);
}

#[test]
fn search_cc_and_bcc_match_cc_column() {
    let mut db = AccountDb::open_in_memory(1, 1).unwrap();
    let folders = db
        .sync_folders_with_flags(&[(
            RemoteFolder {
                name: "收件箱".to_string(),
                path: "INBOX".to_string(),
                unread_count: 0,
                total_count: 0,
            },
            false,
        )])
        .unwrap();
    let inbox_ext_id = folders[0].id;
    let (_, inbox_local_id) = decode_scoped_id(inbox_ext_id).unwrap();

    let mut h1 = mk_header(1, "<cc1@x.com>", "CC Test");
    h1.recipients = "a@x.com".to_string();
    h1.cc = "boss@x.com".to_string();
    let mut h2 = mk_header(2, "<cc2@x.com>", "Other");
    h2.recipients = "a@x.com".to_string();
    h2.cc = "other@x.com".to_string();
    db.commit_folder_headers_with_remote_at(
        inbox_local_id,
        1,
        &[(h1, String::new()), (h2, String::new())],
        None,
        1_700_000_100,
    )
    .unwrap();

    for query in [
        "cc:boss@x.com",
        "bcc:boss@x.com",
        "to:a@x.com cc:boss@x.com",
    ] {
        let req = super::FolderPageRequest {
            query,
            quick_filters: crate::QuickFilterSet::default(),
            sort: crate::MessageSort::DateNewest,
            own_emails: &[],
            contact_emails_lower: &[],
            offset: 0,
            limit: 10,
        };
        let page = db
            .list_messages_page_with_options(inbox_local_id, inbox_ext_id, &req)
            .unwrap();
        assert_eq!(page.total, 1, "query={query}");
        assert_eq!(page.items[0].uid, 1, "query={query}");
    }
}

#[test]
fn clear_message_bodies_and_prune_vacuum_reclaim_space() {
    let dir = std::env::temp_dir().join(format!(
        "kitemail-vacuum-test-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let mut db = AccountDb::open_in_dir(1, 1, &dir).unwrap();
    let folders = db
        .sync_folders_with_flags(&[(
            RemoteFolder {
                name: "收件箱".to_string(),
                path: "INBOX".to_string(),
                unread_count: 0,
                total_count: 0,
            },
            false,
        )])
        .unwrap();
    let inbox_ext_id = folders[0].id;
    let (_, inbox_local_id) = decode_scoped_id(inbox_ext_id).unwrap();

    let h1 = mk_header(1, "<v1@x.com>", "Vacuum Test 1");
    let h2 = mk_header(2, "<v2@x.com>", "Vacuum Test 2");
    db.commit_folder_headers_with_remote_at(
        inbox_local_id,
        1,
        &[(h1, String::new()), (h2, String::new())],
        None,
        1_700_000_100,
    )
    .unwrap();

    let req = super::FolderPageRequest {
        query: "",
        quick_filters: crate::QuickFilterSet::default(),
        sort: crate::MessageSort::DateNewest,
        own_emails: &[],
        contact_emails_lower: &[],
        offset: 0,
        limit: 10,
    };
    let page = db
        .list_messages_page_with_options(inbox_local_id, inbox_ext_id, &req)
        .unwrap();
    let (_, m1) = decode_scoped_id(page.items[0].id).unwrap();
    let (_, m2) = decode_scoped_id(page.items[1].id).unwrap();

    let empty_meta = super::MessageBodyMeta {
        unsubscribe_url: None,
        unsubscribe_one_click: false,
        auth_results: None,
        receipt: None,
        sender_check: None,
        pgp_status: super::PgpStatusUpdate::Keep,
    };
    let big_text = "A".repeat(160 * 1024);
    db.store_message_body_with_html(m1, &big_text, None, &[], &empty_meta)
        .unwrap();
    db.store_message_body_with_html(m2, &big_text, None, &[], &empty_meta)
        .unwrap();

    let content_db_total_bytes = || {
        let main = std::fs::metadata(dir.join("content.db"))
            .map(|m| m.len())
            .unwrap_or(0);
        let wal = std::fs::metadata(dir.join("content.db-wal"))
            .map(|m| m.len())
            .unwrap_or(0);
        main + wal
    };
    let size_before = content_db_total_bytes();
    assert!(size_before > 100 * 1024, "size_before={size_before}");

    let cleared = db.clear_message_bodies().unwrap();
    assert_eq!(cleared, 2);

    let size_after_clear = content_db_total_bytes();
    assert!(
        size_after_clear < size_before / 2,
        "expected VACUUM after clear_message_bodies to shrink content.db: before={size_before}, after={size_after_clear}"
    );
    let mail_freelist: i64 = db
        .mail_conn
        .query_row("PRAGMA freelist_count;", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mail_freelist, 0);

    // 再写入一条并标记为 40 天前缓存，验证 prune_expired_downloads 同样执行 VACUUM 收缩
    db.store_message_body_with_html(m1, &big_text, None, &[], &empty_meta)
        .unwrap();
    let size_before_prune = content_db_total_bytes();
    assert!(
        size_before_prune > 100 * 1024,
        "size_before_prune={size_before_prune}"
    );

    let now_ts = chrono::Utc::now().timestamp();
    let old_ts = now_ts - 40 * 86_400;
    db.mail_conn
        .execute(
            "UPDATE messages SET body_cached_at = ?1 WHERE id = ?2",
            params![old_ts, m1],
        )
        .unwrap();

    let pruned = db.prune_expired_downloads(30, now_ts).unwrap();
    assert_eq!(pruned, 1);
    let size_after_prune = content_db_total_bytes();
    assert!(
        size_after_prune < size_before_prune / 2,
        "expected VACUUM after prune_expired_downloads to shrink content.db: before={size_before_prune}, after={size_after_prune}"
    );
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pop3_uidls_cursor_migration_and_local_move_preserve_body_and_attachments() {
    let mut db = AccountDb::open_in_memory(1, 1).unwrap();
    // 模拟旧库版本 3（未建 pop3_uidls 表）再执行迁移。
    db.mail_conn
        .execute_batch("DROP TABLE IF EXISTS pop3_uidls; PRAGMA user_version = 3;")
        .unwrap();
    AccountDb::migrate_mail_schema(&db.mail_conn).unwrap();

    // 标准文件夹初始化幂等且保留 uid_validity = 1。
    let folders = db.ensure_pop3_standard_folders().unwrap();
    let paths: Vec<&str> = folders.iter().map(|f| f.path.as_str()).collect();
    for required in ["INBOX", "Sent", "Drafts", "Trash", "Junk", "Archive"] {
        assert!(paths.contains(&required), "missing folder {required}");
    }
    let (_, inbox_local_id) = decode_scoped_id(folders[0].id).unwrap();

    // POP3 UIDL 游标读写与到期清理查询。
    db.record_pop3_uidls(&["uid-old", "uid-recent"], 1_000, false)
        .unwrap();
    db.record_pop3_uidls(&["uid-recent"], 2_000, false).unwrap();
    let seen = db.list_seen_pop3_uidls().unwrap();
    assert_eq!(seen.len(), 2);
    // first_seen_ts 应保持首次记录的 1_000（不被后续重复写入覆盖）。
    assert_eq!(
        db.list_pop3_uidls_due_for_delete(1_500).unwrap(),
        vec!["uid-old".to_string(), "uid-recent".to_string()]
    );
    db.mark_pop3_uidls_deleted_on_server(&["uid-old".to_string()])
        .unwrap();
    assert_eq!(
        db.list_pop3_uidls_due_for_delete(1_500).unwrap(),
        vec!["uid-recent".to_string()]
    );

    // 写入带正文与附件的 POP3 邮件，再本地移动到 Archive，正文/附件应完整保留。
    let header = mk_header(0, "<pop3-move@example.com>", "POP3 Move");
    let body = crate::FetchedMessageBody {
        body_text: "Full POP3 body".to_string(),
        body_html: Some("<p>Full POP3 body</p>".to_string()),
        attachments: vec![crate::cache::CachedAttachmentInput::downloaded(
            "note.txt",
            "text/plain",
            b"hello-pop3".to_vec(),
        )],
        ..Default::default()
    };
    let ext_msg_id = db
        .commit_pop3_message(inbox_local_id, header, &body, "uid-move", 3_000)
        .unwrap();
    let (_, local_msg_id) = decode_scoped_id(ext_msg_id).unwrap();
    assert!(db.list_seen_pop3_uidls().unwrap().contains("uid-move"));

    db.move_message_within_account(local_msg_id, "Archive")
        .unwrap();
    let (detail, _, body_loaded) = db
        .get_message_detail_ordered(local_msg_id, true)
        .unwrap()
        .unwrap();
    assert!(body_loaded);
    assert_eq!(detail.folder_path, "Archive");
    assert_eq!(detail.body_text, "Full POP3 body");
    assert_eq!(detail.attachments.len(), 1);
    assert_eq!(detail.attachments[0].filename, "note.txt");
    let (_, att_local_id) = decode_scoped_id(detail.attachments[0].id).unwrap();
    let (_, _, att_bytes) = db.get_attachment_bytes(att_local_id).unwrap().unwrap();
    assert_eq!(att_bytes, b"hello-pop3");

    let folders_after = db.list_folders().unwrap();
    let inbox_after = folders_after.iter().find(|f| f.path == "INBOX").unwrap();
    let archive_after = folders_after.iter().find(|f| f.path == "Archive").unwrap();
    assert_eq!(inbox_after.total_count, 0);
    assert_eq!(archive_after.total_count, 1);
}

#[test]
fn get_message_detail_extracts_invite_from_cached_ics_attachment() {
    let mut db = AccountDb::open_in_memory(1, 1).unwrap();
    let folders = db
        .sync_folders_with_flags(&[(
            RemoteFolder {
                name: "收件箱".to_string(),
                path: "INBOX".to_string(),
                unread_count: 0,
                total_count: 0,
            },
            true,
        )])
        .unwrap();
    let (_, inbox_local_id) = decode_scoped_id(folders[0].id).unwrap();

    let mut header = mk_header(1, "<ics-att@example.com>", "Weekly Sync Invite");
    header.has_attachment = true;
    db.commit_folder_headers_with_remote_at(
        inbox_local_id,
        1,
        &[(header, String::new())],
        None,
        1_700_000_100,
    )
    .unwrap();
    let local_msg_id: u32 = db
        .mail_conn
        .query_row(
            "SELECT id FROM messages WHERE folder_id = ?1 AND uid = 1",
            params![inbox_local_id],
            |r| r.get(0),
        )
        .unwrap();

    let ics = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nMETHOD:REQUEST\r\n\
        BEGIN:VEVENT\r\nUID:cached-ics-1\r\nSEQUENCE:1\r\n\
        SUMMARY:Weekly Sync\r\nLOCATION:Room 3A\r\n\
        DTSTART:20261102T080000Z\r\nDTEND:20261102T090000Z\r\n\
        ORGANIZER;CN=\"Alice\":mailto:alice@example.org\r\n\
        END:VEVENT\r\nEND:VCALENDAR\r\n";
    let empty_meta = super::MessageBodyMeta {
        unsubscribe_url: None,
        unsubscribe_one_click: false,
        auth_results: None,
        receipt: None,
        sender_check: None,
        pgp_status: super::PgpStatusUpdate::Keep,
    };
    db.store_message_body_with_html(
        local_msg_id,
        "Please find the meeting invitation attached.",
        None,
        &[crate::cache::CachedAttachmentInput::downloaded(
            "invite.ics",
            "text/calendar",
            ics.as_bytes().to_vec(),
        )],
        &empty_meta,
    )
    .unwrap();

    let (detail, _, body_loaded) = db
        .get_message_detail_ordered(local_msg_id, true)
        .unwrap()
        .unwrap();
    assert!(body_loaded);
    assert!(!detail.body_text.contains("BEGIN:VCALENDAR"));

    let detail_invite = detail
        .invite
        .as_ref()
        .expect("detail.invite should be parsed");
    assert_eq!(detail_invite.uid, "cached-ics-1");
    assert_eq!(detail_invite.method, "REQUEST");
    assert_eq!(detail_invite.summary, "Weekly Sync");
    assert_eq!(detail_invite.location, "Room 3A");

    assert_eq!(detail.thread_messages.len(), 1);
    let tm_invite = detail.thread_messages[0]
        .invite
        .as_ref()
        .expect("thread_messages[0].invite should be parsed");
    assert_eq!(tm_invite, detail_invite);
}
