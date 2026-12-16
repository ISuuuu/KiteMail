use std::collections::HashSet;

use kitemail_mail_core::config::{
    self, AccountConfig, AuthBackend, SidebarFolderRole, SpecialFoldersConfig,
};
use kitemail_mail_core::FolderSummary;

use super::folders::{
    account_context_menu_spec, folder_export_menu_spec, folder_row_left_padding,
    tree_parent_row_left_padding, TREE_CHEVRON_GAP, TREE_CHEVRON_WIDTH,
};
use super::menu::main_menu_button_ids;
use super::state::hidden_by_collapsed_ancestors;
use super::tree::{
    assigned_role_for_folder, classified_role, custom_tree_parent, detect_delimiter, folder_depth,
    has_listed_children, order_custom_tree, partition_folders, path_is_under,
    unified_subrow_folder, update_account_special_folder_role, update_prefs_special_roles,
    FolderRole,
};
use super::*;

fn folder(id: u32, name: &str, path: &str) -> FolderSummary {
    FolderSummary {
        id,
        account_id: 1,
        name: name.to_string(),
        path: path.to_string(),
        unread_count: 0,
        total_count: 0,
        has_more_remote: false,
    }
}

#[test]
fn detect_delimiter_prefers_slash_then_dot() {
    assert_eq!(detect_delimiter(&["INBOX", "INBOX/Sent"]), Some('/'));
    assert_eq!(detect_delimiter(&["INBOX", "INBOX.Sent"]), Some('.'));
    assert_eq!(detect_delimiter(&["INBOX", "Sent", "Trash"]), None);
    // '/' 服务器上的含点路径仍按 '/' 处理。
    assert_eq!(detect_delimiter(&["a/b", "user.dom"]), Some('/'));
    assert_eq!(detect_delimiter(&[]), None);
}

#[test]
fn path_is_under_is_strict_delimiter_descendant() {
    assert!(path_is_under("INBOX/Sub", "INBOX", '/'));
    assert!(path_is_under("inbox/sub/deep", "INBOX", '/'));
    assert!(!path_is_under("INBOX", "INBOX", '/'));
    // 「v1.2」在 '/' 服务器上不是「v1」的子级（对齐 Linux #554 规则）。
    assert!(!path_is_under("v1.2", "v1", '/'));
    assert!(path_is_under("v1.2", "v1", '.'));
}

#[test]
fn custom_parent_and_depth_use_listed_ancestors_only() {
    // 「INBOX.Clients」在未列出 INBOX 自定义项时是顶层文件夹。
    let listed = ["INBOX.Clients", "INBOX.Clients.Acme"];
    assert_eq!(
        custom_tree_parent("INBOX.Clients", &listed, Some('.')),
        None
    );
    assert_eq!(
        custom_tree_parent("INBOX.Clients.Acme", &listed, Some('.')).as_deref(),
        Some("INBOX.Clients")
    );
    assert_eq!(folder_depth("INBOX.Clients", &listed, Some('.')), 0);
    assert_eq!(folder_depth("INBOX.Clients.Acme", &listed, Some('.')), 1);
    assert!(has_listed_children("INBOX.Clients", &listed, Some('.')));
    assert!(!has_listed_children(
        "INBOX.Clients.Acme",
        &listed,
        Some('.')
    ));
    assert_eq!(folder_depth("anything", &listed, None), 0);
}

#[test]
fn order_custom_tree_is_depth_first_by_leaf_name() {
    let customs = ["Z", "Z/aaaa", "Zb", "A", "A/x", "A/x/y"];
    let out = order_custom_tree(&customs, Some('/'));
    assert_eq!(out, vec!["A", "A/x", "A/x/y", "Z", "Z/aaaa", "Zb"]);
    // 无分隔符时按名次序平铺。
    let flat = order_custom_tree(&["b", "a"], None);
    assert_eq!(flat, vec!["a", "b"]);
}

