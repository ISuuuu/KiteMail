use std::collections::HashSet;

use kitemail_mail_core::config::{AccountConfig, AuthBackend, SecurityMode};

use super::form::{
    adjust_default_sig_after_remove, apply_jmap_fields_to_config, apply_pop3_fields_to_config,
    linked_pop3_port_for_security, linked_port_for_security, signature_preview_html,
    validate_jmap_form_fields, validate_pop3_form_fields, Pop3ConfigFields,
};
use super::list::account_protocol_badge;
use super::providers::provider_index_for_account;
use super::*;

#[test]
fn account_providers_has_nineteen_unique_entries() {
    assert_eq!(ACCOUNT_PROVIDERS.len(), 19);
    let ids: HashSet<&str> = ACCOUNT_PROVIDERS.iter().map(|p| p.id).collect();
    assert_eq!(ids.len(), 19);
    assert_eq!(ACCOUNT_PROVIDERS[0].kind, ProviderKind::Manual);
    assert_eq!(ACCOUNT_PROVIDERS[1].kind, ProviderKind::Microsoft);
    assert_eq!(ACCOUNT_PROVIDERS[2].kind, ProviderKind::Pop3);
    assert_eq!(ACCOUNT_PROVIDERS[2].pop3_port, 995);
    assert!(ACCOUNT_PROVIDERS[2].pop3_tls);
    assert_eq!(ACCOUNT_PROVIDERS[2].smtp_port, 465);
    assert!(ACCOUNT_PROVIDERS[2].smtp_tls);
    assert!(!ACCOUNT_PROVIDERS[2].featured_on_welcome);
    assert_eq!(ACCOUNT_PROVIDERS[3].kind, ProviderKind::Jmap);
    assert!(!ACCOUNT_PROVIDERS[3].featured_on_welcome);
    assert_eq!(
        ACCOUNT_PROVIDERS
            .iter()
            .filter(|p| p.kind == ProviderKind::Preset)
            .count(),
        15
    );
    for domestic in [
        "qq",
        "netease163",
        "netease126",
        "exmail",
        "aliyun_qiye",
        "gmail",
    ] {
        assert!(ids.contains(domestic), "missing preset {domestic}");
    }
}

