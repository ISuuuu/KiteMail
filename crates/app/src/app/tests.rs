use super::*;
use gpui_kit::point;

// ---- 审计第 6 项：按账号轮询周期 ----

fn poll_account(id: u32, interval_minutes: Option<u32>) -> PollAccount {
    PollAccount {
        id,
        interval_minutes,
    }
}

/// `Some(正数)` 覆盖全局：账号 1 每 5 分钟，账号 2 继承全局 60 分钟。
#[test]
fn poll_due_honours_account_override() {
    let accounts = [
        poll_account(
            1,
            effective_poll_minutes(
                &AccountConfig {
                    id: 1,
                    sync_interval_minutes: Some(5),
                    ..Default::default()
                },
                60,
            ),
        ),
        poll_account(
            2,
            effective_poll_minutes(
                &AccountConfig {
                    id: 2,
                    sync_interval_minutes: None,
                    ..Default::default()
                },
                60,
            ),
        ),
    ];
    assert_eq!(accounts[0].interval_minutes, Some(5));
    assert_eq!(accounts[1].interval_minutes, Some(60));

    let t0 = Instant::now();
    let mut last = HashMap::new();
    last.insert(1u32, t0);
    last.insert(2u32, t0);

    // 6 分钟后只有 5 分钟周期的账号到期。
    assert_eq!(
        due_poll_accounts(&accounts, &last, t0 + Duration::from_secs(360)),
        vec![1]
    );
    // 60 分钟后两个都到期。
    assert_eq!(
        due_poll_accounts(&accounts, &last, t0 + Duration::from_secs(3600)),
        vec![1, 2]
    );
}

/// `Some(0)` 停止该账号的定时轮询；全局 0（仅手动）时继承者也不轮询。
#[test]
fn poll_due_stops_at_zero_and_manual_global() {
    let stopped = effective_poll_minutes(
        &AccountConfig {
            id: 1,
            sync_interval_minutes: Some(0),
            ..Default::default()
        },
        5,
    );
    assert_eq!(stopped, None);
    let inherited_manual = effective_poll_minutes(
        &AccountConfig {
            id: 2,
            sync_interval_minutes: None,
            ..Default::default()
        },
        0,
    );
    assert_eq!(inherited_manual, None);

    let accounts = [poll_account(1, stopped), poll_account(2, inherited_manual)];
    let t0 = Instant::now();
    // 没有同步记录也不再自动入列：只手动同步的账号不该被定时器叫醒。
    assert!(due_poll_accounts(&accounts, &HashMap::new(), t0).is_empty());
    assert!(
        due_poll_accounts(&accounts, &HashMap::new(), t0 + Duration::from_secs(86_400)).is_empty()
    );
}

/// 全局手动时不轮询，但账号级 `Some(正数)` 仍按自己的周期覆盖全局。
#[test]
fn poll_override_beats_manual_global() {
    let minutes = effective_poll_minutes(
        &AccountConfig {
            id: 3,
            sync_interval_minutes: Some(15),
            ..Default::default()
        },
        0,
    );
    assert_eq!(minutes, Some(15));
}

/// 禁用 / 删除的账号不进到期表；编辑过的账号从当前时刻重新起算。
#[test]
fn poll_schedule_drops_disabled_and_recomputes_edited() {
    let t0 = Instant::now();
    let mut prev = HashMap::new();
    prev.insert(1u32, t0);
    prev.insert(2u32, t0);
    prev.insert(3u32, t0);

    let before = [
        AccountConfig {
            id: 1,
            sync_interval_minutes: Some(30),
            ..Default::default()
        },
        AccountConfig {
            id: 2,
            sync_interval_minutes: None,
            enabled: false,
            ..Default::default()
        },
        AccountConfig {
            id: 3,
            sync_interval_minutes: None,
            ..Default::default()
        },
    ];
    // 1 改成每 5 分钟；2 被停用；3 保持不变；4 是新增账号。
    let after = [
        AccountConfig {
            id: 1,
            sync_interval_minutes: Some(5),
            ..Default::default()
        },
        AccountConfig {
            id: 2,
            enabled: false,
            ..Default::default()
        },
        AccountConfig {
            id: 3,
            sync_interval_minutes: None,
            ..Default::default()
        },
        AccountConfig {
            id: 4,
            ..Default::default()
        },
    ];
    let now = t0 + Duration::from_secs(60);
    let next = refresh_poll_schedule(&after, &before, &prev, now);
    assert!(!next.contains_key(&2), "停用账号不进到期表");
    assert_eq!(next.get(&1), Some(&now), "改过周期后重新起算");
    assert_eq!(next.get(&3), Some(&t0), "未变的账号沿用原记录");
    assert_eq!(next.get(&4), Some(&now), "新账号从此刻起算");

    // 停用账号对应的旧记录也一并清掉。
    assert_eq!(next.len(), 3);
}

/// 推送与定时同时到达：推送同步完成后本轮完成时间被刷新，定时器不再补一次。
#[test]
fn poll_tick_skips_account_synced_by_push() {
    let t0 = Instant::now();
    let accounts = [poll_account(1, Some(5))];
    let mut last = HashMap::new();
    last.insert(1u32, t0);
    // 5 分钟到点前，推送已经完成一次同步（`AccountSyncFinished` 刷新了时刻）。
    let pushed_at = t0 + Duration::from_secs(120);
    last.insert(1u32, pushed_at);
    assert!(due_poll_accounts(&accounts, &last, t0 + Duration::from_secs(300)).is_empty());
    // 推送那次之后满一个周期才轮到定时轮询。
    assert_eq!(
        due_poll_accounts(&accounts, &last, pushed_at + Duration::from_secs(300)),
        vec![1]
    );
}

/// 两个账号不同频率：各自按时钟到期，互不牵连。
#[test]
fn poll_due_two_accounts_keep_their_own_clock() {
    let accounts = [poll_account(1, Some(1)), poll_account(2, Some(30))];
    let t0 = Instant::now();
    let mut last = HashMap::new();
    last.insert(1u32, t0);
    last.insert(2u32, t0);
    assert_eq!(
        due_poll_accounts(&accounts, &last, t0 + Duration::from_secs(60)),
        vec![1]
    );
    assert_eq!(
        due_poll_accounts(&accounts, &last, t0 + Duration::from_secs(120)),
        vec![1]
    );
    assert_eq!(
        due_poll_accounts(&accounts, &last, t0 + Duration::from_secs(1800)),
        vec![1, 2]
    );
}

/// 同一条判定走账号配置入口：覆盖值、全局间隔与停用状态一起生效。
#[test]
fn poll_due_from_account_configs() {
    let accounts = [
        AccountConfig {
            id: 1,
            sync_interval_minutes: Some(1),
            ..Default::default()
        },
        AccountConfig {
            id: 2,
            sync_interval_minutes: Some(30),
            ..Default::default()
        },
        AccountConfig {
            id: 3,
            sync_interval_minutes: Some(1),
            enabled: false,
            ..Default::default()
        },
        AccountConfig {
            id: 4,
            sync_interval_minutes: Some(0),
            ..Default::default()
        },
    ];
    let t0 = Instant::now();
    let mut last = HashMap::new();
    for id in [1u32, 2, 3, 4] {
        last.insert(id, t0);
    }
    // 停用（3）与仅手动（4）都不入列；1 分钟周期的 1 先到期。
    assert_eq!(
        poll_due_accounts(&accounts, 5, &last, t0 + Duration::from_secs(60)),
        vec![1]
    );
    assert_eq!(
        poll_due_accounts(&accounts, 5, &last, t0 + Duration::from_secs(1800)),
        vec![1, 2]
    );
}

// ---- WP-10-3 正文格式与语法插入 ----

/// 有选区时包裹选区，无选区时用占位文案。
#[test]
fn compose_markup_wraps_selection_or_uses_placeholder() {
    assert_eq!(ComposeMarkup::Bold.wrap("重点"), "**重点**");
    assert_eq!(ComposeMarkup::Bold.wrap(""), "**粗体**");
    assert_eq!(ComposeMarkup::Italic.wrap("斜"), "*斜*");
    assert_eq!(ComposeMarkup::Strike.wrap("删"), "~~删~~");
    assert_eq!(ComposeMarkup::InlineCode.wrap("a=1"), "`a=1`");
    assert_eq!(ComposeMarkup::Link.wrap("官网"), "[官网](https://)");
    assert_eq!(ComposeMarkup::CodeBlock.wrap("x=1"), "```\nx=1\n```");
}

/// 列表 / 引用按行加前缀，空行原样保留；有序列表逐行递增编号。
#[test]
fn compose_markup_prefixes_lines() {
    assert_eq!(ComposeMarkup::BulletList.wrap("a\nb"), "- a\n- b");
    assert_eq!(
        ComposeMarkup::Quote.wrap("一句\n\n两句"),
        "> 一句\n\n> 两句"
    );
    assert_eq!(ComposeMarkup::NumberedList.wrap("甲\n乙"), "1. 甲\n2. 乙");
}

/// 富文本与 Markdown 模式共用语法工具条，HTML 源码与纯文本模式直接编辑正文。
#[test]
fn rich_and_markdown_offer_the_toolbar() {
    assert!(ComposeFormat::Rich.has_format_toolbar());
    assert!(ComposeFormat::Markdown.has_format_toolbar());
    assert!(!ComposeFormat::Html.has_format_toolbar());
    assert!(!ComposeFormat::Plain.has_format_toolbar());
}

/// 格式标识的存入 / 读回是可逆的，未知值退回默认格式。
#[test]
fn compose_format_round_trips_through_storage_string() {
    for format in ComposeFormat::ALL {
        assert_eq!(ComposeFormat::from_str_lossy(format.as_str()), format);
    }
    assert_eq!(ComposeFormat::from_str_lossy(""), ComposeFormat::Rich);
    assert_eq!(ComposeFormat::from_str_lossy("md"), ComposeFormat::Markdown);
}

// ---- WP-10-1 收件人胶囊 ----

/// 裸地址、`Name <addr>` 与半成品显示名三种输入的解析结果。
#[test]
fn recipient_pill_parses_addresses_and_display_names() {
    let bare = RecipientPill::parse("marcus@studio.dev").expect("裸地址应解析成功");
    assert_eq!(bare.label, "marcus@studio.dev");
    assert_eq!(bare.address, "marcus@studio.dev");
    assert!(bare.valid);

    let named = RecipientPill::parse(" 张三 <zhang@exmail.qq.com> ").expect("带显示名应解析成功");
    assert_eq!(named.label, "张三");
    assert_eq!(named.address, "zhang@exmail.qq.com");
    assert!(named.valid);
    assert_eq!(named.to_field_text(), "张三 <zhang@exmail.qq.com>");

    // 只写显示名：成胶囊但标红（valid = false），提示用户补全地址。
    let half = RecipientPill::parse("李四").expect("显示名也应成胶囊");
    assert!(!half.valid);
    assert_eq!(half.label, "李四");
    assert_eq!(half.address, "李四");

    assert!(RecipientPill::parse("   ").is_none());
}

/// 邮箱格式校验的边界值。
#[test]
fn looks_like_address_rejects_malformed_input() {
    assert!(looks_like_address("a@b.co"));
    assert!(looks_like_address("first.last+tag@mail.example.com"));
    assert!(!looks_like_address(""));
    assert!(!looks_like_address("张三"));
    assert!(!looks_like_address("no-at-sign.com"));
    assert!(!looks_like_address("a@b")); // 域名无点
    assert!(!looks_like_address("a@.com")); // 域名以点开头
    assert!(!looks_like_address("a@b.")); // 域名以点结尾
    assert!(!looks_like_address("@b.com")); // 本地段为空
    assert!(!looks_like_address("a b@c.com")); // 含空格
    assert!(!looks_like_address("a@b@c.com")); // 多个 @ 时域名段仍可解析，但本地段含 @
}

/// 发送前收件人字段校验：拦截随便写的非法地址、空必填、混写无效项，放行合法单/多地址。
#[test]
fn validate_recipient_field_value_catches_invalid_and_allows_valid() {
    assert_eq!(
        HylkiApp::validate_recipient_field_value("", "收件人", true),
        Some("请填写收件人邮箱地址".to_string())
    );
    assert_eq!(
        HylkiApp::validate_recipient_field_value("   ", "抄送", false),
        None
    );
    assert!(HylkiApp::validate_recipient_field_value("随便写", "收件人", true).is_some());
    assert!(HylkiApp::validate_recipient_field_value("bad@", "收件人", true).is_some());
    assert!(HylkiApp::validate_recipient_field_value("a..b@example.com", "收件人", true).is_some());
    assert!(HylkiApp::validate_recipient_field_value(
        "Alice <alice@example.com>, 随便写",
        "收件人",
        true
    )
    .is_some());
    assert_eq!(
        HylkiApp::validate_recipient_field_value(
            "张三 <zhang@example.com>；bob@example.com",
            "收件人",
            true
        ),
        None
    );
}

/// WP-10-2：From 身份文本的三种形态（有名字、只有地址、名字为空）。
#[test]
fn format_identity_covers_name_and_address_combinations() {
    assert_eq!(
        format_identity("Marcus Chen", "marcus@studio.dev"),
        "Marcus Chen <marcus@studio.dev>"
    );
    assert_eq!(
        format_identity("", "marcus@studio.dev"),
        "marcus@studio.dev"
    );
    assert_eq!(
        format_identity("  Marcus  ", "  marcus@studio.dev  "),
        "Marcus <marcus@studio.dev>"
    );
    // 地址为空时退化为只显示名字（账号未配置完的中间态）。
    assert_eq!(format_identity("Marcus", ""), "Marcus");
}

/// WP-10-2：Reply-To 允许逗号分隔多个地址，非法项必须被识别出来。
#[test]
fn reply_to_parts_validate_like_recipients() {
    let valid = |raw: &str| -> bool {
        split_recipient_parts(raw)
            .into_iter()
            .filter(|p| !p.trim().is_empty())
            .all(|p| RecipientPill::parse(p.trim()).is_some_and(|pill| pill.valid))
    };
    assert!(valid("reply@example.com"));
    assert!(valid("Support <support@example.com>, ops@example.com"));
    assert!(!valid("not-an-address"));
    assert!(!valid("ok@example.com, broken@"));
}

/// 逗号 / 分号切分：`<>` 内的分隔符不算分隔符，全角符号同样识别。
#[test]
fn split_recipient_parts_respects_angle_brackets() {
    assert_eq!(
        split_recipient_parts("a@x.com, b@y.com"),
        vec!["a@x.com", " b@y.com"]
    );
    // `<>` 内的分隔符不切分（地址本身含逗号的极端情形）。
    assert_eq!(
        split_recipient_parts("Name <a,b@x.com>, k@y.com"),
        vec!["Name <a,b@x.com>", " k@y.com"]
    );
    // 尖括号外的逗号一律视为分隔符：未加引号的显示名 `Doe, John` 无法与
    // 分隔符区分（RFC 5322 要求用 `"Doe, John" <..>`），按分隔符处理。
    assert_eq!(
        split_recipient_parts("Doe, John <j@x.com>"),
        vec!["Doe", " John <j@x.com>"]
    );
    assert_eq!(
        split_recipient_parts("a@x.com；b@y.com，c@z.com"),
        vec!["a@x.com", "b@y.com", "c@z.com"]
    );
    // 末尾分隔符切出一个空段，由调用方按空白丢弃。
    assert_eq!(split_recipient_parts("a@x.com,"), vec!["a@x.com", ""]);
}

/// 胶囊「移到下一个字段」按 To -> Cc -> Bcc -> To 循环。
#[test]
fn compose_address_field_cycles_forward() {
    assert_eq!(ComposeAddressField::To.next(), ComposeAddressField::Cc);
    assert_eq!(ComposeAddressField::Cc.next(), ComposeAddressField::Bcc);
    assert_eq!(ComposeAddressField::Bcc.next(), ComposeAddressField::To);
    assert_eq!(ComposeAddressField::To.index(), 0);
    assert_eq!(ComposeAddressField::Bcc.index(), 2);
}

