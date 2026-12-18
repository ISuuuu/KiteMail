//! 新邮件系统通知的动作按钮（审计第 16 项）。
//!
//! Windows 侧使用 OS 内置 WinRT `Windows.UI.Notifications`（ToastNotification）
//! 渲染单封新邮件通知的操作按钮；`Shell_NotifyIconW` 气泡作为回退路径保留
//! （见 `tray.rs`）。本模块同时承载与平台无关的决策纯函数：
//!
//! - 按用户偏好裁剪通知动作列表（最多 3 个，按 `NotificationButton::ALL`
//!   顺序），与设置页「通知操作按钮」的 6 选 3 语义一致；
//! - 单封 vs 多封合并通知的渲染策略（多封只显示摘要、不带动作）；
//! - 锁屏 / 应用锁定时禁用动作；
//! - toast `arguments` 参数的编解码（只携带动作 ID 与邮件本地引用）；
//! - toast XML 的文本转义。

use kitemail_mail_core::config::{NotificationButton, NotificationButtons};

/// 单封通知最多渲染的动作按钮数（与设置页 6 选 3 上限一致）。
pub(crate) const MAX_NOTIFICATION_ACTIONS: usize = 3;

/// toast 参数里指向一封邮件的本地引用（账号 ID + 稳定邮件标识）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MailNotificationRef {
    pub(crate) account_id: u32,
    pub(crate) folder_id: u32,
    pub(crate) message_id: u32,
    pub(crate) uid: u32,
}

impl MailNotificationRef {
    pub(crate) fn new(account_id: u32, folder_id: u32, message_id: u32, uid: u32) -> Self {
        Self {
            account_id,
            folder_id,
            message_id,
            uid,
        }
    }
}

/// 一次 toast 激活事件解码后的载荷：默认点击（打开邮件）或某个动作按钮。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ToastActivation {
    /// `None` 表示点击通知主体（打开邮件）；`Some` 为用户点下的动作按钮。
    pub(crate) button: Option<NotificationButton>,
    pub(crate) reference: MailNotificationRef,
}

/// toast `launch` / 按钮 `arguments` 的默认动作 key（打开邮件）。
const OPEN_ACTION_KEY: &str = "open";

/// 按用户偏好生成通知动作列表：保持 `NotificationButton::ALL` 的展示顺序，
/// 只保留偏好中开启的按钮，并防御性地裁剪到 [`MAX_NOTIFICATION_ACTIONS`]。
pub(crate) fn select_notification_actions(
    buttons: &NotificationButtons,
) -> Vec<NotificationButton> {
    let mut out = Vec::new();
    for button in NotificationButton::ALL {
        if buttons.get(button) {
            out.push(button);
            if out.len() >= MAX_NOTIFICATION_ACTIONS {
                break;
            }
        }
    }
    out
}

/// 决定本条新邮件通知是否走 WinRT Toast 通道：单封且有有效邮件本地引用即可。
///
/// 与动作按钮解耦：即使没有开启任何动作按钮（或应用处于锁定态），单封通知
/// 仍走 Toast，点击通知主体可直达目标邮件 / 唤起锁屏密码框。
pub(crate) fn should_use_toast(delta: u32, reference: Option<&MailNotificationRef>) -> bool {
    delta == 1 && reference.is_some()
}

/// 决定本条新邮件通知是否渲染动作按钮：
///
/// - 仅单封邮件（`delta == 1`）渲染；多封合并通知只显示摘要、不带动作；
/// - 必须拿到有效的邮件本地引用（否则按钮无处落地）；
/// - 应用锁定时禁用动作（锁屏边界）；
/// - 至少有一个用户偏好开启的动作。
pub(crate) fn should_render_action_buttons(
    delta: u32,
    reference: Option<&MailNotificationRef>,
    locked: bool,
    actions: &[NotificationButton],
) -> bool {
    should_use_toast(delta, reference) && !locked && !actions.is_empty()
}

/// 过滤 XML 1.0 非法控制字符（保留 `\t`、`0x0A` `\n`、`0x0D` `\r` 与合法 Unicode 标量）。
fn is_valid_xml_char(ch: char) -> bool {
    let code = ch as u32;
    !matches!(code, 0x00..=0x08 | 0x0B | 0x0C | 0x0E..=0x1F | 0xFFFE | 0xFFFF)
}

