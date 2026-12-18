use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::{App, AppContext, Context, Entity, SharedString, Window};
use kitemail_mail_core::config::{
    self, AccountConfig, AuthBackend, NamedSignature, SecurityMode, SendAsAlias,
    SpecialFoldersConfig,
};
use kitemail_mail_core::imap_client::sanitize_html_for_display_with_options;
use kitemail_mail_core::{markup, signature};

use crate::app::HylkiApp;
use crate::ui::avatar;
use crate::ui::toast::ToastKind;

use super::providers::{
    provider_index_for_account, AccountProvider, ProviderKind, ACCOUNT_PROVIDERS,
};
use super::AccountsPanel;

/// 账号表单最近一次连接测试结果（用于在编辑器内常驻展示）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VerifyResult {
    pub(crate) ok: bool,
    pub(crate) message: SharedString,
}

/// 账号头像显示模式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AvatarDisplayMode {
    /// 默认：优先使用品牌图标，未匹配品牌时回退首字母。
    BrandDefault,
    /// 原有方式：自定义 Emoji（留空则显示首字母，不使用品牌图标）。
    InitialsOrEmoji,
    /// 自定义上传图片。
    Picture,
}

/// 账号表单输入与编辑器状态（在设置窗口自己的 Window 上创建，避免跨窗口持有 InputState）。
pub(crate) struct AccountFormState {
    pub(crate) editing_account_id: Option<u32>,
    pub(crate) session_generation: u64,
    pub(crate) provider_idx: usize,
    pub(crate) original_enabled: bool,
    pub(crate) original_auth_backend: AuthBackend,
    pub(crate) label: Entity<InputState>,
    pub(crate) label_synced: bool,
    pub(crate) display_name: Entity<InputState>,
    pub(crate) email: Entity<InputState>,
    pub(crate) imap_host: Entity<InputState>,
    pub(crate) imap_port: Entity<InputState>,
    pub(crate) imap_tls: bool,
    pub(crate) imap_user: Entity<InputState>,
    pub(crate) imap_pass: Entity<InputState>,
    pub(crate) pop3_host: Entity<InputState>,
    pub(crate) pop3_port: Entity<InputState>,
    pub(crate) pop3_tls: bool,
    pub(crate) pop3_user: Entity<InputState>,
    pub(crate) pop3_pass: Entity<InputState>,
    pub(crate) pop3_leave_on_server: bool,
    pub(crate) pop3_delete_after_days: Option<u32>,
    pub(crate) jmap_url: Entity<InputState>,
    pub(crate) jmap_use_bearer: bool,
    pub(crate) jmap_user: Entity<InputState>,
    pub(crate) jmap_pass: Entity<InputState>,
    pub(crate) smtp_host: Entity<InputState>,
    pub(crate) smtp_port: Entity<InputState>,
    pub(crate) smtp_tls: bool,
    pub(crate) smtp_separate: bool,
    pub(crate) smtp_user: Entity<InputState>,
    pub(crate) smtp_pass: Entity<InputState>,
    pub(crate) oauth_client_id: Entity<InputState>,
    pub(crate) ms_advanced_expanded: bool,
    pub(crate) in_unified: bool,
    pub(crate) push_override: Option<bool>,
    pub(crate) color: Option<String>,
    pub(crate) avatar_mode: AvatarDisplayMode,
    pub(crate) emoji: Option<String>,
    pub(crate) emoji_input: Entity<InputState>,
    pub(crate) avatar: Option<String>,
    pub(crate) signature: Entity<TextareaState>,
    /// 签名编辑器是否显示渲染预览（仅 HTML 模式有效）。
    pub(crate) sig_preview: bool,
    // WP-06：高阶账号配置字段
    pub(crate) quota_used_bytes: Option<u64>,
    pub(crate) quota_total_bytes: Option<u64>,
    pub(crate) aliases: Vec<SendAsAlias>,
    pub(crate) alias_name_input: Entity<InputState>,
    pub(crate) alias_email_input: Entity<InputState>,
    pub(crate) alias_reply_to_input: Entity<InputState>,
    pub(crate) signatures: Vec<NamedSignature>,
    pub(crate) active_sig_idx: usize,
    pub(crate) sig_name_input: Entity<InputState>,
    pub(crate) default_new_signature: Option<usize>,
    pub(crate) default_reply_signature: Option<usize>,
    pub(crate) special_folders: SpecialFoldersConfig,
    pub(crate) server_saves_sent_user_touched: bool,
    pub(crate) sync_interval_minutes: Option<u32>,
    pub(crate) download_window_days: u32,
    pub(crate) auto_empty_trash_days: u32,
    pub(crate) auto_empty_junk_days: u32,
    pub(crate) hidden_folders: Vec<String>,
    pub(crate) new_advanced_expanded: bool,
    pub(crate) hidden_folders_expanded: bool,
    pub(crate) confirm_delete_sig: bool,
    pub(crate) last_verify_result: Option<VerifyResult>,
    pub(super) initial_fingerprint: String,
}

/// 切换加密协议时自动联动标准默认端口（自定义端口保持不变）。
pub(super) fn linked_port_for_security(
    current_port: &str,
    is_imap: bool,
    next_tls: bool,
) -> Option<&'static str> {
    let trimmed = current_port.trim();
    match (is_imap, next_tls) {
        (true, true) if matches!(trimmed, "" | "143") => Some("993"),
        (true, false) if matches!(trimmed, "" | "993") => Some("143"),
        (false, true) if matches!(trimmed, "" | "587") => Some("465"),
        (false, false) if matches!(trimmed, "" | "465") => Some("587"),
        _ => None,
    }
}

/// 切换 POP3 加密协议时自动联动标准默认端口（995 ↔ 110，自定义端口保持不变）。
pub(super) fn linked_pop3_port_for_security(
    current_port: &str,
    next_tls: bool,
) -> Option<&'static str> {
    let trimmed = current_port.trim();
    match next_tls {
        true if matches!(trimmed, "" | "110") => Some("995"),
        false if matches!(trimmed, "" | "995") => Some("110"),
        _ => None,
    }
}

/// 校验并解析 1–65535 范围内的端口号，禁止静默回退到默认端口。
pub(crate) fn parse_port(raw: &str, protocol: &str) -> Result<u16, String> {
    match raw.trim().parse::<u16>() {
        Ok(port) if port > 0 => Ok(port),
        _ => Err(format!("{protocol} 端口需为 1–65535 的有效整数")),
    }
}