#[test]
fn classified_role_prefers_assigned_over_intrinsic() {
    let assigned = vec![SidebarFolderRole {
        account_id: 1,
        path: "Mail/Outbox mirror".to_string(),
        role: "sent".to_string(),
    }];
    assert_eq!(
        classified_role(1, "Mail/Outbox mirror", "Outbox mirror", None, &assigned),
        Some(FolderRole::Sent)
    );
    // 其他账号的同名路径不受影响。
    assert_eq!(
        classified_role(2, "Mail/Outbox mirror", "Outbox mirror", None, &assigned),
        None
    );
    // AccountConfig.special_folders 覆盖路径优先且覆盖旧偏好条目。
    let special = SpecialFoldersConfig {
        archive: "Custom/Vault".to_string(),
        sent: "Custom/Outbox".to_string(),
        ..Default::default()
    };
    assert_eq!(
        classified_role(1, "Custom/Vault", "Vault", Some(&special), &assigned),
        Some(FolderRole::Archive)
    );
    // special_folders.sent 指向 Custom/Outbox 时，旧偏好里的 Mail/Outbox mirror 不再生效。
    assert_eq!(
        classified_role(
            1,
            "Mail/Outbox mirror",
            "Outbox mirror",
            Some(&special),
            &assigned
        ),
        None
    );
    // 未指派时按路径推断。
    assert_eq!(
        classified_role(1, "INBOX", "收件箱", None, &[]),
        Some(FolderRole::Inbox)
    );
    assert_eq!(
        classified_role(1, "Folders/Junk", "Junk", None, &[]),
        Some(FolderRole::Junk)
    );
    assert_eq!(classified_role(1, "Notes", "Notes", None, &[]), None);
}

#[test]
fn special_role_assignment_syncs_account_config_and_prefs() {
    let mut accounts = vec![AccountConfig {
        id: 1,
        email: "u@example.com".to_string(),
        ..Default::default()
    }];
    let mut prefs = config::AppPreferences::default();

    let updated = update_account_special_folder_role(
        &mut accounts,
        1,
        "Custom/Vault",
        Some(FolderRole::Archive),
    )
    .expect("should update account special_folders.archive");
    update_prefs_special_roles(
        &mut prefs.sidebar_special_roles,
        1,
        "Custom/Vault",
        Some(FolderRole::Archive),
    );
    assert_eq!(updated.special_folders.archive, "Custom/Vault");
    assert_eq!(
        assigned_role_for_folder(
            1,
            "Custom/Vault",
            Some(&accounts[0].special_folders),
            &prefs.sidebar_special_roles
        ),
        Some(FolderRole::Archive)
    );

    // 将同一目录改为 Sent，应清除旧的 archive 并写入 sent。
    let updated = update_account_special_folder_role(
        &mut accounts,
        1,
        "Custom/Vault",
        Some(FolderRole::Sent),
    )
    .expect("should reassign role");
    update_prefs_special_roles(
        &mut prefs.sidebar_special_roles,
        1,
        "Custom/Vault",
        Some(FolderRole::Sent),
    );
    assert_eq!(updated.special_folders.archive, "");
    assert_eq!(updated.special_folders.sent, "Custom/Vault");

    // 清除指定角色应同步清空 account.special_folders 与 prefs。
    let cleared = update_account_special_folder_role(&mut accounts, 1, "Custom/Vault", None)
        .expect("should clear role");
    update_prefs_special_roles(&mut prefs.sidebar_special_roles, 1, "Custom/Vault", None);
    assert_eq!(cleared.special_folders.sent, "");
    assert!(prefs.sidebar_special_roles.is_empty());
}

#[test]
fn partition_folders_keeps_roles_first_and_hides_marked() {
    let folders = vec![
        folder(1, "INBOX", "INBOX"),
        folder(2, "Projects", "Projects"),
        folder(3, "Sent", "Sent"),
        folder(4, "Archive", "Archive"),
        folder(5, "Trash", "Trash"),
        folder(6, "Archived 2024", "Archive/2024"),
    ];
    // 审计第 7 项：隐藏列表按账号已过滤，元素是远端完整路径。
    let hidden = vec!["Archive/2024".to_string()];
    let (roles, customs) = partition_folders(1, &folders, None, &[], &hidden);
    let role_paths: Vec<&str> = roles.iter().map(|(f, _)| f.path.as_str()).collect();
    assert_eq!(role_paths, vec!["INBOX", "Sent", "Archive", "Trash"]);
    // 隐藏文件夹整行剔除，剩余自定义只有 Projects。
    let custom_paths: Vec<&str> = customs.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(custom_paths, vec!["Projects"]);
}