/// 转义 toast XML 文本节点 / 属性中的五个 XML 特殊字符，并剔除 XML 1.0 非法控制字符。
pub(crate) fn escape_xml(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if !is_valid_xml_char(ch) {
            continue;
        }
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

/// 构造 toast 默认点击（打开邮件）的 `launch` 参数串。
pub(crate) fn encode_launch_arguments(reference: &MailNotificationRef) -> String {
    encode_arguments(OPEN_ACTION_KEY, reference)
}

/// 构造某个动作按钮的 `arguments` 参数串（只携带动作 ID 与邮件本地引用）。
pub(crate) fn encode_action_arguments(
    button: NotificationButton,
    reference: &MailNotificationRef,
) -> String {
    encode_arguments(button.key(), reference)
}

fn encode_arguments(action: &str, reference: &MailNotificationRef) -> String {
    format!(
        "act={}&acc={}&fld={}&msg={}&uid={}",
        action, reference.account_id, reference.folder_id, reference.message_id, reference.uid
    )
}

/// 解码 toast 激活事件携带的参数串；缺 key / 数值非法 / 未知动作一律拒绝
/// （返回 `None`，调用方按失效处理）。
pub(crate) fn decode_activation(arguments: &str) -> Option<ToastActivation> {
    let mut action = OPEN_ACTION_KEY;
    let mut account_id: Option<u32> = None;
    let mut folder_id: Option<u32> = None;
    let mut message_id: Option<u32> = None;
    let mut uid: Option<u32> = None;
    for pair in arguments.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        match key {
            "act" => action = value,
            "acc" => account_id = parse_u32(value),
            "fld" => folder_id = parse_u32(value),
            "msg" => message_id = parse_u32(value),
            "uid" => uid = parse_u32(value),
            _ => {}
        }
    }
    let reference = MailNotificationRef {
        account_id: account_id?,
        folder_id: folder_id?,
        message_id: message_id?,
        uid: uid?,
    };
    let button = if action == OPEN_ACTION_KEY {
        None
    } else {
        Some(NotificationButton::from_key(action)?)
    };
    Some(ToastActivation { button, reference })
}

fn parse_u32(value: &str) -> Option<u32> {
    value.parse::<u32>().ok()
}

/// 构造单封新邮件的 toast XML（ToastGeneric 模板 + 动作按钮 + 静音控制）。
pub(crate) fn build_toast_xml(
    title: &str,
    body: &str,
    actions: &[NotificationButton],
    reference: &MailNotificationRef,
    silent: bool,
) -> String {
    let launch = encode_launch_arguments(reference);
    let mut xml = format!(
        "<toast launch=\"{}\">\
<visual><binding template=\"ToastGeneric\">\
<text>{}</text><text>{}</text>\
</binding></visual>",
        escape_xml(&launch),
        escape_xml(title),
        escape_xml(body),
    );
    if !actions.is_empty() {
        xml.push_str("<actions>");
        for button in actions {
            let args = encode_action_arguments(*button, reference);
            xml.push_str(&format!(
                "<action content=\"{}\" arguments=\"{}\"/>",
                escape_xml(button.label()),
                escape_xml(&args),
            ));
        }
        xml.push_str("</actions>");
    }
    if silent {
        xml.push_str("<audio silent=\"true\"/>");
    }
    xml.push_str("</toast>");
    xml
}

/// 通知应用 ID（未打包 Win32 应用的 AUMID；打包安装后与开始菜单快捷方式对齐）。
#[cfg(target_os = "windows")]
pub(crate) const AUMID: &str = "KiteMail.KiteMail";

/// Toast 临时故障退避与自愈状态机（与 WinRT API 解耦，便于单测验证）。
#[derive(Debug, Default)]
pub(crate) struct ToastHealth {
    consecutive_failures: u32,
    retry_after: Option<std::time::Instant>,
}

impl ToastHealth {
    pub(crate) fn should_attempt(&self, now: std::time::Instant) -> bool {
        self.retry_after.is_none_or(|until| now >= until)
    }

    pub(crate) fn on_failure(&mut self, now: std::time::Instant) -> (u32, std::time::Duration) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let secs = match self.consecutive_failures {
            1 => 30,
            2 => 120,
            _ => 600,
        };
        let cooldown = std::time::Duration::from_secs(secs);
        self.retry_after = Some(now + cooldown);
        (self.consecutive_failures, cooldown)
    }

    pub(crate) fn on_success(&mut self) {
        self.consecutive_failures = 0;
        self.retry_after = None;
    }
}