#[test]
fn split_sender_parses_display_name_and_email() {
    let (name, email) = split_sender("Marcus Chen <marcus@studio.dev>");
    assert_eq!(name, "Marcus Chen");
    assert_eq!(email, "marcus@studio.dev");
    let (name, email) = split_sender("marcus@studio.dev");
    assert_eq!(name, "marcus@studio.dev");
    assert_eq!(email, "");
    let (name, email) = split_sender(" 张三 <zhang@exmail.qq.com> ");
    assert_eq!(name, "张三");
    assert_eq!(email, "zhang@exmail.qq.com");
}

#[test]
fn unified_inbox_constant_stays_zero() {
    assert_eq!(UNIFIED_INBOX_FOLDER_ID, 0);
}

/// 阶段 3：last_view 字符串 ↔ 统一视图映射（未知值回落 None）。
#[test]
fn last_view_strings_map_back_to_views() {
    assert_eq!(
        HylkiApp::current_view_from_last(Some("unified")),
        Some(CurrentView::UnifiedInbox)
    );
    assert_eq!(
        HylkiApp::current_view_from_last(Some("unread")),
        Some(CurrentView::Unread)
    );
    assert_eq!(
        HylkiApp::current_view_from_last(Some("starred")),
        Some(CurrentView::Starred)
    );
    assert_eq!(
        HylkiApp::current_view_from_last(Some("sent")),
        Some(CurrentView::Sent)
    );
    assert_eq!(
        HylkiApp::current_view_from_last(Some("drafts")),
        Some(CurrentView::Drafts)
    );
    assert_eq!(
        HylkiApp::current_view_from_last(Some("archive")),
        Some(CurrentView::Archive)
    );
    assert_eq!(HylkiApp::current_view_from_last(Some("bogus")), None);
    assert_eq!(HylkiApp::current_view_from_last(None), None);
}

#[test]
fn inbox_notification_dedup_filters_by_uid_message_id_remote_id_and_evicts_fifo() {
    use kitemail_mail_core::NewInboxMail;

    let mail = |account_id: u32,
                folder_id: u32,
                message_id: u32,
                uid: u32,
                rfc_message_id: &str,
                remote_id: &str| NewInboxMail {
        account_id,
        folder_id,
        message_id,
        uid,
        rfc_message_id: rfc_message_id.to_string(),
        remote_id: remote_id.to_string(),
        sender: "Alice <alice@example.com>".to_string(),
        subject: "Hello".to_string(),
        date_ts: 1_700_000_000 + i64::from(uid),
    };

    let mut dedup = InboxNotificationDedup::default();

    // 首次到达放行。
    let first = mail(1, 10, 100, 1, "<ABC@Example.COM>", "rem-1");
    assert_eq!(dedup.filter_and_record(vec![first.clone()]).len(), 1);

    // 同 (account_id, folder_id, uid) 重复到达被拦截。
    assert!(dedup.filter_and_record(vec![first]).is_empty());

    // 同 account_id + 相同规范化 rfc_message_id（大小写 / 尖括号差异）但不同 uid 被拦截。
    assert!(dedup
        .filter_and_record(vec![mail(1, 10, 101, 2, "abc@example.com", "rem-2")])
        .is_empty());

    // 不同 account_id 收到相同 rfc_message_id 各自正常通知。
    let other_acc = mail(2, 20, 200, 1, " <abc@example.com> ", "rem-1");
    assert_eq!(dedup.filter_and_record(vec![other_acc]).len(), 1);

    // 空 rfc_message_id 时按 remote_id 或 (account_id, folder_id, uid) 正确去重且不碰撞。
    assert_eq!(
        dedup
            .filter_and_record(vec![
                mail(1, 10, 102, 3, "", "rem-empty-1"),
                mail(1, 10, 103, 4, "   ", "rem-empty-2"),
            ])
            .len(),
        2
    );
    assert!(dedup
        .filter_and_record(vec![mail(1, 10, 104, 5, "", "rem-empty-1")])
        .is_empty());
    assert!(dedup
        .filter_and_record(vec![mail(1, 10, 103, 4, "", "rem-empty-new")])
        .is_empty());

    // remove_account 仅清除指定账号。
    dedup.remove_account(1);
    assert_eq!(
        dedup
            .filter_and_record(vec![mail(1, 10, 100, 1, "<ABC@Example.COM>", "rem-1")])
            .len(),
        1
    );
    assert!(dedup
        .filter_and_record(vec![mail(2, 20, 200, 1, "<ABC@Example.COM>", "rem-1")])
        .is_empty());

    // clear 全清。
    dedup.clear();
    assert_eq!(
        dedup
            .filter_and_record(vec![mail(2, 20, 200, 1, "<ABC@Example.COM>", "rem-1")])
            .len(),
        1
    );

    // 超容量按 FIFO 淘汰旧键（每封纯 UID 邮件占 1 个键，上限 4096）。
    let mut fifo = InboxNotificationDedup::default();
    for uid in 1..=4096 {
        assert_eq!(
            fifo.filter_and_record(vec![mail(1, 10, uid, uid, "", "")])
                .len(),
            1
        );
    }
    assert!(fifo
        .filter_and_record(vec![mail(1, 10, 1, 1, "", "")])
        .is_empty());
    // 插入第 4097 个键会淘汰最早的 uid=1，保留 uid=2。
    assert_eq!(
        fifo.filter_and_record(vec![mail(1, 10, 4097, 4097, "", "")])
            .len(),
        1
    );
    assert!(fifo
        .filter_and_record(vec![mail(1, 10, 2, 2, "", "")])
        .is_empty());
    assert_eq!(
        fifo.filter_and_record(vec![mail(1, 10, 1, 1, "", "")])
            .len(),
        1
    );
}

/// 发信提示音只认 worker 确认投递成功这一终态：撤销、仅落盘排队、投递
/// 失败与已发副本保存失败都不发声（后者与成功事件紧邻，会重复响）。
#[test]
fn send_sound_fires_only_for_confirmed_delivery() {
    assert!(is_delivery_confirmed(&WorkerEvent::DraftSent {
        account_id: 1,
        outbox_id: 2,
        subject: "周报".to_string(),
        pgp_warning: None,
    }));
    assert!(!is_delivery_confirmed(&WorkerEvent::OutboxEnqueued {
        token: 1,
        account_id: 1,
        outbox_id: 2,
        send_at: Some(0),
        scheduled: false,
    }));
    assert!(!is_delivery_confirmed(&WorkerEvent::OutboxUndoResult {
        token: 1,
        account_id: 1,
        outbox_id: 2,
        result: Ok(UndoOutboxOutcome::NotFound),
    }));
    assert!(!is_delivery_confirmed(&WorkerEvent::OutboxDeliveryFailed {
        account_id: 1,
        outbox_id: 2,
        status: kitemail_mail_core::OutboxStatus::Failed,
        subject: "周报".to_string(),
        message: "SMTP 拒绝".to_string(),
    }));
    assert!(!is_delivery_confirmed(&WorkerEvent::SentCopySaveFailed {
        account_id: 1,
        outbox_id: 2,
        subject: "周报".to_string(),
        message: "APPEND 失败".to_string(),
    }));
}

/// 任务四：统一视图历史可用性只统计 `enabled && in_unified` 账号的 INBOX，
/// 与列表、未读数、分页拉取同范围（对齐 worker 端 unified_account_ids）。
#[test]
fn unified_view_has_more_remote_filters_account_scope() {
    let acc_a = AccountConfig {
        id: 1,
        email: "a@qq.com".into(),
        ..Default::default()
    };
    let mut acc_b = AccountConfig {
        id: 2,
        email: "b@qq.com".into(),
        ..Default::default()
    };
    acc_b.in_unified = false;
    let mut acc_c = AccountConfig {
        id: 3,
        email: "c@qq.com".into(),
        ..Default::default()
    };
    acc_c.enabled = false;
    let accounts = vec![acc_a.clone(), acc_b.clone(), acc_c];

    let folder = |id: u32, account_id: u32, more: bool| FolderSummary {
        id,
        account_id,
        name: "收件箱".into(),
        path: "INBOX".into(),
        unread_count: 0,
        total_count: 10,
        has_more_remote: more,
    };
    let mut folders_by_account = BTreeMap::new();
    folders_by_account.insert(1u32, vec![folder(11, 1, false)]);
    folders_by_account.insert(2u32, vec![folder(22, 2, true)]);
    folders_by_account.insert(3u32, vec![folder(33, 3, true)]);

    // 退出统一视图（B）与停用（C）账号的历史不计入统一视图可用性。
    assert!(!unified_view_has_more_remote(
        &accounts,
        &folders_by_account
    ));
    assert!(!account_in_unified_scope(&accounts, 2));
    assert!(!account_in_unified_scope(&accounts, 3));

    folders_by_account.insert(1u32, vec![folder(11, 1, true)]);
    assert!(unified_view_has_more_remote(&accounts, &folders_by_account));

    // 未知账号（本地列表中不存在）按范围外处理。
    assert!(!account_in_unified_scope(&accounts, 99));
}

/// 任务四：批次完成事件驱动的排队节制——同一索引任务最多一个在途批次，
/// 批次按完成事件逐个排队（事件驱动而非循环连发）。
#[test]
fn backfill_drive_state_queues_one_batch_at_a_time() {
    let mut state = BackfillDriveState::default();
    let mut queued = 0usize;
    let drive = |state: &mut BackfillDriveState, queued: &mut usize| {
        if state.should_queue() {
            state.on_batch_queued();
            *queued += 1;
        }
    };

    // 首屏就绪：排第 1 批；在途期间任何再次驱动（FoldersLoaded / 页面刷新）都不排队。
    drive(&mut state, &mut queued);
    drive(&mut state, &mut queued);
    assert_eq!(queued, 1);

    // 批次完成（仍有候选）：清除在途并续排下一批——每个完成事件至多排队一次，
    // 单队列顺序消费保证前台读写信、搜索请求可在批次之间插队。
    state.on_batch_done(true);
    drive(&mut state, &mut queued);
    assert_eq!(queued, 2);
    assert!(state.in_flight);
    drive(&mut state, &mut queued);
    assert_eq!(queued, 2);

    // worker 回无待索引目标：本轮结束，空闲也不再排队。
    state.on_batch_done(false);
    assert!(!state.should_queue());
    drive(&mut state, &mut queued);
    assert_eq!(queued, 2);

    // 账号范围变化（保存 / 启停 / 新文件夹）重新允许探测。
    state.on_scope_refresh();
    drive(&mut state, &mut queued);
    assert_eq!(queued, 3);
    assert!(state.in_flight);
}

#[test]
fn capture_window_geometry_updates_windowed_and_maximized_states() {
    use gpui_kit::{size, Bounds};
    let mut prefs = AppPreferences::default();

    let b1 = Bounds::new(point(px(10.0), px(20.0)), size(px(1400.0), px(860.0)));
    assert!(capture_window_geometry(
        &mut prefs,
        WindowBounds::Windowed(b1)
    ));
    assert_eq!(prefs.window_width, Some(1400.0));
    assert_eq!(prefs.window_height, Some(860.0));
    assert!(!prefs.window_maximized);

    // 相同尺寸再次保存应返回 false。
    assert!(!capture_window_geometry(
        &mut prefs,
        WindowBounds::Windowed(b1)
    ));

    // 最大化状态：更新 window_maximized 且保留 restore bounds。
    assert!(capture_window_geometry(
        &mut prefs,
        WindowBounds::Maximized(b1)
    ));
    assert!(prefs.window_maximized);
    assert_eq!(prefs.window_width, Some(1400.0));
    assert_eq!(prefs.window_height, Some(860.0));

    // 最小化退化尺寸 (0x0) 不应覆盖已记录的有效宽高。
    let degenerate = Bounds::new(point(px(0.0), px(0.0)), size(px(0.0), px(0.0)));
    assert!(!capture_window_geometry(
        &mut prefs,
        WindowBounds::Maximized(degenerate)
    ));
    assert_eq!(prefs.window_width, Some(1400.0));
    assert_eq!(prefs.window_height, Some(860.0));
}

#[test]
fn compute_default_collapsed_cards_keeps_newest_and_current_expanded() {
    let make_tm = |id: u32, unread: bool| kitemail_mail_core::ThreadMessage {
        id,
        rfc_message_id: format!("<{id}@test>"),
        subject: "Test".to_string(),
        sender: "a@test".to_string(),
        recipients: "b@test".to_string(),
        cc: String::new(),
        date_display: "10:00".to_string(),
        date_ts: 0,
        unread,
        body_text: "body".to_string(),
        body_html: None,
        body_loaded: true,
        flagged: false,
        attachments: Vec::new(),
        uid: id,
        folder_path: "INBOX".to_string(),
        receipt: None,
        receipt_answer: None,
        pgp_status: None,
        invite: None,
    };
    let detail = MessageDetail {
        id: 2,
        account_id: 1,
        folder_id: 1,
        folder_path: "INBOX".to_string(),
        uid: 2,
        rfc_message_id: "<2@test>".to_string(),
        sender: "a@test".to_string(),
        recipients: "b@test".to_string(),
        cc: String::new(),
        subject: "Test".to_string(),
        date_display: "10:00".to_string(),
        date_ts: 0,
        body_text: "body".to_string(),
        body_html: None,
        flagged: false,
        attachments: Vec::new(),
        // 降序：4 最新，3 未读，2 当前，1 已读最早。
        thread_messages: vec![
            make_tm(4, false),
            make_tm(3, true),
            make_tm(2, false),
            make_tm(1, false),
        ],
        unsubscribe_url: None,
        unsubscribe_one_click: false,
        auth_results: None,
        receipt: None,
        receipt_answer: None,
        sender_check: None,
        pgp_status: None,
        invite: None,
    };

    let folded_all = compute_default_collapsed_cards(&detail, true, "all_but_newest");
    assert!(folded_all.contains(&1));
    assert!(folded_all.contains(&3));
    assert!(!folded_all.contains(&2));
    assert!(!folded_all.contains(&4));

    // 仅折叠已读模式应保留未读邮件 #3 展开。
    let folded_read = compute_default_collapsed_cards(&detail, true, "read");
    assert!(folded_read.contains(&1));
    assert!(!folded_read.contains(&3));
    assert!(!folded_read.contains(&2));
    assert!(!folded_read.contains(&4));

    let unfolded = compute_default_collapsed_cards(&detail, true, "never");
    assert!(unfolded.is_empty());
}

#[test]
fn append_signature_inserts_standard_separator() {
    assert_eq!(append_signature("hello", ""), "hello");
    assert_eq!(append_signature("hello", "   \n "), "hello");
    assert_eq!(
        append_signature("", "张三\n研发部"),
        "\n\n-- \n张三\n研发部"
    );
    assert_eq!(
        append_signature("\n\n--- 原始邮件 ---\n正文\n", "Best,\nAlice  "),
        "\n\n--- 原始邮件 ---\n正文\n\n-- \nBest,\nAlice"
    );
    assert_eq!(
        append_signature_with_dashes("", "Alice", false, false, ComposeFormat::Rich),
        "\n\nAlice"
    );
    let above = insert_signature_with_quote(
        "\n\n--- 引用 ---\n原文",
        "Alice",
        false,
        true,
        true,
        ComposeFormat::Rich,
    );
    assert!(above.starts_with("\n\n-- \nAlice\n\n--- 引用 ---"));
    let below = insert_signature_with_quote(
        "\n\n--- 引用 ---\n原文",
        "Alice",
        false,
        false,
        false,
        ComposeFormat::Rich,
    );
    assert!(below.ends_with("--- 引用 ---\n原文\n\nAlice"));
}

/// HTML 签名在 HTML 正文里保留真实标签；在富文本 / 纯文本正文里先转成
/// 对应表示，不能把标签当文字发出去。
#[test]
fn html_signature_follows_the_body_format() {
    assert_eq!(
        append_signature_with_dashes(
            "<p>hi</p>",
            "<p><b>Ada</b></p>",
            true,
            true,
            ComposeFormat::Html,
        ),
        "<p>hi</p>\n\n<div class=\"kitemail-sig\"><br>-- <br><p><b>Ada</b></p></div>"
    );

    let rich =
        append_signature_with_dashes("", "<p><b>Ada</b></p>", true, true, ComposeFormat::Rich);
    assert!(rich.contains("**Ada**"), "{rich}");
    assert!(!rich.contains("<p>"), "{rich}");

    let plain =
        append_signature_with_dashes("", "<p><b>Ada</b></p>", true, false, ComposeFormat::Plain);
    assert_eq!(plain.trim(), "Ada");
}