/// 审计第 7 项：完整侧栏（`partition_folders`）与图标窄轨的账号菜单
/// （`account_context_menu_spec`）读同一份 `AccountConfig.hidden_folders`，
/// 同名不同路径的文件夹互不影响。
#[test]
fn account_hidden_paths_drive_both_sidebar_paths() {
    let folders = vec![
        folder(1, "INBOX", "INBOX"),
        folder(2, "2024", "Work/2024"),
        folder(3, "2024", "Clients/2024"),
    ];
    let acc = AccountConfig {
        id: 1,
        email: "work@example.com".to_string(),
        hidden_folders: vec!["Work/2024".to_string()],
        ..Default::default()
    };

    let (roles, customs) = partition_folders(
        1,
        &folders,
        Some(&acc.special_folders),
        &[],
        &acc.hidden_folders,
    );
    assert_eq!(
        roles
            .iter()
            .map(|(f, _)| f.path.as_str())
            .collect::<Vec<_>>(),
        vec!["INBOX"]
    );
    // 只隐藏 Work/2024，另一个路径下同名的 2024 文件夹仍在。
    assert_eq!(
        customs.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(),
        vec!["Clients/2024"]
    );

    let spec = account_context_menu_spec(&acc, &folders, &[], &acc.hidden_folders, false);
    assert_eq!(spec.hidden_count, acc.hidden_folders.len());
    assert_eq!(spec.hidden_count, 1);
}

#[test]
fn unified_subrow_targets_map_role_folders() {
    let folders = vec![
        folder(1, "INBOX", "INBOX"),
        folder(2, "Sent Items", "Sent Items"),
        folder(3, "Notes", "Notes"),
        folder(4, "CustomSent", "CustomSent"),
    ];
    let inbox = unified_subrow_folder(FolderRole::Inbox, 1, &folders, None, &[]);
    let sent = unified_subrow_folder(FolderRole::Sent, 1, &folders, None, &[]);
    assert_eq!(inbox.map(|f| f.id), Some(1));
    assert_eq!(sent.map(|f| f.id), Some(2));
    // 配置 special_folders.sent 时优先命中指定目录而非前面的 Sent Items。
    let special = SpecialFoldersConfig {
        sent: "CustomSent".to_string(),
        ..Default::default()
    };
    let custom_sent = unified_subrow_folder(FolderRole::Sent, 1, &folders, Some(&special), &[]);
    assert_eq!(custom_sent.map(|f| f.id), Some(4));
    // 已加星标没有对应服务器文件夹 → 无子行。
    assert_eq!(
        unified_subrow_folder(FolderRole::Trash, 1, &folders, None, &[]),
        None
    );
}

#[test]
fn hidden_by_collapsed_ancestors_walks_parent_chain() {
    let listed = ["Work", "Work/2024", "Work/2024/Q1"];
    let collapsed: HashSet<(u32, String)> = HashSet::from([(1, "Work".to_string())]);
    assert!(hidden_by_collapsed_ancestors(
        1,
        "Work/2024/Q1",
        &listed,
        Some('/'),
        &collapsed
    ));
    assert!(hidden_by_collapsed_ancestors(
        1,
        "Work/2024",
        &listed,
        Some('/'),
        &collapsed
    ));
    assert!(!hidden_by_collapsed_ancestors(
        1,
        "Work",
        &listed,
        Some('/'),
        &collapsed
    ));
    // 其他账号的同名折叠不影响。
    let other: HashSet<(u32, String)> = HashSet::from([(2, "Work".to_string())]);
    assert!(!hidden_by_collapsed_ancestors(
        1,
        "Work/2024",
        &listed,
        Some('/'),
        &other
    ));
}

#[test]
fn folder_row_padding_aligns_icons_with_and_without_chevron() {
    assert_eq!(folder_row_left_padding(0, false), 28.0);
    for depth in 0..=2 {
        let plain_icon_x = folder_row_left_padding(depth, false);
        let parent_icon_x = tree_parent_row_left_padding(depth)
            + TREE_CHEVRON_WIDTH
            + TREE_CHEVRON_GAP
            + folder_row_left_padding(depth, true);
        assert_eq!(
            parent_icon_x, plain_icon_x,
            "depth={depth} 时带折叠箭头与普通文件夹行的图标左起点必须对齐"
        );
    }
}