/// 启动期向 HKCU 注册未打包 Win32 应用的 AUMID，并绑定当前进程显式 AUMID。
#[cfg(target_os = "windows")]
pub(crate) fn register_aumid() {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    let subkey = format!(r"Software\Classes\AppUserModelId\{AUMID}");
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    match hkcu.create_subkey(&subkey) {
        Ok((key, _)) => {
            if let Err(err) = key.set_value("DisplayName", &"KiteMail") {
                crate::app_log::log(
                    "WARN",
                    "sysnotify",
                    &format!("写入 AUMID DisplayName 失败: {err}"),
                );
            }
            if !crate::APP_ICON_PNG.is_empty() {
                let data_dir = kitemail_mail_core::config::data_dir();
                let icon_path = data_dir.join("toast-icon.png");
                let needs_write = std::fs::metadata(&icon_path)
                    .map(|m| m.len() != crate::APP_ICON_PNG.len() as u64)
                    .unwrap_or(true);
                if needs_write {
                    let _ = std::fs::create_dir_all(&data_dir);
                    let _ = std::fs::write(&icon_path, crate::APP_ICON_PNG);
                }
                if icon_path.is_file() {
                    let _ = key.set_value("IconUri", &icon_path.to_string_lossy().as_ref());
                }
            }
        }
        Err(err) => {
            crate::app_log::log(
                "WARN",
                "sysnotify",
                &format!("创建 HKCU AUMID 注册表键失败: {err}"),
            );
        }
    }

    if let Err(err) = unsafe {
        windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID(
            &windows::core::HSTRING::from(AUMID),
        )
    } {
        crate::app_log::log(
            "WARN",
            "sysnotify",
            &format!("SetCurrentProcessExplicitAppUserModelID 调用失败: {err}"),
        );
    }
}

#[cfg(not(target_os = "windows"))]
#[allow(dead_code)]
pub(crate) fn register_aumid() {}

#[cfg(target_os = "windows")]
mod win {
    use super::*;
    use std::sync::mpsc::Sender;
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    use windows::core::{IInspectable, Interface, Ref};
    use windows::Data::Xml::Dom::XmlDocument;
    use windows::Foundation::TypedEventHandler;
    use windows::UI::Notifications::{
        ToastActivatedEventArgs, ToastFailedEventArgs, ToastNotification, ToastNotificationManager,
        ToastNotifier,
    };

    use crate::tray::{BalloonFallback, Notice, TrayCommand};

    /// WinRT 系统通知管理器：持有 `ToastNotifier`，按单封邮件渲染动作按钮，
    /// 激活事件经 `TrayCommand::NotificationAction` 送回 GPUI 主循环。
    /// 任何一步失败都返回 `false`（或在异步 `Failed` 回调中回传托盘气泡补发）。
    #[derive(Clone)]
    pub(crate) struct ToastManager {
        notifier: ToastNotifier,
        tx: Sender<TrayCommand>,
        wakeup: crate::tray::TrayWakeupHub,
        fallback: BalloonFallback,
        /// 临时故障退避与降级状态：连续失败后短暂冷却，冷却期满可自动恢复重试。
        health: Arc<Mutex<ToastHealth>>,
    }

    impl ToastManager {
        /// 创建通知器（不注册系统级回调；`Activated` 逐条在 `show` 里先绑后发）。
        pub(crate) fn new(
            tx: Sender<TrayCommand>,
            wakeup: crate::tray::TrayWakeupHub,
            fallback: BalloonFallback,
        ) -> Option<Self> {
            let notifier = ToastNotificationManager::CreateToastNotifierWithId(
                &windows::core::HSTRING::from(AUMID),
            )
            .ok()?;
            Some(Self {
                notifier,
                tx,
                wakeup,
                fallback,
                health: Arc::new(Mutex::new(ToastHealth::default())),
            })
        }