/// IMAP 表单保存 / 测试前纯字段校验（供 UI 表单与单元测试共用）。
pub(crate) fn validate_imap_form_fields(
    email: &str,
    imap_host: &str,
    imap_port: &str,
    smtp_host: &str,
    smtp_port: &str,
    is_new: bool,
    imap_pass: &str,
) -> Result<(), String> {
    let email = email.trim();
    if email.is_empty() || !email.contains('@') {
        return Err("请输入有效的邮箱地址".to_string());
    }
    if imap_host.trim().is_empty() {
        return Err("请填写 IMAP 服务器地址".to_string());
    }
    if smtp_host.trim().is_empty() {
        return Err("请填写 SMTP 服务器地址".to_string());
    }
    parse_port(imap_port, "IMAP")?;
    parse_port(smtp_port, "SMTP")?;
    if is_new && imap_pass.is_empty() {
        return Err("新增 IMAP 账号时请填写密码或应用专用密码".to_string());
    }
    Ok(())
}

/// POP3 表单保存前纯字段校验（供 UI 表单与单元测试共用）。
#[allow(clippy::too_many_arguments)]
pub(super) fn validate_pop3_form_fields(
    email: &str,
    pop3_host: &str,
    pop3_port: &str,
    pop3_user: &str,
    smtp_host: &str,
    smtp_port: &str,
    is_new: bool,
    pop3_pass: &str,
) -> Result<(), String> {
    let email = email.trim();
    if email.is_empty() || !email.contains('@') {
        return Err("请输入有效的邮箱地址".to_string());
    }
    if pop3_host.trim().is_empty() {
        return Err("请填写 POP3 服务器地址".to_string());
    }
    parse_port(pop3_port, "POP3")?;
    if pop3_user.trim().is_empty() {
        return Err("请填写 POP3 用户名".to_string());
    }
    if smtp_host.trim().is_empty() {
        return Err("请填写 SMTP 服务器地址".to_string());
    }
    parse_port(smtp_port, "SMTP")?;
    if is_new && pop3_pass.is_empty() {
        return Err("新增 POP3 账号时请填写密码或应用专用密码".to_string());
    }
    Ok(())
}

pub(super) struct Pop3ConfigFields<'a> {
    pub pop3_host: &'a str,
    pub pop3_port: &'a str,
    pub pop3_tls: bool,
    pub pop3_user: &'a str,
    pub pop3_leave_on_server: bool,
    pub pop3_delete_after_days: Option<u32>,
}

/// 将 POP3 表单字段写入 [`AccountConfig`]（清空不适用字段与关闭保留副本时的过期删除天数）。
pub(super) fn apply_pop3_fields_to_config(cfg: &mut AccountConfig, fields: Pop3ConfigFields<'_>) {
    cfg.auth_backend = AuthBackend::Pop3Smtp;
    cfg.oauth_client_id.clear();
    cfg.imap_host.clear();
    cfg.imap_port = 993;
    cfg.imap_security = SecurityMode::Tls;
    cfg.imap_username.clear();
    cfg.pop3_host = fields.pop3_host.trim().to_string();
    cfg.pop3_port = fields.pop3_port.trim().parse::<u16>().unwrap_or(995);
    cfg.pop3_security = if fields.pop3_tls {
        SecurityMode::Tls
    } else {
        SecurityMode::StartTls
    };
    cfg.pop3_username = fields.pop3_user.trim().to_string();
    cfg.pop3_leave_on_server = fields.pop3_leave_on_server;
    cfg.pop3_delete_after_days = if fields.pop3_leave_on_server {
        fields.pop3_delete_after_days
    } else {
        None
    };
}

/// JMAP 表单保存前纯字段校验（供 UI 表单与单元测试共用）。
pub(super) fn validate_jmap_form_fields(
    email: &str,
    jmap_url: &str,
    use_bearer: bool,
    jmap_user: &str,
    is_new: bool,
    jmap_pass: &str,
) -> Result<(), String> {
    let email = email.trim();
    if email.is_empty() || !email.contains('@') {
        return Err("请输入有效的邮箱地址".to_string());
    }
    if jmap_url.trim().is_empty() {
        return Err("请填写 JMAP 服务器地址（例如 https://api.fastmail.com）".to_string());
    }
    kitemail_mail_core::jmap::validate_jmap_url(jmap_url)?;
    if !use_bearer && jmap_user.trim().is_empty() {
        return Err("使用账号密码认证时请填写 JMAP 用户名".to_string());
    }
    if is_new && jmap_pass.trim().is_empty() {
        return Err("新增 JMAP 账号时请填写 API Token 或密码".to_string());
    }
    Ok(())
}

/// 将 JMAP 表单字段写入 [`AccountConfig`]（清空不适用的 IMAP/POP3/SMTP 字段）。
pub(super) fn apply_jmap_fields_to_config(
    cfg: &mut AccountConfig,
    jmap_url: &str,
    use_bearer: bool,
    jmap_user: &str,
) {
    cfg.auth_backend = AuthBackend::Jmap;
    cfg.oauth_client_id.clear();
    cfg.imap_host.clear();
    cfg.imap_port = 993;
    cfg.imap_security = SecurityMode::Tls;
    cfg.imap_username.clear();
    cfg.pop3_host.clear();
    cfg.pop3_port = 995;
    cfg.pop3_security = SecurityMode::Tls;
    cfg.pop3_username.clear();
    cfg.pop3_leave_on_server = true;
    cfg.pop3_delete_after_days = None;
    cfg.smtp_host.clear();
    cfg.smtp_port = 465;
    cfg.smtp_security = SecurityMode::Tls;
    cfg.smtp_username.clear();
    cfg.smtp_separate_credentials = false;
    cfg.jmap_url = jmap_url.trim().to_string();
    cfg.jmap_username = if use_bearer {
        String::new()
    } else {
        jmap_user.trim().to_string()
    };
    cfg.special_folders.server_saves_sent = true;
}

pub(super) fn normalize_initial_label(label: Option<&str>, email: &str) -> (String, bool) {
    let trimmed_email = email.trim();
    let trimmed_label = label.map(str::trim).unwrap_or("");
    let synced = trimmed_label.is_empty() || trimmed_label == trimmed_email;
    let initial = if trimmed_label.is_empty() {
        trimmed_email.to_string()
    } else {
        trimmed_label.to_string()
    };
    (initial, synced)
}

pub(super) fn normalize_emoji_opt(emoji: Option<&str>) -> Option<String> {
    emoji
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(4).collect())
}