#[test]
fn has_unsaved_compose_content_detects_any_non_empty_field_or_attachment() {
    assert!(!has_unsaved_compose_content("", " ", "", "\n", "  ", 0));
    assert!(has_unsaved_compose_content("a@b.com", "", "", "", "", 0));
    assert!(has_unsaved_compose_content("", "", "", "主题", "", 0));
    assert!(has_unsaved_compose_content("", "", "", "", "正文", 0));
    assert!(has_unsaved_compose_content("", "", "", "", "", 1));
}

#[test]
fn contact_autocomplete_filters_limits_dedupes_and_applies() {
    let contacts = vec![
        KnownContact {
            name: "林晓明".to_string(),
            email: "xiaoming@example.com".to_string(),
            message_count: 10,
            ..KnownContact::default()
        },
        KnownContact {
            name: "陈思远".to_string(),
            email: "siyuan@example.org".to_string(),
            message_count: 8,
            ..KnownContact::default()
        },
        KnownContact {
            name: String::new(),
            email: "alice@example.com".to_string(),
            message_count: 6,
            ..KnownContact::default()
        },
        KnownContact {
            name: "Bob".to_string(),
            email: "bob@example.com".to_string(),
            message_count: 5,
            ..KnownContact::default()
        },
        KnownContact {
            name: "Carol".to_string(),
            email: "carol@example.com".to_string(),
            message_count: 4,
            ..KnownContact::default()
        },
        KnownContact {
            name: "Dave".to_string(),
            email: "dave@example.com".to_string(),
            message_count: 3,
            ..KnownContact::default()
        },
        KnownContact {
            name: "Eve".to_string(),
            email: "eve@example.com".to_string(),
            message_count: 2,
            ..KnownContact::default()
        },
    ];

    // 空输入不弹建议
    assert!(filter_contact_suggestions("", &contacts, 5).is_empty());
    assert!(filter_contact_suggestions("xiaoming@example.com, ", &contacts, 5).is_empty());

    // 最多返回 5 条
    let many = filter_contact_suggestions("example", &contacts, 5);
    assert_eq!(many.len(), 5);

    // 排除前面已经填过的联系人
    let after_first =
        filter_contact_suggestions("林晓明 <xiaoming@example.com>, xiao", &contacts, 5);
    assert!(after_first.is_empty());

    // 中文姓名匹配 + 补全追加逗号
    let matched = filter_contact_suggestions("思远", &contacts, 5);
    assert_eq!(matched.len(), 1);
    assert_eq!(
        apply_contact_completion("林晓明 <xiaoming@example.com>, 思远", matched[0]),
        "林晓明 <xiaoming@example.com>, 陈思远 <siyuan@example.org>, "
    );

    // 无姓名联系人直接补全邮箱并追加逗号
    assert_eq!(
        apply_contact_completion("ali", &contacts[2]),
        "alice@example.com, "
    );
}

#[test]
fn next_autocomplete_index_cycles_and_handles_empty() {
    assert_eq!(next_autocomplete_index(None, 0, 1), None);
    assert_eq!(next_autocomplete_index(Some(0), 0, -1), None);

    // 未选中时按 ↓ 选首项，按 ↑ 选末项
    assert_eq!(next_autocomplete_index(None, 3, 1), Some(0));
    assert_eq!(next_autocomplete_index(None, 3, -1), Some(2));

    // 已选中时上下循环移动
    assert_eq!(next_autocomplete_index(Some(0), 3, 1), Some(1));
    assert_eq!(next_autocomplete_index(Some(2), 3, 1), Some(0));
    assert_eq!(next_autocomplete_index(Some(0), 3, -1), Some(2));
    assert_eq!(next_autocomplete_index(Some(2), 3, -1), Some(1));

    // 越界索引被安全夹紧
    assert_eq!(next_autocomplete_index(Some(9), 3, 0), Some(2));
    assert_eq!(next_autocomplete_index(Some(9), 3, -1), Some(1));
}

#[test]
fn next_adjacent_index_respects_bounds() {
    assert_eq!(next_adjacent_index(None, 0, 1), None);
    assert_eq!(next_adjacent_index(None, 3, 1), Some(0));
    assert_eq!(next_adjacent_index(None, 3, -1), Some(2));
    assert_eq!(next_adjacent_index(Some(0), 3, 1), Some(1));
    assert_eq!(next_adjacent_index(Some(0), 3, -1), None);
    assert_eq!(next_adjacent_index(Some(2), 3, 1), None);
    assert_eq!(next_adjacent_index(Some(2), 3, -1), Some(1));
}

/// F-2：删除 / 归档后自动推进的目标下标（优先后一封，末尾则上一封，单封不推进）。
#[test]
fn next_index_after_removal_advances_to_neighbor() {
    assert_eq!(next_index_after_removal(0, 0), None);
    assert_eq!(next_index_after_removal(0, 1), None);
    assert_eq!(next_index_after_removal(0, 2), Some(1));
    assert_eq!(next_index_after_removal(1, 2), Some(0));
    assert_eq!(next_index_after_removal(2, 5), Some(3));
    assert_eq!(next_index_after_removal(4, 5), Some(3));
}

/// F-1：单键动作共用守卫（Mail 阅读态 + 无浮层 + 非文本输入 + 偏好开关）。
#[test]
fn single_key_guard_requires_mail_reader_no_modal_and_pref() {
    let ok = |text_input_focused, single_key_enabled| {
        single_key_guard_allows(
            ActiveModal::None,
            MainContentView::Mail,
            RightPaneMode::Reader,
            text_input_focused,
            single_key_enabled,
        )
    };
    // 成功路径：阅读态、无浮层、无输入焦点、开关开启。
    assert!(ok(false, true));
    // 关闭单键偏好后不生效。
    assert!(!ok(false, false));
    // 文本输入聚焦（搜索框 / 写信输入）时不生效。
    assert!(!ok(true, true));
    // 浮层打开 / 非阅读态 / 非邮件视图均不生效。
    assert!(!single_key_guard_allows(
        ActiveModal::Shortcuts,
        MainContentView::Mail,
        RightPaneMode::Reader,
        false,
        true
    ));
    assert!(!single_key_guard_allows(
        ActiveModal::None,
        MainContentView::Mail,
        RightPaneMode::Compose,
        false,
        true
    ));
    assert!(!single_key_guard_allows(
        ActiveModal::None,
        MainContentView::Contacts,
        RightPaneMode::Reader,
        false,
        true
    ));
}

/// B-2：Trash / Junk 文件夹判定（对齐 cache.rs 匹配规则）。
#[test]
fn trash_or_junk_folder_detection_matches_cache_rules() {
    assert!(is_trash_or_junk_folder("已删除", "INBOX/Trash"));
    assert!(is_trash_or_junk_folder("", "Deleted Messages"));
    assert!(is_trash_or_junk_folder("垃圾邮件", "Junk"));
    assert!(is_trash_or_junk_folder("", "spam"));
    // 普通文件夹不误判。
    assert!(!is_trash_or_junk_folder("收件箱", "INBOX"));
    assert!(!is_trash_or_junk_folder("已发送", "Sent"));
    assert!(!is_trash_or_junk_folder("归档", "Archive"));
}

/// L-6：阅读器位置枚举与偏好字符串互转（未知值返回 None，加载侧回落 Right）。
#[test]
fn reader_position_key_roundtrip() {
    assert_eq!(ReaderPosition::default(), ReaderPosition::Right);
    for (key, expected) in [
        ("right", ReaderPosition::Right),
        ("below", ReaderPosition::Below),
        ("off", ReaderPosition::Hidden),
    ] {
        assert_eq!(ReaderPosition::from_key(key), Some(expected));
        assert_eq!(expected.key(), key);
    }
    // 未知 / 旧值不解析成功（加载端 unwrap_or_default 回落 Right）。
    assert_eq!(ReaderPosition::from_key("under"), None);
    assert_eq!(ReaderPosition::from_key(""), None);
    assert_eq!(ReaderPosition::from_key("true"), None);
}

/// L-2：单行表格模式迟滞阈值（进入 ≥600，退出 <560，区间内保持原状态）。
#[test]
fn list_wide_hysteresis_matches_original_thresholds() {
    // 未进入宽模式：≥600 才进入。
    assert!(!list_wide_next(false, 559.0));
    assert!(!list_wide_next(false, 599.0));
    assert!(list_wide_next(false, 600.0));
    assert!(list_wide_next(false, 900.0));
    // 已进入宽模式：<560 才退出，560~599 区间保持。
    assert!(list_wide_next(true, 600.0));
    assert!(list_wide_next(true, 560.0));
    assert!(list_wide_next(true, 599.0));
    assert!(!list_wide_next(true, 559.0));
}

/// P3：半屏自动窄轨断点（对齐 Linux adw::Breakpoint MaxWidth 1094px：
/// ≤1094 进入窄轨，>1094 还原宽栏，无迟滞）。
#[test]
fn auto_rail_breakpoint_matches_linux_semantics() {
    // 半屏 1920/2 与验收边界：1094 及以下进入窄轨。
    assert!(auto_rail_next(960.0));
    assert!(auto_rail_next(1093.0));
    assert!(auto_rail_next(1094.0));
    // 1095 起恢复宽栏。
    assert!(!auto_rail_next(1095.0));
    assert!(!auto_rail_next(1280.0));
    assert!(!auto_rail_next(1440.0));
}

/// P3：浮层侧栏宽度夹取（沿用手动宽度偏好，上限再夹到窄轨右侧剩余空间）。
#[test]
fn peek_sidebar_width_clamps_to_preference_and_viewport() {
    // 常规半屏窗口：夹取到偏好宽度区间 180~280。
    assert_eq!(peek_sidebar_width(240.0, 1094.0), 240.0);
    assert_eq!(peek_sidebar_width(120.0, 1094.0), 180.0);
    assert_eq!(peek_sidebar_width(400.0, 1094.0), 280.0);
    // 极窄窗口：不超过窄轨右侧剩余空间，且不为负。
    assert_eq!(peek_sidebar_width(280.0, 700.0), 280.0);
    assert_eq!(peek_sidebar_width(280.0, 200.0), 120.0);
    assert_eq!(peek_sidebar_width(280.0, 60.0), 0.0);
}

#[test]
fn clamp_sidebar_unified_height_respects_min_and_lower_reserve() {
    // 常规容器高度：container_top = 100.0, container_height = 500.0
    assert_eq!(clamp_sidebar_unified_height(320.0, 100.0, 500.0), 220.0);
    // 拖到上方越界：钳制到 SIDEBAR_UNIFIED_MIN_HEIGHT (72.0)
    assert_eq!(
        clamp_sidebar_unified_height(120.0, 100.0, 500.0),
        SIDEBAR_UNIFIED_MIN_HEIGHT
    );
    assert_eq!(
        clamp_sidebar_unified_height(50.0, 100.0, 500.0),
        SIDEBAR_UNIFIED_MIN_HEIGHT
    );
    // 拖到下方越界：下半区保底 SIDEBAR_LOWER_MIN_HEIGHT (96.0)
    assert_eq!(
        clamp_sidebar_unified_height(580.0, 100.0, 500.0),
        500.0 - SIDEBAR_LOWER_MIN_HEIGHT
    );
    assert_eq!(
        clamp_sidebar_unified_height(700.0, 100.0, 500.0),
        500.0 - SIDEBAR_LOWER_MIN_HEIGHT
    );
    // 极矮容器（120.0 < 72.0 + 96.0）：上限退化为 SIDEBAR_UNIFIED_MIN_HEIGHT，不发生 panic
    assert_eq!(
        clamp_sidebar_unified_height(250.0, 100.0, 120.0),
        SIDEBAR_UNIFIED_MIN_HEIGHT
    );
}

/// L-2：布局常量自洽（侧栏范围、列表 / 阅读器最小值与顶栏收纳阈值关系）。
#[test]
fn layout_constants_are_self_consistent() {
    const {
        assert!(SIDEBAR_MIN_WIDTH < sidebar::SIDEBAR_WIDTH);
        assert!(sidebar::SIDEBAR_WIDTH < SIDEBAR_MAX_WIDTH);
        assert!(LIST_MIN_WIDTH < message_list::LIST_WIDTH);
        assert!(LIST_WIDE_OFF < LIST_WIDE_ON);
        // 第 10 项：折叠阈值改由阅读器窗格宽度（减掉左栏与列表）与配置按钮数
        // 共同决定，见 ui/reader_toolbar.rs 的 fold_threshold / pane_width 单测。
        assert!(BELOW_LIST_MIN_HEIGHT >= BELOW_PANE_MIN_HEIGHT);
    }
}

/// B-6：已发送文件夹判定（对齐 cache.rs SENT_FOLDER_MATCH）。
#[test]
fn sent_folder_detection_matches_cache_rules() {
    assert!(is_sent_folder("已发送", "INBOX/Sent"));
    assert!(is_sent_folder("", "Sent Messages"));
    assert!(is_sent_folder("", "sentitems"));
    assert!(!is_sent_folder("收件箱", "INBOX"));
    assert!(!is_sent_folder("垃圾邮件", "Junk"));
}

/// B-2：演示模式合成 .eml 包含基本信头与正文。
#[test]
fn compose_demo_eml_includes_headers_and_body() {
    let detail = MessageDetail {
        id: 7,
        account_id: 1,
        folder_id: 1,
        folder_path: "INBOX".to_string(),
        uid: 7,
        rfc_message_id: "<demo-7@hylki.example>".to_string(),
        sender: "林晓明 <xiaoming@example.com>".to_string(),
        recipients: "demo@hylki.example".to_string(),
        cc: "陈思远 <siyuan@example.org>".to_string(),
        subject: "周报".to_string(),
        date_display: "11-21 09:30".to_string(),
        date_ts: 0,
        body_text: "正文第一行".to_string(),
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
        pgp_status: None,
        invite: None,
    };
    let bytes = compose_demo_eml(&detail);
    let text = String::from_utf8(bytes).unwrap();
    assert!(text.starts_with("From: 林晓明 <xiaoming@example.com>\r\n"));
    assert!(text.contains("To: demo@hylki.example\r\n"));
    assert!(text.contains("Subject: 周报\r\n"));
    assert!(text.contains("Message-ID: <demo-7@hylki.example>\r\n"));
    assert!(text.contains("\r\n\r\n正文第一行"));
}

#[test]
fn compose_session_and_split_preferences_respect_detached_and_reply_inline() {
    assert!(compose_session_active(RightPaneMode::Compose, false));
    assert!(compose_session_active(RightPaneMode::Reader, true));
    assert!(!compose_session_active(RightPaneMode::Reader, false));
    assert!(!compose_session_active(RightPaneMode::Welcome, false));

    // 新建邮件关闭内联（compose_inline=false）但回复内联开启（reply_inline=true）时仍应启用分屏。
    assert!(should_use_compose_split(true, true, true));
    assert!(!should_use_compose_split(true, false, true));
    assert!(!should_use_compose_split(false, true, true));
    assert!(!should_use_compose_split(true, true, false));
}

#[test]
fn popout_readiness_and_main_reader_update_rules_work() {
    // 仅当不是占位详情、未在加载中且 ID 匹配时才允许直接用 selected_message 弹窗。
    assert!(is_selected_message_ready_for_popout(
        Some(42),
        42,
        None,
        false
    ));
    assert!(!is_selected_message_ready_for_popout(
        Some(42),
        42,
        None,
        true
    ));
    assert!(!is_selected_message_ready_for_popout(
        Some(42),
        42,
        Some(42),
        false
    ));
    assert!(!is_selected_message_ready_for_popout(
        Some(10),
        42,
        None,
        false
    ));
    assert!(!is_selected_message_ready_for_popout(None, 42, None, false));

    // 右键独立打开其他邮件：不改变主窗口当前邮件。
    assert!(!should_update_main_reader_on_body_loaded(
        20,
        None,
        true,
        Some(10)
    ));
    // 主窗口正在加载 10 时，独立弹出 20 返回不应更新主窗口。
    assert!(!should_update_main_reader_on_body_loaded(
        20,
        Some(10),
        true,
        Some(10)
    ));
    // 双击打开 10 且主窗口也在等待 10：主窗口同步更新。
    assert!(should_update_main_reader_on_body_loaded(
        10,
        Some(10),
        true,
        Some(10)
    ));
    // 主窗口无在途选中请求时，会话内卡片手动「加载完整正文」仍正常更新主窗口。
    assert!(should_update_main_reader_on_body_loaded(
        11,
        None,
        false,
        Some(10)
    ));
}