        /// 尝试弹出带动作按钮的系统通知；返回是否走了 toast 路径。
        pub(crate) fn show(
            &self,
            title: &str,
            body: &str,
            actions: &[NotificationButton],
            reference: &MailNotificationRef,
            silent: bool,
        ) -> bool {
            let now = Instant::now();
            let should_try = self
                .health
                .lock()
                .map(|h| h.should_attempt(now))
                .unwrap_or(true);
            if !should_try {
                return false;
            }
            let xml = build_toast_xml(title, body, actions, reference, silent);
            let doc = match XmlDocument::new() {
                Ok(doc) => doc,
                Err(_) => return false,
            };
            if doc.LoadXml(&windows::core::HSTRING::from(xml)).is_err() {
                return false;
            }
            let toast = match ToastNotification::CreateToastNotification(&doc) {
                Ok(toast) => toast,
                Err(_) => return false,
            };
            let tx = self.tx.clone();
            let wakeup = self.wakeup.clone();
            let health_ok = Arc::clone(&self.health);
            // 语义要求：注册（Show）之前先绑定激活事件；事件回调把动作参数
            // 解码后经现有托盘命令通道送回 GPUI 主循环。
            let activated = TypedEventHandler::<ToastNotification, IInspectable>::new(
                move |_: Ref<'_, ToastNotification>, args: Ref<'_, IInspectable>| {
                    if let Ok(mut h) = health_ok.lock() {
                        h.on_success();
                    }
                    let button_args = args
                        .ok()
                        .ok()
                        .and_then(|insp| insp.cast::<ToastActivatedEventArgs>().ok())
                        .and_then(|event_args| event_args.Arguments().ok())
                        .map(|s| s.to_string())
                        .unwrap_or_default();
                    if let Some(activation) = decode_activation(&button_args) {
                        let _ = tx.send(TrayCommand::NotificationAction(activation));
                        wakeup.notify();
                    }
                    Ok(())
                },
            );
            if toast.Activated(&activated).is_err() {
                return false;
            }
            let health_fail = Arc::clone(&self.health);
            let fallback = self.fallback.clone();
            let fallback_notice = Notice::plain(title, body, silent);
            let failed = TypedEventHandler::<ToastNotification, ToastFailedEventArgs>::new(
                move |_: Ref<'_, ToastNotification>, args: Ref<'_, ToastFailedEventArgs>| {
                    let error_code = args
                        .ok()
                        .ok()
                        .and_then(|event_args| event_args.ErrorCode().ok());
                    let (failures, cooldown) = health_fail
                        .lock()
                        .map(|mut h| h.on_failure(Instant::now()))
                        .unwrap_or((1, std::time::Duration::from_secs(30)));
                    crate::app_log::log(
                        "WARN",
                        "sysnotify",
                        &format!(
                            "WinRT Toast 发送失败: error_code={error_code:?}, consecutive_failures={failures}, cooldown_secs={}，回退托盘气泡",
                            cooldown.as_secs()
                        ),
                    );
                    if failures >= 3 {
                        crate::app_log::log(
                            "WARN",
                            "sysnotify",
                            &format!(
                                "WinRT Toast 连续失败 {failures} 次，已临时降级为托盘气泡通知（{} 秒后恢复探测）",
                                cooldown.as_secs()
                            ),
                        );
                    }
                    fallback.send(fallback_notice.clone());
                    Ok(())
                },
            );
            if toast.Failed(&failed).is_err() {
                return false;
            }
            match self.notifier.Show(&toast) {
                Ok(()) => true,
                Err(err) => {
                    if let Ok(mut h) = self.health.lock() {
                        h.on_failure(Instant::now());
                    }
                    crate::app_log::log(
                        "WARN",
                        "sysnotify",
                        &format!("ToastNotifier::Show 调用失败: {err}，回退托盘气泡"),
                    );
                    false
                }
            }
        }
    }
}

#[cfg(target_os = "windows")]
pub(crate) use win::ToastManager;

#[cfg(test)]
mod tests {
    use super::*;
    use kitemail_mail_core::config::NotificationButtons;

    fn ref_sample() -> MailNotificationRef {
        MailNotificationRef::new(3, 7, 42, 512)
    }

    #[test]
    fn select_actions_keeps_preference_order_and_caps_at_three() {
        let mut prefs = NotificationButtons::NONE;
        prefs.set(NotificationButton::Spam, true);
        prefs.set(NotificationButton::Reply, true);
        let actions = select_notification_actions(&prefs);
        assert_eq!(
            actions,
            vec![NotificationButton::Reply, NotificationButton::Spam]
        );

        // 防御性裁剪：偏好存储损坏时超过 3 个也只取前 3 个（按 ALL 顺序）。
        let mut junk = NotificationButtons::default();
        for button in NotificationButton::ALL {
            junk.set(button, true);
        }
        let actions = select_notification_actions(&junk);
        assert_eq!(actions.len(), MAX_NOTIFICATION_ACTIONS);
        assert_eq!(actions[0], NotificationButton::MarkRead);
    }

    #[test]
    fn toast_channel_is_selected_for_single_mail_with_reference_even_without_actions() {
        let r = ref_sample();
        assert!(should_use_toast(1, Some(&r)));
        assert!(!should_use_toast(2, Some(&r)));
        assert!(!should_use_toast(1, None));
        // 无动作按钮且未锁定时仍走 Toast；按钮列表为空只是不渲染 <actions>。
        assert!(!should_render_action_buttons(1, Some(&r), false, &[]));
    }