/// 签名源码渲染成预览 HTML：先按签名白名单清洗（去脚本、事件属性、危险协议），
/// 再按阅读器的规则整形，`TextView::html` 才排得开表格。
pub(super) fn signature_preview_html(body: &str, is_html: bool) -> String {
    if !is_html || body.trim().is_empty() {
        return String::new();
    }
    let html = if markup::looks_like_html(body) {
        body.to_string()
    } else {
        signature::signature_to_html(body, false)
    };
    let html = signature::sanitize_signature_html(&html);
    sanitize_html_for_display_with_options(&html, false, false).0
}

/// 删除第 `rm_idx` 个签名后同步更新默认签名索引：命中被删项时退回「不使用签名」(`None`)，
/// 其余排在其后的索引前移一位。
pub(super) fn adjust_default_sig_after_remove(current: &mut Option<usize>, rm_idx: usize) {
    match *current {
        Some(i) if i == rm_idx => *current = None,
        Some(i) if i > rm_idx => *current = Some(i - 1),
        _ => {}
    }
}

/// 签名落盘前规整（对齐原版把源码粘进签名后立即清洗的做法）：
/// 看起来就是 HTML 源码的按 HTML 处理，并过一遍白名单清洗；
/// HTML 模式下的纯文本转义成等价 HTML，避免标签被当成文字发出去。
pub(super) fn normalize_signatures(signatures: &mut [NamedSignature]) {
    for sig in signatures.iter_mut() {
        let body = sig.body.trim();
        if body.is_empty() {
            continue;
        }
        let html_source =
            markup::looks_like_html(body) || (body.contains('<') && body.contains('>'));
        if sig.is_html || markup::looks_like_html(body) {
            sig.is_html = true;
            sig.body = if html_source {
                signature::sanitize_signature_html(body)
            } else {
                signature::signature_to_html(body, false)
            };
        }
    }
}