/// 签名预览：纯文本按 HTML 转义，脚本与事件属性被丢；纯文本模式不预览。
#[test]
fn signature_preview_sanitizes_source() {
    let preview = signature_preview_html("Ada & Co\nCEO", true);
    assert!(preview.contains("Ada &amp; Co<br>CEO"), "{preview}");

    let preview =
        signature_preview_html(r#"<p onclick="x()">Ada</p><script>alert(1)</script>"#, true);
    assert!(preview.contains("Ada"), "{preview}");
    assert!(!preview.contains("script"), "{preview}");
    assert!(!preview.contains("onclick"), "{preview}");

    assert_eq!(signature_preview_html("<p>x</p>", false), "");
}

#[test]
fn brand_for_account_detects_oauth_hosts_and_domains() {
    let oauth = AccountConfig {
        auth_backend: AuthBackend::MicrosoftGraphOAuth2,
        email: "user@example.com".to_string(),
        ..Default::default()
    };
    assert_eq!(brand_for_account(&oauth), Some("outlook"));

    let icloud = AccountConfig {
        imap_host: "imap.mail.me.com".to_string(),
        email: "me@icloud.com".to_string(),
        ..Default::default()
    };
    assert_eq!(brand_for_account(&icloud), Some("icloud"));

    let gmail = AccountConfig {
        imap_host: "imap.gmail.com".to_string(),
        email: "person@gmail.com".to_string(),
        ..Default::default()
    };
    assert_eq!(brand_for_account(&gmail), Some("gmail"));

    let proton = AccountConfig {
        imap_host: "127.0.0.1".to_string(),
        imap_port: 1143,
        email: "me@proton.me".to_string(),
        ..Default::default()
    };
    assert_eq!(brand_for_account(&proton), Some("proton"));

    let unknown = AccountConfig {
        imap_host: "mail.corp.internal".to_string(),
        email: "dev@corp.internal".to_string(),
        ..Default::default()
    };
    assert_eq!(brand_for_account(&unknown), None);
}

#[test]
fn provider_index_for_account_roundtrips_all_providers() {
    for (expected_idx, provider) in ACCOUNT_PROVIDERS.iter().enumerate() {
        let acc = match provider.kind {
            ProviderKind::Manual => AccountConfig {
                imap_host: "mail.custom.org".to_string(),
                ..Default::default()
            },
            ProviderKind::Microsoft => AccountConfig {
                auth_backend: AuthBackend::MicrosoftGraphOAuth2,
                ..Default::default()
            },
            ProviderKind::Pop3 => AccountConfig {
                auth_backend: AuthBackend::Pop3Smtp,
                pop3_host: "pop.example.com".to_string(),
                pop3_port: 995,
                ..Default::default()
            },
            ProviderKind::Jmap => AccountConfig {
                auth_backend: AuthBackend::Jmap,
                jmap_url: "https://api.fastmail.com".to_string(),
                ..Default::default()
            },
            ProviderKind::Preset => AccountConfig {
                imap_host: provider.imap_host.to_string(),
                imap_port: provider.imap_port,
                ..Default::default()
            },
        };
        assert_eq!(
            provider_index_for_account(&acc),
            expected_idx,
            "provider {} should roundtrip",
            provider.id
        );
    }
}

#[test]
fn removing_signature_clears_matching_default_and_shifts_later_indices() {
    let mut selected_removed = Some(1);
    adjust_default_sig_after_remove(&mut selected_removed, 1);
    assert_eq!(selected_removed, None);

    let mut later_sig = Some(2);
    adjust_default_sig_after_remove(&mut later_sig, 0);
    assert_eq!(later_sig, Some(1));

    let mut earlier_sig = Some(0);
    adjust_default_sig_after_remove(&mut earlier_sig, 2);
    assert_eq!(earlier_sig, Some(0));

    let mut none_sig = None;
    adjust_default_sig_after_remove(&mut none_sig, 0);
    assert_eq!(none_sig, None);
}

#[test]
fn account_protocol_badge_distinguishes_oauth2_imap_and_pop3() {
    assert_eq!(
        account_protocol_badge(AuthBackend::MicrosoftGraphOAuth2),
        ("OAuth2", true)
    );
    assert_eq!(
        account_protocol_badge(AuthBackend::Password),
        ("IMAP", false)
    );
    assert_eq!(
        account_protocol_badge(AuthBackend::Pop3Smtp),
        ("POP3", false)
    );
    assert_eq!(account_protocol_badge(AuthBackend::Jmap), ("JMAP", false));
}

#[test]
fn linked_port_for_security_updates_defaults_and_preserves_custom_ports() {
    assert_eq!(linked_port_for_security("993", true, false), Some("143"));
    assert_eq!(linked_port_for_security("143", true, true), Some("993"));
    assert_eq!(linked_port_for_security(" 143 ", true, true), Some("993"));
    assert_eq!(linked_port_for_security("", true, false), Some("143"));
    assert_eq!(linked_port_for_security("1143", true, true), None);

    assert_eq!(linked_port_for_security("465", false, false), Some("587"));
    assert_eq!(linked_port_for_security("587", false, true), Some("465"));
    assert_eq!(linked_port_for_security("", false, true), Some("465"));
    assert_eq!(linked_port_for_security("1025", false, true), None);
}

#[test]
fn linked_pop3_port_for_security_updates_defaults_and_preserves_custom_ports() {
    assert_eq!(linked_pop3_port_for_security("995", false), Some("110"));
    assert_eq!(linked_pop3_port_for_security("110", true), Some("995"));
    assert_eq!(linked_pop3_port_for_security(" 110 ", true), Some("995"));
    assert_eq!(linked_pop3_port_for_security(" 995 ", false), Some("110"));
    assert_eq!(linked_pop3_port_for_security("", true), Some("995"));
    assert_eq!(linked_pop3_port_for_security("", false), Some("110"));
    assert_eq!(linked_pop3_port_for_security("1995", false), None);
    assert_eq!(linked_pop3_port_for_security("2110", true), None);
}

#[test]
fn brand_and_provider_index_for_pop3_account_fallback_to_domain_and_match_pop3() {
    let pop3_qq = AccountConfig {
        auth_backend: AuthBackend::Pop3Smtp,
        pop3_host: "pop.qq.com".to_string(),
        pop3_port: 995,
        email: "user@custom.example".to_string(),
        ..Default::default()
    };
    assert_eq!(brand_for_account(&pop3_qq), Some("qq"));
    assert_eq!(
        ACCOUNT_PROVIDERS[provider_index_for_account(&pop3_qq)].kind,
        ProviderKind::Pop3
    );

    let pop3_domain_fallback = AccountConfig {
        auth_backend: AuthBackend::Pop3Smtp,
        pop3_host: "mail.example.org".to_string(),
        pop3_port: 110,
        email: "someone@163.com".to_string(),
        ..Default::default()
    };
    assert_eq!(brand_for_account(&pop3_domain_fallback), Some("netease163"));
    assert_eq!(
        ACCOUNT_PROVIDERS[provider_index_for_account(&pop3_domain_fallback)].kind,
        ProviderKind::Pop3
    );
}

#[test]
fn apply_pop3_fields_builds_expected_account_config() {
    let mut cfg = AccountConfig {
        email: "user@example.com".to_string(),
        imap_host: "imap.stale.com".to_string(),
        imap_username: "stale".to_string(),
        ..Default::default()
    };
    apply_pop3_fields_to_config(
        &mut cfg,
        Pop3ConfigFields {
            pop3_host: " pop.example.com ",
            pop3_port: "110",
            pop3_tls: false,
            pop3_user: " user@example.com ",
            pop3_leave_on_server: true,
            pop3_delete_after_days: Some(30),
        },
    );
    assert_eq!(cfg.auth_backend, AuthBackend::Pop3Smtp);
    assert_eq!(cfg.pop3_host, "pop.example.com");
    assert_eq!(cfg.pop3_port, 110);
    assert_eq!(cfg.pop3_security, SecurityMode::StartTls);
    assert_eq!(cfg.pop3_username, "user@example.com");
    assert!(cfg.pop3_leave_on_server);
    assert_eq!(cfg.pop3_delete_after_days, Some(30));
    assert!(cfg.imap_host.is_empty());
    assert!(cfg.imap_username.is_empty());

    // 关闭「在服务器保留邮件副本」时应清除 pop3_delete_after_days。
    apply_pop3_fields_to_config(
        &mut cfg,
        Pop3ConfigFields {
            pop3_host: "pop.example.com",
            pop3_port: "995",
            pop3_tls: true,
            pop3_user: "user@example.com",
            pop3_leave_on_server: false,
            pop3_delete_after_days: Some(30),
        },
    );
    assert_eq!(cfg.pop3_port, 995);
    assert_eq!(cfg.pop3_security, SecurityMode::Tls);
    assert!(!cfg.pop3_leave_on_server);
    assert_eq!(cfg.pop3_delete_after_days, None);
}

#[test]
fn validate_pop3_form_fields_checks_required_inputs_and_ports() {
    assert!(validate_pop3_form_fields(
        "user@example.com",
        "pop.example.com",
        "995",
        "user@example.com",
        "smtp.example.com",
        "465",
        true,
        "secret",
    )
    .is_ok());

    // 编辑已有账号允许密码留空以保留旧凭据。
    assert!(validate_pop3_form_fields(
        "user@example.com",
        "pop.example.com",
        "995",
        "user@example.com",
        "smtp.example.com",
        "465",
        false,
        "",
    )
    .is_ok());

    assert!(validate_pop3_form_fields(
        "invalid",
        "pop.example.com",
        "995",
        "user@example.com",
        "smtp.example.com",
        "465",
        true,
        "secret",
    )
    .is_err());
    assert!(validate_pop3_form_fields(
        "user@example.com",
        "   ",
        "995",
        "user@example.com",
        "smtp.example.com",
        "465",
        true,
        "secret",
    )
    .is_err());
    assert!(validate_pop3_form_fields(
        "user@example.com",
        "pop.example.com",
        "0",
        "user@example.com",
        "smtp.example.com",
        "465",
        true,
        "secret",
    )
    .is_err());
    assert!(validate_pop3_form_fields(
        "user@example.com",
        "pop.example.com",
        "995",
        "",
        "smtp.example.com",
        "465",
        true,
        "secret",
    )
    .is_err());
    assert!(validate_pop3_form_fields(
        "user@example.com",
        "pop.example.com",
        "995",
        "user@example.com",
        "",
        "465",
        true,
        "secret",
    )
    .is_err());
    assert!(validate_pop3_form_fields(
        "user@example.com",
        "pop.example.com",
        "995",
        "user@example.com",
        "smtp.example.com",
        "70000",
        true,
        "secret",
    )
    .is_err());
    assert!(validate_pop3_form_fields(
        "user@example.com",
        "pop.example.com",
        "995",
        "user@example.com",
        "smtp.example.com",
        "465",
        true,
        "",
    )
    .is_err());
}

#[test]
fn brand_and_fields_for_jmap_account_work_as_expected() {
    let jmap_fastmail = AccountConfig {
        auth_backend: AuthBackend::Jmap,
        jmap_url: "https://api.fastmail.com".to_string(),
        email: "user@fastmail.com".to_string(),
        ..Default::default()
    };
    assert_eq!(brand_for_account(&jmap_fastmail), Some("fastmail"));
    assert_eq!(
        ACCOUNT_PROVIDERS[provider_index_for_account(&jmap_fastmail)].kind,
        ProviderKind::Jmap
    );

    let jmap_stalwart = AccountConfig {
        auth_backend: AuthBackend::Jmap,
        jmap_url: "https://jmap.stalwart.example".to_string(),
        email: "user@example.org".to_string(),
        ..Default::default()
    };
    assert_eq!(brand_for_account(&jmap_stalwart), Some("stalwart"));

    let mut cfg = AccountConfig {
        imap_host: "imap.stale.com".to_string(),
        smtp_host: "smtp.stale.com".to_string(),
        smtp_separate_credentials: true,
        ..Default::default()
    };
    apply_jmap_fields_to_config(&mut cfg, " https://api.fastmail.com ", true, "ignored");
    assert_eq!(cfg.auth_backend, AuthBackend::Jmap);
    assert_eq!(cfg.jmap_url, "https://api.fastmail.com");
    assert_eq!(cfg.jmap_username, "");
    assert!(cfg.imap_host.is_empty());
    assert!(cfg.smtp_host.is_empty());
    assert!(!cfg.smtp_separate_credentials);
    assert!(cfg.special_folders.server_saves_sent);

    apply_jmap_fields_to_config(&mut cfg, "https://mail.example.com", false, " alice ");
    assert_eq!(cfg.jmap_username, "alice");

    assert!(validate_jmap_form_fields(
        "alice@example.com",
        "https://api.fastmail.com",
        true,
        "",
        true,
        "fmu1-token",
    )
    .is_ok());
    assert!(validate_jmap_form_fields(
        "alice@example.com",
        "http://127.0.0.1:8080",
        false,
        "alice",
        false,
        "",
    )
    .is_ok());
    assert!(validate_jmap_form_fields(
        "alice@example.com",
        "http://remote.example.com",
        true,
        "",
        true,
        "tok",
    )
    .is_err());
    assert!(validate_jmap_form_fields(
        "alice@example.com",
        "https://mail.example.com",
        false,
        "   ",
        true,
        "pass",
    )
    .is_err());
    assert!(validate_jmap_form_fields(
        "alice@example.com",
        "https://api.fastmail.com",
        true,
        "",
        true,
        "",
    )
    .is_err());
}