    #[test]
    fn action_buttons_only_for_single_unlocked_mail_with_reference() {
        let actions = vec![NotificationButton::MarkRead];
        let r = ref_sample();
        assert!(should_render_action_buttons(1, Some(&r), false, &actions));
        // 多封合并通知：只显示摘要、不带动作。
        assert!(!should_render_action_buttons(3, Some(&r), false, &actions));
        // 无有效引用：无处落地，不渲染。
        assert!(!should_render_action_buttons(1, None, false, &actions));
        // 应用锁定：禁用动作。
        assert!(!should_render_action_buttons(1, Some(&r), true, &actions));
        // 用户没有开启任何动作：无需 toast 通道，走气泡即可。
        assert!(!should_render_action_buttons(1, Some(&r), false, &[]));
    }

    #[test]
    fn toast_arguments_roundtrip_and_rejects_malformed_input() {
        let r = ref_sample();
        let launch = encode_launch_arguments(&r);
        assert_eq!(
            decode_activation(&launch),
            Some(ToastActivation {
                button: None,
                reference: r.clone(),
            })
        );
        for button in NotificationButton::ALL {
            let args = encode_action_arguments(button, &r);
            assert_eq!(
                decode_activation(&args),
                Some(ToastActivation {
                    button: Some(button),
                    reference: r.clone(),
                })
            );
        }
        // 缺 key、数值非法、未知动作都拒绝。
        assert_eq!(decode_activation("act=mark_read&acc=1"), None);
        assert_eq!(decode_activation("act=open&acc=x&fld=1&msg=2&uid=3"), None);
        assert_eq!(decode_activation("act=nope&acc=1&fld=2&msg=3&uid=4"), None);
        // 未知 key 忽略，不影响已知字段。
        assert_eq!(
            decode_activation(&format!("{launch}&junk=abc")),
            Some(ToastActivation {
                button: None,
                reference: r,
            })
        );
    }

    #[test]
    fn toast_xml_escapes_content_and_carries_actions() {
        let r = ref_sample();
        let xml = build_toast_xml(
            "KiteMail 收到新邮件",
            "Alice & Bob\n<script>alert(1)</script>",
            &[NotificationButton::MarkRead, NotificationButton::Archive],
            &r,
            true,
        );
        assert!(xml
            .starts_with("<toast launch=\"act=open&amp;acc=3&amp;fld=7&amp;msg=42&amp;uid=512\">"));
        assert!(xml.contains("<text>KiteMail 收到新邮件</text>"));
        assert!(xml.contains("Alice &amp; Bob"));
        assert!(xml.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(xml.contains("content=\"标记为已读\" arguments=\"act=mark_read&amp;acc=3&amp;fld=7&amp;msg=42&amp;uid=512\""));
        assert!(xml.contains("content=\"归档\""));
        assert!(xml.ends_with("<audio silent=\"true\"/></toast>"));

        let xml = build_toast_xml("t", "b", &[], &r, false);
        assert!(!xml.contains("<actions>"));
        assert!(!xml.contains("<audio"));
    }

    #[test]
    fn escape_xml_strips_illegal_xml10_control_chars_and_preserves_whitespace() {
        let dirty = "Hello\x00\x08\x0B\x0C\x0E\x1F\u{FFFE}\u{FFFF}\t\n\rWorld & <tag>";
        let clean = escape_xml(dirty);
        assert_eq!(clean, "Hello\t\n\rWorld &amp; &lt;tag&gt;");
    }

    #[test]
    fn toast_health_backs_off_on_failures_and_heals_after_cooldown_or_success() {
        use std::time::{Duration, Instant};

        let mut health = ToastHealth::default();
        let t0 = Instant::now();
        assert!(health.should_attempt(t0));

        let (f1, d1) = health.on_failure(t0);
        assert_eq!(f1, 1);
        assert_eq!(d1, Duration::from_secs(30));
        assert!(!health.should_attempt(t0 + Duration::from_secs(10)));
        assert!(health.should_attempt(t0 + Duration::from_secs(30)));

        let t1 = t0 + Duration::from_secs(30);
        let (f2, d2) = health.on_failure(t1);
        assert_eq!(f2, 2);
        assert_eq!(d2, Duration::from_secs(120));

        let t2 = t1 + Duration::from_secs(120);
        let (f3, d3) = health.on_failure(t2);
        assert_eq!(f3, 3);
        assert_eq!(d3, Duration::from_secs(600));
        assert!(!health.should_attempt(t2 + Duration::from_secs(599)));
        assert!(health.should_attempt(t2 + Duration::from_secs(600)));

        health.on_success();
        assert!(health.should_attempt(t2));
    }
}