impl AccountFormState {
    pub(crate) fn new(
        initial: Option<&AccountConfig>,
        window: &mut Window,
        cx: &mut Context<AccountsPanel>,
    ) -> Self {
        let cfg = initial.cloned().unwrap_or_default();
        let editing_account_id = initial.map(|c| c.id);
        let provider_idx = initial.map(provider_index_for_account).unwrap_or(0);
        let (initial_label, label_synced) =
            normalize_initial_label(cfg.label.as_deref(), &cfg.email);
        let normalized_emoji = normalize_emoji_opt(cfg.emoji.as_deref());

        let label = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("侧栏显示名称（默认同邮箱地址）")
                .default_value(initial_label)
        });
        let display_name = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("寄件人署名（如：张三）")
                .default_value(cfg.display_name.clone())
        });
        let email = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("邮箱地址（如：user@example.com）")
                .default_value(cfg.email.clone())
        });
        let imap_host = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("IMAP 服务器（如：imap.example.com）")
                .default_value(cfg.imap_host.clone())
        });
        let imap_port = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("993")
                .default_value(cfg.imap_port.to_string())
        });
        let imap_user = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("留空默认使用邮箱地址")
                .default_value(cfg.imap_username.clone())
        });
        let imap_pass = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("密码或应用专用密码（存入 Windows 凭据管理器）")
        });
        let pop3_host = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("POP3 服务器（如：pop.example.com）")
                .default_value(cfg.pop3_host.clone())
        });
        let pop3_port = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("995")
                .default_value(cfg.pop3_port.to_string())
        });
        let pop3_user = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("POP3 登录用户名（通常为完整邮箱地址）")
                .default_value(cfg.pop3_username.clone())
        });
        let pop3_pass = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("密码或应用专用密码（存入 Windows 凭据管理器）")
        });
        let jmap_url = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("https://api.fastmail.com 或自建 JMAP 地址")
                .default_value(cfg.jmap_url.clone())
        });
        let jmap_use_bearer = cfg.jmap_username.trim().is_empty();
        let jmap_user = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("JMAP 登录用户名（Basic 认证时填写）")
                .default_value(cfg.jmap_username.clone())
        });
        let jmap_pass = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("API Token 或密码（存入 Windows 凭据管理器）")
        });
        let smtp_host = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("SMTP 服务器（如：smtp.example.com）")
                .default_value(cfg.smtp_host.clone())
        });
        let smtp_port = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("465")
                .default_value(cfg.smtp_port.to_string())
        });
        let smtp_user = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("SMTP 独立用户名（可选）")
                .default_value(cfg.smtp_username.clone())
        });
        let smtp_pass = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("SMTP 独立授权码（启用独立凭据时填写）")
        });
        let oauth_client_id = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("可选：自定义 Microsoft Entra Client ID（留空使用内置）")
                .default_value(cfg.oauth_client_id.clone())
        });
        let emoji_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("输入或选择单个 Emoji，如 💼")
                .default_value(normalized_emoji.clone().unwrap_or_default())
        });
        let initial_signatures = if !cfg.signatures.is_empty() {
            cfg.signatures.clone()
        } else {
            vec![NamedSignature {
                name: "默认签名".to_string(),
                body: cfg.signature.clone(),
                is_html: false,
            }]
        };
        let initial_sig_body = initial_signatures
            .first()
            .map(|s| s.body.clone())
            .unwrap_or_default();
        let initial_sig_name = initial_signatures
            .first()
            .map(|s| s.name.clone())
            .unwrap_or_else(|| "默认签名".to_string());
        let signature = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(3, 6)
                .placeholder("可选：邮件签名（可在下方指定新邮件与回复/转发默认签名）")
                .default_value(initial_sig_body)
        });
        let sig_name_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("签名名称（如：商务签名 / 简短回复）")
                .default_value(initial_sig_name)
        });
        let alias_name_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("发件人显示名称（可选）"));
        let alias_email_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("别名邮箱地址（如：sales@example.com）")
        });
        let alias_reply_to_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Reply-To 回复地址（可选）"));

        // 实时同步邮箱 -> 默认昵称，并随用户输入刷新 72px 外观预览与清除过期错误。
        cx.subscribe_in(
            &email,
            window,
            |this, input, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::Change) {
                    let email_val = input.read(cx).value().to_string();
                    if this.form.editing_account_id.is_none()
                        && !this.form.server_saves_sent_user_touched
                    {
                        this.form.special_folders.server_saves_sent =
                            if this.form.current_provider().kind == ProviderKind::Jmap {
                                true
                            } else {
                                config::default_server_saves_sent_for_email(&email_val)
                            };
                    }
                    if this.form.label_synced {
                        this.form
                            .label
                            .update(cx, |s, cx| s.set_value(email_val, window, cx));
                    }
                    cx.notify();
                }
            },
        )
        .detach();

        cx.subscribe_in(&label, window, |this, input, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::Change) {
                let label_val = input.read(cx).value().trim().to_string();
                let email_val = this.form.email.read(cx).value().trim().to_string();
                this.form.label_synced = label_val.is_empty() || label_val == email_val;
                cx.notify();
            }
        })
        .detach();

        cx.subscribe_in(
            &emoji_input,
            window,
            |this, input, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    let raw = input.read(cx).value().trim().to_string();
                    this.form.emoji = if raw.is_empty() {
                        None
                    } else {
                        Some(raw.chars().take(4).collect())
                    };
                    cx.notify();
                }
            },
        )
        .detach();

        for watched in [
            &display_name,
            &imap_host,
            &imap_port,
            &imap_pass,
            &pop3_host,
            &pop3_port,
            &pop3_user,
            &pop3_pass,
            &jmap_url,
            &jmap_user,
            &jmap_pass,
            &smtp_host,
            &smtp_port,
            &alias_email_input,
        ] {
            cx.subscribe(watched, |_this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            })
            .detach();
        }

        for alias_input in [&alias_name_input, &alias_email_input, &alias_reply_to_input] {
            cx.subscribe_in(
                alias_input,
                window,
                |this, _, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::PressEnter { .. })
                        && !this.app.read(cx).demo_mode
                    {
                        if !this.form.try_add_alias(window, cx) {
                            this.app.update(cx, |app, cx| {
                                app.push_settings_or_main_toast(
                                    "account-form-validation",
                                    ToastKind::Error,
                                    "请输入有效的别名邮箱地址",
                                    None,
                                    cx,
                                );
                            });
                        }
                        cx.notify();
                    }
                },
            )
            .detach();
        }

        let special_folders = if editing_account_id.is_none() && !cfg.email.is_empty() {
            SpecialFoldersConfig {
                server_saves_sent: config::default_server_saves_sent_for_email(&cfg.email),
                ..cfg.special_folders.clone()
            }
        } else {
            cfg.special_folders.clone()
        };
        let avatar_mode = if cfg.avatar.is_some() {
            AvatarDisplayMode::Picture
        } else if normalized_emoji.is_some() || !cfg.use_brand_avatar {
            AvatarDisplayMode::InitialsOrEmoji
        } else {
            AvatarDisplayMode::BrandDefault
        };
        let mut form = Self {
            editing_account_id,
            session_generation: 0,
            provider_idx,
            original_enabled: cfg.enabled,
            original_auth_backend: cfg.auth_backend,
            label,
            label_synced,
            display_name,
            email,
            imap_host,
            imap_port,
            imap_tls: cfg.imap_security == SecurityMode::Tls,
            imap_user,
            imap_pass,
            pop3_host,
            pop3_port,
            pop3_tls: cfg.pop3_security == SecurityMode::Tls,
            pop3_user,
            pop3_pass,
            pop3_leave_on_server: cfg.pop3_leave_on_server,
            pop3_delete_after_days: cfg.pop3_delete_after_days,
            jmap_url,
            jmap_use_bearer,
            jmap_user,
            jmap_pass,
            smtp_host,
            smtp_port,
            smtp_tls: cfg.smtp_security == SecurityMode::Tls,
            smtp_separate: cfg.smtp_separate_credentials,
            smtp_user,
            smtp_pass,
            oauth_client_id,
            ms_advanced_expanded: !cfg.oauth_client_id.trim().is_empty(),
            in_unified: cfg.in_unified,
            push_override: cfg.push_override,
            color: cfg.color,
            avatar_mode,
            emoji: normalized_emoji,
            emoji_input,
            avatar: cfg.avatar,
            signature,
            sig_preview: false,
            quota_used_bytes: cfg.quota_used_bytes,
            quota_total_bytes: cfg.quota_total_bytes,
            aliases: cfg.aliases,
            alias_name_input,
            alias_email_input,
            alias_reply_to_input,
            signatures: initial_signatures,
            active_sig_idx: 0,
            sig_name_input,
            default_new_signature: cfg.default_new_signature,
            default_reply_signature: cfg.default_reply_signature,
            special_folders,
            server_saves_sent_user_touched: false,
            sync_interval_minutes: cfg.sync_interval_minutes,
            download_window_days: cfg.download_window_days,
            auto_empty_trash_days: cfg.auto_empty_trash_days,
            auto_empty_junk_days: cfg.auto_empty_junk_days,
            hidden_folders: cfg.hidden_folders,
            new_advanced_expanded: false,
            hidden_folders_expanded: false,
            confirm_delete_sig: false,
            last_verify_result: None,
            initial_fingerprint: String::new(),
        };
        form.snapshot_clean(cx);
        form
    }

    pub(crate) fn load_account(
        &mut self,
        cfg: Option<&AccountConfig>,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.session_generation = self.session_generation.wrapping_add(1);
        let c = cfg.cloned().unwrap_or_default();
        self.editing_account_id = cfg.map(|a| a.id);
        self.provider_idx = cfg.map(provider_index_for_account).unwrap_or(0);
        self.original_enabled = c.enabled;
        self.original_auth_backend = c.auth_backend;
        let (initial_label, label_synced) = normalize_initial_label(c.label.as_deref(), &c.email);
        let normalized_emoji = normalize_emoji_opt(c.emoji.as_deref());
        self.label_synced = label_synced;

        self.label
            .update(cx, |s, cx| s.set_value(initial_label, window, cx));
        self.display_name
            .update(cx, |s, cx| s.set_value(c.display_name, window, cx));
        self.email
            .update(cx, |s, cx| s.set_value(c.email, window, cx));
        self.imap_host
            .update(cx, |s, cx| s.set_value(c.imap_host, window, cx));
        self.imap_port
            .update(cx, |s, cx| s.set_value(c.imap_port.to_string(), window, cx));
        self.imap_tls = c.imap_security == SecurityMode::Tls;
        self.imap_user
            .update(cx, |s, cx| s.set_value(c.imap_username, window, cx));
        self.imap_pass
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.pop3_host
            .update(cx, |s, cx| s.set_value(c.pop3_host, window, cx));
        self.pop3_port
            .update(cx, |s, cx| s.set_value(c.pop3_port.to_string(), window, cx));
        self.pop3_tls = c.pop3_security == SecurityMode::Tls;
        self.pop3_user
            .update(cx, |s, cx| s.set_value(c.pop3_username, window, cx));
        self.pop3_pass
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.pop3_leave_on_server = c.pop3_leave_on_server;
        self.pop3_delete_after_days = c.pop3_delete_after_days;
        self.jmap_url
            .update(cx, |s, cx| s.set_value(c.jmap_url, window, cx));
        self.jmap_use_bearer = c.jmap_username.trim().is_empty();
        self.jmap_user
            .update(cx, |s, cx| s.set_value(c.jmap_username, window, cx));
        self.jmap_pass
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.smtp_host
            .update(cx, |s, cx| s.set_value(c.smtp_host, window, cx));
        self.smtp_port
            .update(cx, |s, cx| s.set_value(c.smtp_port.to_string(), window, cx));
        self.smtp_tls = c.smtp_security == SecurityMode::Tls;
        self.smtp_separate = c.smtp_separate_credentials;
        self.smtp_user
            .update(cx, |s, cx| s.set_value(c.smtp_username, window, cx));
        self.smtp_pass
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.ms_advanced_expanded = !c.oauth_client_id.trim().is_empty();
        self.oauth_client_id
            .update(cx, |s, cx| s.set_value(c.oauth_client_id, window, cx));
        self.in_unified = c.in_unified;
        self.push_override = c.push_override;
        self.color = c.color;
        self.avatar_mode = if c.avatar.is_some() {
            AvatarDisplayMode::Picture
        } else if normalized_emoji.is_some() || !c.use_brand_avatar {
            AvatarDisplayMode::InitialsOrEmoji
        } else {
            AvatarDisplayMode::BrandDefault
        };
        self.emoji = normalized_emoji.clone();
        self.emoji_input.update(cx, |s, cx| {
            s.set_value(normalized_emoji.unwrap_or_default(), window, cx)
        });
        self.avatar = c.avatar;
        let loaded_sigs = if !c.signatures.is_empty() {
            c.signatures
        } else {
            vec![NamedSignature {
                name: "默认签名".to_string(),
                body: c.signature.clone(),
                is_html: false,
            }]
        };
        let first_body = loaded_sigs
            .first()
            .map(|s| s.body.clone())
            .unwrap_or_default();
        let first_name = loaded_sigs
            .first()
            .map(|s| s.name.clone())
            .unwrap_or_else(|| "默认签名".to_string());
        self.signatures = loaded_sigs;
        self.active_sig_idx = 0;
        self.sig_preview = false;
        self.signature
            .update(cx, |s, cx| s.set_value(first_body, window, cx));
        self.sig_name_input
            .update(cx, |s, cx| s.set_value(first_name, window, cx));
        self.quota_used_bytes = c.quota_used_bytes;
        self.quota_total_bytes = c.quota_total_bytes;
        self.aliases = c.aliases;
        self.alias_name_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.alias_email_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.alias_reply_to_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.default_new_signature = c.default_new_signature;
        self.default_reply_signature = c.default_reply_signature;
        self.special_folders = c.special_folders;
        self.server_saves_sent_user_touched = false;
        self.sync_interval_minutes = c.sync_interval_minutes;
        self.download_window_days = c.download_window_days;
        self.auto_empty_trash_days = c.auto_empty_trash_days;
        self.auto_empty_junk_days = c.auto_empty_junk_days;
        self.hidden_folders = c.hidden_folders;
        self.new_advanced_expanded = false;
        self.hidden_folders_expanded = false;
        self.confirm_delete_sig = false;
        self.last_verify_result = None;
        self.snapshot_clean(cx);
    }

    /// 载入空白账号并预选指定服务商预设（例如从欢迎页卡片跳入），视为干净初始状态。
    pub(crate) fn apply_provider_for_new(
        &mut self,
        provider_idx: usize,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.load_account(None, window, cx);
        self.select_provider(provider_idx, window, cx);
        self.snapshot_clean(cx);
    }

    /// 在编辑器中切换服务商预设（不重置脏基线，以便触发未保存离开保护）。
    pub(crate) fn select_provider(
        &mut self,
        provider_idx: usize,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(provider) = ACCOUNT_PROVIDERS.get(provider_idx) else {
            return;
        };
        self.provider_idx = provider_idx;
        self.last_verify_result = None;
        if provider.kind == ProviderKind::Preset {
            self.imap_host
                .update(cx, |s, cx| s.set_value(provider.imap_host, window, cx));
            self.imap_port.update(cx, |s, cx| {
                s.set_value(provider.imap_port.to_string(), window, cx)
            });
            self.imap_tls = provider.imap_tls;
            self.smtp_host
                .update(cx, |s, cx| s.set_value(provider.smtp_host, window, cx));
            self.smtp_port.update(cx, |s, cx| {
                s.set_value(provider.smtp_port.to_string(), window, cx)
            });
            self.smtp_tls = provider.smtp_tls;
        } else if provider.kind == ProviderKind::Pop3
            && (self.editing_account_id.is_none()
                || self.pop3_host.read(cx).value().trim().is_empty())
        {
            self.pop3_port.update(cx, |s, cx| {
                s.set_value(provider.pop3_port.to_string(), window, cx)
            });
            self.pop3_tls = provider.pop3_tls;
            if self.smtp_host.read(cx).value().trim().is_empty() {
                self.smtp_port.update(cx, |s, cx| {
                    s.set_value(provider.smtp_port.to_string(), window, cx)
                });
                self.smtp_tls = provider.smtp_tls;
            }
        } else if provider.kind == ProviderKind::Jmap && self.editing_account_id.is_none() {
            self.jmap_use_bearer = true;
        }
        if self.editing_account_id.is_none() && !self.server_saves_sent_user_touched {
            let email_val = self.email.read(cx).value().to_string();
            self.special_folders.server_saves_sent = if provider.kind == ProviderKind::Jmap {
                true
            } else if !email_val.trim().is_empty() {
                config::default_server_saves_sent_for_email(&email_val)
            } else {
                matches!(provider.id, "gmail" | "microsoft" | "icloud")
            };
        }
    }

    /// 将当前激活签名的名称与正文从输入框写回 `self.signatures` 列表。
    pub(crate) fn sync_active_signature_from_inputs(&mut self, cx: &App) {
        if let Some(sig) = self.signatures.get_mut(self.active_sig_idx) {
            let name = self.sig_name_input.read(cx).value().trim().to_string();
            sig.name = if name.is_empty() {
                format!("签名 {}", self.active_sig_idx + 1)
            } else {
                name
            };
            sig.body = self.signature.read(cx).value().to_string();
        }
    }

    /// 切换到指定索引的命名签名。
    pub(crate) fn select_signature(&mut self, idx: usize, window: &mut Window, cx: &mut App) {
        if idx >= self.signatures.len() {
            return;
        }
        self.sync_active_signature_from_inputs(cx);
        self.active_sig_idx = idx;
        self.sig_preview = false;
        self.confirm_delete_sig = false;
        let sig = self.signatures[idx].clone();
        self.sig_name_input
            .update(cx, |s, cx| s.set_value(sig.name, window, cx));
        self.signature
            .update(cx, |s, cx| s.set_value(sig.body, window, cx));
    }

    /// 校验并添加发信别名（供「添加别名」按钮与输入框回车共用）。
    pub(crate) fn try_add_alias(&mut self, window: &mut Window, cx: &mut App) -> bool {
        let email = self.alias_email_input.read(cx).value().trim().to_string();
        if email.is_empty() || !email.contains('@') {
            return false;
        }
        let name = self.alias_name_input.read(cx).value().trim().to_string();
        let reply_to = self
            .alias_reply_to_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        let is_default = self.aliases.is_empty();
        self.aliases.push(SendAsAlias {
            name,
            email,
            reply_to,
            is_default,
        });
        self.alias_name_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.alias_email_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.alias_reply_to_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        true
    }

    /// 切换 IMAP 加密协议并在端口为标准默认值（993 / 143）时自动联动。
    pub(crate) fn set_imap_security(&mut self, next_tls: bool, window: &mut Window, cx: &mut App) {
        self.imap_tls = next_tls;
        let current_port = self.imap_port.read(cx).value().to_string();
        if let Some(next_port) = linked_port_for_security(&current_port, true, next_tls) {
            self.imap_port
                .update(cx, |s, cx| s.set_value(next_port, window, cx));
        }
    }

    /// 切换 POP3 加密协议并在端口为标准默认值（995 / 110）时自动联动。
    pub(crate) fn set_pop3_security(&mut self, next_tls: bool, window: &mut Window, cx: &mut App) {
        self.pop3_tls = next_tls;
        let current_port = self.pop3_port.read(cx).value().to_string();
        if let Some(next_port) = linked_pop3_port_for_security(&current_port, next_tls) {
            self.pop3_port
                .update(cx, |s, cx| s.set_value(next_port, window, cx));
        }
    }

    /// 切换 SMTP 加密协议并在端口为标准默认值（465 / 587）时自动联动。
    pub(crate) fn set_smtp_security(&mut self, next_tls: bool, window: &mut Window, cx: &mut App) {
        self.smtp_tls = next_tls;
        let current_port = self.smtp_port.read(cx).value().to_string();
        if let Some(next_port) = linked_port_for_security(&current_port, false, next_tls) {
            self.smtp_port
                .update(cx, |s, cx| s.set_value(next_port, window, cx));
        }
    }

    fn fingerprint(&self, cx: &App) -> String {
        format!(
            "{:?}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{:?}|{:?}|{}|{:?}|{:?}|{}|{:?}|{:?}|{}|{:?}|{:?}|{:?}|{:?}|{}|{}|{}|{:?}",
            self.editing_account_id,
            self.provider_idx,
            self.original_enabled,
            self.label.read(cx).value().trim(),
            self.display_name.read(cx).value().trim(),
            self.email.read(cx).value().trim(),
            self.imap_host.read(cx).value().trim(),
            self.imap_port.read(cx).value().trim(),
            self.imap_tls,
            self.imap_user.read(cx).value().trim(),
            self.imap_pass.read(cx).value(),
            self.pop3_host.read(cx).value().trim(),
            self.pop3_port.read(cx).value().trim(),
            self.pop3_tls,
            self.pop3_user.read(cx).value().trim(),
            self.pop3_pass.read(cx).value(),
            self.pop3_leave_on_server,
            self.pop3_delete_after_days
                .map(|d| d.to_string())
                .unwrap_or_default(),
            self.jmap_url.read(cx).value().trim(),
            self.jmap_use_bearer,
            self.jmap_user.read(cx).value().trim(),
            self.jmap_pass.read(cx).value(),
            self.smtp_host.read(cx).value().trim(),
            self.smtp_port.read(cx).value().trim(),
            self.smtp_tls,
            self.smtp_separate,
            self.smtp_user.read(cx).value().trim(),
            self.smtp_pass.read(cx).value(),
            self.oauth_client_id.read(cx).value().trim(),
            self.in_unified,
            self.push_override.map(|v| if v { "1" } else { "0" }).unwrap_or("n"),
            self.color,
            match self.avatar_mode {
                AvatarDisplayMode::BrandDefault => 0u8,
                AvatarDisplayMode::InitialsOrEmoji => 1,
                AvatarDisplayMode::Picture => 2,
            },
            self.emoji.as_deref().unwrap_or(""),
            self.avatar,
            self.signature.read(cx).value(),
            self.emoji_input.read(cx).value().trim(),
            self.aliases,
            self.signatures,
            self.sig_name_input.read(cx).value().trim(),
            self.default_new_signature,
            self.default_reply_signature,
            self.special_folders,
            self.sync_interval_minutes,
            self.download_window_days,
            self.auto_empty_trash_days,
            self.auto_empty_junk_days,
            self.hidden_folders,
        )
    }

    pub(crate) fn snapshot_clean(&mut self, cx: &App) {
        self.initial_fingerprint = self.fingerprint(cx);
    }

    pub(crate) fn is_dirty(&self, cx: &App) -> bool {
        self.fingerprint(cx) != self.initial_fingerprint
    }

    pub(super) fn current_provider(&self) -> &'static AccountProvider {
        ACCOUNT_PROVIDERS
            .get(self.provider_idx)
            .unwrap_or(&ACCOUNT_PROVIDERS[0])
    }

    /// 保存前字段校验；错误文案与 Linux 表单提示保持一致。
    pub(crate) fn validate_before_save(&self, cx: &App) -> Result<(), String> {
        let provider = self.current_provider();
        if provider.kind == ProviderKind::Microsoft && self.editing_account_id.is_none() {
            return Err("请先点击「使用 Microsoft 账号登录」在浏览器中完成授权".to_string());
        }
        if provider.kind == ProviderKind::Microsoft {
            return Ok(());
        }
        if provider.kind == ProviderKind::Jmap {
            let email = self.email.read(cx).value().to_string();
            let jmap_url = self.jmap_url.read(cx).value().to_string();
            let jmap_user = self.jmap_user.read(cx).value().to_string();
            let jmap_pass = self.jmap_pass.read(cx).value().to_string();
            return validate_jmap_form_fields(
                &email,
                &jmap_url,
                self.jmap_use_bearer,
                &jmap_user,
                self.editing_account_id.is_none(),
                &jmap_pass,
            );
        }
        if provider.kind == ProviderKind::Pop3 {
            let email = self.email.read(cx).value().to_string();
            let pop3_host = self.pop3_host.read(cx).value().to_string();
            let pop3_port = self.pop3_port.read(cx).value().to_string();
            let pop3_user = self.pop3_user.read(cx).value().to_string();
            let smtp_host = self.smtp_host.read(cx).value().to_string();
            let smtp_port = self.smtp_port.read(cx).value().to_string();
            let pop3_pass = self.pop3_pass.read(cx).value().to_string();
            return validate_pop3_form_fields(
                &email,
                &pop3_host,
                &pop3_port,
                &pop3_user,
                &smtp_host,
                &smtp_port,
                self.editing_account_id.is_none(),
                &pop3_pass,
            );
        }

        let email = self.email.read(cx).value().to_string();
        let imap_host = self.imap_host.read(cx).value().to_string();
        let imap_port = self.imap_port.read(cx).value().to_string();
        let smtp_host = self.smtp_host.read(cx).value().to_string();
        let smtp_port = self.smtp_port.read(cx).value().to_string();
        let imap_pass = self.imap_pass.read(cx).value().to_string();
        validate_imap_form_fields(
            &email,
            &imap_host,
            &imap_port,
            &smtp_host,
            &smtp_port,
            self.editing_account_id.is_none(),
            &imap_pass,
        )
    }

    pub(crate) fn set_verify_result(&mut self, ok: bool, message: impl Into<SharedString>) {
        self.last_verify_result = Some(VerifyResult {
            ok,
            message: message.into(),
        });
    }

    /// 统一账号保存入口：防重入 + 保存前校验 + 采集（拒绝非法端口静默回退）+ 提交后台保存。
    pub(crate) fn submit_save(
        &self,
        app_entity: &Entity<HylkiApp>,
        cx: &mut App,
    ) -> Result<bool, String> {
        {
            let app = app_entity.read(cx);
            if app.demo_mode || app.account_saving {
                return Ok(false);
            }
        }
        self.validate_before_save(cx)?;
        let existing = app_entity.read(cx).accounts.clone();
        let (cfg, imap_pwd, smtp_pwd) = self.collect(&existing, cx)?;
        app_entity.update(cx, |app, cx| {
            app.save_account_config(cfg, imap_pwd, smtp_pwd, cx);
        });
        Ok(true)
    }

    /// 统一连接测试入口：先执行 `validate_before_save`，校验失败同步落入 `last_verify_result`。
    pub(crate) fn submit_verify(
        &mut self,
        app_entity: &Entity<HylkiApp>,
        cx: &mut App,
    ) -> Result<bool, String> {
        {
            let app = app_entity.read(cx);
            if app.demo_mode || app.account_verifying || app.account_saving {
                return Ok(false);
            }
        }
        if let Err(msg) = self.validate_before_save(cx) {
            self.set_verify_result(false, msg.clone());
            return Err(msg);
        }
        let existing = app_entity.read(cx).accounts.clone();
        let (cfg, imap_pwd, smtp_pwd) = match self.collect(&existing, cx) {
            Ok(v) => v,
            Err(msg) => {
                self.set_verify_result(false, msg.clone());
                return Err(msg);
            }
        };
        self.last_verify_result = None;
        app_entity.update(cx, |app, cx| {
            app.verify_account_config(cfg, imap_pwd, smtp_pwd, cx);
        });
        Ok(true)
    }

    /// 采集表单生成 [`AccountConfig`] 及凭据；保留 OAuth2 账号协议而不误写为密码模式，
    /// 并对当前协议相关端口进行显式校验而非静默回退默认值。
    pub(crate) fn collect(
        &self,
        existing_accounts: &[AccountConfig],
        cx: &App,
    ) -> Result<(AccountConfig, String, Option<String>), String> {
        let email = self.email.read(cx).value().trim().to_string();
        let raw_label = self.label.read(cx).value().trim().to_string();
        let label = if raw_label.is_empty() || raw_label == email {
            None
        } else {
            Some(raw_label)
        };
        let id = self
            .editing_account_id
            .unwrap_or_else(|| config::next_account_id(existing_accounts));

        let color = self
            .color
            .as_deref()
            .filter(|c| avatar::parse_hex_color(c).is_some())
            .map(|c| c.trim().to_ascii_lowercase());
        let emoji = if self.avatar_mode == AvatarDisplayMode::InitialsOrEmoji {
            self.emoji
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.chars().take(4).collect())
        } else {
            None
        };
        let avatar_file = if self.avatar_mode == AvatarDisplayMode::Picture {
            self.avatar
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        } else {
            None
        };
        let use_brand_avatar = self.avatar_mode == AvatarDisplayMode::BrandDefault;

        let existing_acc = self
            .editing_account_id
            .and_then(|aid| existing_accounts.iter().find(|a| a.id == aid));
        let is_oauth = self.editing_account_id.is_some()
            && self.original_auth_backend == AuthBackend::MicrosoftGraphOAuth2
            && self.current_provider().kind == ProviderKind::Microsoft;

        let mut collected_signatures = self.signatures.clone();
        if let Some(active) = collected_signatures.get_mut(self.active_sig_idx) {
            let name = self.sig_name_input.read(cx).value().trim().to_string();
            active.name = if name.is_empty() {
                format!("签名 {}", self.active_sig_idx + 1)
            } else {
                name
            };
            active.body = self.signature.read(cx).value().to_string();
        }
        normalize_signatures(&mut collected_signatures);
        let primary_sig = self
            .default_new_signature
            .and_then(|idx| collected_signatures.get(idx))
            .map(|s| s.body.clone())
            .unwrap_or_default();

        if is_oauth {
            let base = existing_acc.cloned().unwrap_or_default();
            let cfg = AccountConfig {
                id,
                auth_backend: AuthBackend::MicrosoftGraphOAuth2,
                oauth_client_id: self.oauth_client_id.read(cx).value().trim().to_string(),
                label,
                enabled: self.original_enabled,
                display_name: self.display_name.read(cx).value().trim().to_string(),
                email: if email.is_empty() { base.email } else { email },
                imap_host: base.imap_host,
                imap_port: base.imap_port,
                imap_security: base.imap_security,
                imap_username: base.imap_username,
                smtp_host: base.smtp_host,
                smtp_port: base.smtp_port,
                smtp_security: base.smtp_security,
                smtp_username: base.smtp_username,
                smtp_separate_credentials: base.smtp_separate_credentials,
                signature: primary_sig,
                color,
                emoji,
                avatar: avatar_file,
                use_brand_avatar,
                in_unified: self.in_unified,
                push_override: self.push_override,
                quota_used_bytes: self.quota_used_bytes,
                quota_total_bytes: self.quota_total_bytes,
                aliases: self.aliases.clone(),
                signatures: collected_signatures,
                default_new_signature: self.default_new_signature,
                default_reply_signature: self.default_reply_signature,
                special_folders: self.special_folders.clone(),
                sync_interval_minutes: self.sync_interval_minutes,
                download_window_days: self.download_window_days,
                auto_empty_trash_days: self.auto_empty_trash_days,
                auto_empty_junk_days: self.auto_empty_junk_days,
                hidden_folders: self.hidden_folders.clone(),
                storage_dir: base.storage_dir,
                ..Default::default()
            };
            return Ok((cfg, String::new(), None));
        }

        let imap_user = self.imap_user.read(cx).value().trim().to_string();
        let smtp_user = self.smtp_user.read(cx).value().trim().to_string();
        let is_pop3 = self.current_provider().kind == ProviderKind::Pop3;
        let is_jmap = self.current_provider().kind == ProviderKind::Jmap;
        let (imap_port, smtp_port) = if is_jmap {
            (993, 465)
        } else if is_pop3 {
            let _ = parse_port(&self.pop3_port.read(cx).value(), "POP3")?;
            let smtp_port = parse_port(&self.smtp_port.read(cx).value(), "SMTP")?;
            (993, smtp_port)
        } else {
            let imap_port = parse_port(&self.imap_port.read(cx).value(), "IMAP")?;
            let smtp_port = parse_port(&self.smtp_port.read(cx).value(), "SMTP")?;
            (imap_port, smtp_port)
        };
        let mut cfg = AccountConfig {
            id,
            auth_backend: if is_jmap {
                AuthBackend::Jmap
            } else if is_pop3 {
                AuthBackend::Pop3Smtp
            } else {
                AuthBackend::Password
            },
            oauth_client_id: String::new(),
            label,
            enabled: self.original_enabled,
            display_name: self.display_name.read(cx).value().trim().to_string(),
            email: email.clone(),
            imap_host: self.imap_host.read(cx).value().trim().to_string(),
            imap_port,
            imap_security: if self.imap_tls {
                SecurityMode::Tls
            } else {
                SecurityMode::StartTls
            },
            imap_username: if imap_user.is_empty() {
                email
            } else {
                imap_user
            },
            smtp_host: self.smtp_host.read(cx).value().trim().to_string(),
            smtp_port,
            smtp_security: if self.smtp_tls {
                SecurityMode::Tls
            } else {
                SecurityMode::StartTls
            },
            smtp_username: smtp_user,
            smtp_separate_credentials: self.smtp_separate,
            signature: primary_sig,
            color,
            emoji,
            avatar: avatar_file,
            use_brand_avatar,
            in_unified: self.in_unified,
            push_override: self.push_override,
            quota_used_bytes: self.quota_used_bytes,
            quota_total_bytes: self.quota_total_bytes,
            aliases: self.aliases.clone(),
            signatures: collected_signatures,
            default_new_signature: self.default_new_signature,
            default_reply_signature: self.default_reply_signature,
            special_folders: self.special_folders.clone(),
            sync_interval_minutes: self.sync_interval_minutes,
            download_window_days: self.download_window_days,
            auto_empty_trash_days: self.auto_empty_trash_days,
            auto_empty_junk_days: self.auto_empty_junk_days,
            hidden_folders: self.hidden_folders.clone(),
            storage_dir: existing_acc.and_then(|a| a.storage_dir.clone()),
            ..Default::default()
        };
        let inbound_pwd = if is_jmap {
            let jmap_url = self.jmap_url.read(cx).value().to_string();
            let jmap_user = self.jmap_user.read(cx).value().to_string();
            apply_jmap_fields_to_config(&mut cfg, &jmap_url, self.jmap_use_bearer, &jmap_user);
            self.jmap_pass.read(cx).value().to_string()
        } else if is_pop3 {
            let pop3_host = self.pop3_host.read(cx).value().to_string();
            let pop3_port = self.pop3_port.read(cx).value().to_string();
            let pop3_user = self.pop3_user.read(cx).value().to_string();
            apply_pop3_fields_to_config(
                &mut cfg,
                Pop3ConfigFields {
                    pop3_host: &pop3_host,
                    pop3_port: &pop3_port,
                    pop3_tls: self.pop3_tls,
                    pop3_user: &pop3_user,
                    pop3_leave_on_server: self.pop3_leave_on_server,
                    pop3_delete_after_days: self.pop3_delete_after_days,
                },
            );
            self.pop3_pass.read(cx).value().to_string()
        } else {
            self.imap_pass.read(cx).value().to_string()
        };
        let smtp_pwd = if is_jmap || !self.smtp_separate {
            None
        } else {
            let v = self.smtp_pass.read(cx).value().to_string();
            if v.is_empty() {
                None
            } else {
                Some(v)
            }
        };
        Ok((cfg, inbound_pwd, smtp_pwd))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_port_rejects_invalid_and_zero_ports_explicitly() {
        assert_eq!(parse_port("993", "IMAP"), Ok(993));
        assert_eq!(parse_port(" 465 ", "SMTP"), Ok(465));
        assert_eq!(parse_port("1", "POP3"), Ok(1));
        assert_eq!(parse_port("65535", "SMTP"), Ok(65535));

        for invalid in ["", "   ", "0", "-1", "65536", "70000", "abc", "993a"] {
            let err = parse_port(invalid, "IMAP").unwrap_err();
            assert_eq!(err, "IMAP 端口需为 1–65535 的有效整数", "input={invalid:?}");
        }
    }

    #[test]
    fn validate_imap_form_fields_reports_port_and_credential_errors() {
        assert!(validate_imap_form_fields(
            "user@example.com",
            "imap.example.com",
            "993",
            "smtp.example.com",
            "465",
            true,
            "secret",
        )
        .is_ok());

        // 编辑已有账号允许密码留空保留旧凭据。
        assert!(validate_imap_form_fields(
            "user@example.com",
            "imap.example.com",
            "993",
            "smtp.example.com",
            "465",
            false,
            "",
        )
        .is_ok());

        let bad_imap_port = validate_imap_form_fields(
            "user@example.com",
            "imap.example.com",
            "0",
            "smtp.example.com",
            "465",
            true,
            "secret",
        )
        .unwrap_err();
        assert!(bad_imap_port.contains("IMAP 端口"));

        let bad_smtp_port = validate_imap_form_fields(
            "user@example.com",
            "imap.example.com",
            "993",
            "smtp.example.com",
            "not-a-port",
            true,
            "secret",
        )
        .unwrap_err();
        assert!(bad_smtp_port.contains("SMTP 端口"));

        assert!(validate_imap_form_fields(
            "user@example.com",
            "imap.example.com",
            "993",
            "smtp.example.com",
            "465",
            true,
            "",
        )
        .is_err());
    }
}