#[test]
fn account_context_menu_spec_covers_imap_special_role_graph_and_demo() {
    let mut imap_acc = AccountConfig {
        id: 7,
        email: "work@example.com".to_string(),
        label: Some("工作邮箱".to_string()),
        ..Default::default()
    };
    let folders = vec![
        folder(10, "收件箱", "INBOX"),
        folder(11, "Projects", "INBOX.Projects"),
    ];
    let hidden = vec!["INBOX.Projects".to_string()];
    let spec = account_context_menu_spec(&imap_acc, &folders, &[], &hidden, false);
    assert_eq!(spec.account_id, 7);
    assert_eq!(spec.account_label, "工作邮箱");
    assert_eq!(spec.inbox_target, Some((10, "INBOX".to_string())));
    assert_eq!(spec.delimiter, '.');
    assert!(!spec.is_graph);
    assert_eq!(spec.hidden_count, 1);
    assert!(!spec.demo_mode);

    // 通过 sidebar_special_roles 手动指定收件箱时优先匹配指定角色文件夹。
    let custom_folders = vec![folder(20, "Mail", "CustomMail")];
    let special_roles = vec![SidebarFolderRole {
        account_id: 7,
        path: "CustomMail".to_string(),
        role: "inbox".to_string(),
    }];
    let assigned_spec =
        account_context_menu_spec(&imap_acc, &custom_folders, &special_roles, &[], false);
    assert_eq!(
        assigned_spec.inbox_target,
        Some((20, "CustomMail".to_string()))
    );
    assert_eq!(assigned_spec.delimiter, '/');

    // 尚未同步出文件夹时 inbox_target 为 None，默认分隔符为 '/'。
    let empty_spec = account_context_menu_spec(&imap_acc, &[], &[], &[], false);
    assert_eq!(empty_spec.inbox_target, None);
    assert_eq!(empty_spec.delimiter, '/');

    // Microsoft Graph OAuth 账号禁用新建文件夹；demo 模式标记 demo_mode。
    imap_acc.auth_backend = AuthBackend::MicrosoftGraphOAuth2;
    let graph_spec = account_context_menu_spec(&imap_acc, &folders, &[], &[], true);
    assert!(graph_spec.is_graph);
    assert!(graph_spec.demo_mode);
}

#[test]
fn main_menu_button_ids_distinguish_sidebar_and_rail() {
    let (sb_pop, sb_btn) = main_menu_button_ids("sb");
    let (rail_pop, rail_btn) = main_menu_button_ids("rail");
    assert_eq!(sb_pop, "sb-menu-popover");
    assert_eq!(sb_btn, "sb-menu");
    assert_eq!(rail_pop, "rail-menu-popover");
    assert_eq!(rail_btn, "rail-menu");
    assert_ne!(sb_pop, rail_pop);
    assert_ne!(sb_btn, rail_btn);
}

#[test]
fn outbox_error_needs_edit_distinguishes_content_errors_from_transient_errors() {
    assert!(outbox_error_needs_edit(
        "收件人地址格式无效 (随便写): invalid"
    ));
    assert!(outbox_error_needs_edit("收件人地址不能为空"));
    assert!(outbox_error_needs_edit("Recipient address is empty"));
    assert!(outbox_error_needs_edit("读取附件失败 (a.txt): not found"));
    assert!(outbox_error_needs_edit("以下收件人缺少公钥，已按策略拦截"));

    assert!(!outbox_error_needs_edit(
        "SMTP 连接失败: connection timed out"
    ));
    assert!(!outbox_error_needs_edit("SMTP 认证失败: temporary error"));
}

#[test]
fn folder_export_menu_spec_controls_visibility_and_demo_mode() {
    let real_folder = folder_export_menu_spec(false, 42);
    assert!(real_folder.show_export_actions);
    assert!(real_folder.export_actions_enabled);

    let demo_folder = folder_export_menu_spec(true, 42);
    assert!(demo_folder.show_export_actions);
    assert!(!demo_folder.export_actions_enabled);

    let virtual_or_invalid = folder_export_menu_spec(false, 0);
    assert!(!virtual_or_invalid.show_export_actions);
    assert!(!virtual_or_invalid.export_actions_enabled);
}
