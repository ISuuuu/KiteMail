use super::*;
use std::fs;
use std::path::{Path, PathBuf};

#[test]
fn accounts_roundtrip_handles_chinese_and_spaces_in_path() {
    let base = std::env::temp_dir().join("hylki test 测试目录");
    let _ = fs::remove_dir_all(&base);

    let account = AccountConfig {
        id: 1,
        auth_backend: AuthBackend::Password,
        oauth_client_id: String::new(),
        display_name: "测试账号".to_string(),
        email: "user@example.com".to_string(),
        label: Some("工作邮箱".to_string()),
        enabled: true,
        color: Some("#3584e4".to_string()),
        emoji: Some("🦊".to_string()),
        avatar: None,
        in_unified: true,
        push_override: Some(false),
        imap_host: "imap.example.com".to_string(),
        imap_port: 993,
        imap_security: SecurityMode::Tls,
        imap_username: "user@example.com".to_string(),
        smtp_host: "smtp.example.com".to_string(),
        smtp_port: 465,
        smtp_security: SecurityMode::Tls,
        smtp_username: "user@example.com".to_string(),
        smtp_separate_credentials: false,
        signature: "Best regards,\nTester".to_string(),
        ..Default::default()
    };

    upsert_account_in(&base, account.clone()).expect("upsert should succeed");
    let loaded = load_accounts_in(&base).expect("load should succeed");
    assert_eq!(loaded, vec![account]);

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn accounts_missing_signature_defaults_to_empty() {
    let base = std::env::temp_dir().join("hylki test 旧账号无签名");
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();
    let legacy_toml = r#"
[[accounts]]
id = 1
display_name = "Legacy"
email = "legacy@example.com"
imap_host = "imap.example.com"
imap_port = 993
imap_security = "Tls"
imap_username = "legacy@example.com"
smtp_host = "smtp.example.com"
smtp_port = 465
smtp_security = "Tls"
smtp_username = "legacy@example.com"
smtp_separate_credentials = false
"#;
    fs::write(accounts_file_in(&base), legacy_toml).unwrap();
    let loaded = load_accounts_in(&base).expect("load legacy account");
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].signature, "");
    assert!(loaded[0].enabled);
    assert!(loaded[0].in_unified);
    assert_eq!(loaded[0].label, None);
    assert_eq!(loaded[0].color, None);
    assert_eq!(loaded[0].emoji, None);
    assert_eq!(loaded[0].avatar, None);
    assert_eq!(loaded[0].push_override, None);
    assert_eq!(loaded[0].display_label(), "legacy@example.com");
    assert!(loaded[0].effective_push(true));
    assert!(!loaded[0].effective_push(false));
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn account_reorder_enable_and_avatar_import_work() {
    let base = std::env::temp_dir().join("hylki test 账号排序与头像");
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();

    let a1 = AccountConfig {
        id: 1,
        email: "one@example.com".to_string(),
        label: Some("  工作号  ".to_string()),
        push_override: Some(false),
        ..AccountConfig::default()
    };
    let a2 = AccountConfig {
        id: 2,
        email: "two@example.com".to_string(),
        push_override: Some(true),
        ..AccountConfig::default()
    };
    let a3 = AccountConfig {
        id: 3,
        email: "three@example.com".to_string(),
        ..AccountConfig::default()
    };
    assert_eq!(a1.display_label(), "工作号");
    assert!(!a1.effective_push(true));
    assert!(a2.effective_push(false));

    save_accounts_in(&base, &[a1, a2, a3]).unwrap();
    let reordered = reorder_accounts_in(&base, &[3, 1]).unwrap();
    let ids: Vec<u32> = reordered.iter().map(|a| a.id).collect();
    assert_eq!(ids, vec![3, 1, 2]);

    let toggled = set_account_enabled_in(&base, 1, false).unwrap().unwrap();
    assert!(!toggled.enabled);
    let reloaded = load_accounts_in(&base).unwrap();
    assert!(!reloaded.iter().find(|a| a.id == 1).unwrap().enabled);

    // 头像导入与路径穿越防护。
    let src_png = base.join("sample.png");
    fs::write(&src_png, b"\x89PNG\r\n\x1a\n").unwrap();
    let saved_name = import_avatar_file_in(&base, &src_png).unwrap();
    assert!(saved_name.starts_with("avatar-"));
    assert!(saved_name.ends_with(".png"));
    assert!(avatar_path_in(&base, &saved_name).is_some());
    assert!(avatar_path_in(&base, "../sample.png").is_none());
    assert!(avatar_path_in(&base, "sub/file.png").is_none());
    assert!(avatar_path_in(&base, "sub\\file.png").is_none());
    assert!(avatar_path_in(&base, "").is_none());

    let bad_ext = base.join("script.exe");
    fs::write(&bad_ext, b"MZ").unwrap();
    assert!(import_avatar_file_in(&base, &bad_ext).is_err());

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn preferences_roundtrip_in_temp_dir() {
    let base = std::env::temp_dir().join("hylki test 偏好目录");
    let _ = fs::remove_dir_all(&base);

    assert_eq!(preferences_file_in(&base), base.join("preferences.toml"));

    // Missing file yields defaults without error.
    let defaults = load_preferences_in(&base).expect("load missing file");
    assert_eq!(defaults, AppPreferences::default());
    // 新用户默认主题为 `system`。
    assert_eq!(defaults.theme_id, "system");
    assert!(defaults.sidebar_favorite_folders.is_empty());
    assert!(defaults.sidebar_hidden_folders.is_empty());
    assert!(defaults.sidebar_special_roles.is_empty());
    assert_eq!(defaults.dark_mode, None);
    assert_eq!(defaults.page_size, 100);
    assert_eq!(defaults.auto_sync_minutes, 5);
    assert!(defaults.block_remote_images);

    // Round-trip including dark_mode = None (skipped in TOML output).
    let prefs = AppPreferences {
        theme_id: "rose".to_string(),
        dark_mode: Some(true),
        compact_list: true,
        page_size: 50,
        auto_sync_minutes: 0,
        block_remote_images: false,
        close_to_minimize: false,
        minimize_to_tray: false,
        desktop_notifications: false,
        window_width: Some(1440.0),
        window_height: Some(900.0),
        window_maximized: true,
        default_view: "last".to_string(),
        last_view: None,
        last_folder: None,
        thread_newest_first: false,
        fold_older_messages: false,
        reader_zoom_percent: 125,
        single_key_shortcuts: false,
        sidebar_width: None,
        sidebar_unified_height: None,
        list_width: None,
        reader_position: "right".to_string(),
        list_below_height: None,
        ..AppPreferences::default()
    };
    save_preferences_in(&base, &prefs).expect("save should succeed");
    let loaded = load_preferences_in(&base).expect("load should succeed");
    assert_eq!(loaded, prefs);

    let none_dark = AppPreferences {
        dark_mode: None,
        ..prefs.clone()
    };
    save_preferences_in(&base, &none_dark).expect("save None dark_mode should succeed");
    assert_eq!(load_preferences_in(&base).expect("reload"), none_dark);

    let _ = fs::remove_dir_all(&base);
}

/// WP-07：侧边栏收藏 / 隐藏 / 特殊角色字段的 TOML 往返。
#[test]
fn preferences_sidebar_folder_refs_roundtrip() {
    let base = std::env::temp_dir().join("hylki test 侧边栏文件夹引用");
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();

    let prefs = AppPreferences {
        sidebar_favorite_folders: vec![
            SidebarFolderRef {
                account_id: 1,
                path: "INBOX/Newsletters".to_string(),
            },
            SidebarFolderRef {
                account_id: 2,
                path: "Archive".to_string(),
            },
        ],
        sidebar_hidden_folders: vec![SidebarFolderRef {
            account_id: 1,
            path: "INBOX/LocalFolders/Old".to_string(),
        }],
        sidebar_special_roles: vec![SidebarFolderRole {
            account_id: 2,
            path: "Mail/Outbox mirror".to_string(),
            role: "sent".to_string(),
        }],
        ..AppPreferences::default()
    };
    save_preferences_in(&base, &prefs).expect("save should succeed");
    let loaded = load_preferences_in(&base).expect("load should succeed");
    assert_eq!(
        loaded.sidebar_favorite_folders,
        prefs.sidebar_favorite_folders
    );
    assert_eq!(loaded.sidebar_hidden_folders, prefs.sidebar_hidden_folders);
    assert_eq!(loaded.sidebar_special_roles, prefs.sidebar_special_roles);

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn preferences_partial_file_fills_defaults() {
    let base = std::env::temp_dir().join("hylki test 偏好目录2");
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();
    fs::write(
        preferences_file_in(&base),
        "theme_id = 'rose'\ncompact_list = true\n",
    )
    .expect("write partial prefs");

    let loaded = load_preferences_in(&base).expect("load partial file");
    assert_eq!(loaded.theme_id, "rose");
    assert!(loaded.compact_list);
    assert_eq!(loaded.dark_mode, None);
    assert_eq!(loaded.page_size, 100);
    assert_eq!(loaded.auto_sync_minutes, 5);
    assert!(loaded.block_remote_images);

    let _ = fs::remove_dir_all(&base);
}

/// 阶段 3：last_view / last_folder 字段往返 + 旧文件缺字段兼容。
#[test]
fn preferences_last_view_and_folder_roundtrip() {
    let base = std::env::temp_dir().join("hylki test 偏好上次视图");
    let _ = fs::remove_dir_all(&base);

    // 旧格式文件（无 last_view / last_folder 字段）加载后为 None。
    fs::create_dir_all(&base).unwrap();
    fs::write(
        preferences_file_in(&base),
        "theme_id = 'default'\ndefault_view = 'last'\n",
    )
    .expect("write legacy prefs");
    let legacy = load_preferences_in(&base).expect("load legacy file");
    assert_eq!(legacy.last_view, None);
    assert_eq!(legacy.last_folder, None);

    // 往返：同时持久化 last_view 与 last_folder。
    let prefs = AppPreferences {
        last_view: Some("sent".to_string()),
        last_folder: Some((3, 17)),
        ..AppPreferences::default()
    };
    save_preferences_in(&base, &prefs).expect("save should succeed");
    let loaded = load_preferences_in(&base).expect("load should succeed");
    assert_eq!(loaded.last_view.as_deref(), Some("sent"));
    assert_eq!(loaded.last_folder, Some((3, 17)));
    assert_eq!(loaded, prefs);

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn preferences_tray_notifications_and_window_geometry_compat() {
    let base = std::env::temp_dir().join("hylki test 托盘与窗口几何");
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();

    // 旧格式 TOML（缺少新字段）应自动填充向后兼容默认值。
    fs::write(
        preferences_file_in(&base),
        "theme_id = 'default'\nclose_to_minimize = true\n",
    )
    .expect("write legacy prefs");
    let legacy = load_preferences_in(&base).expect("load legacy file");
    assert!(legacy.minimize_to_tray);
    assert!(legacy.desktop_notifications);
    assert_eq!(legacy.window_width, None);
    assert_eq!(legacy.window_height, None);
    assert!(!legacy.window_maximized);
    // 阶段 3：旧文件缺 single_key_shortcuts 字段时默认开启。
    assert!(legacy.single_key_shortcuts);

    // 完整往返保存与读取。
    let custom = AppPreferences {
        minimize_to_tray: false,
        desktop_notifications: false,
        window_width: Some(1520.0),
        window_height: Some(920.0),
        window_maximized: true,
        ..AppPreferences::default()
    };
    save_preferences_in(&base, &custom).expect("save custom prefs");
    let reloaded = load_preferences_in(&base).expect("reload custom prefs");
    assert_eq!(reloaded, custom);

    let _ = fs::remove_dir_all(&base);
}

/// L-2/L-6：布局字段（宽度 / 阅读器位置 / 下方列表高度）默认值、旧文件兼容与往返。
#[test]
fn preferences_layout_fields_defaults_and_roundtrip() {
    let base = std::env::temp_dir().join("hylki test 偏好布局字段");
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();

    // 旧格式文件（无布局字段）加载后回落默认值。
    fs::write(
        preferences_file_in(&base),
        "theme_id = 'default'\npage_size = 50\n",
    )
    .expect("write legacy prefs");
    let legacy = load_preferences_in(&base).expect("load legacy file");
    assert_eq!(legacy.sidebar_width, None);
    assert_eq!(legacy.sidebar_unified_height, None);
    assert_eq!(legacy.list_width, None);
    assert_eq!(legacy.reader_position, "right");
    assert_eq!(legacy.list_below_height, None);

    // 往返：持久化全部布局字段。
    let prefs = AppPreferences {
        sidebar_width: Some(208.0),
        sidebar_unified_height: Some(216.0),
        list_width: Some(640.0),
        reader_position: "below".to_string(),
        list_below_height: Some(420.0),
        ..AppPreferences::default()
    };
    save_preferences_in(&base, &prefs).expect("save should succeed");
    let loaded = load_preferences_in(&base).expect("load should succeed");
    assert_eq!(loaded, prefs);

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn reader_defaults_and_zoom_clamping_work() {
    let prefs = AppPreferences::default();
    // 默认值：按时间倒序排列会话卡片、不自动折叠会话。
    assert!(prefs.thread_newest_first);
    assert!(!prefs.fold_older_messages);
    assert_eq!(prefs.reader_zoom_percent, 100);
    // 阶段 3：单键快捷键默认开启。
    assert!(prefs.single_key_shortcuts);

    // 字号范围钳制在 50..=250。
    assert_eq!(clamp_reader_zoom(40), 50);
    assert_eq!(clamp_reader_zoom(50), 50);
    assert_eq!(clamp_reader_zoom(100), 100);
    assert_eq!(clamp_reader_zoom(220), 220);
    assert_eq!(clamp_reader_zoom(260), 250);
}

#[test]
fn compose_and_reply_inline_preferences_roundtrip() {
    let defaults = AppPreferences::default();
    assert!(defaults.compose_inline);
    assert!(defaults.reply_inline);

    let toml_str = "compose_inline = false\nreply_inline = false\n";
    let parsed: AppPreferences = toml::from_str(toml_str).expect("parse toml");
    assert!(!parsed.compose_inline);
    assert!(!parsed.reply_inline);
}

#[test]
fn empty_preferences_file_yields_linux_aligned_defaults() {
    let base = std::env::temp_dir().join("hylki test 空偏好默认值");
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();

    // 空文件走 serde 反序列化路径：全部字段按 serde/Default 回落，
    // 应与 `AppPreferences::default()` 完全一致。
    fs::write(preferences_file_in(&base), "").expect("write empty prefs");
    let parsed = load_preferences_in(&base).expect("load empty file");
    assert_eq!(parsed, AppPreferences::default());

    // 1. 会话内按时间倒序排列（最新回复置顶）。
    assert!(parsed.thread_newest_first);
    // 2. 打开会话时不折叠较早邮件（"never"）。
    assert!(!parsed.fold_older_messages);
    assert_eq!(parsed.effective_fold_messages_mode(), "never");
    // 3. 收件人行默认不固定展开。
    assert!(!parsed.always_show_recipients);
    // 4. 签名默认位于引用内容上方。
    assert!(parsed.signature_above_quote);
    // 5. 签名前默认不插入 "-- " 分隔符。
    assert!(!parsed.signature_dashes);
    // 6. 专注模式默认开启简化阅读视图。
    assert!(parsed.focus_reader_view);
    // 7. 默认记住侧边栏折叠状态。
    assert!(parsed.remember_sidebar_collapsed);
    // 8. 窄栏模式默认以未读圆点代替计数。
    assert!(parsed.rail_unread_dots);
    // 9. 撤销发送默认 5 秒（档位 UI 提供 0/3/5/10/20/30）。
    assert_eq!(parsed.undo_send_secs, 5);
    // 10. 阅读器缩放默认 100%，档位范围扩展为 50..=250。
    assert_eq!(parsed.reader_zoom_percent, 100);
    assert_eq!(clamp_reader_zoom(250), 250);

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn fold_mode_migration_and_ui_text_scale_clamp() {
    let mut legacy_true = AppPreferences {
        fold_older_messages: true,
        fold_messages_mode: None,
        ..AppPreferences::default()
    };
    assert_eq!(legacy_true.effective_fold_messages_mode(), "all_but_newest");

    let legacy_false = AppPreferences {
        fold_older_messages: false,
        fold_messages_mode: None,
        ..AppPreferences::default()
    };
    assert_eq!(legacy_false.effective_fold_messages_mode(), "never");

    legacy_true.set_fold_messages_mode("read");
    assert_eq!(legacy_true.effective_fold_messages_mode(), "read");
    assert!(legacy_true.fold_older_messages);

    legacy_true.set_fold_messages_mode("never");
    assert_eq!(legacy_true.effective_fold_messages_mode(), "never");
    assert!(!legacy_true.fold_older_messages);

    assert_eq!(clamp_ui_text_scale(80), 90);
    assert_eq!(clamp_ui_text_scale(102), 100);
    assert_eq!(clamp_ui_text_scale(136), 135);
    assert_eq!(clamp_ui_text_scale(200), 150);
}

#[test]
fn settings_backup_bundle_roundtrip_and_version_validation() {
    let base = std::env::temp_dir().join("hylki test 设置备份往返");
    let restore = std::env::temp_dir().join("hylki test 设置备份还原");
    let _ = fs::remove_dir_all(&base);
    let _ = fs::remove_dir_all(&restore);

    let prefs = AppPreferences {
        theme_id: "midnight".to_string(),
        undo_send_secs: 10,
        date_style: "year_first".to_string(),
        clock_style: "24h".to_string(),
        ..Default::default()
    };
    save_preferences_in(&base, &prefs).expect("save prefs");
    upsert_account_in(
        &base,
        AccountConfig {
            id: 1,
            email: "alice@example.com".to_string(),
            display_name: "Alice".to_string(),
            ..AccountConfig::default()
        },
    )
    .expect("save account");

    let exported = export_settings_bundle_in(&base).expect("export bundle");
    let parsed = parse_settings_bundle(&exported).expect("parse exported bundle");
    assert_eq!(parsed.version, SETTINGS_BACKUP_VERSION);
    assert_eq!(parsed.preferences.theme_id, "midnight");
    assert_eq!(parsed.preferences.undo_send_secs, 10);
    assert_eq!(parsed.accounts.len(), 1);

    let (restored_prefs, count) =
        import_settings_bundle_in(&restore, &parsed).expect("import bundle");
    assert_eq!(count, 1);
    assert_eq!(restored_prefs, parsed.preferences);
    assert_eq!(load_preferences_in(&restore).unwrap(), restored_prefs);
    assert_eq!(load_accounts_in(&restore).unwrap(), parsed.accounts);

    // 版本不匹配或格式错误应拒绝。
    let bad_ver = exported.replace("version = 1", "version = 99");
    assert!(parse_settings_bundle(&bad_ver).is_err());
    assert!(parse_settings_bundle("not = [valid").is_err());

    let _ = fs::remove_dir_all(&base);
    let _ = fs::remove_dir_all(&restore);
}

#[test]
fn backup_rejects_changed_endpoints_before_writing_preferences() {
    let dir = std::env::temp_dir().join(format!("hylki-backup-endpoint-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let account = AccountConfig {
        id: 991,
        email: "backup-security@example.invalid".to_string(),
        imap_host: "original.example.invalid".to_string(),
        ..Default::default()
    };
    save_accounts_in(&dir, std::slice::from_ref(&account)).unwrap();
    let prefs = AppPreferences::default();
    save_preferences_in(&dir, &prefs).unwrap();
    let mut replacement = account.clone();
    replacement.imap_host = "attacker.example.invalid".to_string();
    let mut changed_prefs = prefs.clone();
    changed_prefs.theme_id = "modified".to_string();
    let bundle = SettingsBackupBundle {
        version: SETTINGS_BACKUP_VERSION,
        preferences: changed_prefs,
        accounts: vec![replacement],
    };
    assert!(import_settings_bundle_in(&dir, &bundle).is_err());
    assert_eq!(load_accounts_in(&dir).unwrap(), vec![account]);
    assert_eq!(load_preferences_in(&dir).unwrap(), prefs);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn backup_rejects_changed_oauth_client_id_and_normalizes_default_client() {
    let mut a = AccountConfig {
        id: 10,
        auth_backend: AuthBackend::MicrosoftGraphOAuth2,
        email: "oauth@example.invalid".to_string(),
        imap_host: "outlook.office365.com".to_string(),
        smtp_host: "smtp.office365.com".to_string(),
        ..AccountConfig::default()
    };
    let mut b = a.clone();
    b.oauth_client_id = crate::oauth::DEFAULT_MICROSOFT_CLIENT_ID.to_string();
    assert!(same_server_endpoints(&a, &b));

    let dir =
        std::env::temp_dir().join(format!("hylki-backup-oauth-client-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    save_accounts_in(&dir, &[a.clone()]).unwrap();
    let prefs = AppPreferences::default();
    save_preferences_in(&dir, &prefs).unwrap();

    a.oauth_client_id = "attacker-client-id".to_string();
    let mut changed_prefs = prefs.clone();
    changed_prefs.theme_id = "modified".to_string();
    let bundle = SettingsBackupBundle {
        version: SETTINGS_BACKUP_VERSION,
        preferences: changed_prefs,
        accounts: vec![a],
    };
    assert!(import_settings_bundle_in(&dir, &bundle).is_err());
    assert_eq!(load_preferences_in(&dir).unwrap(), prefs);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn allow_message_images_respects_block_remote_images() {
    let mut prefs = AppPreferences {
        block_remote_images: true,
        ..Default::default()
    };
    assert!(!prefs.allow_message_images(false));
    assert!(prefs.allow_message_images(true));
    prefs.block_remote_images = false;
    assert!(prefs.allow_message_images(false));
}

#[test]
fn legacy_allowed_remote_senders_toml_is_ignored_compatibly() {
    let legacy_prefs_toml = r#"
theme_id = "midnight"
undo_send_secs = 12
block_remote_images = true
allowed_remote_senders = ["legacy@example.com"]
"#;
    let parsed: AppPreferences =
        toml::from_str(legacy_prefs_toml).expect("legacy preferences toml should parse");
    assert_eq!(parsed.theme_id, "midnight");
    assert_eq!(parsed.undo_send_secs, 12);
    assert!(parsed.block_remote_images);
    assert_eq!(parsed.reader_zoom_percent, 100);
    assert!(parsed.single_key_shortcuts);

    let legacy_bundle_toml = r#"
version = 1

[preferences]
theme_id = "midnight"
undo_send_secs = 12
block_remote_images = true
allowed_remote_senders = ["legacy@example.com"]
"#;
    let bundle =
        parse_settings_bundle(legacy_bundle_toml).expect("legacy settings bundle should parse");
    assert_eq!(bundle.version, SETTINGS_BACKUP_VERSION);
    assert_eq!(bundle.preferences.theme_id, "midnight");
    assert_eq!(bundle.preferences.undo_send_secs, 12);
    assert!(bundle.preferences.block_remote_images);
    assert_eq!(bundle.preferences.reader_zoom_percent, 100);
}

#[test]
fn legacy_app_icon_toml_is_ignored_compatibly() {
    let legacy_prefs_toml = r#"
theme_id = "rose"
ui_text_scale_percent = 110
app_icon = "default"
"#;
    let parsed: AppPreferences =
        toml::from_str(legacy_prefs_toml).expect("legacy app_icon toml should parse");
    assert_eq!(parsed.theme_id, "rose");
    assert_eq!(parsed.ui_text_scale_percent, 110);
    assert_eq!(parsed.app_icon, "default");
    assert!(parsed.block_remote_images);

    let legacy_bundle_toml = r#"
version = 1

[preferences]
theme_id = "rose"
ui_text_scale_percent = 110
app_icon = "default"
"#;
    let bundle = parse_settings_bundle(legacy_bundle_toml)
        .expect("legacy settings bundle with app_icon should parse");
    assert_eq!(bundle.version, SETTINGS_BACKUP_VERSION);
    assert_eq!(bundle.preferences.theme_id, "rose");
    assert_eq!(bundle.preferences.ui_text_scale_percent, 110);
    assert_eq!(bundle.preferences.app_icon, "default");

    // 已知变体保留，未知或非规范写法经 sanitize() 规范化/回落 "default"。
    for variant in VALID_APP_ICONS {
        let mut prefs = AppPreferences {
            app_icon: format!("  {}  ", variant.to_ascii_uppercase()),
            ..AppPreferences::default()
        };
        prefs.sanitize();
        assert_eq!(prefs.app_icon, *variant);
    }
    let mut unknown = AppPreferences {
        app_icon: "nonexistent-icon".to_string(),
        ..AppPreferences::default()
    };
    unknown.sanitize();
    assert_eq!(unknown.app_icon, "default");
}

#[test]
fn discovered_import_ignores_skipped_accounts() {
    let dir = std::env::temp_dir().join(format!("hylki-skip-import-{}", std::process::id()));
    let existing = AccountConfig {
        id: 1,
        email: "same@example.invalid".to_string(),
        ..AccountConfig::default()
    };
    let skipped = AccountConfig {
        id: 99,
        email: " SAME@example.invalid ".to_string(),
        imap_host: "attacker.invalid".to_string(),
        ..AccountConfig::default()
    };
    let (merged, added) = crate::cache::merge_imported_accounts(
        std::slice::from_ref(&existing),
        std::slice::from_ref(&skipped),
    );
    assert_eq!(added, 0);
    assert!(validate_discovered_account_import(&dir, &[existing], &[skipped], &merged).is_ok());
}

#[test]
fn backup_rejects_duplicate_ids_before_any_write() {
    let dir = std::env::temp_dir().join(format!("hylki-duplicate-id-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let original = AppPreferences::default();
    save_preferences_in(&dir, &original).unwrap();
    let account = AccountConfig {
        id: 5,
        email: "duplicate@example.invalid".to_string(),
        ..AccountConfig::default()
    };
    let mut changed = original.clone();
    changed.theme_id = "changed".to_string();
    let bundle = SettingsBackupBundle {
        version: SETTINGS_BACKUP_VERSION,
        preferences: changed,
        accounts: vec![account.clone(), account],
    };
    assert!(import_settings_bundle_in(&dir, &bundle).is_err());
    assert_eq!(load_preferences_in(&dir).unwrap(), original);
    assert!(!accounts_file_in(&dir).exists());
    let _ = fs::remove_dir_all(&dir);
}

// ---- WP-05 ----

/// WP-05：空偏好文件反序列化后应与 `AppPreferences::default()` 完全一致。
#[test]
fn wp05_empty_preferences_file_yields_defaults() {
    let base = std::env::temp_dir().join("hylki test wp05 空偏好默认");
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();
    fs::write(preferences_file_in(&base), "").expect("write empty prefs");
    let parsed = load_preferences_in(&base).expect("load empty file");
    assert_eq!(parsed, AppPreferences::default());
    let _ = fs::remove_dir_all(&base);
}

/// 专注模式全部布尔默认值（含 2 个 Windows 专属行为位），共 34 项。
#[test]
fn wp05_focus_mode_defaults_match_linux() {
    let p = AppPreferences::default();
    // 分组 1 专注模式（enabled 为运行时状态不持久化）。
    assert!(!p.focus_start_enabled); // start_focused
                                     // Windows 专属：隐藏侧边栏 / 隐藏列表窗格。
    assert!(p.focus_hide_sidebar);
    assert!(p.focus_hide_list);
    // 分组 2 侧边栏。
    assert!(p.focus_rail_sidebar);
    assert!(p.focus_unread_counts);
    assert!(p.focus_rail_dots);
    assert!(!p.focus_hover_expand);
    assert!(p.focus_hide_accounts);
    assert!(p.focus_fold_accounts);
    assert!(!p.focus_click_folds);
    assert!(p.focus_fold_unified);
    // 分组 3 统一视图。
    assert!(p.focus_show_inboxes);
    assert!(p.focus_unified_starred);
    assert!(p.focus_unified_sent);
    assert!(p.focus_unified_drafts);
    assert!(p.focus_unified_archive);
    assert!(p.focus_unified_junk);
    assert!(p.focus_unified_trash);
    assert!(p.focus_unified_snoozed);
    // 分组 4 分区。
    assert!(p.focus_show_favorites);
    assert!(p.focus_show_filters);
    assert!(p.focus_show_tags);
    assert!(p.focus_show_contacts);
    assert!(p.focus_show_attachments);
    // 分组 5 消息列表。
    assert_eq!(p.focus_layout, "automatic");
    assert!(!p.focus_column_headings);
    assert_eq!(p.focus_preview_lines, 0);
    assert!(p.focus_list_header);
    assert!(p.focus_hide_avatars);
    assert!(!p.focus_hide_subject);
    assert!(!p.focus_tags_below);
    assert!(p.focus_hide_stars);
    assert!(p.focus_hide_attachment_icons);
    // 分组 6 阅读（旧字段复用：reader_toolbar / reader_view）。
    assert!(p.focus_fold_toolbar); // reader_toolbar
    assert!(p.focus_reader_view); // reader_view
}

/// WP-05：旧版 preferences.toml（仅有 5 个旧专注字段、无新字段）加载后
/// 新字段按默认值补齐，旧值保持不变（兼容映射不丢用户数据）。
#[test]
fn wp05_legacy_focus_fields_keep_values_and_fill_new_defaults() {
    let base = std::env::temp_dir().join("hylki test wp05 旧专注字段");
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();
    fs::write(
        preferences_file_in(&base),
        "focus_start_enabled = true\nfocus_reader_view = false\nfocus_hide_sidebar = false\n",
    )
    .expect("write legacy prefs");
    let p = load_preferences_in(&base).expect("load legacy file");
    assert!(p.focus_start_enabled);
    assert!(!p.focus_reader_view);
    assert!(!p.focus_hide_sidebar);
    // 新字段回落默认值。
    assert!(p.focus_list_header);
    assert!(p.focus_unified_starred);
    assert_eq!(p.focus_layout, "automatic");
    let _ = fs::remove_dir_all(&base);
}

/// WP-05：黑名单添加 / 移除与邮箱、域名（含子域）匹配语义。
#[test]
fn wp05_blocked_senders_add_remove_and_matching() {
    let mut p = AppPreferences::default();
    assert!(p.blocked_senders.is_empty());
    assert!(!p.is_sender_blocked("News <news@spam.example.com>"));

    // 完整邮箱：大小写归一去重。
    assert_eq!(
        p.block_sender("Spam <News@SPAM.example.com>").as_deref(),
        Some("news@spam.example.com")
    );
    assert_eq!(p.blocked_senders.len(), 1);
    assert_eq!(
        p.block_sender("news@spam.example.com").as_deref(),
        Some("news@spam.example.com")
    );
    assert_eq!(p.blocked_senders.len(), 1, "重复添加不产生重复项");

    // 完整邮箱只精确匹配该地址，不放宽到整个域。
    assert!(p.is_sender_blocked("News@Spam.example.com"));
    assert!(!p.is_sender_blocked("bob@spam.example.com"));

    // 裸域名：匹配该域及子域，不匹配相似域。
    assert_eq!(
        p.block_sender("Spam <dan@SPAM.example.com>").as_deref(),
        Some("dan@spam.example.com")
    );
    assert_eq!(
        p.block_sender("spam.example.com").as_deref(),
        Some("spam.example.com")
    );
    assert_eq!(
        p.block_sender("Example.ORG").as_deref(),
        Some("example.org")
    );
    assert!(p.is_sender_blocked("bob@spam.example.com"));
    assert!(p.is_sender_blocked("alice@sub.spam.example.com"));
    assert!(p.is_sender_blocked("dan@example.ORG"));
    assert!(!p.is_sender_blocked("eve@notspam.example.com"));
    assert!(!p.is_sender_blocked("bad@example.org.evil.com"));

    // 无效条目拒绝。
    assert_eq!(p.block_sender("   "), None);
    assert_eq!(p.block_sender("user@"), None);
    assert_eq!(p.block_sender("a@"), None);
    assert_eq!(p.block_sender("@spam.com"), None);
    assert_eq!(p.block_sender("foo bar"), None);
    assert_eq!(p.block_sender("a b@spam.com"), None);
    assert_eq!(p.block_sender("path/to"), None);
    assert_eq!(p.block_sender(".spam.com"), None);
    assert_eq!(p.block_sender("spam.com."), None);
    assert_eq!(p.block_sender("spam..com"), None);
    assert_eq!(p.block_sender("a@localhost"), None);
    assert_eq!(p.block_sender("a@.spam.com"), None);
    assert_eq!(p.block_sender("a@b@spam.com"), None);
    assert!(!p.is_sender_blocked(""));

    // 规范化合法输入。
    assert_eq!(p.block_sender("spam.com").as_deref(), Some("spam.com"));
    assert_eq!(
        p.block_sender("User <Spam@Example.COM>").as_deref(),
        Some("spam@example.com")
    );
    assert!(p.unblock_sender("spam.com"));
    assert!(p.unblock_sender("spam@example.com"));

    // 移除。
    assert!(p.unblock_sender("News@Spam.example.com"));
    assert!(!p.unblock_sender("missing@example.com"));
    assert_eq!(
        p.blocked_senders,
        vec!["dan@spam.example.com", "spam.example.com", "example.org"]
    );
    assert!(!p.is_sender_blocked("dan@other.org"));
}

/// WP-05：工具栏布局 place / move_within / sanitize 与配置往返。
#[test]
fn wp05_reader_toolbar_layout_place_and_roundtrip() {
    let mut t = ReaderToolbarLayout::default();
    // 默认左组已满：加入左组无效。
    t.place(ToolbarItem::Print, Some(ToolbarSide::Left), 0);
    assert_eq!(t.left.first(), Some(&ToolbarItem::Reply));
    assert!(t.right.contains(&ToolbarItem::Print));
    // 隐藏再放回左组首位。
    t.place(ToolbarItem::Star, None, 0);
    assert_eq!(t.side(ToolbarItem::Star), None);
    assert_eq!(t.hidden(), vec![ToolbarItem::Star]);
    t.place(ToolbarItem::Star, Some(ToolbarSide::Left), 0);
    assert_eq!(t.left.first(), Some(&ToolbarItem::Star));
    assert_eq!(t.left.len(), ReaderToolbarLayout::LEFT_MAX);
    // 组内移动。
    t.move_within(ToolbarItem::Star, 1);
    assert_eq!(t.left[1], ToolbarItem::Star);
    // 越界不动。
    t.move_within(ToolbarItem::Star, -5);
    assert_eq!(t.left[1], ToolbarItem::Star);
    t.move_within(ToolbarItem::Star, -1);
    assert_eq!(t.left.first(), Some(&ToolbarItem::Star));
    // 未知名跳过 + 左组截断。
    let mut keys: Vec<String> = ToolbarItem::ALL
        .iter()
        .map(|i| i.key().to_string())
        .collect();
    keys.insert(0, "bogus".to_string());
    let layout = ReaderToolbarLayout::from_keys(&keys, &[]);
    assert_eq!(layout.left.len(), ReaderToolbarLayout::LEFT_MAX);
    assert!(layout.right.is_empty());
    assert_eq!(layout.hidden().len(), 6);
    // 往返：left/right keys 再解析保持不变。
    let defaults = ReaderToolbarLayout::default();
    let left_keys: Vec<String> = defaults.left.iter().map(|i| i.key().to_string()).collect();
    let right_keys: Vec<String> = defaults.right.iter().map(|i| i.key().to_string()).collect();
    assert_eq!(
        ReaderToolbarLayout::from_keys(&left_keys, &right_keys),
        defaults
    );
}

/// WP-05：列表列 from_keys 始终保留主题列并去重。
#[test]
fn wp05_list_columns_from_keys_keeps_subject() {
    let defaults = ListColumn::to_keys(&ListColumn::DEFAULT);
    assert_eq!(ListColumn::from_keys(&defaults).len(), 7);
    // 无主题列时插到发件人之后。
    let keys = vec!["star".to_string(), "sender".to_string(), "date".to_string()];
    let shown = ListColumn::from_keys(&keys);
    assert_eq!(
        shown,
        vec![
            ListColumn::Star,
            ListColumn::Sender,
            ListColumn::Subject,
            ListColumn::Date,
        ]
    );
    // 未知名跳过 + 去重。
    let dup = vec!["star".to_string(), "star".to_string(), "bogus".to_string()];
    let shown = ListColumn::from_keys(&dup);
    assert_eq!(shown, vec![ListColumn::Subject, ListColumn::Star]);
}

/// WP-05：通知按钮最多 3 个，from_list 截断与往返。
#[test]
fn wp05_notification_buttons_max_three() {
    let d = NotificationButtons::default();
    assert_eq!(d.count(), 3);
    assert!(d.full());
    assert!(d.row_sensitive(NotificationButton::MarkRead));
    assert!(!d.row_sensitive(NotificationButton::Reply));

    // 超过 3 个按 ALL 顺序截断。
    let names: Vec<String> = NotificationButton::ALL
        .iter()
        .map(|b| b.key().to_string())
        .collect();
    let parsed = NotificationButtons::from_list(&names);
    assert_eq!(parsed.count(), 3);
    assert!(parsed.get(NotificationButton::MarkRead));
    assert!(parsed.get(NotificationButton::Archive));
    assert!(parsed.get(NotificationButton::Delete));
    assert!(!parsed.get(NotificationButton::Reply));

    // to_list 往返。
    let mut custom = NotificationButtons::default();
    custom.set(NotificationButton::Archive, false);
    custom.set(NotificationButton::Reply, true);
    let back = NotificationButtons::from_list(&custom.to_list());
    assert_eq!(back, custom);
    // 未知名跳过。
    let junk = vec!["bogus".to_string(), "reply".to_string()];
    let parsed = NotificationButtons::from_list(&junk);
    assert!(parsed.get(NotificationButton::Reply));
    assert_eq!(parsed.count(), 1);
}

/// WP-05：本地数据目录占用统计与容量格式化。
#[test]
fn wp05_storage_stats_and_format_bytes() {
    let base = std::env::temp_dir().join("hylki test wp05 存储统计");
    let _ = fs::remove_dir_all(&base);
    assert_eq!(
        storage_stats_in(&base),
        StorageStats {
            total_bytes: 0,
            file_count: 0
        }
    );
    fs::create_dir_all(base.join("avatars")).unwrap();
    fs::write(base.join("kitemail-cache.db"), [0u8; 1024]).unwrap();
    fs::write(base.join("avatars").join("a.png"), [0u8; 512]).unwrap();
    let stats = storage_stats_in(&base);
    assert_eq!(stats.file_count, 2);
    assert_eq!(stats.total_bytes, 1536);
    let _ = fs::remove_dir_all(&base);

    assert_eq!(format_bytes(512), "512 B");
    assert_eq!(format_bytes(1024), "1.0 KB");
    assert_eq!(format_bytes(1536), "1.5 KB");
    assert_eq!(format_bytes(1024 * 1024), "1.0 MB");
}

/// WP-06：账号高阶配置与 8 个新增设置分类配置序列化往返及旧配置向后兼容。
#[test]
fn wp06_account_advanced_and_new_prefs_roundtrip_and_compat() {
    assert!(default_server_saves_sent_for_email("user@gmail.com"));
    assert!(default_server_saves_sent_for_email("user@outlook.com"));
    assert!(!default_server_saves_sent_for_email("user@company.example"));

    let acc = AccountConfig {
        quota_used_bytes: Some(1_200_000_000),
        quota_total_bytes: Some(15_000_000_000),
        aliases: vec![SendAsAlias {
            name: "Sales".to_string(),
            email: "sales@example.com".to_string(),
            reply_to: "support@example.com".to_string(),
            is_default: true,
        }],
        signatures: vec![
            NamedSignature {
                name: "商务".to_string(),
                body: "<b>Best</b>".to_string(),
                is_html: true,
            },
            NamedSignature {
                name: "简短".to_string(),
                body: "Thx".to_string(),
                is_html: false,
            },
        ],
        default_new_signature: Some(0),
        default_reply_signature: Some(1),
        special_folders: SpecialFoldersConfig {
            sent: "Sent".to_string(),
            drafts: "Drafts".to_string(),
            trash: "Trash".to_string(),
            junk: "Junk".to_string(),
            archive: "Archive".to_string(),
            server_saves_sent: true,
        },
        sync_interval_minutes: Some(5),
        download_window_days: 90,
        auto_empty_trash_days: 14,
        auto_empty_junk_days: 7,
        hidden_folders: vec!["[Gmail]/Important".to_string()],
        ..Default::default()
    };

    let toml_str = toml::to_string(&acc).unwrap();
    let back: AccountConfig = toml::from_str(&toml_str).unwrap();
    assert_eq!(back, acc);

    let prefs = AppPreferences {
        openpgp_wkd_lookup: true,
        cloud_auto_upload_threshold_mb: 50,
        translation_engine: "deepl".to_string(),
        translation_libre_url: "http://127.0.0.1:5000".to_string(),
        translation_region: "eastasia".to_string(),
        translation_openai_preset: "custom:1".to_string(),
        translation_custom_endpoints: vec![CustomTranslationEndpoint {
            id: 1,
            name: "公司网关".to_string(),
            api_url: "https://llm.example.com/v1".to_string(),
            model: "qwen-max".to_string(),
            prompt: "Translate to {{target}}.".to_string(),
        }],
        translation_model: "gpt-4o-mini".to_string(),
        translation_prompt: "Translate into {{target}}.".to_string(),
        mcp_enabled: true,
        mcp_allow_draft: true,
        ..Default::default()
    };
    let prefs_toml = toml::to_string(&prefs).unwrap();
    let prefs_back: AppPreferences = toml::from_str(&prefs_toml).unwrap();
    assert_eq!(prefs_back, prefs);

    // 空 TOML 与含已移除冗余字段（encrypt_stored_mail）的旧版 TOML 均应兼容反序列化。
    let legacy: AppPreferences = toml::from_str("encrypt_stored_mail = true\n").unwrap();
    assert_eq!(legacy.cloud_auto_upload_threshold_mb, 25);
    assert_eq!(legacy.mcp_socket_path, r"\\.\pipe\kitemail-mcp");
    assert_eq!(legacy.translation_openai_preset, "deepseek");
    assert_eq!(legacy.translation_libre_url, "");
    assert!(legacy.translation_custom_endpoints.is_empty());
    assert_eq!(legacy.translation_region, "");
    assert_eq!(legacy.translation_model, "");
    assert_eq!(legacy.translation_prompt, "");
}

#[test]
fn resolve_data_dir_handles_env_portable_and_installed_modes() {
    let exe_dir = Path::new(r"D:\Tools\KiteMailPortable");
    let local_app_data = Path::new(r"C:\Users\Alice\AppData\Local");

    assert_eq!(
        resolve_data_dir(
            Some(r"E:\CustomData"),
            true,
            Some(exe_dir),
            Some(local_app_data),
        ),
        PathBuf::from(r"E:\CustomData")
    );
    assert_eq!(
        resolve_data_dir(Some("   "), true, Some(exe_dir), Some(local_app_data)),
        PathBuf::from(r"D:\Tools\KiteMailPortable\data")
    );
    assert_eq!(
        resolve_data_dir(None, false, Some(exe_dir), Some(local_app_data)),
        PathBuf::from(r"C:\Users\Alice\AppData\Local\KiteMail")
    );
}

#[test]
fn storage_config_and_account_dir_normalization_work() {
    let base = std::env::temp_dir().join(format!("hylki-storage-cfg-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);

    // 缺失 storage.toml 时默认使用 `<app_data_dir>/mail`。
    assert_eq!(resolve_mail_data_dir_in(&base), base.join("mail"));

    // 相对路径相对 app_data_dir 解析。
    save_storage_config_in(
        &base,
        &StorageConfig {
            mail_data_dir: Some("custom-mail".to_string()),
        },
    )
    .unwrap();
    assert_eq!(resolve_mail_data_dir_in(&base), base.join("custom-mail"));

    // 绝对路径原样生效，空值回退默认。
    let custom_abs = base.join("external_mail_root");
    save_storage_config_in(
        &base,
        &StorageConfig {
            mail_data_dir: Some(custom_abs.to_string_lossy().into_owned()),
        },
    )
    .unwrap();
    assert_eq!(resolve_mail_data_dir_in(&base), custom_abs);

    save_storage_config_in(
        &base,
        &StorageConfig {
            mail_data_dir: None,
        },
    )
    .unwrap();
    assert_eq!(resolve_mail_data_dir_in(&base), base.join("mail"));

    // 账号目录名规范化与防冲突测试。
    assert_eq!(
        normalize_email_storage_dir("  User.Name@Outlook.COM "),
        "user.name@outlook.com"
    );
    assert_eq!(normalize_email_storage_dir("a:b/c*d"), "a_b_c_d");
    assert_eq!(normalize_email_storage_dir("CON"), "_con");
    assert!(!is_valid_single_dir_name("../escape"));
    assert!(!is_valid_single_dir_name("a/b"));
    assert!(!is_valid_single_dir_name("aux"));
    assert!(is_valid_single_dir_name("zjlkim@outlook.com"));

    assert_eq!(
        sanitize_windows_filename("周报 Q3/四季度:评审?", "attachment"),
        "周报 Q3_四季度_评审_"
    );
    assert_eq!(sanitize_windows_filename("CON", "attachment"), "_CON");
    assert_eq!(sanitize_windows_filename(" . .. ", "fallback"), "fallback");

    let a1 = AccountConfig {
        id: 1,
        email: "dup@example.com".to_string(),
        ..Default::default()
    };
    let a2 = AccountConfig {
        id: 2,
        email: "DUP@example.com".to_string(),
        ..Default::default()
    };
    let all = vec![a1.clone(), a2.clone()];
    assert_eq!(resolve_account_storage_dir(&a1, &all), "dup@example.com");
    assert_eq!(resolve_account_storage_dir(&a2, &all), "dup@example.com_2");

    // 组合空间统计在默认嵌套目录下不应重复计算 mail 子目录。
    let acc_dir = resolve_mail_data_dir_in(&base).join("dup@example.com");
    fs::create_dir_all(&acc_dir).unwrap();
    fs::write(global_db_in(&base), [0u8; 400]).unwrap();
    fs::write(acc_dir.join("mail.db"), [0u8; 1024]).unwrap();
    save_accounts_in(&base, std::slice::from_ref(&a1)).unwrap();

    let summary = app_storage_summary_in(&base);
    assert!(!summary.is_custom_mail_dir);
    assert_eq!(summary.mail_stats.total_bytes, 1024);
    assert_eq!(summary.per_account.len(), 1);
    assert_eq!(summary.per_account[0].stats.total_bytes, 1024);
    assert!(summary.config_stats.total_bytes < 1024);

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn known_instances_registry_dedupes_prunes_and_guards_bidirectional_secrets() {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!(
        "hylki-known-instances-{}-{unique}",
        std::process::id()
    ));
    let installed = base.join("installed");
    let portable_a = base.join("portable_a");
    let portable_b = base.join("portable_b");
    let stale = base.join("deleted_portable");
    fs::create_dir_all(&installed).unwrap();
    fs::create_dir_all(&portable_a).unwrap();
    fs::create_dir_all(&portable_b).unwrap();
    fs::create_dir_all(&stale).unwrap();

    let make_acc = |id: u32, email: &str| AccountConfig {
        id,
        email: email.to_string(),
        ..Default::default()
    };

    // 1. 注册并去重，且无变化时不重写（或保持内容一致），不存在目录会被自动清理。
    register_known_data_dir_in(&installed, &stale).unwrap();
    register_known_data_dir_in(&installed, &portable_a).unwrap();
    register_known_data_dir_in(&installed, &portable_a).unwrap();
    register_known_data_dir_in(&installed, &portable_b).unwrap();
    fs::remove_dir_all(&stale).unwrap();
    register_known_data_dir_in(&installed, &portable_a).unwrap();

    let dirs = list_known_data_dirs_in(&installed, &installed);
    assert_eq!(dirs.len(), 3);
    let raw_after = read_known_instances_raw(&installed);
    assert_eq!(raw_after.len(), 2);

    // 2. 配置账号：
    // - installed: id=1 (alice), id=2 (shared_id_diff_email)
    // - portable_a: id=3 (alice), id=2 (bob) -> id=2 与 installed 邮箱冲突
    // - portable_b: id=4 (alice)
    save_accounts_in(
        &installed,
        &[
            make_acc(1, "Alice@Outlook.com"),
            make_acc(2, "InstalledOnly@Example.com"),
        ],
    )
    .unwrap();
    save_accounts_in(
        &portable_a,
        &[
            make_acc(3, "alice@outlook.com"),
            make_acc(2, "bob@test.com"),
        ],
    )
    .unwrap();
    save_accounts_in(&portable_b, &[make_acc(4, "ALICE@OUTLOOK.COM")]).unwrap();

    // 安装版删除 alice(1) -> portable_a/portable_b 仍用 alice
    assert_eq!(
        collect_peer_secret_usage_in(&installed, &installed, 1, "alice@outlook.com"),
        PeerSecretUsage {
            email_in_use_elsewhere: true,
            legacy_id_in_use_by_peer: false,
        }
    );

    // 便携版 B 删除 alice(4) -> installed/portable_a 仍用 alice
    assert_eq!(
        collect_peer_secret_usage_in(&installed, &portable_b, 4, "alice@outlook.com"),
        PeerSecretUsage {
            email_in_use_elsewhere: true,
            legacy_id_in_use_by_peer: false,
        }
    );

    // 安装版删除 InstalledOnly(2) -> 邮箱无人共用，但 portable_a 也使用了 account_id=2
    assert_eq!(
        collect_peer_secret_usage_in(&installed, &installed, 2, "InstalledOnly@Example.com"),
        PeerSecretUsage {
            email_in_use_elsewhere: false,
            legacy_id_in_use_by_peer: true,
        }
    );

    // 只在 installed(1) 与 portable_a(3)、portable_b(4) 中存在且无冲突的 alice 旧版 ID
    assert_eq!(
        non_conflicting_legacy_ids_for_email_in(&installed, &portable_a, "alice@outlook.com"),
        vec![1, 3, 4]
    );
    // id=2 同时被两个不同邮箱使用，因此 InstalledOnly 和 bob 的无冲突旧 ID 列表都必须排除 id=2
    assert!(non_conflicting_legacy_ids_for_email_in(
        &installed,
        &installed,
        "InstalledOnly@Example.com"
    )
    .is_empty());

    // 若从 portable_a 与 portable_b 移除 alice 后再删 installed(1)，应彻底可删
    save_accounts_in(&portable_a, &[make_acc(2, "bob@test.com")]).unwrap();
    save_accounts_in(&portable_b, &[]).unwrap();
    assert_eq!(
        collect_peer_secret_usage_in(&installed, &installed, 1, "alice@outlook.com"),
        PeerSecretUsage {
            email_in_use_elsewhere: false,
            legacy_id_in_use_by_peer: false,
        }
    );

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn account_default_signature_respects_none_and_reply_selection() {
    let sigs = vec![
        NamedSignature {
            name: "商务".to_string(),
            body: "商务签名".to_string(),
            is_html: false,
        },
        NamedSignature {
            name: "简短".to_string(),
            body: "<p>简短签名</p>".to_string(),
            is_html: true,
        },
    ];

    // 即使存在签名列表（甚至旧字段非空），选择「不使用签名」(None) 也必须返回空。
    let none_acc = AccountConfig {
        signature: "旧签名".to_string(),
        signatures: sigs.clone(),
        default_new_signature: None,
        default_reply_signature: None,
        ..Default::default()
    };
    assert_eq!(none_acc.primary_signature(), (String::new(), false));
    assert_eq!(none_acc.reply_signature(), (String::new(), false));

    // 分别指定新邮件与回复/转发默认签名。
    let split_acc = AccountConfig {
        signatures: sigs.clone(),
        default_new_signature: None,
        default_reply_signature: Some(1),
        ..Default::default()
    };
    assert_eq!(split_acc.primary_signature(), (String::new(), false));
    assert_eq!(
        split_acc.reply_signature(),
        ("<p>简短签名</p>".to_string(), true)
    );

    let new_only_acc = AccountConfig {
        signatures: sigs,
        default_new_signature: Some(0),
        default_reply_signature: None,
        ..Default::default()
    };
    assert_eq!(
        new_only_acc.primary_signature(),
        ("商务签名".to_string(), false)
    );
    assert_eq!(new_only_acc.reply_signature(), (String::new(), false));

    // 尚未迁移命名签名列表时，保留旧的单签名回退。
    let legacy_acc = AccountConfig {
        signature: "旧纯文本签名".to_string(),
        ..Default::default()
    };
    assert_eq!(
        legacy_acc.primary_signature(),
        ("旧纯文本签名".to_string(), false)
    );
    assert_eq!(
        legacy_acc.reply_signature(),
        ("旧纯文本签名".to_string(), false)
    );
}

#[test]
fn legacy_signature_above_quote_false_migrates_once_then_preserves_choice() {
    let base = std::env::temp_dir().join("hylki test 签名位置一次性迁移");
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();

    // 模拟 WP-04 之前生成的配置：显式落盘了 signature_above_quote = false 且无迁移标记。
    fs::write(
        preferences_file_in(&base),
        "theme_id = \"default\"\nsignature_above_quote = false\n",
    )
    .expect("write legacy prefs");

    let migrated = load_preferences_in(&base).expect("load legacy prefs");
    assert!(migrated.signature_above_quote);
    assert!(migrated.signature_above_quote_default_applied);

    // 迁移后若用户再次显式改回「在引用内容下方」，后续加载必须保留用户选择。
    let mut user_below = migrated.clone();
    user_below.signature_above_quote = false;
    save_preferences_in(&base, &user_below).expect("save user choice");

    let reloaded = load_preferences_in(&base).expect("reload user choice");
    assert!(!reloaded.signature_above_quote);
    assert!(reloaded.signature_above_quote_default_applied);

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn legacy_thread_newest_first_false_migrates_once_then_preserves_choice() {
    let base = std::env::temp_dir().join("hylki test 会话倒序一次性迁移");
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();

    // 模拟旧版配置：显式落盘了 thread_newest_first = false 且无迁移标记。
    fs::write(
        preferences_file_in(&base),
        "theme_id = \"default\"\nthread_newest_first = false\n",
    )
    .expect("write legacy prefs");

    let migrated = load_preferences_in(&base).expect("load legacy prefs");
    assert!(migrated.thread_newest_first);
    assert!(migrated.thread_newest_first_default_applied);

    // 迁移后若用户再次显式关闭「按最新回复置顶排列会话卡片」，后续加载必须保留用户选择。
    let mut user_oldest = migrated.clone();
    user_oldest.thread_newest_first = false;
    save_preferences_in(&base, &user_oldest).expect("save user choice");

    let reloaded = load_preferences_in(&base).expect("reload user choice");
    assert!(!reloaded.thread_newest_first);
    assert!(reloaded.thread_newest_first_default_applied);

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn app_lock_preferences_backward_compat_and_backup_excludes_passcode() {
    let base =
        std::env::temp_dir().join(format!("hylki-app-lock-prefs-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();

    fs::write(preferences_file_in(&base), "theme_id = \"default\"\n").unwrap();
    let loaded = load_preferences_in(&base).expect("load legacy prefs without app_lock");
    assert_eq!(loaded.app_lock_idle_minutes, 15);
    assert_eq!(loaded.app_lock_background_timeout, "5");
    assert!(loaded.app_lock_on_system_lock);

    assert_eq!(normalize_app_lock_idle_minutes(0), 0);
    assert_eq!(normalize_app_lock_idle_minutes(30), 30);
    assert_eq!(normalize_app_lock_idle_minutes(999), 15);
    assert_eq!(
        normalize_app_lock_background_timeout("immediate"),
        "immediate"
    );
    assert_eq!(normalize_app_lock_background_timeout("never"), "never");
    assert_eq!(normalize_app_lock_background_timeout("bogus"), "5");

    let exported = export_settings_bundle_in(&base).expect("export bundle");
    assert!(!exported.contains("passcode"));
    assert!(!exported.contains("hash"));

    let _ = fs::remove_dir_all(&base);
}

/// 审计第 7 项：隐藏状态的键是「账号 ID + 远端完整路径」，同名不同路径互不影响。
#[test]
fn hidden_folder_key_is_account_plus_remote_path() {
    let mut a = AccountConfig {
        id: 1,
        email: "a@example.com".to_string(),
        ..Default::default()
    };
    let mut b = AccountConfig {
        id: 2,
        email: "b@example.com".to_string(),
        ..Default::default()
    };

    // 两个账号都有名为 2024 的文件夹，但远端完整路径不同。
    assert!(a.set_folder_hidden("Work/2024", true));
    assert!(b.set_folder_hidden("Archive/2024", true));
    assert!(a.is_folder_hidden("Work/2024"));
    assert!(!a.is_folder_hidden("Archive/2024"));
    assert!(b.is_folder_hidden("Archive/2024"));
    assert!(!b.is_folder_hidden("Work/2024"));

    // 同路径重复写入不产生变化，恢复后该账号另一条记录保留。
    assert!(!a.set_folder_hidden("Work/2024", true));
    assert!(a.set_folder_hidden("Work/2025", true));
    assert!(a.set_folder_hidden("Work/2024", false));
    assert!(!a.is_folder_hidden("Work/2024"));
    assert!(a.is_folder_hidden("Work/2025"));
    assert!(!a.set_folder_hidden("Work/2024", false));

    // 整账号恢复只影响自己。
    assert!(a.clear_hidden_folders());
    assert!(a.hidden_folders.is_empty());
    assert!(b.is_folder_hidden("Archive/2024"));
    assert!(!a.clear_hidden_folders());
}

/// 审计第 7 项：旧偏好记录按账号合并进账号配置并去重。
#[test]
fn legacy_sidebar_hidden_folders_merge_per_account_and_dedupe() {
    let mut accounts = vec![
        AccountConfig {
            id: 1,
            email: "a@example.com".to_string(),
            // 账号配置里已有该路径：迁移只补齐缺失项，不产生重复。
            hidden_folders: vec!["Work/2024".to_string()],
            ..Default::default()
        },
        AccountConfig {
            id: 2,
            email: "b@example.com".to_string(),
            ..Default::default()
        },
    ];
    let prefs = AppPreferences {
        sidebar_hidden_folders: vec![
            SidebarFolderRef {
                account_id: 1,
                path: "Work/2024".to_string(),
            },
            SidebarFolderRef {
                account_id: 1,
                path: "Work/2025".to_string(),
            },
            // 同一账号的重复旧记录。
            SidebarFolderRef {
                account_id: 1,
                path: "Work/2025".to_string(),
            },
            SidebarFolderRef {
                account_id: 2,
                path: "Work/2025".to_string(),
            },
        ],
        ..Default::default()
    };

    let outcome = migrate_sidebar_hidden_folders(&mut accounts, &prefs);
    assert_eq!(outcome.migrated, 3);
    assert!(outcome.dropped.is_empty());
    assert_eq!(outcome.changed_account_ids, vec![1, 2]);
    // 两个账号各自的「Work/2025」互不影响，`Work/2024` 没有被写重。
    assert_eq!(accounts[0].hidden_folders, vec!["Work/2024", "Work/2025"]);
    assert_eq!(accounts[1].hidden_folders, vec!["Work/2025"]);
    // 迁移阶段不动旧偏好。
    assert_eq!(prefs.sidebar_hidden_folders.len(), 4);
}

/// 审计第 7 项：账号配置全部已是目标状态时不需要落盘，但仍按「已迁移」处理。
#[test]
fn legacy_hidden_folders_already_present_needs_no_write() {
    let mut accounts = vec![AccountConfig {
        id: 1,
        email: "a@example.com".to_string(),
        hidden_folders: vec!["Work/2024".to_string()],
        ..Default::default()
    }];
    let mut prefs = AppPreferences {
        sidebar_hidden_folders: vec![SidebarFolderRef {
            account_id: 1,
            path: "Work/2024".to_string(),
        }],
        ..Default::default()
    };

    let outcome = migrate_sidebar_hidden_folders(&mut accounts, &prefs);
    assert_eq!(outcome.migrated, 1);
    assert!(outcome.changed_account_ids.is_empty());
    assert!(outcome.dropped.is_empty());

    // 无账号改动也说明旧记录已处理完，落盘成功后可以清理。
    commit_hidden_folder_migration(&mut prefs);
    assert!(prefs.sidebar_hidden_folders.is_empty());
}

/// 审计第 7 项：迁移成功后旧记录被清理，重复执行是幂等的。
#[test]
fn commit_clears_legacy_records_after_successful_save() {
    let mut accounts = vec![AccountConfig {
        id: 1,
        email: "a@example.com".to_string(),
        ..Default::default()
    }];
    let mut prefs = AppPreferences {
        sidebar_hidden_folders: vec![SidebarFolderRef {
            account_id: 1,
            path: "Work/2024".to_string(),
        }],
        ..Default::default()
    };

    let outcome = migrate_sidebar_hidden_folders(&mut accounts, &prefs);
    assert_eq!(outcome.changed_account_ids, vec![1]);
    // 模拟账号配置落盘成功，然后清理旧记录。
    commit_hidden_folder_migration(&mut prefs);
    assert!(prefs.sidebar_hidden_folders.is_empty());
    assert!(accounts[0].is_folder_hidden("Work/2024"));

    // 第二轮迁移读到空旧记录，什么都不做。
    let again = migrate_sidebar_hidden_folders(&mut accounts, &prefs);
    assert_eq!(again, HiddenFolderMigration::default());
}

/// 审计第 7 项：指向已删除账号的旧记录按策略丢弃，不影响其他账号。
#[test]
fn legacy_hidden_folders_for_missing_account_are_dropped() {
    let mut accounts = vec![AccountConfig {
        id: 1,
        email: "a@example.com".to_string(),
        ..Default::default()
    }];
    let mut prefs = AppPreferences {
        sidebar_hidden_folders: vec![
            SidebarFolderRef {
                account_id: 1,
                path: "Work/2024".to_string(),
            },
            SidebarFolderRef {
                account_id: 42,
                path: "Old/2024".to_string(),
            },
        ],
        ..Default::default()
    };

    let outcome = migrate_sidebar_hidden_folders(&mut accounts, &prefs);
    assert_eq!(outcome.migrated, 1);
    assert_eq!(
        outcome.dropped,
        vec![SidebarFolderRef {
            account_id: 42,
            path: "Old/2024".to_string(),
        }]
    );
    assert_eq!(accounts[0].hidden_folders, vec!["Work/2024"]);
    // 丢弃项也不留在账号配置里。
    assert!(!accounts[0].is_folder_hidden("Old/2024"));

    commit_hidden_folder_migration(&mut prefs);
    assert!(prefs.sidebar_hidden_folders.is_empty());
}

#[test]
fn atomic_write_preserves_target_on_error_and_concurrent_upserts_succeed() {
    let dir = std::env::temp_dir().join(format!("hylki-atomic-cfg-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let target = dir.join("prefs.toml");
    atomic_write_file(&dir, &target, "initial = true\n", "测试配置", false).unwrap();
    assert_eq!(fs::read_to_string(&target).unwrap(), "initial = true\n");

    // Replacing an existing directory at target path must fail without deleting it.
    let dir_target = dir.join("subdir_target");
    fs::create_dir_all(&dir_target).unwrap();
    assert!(atomic_write_file(&dir, &dir_target, "x", "测试配置", false).is_err());
    assert!(dir_target.is_dir());

    // Concurrent upserts must serialize cleanly and keep every account.
    let handles: Vec<_> = (1u32..=8)
        .map(|id| {
            let d = dir.clone();
            std::thread::spawn(move || {
                let acc = AccountConfig {
                    id,
                    email: format!("user{id}@example.com"),
                    ..AccountConfig::default()
                };
                upsert_account_in(&d, acc).unwrap();
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    let accounts = load_accounts_in(&dir).unwrap();
    assert_eq!(accounts.len(), 8);

    let _ = fs::remove_dir_all(&dir);
}

#[cfg(windows)]
#[test]
fn storage_stats_skips_windows_directory_junction_loops() {
    let dir = std::env::temp_dir().join(format!("hylki-junction-stats-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("sample.bin"), b"12345").unwrap();
    let junction = dir.join("loop");
    let output = std::process::Command::new("cmd")
        .arg("/C")
        .arg("mklink")
        .arg("/J")
        .arg(&junction)
        .arg(&dir)
        .output()
        .expect("invoke mklink /J");
    assert!(
        output.status.success(),
        "mklink /J failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stats = storage_stats_in(&dir);
    assert_eq!(stats.file_count, 1);
    assert_eq!(stats.total_bytes, 5);

    let _ = fs::remove_dir(&junction);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn dir_name_validation_and_unc_path_normalization() {
    for bad in [
        "a<b", "a>b", "a:b", "a\"b", "a|b", "a?b", "a*b", "a\x00b", "a\x1fb", "a\nb",
    ] {
        assert!(
            !is_valid_single_dir_name(bad),
            "expected reject for {bad:?}"
        );
    }
    assert!(is_valid_single_dir_name("alice@example.com"));

    assert_eq!(
        normalized_path_key(Path::new(r"\\?\UNC\Server\Share\Folder\")),
        r"\\server\share\folder"
    );
}

#[test]
fn preferences_sanitize_load_readonly_and_backup_import_security() {
    let dir = std::env::temp_dir().join(format!("hylki-pref-sec-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let legacy_toml = "theme_id = \"default\"\npage_size = 0\nreader_zoom_percent = 999\nui_text_scale_percent = 40\nwindow_width = -100.0\nsidebar_width = nan\nlist_width = inf\n";
    let prefs_path = preferences_file_in(&dir);
    fs::write(&prefs_path, legacy_toml).unwrap();

    let loaded = load_preferences_in(&dir).unwrap();
    assert_eq!(loaded.page_size, 10);
    assert_eq!(loaded.reader_zoom_percent, 250);
    assert_eq!(loaded.ui_text_scale_percent, 90);
    assert_eq!(loaded.window_width, None);
    assert_eq!(loaded.sidebar_width, None);
    assert_eq!(loaded.list_width, None);
    // load_preferences_in must not rewrite the file on disk.
    assert_eq!(fs::read_to_string(&prefs_path).unwrap(), legacy_toml);

    // import_settings_bundle_in rejects account.id == 0.
    let bad_bundle = SettingsBackupBundle {
        version: SETTINGS_BACKUP_VERSION,
        preferences: AppPreferences::default(),
        accounts: vec![AccountConfig {
            id: 0,
            email: "zero@example.com".to_string(),
            ..AccountConfig::default()
        }],
    };
    assert!(import_settings_bundle_in(&dir, &bad_bundle).is_err());

    // import_settings_bundle_in resets dangerous confirmation/MCP flags and sanitizes prefs.
    let import_prefs = AppPreferences {
        page_size: 99_999,
        mcp_enabled: true,
        filter_forward_delivery_confirmed: true,
        auto_empty_confirmed: true,
        ..Default::default()
    };
    let directly_sanitized = sanitize_imported_preferences(&import_prefs);
    assert_eq!(directly_sanitized.page_size, 1000);
    assert!(!directly_sanitized.mcp_enabled);
    assert!(!directly_sanitized.filter_forward_delivery_confirmed);
    assert!(!directly_sanitized.auto_empty_confirmed);

    let bundle = SettingsBackupBundle {
        version: SETTINGS_BACKUP_VERSION,
        preferences: import_prefs,
        accounts: Vec::new(),
    };
    let (returned_prefs, count) = import_settings_bundle_in(&dir, &bundle).unwrap();
    assert_eq!(count, 0);
    assert_eq!(returned_prefs, directly_sanitized);
    assert_eq!(returned_prefs.page_size, 1000);
    assert!(!returned_prefs.mcp_enabled);
    assert!(!returned_prefs.filter_forward_delivery_confirmed);
    assert!(!returned_prefs.auto_empty_confirmed);
    let restored = load_preferences_in(&dir).unwrap();
    assert_eq!(restored, returned_prefs);
    assert_eq!(restored.page_size, 1000);
    assert!(!restored.mcp_enabled);
    assert!(!restored.filter_forward_delivery_confirmed);
    assert!(!restored.auto_empty_confirmed);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn sanitize_clears_invalid_sidebar_unified_height() {
    for invalid in [-12.0, 0.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let mut prefs = AppPreferences {
            sidebar_unified_height: Some(invalid),
            ..AppPreferences::default()
        };
        prefs.sanitize();
        assert_eq!(prefs.sidebar_unified_height, None);
    }

    let mut valid_prefs = AppPreferences {
        sidebar_unified_height: Some(216.0),
        ..AppPreferences::default()
    };
    valid_prefs.sanitize();
    assert_eq!(valid_prefs.sidebar_unified_height, Some(216.0));
}

#[test]
fn manual_proxy_preferences_defaults_legacy_toml_and_sanitize() {
    let defaults = AppPreferences::default();
    assert_eq!(defaults.proxy_mode, "system");
    assert_eq!(defaults.manual_proxy_scheme, "http");
    assert_eq!(defaults.manual_proxy_host, "");
    assert_eq!(defaults.manual_proxy_port, 0);
    assert_eq!(defaults.manual_proxy_username, "");
    assert_eq!(defaults.manual_proxy_bypass, "");

    // 旧 TOML 缺少手动代理字段时应平滑回落到默认值。
    let legacy: AppPreferences = toml::from_str("theme_id = \"system\"\npage_size = 50\n")
        .expect("legacy toml should parse");
    assert_eq!(legacy.proxy_mode, "system");
    assert_eq!(legacy.manual_proxy_scheme, "http");
    assert_eq!(legacy.manual_proxy_host, "");
    assert_eq!(legacy.manual_proxy_port, 0);
    assert_eq!(legacy.manual_proxy_username, "");
    assert_eq!(legacy.manual_proxy_bypass, "");

    // sanitize() 对大小写、空白与非法模式/协议的归一化。
    let mut prefs = AppPreferences {
        proxy_mode: "  MANUAL  ".to_string(),
        manual_proxy_scheme: "  SoCkS5 ".to_string(),
        manual_proxy_host: "  127.0.0.1 \t".to_string(),
        manual_proxy_port: 7890,
        manual_proxy_username: " alice ".to_string(),
        manual_proxy_bypass: " localhost;10.0.0.0/8 ".to_string(),
        ..AppPreferences::default()
    };
    prefs.sanitize();
    assert_eq!(prefs.proxy_mode, "manual");
    assert_eq!(prefs.manual_proxy_scheme, "socks5");
    assert_eq!(prefs.manual_proxy_host, "127.0.0.1");
    assert_eq!(prefs.manual_proxy_port, 7890);
    assert_eq!(prefs.manual_proxy_username, "alice");
    assert_eq!(prefs.manual_proxy_bypass, "localhost;10.0.0.0/8");

    let mut direct_prefs = AppPreferences {
        proxy_mode: " Direct ".to_string(),
        manual_proxy_scheme: "HTTP".to_string(),
        ..AppPreferences::default()
    };
    direct_prefs.sanitize();
    assert_eq!(direct_prefs.proxy_mode, "direct");
    assert_eq!(direct_prefs.manual_proxy_scheme, "http");

    let mut invalid_prefs = AppPreferences {
        proxy_mode: "pac-invalid".to_string(),
        manual_proxy_scheme: "socks4".to_string(),
        manual_proxy_host: "  proxy.local ".to_string(),
        manual_proxy_username: " bob ".to_string(),
        manual_proxy_bypass: "\n*.corp.local\r\n".to_string(),
        mcp_enabled: true,
        ..AppPreferences::default()
    };
    let imported = sanitize_imported_preferences(&invalid_prefs);
    assert_eq!(imported.proxy_mode, "system");
    assert_eq!(imported.manual_proxy_scheme, "http");
    assert_eq!(imported.manual_proxy_host, "proxy.local");
    assert_eq!(imported.manual_proxy_username, "bob");
    assert_eq!(imported.manual_proxy_bypass, "*.corp.local");
    assert!(!imported.mcp_enabled);

    invalid_prefs.sanitize();
    assert_eq!(invalid_prefs.proxy_mode, "system");
    assert_eq!(invalid_prefs.manual_proxy_scheme, "http");
}

#[test]
fn pop3_account_legacy_deserialization_and_roundtrip() {
    let base = std::env::temp_dir().join(format!("hylki-pop3-cfg-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();

    // 旧版 accounts.toml 缺少 POP3 字段时应平滑反序列化并填充默认值。
    let legacy_toml = r#"
[[accounts]]
id = 1
display_name = "Legacy"
email = "legacy@example.com"
imap_host = "imap.example.com"
imap_port = 993
imap_security = "Tls"
imap_username = "legacy@example.com"
smtp_host = "smtp.example.com"
smtp_port = 465
smtp_security = "Tls"
smtp_username = "legacy@example.com"
smtp_separate_credentials = false
"#;
    fs::write(accounts_file_in(&base), legacy_toml).unwrap();
    let loaded = load_accounts_in(&base).expect("load legacy account without pop3 fields");
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].auth_backend, AuthBackend::Password);
    assert_eq!(loaded[0].pop3_host, "");
    assert_eq!(loaded[0].pop3_port, 995);
    assert_eq!(loaded[0].pop3_security, SecurityMode::Tls);
    assert_eq!(loaded[0].pop3_username, "");
    assert!(loaded[0].pop3_leave_on_server);
    assert_eq!(loaded[0].pop3_delete_after_days, None);

    // Pop3Smtp 新字段完整往返序列化与反序列化。
    let pop3_acc = AccountConfig {
        id: 2,
        auth_backend: AuthBackend::Pop3Smtp,
        display_name: "POP3 User".to_string(),
        email: "popuser@example.com".to_string(),
        pop3_host: "pop.example.com".to_string(),
        pop3_port: 110,
        pop3_security: SecurityMode::StartTls,
        pop3_username: "popuser".to_string(),
        pop3_leave_on_server: false,
        pop3_delete_after_days: Some(14),
        smtp_host: "smtp.example.com".to_string(),
        smtp_port: 587,
        smtp_security: SecurityMode::StartTls,
        smtp_username: "smtpuser".to_string(),
        smtp_separate_credentials: true,
        ..Default::default()
    };
    save_accounts_in(&base, std::slice::from_ref(&pop3_acc)).expect("save pop3 account");
    let reloaded = load_accounts_in(&base).expect("reload pop3 account");
    assert_eq!(reloaded, vec![pop3_acc.clone()]);

    // Pop3Smtp 按 POP3 端点 + 用户名判重（忽略大小写与前后空白）。
    let mut same = pop3_acc.clone();
    same.pop3_host = " POP.EXAMPLE.COM ".to_string();
    same.pop3_username = " popuser ".to_string();
    assert!(same_server_endpoints(&pop3_acc, &same));
    assert!(same_credential_endpoint(&pop3_acc, &same));

    let mut diff_host = pop3_acc.clone();
    diff_host.pop3_host = "pop2.example.com".to_string();
    assert!(!same_server_endpoints(&pop3_acc, &diff_host));

    let mut diff_port = pop3_acc.clone();
    diff_port.pop3_port = 995;
    assert!(!same_server_endpoints(&pop3_acc, &diff_port));

    let mut diff_sec = pop3_acc.clone();
    diff_sec.pop3_security = SecurityMode::Tls;
    assert!(!same_server_endpoints(&pop3_acc, &diff_sec));

    let mut diff_user = pop3_acc.clone();
    diff_user.pop3_username = "otheruser".to_string();
    assert!(!same_server_endpoints(&pop3_acc, &diff_user));

    let mut diff_backend = pop3_acc.clone();
    diff_backend.auth_backend = AuthBackend::Password;
    assert!(!same_server_endpoints(&pop3_acc, &diff_backend));

    // Jmap 新字段往返序列化与端点判重。
    let jmap_acc = AccountConfig {
        id: 3,
        auth_backend: AuthBackend::Jmap,
        display_name: "JMAP User".to_string(),
        email: "jmap@fastmail.com".to_string(),
        jmap_url: "https://api.fastmail.com".to_string(),
        jmap_username: String::new(),
        ..Default::default()
    };
    save_accounts_in(&base, std::slice::from_ref(&jmap_acc)).expect("save jmap account");
    let reloaded_jmap = load_accounts_in(&base).expect("reload jmap account");
    assert_eq!(reloaded_jmap, vec![jmap_acc.clone()]);

    let mut jmap_same = jmap_acc.clone();
    jmap_same.jmap_url = " HTTPS://API.FASTMAIL.COM ".to_string();
    assert!(same_server_endpoints(&jmap_acc, &jmap_same));

    let mut jmap_diff_url = jmap_acc.clone();
    jmap_diff_url.jmap_url = "https://jmap.stalwart.example".to_string();
    assert!(!same_server_endpoints(&jmap_acc, &jmap_diff_url));

    let mut jmap_diff_user = jmap_acc.clone();
    jmap_diff_user.jmap_username = "alice".to_string();
    assert!(!same_server_endpoints(&jmap_acc, &jmap_diff_user));

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn language_preference_defaults_roundtrip_and_sanitize() {
    assert_eq!(AppPreferences::default().language, "system");

    // 旧配置缺失 language 字段时反序列化默认落回 "system"。
    let legacy: AppPreferences = toml::from_str("theme_id = 'default'\n").expect("parse legacy");
    assert_eq!(legacy.language, "system");

    // 非法值与非规范大小写/空白归一化。
    for (raw, expected) in [
        ("zh-CN", "zh-CN"),
        (" zh-cn ", "zh-CN"),
        ("en-US", "en-US"),
        (" EN-US ", "en-US"),
        ("system", "system"),
        (" SYSTEM ", "system"),
        ("fr-FR", "system"),
        ("", "system"),
        ("unknown", "system"),
    ] {
        let mut prefs = AppPreferences {
            language: raw.to_string(),
            ..AppPreferences::default()
        };
        prefs.sanitize();
        assert_eq!(prefs.language, expected, "raw={raw:?}");
    }

    // 磁盘读写往返。
    let base = std::env::temp_dir().join(format!("hylki-language-pref-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();
    for lang in ["zh-CN", "en-US", "system"] {
        let prefs = AppPreferences {
            language: lang.to_string(),
            ..AppPreferences::default()
        };
        save_preferences_in(&base, &prefs).expect("save prefs");
        let loaded = load_preferences_in(&base).expect("load prefs");
        assert_eq!(loaded.language, lang);
    }
    let _ = fs::remove_dir_all(&base);
}
