//! 偏好设置 — 系统与存储目录页（含状态、后台统计、目录切换弹窗与诊断导出）。

use std::path::PathBuf;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{h_flex, v_flex, Disableable, Icon, Sizable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    black, div, px, AnyElement, AppContext, ClipboardItem, Context, Entity, FontWeight,
    InteractiveElement, IntoElement, MouseButton, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window,
};
use kitemail_mail_core::cache::{self, MailDirInspection, MailDirSwitchMode};
use kitemail_mail_core::config::{self, AccountConfig};

use crate::app::HylkiApp;
use crate::theme::HylkiPalette;
use crate::ui::preferences::widgets::{
    bool_switch, combo_button, feedback_banner_dismissible, info_row, inline_confirm_bar, is_hit,
    labeled_field, lookup_label, prefs_switch_row, segmented_control, setting_group, setting_row,
    status_badge, take_search_scroll_anchor, BadgeTone, CARD_MAX_WIDTH,
};
use crate::ui::preferences::SettingsWindow;

/// 已下载邮件保留时长（对齐 Linux `KEEP_DOWNLOADS_DAYS = [0, 365, 90, 30]`）。
const KEEP_DOWNLOADS_OPTIONS: &[(&str, u32)] =
    &[("永久保留", 0), ("1 年", 365), ("90 天", 90), ("30 天", 30)];

/// 邮件内链接打开方式。
const LINK_OPEN_OPTIONS: &[(&str, &str)] = &[
    ("系统默认浏览器", "system"),
    ("Microsoft Edge", "edge"),
    ("Google Chrome", "chrome"),
    ("Mozilla Firefox", "firefox"),
];

/// 网络代理模式分段选项。
const PROXY_MODE_OPTIONS: &[(&str, Option<IconName>, &str)] = &[
    ("跟随系统", None, "system"),
    ("手动配置", None, "manual"),
    ("直连", None, "direct"),
];

/// 手动代理协议分段选项。
const PROXY_SCHEME_OPTIONS: &[(&str, Option<IconName>, &str)] =
    &[("HTTP", None, "http"), ("SOCKS5", None, "socks5")];

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ProxyPasswordAction {
    KeepExisting,
    SaveNew(String),
    None,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ValidatedManualProxyForm {
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub bypass: String,
    pub password_action: ProxyPasswordAction,
}

pub(crate) fn validate_manual_proxy_form(
    scheme: &str,
    host: &str,
    port_text: &str,
    username: &str,
    password_input: &str,
    bypass: &str,
    has_saved_password: bool,
) -> Result<ValidatedManualProxyForm, String> {
    let scheme = match scheme.trim().to_ascii_lowercase().as_str() {
        "http" => "http".to_string(),
        "socks5" => "socks5".to_string(),
        _ => return Err("请选择代理协议（HTTP 或 SOCKS5）".to_string()),
    };

    if host.chars().any(char::is_control) {
        return Err("代理主机名不能包含控制字符".to_string());
    }
    let trimmed_host = host.trim();
    if trimmed_host.is_empty() {
        return Err("请填写代理服务器主机名或 IP 地址".to_string());
    }
    if trimmed_host.contains("://")
        || trimmed_host
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '/' | '@' | '?' | '#' | '\\' | ':'))
    {
        return Err(
            "代理主机名格式无效，请仅填写域名或 IP（不要包含协议前缀、端口、用户名或路径）"
                .to_string(),
        );
    }

    let trimmed_port = port_text.trim();
    if trimmed_port.is_empty() {
        return Err("请填写代理端口（1 ~ 65535）".to_string());
    }
    let port = trimmed_port
        .parse::<u16>()
        .map_err(|_| "代理端口必须为 1 ~ 65535 的整数".to_string())?;
    if port == 0 {
        return Err("代理端口不能为 0，请填写 1 ~ 65535 的整数".to_string());
    }

    let password_action = if !password_input.is_empty() {
        ProxyPasswordAction::SaveNew(password_input.to_string())
    } else if has_saved_password {
        ProxyPasswordAction::KeepExisting
    } else {
        ProxyPasswordAction::None
    };

    Ok(ValidatedManualProxyForm {
        scheme,
        host: trimmed_host.to_string(),
        port,
        username: username.trim().to_string(),
        bypass: bypass.trim().to_string(),
        password_action,
    })
}

fn proxy_password_placeholder(has_saved_password: Option<bool>) -> &'static str {
    if has_saved_password == Some(true) {
        "已保存密码，留空保持不变"
    } else {
        "无密码可留空"
    }
}

pub(crate) struct ManualProxyFormState {
    pub(crate) scheme: String,
    pub(crate) host_input: Entity<InputState>,
    pub(crate) port_input: Entity<InputState>,
    pub(crate) username_input: Entity<InputState>,
    pub(crate) password_input: Entity<InputState>,
    pub(crate) bypass_input: Entity<InputState>,
    pub(crate) has_saved_password: Option<bool>,
    pub(crate) password_status_loading: bool,
    pub(crate) saving: bool,
    pub(crate) feedback: Option<(bool, SharedString)>,
}