#[test]
fn popout_cascade_offset_wraps_every_eight_windows() {
    assert_eq!(popout_cascade_offset(0), 0.0);
    assert_eq!(popout_cascade_offset(1), 28.0);
    assert_eq!(popout_cascade_offset(7), 196.0);
    assert_eq!(popout_cascade_offset(8), 0.0);
}

#[test]
fn folder_selection_removed_only_fires_for_owning_account_missing_folder() {
    let mk = |id: u32, path: &str| FolderSummary {
        id,
        account_id: 1,
        name: path.into(),
        path: path.into(),
        unread_count: 0,
        total_count: 0,
        has_more_remote: false,
    };
    let old = vec![mk(11, "INBOX"), mk(12, "Trash")];
    let after_delete = vec![mk(11, "INBOX")];
    assert!(folder_selection_removed(
        CurrentView::AccountFolder,
        12,
        Some(&old),
        &after_delete
    ));
    assert!(!folder_selection_removed(
        CurrentView::AccountFolder,
        11,
        Some(&old),
        &after_delete
    ));
    assert!(!folder_selection_removed(
        CurrentView::AccountFolder,
        99,
        Some(&old),
        &after_delete
    ));
    assert!(!folder_selection_removed(
        CurrentView::AccountFolder,
        12,
        None,
        &after_delete
    ));
    assert!(!folder_selection_removed(
        CurrentView::UnifiedInbox,
        12,
        Some(&old),
        &after_delete
    ));
}

#[test]
fn inbox_folder_detection_handles_imap_and_graph_names() {
    assert!(is_inbox_folder("收件箱", "INBOX"));
    assert!(is_inbox_folder("", "inbox"));
    assert!(is_inbox_folder("Inbox", "custom-graph-id"));
    assert!(is_inbox_folder("收件箱", "AAMkGraphInboxId"));
    assert!(!is_inbox_folder("已发送", "Sent"));
    assert!(!is_inbox_folder("已删除", "Trash"));
    assert!(!is_inbox_folder("Sub", "INBOX/Sub"));
}

#[test]
fn same_folder_unread_thread_targets_filters_self_read_and_other_folders() {
    let mk_thread_msg =
        |id: u32, uid: u32, folder_path: &str, unread: bool| kitemail_mail_core::ThreadMessage {
            id,
            rfc_message_id: format!("<m-{id}@example.com>"),
            subject: "项目讨论".to_string(),
            sender: "alice@example.com".to_string(),
            recipients: "me@example.com".to_string(),
            cc: String::new(),
            date_ts: i64::from(id) * 100,
            date_display: "10:00".to_string(),
            body_text: String::new(),
            body_html: None,
            body_loaded: false,
            unread,
            flagged: false,
            attachments: Vec::new(),
            uid,
            folder_path: folder_path.to_string(),
            receipt: None,
            receipt_answer: None,
            pgp_status: None,
            invite: None,
        };
    let detail = MessageDetail {
        id: 30,
        account_id: 1,
        folder_id: 1,
        folder_path: "INBOX".to_string(),
        uid: 300,
        rfc_message_id: "<m-30@example.com>".to_string(),
        sender: "alice@example.com".to_string(),
        recipients: "me@example.com".to_string(),
        cc: String::new(),
        subject: "Re: 项目讨论".to_string(),
        date_ts: 3000,
        date_display: "12:00".to_string(),
        body_text: "body".to_string(),
        body_html: None,
        flagged: false,
        attachments: Vec::new(),
        thread_messages: vec![
            mk_thread_msg(30, 300, "INBOX", true),
            mk_thread_msg(10, 100, "INBOX", true),
            mk_thread_msg(11, 101, "inbox", true),
            mk_thread_msg(12, 102, "INBOX", false),
            mk_thread_msg(20, 200, "Sent", true),
            mk_thread_msg(21, 201, "Archive", true),
        ],
        unsubscribe_url: None,
        unsubscribe_one_click: false,
        auth_results: None,
        receipt: None,
        receipt_answer: None,
        sender_check: None,
        pgp_status: None,
        invite: None,
    };
    let targets = collect_same_folder_unread_thread_targets(&detail);
    assert_eq!(
        targets,
        vec![
            (10, 100, "INBOX".to_string()),
            (11, 101, "inbox".to_string()),
        ]
    );
}

#[test]
fn resolve_selected_list_index_falls_back_to_collapsed_thread_head() {
    let mk_summary = |id: u32, thread_count: u32| MessageSummary {
        id,
        account_id: 1,
        folder_id: 1,
        folder_path: "INBOX".to_string(),
        uid: id,
        sender: "alice@example.com".to_string(),
        subject: "主题".to_string(),
        preview: String::new(),
        date_ts: i64::from(id),
        date_display: "10:00".to_string(),
        unread: false,
        flagged: false,
        has_attachment: false,
        recipients: String::new(),
        thread_count,
        importance: 0,
        tags: Vec::new(),
        answered: false,
        forwarded: false,
        snoozed_until_ts: 0,
    };
    let mk_card = |id: u32| kitemail_mail_core::ThreadMessage {
        id,
        rfc_message_id: String::new(),
        subject: "主题".to_string(),
        sender: "alice@example.com".to_string(),
        recipients: String::new(),
        cc: String::new(),
        date_ts: i64::from(id),
        date_display: "10:00".to_string(),
        body_text: String::new(),
        body_html: None,
        body_loaded: false,
        unread: false,
        flagged: false,
        attachments: Vec::new(),
        uid: id,
        folder_path: "INBOX".to_string(),
        receipt: None,
        receipt_answer: None,
        pgp_status: None,
        invite: None,
    };
    let items = vec![mk_summary(100, 1), mk_summary(200, 3), mk_summary(300, 1)];
    let selected_old_card = MessageDetail {
        id: 150,
        account_id: 1,
        folder_id: 1,
        folder_path: "INBOX".to_string(),
        uid: 150,
        rfc_message_id: String::new(),
        sender: "alice@example.com".to_string(),
        recipients: String::new(),
        cc: String::new(),
        subject: "主题".to_string(),
        date_ts: 150,
        date_display: "10:00".to_string(),
        body_text: String::new(),
        body_html: None,
        flagged: false,
        attachments: Vec::new(),
        thread_messages: vec![mk_card(200), mk_card(150), mk_card(120)],
        unsubscribe_url: None,
        unsubscribe_one_click: false,
        auth_results: None,
        receipt: None,
        receipt_answer: None,
        sender_check: None,
        pgp_status: None,
        invite: None,
    };
    let selected_direct = MessageDetail {
        id: 300,
        ..selected_old_card.clone()
    };

    assert_eq!(
        resolve_selected_list_index(&items, &selected_direct, |id| id == 200),
        Some(2)
    );
    assert_eq!(
        resolve_selected_list_index(&items, &selected_old_card, |id| id == 200),
        Some(1)
    );
    assert_eq!(
        resolve_selected_list_index(&items, &selected_old_card, |_| false),
        None
    );
}

#[test]
fn send_toast_model_supports_multi_token_and_prioritizes_failed_recovery() {
    let mk_pending = |token: u64, outbox_id: Option<u32>, subject: &str| PendingSend {
        token,
        account_id: 1,
        draft: ComposeDraft {
            to: "a@example.com".to_string(),
            cc: String::new(),
            bcc: String::new(),
            subject: subject.to_string(),
            body: "hi".to_string(),
            in_reply_to: String::new(),
            from_addr: String::new(),
            reply_to: String::new(),
            body_format: "plain".to_string(),
            body_html: None,
            attachment_paths: Vec::new(),
        },
        local_draft_id: None,
        total_delay_secs: 5,
        deadline_utc_secs: Some(1_700_000_005),
        scheduled_at: None,
        origin: SendOrigin::MainWindow,
        outbox_id,
        undo_requested: false,
        commit_requested: false,
        sending_now: false,
        inline_images: Vec::new(),
        enqueue_failed: None,
    };

    // 连续两封进入倒计时：主 Toast 显示最新一封，附加等待计数为 1 且指向第一封 outbox_id。
    let list = vec![
        mk_pending(1, Some(10), "第一封"),
        mk_pending(2, Some(11), "第二封"),
    ];
    let outbox = BTreeMap::new();
    let vm = build_send_toast_model(&list, &outbox, false).expect("toast model");
    assert_eq!(vm.token, 2);
    assert_eq!(vm.extra_waiting_count, 1);
    assert_eq!(vm.first_extra_target, Some((1, 10)));
    assert!(matches!(vm.stage, SendToastStage::Countdown { .. }));

    // 回执尚未到达时处于 Saving { cancellable: true }。
    let pending_receipt = vec![mk_pending(3, None, "待落盘")];
    let vm_saving = build_send_toast_model(&pending_receipt, &outbox, false).expect("saving");
    assert!(matches!(
        vm_saving.stage,
        SendToastStage::Saving { cancellable: true }
    ));

    // 入队失败（无草稿兜底）时优先展示恢复入口。
    let mut failed = mk_pending(4, None, "失败邮件");
    failed.enqueue_failed = Some(SharedString::from("磁盘只读"));
    let mixed = vec![failed, mk_pending(5, Some(12), "正常倒计时")];
    let vm_fail = build_send_toast_model(&mixed, &outbox, false).expect("recovery");
    assert_eq!(vm_fail.token, 4);
    assert!(matches!(
        vm_fail.stage,
        SendToastStage::EnqueueFailedNeedsRecovery { .. }
    ));
}

#[test]
fn persistent_worker_status_filters_one_off_completions() {
    assert!(HylkiApp::is_persistent_worker_status(
        "[a@b.com] 正在同步文件夹与邮件头..."
    ));
    assert!(HylkiApp::is_persistent_worker_status(
        "IMAP 连接已断开，准备重连"
    ));
    assert!(!HylkiApp::is_persistent_worker_status(
        "已创建文件夹「Work」"
    ));
    assert!(!HylkiApp::is_persistent_worker_status("正文缓存已清理"));
    assert!(!HylkiApp::is_persistent_worker_status(
        "[a@b.com] 已撤销：邮件已移回原文件夹"
    ));
}

#[test]
fn settings_toast_queue_isolates_and_clears_independently_from_main() {
    let mut main_q = WindowToastQueue::default();
    let mut settings_q = WindowToastQueue::default();
    main_q.push_transient("main-only", ToastKind::Info, "主窗提示", None);
    settings_q.push_transient(
        "clear-body-cache",
        ToastKind::Info,
        "正在清理正文缓存...",
        None,
    );

    assert_eq!(main_q.visible().len(), 1);
    assert_eq!(settings_q.visible().len(), 1);
    assert_eq!(settings_q.visible()[0].key, "clear-body-cache");

    settings_q = WindowToastQueue::default();
    assert!(settings_q.visible().is_empty());
    assert_eq!(main_q.visible().len(), 1);
}

#[test]
fn overlay_webview_clearance_is_zero_when_idle_and_scales_when_visible() {
    assert_eq!(
        compute_overlay_webview_clearance(100, false, false, &[]),
        0.0
    );
    let one_toast = compute_overlay_webview_clearance(100, false, false, &[false]);
    let with_status = compute_overlay_webview_clearance(100, true, false, &[false]);
    let scaled = compute_overlay_webview_clearance(150, false, true, &[true]);
    assert!(one_toast > 60.0);
    assert!(with_status > one_toast);
    assert!(scaled > with_status);
}

#[test]
fn parse_update_notes_keeps_full_content_without_truncation() {
    let mut long_notes = String::from(
        "Hylki for Windows 架构升级\r\n\r\n### 存储架构与目录管理\r\n\r\n- **分账号分库存储**：每个账号独立目录，",
    );
    let tail_marker = "末尾校验条目：完整保留，不被 280 字符截断。";
    for i in 0..20 {
        long_notes.push_str(&format!(
            "\n- **条目 {i}**：包含 `hylki.exe` 与更多更新细节说明。"
        ));
    }
    long_notes.push_str("\n\n");
    long_notes.push_str(tail_marker);

    let blocks = parse_update_notes(&long_notes).expect("non-empty notes");
    assert!(matches!(
        &blocks[0],
        UpdateNoteBlock::Paragraph(s) if s == "Hylki for Windows 架构升级"
    ));
    assert!(matches!(
        &blocks[1],
        UpdateNoteBlock::Heading(s) if s == "存储架构与目录管理"
    ));
    assert!(matches!(
        &blocks[2],
        UpdateNoteBlock::Bullet(s) if s == "分账号分库存储：每个账号独立目录，"
    ));
    assert!(matches!(
        blocks.last(),
        Some(UpdateNoteBlock::Paragraph(s)) if s == tail_marker
    ));
    assert!(blocks.iter().any(|b| matches!(
        b,
        UpdateNoteBlock::Bullet(s) if s == "条目 19：包含 hylki.exe 与更多更新细节说明。"
    )));
}

#[test]
fn parse_update_notes_returns_none_for_blank_input() {
    assert!(parse_update_notes("").is_none());
    assert!(parse_update_notes("  \r\n\t  ").is_none());
}

#[test]
fn folder_matches_current_view_covers_unified_and_custom_special_folders() {
    let special = config::SpecialFoldersConfig {
        sent: "Custom/Outbox".to_string(),
        trash: "Custom/Bin".to_string(),
        junk: "Custom/Spam".to_string(),
        archive: "Custom/Vault".to_string(),
        ..Default::default()
    };

    // 统一视图精确按角色匹配（含自定义特殊文件夹）。
    assert!(folder_matches_current_view(
        CurrentView::Sent,
        0,
        10,
        "Outbox",
        "custom/outbox",
        Some(&special),
    ));
    assert!(folder_matches_current_view(
        CurrentView::Sent,
        0,
        11,
        "已发送",
        "Sent",
        None,
    ));
    assert!(folder_matches_current_view(
        CurrentView::Trash,
        0,
        12,
        "Bin",
        "Custom/Bin",
        Some(&special),
    ));
    // Trash 与 Junk 互不串台。
    assert!(!folder_matches_current_view(
        CurrentView::Trash,
        0,
        13,
        "垃圾邮件",
        "Junk",
        Some(&special),
    ));
    assert!(folder_matches_current_view(
        CurrentView::Junk,
        0,
        13,
        "Spam",
        "Custom/Spam",
        Some(&special),
    ));
    assert!(!folder_matches_current_view(
        CurrentView::Junk,
        0,
        12,
        "已删除",
        "Trash",
        Some(&special),
    ));
    assert!(folder_matches_current_view(
        CurrentView::Archive,
        0,
        14,
        "Vault",
        "Custom/Vault",
        Some(&special),
    ));
    assert!(folder_matches_current_view(
        CurrentView::UnifiedInbox,
        0,
        15,
        "收件箱",
        "INBOX",
        None,
    ));
    assert!(folder_matches_current_view(
        CurrentView::Unread,
        0,
        15,
        "INBOX",
        "INBOX",
        None,
    ));

    // Drafts / Starred / Snoozed 不由文件夹同步事件刷新。
    assert!(!folder_matches_current_view(
        CurrentView::Drafts,
        0,
        16,
        "草稿箱",
        "Drafts",
        None,
    ));
    assert!(!folder_matches_current_view(
        CurrentView::Starred,
        0,
        15,
        "INBOX",
        "INBOX",
        None,
    ));
    assert!(!folder_matches_current_view(
        CurrentView::Snoozed,
        0,
        15,
        "INBOX",
        "INBOX",
        None,
    ));

    // AccountFolder 按 folder_id 精确匹配。
    assert!(folder_matches_current_view(
        CurrentView::AccountFolder,
        42,
        42,
        "Work",
        "Work",
        None,
    ));
    assert!(!folder_matches_current_view(
        CurrentView::AccountFolder,
        42,
        43,
        "Work",
        "Work",
        None,
    ));
}

fn mdn_facts() -> kitemail_mail_core::receipt::ReceiptFacts {
    kitemail_mail_core::receipt::ReceiptFacts {
        policy: kitemail_mail_core::receipt::ReceiptPolicy::Always,
        card_visible: true,
        self_addressed: true,
        ..Default::default()
    }
}

