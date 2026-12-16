use std::collections::HashSet;

use kitemail_mail_core::config::{AccountConfig, AuthBackend};

use super::form::{
    adjust_default_sig_after_remove, linked_port_for_security, signature_preview_html,
};
use super::list::account_protocol_badge;
use super::providers::provider_index_for_account;
use super::*;

#[test]
fn account_providers_has_seventeen_unique_entries() {
    assert_eq!(ACCOUNT_PROVIDERS.len(), 17);
    let ids: HashSet<&str> = ACCOUNT_PROVIDERS.iter().map(|p| p.id).collect();
    assert_eq!(ids.len(), 17);
    assert_eq!(ACCOUNT_PROVIDERS[0].kind, ProviderKind::Manual);
    assert_eq!(ACCOUNT_PROVIDERS[1].kind, ProviderKind::Microsoft);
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
fn account_protocol_badge_distinguishes_oauth2_and_imap() {
    assert_eq!(
        account_protocol_badge(AuthBackend::MicrosoftGraphOAuth2),
        ("OAuth2", true)
    );
    assert_eq!(
        account_protocol_badge(AuthBackend::Password),
        ("IMAP", false)
    );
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