/// 系统页按需初始化状态（切至系统页或目录切换事件到达时才分配）。
#[derive(Default)]
pub(crate) struct SystemTabState {
    pub(crate) confirm_clear_cache: bool,
    pub(crate) clearing_body_cache: bool,
    pub(crate) storage_summary: Option<config::AppStorageSummary>,
    pub(crate) storage_summary_loading: bool,
    pub(crate) storage_summary_gen: u64,
    pub(crate) autostart_enabled: Option<bool>,
    pub(crate) autostart_loading: bool,
    pub(crate) autostart_saving: bool,
    pub(crate) pending_mail_dir_switch: Option<(Option<PathBuf>, MailDirInspection)>,
    pub(crate) mail_dir_switching: bool,
    pub(crate) mail_dir_checking: bool,
    pub(crate) mail_dir_switch_active: Option<(MailDirSwitchMode, PathBuf)>,
    pub(crate) mail_dir_feedback: Option<(bool, SharedString)>,
    pub(crate) current_mail_dir_importable: Vec<AccountConfig>,
    pub(crate) importing_mail_dir_accounts: bool,
    pub(crate) system_feedback: Option<(bool, SharedString)>,
    pub(crate) proxy_form: Option<ManualProxyFormState>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DiagnosticsSnapshot {
    pub(crate) app_version: &'static str,
    pub(crate) demo_mode: bool,
    pub(crate) account_count: usize,
    pub(crate) domain_count: usize,
    pub(crate) theme_id: String,
    pub(crate) dark_mode: Option<bool>,
    pub(crate) list_layout: String,
    pub(crate) ui_text_scale_percent: u32,
    pub(crate) auto_sync_minutes: u32,
    pub(crate) push_enabled: bool,
    pub(crate) metered_save_data: bool,
    pub(crate) blocked_senders_count: usize,
}

impl DiagnosticsSnapshot {
    fn from_app(app: &HylkiApp) -> Self {
        let mut domain_count = 0usize;
        for acc in &app.accounts {
            if let Some((_, domain)) = acc.email.rsplit_once('@') {
                if !domain.is_empty() {
                    domain_count += 1;
                }
            }
        }
        Self {
            app_version: crate::app::app_version(),
            demo_mode: app.demo_mode,
            account_count: app.accounts.len(),
            domain_count,
            theme_id: app.prefs.theme_id.clone(),
            dark_mode: app.prefs.dark_mode,
            list_layout: app.prefs.list_layout.clone(),
            ui_text_scale_percent: app.prefs.ui_text_scale_percent,
            auto_sync_minutes: app.prefs.auto_sync_minutes,
            push_enabled: app.prefs.push_enabled,
            metered_save_data: app.prefs.metered_save_data,
            blocked_senders_count: app.prefs.blocked_senders.len(),
        }
    }
}

const DIAGNOSTICS_LOG_TAIL_BYTES: usize = 64 * 1024;

/// 读取 `<data_dir>/logs/kitemail.log` 末尾若干 KB，脱敏失败或不存在时返回友好提示。
fn read_diagnostics_log_tail(app_dir: &std::path::Path) -> String {
    use std::io::{Read, Seek, SeekFrom};

    let log_path = app_dir.join("logs").join("kitemail.log");
    let Ok(mut file) = std::fs::File::open(&log_path) else {
        return "（暂无本地运行日志）".to_string();
    };
    let Ok(meta) = file.metadata() else {
        return "（无法读取运行日志元数据）".to_string();
    };
    let len = meta.len();
    if len == 0 {
        return "（本地运行日志为空）".to_string();
    }
    let truncated = len > DIAGNOSTICS_LOG_TAIL_BYTES as u64;
    if truncated {
        let _ = file.seek(SeekFrom::End(-(DIAGNOSTICS_LOG_TAIL_BYTES as i64)));
    }
    let mut buf = Vec::new();
    if file.read_to_end(&mut buf).is_err() {
        return "（读取运行日志失败）".to_string();
    }
    let text = String::from_utf8_lossy(&buf);
    // 若从文件中间截断，跳过可能残缺的首行以保持日志行完整。
    let body = if truncated {
        text.find('\n')
            .map(|idx| text[idx + 1..].trim_start_matches('\r'))
            .unwrap_or(text.as_ref())
    } else {
        text.as_ref()
    };
    if body.trim().is_empty() {
        "（本地运行日志为空）".to_string()
    } else {
        body.to_string()
    }
}

pub(crate) fn build_diagnostics_report(
    snapshot: &DiagnosticsSnapshot,
    summary: &config::AppStorageSummary,
    exported_at: &str,
) -> String {
    let run_mode = if snapshot.demo_mode {
        "演示模式（内存模拟）"
    } else if summary.is_portable {
        "便携版（EXE 同级 data 配置 + 分库存储）"
    } else {
        "安装版（LocalAppData 配置 + 分库存储）"
    };
    let mail_dir_kind = if summary.is_custom_mail_dir {
        "自定义"
    } else {
        "默认"
    };
    let log_tail = read_diagnostics_log_tail(&summary.app_data_dir);
    format!(
        "KiteMail Windows 诊断信息\n=======================\n\
         版本: v{}\n\
         运行模式: {}\n\
         操作系统: {} {}\n\
         程序配置目录: {}\n\
         邮件存储目录 ({}): {}\n\
         配置与全局索引占用: {}（{} 个文件）\n\
         邮件与附件占用: {}（{} 个文件）\n\
         已配置账号: {} 个（{} 个含邮箱域名）\n\
         偏好设置: 主题={} 明暗={:?} 列表布局={} 字号缩放={}%\n\
         自动同步: {} 分钟 推送={} 计费省流={}\n\
         黑名单发件人: {} 条\n\
         导出时间: {}\n\n\
         最近运行日志（kitemail.log 末尾）\n-------------------------------\n{}\n",
        snapshot.app_version,
        run_mode,
        std::env::consts::OS,
        std::env::consts::ARCH,
        summary.app_data_dir.display(),
        mail_dir_kind,
        summary.mail_data_dir.display(),
        config::format_bytes(summary.config_stats.total_bytes),
        summary.config_stats.file_count,
        config::format_bytes(summary.mail_stats.total_bytes),
        summary.mail_stats.file_count,
        snapshot.account_count,
        snapshot.domain_count,
        snapshot.theme_id,
        snapshot.dark_mode,
        snapshot.list_layout,
        snapshot.ui_text_scale_percent,
        snapshot.auto_sync_minutes,
        snapshot.push_enabled,
        snapshot.metered_save_data,
        snapshot.blocked_senders_count,
        exported_at,
        log_tail,
    )
}

#[cfg(windows)]
pub(crate) fn explorer_exe_path() -> PathBuf {
    for var in ["SystemRoot", "WINDIR"] {
        if let Some(root) = std::env::var_os(var).filter(|v| !v.is_empty()) {
            let candidate = PathBuf::from(root).join("explorer.exe");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    PathBuf::from(r"C:\Windows\explorer.exe")
}

impl SettingsWindow {
    pub(crate) fn ensure_system_data_loaded(&mut self, cx: &mut Context<Self>) {
        // 异步清理正文缓存完成后再失效并重新统计磁盘占用，避免先刷统计后异步清库导致数字不刷新。
        if self
            .tabs
            .system_ref()
            .is_some_and(|s| s.clearing_body_cache)
        {
            let finished = self
                .app
                .read(cx)
                .toast_hub
                .settings_toasts
                .visible()
                .iter()
                .any(|t| t.message.as_ref() == "正文缓存已清理");
            if finished {
                self.tabs.system_mut().clearing_body_cache = false;
                self.invalidate_storage_summary();
            }
        }
        let sys = self.tabs.system_mut();
        if sys.autostart_enabled.is_none() && !sys.autostart_loading {
            sys.autostart_loading = true;
            cx.spawn(async move |this, cx| {
                let enabled = cx
                    .background_executor()
                    .spawn(async move { crate::autostart::is_autostart_enabled() })
                    .await;
                let _ = this.update(cx, |win, cx| {
                    let sys = win.tabs.system_mut();
                    sys.autostart_loading = false;
                    if sys.autostart_enabled.is_none() {
                        sys.autostart_enabled = Some(enabled);
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        let sys = self.tabs.system_mut();
        if sys.storage_summary.is_none() && !sys.storage_summary_loading {
            sys.storage_summary_loading = true;
            let gen = sys.storage_summary_gen;
            let app_dir = config::data_dir();
            let accounts = self.app.read(cx).accounts.clone();
            cx.spawn(async move |this, cx| {
                let (summary, inspection) = cx
                    .background_executor()
                    .spawn(async move {
                        let summary = config::app_storage_summary_in(&app_dir);
                        let inspection = cache::inspect_mail_data_dir_with_app_dir(
                            &app_dir,
                            &summary.mail_data_dir,
                            &accounts,
                        );
                        (summary, inspection)
                    })
                    .await;
                let _ = this.update(cx, |win, cx| {
                    let sys = win.tabs.system_mut();
                    if sys.storage_summary_gen == gen {
                        sys.storage_summary_loading = false;
                        sys.current_mail_dir_importable = inspection.importable_accounts;
                        sys.storage_summary = Some(summary);
                        cx.notify();
                    }
                });
            })
            .detach();
        }
    }

    pub(crate) fn export_diagnostics_log(&mut self, cx: &mut Context<Self>) {
        if self.file_dialog_open {
            return;
        }
        self.file_dialog_open = true;
        let snapshot = DiagnosticsSnapshot::from_app(self.app.read(cx));
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    let dest = rfd::FileDialog::new()
                        .set_file_name("kitemail-diagnostics.txt")
                        .add_filter("诊断信息文本 (*.txt)", &["txt"])
                        .save_file()?;
                    let app_dir = config::data_dir();
                    let summary = config::app_storage_summary_in(&app_dir);
                    let exported_at = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
                    let report = build_diagnostics_report(&snapshot, &summary, &exported_at);
                    let res = std::fs::write(&dest, report);
                    Some((dest, res))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.file_dialog_open = false;
                if let Some((dest, res)) = outcome {
                    match res {
                        Ok(()) => {
                            this.tabs.system_mut().system_feedback = Some((
                                true,
                                SharedString::from(format!("诊断信息已导出至：{}", dest.display())),
                            ));
                        }
                        Err(e) => {
                            this.tabs.system_mut().system_feedback =
                                Some((false, SharedString::from(format!("写出诊断信息失败: {e}"))));
                        }
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn open_dir_in_explorer(&mut self, path: &std::path::Path, cx: &mut Context<Self>) {
        let path = path.to_path_buf();
        cx.spawn(async move |this, cx| {
            let err = cx
                .background_executor()
                .spawn(async move {
                    if let Err(e) = std::fs::create_dir_all(&path) {
                        return Some(format!("无法访问或创建目录 ({}): {e}", path.display()));
                    }
                    #[cfg(windows)]
                    let res = std::process::Command::new(explorer_exe_path())
                        .arg(&path)
                        .spawn();
                    #[cfg(not(windows))]
                    let res = std::process::Command::new("xdg-open").arg(&path).spawn();
                    res.err()
                        .map(|e| format!("打开文件管理器失败 ({}): {e}", path.display()))
                })
                .await;
            if let Some(message) = err {
                let _ = this.update(cx, |win, cx| {
                    win.tabs.system_mut().system_feedback =
                        Some((false, SharedString::from(message)));
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(crate) fn pick_mail_data_dir(&mut self, cx: &mut Context<Self>) {
        if self.file_dialog_open
            || self.tabs.system_mut().mail_dir_switching
            || self.tabs.system_mut().mail_dir_checking
        {
            return;
        }
        self.file_dialog_open = true;
        let accounts = self.app.read(cx).accounts.clone();
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    let picked = rfd::FileDialog::new()
                        .set_title("选择邮件存储目录")
                        .pick_folder()?;
                    let app_dir = config::data_dir();
                    let current_dir = config::resolve_mail_data_dir_in(&app_dir);
                    if let Err(err) = cache::validate_target_mail_dir(&current_dir, &picked) {
                        return Some(Err(err));
                    }
                    let inspection =
                        cache::inspect_mail_data_dir_with_app_dir(&app_dir, &picked, &accounts);
                    Some(Ok((picked, inspection)))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.file_dialog_open = false;
                match outcome {
                    None => {}
                    Some(Err(err)) => {
                        this.tabs.system_mut().pending_mail_dir_switch = None;
                        this.tabs.system_mut().mail_dir_feedback =
                            Some((false, SharedString::from(err)));
                    }
                    Some(Ok((picked, inspection))) => {
                        this.tabs.system_mut().mail_dir_feedback = None;
                        this.tabs.system_mut().pending_mail_dir_switch =
                            Some((Some(picked), inspection));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn request_reset_mail_data_dir(&mut self, cx: &mut Context<Self>) {
        if self.tabs.system_mut().mail_dir_switching || self.tabs.system_mut().mail_dir_checking {
            return;
        }
        self.tabs.system_mut().mail_dir_checking = true;
        let accounts = self.app.read(cx).accounts.clone();
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    let app_dir = config::data_dir();
                    let current_dir = config::resolve_mail_data_dir_in(&app_dir);
                    let default_dir = config::default_mail_data_dir_in(&app_dir);
                    cache::validate_target_mail_dir(&current_dir, &default_dir)?;
                    Ok::<_, String>(cache::inspect_mail_data_dir_with_app_dir(
                        &app_dir,
                        &default_dir,
                        &accounts,
                    ))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.tabs.system_mut().mail_dir_checking = false;
                match outcome {
                    Ok(inspection) => {
                        this.tabs.system_mut().mail_dir_feedback = None;
                        this.tabs.system_mut().pending_mail_dir_switch = Some((None, inspection));
                    }
                    Err(err) => {
                        this.tabs.system_mut().pending_mail_dir_switch = None;
                        this.tabs.system_mut().mail_dir_feedback =
                            Some((false, SharedString::from(err)));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn confirm_mail_dir_switch(
        &mut self,
        mode: MailDirSwitchMode,
        import_discovered: bool,
        cx: &mut Context<Self>,
    ) {
        if self.tabs.system_mut().mail_dir_switching {
            return;
        }
        let Some((target_opt, inspection)) = self.tabs.system_mut().pending_mail_dir_switch.take()
        else {
            return;
        };
        let import_accounts = if import_discovered {
            inspection.importable_accounts
        } else {
            Vec::new()
        };
        self.tabs.system_mut().mail_dir_switch_active = Some((mode, inspection.target_dir));
        self.tabs.system_mut().mail_dir_switching = true;
        self.tabs.system_mut().mail_dir_feedback = None;
        self.app.update(cx, |app, cx| {
            app.change_mail_data_dir(target_opt, mode, import_accounts, cx);
        });
        cx.notify();
    }

    pub(crate) fn set_autostart_enabled_async(
        &mut self,
        val: bool,
        app_entity: &Entity<HylkiApp>,
        cx: &mut Context<Self>,
    ) {
        if self.tabs.system_mut().autostart_saving {
            return;
        }
        self.tabs.system_mut().autostart_saving = true;
        self.tabs.system_mut().system_feedback = None;
        cx.notify();

        let app_weak = app_entity.downgrade();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { crate::autostart::set_autostart_enabled(val) })
                .await;
            let _ = this.update(cx, |win, cx| {
                let sys = win.tabs.system_mut();
                sys.autostart_saving = false;
                match res {
                    Ok(()) => {
                        sys.autostart_enabled = Some(val);
                    }
                    Err(ref err) => {
                        sys.system_feedback = Some((false, SharedString::from(err.clone())));
                    }
                }
                cx.notify();
            });
            if res.is_ok() {
                let _ = app_weak.update(cx, |app, cx| {
                    app.mutate_preferences(cx, |p| p.start_at_login = val);
                });
            }
        })
        .detach();
    }

    pub(crate) fn import_current_mail_dir_accounts(&mut self, cx: &mut Context<Self>) {
        if self.tabs.system_mut().mail_dir_switching
            || self.tabs.system_mut().importing_mail_dir_accounts
            || self
                .tabs
                .system_mut()
                .current_mail_dir_importable
                .is_empty()
        {
            return;
        }
        let to_import = self.tabs.system_mut().current_mail_dir_importable.clone();
        self.tabs.system_mut().importing_mail_dir_accounts = true;
        self.tabs.system_mut().mail_dir_feedback = None;
        cx.notify();

        let win_weak = cx.entity().downgrade();
        let app_entity = self.app.clone();
        app_entity.update(cx, |app, cx| {
            app.import_discovered_accounts(to_import, cx, move |res, cx| {
                let _ = win_weak.update(cx, |win, cx| {
                    win.tabs.system_mut().importing_mail_dir_accounts = false;
                    match res {
                        Ok(added) if added > 0 => {
                            win.invalidate_storage_summary();
                            win.tabs.system_mut().current_mail_dir_importable.clear();
                            win.tabs.system_mut().mail_dir_feedback = Some((
                                true,
                                SharedString::from(format!(
                                    "已导入 {added} 个关联账号配置，并自动复用本机已保存的邮箱凭据与本地邮件"
                                )),
                            ));
                        }
                        Ok(_) => {
                            win.invalidate_storage_summary();
                            win.tabs.system_mut().current_mail_dir_importable.clear();
                            win.tabs.system_mut().mail_dir_feedback =
                                Some((true, SharedString::from("关联账号已存在于当前配置中")));
                        }
                        Err(err) => {
                            win.tabs.system_mut().mail_dir_feedback =
                                Some((false, SharedString::from(err)));
                        }
                    }
                    cx.notify();
                });
            });
        });
    }

    pub(crate) fn cancel_mail_dir_switch(&mut self, cx: &mut Context<Self>) {
        if self.tabs.system_mut().mail_dir_switching {
            return;
        }
        self.tabs.system_mut().pending_mail_dir_switch = None;
        cx.notify();
    }

    pub(crate) fn invalidate_storage_summary(&mut self) {
        self.tabs.system_mut().storage_summary = None;
        self.tabs.system_mut().storage_summary_loading = false;
        self.tabs.system_mut().storage_summary_gen =
            self.tabs.system_mut().storage_summary_gen.wrapping_add(1);
        self.tabs.system_mut().autostart_enabled = None;
        self.tabs.system_mut().autostart_loading = false;
    }

    pub(crate) fn on_mail_data_dir_changed(
        &mut self,
        ok: bool,
        _dir: &std::path::Path,
        message: &str,
        cx: &mut Context<Self>,
    ) {
        self.tabs.system_mut().mail_dir_switching = false;
        self.tabs.system_mut().pending_mail_dir_switch = None;
        self.tabs.system_mut().mail_dir_switch_active = None;
        self.invalidate_storage_summary();
        self.tabs.system_mut().current_mail_dir_importable.clear();
        self.tabs.system_mut().mail_dir_feedback =
            Some((ok, SharedString::from(message.to_string())));
        cx.notify();
    }

    pub(crate) fn render_mail_dir_modal(
        &self,
        p: &HylkiPalette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let sys = self.tabs.system.as_ref()?;
        if sys.mail_dir_switching {
            let (mode, target_dir) = sys.mail_dir_switch_active.clone().unwrap_or_else(|| {
                (
                    MailDirSwitchMode::ReuseExisting,
                    config::resolve_mail_data_dir_in(&config::data_dir()),
                )
            });
            let title = match mode {
                MailDirSwitchMode::MigrateCurrent => "正在迁移邮件存储目录...",
                MailDirSwitchMode::ReuseExisting => "正在切换邮件存储目录...",
            };
            return Some(
                div()
                    .id("mail-dir-switch-modal")
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .bg(black().opacity(0.45))
                    .occlude()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        h_flex()
                            .size_full()
                            .items_center()
                            .justify_center()
                            .p_6()
                            .child(
                                v_flex()
                                    .w_full()
                                    .max_w(px(520.0))
                                    .bg(p.surface)
                                    .rounded(px(12.0))
                                    .border_1()
                                    .border_color(p.border)
                                    .shadow_xl()
                                    .p_5()
                                    .gap_4()
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .gap_2p5()
                                            .child(
                                                Icon::new(IconName::RefreshCw)
                                                    .with_size(px(18.0))
                                                    .text_color(p.accent),
                                            )
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(p.text)
                                                    .child(title),
                                            ),
                                    )
                                    .child(
                                        v_flex()
                                            .w_full()
                                            .min_w_0()
                                            .rounded(px(8.0))
                                            .bg(p.canvas)
                                            .border_1()
                                            .border_color(p.border)
                                            .px_3()
                                            .py_2p5()
                                            .gap_1()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(p.text_muted)
                                                    .child("目标存储目录"),
                                            )
                                            .child(
                                                div()
                                                    .w_full()
                                                    .min_w_0()
                                                    .truncate()
                                                    .text_xs()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(p.text)
                                                    .child(target_dir.display().to_string()),
                                            ),
                                    )
                                    .child(div().text_xs().text_color(p.text_muted).child(
                                        "正在关闭旧连接、处理本地邮件库并重载主窗口，请勿关闭窗口…",
                                    )),
                            ),
                    )
                    .into_any_element(),
            );
        }

        let (ref target_opt, ref inspection) = sys.pending_mail_dir_switch.as_ref()?;
        let current_dir = config::resolve_mail_data_dir_in(&config::data_dir());
        let has_existing = !inspection.existing_accounts.is_empty();
        let has_importable = !inspection.importable_accounts.is_empty();
        let importable_count = inspection.importable_accounts.len();
        let find_importable_email = |dir_name: &str| -> Option<String> {
            inspection
                .importable_accounts
                .iter()
                .find(|acc| {
                    config::resolve_account_storage_dir(acc, &inspection.importable_accounts)
                        .eq_ignore_ascii_case(dir_name)
                        || format!("account_{}", acc.id).eq_ignore_ascii_case(dir_name)
                })
                .map(|acc| acc.email.clone())
        };
        let has_unmatched_existing = inspection.existing_accounts.iter().any(|item| {
            item.matched_email.is_none() && find_importable_email(&item.dir_name).is_none()
        });
        let title = if target_opt.is_some() {
            "确认切换邮件存储目录"
        } else {
            "确认恢复默认邮件存储目录"
        };
        let desc = if has_existing && has_importable {
            format!(
                "目标目录中已检测到 {} 个账号的邮件库（共 {}），并在关联配置目录发现 {} 个当前尚未导入的账号配置。导入后将自动复用本机已保存的邮箱凭据并立即加载邮件：",
                inspection.existing_accounts.len(),
                config::format_bytes(inspection.total_bytes),
                importable_count
            )
        } else if has_importable {
            format!(
                "在目标目录关联配置中发现 {} 个当前尚未导入的账号配置。选择「切换并导入」可在切换目录的同时恢复账号配置：",
                importable_count
            )
        } else if has_existing {
            if has_unmatched_existing {
                format!(
                    "目标目录中已检测到 {} 个账号的邮件库（共 {}），但当前客户端未配置对应邮箱账号。需先在「邮箱账号」添加或通过「备份与恢复」导入同邮箱账号后，邮件才会在主窗体显示：",
                    inspection.existing_accounts.len(),
                    config::format_bytes(inspection.total_bytes)
                )
            } else {
                format!(
                    "目标目录中已检测到 {} 个账号的邮件库（共 {}）。请选择复用已有邮件数据，或将当前邮件迁移到此目录：",
                    inspection.existing_accounts.len(),
                    config::format_bytes(inspection.total_bytes)
                )
            }
        } else if inspection.current_has_mail_data {
            if inspection.has_any_entries {
                "目标目录非空，未检测到现成 KiteMail 账号邮件库。可选择迁移当前全部邮件，或直接启用该目录并从服务器重新同步：".to_string()
            } else {
                "目标目录为空（就绪）。可选择迁移当前全部邮件，或直接启用该目录并从服务器重新同步："
                    .to_string()
            }
        } else if inspection.has_any_entries {
            "目标目录非空且无现成 KiteMail 账号邮件库，当前邮件目录也暂无本地缓存邮件。切换后后续新邮件与缓存将保存到目标目录：".to_string()
        } else {
            "目标目录为空（就绪），当前邮件目录也暂无本地缓存邮件。切换后后续新邮件与缓存将保存到目标目录：".to_string()
        };

        let mut card = v_flex()
            .w_full()
            .max_w(px(560.0))
            .bg(p.surface)
            .rounded(px(12.0))
            .border_1()
            .border_color(p.border)
            .shadow_xl()
            .p_5()
            .gap_4()
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .text_base()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text)
                            .child(title),
                    )
                    .child(
                        Button::new("mail-dir-modal-close")
                            .ghost()
                            .compact()
                            .icon(IconName::Close)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.cancel_mail_dir_switch(cx);
                            })),
                    ),
            )
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .rounded(px(8.0))
                    .bg(p.canvas)
                    .border_1()
                    .border_color(p.border)
                    .p_3()
                    .gap_2()
                    .child(
                        v_flex()
                            .w_full()
                            .min_w_0()
                            .gap_0p5()
                            .child(div().text_xs().text_color(p.text_muted).child("当前目录"))
                            .child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .text_color(p.text)
                                    .child(current_dir.display().to_string()),
                            ),
                    )
                    .child(div().w_full().h(px(1.0)).bg(p.border))
                    .child(
                        v_flex()
                            .w_full()
                            .min_w_0()
                            .gap_0p5()
                            .child(div().text_xs().text_color(p.text_muted).child("目标目录"))
                            .child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text)
                                    .child(inspection.target_dir.display().to_string()),
                            ),
                    ),
            )
            .child(div().text_xs().text_color(p.text_muted).child(desc));

        if has_existing {
            let mut acc_list = v_flex()
                .id("mail-dir-modal-accounts")
                .rounded(px(8.0))
                .bg(p.surface_raised)
                .border_1()
                .border_color(p.border)
                .px_3()
                .py_2()
                .gap_1p5()
                .max_h(px(180.0))
                .overflow_y_scrollbar();
            for item in &inspection.existing_accounts {
                let right_text = if let Some(ref email) = item.matched_email {
                    format!(
                        "匹配当前账号 {} · {}",
                        email,
                        config::format_bytes(item.total_bytes)
                    )
                } else if let Some(email) = find_importable_email(&item.dir_name) {
                    format!(
                        "可导入关联账号 {} · {}",
                        email,
                        config::format_bytes(item.total_bytes)
                    )
                } else {
                    format!(
                        "未关联本地账号 · {}",
                        config::format_bytes(item.total_bytes)
                    )
                };
                acc_list = acc_list.child(
                    h_flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text)
                                .child(format!("文件夹 {}", item.dir_name)),
                        )
                        .child(div().text_xs().text_color(p.text_muted).child(right_text)),
                );
            }
            card = card.child(acc_list);
        } else if has_importable {
            let mut acc_list = v_flex()
                .id("mail-dir-modal-importable")
                .rounded(px(8.0))
                .bg(p.surface_raised)
                .border_1()
                .border_color(p.border)
                .px_3()
                .py_2()
                .gap_1p5()
                .max_h(px(160.0))
                .overflow_y_scrollbar();
            for acc in &inspection.importable_accounts {
                acc_list = acc_list.child(
                    h_flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text)
                                .child(acc.email.clone()),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.text_muted)
                                .child("关联配置目录中待导入"),
                        ),
                );
            }
            card = card.child(acc_list);
        }

        let mut right_actions = h_flex().flex_wrap().items_center().justify_end().gap_2();
        if has_importable {
            if inspection.current_has_mail_data {
                right_actions = right_actions.child(
                    Button::new("mail-switch-migrate")
                        .outline()
                        .compact()
                        .flex_shrink_0()
                        .disabled(sys.mail_dir_switching)
                        .label("迁移当前邮件")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.confirm_mail_dir_switch(
                                MailDirSwitchMode::MigrateCurrent,
                                false,
                                cx,
                            );
                        })),
                );
            }
            right_actions = right_actions
                .child(
                    Button::new("mail-switch-reuse-only")
                        .outline()
                        .compact()
                        .flex_shrink_0()
                        .disabled(sys.mail_dir_switching)
                        .label("仅切换目录")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.confirm_mail_dir_switch(
                                MailDirSwitchMode::ReuseExisting,
                                false,
                                cx,
                            );
                        })),
                )
                .child(
                    Button::new("mail-switch-reuse-import")
                        .primary()
                        .compact()
                        .flex_shrink_0()
                        .disabled(sys.mail_dir_switching)
                        .label(format!("切换并导入 {importable_count} 个账号"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.confirm_mail_dir_switch(
                                MailDirSwitchMode::ReuseExisting,
                                true,
                                cx,
                            );
                        })),
                );
        } else if has_existing {
            if inspection.current_has_mail_data {
                right_actions = right_actions.child(
                    Button::new("mail-switch-migrate")
                        .outline()
                        .compact()
                        .flex_shrink_0()
                        .disabled(sys.mail_dir_switching)
                        .label("迁移当前邮件")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.confirm_mail_dir_switch(
                                MailDirSwitchMode::MigrateCurrent,
                                false,
                                cx,
                            );
                        })),
                );
            }
            right_actions = right_actions.child(
                Button::new("mail-switch-reuse")
                    .primary()
                    .compact()
                    .flex_shrink_0()
                    .disabled(sys.mail_dir_switching)
                    .label("复用已有邮件数据")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.confirm_mail_dir_switch(MailDirSwitchMode::ReuseExisting, false, cx);
                    })),
            );
        } else if inspection.current_has_mail_data {
            right_actions = right_actions
                .child(
                    Button::new("mail-switch-reuse")
                        .outline()
                        .compact()
                        .flex_shrink_0()
                        .disabled(sys.mail_dir_switching)
                        .label("仅切换（不迁移）")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.confirm_mail_dir_switch(
                                MailDirSwitchMode::ReuseExisting,
                                false,
                                cx,
                            );
                        })),
                )
                .child(
                    Button::new("mail-switch-migrate")
                        .primary()
                        .compact()
                        .flex_shrink_0()
                        .disabled(sys.mail_dir_switching)
                        .label("迁移邮件到此目录")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.confirm_mail_dir_switch(
                                MailDirSwitchMode::MigrateCurrent,
                                false,
                                cx,
                            );
                        })),
                );
        } else {
            right_actions = right_actions.child(
                Button::new("mail-switch-reuse")
                    .primary()
                    .compact()
                    .flex_shrink_0()
                    .disabled(sys.mail_dir_switching)
                    .label("确认切换到该目录")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.confirm_mail_dir_switch(MailDirSwitchMode::ReuseExisting, false, cx);
                    })),
            );
        }

        let actions = h_flex()
            .w_full()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                Button::new("mail-switch-cancel")
                    .outline()
                    .compact()
                    .flex_shrink_0()
                    .label("取消")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.cancel_mail_dir_switch(cx);
                    })),
            )
            .child(right_actions);
        card = card.child(actions);

        Some(
            div()
                .id("mail-dir-switch-modal")
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .bg(black().opacity(0.45))
                .occlude()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.cancel_mail_dir_switch(cx);
                    }),
                )
                .child(
                    h_flex()
                        .size_full()
                        .items_center()
                        .justify_center()
                        .p_6()
                        .child(card),
                )
                .into_any_element(),
        )
    }

    pub(crate) fn ensure_proxy_form_initialized(
        &mut self,
        prefs: &config::AppPreferences,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let demo_mode = self.app.read(cx).demo_mode;
        let sys = self.tabs.system_mut();
        if sys.proxy_form.is_none() {
            let scheme = if prefs
                .manual_proxy_scheme
                .trim()
                .eq_ignore_ascii_case("socks5")
            {
                "socks5".to_string()
            } else {
                "http".to_string()
            };
            let host_val = prefs.manual_proxy_host.clone();
            let port_val = if prefs.manual_proxy_port > 0 {
                prefs.manual_proxy_port.to_string()
            } else {
                String::new()
            };
            let user_val = prefs.manual_proxy_username.clone();
            let bypass_val = prefs.manual_proxy_bypass.clone();
            let initial_has_saved = if demo_mode { Some(false) } else { None };
            sys.proxy_form = Some(ManualProxyFormState {
                scheme,
                host_input: cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder("例如：127.0.0.1 或 proxy.corp.local")
                        .default_value(host_val)
                }),
                port_input: cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder("1 ~ 65535，例如 7890")
                        .default_value(port_val)
                }),
                username_input: cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder("可选，无认证可留空")
                        .default_value(user_val)
                }),
                password_input: cx.new(|cx| {
                    InputState::new(window, cx)
                        .masked(true)
                        .placeholder(proxy_password_placeholder(initial_has_saved))
                }),
                bypass_input: cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder("localhost, 127.0.0.1, *.internal, <local>")
                        .default_value(bypass_val)
                }),
                has_saved_password: initial_has_saved,
                password_status_loading: false,
                saving: false,
                feedback: None,
            });
        }
        let sys = self.tabs.system_mut();
        if let Some(form) = sys.proxy_form.as_mut() {
            if !demo_mode && form.has_saved_password.is_none() && !form.password_status_loading {
                form.password_status_loading = true;
                let pwd_in = form.password_input.clone();
                let handle = self.window_handle;
                cx.spawn(async move |this, cx| {
                    let has_pwd = cx
                        .background_executor()
                        .spawn(async move {
                            kitemail_mail_core::secrets::load_manual_proxy_password()
                                .map(|opt| opt.is_some())
                                .ok()
                        })
                        .await;
                    let _ = this.update(cx, |win, cx| {
                        if let Some(form) = win.tabs.system_mut().proxy_form.as_mut() {
                            form.password_status_loading = false;
                            if form.has_saved_password.is_none() {
                                form.has_saved_password = Some(has_pwd.unwrap_or(false));
                            }
                        }
                        let resolved = win
                            .tabs
                            .system_ref()
                            .and_then(|s| s.proxy_form.as_ref())
                            .and_then(|f| f.has_saved_password);
                        let _ = handle.update(cx, |_, window, cx| {
                            pwd_in.update(cx, |s, cx| {
                                s.set_placeholder(proxy_password_placeholder(resolved), window, cx);
                            });
                        });
                        cx.notify();
                    });
                })
                .detach();
            }
        }
    }

    pub(crate) fn save_manual_proxy_form(
        &mut self,
        app_entity: &Entity<HylkiApp>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let demo_mode = app_entity.read(cx).demo_mode;
        let snapshot = {
            let Some(form) = self.tabs.system_ref().and_then(|s| s.proxy_form.as_ref()) else {
                return;
            };
            if form.saving {
                return;
            }
            (
                form.scheme.clone(),
                form.host_input.read(cx).value().to_string(),
                form.port_input.read(cx).value().to_string(),
                form.username_input.read(cx).value().to_string(),
                form.password_input.read(cx).value().to_string(),
                form.bypass_input.read(cx).value().to_string(),
                form.has_saved_password.unwrap_or(false),
            )
        };
        let (scheme, host, port_text, username, password_input, bypass, has_saved_password) =
            snapshot;
        let validated = match validate_manual_proxy_form(
            &scheme,
            &host,
            &port_text,
            &username,
            &password_input,
            &bypass,
            has_saved_password,
        ) {
            Ok(v) => v,
            Err(msg) => {
                if let Some(form) = self.tabs.system_mut().proxy_form.as_mut() {
                    form.feedback = Some((false, SharedString::from(msg)));
                }
                cx.notify();
                return;
            }
        };

        let pwd_in = if let Some(form) = self.tabs.system_mut().proxy_form.as_mut() {
            form.saving = true;
            form.feedback = None;
            form.password_input.clone()
        } else {
            return;
        };
        cx.notify();

        let handle = self.window_handle;
        let app_entity = app_entity.clone();
        let action = validated.password_action.clone();
        cx.spawn(async move |this, cx| {
            let secret_outcome: Result<(Option<String>, bool), String> = cx
                .background_executor()
                .spawn(async move {
                    if demo_mode {
                        return Ok(match action {
                            ProxyPasswordAction::SaveNew(pwd) => (Some(pwd), false),
                            ProxyPasswordAction::KeepExisting | ProxyPasswordAction::None => {
                                (None, false)
                            }
                        });
                    }
                    match action {
                        ProxyPasswordAction::SaveNew(pwd) => {
                            kitemail_mail_core::secrets::save_manual_proxy_password(&pwd)?;
                            Ok((Some(pwd), true))
                        }
                        ProxyPasswordAction::KeepExisting => {
                            let existing =
                                kitemail_mail_core::secrets::load_manual_proxy_password()?;
                            let exists = existing.is_some();
                            Ok((existing, exists))
                        }
                        ProxyPasswordAction::None => Ok((None, false)),
                    }
                })
                .await;

            let _ = this.update(cx, |win, cx| {
                let (effective_password, next_has_saved) = match secret_outcome {
                    Ok(v) => v,
                    Err(err) => {
                        if let Some(form) = win.tabs.system_mut().proxy_form.as_mut() {
                            form.saving = false;
                            form.feedback = Some((
                                false,
                                SharedString::from(format!("保存代理凭据失败：{err}")),
                            ));
                        }
                        cx.notify();
                        return;
                    }
                };

                let save_res = app_entity.update(cx, |app, cx| {
                    app.try_mutate_preferences(cx, |prefs| {
                        prefs.proxy_mode = "manual".to_string();
                        prefs.manual_proxy_scheme = validated.scheme.clone();
                        prefs.manual_proxy_host = validated.host.clone();
                        prefs.manual_proxy_port = validated.port;
                        prefs.manual_proxy_username = validated.username.clone();
                        prefs.manual_proxy_bypass = validated.bypass.clone();
                    })
                });
                if let Err(err) = save_res {
                    if let Some(form) = win.tabs.system_mut().proxy_form.as_mut() {
                        form.saving = false;
                        form.feedback = Some((
                            false,
                            SharedString::from(format!("保存代理配置失败：{err}")),
                        ));
                    }
                    cx.notify();
                    return;
                }

                app_entity.update(cx, |app, cx| {
                    app.apply_manual_proxy_override_now(effective_password, cx);
                });

                if let Some(form) = win.tabs.system_mut().proxy_form.as_mut() {
                    form.saving = false;
                    form.scheme = validated.scheme.clone();
                    form.has_saved_password = Some(next_has_saved);
                    form.feedback = Some((
                        true,
                        SharedString::from(format!(
                            "已保存并应用手动代理：{}://{}:{}",
                            validated.scheme, validated.host, validated.port
                        )),
                    ));
                }
                let _ = handle.update(cx, |_, window, cx| {
                    pwd_in.update(cx, |s, cx| {
                        s.set_value("", window, cx);
                        s.set_placeholder(
                            proxy_password_placeholder(Some(next_has_saved)),
                            window,
                            cx,
                        );
                    });
                });
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn clear_manual_proxy_password(
        &mut self,
        app_entity: &Entity<HylkiApp>,
        cx: &mut Context<Self>,
    ) {
        let demo_mode = app_entity.read(cx).demo_mode;
        if demo_mode {
            return;
        }
        let pwd_in = {
            let Some(form) = self.tabs.system_mut().proxy_form.as_mut() else {
                return;
            };
            if form.saving {
                return;
            }
            form.saving = true;
            form.feedback = None;
            form.password_input.clone()
        };
        cx.notify();

        let handle = self.window_handle;
        let app_entity = app_entity.clone();
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { kitemail_mail_core::secrets::delete_manual_proxy_password() })
                .await;
            let _ = this.update(cx, |win, cx| {
                if let Some(form) = win.tabs.system_mut().proxy_form.as_mut() {
                    form.saving = false;
                }
                match res {
                    Ok(()) => {
                        if let Some(form) = win.tabs.system_mut().proxy_form.as_mut() {
                            form.has_saved_password = Some(false);
                            form.feedback =
                                Some((true, SharedString::from("已清除保存的代理密码")));
                        }
                        let _ = handle.update(cx, |_, window, cx| {
                            pwd_in.update(cx, |s, cx| {
                                s.set_value("", window, cx);
                                s.set_placeholder(
                                    proxy_password_placeholder(Some(false)),
                                    window,
                                    cx,
                                );
                            });
                        });
                        app_entity.update(cx, |app, cx| {
                            app.apply_manual_proxy_override_now(None, cx);
                        });
                    }
                    Err(err) => {
                        if let Some(form) = win.tabs.system_mut().proxy_form.as_mut() {
                            form.feedback = Some((
                                false,
                                SharedString::from(format!("清除代理密码失败：{err}")),
                            ));
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}

#[allow(clippy::too_many_arguments)]
fn directory_path_row(
    row_id: &'static str,
    copy_btn_id: &'static str,
    label: &'static str,
    badge: Option<(&'static str, BadgeTone)>,
    path_display: Option<String>,
    loading_text: &'static str,
    actions: Vec<AnyElement>,
    win_weak: gpui_kit::WeakEntity<SettingsWindow>,
    highlighted: bool,
    p: &HylkiPalette,
) -> AnyElement {
    let highlight_bg = p.accent.opacity(0.18);
    let path_for_display = path_display.clone();
    v_flex()
        .id(row_id)
        .w_full()
        .px_4()
        .py_3()
        .gap_2()
        .when(highlighted, |el| {
            el.anchor_scroll(take_search_scroll_anchor())
                .bg(highlight_bg)
        })
        .child(
            h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.text)
                                .child(label),
                        )
                        .when_some(badge, |el, (badge_text, tone)| {
                            el.child(status_badge(badge_text, tone, p))
                        }),
                )
                .child(
                    h_flex()
                        .flex_shrink_0()
                        .items_center()
                        .gap_1p5()
                        .children(actions),
                ),
        )
        .child(
            h_flex()
                .w_full()
                .px_2p5()
                .py_1p5()
                .gap_2()
                .items_center()
                .justify_between()
                .rounded(px(6.0))
                .bg(p.canvas)
                .border_1()
                .border_color(p.border)
                .child(
                    div()
                        .id((copy_btn_id, 1u32))
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .font_family("Consolas")
                        .text_xs()
                        .text_color(if path_for_display.is_some() {
                            p.text
                        } else {
                            p.text_muted
                        })
                        .when_some(path_for_display.clone(), |el, s| {
                            el.tooltip(move |window, cx| Tooltip::new(s.clone()).build(window, cx))
                        })
                        .child(path_for_display.unwrap_or_else(|| loading_text.to_string())),
                )
                .when_some(path_display, |el, copy_text| {
                    el.child(
                        Button::new(copy_btn_id)
                            .ghost()
                            .compact()
                            .xsmall()
                            .icon(IconName::Copy)
                            .tooltip("复制路径")
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone()));
                                let _ = win_weak.update(cx, |win, cx| {
                                    win.tabs.system_mut().system_feedback = Some((
                                        true,
                                        SharedString::from(format!("已复制路径：{copy_text}")),
                                    ));
                                    cx.notify();
                                });
                            }),
                    )
                }),
        )
        .into_any_element()
}

pub(crate) fn render_system(
    win: &mut SettingsWindow,
    app_entity: Entity<HylkiApp>,
    p: &HylkiPalette,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let demo_mode = app_entity.read(cx).demo_mode;
    let prefs = app_entity.read(cx).prefs.clone();
    win.ensure_system_data_loaded(cx);
    win.ensure_proxy_form_initialized(&prefs, window, cx);
    let tab = win.tabs.system_ref().expect("system tab state initialized");
    let summary_opt = tab.storage_summary.as_ref();
    let app_dir_path = summary_opt
        .map(|s| s.app_data_dir.clone())
        .unwrap_or_else(config::data_dir);
    let app_dir_str = app_dir_path.display().to_string();
    let mail_dir_path = summary_opt.map(|s| s.mail_data_dir.clone());
    let mail_dir_str = mail_dir_path.as_ref().map(|d| d.display().to_string());
    let is_custom_mail_dir = summary_opt.is_some_and(|s| s.is_custom_mail_dir);
    let mail_dir_badge = summary_opt.map(|s| {
        if s.is_custom_mail_dir {
            ("自定义目录", BadgeTone::Accent)
        } else {
            ("默认位置", BadgeTone::Muted)
        }
    });
    let storage_text = match summary_opt {
        Some(summary) => format!(
            "配置与全局索引 {}（{} 文件）· 邮件与附件 {}（{} 文件）",
            config::format_bytes(summary.config_stats.total_bytes),
            summary.config_stats.file_count,
            config::format_bytes(summary.mail_stats.total_bytes),
            summary.mail_stats.file_count
        ),
        None => "正在后台统计磁盘占用...".to_string(),
    };
    let (run_mode_badge, run_mode_tone, run_mode_desc) = if demo_mode {
        (
            "演示模式",
            BadgeTone::Warning,
            "内存模拟运行，不读写本地真实配置与邮件",
        )
    } else if summary_opt.map_or_else(kitemail_mail_core::update::is_portable, |s| s.is_portable) {
        (
            "便携版",
            BadgeTone::Accent,
            "EXE 同级 data 目录保存配置与全局索引 + 分账号分库存储",
        )
    } else {
        (
            "安装版",
            BadgeTone::Muted,
            "LocalAppData 目录保存配置与全局索引 + 分账号分库存储",
        )
    };
    let autostart_on = tab.autostart_enabled.unwrap_or(prefs.start_at_login);
    let autostart_saving = tab.autostart_saving;
    let clearing_body_cache = tab.clearing_body_cache;
    let importing_mail_dir_accounts = tab.importing_mail_dir_accounts;
    let mail_dir_switching = tab.mail_dir_switching;
    let app_clear = app_entity.clone();
    let app_close = app_entity.clone();
    let app_min_tray = app_entity.clone();
    let app_fullscreen = app_entity.clone();
    let app_single_key = app_entity.clone();
    let app_status = app_entity.clone();
    let app_autostart = app_entity.clone();
    let app_keep = app_entity.clone();
    let app_links = app_entity.clone();
    let app_check_update = app_entity.clone();
    let app_install_update = app_entity.clone();
    let update_checking = app_entity.read(cx).update.checking;
    let update_downloading = app_entity.read(cx).update.downloading;
    let update_status = app_entity.read(cx).update.status.clone();
    let update_error = app_entity.read(cx).update.error.clone();
    let update_info = app_entity.read(cx).update.info.clone();
    let win_for_autostart = cx.entity().clone();
    let win_weak_sys_fb = cx.entity().downgrade();
    let win_weak_mail_fb = cx.entity().downgrade();
    let win_weak_copy_app = cx.entity().downgrade();
    let win_weak_copy_mail = cx.entity().downgrade();
    let win_weak_cancel_cache = cx.entity().downgrade();
    let win_weak_confirm_cache = cx.entity().downgrade();

    let mut stack = v_flex().w_full().max_w(px(CARD_MAX_WIDTH)).gap_5();

    if let Some(banner) = feedback_banner_dismissible(
        "btn-dismiss-system-feedback",
        tab.system_feedback.as_ref(),
        p,
        move |_, cx| {
            let _ = win_weak_sys_fb.update(cx, |this, cx| {
                this.tabs.system_mut().system_feedback = None;
                cx.notify();
            });
        },
    ) {
        stack = stack.child(banner);
    }

    stack
        .child(setting_group(
            "窗口、托盘与快捷键",
            None,
            CARD_MAX_WIDTH,
            vec![
                setting_row(
                    "pref-start-at-login",
                    "登录 Windows 时自动启动",
                    Some("在开机登录 Windows 桌面后自动在后台启动 KiteMail"),
                    bool_switch(
                        "sw-start-at-login",
                        autostart_on,
                        autostart_saving,
                        move |val, _, cx| {
                            win_for_autostart.update(cx, |this, cx| {
                                this.set_autostart_enabled_async(val, &app_autostart, cx);
                            });
                        },
                    ),
                    autostart_saving,
                    is_hit(win, "pref-start-at-login"),
                    p,
                ),
                setting_row(
                    "pref-link-open-mode",
                    "邮件内链接打开方式",
                    Some("选择点击外部链接或退订页面时使用的浏览器"),
                    combo_button(
                        "cb-link-open-mode",
                        lookup_label(
                            LINK_OPEN_OPTIONS,
                            &prefs.link_open_mode.as_str(),
                            "系统默认浏览器",
                        ),
                        LINK_OPEN_OPTIONS,
                        match prefs.link_open_mode.as_str() {
                            "edge" => "edge",
                            "chrome" => "chrome",
                            "firefox" => "firefox",
                            _ => "system",
                        },
                        false,
                        move |val: &str, _, cx| {
                            app_links.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.link_open_mode = val.to_string());
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-link-open-mode"),
                    p,
                ),
                setting_row(
                    "pref-close-to-minimize",
                    "关闭主窗口时最小化到托盘",
                    Some("点击关闭按钮时不退出程序，保持系统托盘后台收取新邮件"),
                    bool_switch(
                        "sw-close-tray",
                        prefs.close_to_minimize,
                        false,
                        move |val, _, cx| {
                            app_close.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.close_to_minimize = val);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-close-to-minimize"),
                    p,
                ),
                setting_row(
                    "pref-minimize-to-tray",
                    "最小化主窗口时隐藏到托盘",
                    Some("最小化主窗口后从任务栏隐藏，可通过托盘图标单/双击恢复"),
                    bool_switch(
                        "sw-min-tray",
                        prefs.minimize_to_tray,
                        false,
                        move |val, _, cx| {
                            app_min_tray.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.minimize_to_tray = val);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-minimize-to-tray"),
                    p,
                ),
                setting_row(
                    "pref-start-fullscreen",
                    "启动时进入全屏模式",
                    Some("冷启动创建主窗口后自动切换全屏（可随时按 F11 还原）"),
                    bool_switch(
                        "sw-start-fullscreen",
                        prefs.start_fullscreen,
                        false,
                        move |val, _, cx| {
                            app_fullscreen.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.start_fullscreen = val);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-start-fullscreen"),
                    p,
                ),
                setting_row(
                    "pref-single-key-shortcuts",
                    "启用单键快捷键",
                    Some("在非输入焦点下响应 j/k/r/a/d/s/m（按 ? 查看速查）"),
                    bool_switch(
                        "sw-single-key",
                        prefs.single_key_shortcuts,
                        false,
                        move |val, _, cx| {
                            app_single_key.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.single_key_shortcuts = val);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-single-key-shortcuts"),
                    p,
                ),
                setting_row(
                    "pref-status-bar-top",
                    "将状态栏置于窗口顶部",
                    Some("仅将连接与同步状态栏从窗口底部移至顶栏下方（操作提示条仍在底部显示）"),
                    bool_switch(
                        "sw-status-top",
                        prefs.status_bar_top,
                        false,
                        move |val, _, cx| {
                            app_status.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.status_bar_top = val);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-status-bar-top"),
                    p,
                ),
            ],
            p,
        ))
        .child({
            let current_proxy_mode = match prefs.proxy_mode.trim().to_ascii_lowercase().as_str() {
                "manual" => "manual",
                "direct" => "direct",
                _ => "system",
            };
            let proxy_summary = kitemail_mail_core::proxy::current_proxy_override_summary();
            let (proxy_badge_label, proxy_badge_tone) = if proxy_summary == "跟随系统" {
                ("跟随系统", BadgeTone::Muted)
            } else if proxy_summary.starts_with("直连") {
                ("直连", BadgeTone::Muted)
            } else if proxy_summary.contains("未生效") {
                ("未生效", BadgeTone::Warning)
            } else {
                ("已生效", BadgeTone::Success)
            };

            let app_proxy_mode = app_entity.clone();
            let win_weak_proxy_fb = cx.entity().downgrade();
            let win_weak_proxy_mode = cx.entity().downgrade();
            let win_weak_proxy_scheme = cx.entity().downgrade();
            let proxy_form = tab.proxy_form.as_ref();
            let proxy_saving = proxy_form.is_some_and(|f| f.saving);

            let mut proxy_rows: Vec<AnyElement> = Vec::new();
            if let Some(banner) = feedback_banner_dismissible(
                "btn-dismiss-proxy-feedback",
                proxy_form.and_then(|f| f.feedback.as_ref()),
                p,
                move |_, cx| {
                    let _ = win_weak_proxy_fb.update(cx, |this, cx| {
                        if let Some(form) = this.tabs.system_mut().proxy_form.as_mut() {
                            form.feedback = None;
                        }
                        cx.notify();
                    });
                },
            ) {
                proxy_rows.push(
                    div()
                        .id("pref-proxy-feedback")
                        .w_full()
                        .px_4()
                        .py_2()
                        .child(banner)
                        .into_any_element(),
                );
            }

            proxy_rows.push(setting_row(
                "pref-proxy-mode",
                "代理模式",
                Some("控制邮件同步、发信、头像、翻译与更新检查的网络代理方式"),
                segmented_control(
                    "seg-proxy-mode",
                    PROXY_MODE_OPTIONS,
                    current_proxy_mode,
                    proxy_saving,
                    p,
                    move |val: &str, _, cx| {
                        let next_mode = val.to_string();
                        app_proxy_mode.update(cx, |app, cx| {
                            app.mutate_preferences(cx, |p| p.proxy_mode = next_mode);
                        });
                        let _ = win_weak_proxy_mode.update(cx, |this, cx| {
                            if let Some(form) = this.tabs.system_mut().proxy_form.as_mut() {
                                form.feedback = None;
                            }
                            cx.notify();
                        });
                    },
                ),
                proxy_saving,
                is_hit(win, "pref-proxy-mode"),
                p,
            ));

            proxy_rows.push(setting_row(
                "pref-network-proxy",
                "当前生效代理",
                Some(proxy_summary.as_str()),
                status_badge(proxy_badge_label, proxy_badge_tone, p),
                false,
                is_hit(win, "pref-network-proxy"),
                p,
            ));

            if current_proxy_mode == "manual" {
                if let Some(form) = proxy_form {
                    let current_scheme =
                        if form.scheme.trim().eq_ignore_ascii_case("socks5") {
                            "socks5"
                        } else {
                            "http"
                        };
                    let can_clear_password =
                        form.has_saved_password == Some(true) && !form.saving && !demo_mode;
                    let app_save_proxy = app_entity.clone();
                    let app_clear_proxy = app_entity.clone();

                    proxy_rows.push(
                        v_flex()
                            .id("pref-manual-proxy-form")
                            .w_full()
                            .px_4()
                            .py_3p5()
                            .gap_3()
                            .bg(p.surface.opacity(0.45))
                            .child(
                                h_flex()
                                    .w_full()
                                    .items_center()
                                    .justify_between()
                                    .gap_3()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text_muted)
                                            .child("代理协议"),
                                    )
                                    .child(segmented_control(
                                        "seg-proxy-scheme",
                                        PROXY_SCHEME_OPTIONS,
                                        current_scheme,
                                        form.saving,
                                        p,
                                        move |val: &str, _, cx| {
                                            let next_scheme = val.to_string();
                                            let _ = win_weak_proxy_scheme.update(cx, |this, cx| {
                                                if let Some(form) =
                                                    this.tabs.system_mut().proxy_form.as_mut()
                                                {
                                                    form.scheme = next_scheme;
                                                }
                                                cx.notify();
                                            });
                                        },
                                    )),
                            )
                            .child(
                                h_flex()
                                    .w_full()
                                    .gap_3()
                                    .items_start()
                                    .child(labeled_field(
                                        "主机地址",
                                        None,
                                        Input::new(&form.host_input)
                                            .cleanable(true)
                                            .into_any_element(),
                                        p,
                                    ))
                                    .child(
                                        div()
                                            .w(px(160.0))
                                            .flex_shrink_0()
                                            .child(labeled_field(
                                                "端口",
                                                None,
                                                Input::new(&form.port_input).into_any_element(),
                                                p,
                                            )),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .w_full()
                                    .gap_3()
                                    .items_start()
                                    .child(labeled_field(
                                        "用户名（可选）",
                                        None,
                                        Input::new(&form.username_input)
                                            .cleanable(true)
                                            .into_any_element(),
                                        p,
                                    ))
                                    .child(labeled_field(
                                        "密码（可选）",
                                        None,
                                        Input::new(&form.password_input)
                                            .mask_toggle()
                                            .into_any_element(),
                                        p,
                                    )),
                            )
                            .child(labeled_field(
                                "绕过列表（可选）",
                                Some("多个地址或通配符用逗号或分号分隔，支持 <local>"),
                                Input::new(&form.bypass_input)
                                    .cleanable(true)
                                    .into_any_element(),
                                p,
                            ))
                            .child(
                                h_flex()
                                    .w_full()
                                    .justify_end()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        Button::new("btn-proxy-clear-password")
                                            .outline()
                                            .compact()
                                            .disabled(!can_clear_password)
                                            .label("清除密码")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.clear_manual_proxy_password(
                                                    &app_clear_proxy,
                                                    cx,
                                                );
                                            })),
                                    )
                                    .child(
                                        Button::new("btn-proxy-save")
                                            .primary()
                                            .compact()
                                            .disabled(form.saving)
                                            .icon(IconName::Check)
                                            .label(if form.saving {
                                                "正在应用..."
                                            } else {
                                                "保存并应用"
                                            })
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.save_manual_proxy_form(
                                                    &app_save_proxy,
                                                    window,
                                                    cx,
                                                );
                                            })),
                                    ),
                            )
                            .into_any_element(),
                    );
                }
            }

            setting_group(
                "网络代理",
                Some("密码仅保存在 Windows 凭据管理器中，不在界面回显或写入明文配置文件"),
                CARD_MAX_WIDTH,
                proxy_rows,
                p,
            )
        })
        .child({
            let mut mail_dir_actions = vec![
                Button::new("btn-pick-mail-dir")
                    .outline()
                    .compact()
                    .disabled(demo_mode || tab.mail_dir_switching)
                    .label(if tab.mail_dir_switching {
                        "切换中..."
                    } else {
                        "更改目录"
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.pick_mail_data_dir(cx);
                    }))
                    .into_any_element(),
                Button::new("btn-open-mail-dir")
                    .outline()
                    .compact()
                    .icon(IconName::FolderOpen)
                    .disabled(mail_dir_path.is_none())
                    .label("打开目录")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(ref path) = mail_dir_path {
                            this.open_dir_in_explorer(path, cx);
                        }
                    }))
                    .into_any_element(),
            ];
            if is_custom_mail_dir {
                mail_dir_actions.push(
                    Button::new("btn-reset-mail-dir")
                        .outline()
                        .compact()
                        .disabled(demo_mode || tab.mail_dir_switching)
                        .label("恢复默认")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.request_reset_mail_data_dir(cx);
                        }))
                        .into_any_element(),
                );
            }

            let mut storage_rows = vec![
                setting_row(
                    "pref-run-mode",
                    "运行模式",
                    Some(run_mode_desc),
                    status_badge(run_mode_badge, run_mode_tone, p),
                    false,
                    false,
                    p,
                ),
                directory_path_row(
                    "pref-data-dir",
                    "btn-copy-app-dir",
                    "程序配置目录",
                    None,
                    Some(app_dir_str),
                    "正在读取程序配置目录...",
                    vec![Button::new("btn-open-app-dir")
                        .outline()
                        .compact()
                        .icon(IconName::FolderOpen)
                        .label("打开目录")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.open_dir_in_explorer(&app_dir_path, cx);
                        }))
                        .into_any_element()],
                    win_weak_copy_app,
                    is_hit(win, "pref-data-dir"),
                    p,
                ),
                directory_path_row(
                    "pref-mail-data-dir",
                    "btn-copy-mail-dir",
                    "邮件存储目录",
                    mail_dir_badge,
                    mail_dir_str,
                    "正在读取邮件存储目录...",
                    mail_dir_actions,
                    win_weak_copy_mail,
                    is_hit(win, "pref-mail-data-dir"),
                    p,
                ),
            ];
            if let Some(banner) = feedback_banner_dismissible(
                "btn-dismiss-mail-dir-feedback",
                tab.mail_dir_feedback.as_ref(),
                p,
                move |_, cx| {
                    let _ = win_weak_mail_fb.update(cx, |this, cx| {
                        this.tabs.system_mut().mail_dir_feedback = None;
                        cx.notify();
                    });
                },
            ) {
                storage_rows.push(
                    div()
                        .id("pref-mail-dir-feedback")
                        .w_full()
                        .px_4()
                        .py_2()
                        .child(banner)
                        .into_any_element(),
                );
            }
            if !demo_mode && !tab.mail_dir_switching && !tab.current_mail_dir_importable.is_empty()
            {
                let count = tab.current_mail_dir_importable.len();
                let preview: String = tab
                    .current_mail_dir_importable
                    .iter()
                    .take(2)
                    .map(|a| a.email.as_str())
                    .collect::<Vec<_>>()
                    .join("、");
                let suffix = if count > 2 { " 等" } else { "" };
                storage_rows.push(
                    h_flex()
                        .id("pref-mail-dir-importable")
                        .w_full()
                        .px_4()
                        .py_2p5()
                        .gap_3()
                        .items_center()
                        .justify_between()
                        .bg(p.accent.opacity(0.08))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .text_color(p.text)
                                .child(format!(
                                    "检测到当前邮件目录关联的 {count} 个未导入账号（{preview}{suffix}），导入后主窗体可立即加载离线邮件"
                                )),
                        )
                        .child(
                            Button::new("btn-import-mail-dir-accounts")
                                .primary()
                                .compact()
                                .disabled(importing_mail_dir_accounts || mail_dir_switching)
                                .label(if importing_mail_dir_accounts {
                                    "正在导入..."
                                } else {
                                    "导入账号并加载"
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.import_current_mail_dir_accounts(cx);
                                })),
                        )
                        .into_any_element(),
                );
            }
            let stats_block = v_flex()
                .w_full()
                .child(info_row(
                    "pref-storage-stats",
                    "本地缓存与附件占用",
                    storage_text,
                    is_hit(win, "pref-storage-stats"),
                    p,
                ))
                .when_some(
                    summary_opt.filter(|s| !s.per_account.is_empty()),
                    |el, summary| {
                        let mut list_box = v_flex()
                            .w_full()
                            .rounded(px(8.0))
                            .bg(p.canvas)
                            .border_1()
                            .border_color(p.border)
                            .px_3()
                            .py_1p5()
                            .gap_1();
                        for (idx, acc_stat) in summary.per_account.iter().enumerate() {
                            if idx > 0 {
                                list_box = list_box
                                    .child(div().w_full().h(px(1.0)).bg(p.border.opacity(0.55)));
                            }
                            list_box = list_box.child(
                                h_flex()
                                    .id(SharedString::from(format!(
                                        "pref-acc-storage-{}",
                                        acc_stat.account_id
                                    )))
                                    .w_full()
                                    .min_h(px(24.0))
                                    .items_center()
                                    .justify_between()
                                    .gap_3()
                                    .child(
                                        h_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .items_center()
                                            .gap_1p5()
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .truncate()
                                                    .text_xs()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(p.text)
                                                    .child(acc_stat.email.clone()),
                                            )
                                            .child(
                                                div()
                                                    .flex_shrink_0()
                                                    .text_xs()
                                                    .text_color(p.text_muted)
                                                    .child(format!("({})", acc_stat.dir_name)),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .text_xs()
                                            .text_color(p.text_muted)
                                            .child(format!(
                                                "{} · {} 个文件",
                                                config::format_bytes(acc_stat.stats.total_bytes),
                                                acc_stat.stats.file_count
                                            )),
                                    ),
                            );
                        }
                        el.child(div().w_full().px_4().pb_3().child(list_box))
                    },
                )
                .into_any_element();
            storage_rows.push(stats_block);
            setting_group("本地目录与存储空间", None, CARD_MAX_WIDTH, storage_rows, p)
        })
        .child(setting_group(
            "缓存与诊断日志",
            None,
            CARD_MAX_WIDTH,
            vec![
                setting_row(
                    "pref-keep-downloads",
                    "已下载邮件保留时长",
                    Some("控制本地 SQLite 缓存的邮件正文保留期限"),
                    combo_button(
                        "cb-keep-downloads",
                        lookup_label(
                            KEEP_DOWNLOADS_OPTIONS,
                            &prefs.keep_downloads_days,
                            "永久保留",
                        ),
                        KEEP_DOWNLOADS_OPTIONS,
                        prefs.keep_downloads_days,
                        false,
                        move |val: u32, _, cx| {
                            app_keep.update(cx, |app, cx| {
                                app.mutate_preferences(cx, |p| p.keep_downloads_days = val);
                            });
                        },
                    ),
                    false,
                    is_hit(win, "pref-keep-downloads"),
                    p,
                ),
                v_flex()
                    .w_full()
                    .child(setting_row(
                        "pref-clear-body-cache",
                        "清除本地邮件正文缓存",
                        Some("移除已缓存的 HTML / 纯文本正文、本地附件缓存及全文索引（FTS5），保留账号配置与邮件列表"),
                        if tab.confirm_clear_cache {
                            status_badge("等待确认", BadgeTone::Warning, p)
                        } else {
                            Button::new("btn-clear-cache")
                                .outline()
                                .compact()
                                .disabled(demo_mode || clearing_body_cache)
                                .label(if clearing_body_cache {
                                    "正在清理..."
                                } else {
                                    "清除正文缓存"
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.tabs.system_mut().confirm_clear_cache = true;
                                    cx.notify();
                                }))
                                .into_any_element()
                        },
                        demo_mode,
                        is_hit(win, "pref-clear-body-cache"),
                        p,
                    ))
                    .when(tab.confirm_clear_cache, |el| {
                        el.child(
                            div().w_full().px_4().pb_3().child(inline_confirm_bar(
                                "clear-body-cache",
                                "将移除所有本地已缓存正文、附件缓存及全文索引，不会影响服务器邮件与账号配置。",
                                "确认清除",
                                move |_, cx| {
                                    let _ = win_weak_cancel_cache.update(cx, |this, cx| {
                                        this.tabs.system_mut().confirm_clear_cache = false;
                                        cx.notify();
                                    });
                                },
                                move |_, cx| {
                                    let _ = win_weak_confirm_cache.update(cx, |this, cx| {
                                        this.tabs.system_mut().confirm_clear_cache = false;
                                        this.tabs.system_mut().clearing_body_cache = true;
                                        app_clear.update(cx, |app, cx| {
                                            app.clear_body_caches(cx);
                                        });
                                        cx.notify();
                                    });
                                },
                                p,
                            )),
                        )
                    })
                    .into_any_element(),
                setting_row(
                    "pref-export-log",
                    "导出诊断日志",
                    Some("导出脱敏后的环境、缓存统计、偏好摘要与 kitemail.log 最近运行日志（不含密码与邮件正文）"),
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("btn-open-log-dir")
                                .outline()
                                .compact()
                                .icon(IconName::FolderOpen)
                                .label("打开日志目录")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let log_dir = config::data_dir().join("logs");
                                    this.open_dir_in_explorer(&log_dir, cx);
                                })),
                        )
                        .child(
                            Button::new("btn-export-log")
                                .outline()
                                .compact()
                                .icon(IconName::Download)
                                .label("导出日志")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.export_diagnostics_log(cx);
                                })),
                        )
                        .into_any_element(),
                    false,
                    is_hit(win, "pref-export-log"),
                    p,
                ),
            ],
            p,
        ))
        .child(setting_group(
            "关于与更新",
            None,
            CARD_MAX_WIDTH,
            vec![
                info_row(
                    "pref-about-version",
                    "版本号",
                    format!("v{}", crate::app::app_version()),
                    is_hit(win, "pref-about-version"),
                    p,
                ),
                info_row(
                    "pref-about-engine",
                    "界面与通信内核",
                    "GPUI Kit + IMAP IDLE + Microsoft Graph OAuth2",
                    false,
                    p,
                ),
                prefs_switch_row(
                    &app_entity,
                    "pref-check-updates",
                    "启动时检查更新",
                    Some("启动约 10 秒后读取 GitHub 最新发布；发现新版本时在下方提示并支持一键安装"),
                    prefs.check_updates,
                    false,
                    is_hit(win, "pref-check-updates"),
                    |p, val| p.check_updates = val,
                    p,
                ),
                {
                    let highlighted = is_hit(win, "pref-about-check-updates");
                    let mut actions = h_flex().flex_shrink_0().gap_2();
                    if let Some(ref info) = update_info {
                        let ver = info.version.clone();
                        actions = actions.child(
                            Button::new("btn-install-update")
                                .primary()
                                .compact()
                                .disabled(update_downloading)
                                .label(if update_downloading {
                                    "正在下载安装..."
                                } else {
                                    "安装新版本"
                                })
                                .tooltip(format!("下载并安装 v{ver}"))
                                .on_click(cx.listener(move |_this, _, _, cx| {
                                    app_install_update.update(cx, |app, cx| {
                                        app.download_and_install_update(cx);
                                    });
                                    let app_watch = app_install_update.clone();
                                    cx.spawn(async move |this, cx| {
                                        for _ in 0..300 {
                                            cx.background_executor()
                                                .timer(std::time::Duration::from_millis(200))
                                                .await;
                                            let busy = app_watch.read_with(cx, |app, _| {
                                                app.update.checking || app.update.downloading
                                            });
                                            let _ = this.update(cx, |_, cx| cx.notify());
                                            if !busy {
                                                break;
                                            }
                                        }
                                    })
                                    .detach();
                                })),
                        );
                    }
                    actions = actions.child(
                        Button::new("btn-check-updates")
                            .outline()
                            .compact()
                            .disabled(update_checking || update_downloading)
                            .label(if update_checking {
                                "正在检查..."
                            } else {
                                "检查更新"
                            })
                            .on_click(cx.listener(move |_this, _, _, cx| {
                                app_check_update.update(cx, |app, cx| {
                                    app.check_updates(true, cx);
                                });
                                let app_watch = app_check_update.clone();
                                cx.spawn(async move |this, cx| {
                                    for _ in 0..150 {
                                        cx.background_executor()
                                            .timer(std::time::Duration::from_millis(200))
                                            .await;
                                        let busy = app_watch.read_with(cx, |app, _| {
                                            app.update.checking || app.update.downloading
                                        });
                                        let _ = this.update(cx, |_, cx| cx.notify());
                                        if !busy {
                                            break;
                                        }
                                    }
                                })
                                .detach();
                            })),
                    );

                    h_flex()
                        .id("pref-about-check-updates")
                        .w_full()
                        .min_h(px(52.0))
                        .px_4()
                        .py_2p5()
                        .gap_3()
                        .items_center()
                        .justify_between()
                        .when(highlighted, |el| {
                            el.anchor_scroll(take_search_scroll_anchor())
                                .bg(p.accent.opacity(0.18))
                        })
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_0p5()
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(p.text)
                                                .child("检查更新"),
                                        )
                                        .when(update_error.is_some(), |el| {
                                            el.child(status_badge("检查失败", BadgeTone::Danger, p))
                                        })
                                        .when_some(
                                            update_info.as_ref().filter(|_| update_error.is_none()),
                                            |el, info| {
                                                el.child(status_badge(
                                                    format!("发现 v{}", info.version),
                                                    BadgeTone::Accent,
                                                    p,
                                                ))
                                            },
                                        ),
                                )
                                .child(if let Some(ref err) = update_error {
                                    h_flex()
                                        .items_center()
                                        .gap_1p5()
                                        .child(
                                            Icon::new(IconName::CircleX)
                                                .xsmall()
                                                .flex_shrink_0()
                                                .text_color(p.danger),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .text_xs()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(p.danger)
                                                .child(format!("检查失败：{err}")),
                                        )
                                        .into_any_element()
                                } else {
                                    let desc_text = update_status
                                        .as_ref()
                                        .map(|s| s.to_string())
                                        .unwrap_or_else(|| {
                                            "手动检查 GitHub 最新发布版本".to_string()
                                        });
                                    div()
                                        .text_xs()
                                        .text_color(p.text_muted)
                                        .child(desc_text)
                                        .into_any_element()
                                }),
                        )
                        .child(actions)
                        .into_any_element()
                },
            ],
            p,
        ))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_manual_proxy_form_rejects_empty_and_invalid_hosts() {
        assert!(validate_manual_proxy_form("http", "   ", "7890", "", "", "", false).is_err());
        assert!(
            validate_manual_proxy_form("http", "http://127.0.0.1", "7890", "", "", "", false)
                .is_err()
        );
        assert!(
            validate_manual_proxy_form("http", "127.0.0.1/path", "7890", "", "", "", false)
                .is_err()
        );
        assert!(
            validate_manual_proxy_form("http", "user@127.0.0.1", "7890", "", "", "", false)
                .is_err()
        );
        assert!(
            validate_manual_proxy_form("http", "127.0.0.1?q=1", "7890", "", "", "", false).is_err()
        );
        assert!(
            validate_manual_proxy_form("http", "127.0.0.1#frag", "7890", "", "", "", false)
                .is_err()
        );
        assert!(
            validate_manual_proxy_form("http", "127.0.0.1:8080", "7890", "", "", "", false)
                .is_err()
        );
        assert!(
            validate_manual_proxy_form("http", "127.0.0.1\n", "7890", "", "", "", false).is_err()
        );
        assert!(
            validate_manual_proxy_form("http", "127.0 .0.1", "7890", "", "", "", false).is_err()
        );
    }

    #[test]
    fn validate_manual_proxy_form_rejects_invalid_ports() {
        for bad_port in ["", "   ", "0", "65536", "-1", "abc", "7890a"] {
            assert!(
                validate_manual_proxy_form("http", "127.0.0.1", bad_port, "", "", "", false)
                    .is_err(),
                "expected port {bad_port:?} to fail"
            );
        }
    }

    #[test]
    fn validate_manual_proxy_form_accepts_http_and_socks5_and_handles_passwords() {
        let http_ok = validate_manual_proxy_form(
            " HTTP ",
            " 127.0.0.1 ",
            " 7890 ",
            " alice ",
            "",
            " localhost, <local> ",
            true,
        )
        .expect("valid http proxy");
        assert_eq!(
            http_ok,
            ValidatedManualProxyForm {
                scheme: "http".to_string(),
                host: "127.0.0.1".to_string(),
                port: 7890,
                username: "alice".to_string(),
                bypass: "localhost, <local>".to_string(),
                password_action: ProxyPasswordAction::KeepExisting,
            }
        );

        let socks_new_pwd = validate_manual_proxy_form(
            "SoCkS5",
            "proxy.corp.local",
            "1080",
            "bob",
            "  s3cret pass  ",
            "",
            true,
        )
        .expect("valid socks5 proxy with spaces in password");
        assert_eq!(
            socks_new_pwd,
            ValidatedManualProxyForm {
                scheme: "socks5".to_string(),
                host: "proxy.corp.local".to_string(),
                port: 1080,
                username: "bob".to_string(),
                bypass: String::new(),
                password_action: ProxyPasswordAction::SaveNew("  s3cret pass  ".to_string()),
            }
        );

        let no_pwd = validate_manual_proxy_form("socks5", "127.0.0.1", "65535", "", "", "", false)
            .expect("valid socks5 without password");
        assert_eq!(no_pwd.port, 65535);
        assert_eq!(no_pwd.password_action, ProxyPasswordAction::None);
    }
}