/// 卡片状态映射：询问 / 重试 / 不显示三种结果互斥。
#[test]
fn receipt_card_state_maps_ask_retry_and_suppress() {
    use kitemail_mail_core::receipt::{ReceiptAction, ReceiptAnswer};
    let state = receipt_card_state(ReceiptAction::Ask, None, mdn_facts(), true);
    assert!(state.ask && !state.retry && state.visible());

    // 折叠卡片和隐藏的阅读器不显示任何回执 UI。
    let state = receipt_card_state(ReceiptAction::Ask, None, mdn_facts(), false);
    assert!(!state.visible());

    // 上次投递未确认：只给重试，不再自动重发。
    let state = receipt_card_state(
        ReceiptAction::Suppress,
        Some(ReceiptAnswer::Pending),
        mdn_facts(),
        true,
    );
    assert!(!state.ask && state.retry && state.visible());

    // 已发 / 已拒绝：卡片彻底消失。
    for answer in [ReceiptAnswer::Sent, ReceiptAnswer::Refused] {
        let state = receipt_card_state(ReceiptAction::Suppress, Some(answer), mdn_facts(), true);
        assert!(!state.visible(), "{answer:?} 之后不应再询问");
    }
}

/// 垃圾邮件、已发出、本人发信与缺稳定 ID 的邮件不给重试入口。
#[test]
fn receipt_card_state_never_offers_retry_for_untrusted_sources() {
    use kitemail_mail_core::receipt::ReceiptAnswer;
    for facts in [
        kitemail_mail_core::receipt::ReceiptFacts {
            junk: true,
            ..mdn_facts()
        },
        kitemail_mail_core::receipt::ReceiptFacts {
            outgoing: true,
            ..mdn_facts()
        },
        kitemail_mail_core::receipt::ReceiptFacts {
            from_self: true,
            ..mdn_facts()
        },
        kitemail_mail_core::receipt::ReceiptFacts {
            keyless: true,
            ..mdn_facts()
        },
        kitemail_mail_core::receipt::ReceiptFacts {
            policy: kitemail_mail_core::receipt::ReceiptPolicy::Never,
            ..mdn_facts()
        },
    ] {
        let state = receipt_card_state(
            kitemail_mail_core::receipt::ReceiptAction::Suppress,
            Some(ReceiptAnswer::Pending),
            facts,
            true,
        );
        assert!(!state.visible(), "{facts:?} 不应出现重试卡片");
    }
}

// ---- 审计第 11 项：智能文件夹按绑定账号与文件夹 ID 进入全局搜索 ----

use crate::app::{resolve_smart_folder_account, smart_folder_icon, SmartAccountScope};
use gpui_kit::assets::IconName;

fn test_account(id: u32, email: &str, enabled: bool) -> AccountConfig {
    AccountConfig {
        id,
        email: email.into(),
        enabled,
        ..Default::default()
    }
}

#[test]
fn resolve_smart_folder_account_unbound_maps_to_all() {
    assert_eq!(
        resolve_smart_folder_account("", &[test_account(1, "a@x.com", true)]),
        SmartAccountScope::All
    );
    assert_eq!(
        resolve_smart_folder_account("   ", &[test_account(1, "a@x.com", true)]),
        SmartAccountScope::All
    );
}

#[test]
fn resolve_smart_folder_account_matches_email_case_insensitively() {
    let accounts = [test_account(7, "Alice@Example.COM", true)];
    assert_eq!(
        resolve_smart_folder_account("alice@example.com", &accounts),
        SmartAccountScope::Account(7)
    );
    assert_eq!(
        resolve_smart_folder_account("  ALICE@EXAMPLE.COM  ", &accounts),
        SmartAccountScope::Account(7)
    );
}

#[test]
fn resolve_smart_folder_account_missing_for_unknown_email() {
    let accounts = [test_account(1, "a@x.com", true)];
    assert_eq!(
        resolve_smart_folder_account("other@x.com", &accounts),
        SmartAccountScope::Missing
    );
}

#[test]
fn resolve_smart_folder_account_missing_for_disabled_account() {
    // 绑定账号已停用：解析失败，绝不回退成全部账号。
    let accounts = [test_account(2, "a@x.com", false)];
    assert_eq!(
        resolve_smart_folder_account("a@x.com", &accounts),
        SmartAccountScope::Missing
    );
}

#[test]
fn smart_folder_icon_maps_saved_keys() {
    assert_eq!(smart_folder_icon("folder-search"), IconName::FolderSearch);
    assert_eq!(smart_folder_icon("star"), IconName::Star);
    assert_eq!(smart_folder_icon("inbox"), IconName::Inbox);
    assert_eq!(smart_folder_icon("tag"), IconName::Tag);
    assert_eq!(smart_folder_icon("filter"), IconName::ListFilter);
}

#[test]
fn smart_folder_icon_falls_back_for_unknown_keys() {
    assert_eq!(smart_folder_icon(""), IconName::FolderSearch);
    assert_eq!(smart_folder_icon("no-such-key"), IconName::FolderSearch);
    assert_eq!(smart_folder_icon("  star  "), IconName::Star);
}

#[test]
fn popup_occlusion_tracks_multiple_sources_independently() {
    use crate::app::{
        compute_reader_popup_occluded, reader_toolbar_menu_index, PopupOcclusionSource,
    };
    use kitemail_mail_core::config::ToolbarItem;
    let mut sources = HashSet::new();
    assert!(!compute_reader_popup_occluded(&sources));

    sources.insert(PopupOcclusionSource::MainMenu);
    assert!(compute_reader_popup_occluded(&sources));

    // 幂等性：重复插入或移除同一来源不会产生计数漂移。
    sources.insert(PopupOcclusionSource::MainMenu);
    assert!(compute_reader_popup_occluded(&sources));
    sources.remove(&PopupOcclusionSource::MainMenu);
    assert!(!compute_reader_popup_occluded(&sources));

    // 某一个来源关闭时，只要还有其他来源打开就必须继续让位。
    let toolbar_tags =
        PopupOcclusionSource::ReaderToolbarMenu(reader_toolbar_menu_index(ToolbarItem::Tags));
    sources.insert(PopupOcclusionSource::MainMenu);
    sources.insert(PopupOcclusionSource::RowMenu);
    sources.insert(toolbar_tags);
    assert!(compute_reader_popup_occluded(&sources));
    sources.remove(&PopupOcclusionSource::MainMenu);
    assert!(compute_reader_popup_occluded(&sources));
    sources.remove(&PopupOcclusionSource::RowMenu);
    assert!(compute_reader_popup_occluded(&sources));
    sources.remove(&toolbar_tags);
    assert!(!compute_reader_popup_occluded(&sources));
}

#[test]
fn list_query_signature_detects_folder_query_filter_and_sort_changes() {
    use crate::app::{ListQuerySignature, PageViewSignature};
    use kitemail_mail_core::{MessageSort, QuickFilterSet, UnifiedView};

    let base = ListQuerySignature {
        view: PageViewSignature::AccountFolder { folder_id: 10 },
        query: "invoice".to_string(),
        quick_filters: QuickFilterSet::default(),
        sort: MessageSort::DateNewest,
    };
    let diff_folder = ListQuerySignature {
        view: PageViewSignature::AccountFolder { folder_id: 11 },
        ..base.clone()
    };
    let diff_query = ListQuerySignature {
        query: "receipt".to_string(),
        ..base.clone()
    };
    let diff_filter = ListQuerySignature {
        quick_filters: QuickFilterSet {
            unread: true,
            ..QuickFilterSet::default()
        },
        ..base.clone()
    };
    let diff_sort = ListQuerySignature {
        sort: MessageSort::SenderAsc,
        ..base.clone()
    };
    let unified = ListQuerySignature {
        view: PageViewSignature::UnifiedView {
            view: UnifiedView::Starred,
        },
        ..base.clone()
    };

    assert_ne!(base, diff_folder);
    assert_ne!(base, diff_query);
    assert_ne!(base, diff_filter);
    assert_ne!(base, diff_sort);
    assert_ne!(base, unified);
}

#[test]
fn prefs_saver_serializes_async_and_sync_saves_in_order() {
    use crate::app::PrefsSaver;
    use kitemail_mail_core::config;

    let dir = std::env::temp_dir().join(format!(
        "kitemail-prefs-saver-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let (err_tx, mut err_rx) = futures::channel::mpsc::channel(4);
    let saver = PrefsSaver::spawn(err_tx);

    let p1 = AppPreferences {
        page_size: 50,
        ..Default::default()
    };
    saver.enqueue(1, dir.clone(), p1);

    let p2 = AppPreferences {
        page_size: 120,
        ..Default::default()
    };
    saver.enqueue(2, dir.clone(), p2);
    saver.flush();

    let loaded = config::load_preferences_in(&dir).unwrap();
    assert_eq!(loaded.page_size, 120);

    let p3 = AppPreferences {
        page_size: 200,
        ..Default::default()
    };
    saver.save_sync(dir.clone(), p3).unwrap();
    let loaded_sync = config::load_preferences_in(&dir).unwrap();
    assert_eq!(loaded_sync.page_size, 200);

    // 验证同一批内先 SaveSync(A) 后 Save(B) 不会出现旧的 SaveSync 覆盖新的异步 Save。
    let p4 = AppPreferences {
        page_size: 250,
        ..Default::default()
    };
    let p5 = AppPreferences {
        page_size: 300,
        ..Default::default()
    };
    let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
    let _ = saver.tx.send(crate::app::state::PrefsSaveCmd::SaveSync {
        data_dir: dir.clone(),
        prefs: Box::new(p4),
        reply: reply_tx,
    });
    saver.enqueue(3, dir.clone(), p5);
    saver.flush();
    reply_rx.recv().unwrap().unwrap();
    assert_eq!(config::load_preferences_in(&dir).unwrap().page_size, 300);
    assert!(err_rx.try_recv().is_err());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn resolve_receipt_card_blocks_infinite_auto_resend_when_worker_returns_none() {
    use crate::app::resolve_receipt_card;
    use kitemail_mail_core::receipt::ReceiptRequest;

    let req = ReceiptRequest {
        to: "alice@example.com".to_string(),
        matches_return_path: true,
        original_recipient: String::new(),
        message_id: "<msg-1@example.com>".to_string(),
    };
    let facts = mdn_facts();

    // 首次遇到 AutoSend：派发一次自动回执，且本次不画卡片。
    let (card, should_auto) = resolve_receipt_card(false, false, Some(&req), None, facts);
    assert!(should_auto);
    assert!(!card.visible());

    // 在途期间不画也不再派发。
    let (card, should_auto) = resolve_receipt_card(true, true, Some(&req), None, facts);
    assert!(!should_auto);
    assert!(!card.visible());

    // 若 worker 失败回传 answer=None：因 auto_attempted=true，不再自动重发，降级手动卡片。
    let (card, should_auto) = resolve_receipt_card(false, true, Some(&req), None, facts);
    assert!(!should_auto);
    assert!(card.ask && !card.retry && card.visible());
}

#[test]
fn notification_reference_validation_requires_cached_detail_and_matching_folder() {
    use crate::app::notification_reference_valid;
    use crate::sysnotify::MailNotificationRef;
    use kitemail_mail_core::MessageDetail;

    let accounts = [test_account(1, "a@x.com", true)];
    let r = MailNotificationRef::new(1, 10, 42, 100);
    let detail = MessageDetail {
        id: 42,
        account_id: 1,
        folder_id: 10,
        folder_path: "INBOX".to_string(),
        uid: 100,
        rfc_message_id: String::new(),
        sender: String::new(),
        recipients: String::new(),
        cc: String::new(),
        subject: String::new(),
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
        sender_check: None,
        pgp_status: None,
        invite: None,
        receipt: None,
        receipt_answer: None,
    };

    assert!(notification_reference_valid(
        &r,
        &accounts,
        true,
        Some(&detail)
    ));
    // 缓存缺失（邮件已被删除/失效）绝不放行。
    assert!(!notification_reference_valid(&r, &accounts, true, None));
    // 文件夹被移动后 folder_id 不匹配，拒绝。
    let mut moved = detail.clone();
    moved.folder_id = 99;
    assert!(!notification_reference_valid(
        &r,
        &accounts,
        true,
        Some(&moved)
    ));
    // 账号不匹配，拒绝。
    let mut other_acc = detail;
    other_acc.account_id = 2;
    assert!(!notification_reference_valid(
        &r,
        &accounts,
        true,
        Some(&other_acc)
    ));
    // 文件夹不存在，拒绝。
    assert!(!notification_reference_valid(&r, &accounts, false, None));
}

#[test]
fn clamp_calendar_month_bounds_years_to_1970_through_2100() {
    use crate::app::clamp_calendar_month;
    assert_eq!(clamp_calendar_month(1970, 1, -1), (1970, 1));
    assert_eq!(clamp_calendar_month(1970, 1, -1000), (1970, 1));
    assert_eq!(clamp_calendar_month(2100, 12, 1), (2100, 12));
    assert_eq!(clamp_calendar_month(2100, 12, 1000), (2100, 12));
    assert_eq!(clamp_calendar_month(2026, 12, 1), (2027, 1));
    assert_eq!(clamp_calendar_month(2026, 1, -1), (2025, 12));
    assert_eq!(clamp_calendar_month(2026, 6, i32::MAX), (2100, 12));
    assert_eq!(clamp_calendar_month(2026, 6, i32::MIN), (1970, 1));
}

#[test]
fn swap_signature_in_body_handles_new_reply_and_empty_transitions() {
    use crate::app::swap_signature_in_body;

    // 新写信：旧签名替换为新签名。
    assert_eq!(
        swap_signature_in_body(
            "Hello\n\n-- \nAlice",
            "-- \nAlice",
            "-- \nBob",
            false,
            false
        ),
        "Hello\n\n-- \nBob"
    );
    // 新写信：旧签名移除后保留空正文或用户正文。
    assert_eq!(
        swap_signature_in_body("\n\n-- \nAlice", "-- \nAlice", "", false, false),
        ""
    );
    assert_eq!(
        swap_signature_in_body("Hello\n\n-- \nAlice", "-- \nAlice", "", false, false),
        "Hello"
    );
    // 回复在引用上方：精确替换引用块前的签名，不动引用正文。
    assert_eq!(
        swap_signature_in_body(
            "\n\n-- \nAlice\n\nOn Mon...\n> hi",
            "-- \nAlice",
            "-- \nBob",
            true,
            true,
        ),
        "\n\n-- \nBob\n\nOn Mon...\n> hi"
    );
    assert_eq!(
        swap_signature_in_body(
            "\n\n-- \nAlice\n\nOn Mon...\n> hi",
            "-- \nAlice",
            "",
            true,
            true,
        ),
        "\n\nOn Mon...\n> hi"
    );
    // 旧账号无签名 -> 新账号有签名。
    assert_eq!(
        swap_signature_in_body("On Mon...\n> hi", "", "-- \nBob", true, true),
        "\n\n-- \nBob\n\nOn Mon...\n> hi"
    );
}

#[test]
fn page_request_id_drops_out_of_order_and_preserves_inflight_on_unsolicited_push() {
    use crate::app::list_actions::{classify_page_response, PageResponseDecision};
    use crate::app::{ListQuerySignature, PageViewSignature, PendingPageRequest};
    use kitemail_mail_core::{MessageSort, QuickFilterSet};
    use std::collections::HashMap;

    let sig1 = ListQuerySignature {
        view: PageViewSignature::AccountFolder { folder_id: 10 },
        query: "a".to_string(),
        quick_filters: QuickFilterSet::default(),
        sort: MessageSort::DateNewest,
    };
    let sig2 = ListQuerySignature {
        view: PageViewSignature::AccountFolder { folder_id: 10 },
        query: "ab".to_string(),
        quick_filters: QuickFilterSet::default(),
        sort: MessageSort::DateNewest,
    };

    let mut inflight = HashMap::new();
    inflight.insert(
        1,
        PendingPageRequest {
            request_id: 1,
            signature: sig1,
            offset: 0,
        },
    );
    inflight.insert(
        2,
        PendingPageRequest {
            request_id: 2,
            signature: sig2.clone(),
            offset: 0,
        },
    );
    let latest_id = 2;

    // 1. Unsolicited push (request_id == 0) while active search overrides view must NOT drop/consume inflight requests.
    let (dec0_filtered, clear0_filtered) = classify_page_response(
        &mut inflight,
        latest_id,
        Some(&sig2),
        0,
        |v| matches!(v, PageViewSignature::AccountFolder { folder_id: 10 }),
        true,
        false,
        true,
    );
    assert_eq!(dec0_filtered, PageResponseDecision::Drop);
    assert!(!clear0_filtered);
    assert_eq!(inflight.len(), 2);

    // 2. request_id = 2 arrives BEFORE request_id = 1: accepted.
    let (dec2, clear2) = classify_page_response(
        &mut inflight,
        latest_id,
        Some(&sig2),
        2,
        |v| matches!(v, PageViewSignature::AccountFolder { folder_id: 10 }),
        true,
        false,
        true,
    );
    assert_eq!(dec2, PageResponseDecision::Apply);
    assert!(clear2);
    assert_eq!(inflight.len(), 1);

    // 3. Stale request_id = 1 arrives later: dropped.
    let (dec1, _) = classify_page_response(
        &mut inflight,
        latest_id,
        Some(&sig2),
        1,
        |v| matches!(v, PageViewSignature::AccountFolder { folder_id: 10 }),
        true,
        false,
        true,
    );
    assert_eq!(dec1, PageResponseDecision::Drop);
    assert!(inflight.is_empty());

    // 4. Unsolicited push (request_id == 0) when view matches and no search/filter overrides it: applied.
    let sig_unfiltered = ListQuerySignature {
        view: PageViewSignature::UnifiedInbox,
        query: String::new(),
        quick_filters: QuickFilterSet::default(),
        sort: MessageSort::DateNewest,
    };
    inflight.insert(
        3,
        PendingPageRequest {
            request_id: 3,
            signature: sig_unfiltered.clone(),
            offset: 100,
        },
    );
    let (dec0_ok, clear0_ok) = classify_page_response(
        &mut inflight,
        3,
        Some(&sig_unfiltered),
        0,
        |v| matches!(v, PageViewSignature::UnifiedInbox),
        true,
        true,
        true,
    );
    assert_eq!(dec0_ok, PageResponseDecision::Apply);
    assert!(!clear0_ok);
    // In-flight request 3 is NEVER consumed by request_id == 0.
    assert!(inflight.contains_key(&3));
}

#[test]
fn contacts_request_id_handles_out_of_order_and_unsolicited_push() {
    use crate::app::list_actions::{classify_contacts_response, ContactsResponseDecision};
    use std::collections::HashMap;

    let mut inflight = HashMap::new();
    inflight.insert(1, "al".to_string());
    inflight.insert(2, "alice".to_string());

    // Unsolicited push while searching must not consume inflight entries.
    assert_eq!(
        classify_contacts_response(&mut inflight, 2, "alice", true, 0),
        ContactsResponseDecision::UnsolicitedRefreshSearch
    );
    assert_eq!(inflight.len(), 2);

    // Out-of-order: 2 arrives first -> ApplyBoth; then 1 arrives -> Drop.
    assert_eq!(
        classify_contacts_response(&mut inflight, 2, "alice", true, 2),
        ContactsResponseDecision::ApplyBoth
    );
    assert_eq!(
        classify_contacts_response(&mut inflight, 2, "alice", false, 1),
        ContactsResponseDecision::Drop
    );
    assert!(inflight.is_empty());

    // Unsolicited push with empty search query applies immediately.
    assert_eq!(
        classify_contacts_response(&mut inflight, 2, "", false, 0),
        ContactsResponseDecision::ApplyBoth
    );
}

#[test]
fn visible_message_rows_and_short_page_preload_behave_accurately() {
    use crate::app::list_actions::{collect_visible_message_rows, should_preload_more};
    use crate::ui::message_list::{ListRowKind, ListRowModel, MessageSourceIndex};
    use kitemail_mail_core::MessageSummary;
    use std::collections::HashMap;

    let mk_summary = |id: u32, subject: &str| MessageSummary {
        id,
        account_id: 1,
        folder_id: 1,
        folder_path: "INBOX".to_string(),
        uid: id,
        sender: "alice@example.com".to_string(),
        subject: subject.to_string(),
        preview: String::new(),
        date_ts: i64::from(id),
        date_display: "10:00".to_string(),
        unread: false,
        flagged: false,
        has_attachment: false,
        recipients: String::new(),
        thread_count: 1,
        importance: 0,
        tags: Vec::new(),
        answered: false,
        forwarded: false,
        snoozed_until_ts: 0,
    };

    let page_items = vec![mk_summary(1, "首封本地"), mk_summary(2, "线程头")];
    let remote_items = vec![mk_summary(99, "远端命中")];
    let mut children = HashMap::new();
    children.insert(2, vec![mk_summary(201, "展开子回复")]);

    let rows = vec![
        ListRowModel {
            kind: ListRowKind::DateHeader {
                group: "今天",
                count: 2,
                collapsed: false,
            },
        },
        ListRowModel {
            kind: ListRowKind::Message {
                source: MessageSourceIndex::Page(0),
                message_id: 1,
                is_collapsed_head: false,
            },
        },
        ListRowModel {
            kind: ListRowKind::Message {
                source: MessageSourceIndex::Page(1),
                message_id: 2,
                is_collapsed_head: false,
            },
        },
        ListRowModel {
            kind: ListRowKind::ThreadChild {
                parent_id: 2,
                child_index: 0,
                message_id: 201,
                is_last: true,
            },
        },
        ListRowModel {
            kind: ListRowKind::Message {
                source: MessageSourceIndex::RemoteSearch(0),
                message_id: 99,
                is_collapsed_head: false,
            },
        },
    ];
    let empty_pending = std::collections::HashSet::new();
    let visible =
        collect_visible_message_rows(&rows, &page_items, &remote_items, &children, &empty_pending);
    let ids: Vec<(usize, u32)> = visible.into_iter().map(|(ix, m)| (ix, m.id)).collect();
    assert_eq!(ids, vec![(1, 1), (2, 2), (3, 201), (4, 99)]);

    // 短页（fits_in_viewport = true, max_y <= 0）且 has_more = true 时允许预加载。
    assert!(should_preload_more(true, true, false));
    assert!(!should_preload_more(false, true, true));
    assert!(!should_preload_more(true, false, false));
    assert!(should_preload_more(true, false, true));
}

#[test]
fn update_state_cancel_and_drop_remove_pending_temp_dir() {
    use crate::app::state::UpdateState;
    use kitemail_mail_core::update::UpdateInfo;

    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir1 =
        std::env::temp_dir().join(format!("hylki-upd-cancel-{}-{unique}", std::process::id()));
    let dir2 = std::env::temp_dir().join(format!("hylki-upd-drop-{}-{unique}", std::process::id()));
    std::fs::create_dir_all(&dir1).unwrap();
    std::fs::create_dir_all(&dir2).unwrap();
    let pkg1 = dir1.join("package.bin");
    let pkg2 = dir2.join("package.bin");
    std::fs::write(&pkg1, b"abc").unwrap();
    std::fs::write(&pkg2, b"xyz").unwrap();

    let info = UpdateInfo {
        version: "1.0.0".into(),
        current_version: "0.9.0".into(),
        notes: String::new(),
        pub_date: String::new(),
        url: "https://example.com/app.exe".into(),
        sha256: "0".repeat(64),
        target: "windows-x86_64-installer".into(),
    };

    let mut st = UpdateState::default();
    st.downloading = true;
    st.download_progress = Some(kitemail_mail_core::update::DownloadProgress {
        downloaded_bytes: 512,
        total_bytes: Some(1024),
    });
    st.pending_install = Some((info.clone(), pkg1));
    st.cancel_install();
    assert!(!dir1.exists());
    assert!(!st.downloading);
    assert!(st.download_progress.is_none());

    st.pending_install = Some((info, pkg2));
    drop(st);
    assert!(!dir2.exists());
}

#[test]
fn update_download_progress_formats_determinate_and_indeterminate_states() {
    use crate::app::layout_actions::format_update_download_progress;
    use kitemail_mail_core::update::DownloadProgress;

    let (text, ratio) = format_update_download_progress(None);
    assert_eq!(text.as_ref(), "正在准备下载…");
    assert!(ratio.is_none());

    let (text, ratio) = format_update_download_progress(Some(DownloadProgress {
        downloaded_bytes: 0,
        total_bytes: None,
    }));
    assert_eq!(text.as_ref(), "正在连接下载服务器…");
    assert!(ratio.is_none());

    let (text, ratio) = format_update_download_progress(Some(DownloadProgress {
        downloaded_bytes: 2 * 1024 * 1024,
        total_bytes: None,
    }));
    assert_eq!(text.as_ref(), "已下载 2.0 MB");
    assert!(ratio.is_none());

    let (text, ratio) = format_update_download_progress(Some(DownloadProgress {
        downloaded_bytes: 5 * 1024 * 1024,
        total_bytes: Some(10 * 1024 * 1024),
    }));
    assert_eq!(text.as_ref(), "5.0 MB / 10.0 MB（50%）");
    assert_eq!(ratio, Some(0.5));

    // 超出时钳制到 100%。
    let (text, ratio) = format_update_download_progress(Some(DownloadProgress {
        downloaded_bytes: 120,
        total_bytes: Some(100),
    }));
    assert_eq!(text.as_ref(), "100 B / 100 B（100%）");
    assert_eq!(ratio, Some(1.0));
}

#[test]
fn popup_occlusion_parameterized_card_and_toolbar_menus_avoid_collision() {
    use crate::app::{
        compute_reader_popup_occluded, reader_toolbar_menu_index, PopupOcclusionSource,
    };
    use kitemail_mail_core::config::ToolbarItem;

    let mut sources = HashSet::new();
    let card_a = PopupOcclusionSource::ReaderCardMenu(101);
    let card_b = PopupOcclusionSource::ReaderCardMenu(202);
    let tb_tags =
        PopupOcclusionSource::ReaderToolbarMenu(reader_toolbar_menu_index(ToolbarItem::Tags));
    let tb_move =
        PopupOcclusionSource::ReaderToolbarMenu(reader_toolbar_menu_index(ToolbarItem::MoveTo));

    assert_ne!(tb_tags, tb_move);

    // 卡片 A 打开后直接切换打开卡片 B，再收到卡片 A 关闭回调，仍应保持让位。
    sources.insert(card_a);
    sources.insert(card_b);
    sources.remove(&card_a);
    assert!(compute_reader_popup_occluded(&sources));
    sources.remove(&card_b);
    assert!(!compute_reader_popup_occluded(&sources));

    // 工具栏「标签」与「移动到」连续切换时同理，互不误撤让位。
    sources.insert(tb_tags);
    sources.insert(tb_move);
    sources.remove(&tb_tags);
    assert!(compute_reader_popup_occluded(&sources));
    sources.remove(&tb_move);
    assert!(!compute_reader_popup_occluded(&sources));
}

#[test]
fn clear_unmounted_mail_panel_occlusion_sources_preserves_shell_sources() {
    use crate::app::state::clear_unmounted_mail_panel_occlusion_sources;
    use crate::app::PopupOcclusionSource;

    let mut sources = HashSet::from([
        PopupOcclusionSource::RowMenu,
        PopupOcclusionSource::ReaderCardMenu(42),
        PopupOcclusionSource::ReaderOverflow,
        PopupOcclusionSource::ReaderToolbarMenu(9),
        PopupOcclusionSource::ComposeFromMenu,
        PopupOcclusionSource::ComposeFormatMenu,
        PopupOcclusionSource::ComposeTemplateMenu,
        PopupOcclusionSource::ComposeScheduleMenu,
        PopupOcclusionSource::Modal,
        PopupOcclusionSource::SidebarTemplateMenu,
    ]);

    assert!(clear_unmounted_mail_panel_occlusion_sources(&mut sources));
    assert!(sources.contains(&PopupOcclusionSource::Modal));
    assert!(sources.contains(&PopupOcclusionSource::SidebarTemplateMenu));
    assert_eq!(sources.len(), 2);

    // 二次清理幂等返回 false。
    assert!(!clear_unmounted_mail_panel_occlusion_sources(&mut sources));
}

#[test]
fn merge_cloud_prompt_paths_and_total_accumulates_historical_and_new_files() {
    use crate::app::compose_actions::merge_cloud_prompt_paths_and_total;
    use std::collections::HashMap;

    let mut prompt = vec!["a.zip".to_string(), "b.zip".to_string()];
    let new_paths = vec!["b.zip".to_string(), "c.zip".to_string()];
    let sizes = HashMap::from([
        ("a.zip".to_string(), 15_000_000u64),
        ("b.zip".to_string(), 20_000_000u64),
        ("c.zip".to_string(), 30_000_000u64),
    ]);

    let total = merge_cloud_prompt_paths_and_total(&mut prompt, &new_paths, &sizes);
    assert_eq!(prompt, vec!["a.zip", "b.zip", "c.zip"]);
    assert_eq!(total, Some(65_000_000));

    // 若映射缺少任一历史或并发挂载文件，返回 None 避免写入偏小的局部缓存。
    let mut partial_prompt = vec!["a.zip".to_string(), "missing.zip".to_string()];
    assert_eq!(
        merge_cloud_prompt_paths_and_total(&mut partial_prompt, &["c.zip".to_string()], &sizes),
        None
    );
}

#[test]
fn cleanup_expired_invite_reply_files_removes_only_expired_ics_files() {
    use crate::app::reader_actions::cleanup_expired_invite_reply_files;
    use std::time::{Duration, SystemTime};

    let unique = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "hylki-invite-cleanup-{}-{unique}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();

    let expired_ics = dir.join("invite-reply-1-1.ics");
    let fresh_ics = dir.join("invite-reply-2-2.ics");
    let unrelated_txt = dir.join("keep.txt");
    std::fs::write(&expired_ics, b"BEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n").unwrap();
    std::fs::write(&fresh_ics, b"BEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n").unwrap();
    std::fs::write(&unrelated_txt, b"keep").unwrap();

    let real_now = SystemTime::now();
    // 通过修改文件 mtime 构造过期样本，验证仅清理超过保留窗口的 .ics 文件。
    let old_time = real_now - Duration::from_secs(25 * 3600);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&expired_ics)
        .unwrap()
        .set_modified(old_time)
        .unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&unrelated_txt)
        .unwrap()
        .set_modified(old_time)
        .unwrap();

    cleanup_expired_invite_reply_files(&dir, Duration::from_secs(24 * 3600), real_now);

    assert!(!expired_ics.exists(), "expired .ics should be removed");
    assert!(fresh_ics.exists(), "fresh .ics should be preserved");
    assert!(unrelated_txt.exists(), "non-.ics files should be untouched");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn list_session_unread_retention_records_prunes_by_account_and_clears() {
    use crate::app::state::{BackfillDriveState, ListSession};
    use kitemail_mail_core::MessageSummary;
    use std::collections::{HashMap, HashSet};

    let mut session = ListSession {
        loaded_limit: 50,
        backfill: BackfillDriveState::default(),
        network_cost: crate::network_cost::NetworkCostClass::Unknown,
        metered_query_inflight: false,
        pending_empty_folder: None,
        pending_remove_account: None,
        pending_row_action: None,
        pending_undos: HashMap::new(),
        pending_removal_ids: HashSet::new(),
        last_move_undo: None,
        next_page_request_id: 0,
        page_request_generation: 0,
        inflight_page_requests: HashMap::new(),
        poll_last_sync: HashMap::new(),
        notified_inbox_dedup: InboxNotificationDedup::default(),
        list_width: 360.0,
        layout_save_deadline: None,
        layout_save_scheduled: false,
        list_below_height: 300.0,
        list_column_widths: HashMap::new(),
        unread_session_retained_ids: HashMap::new(),
    };

    let mk = |id: u32, account_id: u32| MessageSummary {
        id,
        account_id,
        folder_id: 1,
        folder_path: "INBOX".to_string(),
        uid: id,
        sender: "a@example.com".to_string(),
        subject: "未读".to_string(),
        preview: String::new(),
        date_ts: i64::from(id),
        date_display: "10:00".to_string(),
        unread: true,
        flagged: false,
        has_attachment: false,
        recipients: String::new(),
        thread_count: 1,
        importance: 0,
        tags: Vec::new(),
        answered: false,
        forwarded: false,
        snoozed_until_ts: 0,
    };

    session.record_unread_retained(&[mk(101, 1), mk(201, 2), mk(101, 1)]);
    assert_eq!(session.unread_session_retained_ids.len(), 2);
    assert_eq!(session.unread_session_retained_ids.get(&101), Some(&1));
    assert_eq!(session.unread_session_retained_ids.get(&201), Some(&2));

    // 删除账号 1 时仅裁剪账号 1 的保留项。
    session
        .unread_session_retained_ids
        .retain(|_, aid| *aid != 1);
    assert_eq!(session.unread_session_retained_ids.len(), 1);
    assert!(!session.unread_session_retained_ids.contains_key(&101));
    assert!(session.unread_session_retained_ids.contains_key(&201));

    // 切换邮件数据目录时清空全部保留项。
    session.unread_session_retained_ids.clear();
    assert!(session.unread_session_retained_ids.is_empty());
}

#[test]
fn prune_unmounted_occlusion_sources_clears_stale_menus_without_touching_shell() {
    use crate::app::state::prune_unmounted_occlusion_sources;
    use crate::app::PopupOcclusionSource;

    let mut sources = HashSet::from([
        PopupOcclusionSource::MainMenu,
        PopupOcclusionSource::ListFilter,
        PopupOcclusionSource::Modal,
        PopupOcclusionSource::RowMenu,
        PopupOcclusionSource::ReaderCardMenu(101),
        PopupOcclusionSource::ReaderCardMenu(202),
        PopupOcclusionSource::ReaderOverflow,
        PopupOcclusionSource::ReaderToolbarMenu(9),
        PopupOcclusionSource::ComposeFromMenu,
        PopupOcclusionSource::SidebarTemplateMenu,
    ]);

    // 阅读器仍在、工具栏折叠且仅卡片 202 仍处于原生可挂载状态：
    // 清理旧卡片菜单(101)与未折叠工具栏菜单(9)，保留折叠溢出菜单(ReaderOverflow)与 202。
    assert!(prune_unmounted_occlusion_sources(
        &mut sources,
        true,
        true,
        false,
        true,
        Some(true),
        Some(&[202]),
    ));
    assert!(!sources.contains(&PopupOcclusionSource::ReaderCardMenu(101)));
    assert!(sources.contains(&PopupOcclusionSource::ReaderCardMenu(202)));
    assert!(sources.contains(&PopupOcclusionSource::ReaderOverflow));
    assert!(!sources.contains(&PopupOcclusionSource::ReaderToolbarMenu(9)));
    assert!(!sources.contains(&PopupOcclusionSource::ComposeFromMenu));
    assert!(sources.contains(&PopupOcclusionSource::MainMenu));
    assert!(sources.contains(&PopupOcclusionSource::ListFilter));
    assert!(sources.contains(&PopupOcclusionSource::Modal));
    assert!(sources.contains(&PopupOcclusionSource::RowMenu));
    assert!(sources.contains(&PopupOcclusionSource::SidebarTemplateMenu));

    // 展开工具栏后，折叠溢出菜单失效；侧边栏缩成窄轨后，模板菜单失效。
    assert!(prune_unmounted_occlusion_sources(
        &mut sources,
        true,
        true,
        false,
        false,
        Some(false),
        Some(&[202]),
    ));
    assert!(!sources.contains(&PopupOcclusionSource::ReaderOverflow));
    assert!(!sources.contains(&PopupOcclusionSource::SidebarTemplateMenu));

    // 切离阅读器后清理剩余阅读器菜单，仍保留主菜单/筛选/弹窗等外壳来源。
    assert!(prune_unmounted_occlusion_sources(
        &mut sources,
        false,
        false,
        false,
        false,
        None,
        None,
    ));
    assert!(!sources.contains(&PopupOcclusionSource::ReaderCardMenu(202)));
    assert!(!sources.contains(&PopupOcclusionSource::RowMenu));
    assert!(sources.contains(&PopupOcclusionSource::MainMenu));
    assert!(sources.contains(&PopupOcclusionSource::ListFilter));
    assert!(sources.contains(&PopupOcclusionSource::Modal));
}

#[test]
fn sidebar_smart_folder_single_select_toggles_and_switches() {
    use crate::app::list_actions::next_active_smart_folder;

    let selected = next_active_smart_folder(None, 10);
    assert_eq!(selected, Some(10));

    // 再点同一智能文件夹应取消激活。
    let cleared = next_active_smart_folder(selected, 10);
    assert_eq!(cleared, None);

    // 点选另一个智能文件夹时直接切换。
    let switched = next_active_smart_folder(selected, 20);
    assert_eq!(switched, Some(20));
}

#[test]
fn sidebar_tag_filter_single_select_toggles_and_switches() {
    use crate::app::list_actions::next_active_tag_filter;

    let selected = next_active_tag_filter(None, "工作");
    assert_eq!(selected.as_deref(), Some("工作"));

    // 再点同一标签应取消选中。
    let cleared = next_active_tag_filter(selected.as_deref(), "工作");
    assert_eq!(cleared, None);

    // 大小写不敏感地命中同一标签时同样取消选中。
    let ci_selected = next_active_tag_filter(None, "Work");
    assert_eq!(next_active_tag_filter(ci_selected.as_deref(), "work"), None);

    // 点选另一个标签时直接切换。
    let switched = next_active_tag_filter(selected.as_deref(), "重要");
    assert_eq!(switched.as_deref(), Some("重要"));
}

#[test]
fn effective_list_query_combines_sidebar_tag_without_mutating_search_box() {
    use crate::app::list_actions::compose_effective_list_query;
    use kitemail_mail_core::SearchQuery;

    assert_eq!(compose_effective_list_query("", None), "");
    assert_eq!(compose_effective_list_query("发票", None), "发票");
    assert_eq!(compose_effective_list_query("", Some("工作")), "tag:工作");
    assert_eq!(
        compose_effective_list_query("", Some("Project A")),
        "tag:\"Project A\""
    );
    assert_eq!(
        compose_effective_list_query("发票", Some("工作")),
        "tag:工作 发票"
    );
    assert_eq!(compose_effective_list_query("", Some("   ")), "");

    // 搜索框包含未闭合引号时，tag: 前置仍能被正确解析为标签条件。
    let combined = compose_effective_list_query("\"unclosed", Some("工作"));
    let parsed = SearchQuery::parse(&combined);
    assert_eq!(parsed.tags, vec!["工作".to_string()]);
}

#[test]
fn tag_menu_label_and_pill_colors_follow_configured_tags() {
    use crate::theme;
    use crate::ui::avatar;
    use crate::ui::message_list::resolve_tag_pill_colors;
    use crate::ui::reader_shared::format_tag_menu_label;
    use kitemail_mail_core::cache::TagItem;

    let with_shortcut = TagItem {
        id: 1,
        name: "重要".to_string(),
        color: "#e62d42".to_string(),
        shortcut: Some(1),
    };
    let without_shortcut = TagItem {
        id: 2,
        name: "Work".to_string(),
        color: "#337fdc".to_string(),
        shortcut: None,
    };
    let invalid_color = TagItem {
        id: 3,
        name: "Broken".to_string(),
        color: "not-hex".to_string(),
        shortcut: None,
    };

    assert_eq!(format_tag_menu_label(&with_shortcut), "1. 重要");
    assert_eq!(format_tag_menu_label(&without_shortcut), "Work");

    let available = vec![with_shortcut, without_shortcut, invalid_color];
    let p = theme::palette_for("default", false);

    // 非选中行：按名称大小写不敏感匹配设置颜色。
    let expected_work = avatar::parse_hex_color("#337fdc").expect("valid hex");
    let (bg, fg) = resolve_tag_pill_colors("work", &available, false, &p);
    assert_eq!(fg, expected_work);
    assert_eq!(bg, expected_work.opacity(0.15));

    // 未在设置中注册的标签或非法色值：回退到主题 accent。
    assert_eq!(
        resolve_tag_pill_colors("未知标签", &available, false, &p),
        (p.accent_soft(), p.accent)
    );
    assert_eq!(
        resolve_tag_pill_colors("Broken", &available, false, &p),
        (p.accent_soft(), p.accent)
    );

    // 焦点选中行：保持高对比度 accent_fg。
    assert_eq!(
        resolve_tag_pill_colors("重要", &available, true, &p),
        (p.accent_fg.opacity(0.20), p.accent_fg)
    );
}

#[test]
fn app_lock_persist_coordinator_prevents_stale_out_of_order_overwrite() {
    use std::sync::{mpsc, Arc, Mutex};

    let coord = Arc::new(AppLockPersistCoordinator::new());
    let persisted = Arc::new(Mutex::new(None::<bool>));

    // 连续触发锁定(true) -> 解锁(false)，但解锁任务先执行、锁定任务后执行：
    // 过期序号不得把最终状态覆写回 true。
    let seq_lock = coord.next_seq();
    let seq_unlock = coord.next_seq();

    let (unlock_done_tx, unlock_done_rx) = mpsc::channel();
    let coord_t1 = Arc::clone(&coord);
    let persisted_t1 = Arc::clone(&persisted);
    let t1 = std::thread::spawn(move || {
        unlock_done_rx.recv().unwrap();
        coord_t1.persist_if_latest(seq_lock, || {
            *persisted_t1.lock().unwrap() = Some(true);
            Ok::<(), String>(())
        })
    });

    let coord_t2 = Arc::clone(&coord);
    let persisted_t2 = Arc::clone(&persisted);
    let t2 = std::thread::spawn(move || {
        let res = coord_t2.persist_if_latest(seq_unlock, || {
            *persisted_t2.lock().unwrap() = Some(false);
            Ok::<(), String>(())
        });
        unlock_done_tx.send(()).unwrap();
        res
    });

    assert_eq!(t2.join().unwrap(), Ok(true));
    assert_eq!(t1.join().unwrap(), Ok(false));
    assert_eq!(*persisted.lock().unwrap(), Some(false));

    // 若旧任务已先进入互斥锁，新任务等待锁释放后仍会写入最新状态。
    let seq_relock = coord.next_seq();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (proceed_tx, proceed_rx) = mpsc::channel();

    let coord_a = Arc::clone(&coord);
    let persisted_a = Arc::clone(&persisted);
    let ta = std::thread::spawn(move || {
        coord_a.persist_if_latest(seq_relock, || {
            entered_tx.send(()).unwrap();
            proceed_rx.recv().unwrap();
            *persisted_a.lock().unwrap() = Some(true);
            Ok::<(), String>(())
        })
    });

    entered_rx.recv().unwrap();
    let seq_final_unlock = coord.next_seq();
    let coord_b = Arc::clone(&coord);
    let persisted_b = Arc::clone(&persisted);
    let tb = std::thread::spawn(move || {
        coord_b.persist_if_latest(seq_final_unlock, || {
            *persisted_b.lock().unwrap() = Some(false);
            Ok::<(), String>(())
        })
    });
    proceed_tx.send(()).unwrap();

    assert_eq!(ta.join().unwrap(), Ok(true));
    assert_eq!(tb.join().unwrap(), Ok(true));
    assert_eq!(*persisted.lock().unwrap(), Some(false));
}

#[test]
fn build_diagnostics_report_formats_snapshot_and_storage_summary() {
    use crate::ui::preferences::tabs::system::{build_diagnostics_report, DiagnosticsSnapshot};
    use kitemail_mail_core::config::{AppStorageSummary, StorageStats};
    use std::path::PathBuf;

    let snapshot = DiagnosticsSnapshot {
        app_version: "0.3.4",
        demo_mode: false,
        account_count: 2,
        domain_count: 1,
        theme_id: "default".to_string(),
        dark_mode: Some(true),
        list_layout: "comfortable".to_string(),
        ui_text_scale_percent: 110,
        auto_sync_minutes: 15,
        push_enabled: true,
        metered_save_data: false,
        blocked_senders_count: 3,
    };
    let summary = AppStorageSummary {
        app_data_dir: PathBuf::from(r"C:\Users\demo\AppData\Local\KiteMail"),
        mail_data_dir: PathBuf::from(r"D:\MailArchive"),
        is_portable: false,
        is_custom_mail_dir: true,
        config_stats: StorageStats {
            total_bytes: 2048,
            file_count: 4,
        },
        mail_stats: StorageStats {
            total_bytes: 1_048_576,
            file_count: 12,
        },
        per_account: Vec::new(),
    };

    let report = build_diagnostics_report(&snapshot, &summary, "2026-12-08 10:00:00");
    assert!(report.contains("版本: v0.3.4"));
    assert!(report.contains("运行模式: 安装版（LocalAppData 配置 + 分库存储）"));
    assert!(report.contains(r"程序配置目录: C:\Users\demo\AppData\Local\KiteMail"));
    assert!(report.contains(r"邮件存储目录 (自定义): D:\MailArchive"));
    assert!(report.contains("4 个文件"));
    assert!(report.contains("12 个文件"));
    assert!(report.contains("已配置账号: 2 个（1 个含邮箱域名）"));
    assert!(report.contains("主题=default 明暗=Some(true) 列表布局=comfortable 字号缩放=110%"));
    assert!(report.contains("自动同步: 15 分钟 推送=true 计费省流=false"));
    assert!(report.contains("黑名单发件人: 3 条"));
    assert!(report.contains("导出时间: 2026-12-08 10:00:00"));
}

#[cfg(windows)]
#[test]
fn explorer_exe_path_returns_absolute_executable_path() {
    use crate::ui::preferences::tabs::system::explorer_exe_path;

    let path = explorer_exe_path();
    assert!(path.is_absolute(), "expected absolute path, got {path:?}");
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    assert!(
        file_name.eq_ignore_ascii_case("explorer.exe"),
        "expected explorer.exe, got {path:?}"
    );
}

#[test]
fn validate_tag_name_trims_and_rejects_empty_comma_or_quote() {
    use crate::ui::preferences::tabs::tags::validate_tag_name;

    assert_eq!(validate_tag_name(""), Err("标签名称不能为空"));
    assert_eq!(validate_tag_name("   \t\n "), Err("标签名称不能为空"));
    assert_eq!(
        validate_tag_name("重要,紧急"),
        Err("标签名称不能包含英文逗号或双引号")
    );
    assert_eq!(
        validate_tag_name("重要\"紧急"),
        Err("标签名称不能包含英文逗号或双引号")
    );
    assert_eq!(
        validate_tag_name("  待办事项  "),
        Ok("待办事项".to_string())
    );
}

#[test]
fn tags_visual_changed_detects_rename_recolor_delete_and_skips_initial_empty() {
    use crate::ui::preferences::tabs::tags::tags_visual_changed;
    use kitemail_mail_core::cache::TagItem;

    let tag = |id: u32, name: &str, color: &str, shortcut: Option<u8>| TagItem {
        id,
        name: name.to_string(),
        color: color.to_string(),
        shortcut,
    };

    let t1 = tag(1, "重要", "#3584e4", Some(1));
    let t2 = tag(2, "待办", "#26a269", None);

    // 首次启动从空列表变为非空时，had_prev_tags 门控保证不触发列表重载。
    let initial_prev: Vec<TagItem> = Vec::new();
    let initial_next = vec![t1.clone(), t2.clone()];
    let should_reload_initial =
        !initial_prev.is_empty() && tags_visual_changed(&initial_prev, &initial_next);
    assert!(!should_reload_initial);

    // 相同内容（包括仅改快捷键或仅改颜色大小写/顺序）不触发视觉变更。
    assert!(!tags_visual_changed(
        &[t1.clone(), t2.clone()],
        &[t1.clone(), t2.clone()]
    ));
    assert!(!tags_visual_changed(
        &[t1.clone(), t2.clone()],
        &[
            tag(2, "待办", "#26A269", Some(2)),
            tag(1, "重要", "#3584e4", None)
        ]
    ));

    // 改名触发。
    assert!(tags_visual_changed(
        &[t1.clone(), t2.clone()],
        &[tag(1, "高优", "#3584e4", Some(1)), t2.clone()]
    ));

    // 改色触发。
    assert!(tags_visual_changed(
        &[t1.clone(), t2.clone()],
        &[tag(1, "重要", "#e01b24", Some(1)), t2.clone()]
    ));

    // 删除触发。
    assert!(tags_visual_changed(&[t1.clone(), t2], &[t1]));
}

#[test]
fn non_anchor_decrypted_thread_card_stays_encrypted_and_keeps_pgp_status() {
    use kitemail_mail_core::pgp::{PgpInboundStatus, PgpSignatureState};

    let status1 = PgpInboundStatus {
        encrypted: true,
        signature: PgpSignatureState::Valid,
        summary: "已解密 · 签名有效".to_string(),
        ok: true,
        error_kind: None,
    };
    let tm1 = kitemail_mail_core::ThreadMessage {
        id: 101,
        rfc_message_id: "<m101@example.com>".to_string(),
        subject: "机密".to_string(),
        sender: "alice@example.com".to_string(),
        recipients: "me@example.com".to_string(),
        cc: String::new(),
        date_ts: 1000,
        date_display: "10:00".to_string(),
        body_text: "已经解密后的明文内容".to_string(),
        body_html: None,
        body_loaded: true,
        unread: false,
        flagged: false,
        attachments: Vec::new(),
        uid: 101,
        folder_path: "INBOX".to_string(),
        receipt: None,
        receipt_answer: None,
        pgp_status: Some(status1.clone()),
        invite: None,
    };
    let tm2 = kitemail_mail_core::ThreadMessage {
        id: 102,
        rfc_message_id: "<m102@example.com>".to_string(),
        subject: "Re: 机密".to_string(),
        sender: "bob@example.com".to_string(),
        recipients: "me@example.com".to_string(),
        cc: String::new(),
        date_ts: 2000,
        date_display: "10:05".to_string(),
        body_text: "普通回复".to_string(),
        body_html: None,
        body_loaded: true,
        unread: false,
        flagged: false,
        attachments: Vec::new(),
        uid: 102,
        folder_path: "INBOX".to_string(),
        receipt: None,
        receipt_answer: None,
        pgp_status: None,
        invite: None,
    };
    let detail = MessageDetail {
        id: 102,
        account_id: 1,
        folder_id: 1,
        folder_path: "INBOX".to_string(),
        uid: 102,
        rfc_message_id: "<m102@example.com>".to_string(),
        sender: "bob@example.com".to_string(),
        recipients: "me@example.com".to_string(),
        cc: String::new(),
        subject: "Re: 机密".to_string(),
        date_ts: 2000,
        date_display: "10:05".to_string(),
        body_text: "普通回复".to_string(),
        body_html: None,
        flagged: false,
        attachments: Vec::new(),
        thread_messages: vec![tm1.clone(), tm2],
        unsubscribe_url: None,
        unsubscribe_one_click: false,
        auth_results: None,
        receipt: None,
        receipt_answer: None,
        sender_check: None,
        pgp_status: None,
        invite: None,
    };

    assert!(super::reader_actions::message_is_encrypted(&detail, 101));
    assert!(!super::reader_actions::message_is_encrypted(&detail, 102));

    let card_detail = super::reader_actions::build_thread_card_detail(&detail, &tm1);
    assert_eq!(card_detail.pgp_status, Some(status1));
}

#[test]
fn card_pgp_retry_clears_pending_body_only_when_message_id_matches() {
    use super::reader_actions::clear_pending_body_if_matches;

    let mut pending = Some(42);
    clear_pending_body_if_matches(&mut pending, 99);
    assert_eq!(pending, Some(42));

    clear_pending_body_if_matches(&mut pending, 42);
    assert_eq!(pending, None);

    let mut empty = None;
    clear_pending_body_if_matches(&mut empty, 42);
    assert_eq!(empty, None);
}

#[test]
fn compose_outbound_encrypted_respects_per_message_override_and_policy() {
    use super::compose_actions::compose_outbound_encrypted;
    use kitemail_mail_core::config::{AppPreferences, PgpKeyEntry};
    use kitemail_mail_core::pgp::OutboundPgpOverride;

    let prefs_with = |policy: &str, encrypt_by_default: bool| {
        let mut prefs = AppPreferences {
            openpgp_outbound_policy: policy.to_string(),
            ..Default::default()
        };
        prefs.pgp_keys.push(PgpKeyEntry {
            id: 1,
            name: "Alice".to_string(),
            email: "alice@example.com".to_string(),
            fingerprint: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".to_string(),
            has_secret: true,
            trusted: true,
            sign_by_default: false,
            encrypt_by_default,
            created_at: String::new(),
        });
        prefs
    };

    // Auto 策略：默认关闭时可通过逐封覆盖开启；默认开启时可通过逐封覆盖关闭。
    let auto_off = prefs_with("auto", false);
    assert!(!compose_outbound_encrypted(
        &auto_off,
        "alice@example.com",
        OutboundPgpOverride::default()
    ));
    assert!(compose_outbound_encrypted(
        &auto_off,
        "alice@example.com",
        OutboundPgpOverride {
            sign: None,
            encrypt: Some(true),
        }
    ));

    let auto_on = prefs_with("auto", true);
    assert!(compose_outbound_encrypted(
        &auto_on,
        "alice@example.com",
        OutboundPgpOverride::default()
    ));
    assert!(!compose_outbound_encrypted(
        &auto_on,
        "alice@example.com",
        OutboundPgpOverride {
            sign: None,
            encrypt: Some(false),
        }
    ));

    // Never 策略：即使逐封覆盖设为 Some(true) 也强制关闭。
    let never_on = prefs_with("never", true);
    assert!(!compose_outbound_encrypted(
        &never_on,
        "alice@example.com",
        OutboundPgpOverride {
            sign: Some(true),
            encrypt: Some(true),
        }
    ));

    // Require 策略：即使逐封覆盖设为 Some(false) 也强制开启。
    let require_off = prefs_with("require", false);
    assert!(compose_outbound_encrypted(
        &require_off,
        "alice@example.com",
        OutboundPgpOverride {
            sign: Some(false),
            encrypt: Some(false),
        }
    ));
}

#[test]
fn pgp_passphrase_prompt_triggers_and_deduplicates_correctly() {
    use super::worker_events::{
        find_outbox_passphrase_prompt_target, should_auto_prompt_decrypt_passphrase,
    };
    use super::PgpPassphrasePurpose;
    use kitemail_mail_core::pgp::{PgpErrorKind, PgpInboundStatus, PgpSignatureState};
    use kitemail_mail_core::{OutboxItem, OutboxStatus};
    use std::collections::HashSet;

    let need_pw = PgpInboundStatus {
        encrypted: true,
        signature: PgpSignatureState::Unknown,
        summary: "私钥受口令保护，请输入口令解锁解密".to_string(),
        ok: false,
        error_kind: Some(PgpErrorKind::PassphraseRequired),
    };
    let bad_pw = PgpInboundStatus {
        error_kind: Some(PgpErrorKind::BadPassphrase),
        ..need_pw.clone()
    };
    let missing_key = PgpInboundStatus {
        error_kind: Some(PgpErrorKind::MissingKey),
        ..need_pw.clone()
    };

    assert_eq!(
        should_auto_prompt_decrypt_passphrase(Some(&need_pw), false, false),
        Some(PgpErrorKind::PassphraseRequired)
    );
    assert_eq!(
        should_auto_prompt_decrypt_passphrase(Some(&bad_pw), false, false),
        Some(PgpErrorKind::BadPassphrase)
    );
    assert_eq!(
        should_auto_prompt_decrypt_passphrase(Some(&need_pw), true, false),
        None
    );
    assert_eq!(
        should_auto_prompt_decrypt_passphrase(Some(&need_pw), false, true),
        None
    );
    assert_eq!(
        should_auto_prompt_decrypt_passphrase(Some(&missing_key), false, false),
        None
    );

    let make_outbox = |id: u32, status: OutboxStatus, last_error: &str| OutboxItem {
        id,
        account_id: 1,
        to_addr: "bob@example.com".to_string(),
        cc_addr: String::new(),
        bcc_addr: String::new(),
        subject: format!("主题 {id}"),
        body_text: "hello".to_string(),
        in_reply_to: String::new(),
        from_addr: "alice@example.com".to_string(),
        reply_to: String::new(),
        body_format: "plain".to_string(),
        body_html: None,
        attachment_paths: Vec::new(),
        status,
        last_error: last_error.to_string(),
        send_at: None,
    };

    let items = vec![
        make_outbox(1, OutboxStatus::Failed, "SMTP 网络超时"),
        make_outbox(
            2,
            OutboxStatus::Failed,
            "OpenPGP 处理失败: 需要私钥口令才能完成 OpenPGP 签名",
        ),
        make_outbox(
            3,
            OutboxStatus::Queued,
            "OpenPGP 处理失败: OpenPGP 私钥口令错误，请重试",
        ),
    ];

    let mut prompted = HashSet::new();
    assert_eq!(
        find_outbox_passphrase_prompt_target(1, &items, &prompted, false),
        Some((2, "主题 2".to_string(), PgpErrorKind::PassphraseRequired))
    );
    assert_eq!(
        find_outbox_passphrase_prompt_target(1, &items, &prompted, true),
        None
    );

    prompted.insert(PgpPassphrasePurpose::RetryOutbox {
        account_id: 1,
        outbox_id: 2,
    });
    assert_eq!(
        find_outbox_passphrase_prompt_target(1, &items, &prompted, false),
        None
    );
}

#[test]
fn list_optimistic_removal_filters_visible_rows_and_advances_across_children_and_remote() {
    use crate::app::list_actions::{collect_visible_message_rows, find_next_visible_after_removal};
    use crate::ui::message_list::{ListRowKind, ListRowModel, MessageSourceIndex};
    use kitemail_mail_core::MessageSummary;
    use std::collections::{HashMap, HashSet};

    let mk = |account_id: u32, id: u32| MessageSummary {
        id,
        account_id,
        folder_id: 1,
        folder_path: "INBOX".to_string(),
        uid: id,
        sender: "a@example.com".to_string(),
        subject: format!("S{id}"),
        preview: String::new(),
        date_ts: i64::from(id),
        date_display: "10:00".to_string(),
        unread: false,
        flagged: false,
        has_attachment: false,
        recipients: String::new(),
        thread_count: 1,
        importance: 0,
        tags: Vec::new(),
        answered: false,
        forwarded: false,
        snoozed_until_ts: 0,
    };
    let page_items = vec![mk(1, 10), mk(1, 20)];
    let remote_items = vec![mk(1, 99)];
    let mut children = HashMap::new();
    children.insert(20, vec![mk(1, 201), mk(1, 202)]);
    let rows = vec![
        ListRowModel {
            kind: ListRowKind::Message {
                source: MessageSourceIndex::Page(0),
                message_id: 10,
                is_collapsed_head: false,
            },
        },
        ListRowModel {
            kind: ListRowKind::Message {
                source: MessageSourceIndex::Page(1),
                message_id: 20,
                is_collapsed_head: false,
            },
        },
        ListRowModel {
            kind: ListRowKind::ThreadChild {
                parent_id: 20,
                child_index: 0,
                message_id: 201,
                is_last: false,
            },
        },
        ListRowModel {
            kind: ListRowKind::ThreadChild {
                parent_id: 20,
                child_index: 1,
                message_id: 202,
                is_last: true,
            },
        },
        ListRowModel {
            kind: ListRowKind::Message {
                source: MessageSourceIndex::RemoteSearch(0),
                message_id: 99,
                is_collapsed_head: false,
            },
        },
    ];

    // 1. 删除展开子邮件 201 时，应精准定位到下一个子邮件 202（而不是跳回顶部）。
    let empty = HashSet::new();
    let visible =
        collect_visible_message_rows(&rows, &page_items, &remote_items, &children, &empty);
    let next = find_next_visible_after_removal(&visible, 1, 201, &empty).unwrap();
    assert_eq!(next.0, 3);
    assert_eq!(next.1.id, 202);

    // 2. 删除最后一个子邮件 202 时，应精准定位到服务端搜索结果 99。
    let next = find_next_visible_after_removal(&visible, 1, 202, &empty).unwrap();
    assert_eq!(next.0, 4);
    assert_eq!(next.1.id, 99);

    // 3. 删除末尾行 99 时，应回退到前一项 202；若 202 也在 pending_removal_ids 中，则继续回退到 201。
    let mut pending = HashSet::new();
    pending.insert((1, 202));
    let next = find_next_visible_after_removal(&visible, 1, 99, &pending).unwrap();
    assert_eq!(next.0, 2);
    assert_eq!(next.1.id, 201);

    // 4. collect_visible_message_rows 应过滤掉 pending_removal_ids 中的项（含防重集合）。
    pending.insert((1, 10));
    let filtered =
        collect_visible_message_rows(&rows, &page_items, &remote_items, &children, &pending);
    let filtered_ids: Vec<u32> = filtered.into_iter().map(|(_, m)| m.id).collect();
    assert_eq!(filtered_ids, vec![20, 201, 99]);
}

#[test]
fn multi_pending_undo_slots_match_by_account_and_message_and_rollback_on_error() {
    use crate::app::state::PendingUndo;
    use crate::app::worker_events::{complete_pending_undo, rollback_pending_removals};
    use gpui_kit::gpui::SharedString;
    use std::collections::{HashMap, HashSet};
    use std::time::Instant;

    let mut pending_removal_ids = HashSet::new();
    let mut pending_undos = HashMap::new();
    let now = Instant::now();

    for (aid, mid, label) in [(1, 101, "已删除"), (1, 102, "已归档"), (2, 101, "已移动")] {
        pending_removal_ids.insert((aid, mid));
        pending_undos.insert(
            (aid, mid),
            PendingUndo {
                account_id: aid,
                message_id: mid,
                original_folder_path: "INBOX".to_string(),
                action_label: SharedString::from(label),
                at: now,
            },
        );
    }

    // 乱序回执到达时，仍能按 (account_id, message_id) 精确匹配对应槽位。
    let rec = complete_pending_undo(
        &mut pending_undos,
        2,
        101,
        "Archive".to_string(),
        "<m2-101@example.com>".to_string(),
        true,
    )
    .expect("should match (2, 101)");
    assert_eq!(rec.account_id, 2);
    assert_eq!(rec.message_id, 101);
    assert_eq!(rec.action_label.as_ref(), "已移动");

    // rfc_message_id 为空时应移除无效槽位并返回 None。
    assert!(complete_pending_undo(
        &mut pending_undos,
        1,
        102,
        "Archive".to_string(),
        String::new(),
        true,
    )
    .is_none());
    assert!(!pending_undos.contains_key(&(1, 102)));

    // 账号 1 失败回滚时，恢复账号 1 的可见性并移除账号 1 的撤销槽，不影响账号 2。
    pending_removal_ids.remove(&(2, 101));
    pending_removal_ids.insert((2, 202));
    assert!(rollback_pending_removals(
        &mut pending_removal_ids,
        &mut pending_undos,
        Some(1)
    ));
    assert!(!pending_removal_ids.contains(&(1, 101)));
    assert!(!pending_removal_ids.contains(&(1, 102)));
    assert!(!pending_undos.contains_key(&(1, 101)));
    assert!(pending_removal_ids.contains(&(2, 202)));
}

#[test]
fn merge_loaded_page_only_auto_selects_in_mail_reader_mode() {
    use crate::app::list_actions::should_auto_select_first_on_page_merge;
    use crate::app::state::{MainContentView, RightPaneMode};

    assert!(should_auto_select_first_on_page_merge(
        true,
        MainContentView::Mail,
        RightPaneMode::Reader,
    ));
    assert!(!should_auto_select_first_on_page_merge(
        false,
        MainContentView::Mail,
        RightPaneMode::Reader,
    ));
    assert!(!should_auto_select_first_on_page_merge(
        true,
        MainContentView::Contacts,
        RightPaneMode::Reader,
    ));
    assert!(!should_auto_select_first_on_page_merge(
        true,
        MainContentView::Gallery,
        RightPaneMode::Reader,
    ));
    assert!(!should_auto_select_first_on_page_merge(
        true,
        MainContentView::Mail,
        RightPaneMode::Compose,
    ));
    assert!(!should_auto_select_first_on_page_merge(
        true,
        MainContentView::Mail,
        RightPaneMode::Welcome,
    ));
}
