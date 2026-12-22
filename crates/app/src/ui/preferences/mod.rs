//! 独立非模态偏好设置窗口（严格复刻 Linux 版 2 分组 14 项导航 + 左侧搜索 + 640px 窄窗单栏折叠）。

pub(crate) mod pages;
pub(crate) mod search;
pub(crate) mod tabs;
pub(crate) mod widgets;

use std::rc::Rc;
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::{h_flex, v_flex, Disableable, Icon, Sizable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, px, AnyElement, AnyWindowHandle, App, AppContext, Context, Entity, FocusHandle,
    FontWeight, InteractiveElement, IntoElement, KeyDownEvent, ParentElement, Point, Render,
    ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Window, WindowControlArea,
};
use kitemail_mail_core::config::{self, AccountConfig, AppPreferences};

use crate::app::{CloseOverlay, CloseSettingsWindow, FocusSearch, HylkiApp, LockApp};
use crate::i18n::tr;
use crate::theme::{self, HylkiPalette};
use crate::ui::accounts::{self, AccountsPanel};
use crate::ui::preferences::search::{filter_search_items, PrefSearchItem};
use crate::ui::preferences::tabs::privacy::AppLockFormMode;
#[cfg(test)]
pub(crate) use crate::ui::preferences::tabs::translation::validate_translation_endpoint_url;
use crate::ui::preferences::tabs::PreferencesTabStates;
use crate::ui::preferences::widgets::{CARD_MAX_WIDTH, NARROW_BREAKPOINT, SEARCH_HIGHLIGHT_MS};
use crate::ui::toast::{ToastAction, ToastKind};

type FolderSummaryRow = (u32, String, String, u32, usize);
type SettingsToastSnapshot = (
    String,
    ToastKind,
    SharedString,
    Option<SharedString>,
    Option<SharedString>,
);

#[derive(PartialEq)]
struct SettingsAppSnapshot {
    prefs: AppPreferences,
    accounts: Vec<AccountConfig>,
    account_verifying: bool,
    account_saving: bool,
    folders_summary: Vec<(u32, Vec<FolderSummaryRow>)>,
    demo_mode: bool,
    focus_mode: bool,
    app_locked: bool,
    has_app_lock_passcode: bool,
    mcp_status: Option<(bool, u32, Option<String>)>,
    mcp_last_error: Option<SharedString>,
    settings_toasts: Vec<SettingsToastSnapshot>,
}

impl SettingsAppSnapshot {
    fn capture(app: &HylkiApp) -> Self {
        let mcp_status = app.mcp.as_ref().map(|srv| {
            let s = srv.status();
            (s.listening, s.active_connections, s.last_error)
        });
        let settings_toasts = app
            .toast_hub
            .settings_toasts
            .visible()
            .into_iter()
            .map(|t| {
                (
                    t.key.clone(),
                    t.kind,
                    t.message.clone(),
                    t.detail.clone(),
                    t.action.as_ref().map(|a| a.label.clone()),
                )
            })
            .collect();
        let folders_summary = app
            .folders_by_account
            .iter()
            .map(|(&aid, fs)| {
                (
                    aid,
                    fs.iter()
                        .map(|f| {
                            (
                                f.id,
                                f.name.clone(),
                                f.path.clone(),
                                f.unread_count,
                                f.total_count,
                            )
                        })
                        .collect(),
                )
            })
            .collect();
        Self {
            prefs: app.prefs.clone(),
            accounts: app.accounts.clone(),
            account_verifying: app.account_verifying,
            account_saving: app.account_saving,
            folders_summary,
            demo_mode: app.demo_mode,
            focus_mode: app.focus_mode,
            app_locked: app.app_locked,
            has_app_lock_passcode: app.has_app_lock_passcode(),
            mcp_status,
            mcp_last_error: app.mcp_last_error.clone(),
            settings_toasts,
        }
    }
}

/// 账号编辑页未保存时尝试离开的目标动作。
#[derive(Clone, Copy, Debug)]
pub(crate) enum EditorLeaveAction {
    BackToAccountList,
    SwitchTab(PrefTab),
    ActivateSearchHit(&'static PrefSearchItem),
    CloseWindow,
    /// 主窗口 / 账号列表请求编辑指定账号（任务二：跳转前接入未保存确认）。
    EditAccount(u32),
    /// 主窗口 / 欢迎页请求新建账号（任务二：跳转前接入未保存确认）。
    NewAccount,
    PresetAccount(usize),
}

/// 侧栏分组（对齐 Linux 版 `账号` / `设置` 2 个分组）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NavGroup {
    Accounts,
    Settings,
}

impl NavGroup {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Accounts => tr("账号", "Accounts"),
            Self::Settings => tr("设置", "Settings"),
        }
    }
}

/// 偏好设置 22 个独立分页枚举（严格对齐 Linux 版两分组结构）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PrefTab {
    MailAccounts,
    Tags,
    Filters,
    SmartFolders,
    Senders,
    OpenPgp,
    CloudStorage,
    Translation,
    ContactsSources,
    General,
    Appearance,
    FocusMode,
    Sidebar,
    MessageList,
    Conversations,
    Reading,
    Composing,
    Privacy,
    Mcp,
    DateTime,
    System,
    Backup,
}

impl PrefTab {
    pub(crate) const ALL: &'static [Self] = &[
        Self::MailAccounts,
        Self::Tags,
        Self::Filters,
        Self::SmartFolders,
        Self::Senders,
        Self::OpenPgp,
        Self::CloudStorage,
        Self::Translation,
        Self::ContactsSources,
        Self::General,
        Self::Appearance,
        Self::FocusMode,
        Self::Sidebar,
        Self::MessageList,
        Self::Conversations,
        Self::Reading,
        Self::Composing,
        Self::Privacy,
        // Self::Mcp 暂时隐藏，待后续补齐标准 MCP 协议后再开放入口。
        Self::DateTime,
        Self::System,
        Self::Backup,
    ];

    pub(crate) fn group(self) -> NavGroup {
        match self {
            Self::MailAccounts
            | Self::Tags
            | Self::Filters
            | Self::SmartFolders
            | Self::Senders
            | Self::OpenPgp
            | Self::CloudStorage
            | Self::Translation
            | Self::ContactsSources => NavGroup::Accounts,
            _ => NavGroup::Settings,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::MailAccounts => tr("邮箱账号", "Mail Accounts"),
            Self::Tags => tr("标签", "Tags"),
            Self::Filters => tr("过滤器", "Filters"),
            Self::SmartFolders => tr("智能文件夹", "Smart Folders"),
            Self::Senders => tr("发件人", "Senders"),
            Self::OpenPgp => tr("OpenPGP 密钥", "OpenPGP Keys"),
            Self::CloudStorage => tr("云存储", "Cloud Storage"),
            Self::Translation => tr("翻译", "Translation"),
            Self::ContactsSources => tr("通讯录源", "Contacts Sources"),
            Self::General => tr("常规", "General"),
            Self::Appearance => tr("外观", "Appearance"),
            Self::FocusMode => tr("专注模式", "Focus Mode"),
            Self::Sidebar => tr("侧边栏", "Sidebar"),
            Self::MessageList => tr("邮件列表", "Message List"),
            Self::Conversations => tr("会话", "Conversations"),
            Self::Reading => tr("阅读", "Reading"),
            Self::Composing => tr("写信", "Composing"),
            Self::Privacy => tr("隐私", "Privacy"),
            Self::Mcp => tr("MCP 服务", "MCP Server"),
            Self::DateTime => tr("日期和时间", "Date & Time"),
            Self::System => tr("系统", "System"),
            Self::Backup => tr("备份", "Backup"),
        }
    }

    pub(crate) fn subtitle(self) -> &'static str {
        match self {
            Self::MailAccounts => tr(
                "添加与管理 IMAP / SMTP / Outlook OAuth2 邮箱账号",
                "Add and manage IMAP, SMTP, and Outlook OAuth2 mail accounts",
            ),
            Self::Tags => tr(
                "增删改自定义邮件标签、调色板颜色与快捷键 1..9 绑定",
                "Create, edit, and delete custom mail tags, colors, and 1..9 shortcuts",
            ),
            Self::Filters => tr(
                "创建自动化邮件过滤规则，并在现有缓存邮件上立即执行",
                "Create automated mail filter rules and apply them to cached messages",
            ),
            Self::SmartFolders => tr(
                "基于搜索表达式创建动态虚拟文件夹",
                "Create dynamic virtual folders from search expressions",
            ),
            Self::Senders => tr("管理发件人黑名单", "Manage blocked senders"),
            Self::OpenPgp => tr(
                "管理本地 OpenPGP 密钥信息与按邮箱绑定的签名/加密策略",
                "Manage local OpenPGP keys and per-address signing/encryption policies",
            ),
            Self::CloudStorage => tr(
                "配置超大附件自动转存网盘（支持 Nextcloud / WebDAV / Amazon S3 / Dropbox）",
                "Configure cloud storage for large attachments (Nextcloud / WebDAV / Amazon S3 / Dropbox)",
            ),
            Self::Translation => tr(
                "配置阅读器与写信器一键翻译引擎及目标语言",
                "Configure translation engine and target language for reader and composer",
            ),
            Self::ContactsSources => tr(
                "管理 CardDAV 远程通讯录同步源与自动收集发件人开关",
                "Manage CardDAV remote address books and automatic sender collection",
            ),
            Self::General => tr(
                "分页加载、自动同步、桌面通知与提示音",
                "Pagination, automatic sync, desktop notifications, and sounds",
            ),
            Self::Appearance => tr(
                "明暗模式、主题配色、界面文字缩放与阅读器工具栏",
                "Color scheme, theme palette, UI text scale, and reader toolbar",
            ),
            Self::FocusMode => tr(
                "沉浸阅读时自动调整边栏、列表、简化视图及工具栏",
                "Automatically adjust sidebar, list, reading view, and toolbar in Focus Mode",
            ),
            Self::Sidebar => tr(
                "控制导航区段与统一文件夹入口的显示及折叠记忆",
                "Control navigation sections, unified folders, and collapse state",
            ),
            Self::MessageList => tr(
                "紧凑列表、头像、日期分组及搜索 / 批量操作栏位置",
                "Compact rows, avatars, date groups, and search/bulk bar placement",
            ),
            Self::Conversations => tr(
                "对话线程排序方向、自动折叠策略与卡片附件",
                "Thread sort order, automatic collapsing, and card attachments",
            ),
            Self::Reading => tr(
                "自动标为已读时机、阅读器布局位置、信纸主题与顶栏开关",
                "Mark-as-read delay, reader layout, message theme, and header toggles",
            ),
            Self::Composing => tr(
                "默认发件人、签名位置、撤销发送秒数、回复头与附件检测",
                "Default sender, signature placement, undo send delay, reply headers, and attachment checks",
            ),
            Self::Privacy => tr(
                "应用锁屏密码、远程图片拦截、链接隐私、头像与已读回执",
                "App lock passcode, remote images, link privacy, avatars, and read receipts",
            ),
            Self::Mcp => tr(
                "管理本地 MCP Server 开关、命名管道路径与 AI 工具权限",
                "Manage local MCP Server, named pipe path, and AI tool permissions",
            ),
            Self::DateTime => tr(
                "统一配置日期年月顺序与 12 / 24 小时时间格式",
                "Configure date format order and 12/24-hour clock style",
            ),
            Self::System => tr(
                "查看本地配置/缓存根目录、清理缓存与版本引擎信息",
                "Inspect config/cache paths, clear caches, and view version info",
            ),
            Self::Backup => tr(
                "导出或导入便携 TOML 配置备份，以及管理本机 Mbox / Maildir 邮件归档",
                "Export/import portable TOML backups and manage Mbox/Maildir archives",
            ),
        }
    }

    pub(crate) fn icon(self) -> IconName {
        match self {
            Self::MailAccounts => IconName::CircleUser,
            Self::Tags => IconName::Tag,
            Self::Filters => IconName::ListFilter,
            Self::SmartFolders => IconName::Folder,
            Self::Senders => IconName::Users,
            Self::OpenPgp => IconName::Shield,
            Self::CloudStorage => IconName::Upload,
            Self::Translation => IconName::Globe,
            Self::ContactsSources => IconName::BookOpen,
            Self::General => IconName::Settings,
            Self::Appearance => IconName::Palette,
            Self::FocusMode => IconName::Eye,
            Self::Sidebar => IconName::PanelLeft,
            Self::MessageList => IconName::List,
            Self::Conversations => IconName::BookText,
            Self::Reading => IconName::MailOpen,
            Self::Composing => IconName::Pencil,
            Self::Privacy => IconName::Ban,
            Self::Mcp => IconName::Bot,
            Self::DateTime => IconName::AlarmClock,
            Self::System => IconName::HardDrive,
            Self::Backup => IconName::Archive,
        }
    }
}

/// 根据当前设置窗口总宽度计算左导航栏宽度（27% 并钳制到 `[180.0, 250.0]`，对齐 Linux 版 `27% 180..=250`）。
pub(crate) fn compute_sidebar_width(window_width: f32) -> f32 {
    (window_width * 0.27).clamp(180.0, 250.0)
}

/// 纯函数：判断指定设置分页是否存在未保存的显式表单改动（供 `SettingsWindow` 与单测共用）。
pub(crate) fn has_unsaved_changes_for_tab(
    tab: PrefTab,
    account_editor_dirty: bool,
    composing_dirty: bool,
    privacy_app_lock_dirty: bool,
) -> bool {
    match tab {
        PrefTab::MailAccounts => account_editor_dirty,
        PrefTab::Composing => composing_dirty,
        PrefTab::Privacy => privacy_app_lock_dirty,
        _ => false,
    }
}

/// 纯函数：在设置搜索结果列表内按方向键步进并循环高亮索引。
pub(crate) fn step_search_selection(current: usize, delta: isize, total: usize) -> usize {
    if total == 0 {
        return 0;
    }
    let current = current.min(total - 1) as isize;
    (current + delta).rem_euclid(total as isize) as usize
}

/// `Esc` (`CloseOverlay`) 分层关闭优先级动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EscOverlayAction {
    IgnoreWhileMailDirSwitching,
    CancelPendingMailDirSwitch,
    DismissConfirmRemoveInEditor,
    DismissPendingLeaveBanner,
    CloseSearch,
    CloseAppLockForm,
    LeaveAccountEditor,
    CollapseNarrowContent,
    CloseWindow,
}

/// 纯函数：裁决设置窗口 `Esc` 分层关闭优先级（二次确认条优先级高于侧栏搜索）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_esc_overlay_action(
    mail_dir_switching: bool,
    has_pending_mail_dir_switch: bool,
    confirm_remove_in_editor: bool,
    has_pending_leave_action: bool,
    search_open: bool,
    app_lock_form_closable: bool,
    in_account_editor: bool,
    narrow_show_content: bool,
) -> EscOverlayAction {
    if mail_dir_switching {
        EscOverlayAction::IgnoreWhileMailDirSwitching
    } else if has_pending_mail_dir_switch {
        EscOverlayAction::CancelPendingMailDirSwitch
    } else if confirm_remove_in_editor {
        EscOverlayAction::DismissConfirmRemoveInEditor
    } else if has_pending_leave_action {
        EscOverlayAction::DismissPendingLeaveBanner
    } else if search_open {
        EscOverlayAction::CloseSearch
    } else if app_lock_form_closable {
        EscOverlayAction::CloseAppLockForm
    } else if in_account_editor {
        EscOverlayAction::LeaveAccountEditor
    } else if narrow_show_content {
        EscOverlayAction::CollapseNarrowContent
    } else {
        EscOverlayAction::CloseWindow
    }
}

pub(crate) struct SettingsWindowLaunch {
    pub(crate) initial_prefs: AppPreferences,
    pub(crate) initial_tab: PrefTab,
    pub(crate) edit_account: Option<AccountConfig>,
    pub(crate) preset_idx: Option<usize>,
    pub(crate) open_account_editor: bool,
}

/// 独立偏好设置窗口主视图（单实例、非模态，持有子窗口级输入控件并双向订阅 `HylkiApp`）。
pub(crate) struct SettingsWindow {
    pub(crate) focus_handle: FocusHandle,
    pub(crate) app: Entity<HylkiApp>,
    pub(crate) window_handle: AnyWindowHandle,
    pub(crate) active_tab: PrefTab,
    pub(crate) narrow_show_content: bool,
    pub(crate) search_open: bool,
    pub(crate) search_query: String,
    pub(crate) search_selected_idx: usize,
    pub(crate) search_input: Entity<InputState>,
    pub(crate) highlighted_row_id: Option<&'static str>,
    pub(crate) highlight_token: u64,
    pub(crate) file_dialog_open: bool,
    pub(crate) accounts_panel: Option<Entity<AccountsPanel>>,
    pub(crate) pending_leave_action: Option<EditorLeaveAction>,
    pub(crate) after_save_action: Option<EditorLeaveAction>,
    pub(crate) tabs: PreferencesTabStates,
    pub(crate) sidebar_scroll: ScrollHandle,
    pub(crate) content_scroll: ScrollHandle,
    last_rem_scale: u32,
    last_app_snapshot: SettingsAppSnapshot,
}

impl SettingsWindow {
    pub(crate) fn new(
        app: Entity<HylkiApp>,
        launch: SettingsWindowLaunch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let SettingsWindowLaunch {
            initial_prefs,
            initial_tab,
            edit_account,
            preset_idx,
            open_account_editor,
        } = launch;
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);
        let initial_scale = config::clamp_ui_text_scale(initial_prefs.ui_text_scale_percent);
        window.set_rem_size(px(16.0 * initial_scale as f32 / 100.0));
        let window_handle = window.window_handle();

        // 任务二：Alt+F4 / 系统关闭与窗口关闭按钮走同一套离开确认——账号编辑
        // 页有未保存改动时先拦截并弹「保存 / 放弃 / 继续编辑」确认条。
        let weak_self = cx.entity().downgrade();
        window.on_window_should_close(cx, move |_, cx| {
            weak_self
                .update(cx, |this, cx| {
                    if this.is_mail_dir_switching() {
                        false
                    } else if this.has_unsaved_changes_in_active_tab(cx) {
                        this.pending_leave_action = Some(EditorLeaveAction::CloseWindow);
                        this.set_confirm_remove_in_editor(false, cx);
                        cx.notify();
                        false
                    } else {
                        this.app.update(cx, |app, _| {
                            app.clear_settings_window_ref();
                        });
                        true
                    }
                })
                .unwrap_or(true)
        });

        // 仅当设置窗口关心的应用状态实际变化时才刷新本窗口，避免主窗口 200ms 倒计时等无关状态导致重绘。
        let last_app_snapshot = SettingsAppSnapshot::capture(app.read(cx));
        cx.observe(&app, |this, app, cx| {
            let next = SettingsAppSnapshot::capture(app.read(cx));
            if next != this.last_app_snapshot {
                let verify_finished =
                    this.last_app_snapshot.account_verifying && !next.account_verifying;
                if verify_finished {
                    if let Some((_, kind, msg, detail, _)) = next
                        .settings_toasts
                        .iter()
                        .find(|(k, kind, ..)| k == "account-verify" && *kind != ToastKind::Info)
                    {
                        let ok = *kind == ToastKind::Success;
                        let full_msg: SharedString = match detail {
                            Some(d) if !d.is_empty() => format!("{msg}（{d}）").into(),
                            _ => msg.clone(),
                        };
                        if let Some(panel) = &this.accounts_panel {
                            panel.update(cx, |panel, cx| {
                                panel.form.set_verify_result(ok, full_msg);
                                cx.notify();
                            });
                        }
                    }
                }
                this.last_app_snapshot = next;
                cx.notify();
            }
        })
        .detach();

        let mut avatar_rx = crate::ui::avatar::subscribe_avatar_updates();
        cx.spawn(async move |this, cx| {
            use futures::StreamExt as _;
            while avatar_rx.next().await.is_some() {
                cx.background_executor()
                    .timer(Duration::from_millis(60))
                    .await;
                while avatar_rx.try_recv().is_ok() {}
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        })
        .detach();

        let search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(tr(
                "搜索设置项，如 字体 / 托盘 / 签名...",
                "Search settings, e.g. font / tray / signature...",
            ))
        });
        cx.subscribe_in(
            &search_input,
            window,
            |this, input, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    this.search_query = input.read(cx).value().to_string();
                    this.search_selected_idx = 0;
                    cx.notify();
                }
                InputEvent::PressEnter { .. }
                    if this.search_open && !this.search_query.trim().is_empty() =>
                {
                    let hits = filter_search_items(&this.search_query);
                    if let Some(&item) = hits.get(this.search_selected_idx).or_else(|| hits.first())
                    {
                        this.activate_search_hit(item, window, cx);
                    }
                }
                _ => {}
            },
        )
        .detach();

        let editor_open = initial_tab == PrefTab::MailAccounts && open_account_editor;
        let narrow_show_content = editor_open || edit_account.is_some() || preset_idx.is_some();
        let accounts_panel = if initial_tab == PrefTab::MailAccounts
            || open_account_editor
            || edit_account.is_some()
            || preset_idx.is_some()
        {
            Some(Self::build_accounts_panel(
                app.clone(),
                edit_account.as_ref(),
                preset_idx,
                editor_open,
                window,
                cx,
            ))
        } else {
            None
        };

        Self {
            focus_handle,
            app,
            window_handle,
            active_tab: initial_tab,
            narrow_show_content,
            search_open: false,
            search_query: String::new(),
            search_selected_idx: 0,
            search_input,
            highlighted_row_id: None,
            highlight_token: 0,
            file_dialog_open: false,
            accounts_panel,
            pending_leave_action: None,
            after_save_action: None,
            tabs: PreferencesTabStates::default(),
            sidebar_scroll: ScrollHandle::new(),
            content_scroll: ScrollHandle::new(),
            last_rem_scale: initial_scale,
            last_app_snapshot,
        }
    }

    fn account_panel_callbacks(
        cx: &Context<Self>,
    ) -> (accounts::NewAccountCallback, accounts::EditAccountCallback) {
        let weak_new = cx.entity().downgrade();
        let weak_edit = weak_new.clone();
        let on_new: accounts::NewAccountCallback = Rc::new(move |window, cx| {
            let _ = weak_new.update(cx, |win, cx| {
                win.open_new_account_editor(window, cx);
            });
        });
        let on_edit: accounts::EditAccountCallback = Rc::new(move |account_id, window, cx| {
            let _ = weak_edit.update(cx, |win, cx| {
                if let Some(cfg) = win
                    .app
                    .read(cx)
                    .accounts
                    .iter()
                    .find(|a| a.id == account_id)
                    .cloned()
                {
                    win.open_edit_account_editor(&cfg, window, cx);
                }
            });
        });
        (on_new, on_edit)
    }

    fn build_accounts_panel(
        app: Entity<HylkiApp>,
        edit_account: Option<&AccountConfig>,
        preset_idx: Option<usize>,
        editor_open: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<AccountsPanel> {
        let (on_new, on_edit) = Self::account_panel_callbacks(cx);
        let panel = cx.new(|cx| {
            AccountsPanel::new(
                app,
                edit_account,
                preset_idx,
                editor_open,
                on_new,
                on_edit,
                window,
                cx,
            )
        });
        cx.observe(&panel, |_, _, cx| cx.notify()).detach();
        panel
    }

    fn ensure_accounts_panel(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<AccountsPanel> {
        if let Some(panel) = &self.accounts_panel {
            return panel.clone();
        }
        let panel = Self::build_accounts_panel(self.app.clone(), None, None, false, window, cx);
        self.accounts_panel = Some(panel.clone());
        panel
    }

    pub(crate) fn push_toast(
        &mut self,
        key: &str,
        kind: ToastKind,
        message: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        self.push_toast_detailed(key, kind, message, None, None, cx);
    }

    pub(crate) fn push_feedback_toast(
        &mut self,
        key: &str,
        ok: bool,
        message: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        let kind = if ok {
            ToastKind::Success
        } else {
            ToastKind::Error
        };
        self.push_toast(key, kind, message, cx);
    }

    pub(crate) fn push_toast_detailed(
        &mut self,
        key: &str,
        kind: ToastKind,
        message: impl Into<SharedString>,
        detail: Option<SharedString>,
        action: Option<ToastAction>,
        cx: &mut Context<Self>,
    ) {
        let message: SharedString = message.into();
        self.app.update(cx, |app, cx| {
            app.push_settings_toast_detailed(key, kind, message, detail, action, cx);
        });
        cx.notify();
    }

    pub(crate) fn dismiss_toast(&mut self, key: &str, cx: &mut Context<Self>) {
        self.app.update(cx, |app, cx| {
            app.dismiss_settings_toast(key, cx);
        });
        cx.notify();
    }

    fn is_account_editor_open(&self, cx: &App) -> bool {
        self.accounts_panel
            .as_ref()
            .is_some_and(|panel| panel.read(cx).editor_open)
    }

    fn editing_account_id(&self, cx: &App) -> Option<u32> {
        self.accounts_panel
            .as_ref()
            .and_then(|panel| panel.read(cx).form.editing_account_id)
    }

    fn is_confirm_remove_in_editor(&self, cx: &App) -> bool {
        self.accounts_panel
            .as_ref()
            .is_some_and(|panel| panel.read(cx).confirm_remove_in_editor)
    }

    fn set_confirm_remove_in_editor(&mut self, value: bool, cx: &mut Context<Self>) {
        if let Some(panel) = &self.accounts_panel {
            panel.update(cx, |panel, cx| {
                panel.confirm_remove_in_editor = value;
                cx.notify();
            });
        }
    }

    fn is_mail_dir_switching(&self) -> bool {
        self.tabs
            .system_ref()
            .is_some_and(|sys| sys.mail_dir_switching)
    }

    fn has_pending_mail_dir_switch(&self) -> bool {
        self.tabs
            .system_ref()
            .is_some_and(|sys| sys.pending_mail_dir_switch.is_some())
    }

    fn is_app_lock_form_closable(&self) -> bool {
        self.tabs
            .privacy
            .as_ref()
            .is_some_and(|p| p.form_mode != AppLockFormMode::Closed && !p.busy)
    }

    fn is_account_editor_dirty(&self, cx: &Context<Self>) -> bool {
        self.active_tab == PrefTab::MailAccounts
            && self.accounts_panel.as_ref().is_some_and(|panel| {
                let p = panel.read(cx);
                p.editor_open && p.is_dirty(cx)
            })
    }

    fn is_privacy_app_lock_dirty(&self, cx: &App) -> bool {
        self.active_tab == PrefTab::Privacy
            && self.tabs.privacy.as_ref().is_some_and(|p| {
                p.form_mode != AppLockFormMode::Closed
                    && (!p.current_input.read(cx).value().is_empty()
                        || !p.new_input.read(cx).value().is_empty()
                        || !p.confirm_input.read(cx).value().is_empty())
            })
    }

    pub(crate) fn has_unsaved_changes_in_active_tab(&self, cx: &Context<Self>) -> bool {
        has_unsaved_changes_for_tab(
            self.active_tab,
            self.is_account_editor_dirty(cx),
            self.composing_is_dirty(cx),
            self.is_privacy_app_lock_dirty(cx),
        )
    }

    pub(crate) fn open_new_account_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.active_tab = PrefTab::MailAccounts;
        self.narrow_show_content = true;
        self.pending_leave_action = None;
        self.after_save_action = None;
        let panel = self.ensure_accounts_panel(window, cx);
        panel.update(cx, |panel, cx| {
            panel.editor_open = true;
            panel.confirm_remove_in_editor = false;
            panel.form.load_account(None, window, cx);
            cx.notify();
        });
        cx.notify();
    }

    pub(crate) fn open_edit_account_editor(
        &mut self,
        cfg: &AccountConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.active_tab = PrefTab::MailAccounts;
        self.narrow_show_content = true;
        self.pending_leave_action = None;
        self.after_save_action = None;
        let cfg = cfg.clone();
        let panel = self.ensure_accounts_panel(window, cx);
        panel.update(cx, |panel, cx| {
            panel.editor_open = true;
            panel.confirm_remove_in_editor = false;
            panel.form.load_account(Some(&cfg), window, cx);
            cx.notify();
        });
        cx.notify();
    }

    pub(crate) fn open_preset_account_editor(
        &mut self,
        provider_idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.active_tab = PrefTab::MailAccounts;
        self.narrow_show_content = true;
        self.pending_leave_action = None;
        self.after_save_action = None;
        let panel = self.ensure_accounts_panel(window, cx);
        panel.update(cx, |panel, cx| {
            panel.editor_open = true;
            panel.confirm_remove_in_editor = false;
            panel.form.apply_provider_for_new(provider_idx, window, cx);
            cx.notify();
        });
        cx.notify();
    }

    pub(crate) fn request_leave_editor(
        &mut self,
        action: EditorLeaveAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.has_unsaved_changes_in_active_tab(cx) {
            self.pending_leave_action = Some(action);
            self.set_confirm_remove_in_editor(false, cx);
            cx.notify();
        } else {
            self.execute_leave_action(action, window, cx);
        }
    }

    /// 主窗口 / 账号列表请求编辑指定账号（任务二）：表单有未保存改动时先弹
    /// 「保存 / 放弃 / 继续编辑」确认，保存成功后再执行跳转。
    pub(crate) fn request_edit_account_editor(
        &mut self,
        account_id: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.request_leave_editor(EditorLeaveAction::EditAccount(account_id), window, cx);
    }

    /// 主窗口 / 欢迎页请求新建账号（任务二）：同样接入未保存确认。
    pub(crate) fn request_new_account_editor(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.request_leave_editor(EditorLeaveAction::NewAccount, window, cx);
    }

    pub(crate) fn request_preset_account_editor(
        &mut self,
        provider_idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.request_leave_editor(EditorLeaveAction::PresetAccount(provider_idx), window, cx);
    }

    fn reset_transient_tab_state_on_switch(
        &mut self,
        _tab: PrefTab,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        if let Some(sys) = self.tabs.system.as_mut() {
            sys.confirm_clear_cache = false;
            if !sys.mail_dir_switching {
                sys.pending_mail_dir_switch = None;
                sys.current_mail_dir_importable.clear();
            }
        }
        // 系统页存储占用统计在每次进入时重新计算。
        self.invalidate_storage_summary();
        if let Some(backup) = self.tabs.backup.as_mut() {
            if !backup.importing_mbox && !backup.exporting_archive {
                backup.archive_loaded = false;
                backup.archive_loading = false;
            }
        }
    }

    fn execute_leave_action(
        &mut self,
        action: EditorLeaveAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_leave_action = None;
        self.set_confirm_remove_in_editor(false, cx);
        match action {
            EditorLeaveAction::BackToAccountList => {
                self.after_save_action = None;
                if let Some(panel) = &self.accounts_panel {
                    panel.update(cx, |panel, cx| {
                        panel.editor_open = false;
                        panel.confirm_remove_in_editor = false;
                        panel.form.load_account(None, window, cx);
                        cx.notify();
                    });
                }
                cx.notify();
            }
            EditorLeaveAction::SwitchTab(tab) => {
                self.after_save_action = None;
                if let Some(panel) = &self.accounts_panel {
                    panel.update(cx, |panel, cx| {
                        panel.editor_open = false;
                        panel.confirm_remove_in_editor = false;
                        cx.notify();
                    });
                }
                self.active_tab = tab;
                self.narrow_show_content = true;
                self.content_scroll.set_offset(Point::default());
                self.reset_transient_tab_state_on_switch(tab, window, cx);
                cx.notify();
            }
            EditorLeaveAction::ActivateSearchHit(item) => {
                self.after_save_action = None;
                if let Some(panel) = &self.accounts_panel {
                    panel.update(cx, |panel, cx| {
                        panel.editor_open = false;
                        panel.confirm_remove_in_editor = false;
                        cx.notify();
                    });
                }
                self.apply_search_hit_immediate(item, window, cx);
            }
            EditorLeaveAction::CloseWindow => {
                self.after_save_action = None;
                if let Some(panel) = &self.accounts_panel {
                    panel.update(cx, |panel, _| {
                        panel.editor_open = false;
                        panel.confirm_remove_in_editor = false;
                    });
                }
                self.force_close_window(window, cx);
            }
            EditorLeaveAction::EditAccount(account_id) => {
                let cfg = self
                    .app
                    .read(cx)
                    .accounts
                    .iter()
                    .find(|a| a.id == account_id)
                    .cloned();
                if let Some(cfg) = cfg {
                    self.open_edit_account_editor(&cfg, window, cx);
                } else {
                    // 账号已被移除等罕见竞态：保留当前界面。
                    cx.notify();
                }
            }
            EditorLeaveAction::NewAccount => {
                self.open_new_account_editor(window, cx);
            }
            EditorLeaveAction::PresetAccount(provider_idx) => {
                self.open_preset_account_editor(provider_idx, window, cx);
            }
        }
    }

    pub(crate) fn commit_account_editor_save(
        &mut self,
        after_action: Option<EditorLeaveAction>,
        cx: &mut Context<Self>,
    ) {
        let Some(panel) = self.accounts_panel.clone() else {
            return;
        };
        let app_entity = self.app.clone();
        let res = panel.update(cx, |panel, cx| panel.form.submit_save(&app_entity, cx));
        match res {
            Ok(true) => {
                self.pending_leave_action = None;
                self.after_save_action = after_action;
                cx.notify();
            }
            Ok(false) => {}
            Err(msg) => {
                self.pending_leave_action = None;
                self.after_save_action = None;
                self.push_feedback_toast("account-form-validation", false, msg, cx);
            }
        }
    }

    pub(crate) fn on_account_saved(
        &mut self,
        account: &AccountConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_leave_action = None;
        let account_clone = account.clone();
        if let Some(panel) = &self.accounts_panel {
            panel.update(cx, |panel, cx| {
                panel.confirm_remove_in_editor = false;
                panel.form.load_account(Some(&account_clone), window, cx);
                cx.notify();
            });
        }
        if self.active_tab == PrefTab::MailAccounts && self.is_account_editor_open(cx) {
            let next = self
                .after_save_action
                .take()
                .unwrap_or(EditorLeaveAction::BackToAccountList);
            self.execute_leave_action(next, window, cx);
        } else {
            self.after_save_action = None;
            cx.notify();
        }
    }

    pub(crate) fn on_account_deleted(
        &mut self,
        account_id: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let should_back = self.accounts_panel.as_ref().is_some_and(|panel| {
            let p = panel.read(cx);
            p.editor_open && p.form.editing_account_id == Some(account_id)
        });
        if should_back {
            self.after_save_action = None;
            self.execute_leave_action(EditorLeaveAction::BackToAccountList, window, cx);
        } else {
            cx.notify();
        }
    }

    pub(crate) fn on_account_save_failed(&mut self, cx: &mut Context<Self>) {
        self.after_save_action = None;
        cx.notify();
    }

    pub(crate) fn select_tab(&mut self, tab: PrefTab, window: &mut Window, cx: &mut Context<Self>) {
        if self.has_unsaved_changes_in_active_tab(cx) {
            self.request_leave_editor(EditorLeaveAction::SwitchTab(tab), window, cx);
            return;
        }
        self.execute_leave_action(EditorLeaveAction::SwitchTab(tab), window, cx);
    }

    pub(crate) fn open_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_open = true;
        self.search_selected_idx = 0;
        if window.viewport_size().width.as_f32() <= NARROW_BREAKPOINT {
            self.narrow_show_content = false;
        }
        self.search_input
            .update(cx, |state, cx| state.focus(window, cx));
        cx.notify();
    }

    pub(crate) fn close_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_open = false;
        self.search_query.clear();
        self.search_selected_idx = 0;
        self.search_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    fn move_search_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let total = filter_search_items(&self.search_query).len();
        self.search_selected_idx = step_search_selection(self.search_selected_idx, delta, total);
        cx.notify();
    }

    pub(crate) fn activate_search_hit(
        &mut self,
        item: &'static PrefSearchItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.request_leave_editor(EditorLeaveAction::ActivateSearchHit(item), window, cx);
    }

    fn apply_search_hit_immediate(
        &mut self,
        item: &PrefSearchItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab_changed = self.active_tab != item.tab;
        self.active_tab = item.tab;
        if tab_changed {
            self.content_scroll.set_offset(Point::default());
            self.reset_transient_tab_state_on_switch(item.tab, window, cx);
        }
        if item.tab == PrefTab::System {
            self.invalidate_storage_summary();
        }
        self.narrow_show_content = true;
        self.highlighted_row_id = Some(item.row_id);
        // 切换 Tab 后请求滚动：下一次渲染把锚点挂到高亮行，记录行位置后滚进视口。
        widgets::request_search_scroll();
        self.highlight_token = self.highlight_token.wrapping_add(1);
        let token = self.highlight_token;
        self.close_search(window, cx);
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(SEARCH_HIGHLIGHT_MS))
                .await;
            let _ = this.update(cx, |w, cx| {
                if w.highlight_token == token {
                    w.highlighted_row_id = None;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn force_close_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.app.update(cx, |app, _| {
            app.clear_settings_window_ref();
        });
        window.remove_window();
    }

    fn close_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_mail_dir_switching() {
            return;
        }
        self.request_leave_editor(EditorLeaveAction::CloseWindow, window, cx);
    }

    fn render_sidebar(
        &mut self,
        width: f32,
        narrow_only_sidebar: bool,
        p: &HylkiPalette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let results = if self.search_open && !self.search_query.trim().is_empty() {
            Some(filter_search_items(&self.search_query))
        } else {
            None
        };

        v_flex()
            .w(px(width))
            .h_full()
            .flex_shrink_0()
            .bg(p.sidebar)
            .when(!narrow_only_sidebar, |el| {
                el.border_r_1().border_color(p.border)
            })
            .child(
                h_flex()
                    .h(px(crate::ui::window_controls::HEADER_HEIGHT))
                    .px_3()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .border_b_1()
                    .border_color(p.border)
                    .child(
                        h_flex()
                            .flex_1()
                            .h_full()
                            .items_center()
                            .window_control_area(WindowControlArea::Drag)
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .child(tr("偏好设置", "Preferences")),
                            ),
                    )
                    .child(
                        Button::new("pref-search-toggle")
                            .ghost()
                            .compact()
                            .icon(if self.search_open {
                                IconName::Close
                            } else {
                                IconName::Search
                            })
                            .tooltip(tr("搜索设置 (Ctrl+F)", "Search settings (Ctrl+F)"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                if this.search_open {
                                    this.close_search(window, cx);
                                } else {
                                    this.open_search(window, cx);
                                }
                            })),
                    )
                    .when(narrow_only_sidebar, |el| {
                        el.child(self.render_window_controls(window, cx))
                    }),
            )
            .when(self.search_open, |el| {
                el.child(
                    div()
                        .px_2p5()
                        .py_2()
                        .border_b_1()
                        .border_color(p.border)
                        .child(Input::new(&self.search_input).cleanable(true)),
                )
            })
            .child(if let Some(hits) = results {
                self.render_search_results(hits, p, cx)
            } else {
                self.render_nav_groups(p, cx)
            })
            .into_any_element()
    }

    fn render_search_results(
        &mut self,
        hits: Vec<&'static PrefSearchItem>,
        p: &HylkiPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if hits.is_empty() {
            return v_flex()
                .flex_1()
                .min_h_0()
                .items_center()
                .justify_center()
                .p_4()
                .gap_1p5()
                .child(Icon::new(IconName::Search).small().text_color(p.text_muted))
                .child(
                    div()
                        .text_xs()
                        .text_color(p.text_muted)
                        .child(tr("未找到匹配的设置项", "No matching settings found")),
                )
                .into_any_element();
        }

        let selected_idx = self.search_selected_idx.min(hits.len().saturating_sub(1));
        let mut list = v_flex()
            .id("pref-search-results")
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .p_2()
            .gap_1();
        for (idx, item) in hits.into_iter().enumerate() {
            let selected = idx == selected_idx;
            list = list.child(
                v_flex()
                    .id(("pref-hit", idx))
                    .w_full()
                    .px_2p5()
                    .py_2()
                    .gap_0p5()
                    .rounded(px(8.0))
                    .cursor_pointer()
                    .when(selected, |el| el.bg(p.accent_soft()))
                    .when(!selected, |el| el.hover(|s| s.bg(p.surface)))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.activate_search_hit(item, window, cx);
                    }))
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text)
                            .truncate()
                            .child(SharedString::from(item.title)),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1()
                            .child(Icon::new(item.tab.icon()).xsmall().text_color(p.text_muted))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.text_muted)
                                    .truncate()
                                    .child(SharedString::from(item.tab.label())),
                            ),
                    ),
            );
        }
        list.into_any_element()
    }

    fn render_nav_groups(&mut self, p: &HylkiPalette, cx: &mut Context<Self>) -> AnyElement {
        let mut list = v_flex()
            .id("pref-nav-scroll")
            .track_scroll(&self.sidebar_scroll)
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .px_2()
            .py_2p5()
            .gap_3();

        for (group_idx, group) in [NavGroup::Accounts, NavGroup::Settings]
            .into_iter()
            .enumerate()
        {
            if group_idx > 0 {
                list = list.child(div().w_full().h(px(1.0)).bg(p.border.opacity(0.6)));
            }
            let mut section = v_flex().w_full().gap_0p5().child(
                div()
                    .px_2p5()
                    .pb_1()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.text_muted)
                    .child(SharedString::from(group.label())),
            );
            for &tab in PrefTab::ALL.iter().filter(|t| t.group() == group) {
                let active = self.active_tab == tab;
                let bg = if active { p.accent_soft() } else { p.sidebar };
                let fg = if active { p.accent } else { p.text };
                section = section.child(
                    h_flex()
                        .id(SharedString::from(format!("nav-tab-{tab:?}")))
                        .min_h(px(34.0))
                        .py_1()
                        .px_2p5()
                        .gap_2()
                        .rounded(px(8.0))
                        .items_center()
                        .bg(bg)
                        .text_color(fg)
                        .cursor_pointer()
                        .when(!active, |el| el.hover(|s| s.bg(p.surface)))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.select_tab(tab, window, cx);
                        }))
                        .child(Icon::new(tab.icon()).xsmall().text_color(if active {
                            p.accent
                        } else {
                            p.text_muted
                        }))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(if active {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::MEDIUM
                                })
                                .truncate()
                                .child(SharedString::from(tab.label())),
                        ),
                );
            }
            list = list.child(section);
        }

        list.into_any_element()
    }

    fn render_window_controls(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let is_maximized = window.is_maximized();
        h_flex()
            .items_center()
            .gap_0p5()
            .child(
                Button::new("pref-win-min")
                    .ghost()
                    .compact()
                    .icon(IconName::Minus)
                    .tooltip(tr("最小化", "Minimize"))
                    .on_click(|_, window, _| window.minimize_window()),
            )
            .child(
                div().window_control_area(WindowControlArea::Max).child(
                    Button::new("pref-win-max")
                        .ghost()
                        .compact()
                        .icon(if is_maximized {
                            IconName::Minimize2
                        } else {
                            IconName::Maximize
                        })
                        .tooltip(if is_maximized {
                            tr("还原", "Restore")
                        } else {
                            tr("最大化", "Maximize")
                        }),
                ),
            )
            .child(
                Button::new("pref-win-close")
                    .ghost()
                    .compact()
                    .icon(IconName::Close)
                    .tooltip(tr(
                        "关闭设置 (Esc / Ctrl+W)",
                        "Close Settings (Esc / Ctrl+W)",
                    ))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.close_window(window, cx);
                    })),
            )
            .into_any_element()
    }

    fn render_unsaved_banner(&self, p: &HylkiPalette, cx: &mut Context<Self>) -> AnyElement {
        let Some(action) = self.pending_leave_action else {
            return div().into_any_element();
        };
        let active_tab = self.active_tab;
        let demo_mode = self.app.read(cx).demo_mode;
        let is_saving = self.app.read(cx).account_saving;
        let (title, subtitle) = match active_tab {
            PrefTab::Composing => (
                tr(
                    "当前写信设置存在未保存的更改",
                    "Unsaved changes in Composing settings",
                ),
                tr(
                    "是否保存已修改的回复头或附件检测关键词后再离开？",
                    "Save modified reply headers or attachment keywords before leaving?",
                ),
            ),
            PrefTab::Privacy => (
                tr(
                    "应用锁屏密码表单存在未保存的输入",
                    "Unsaved input in App Lock passcode form",
                ),
                tr(
                    "是否先提交或放弃当前密码表单后再离开？",
                    "Submit or discard the passcode form before leaving?",
                ),
            ),
            _ => (
                tr("当前账号有未保存的更改", "Unsaved changes for this account"),
                tr(
                    "是否保存更改后再离开编辑页面？",
                    "Save changes before leaving the editor?",
                ),
            ),
        };
        let can_save_here = active_tab != PrefTab::MailAccounts || !demo_mode;
        h_flex()
            .w_full()
            .px_6()
            .py_2p5()
            .gap_3()
            .flex_wrap()
            .items_center()
            .justify_between()
            .bg(p.accent_soft())
            .border_b_1()
            .border_color(p.accent.opacity(0.4))
            .child(
                v_flex()
                    .flex_1()
                    .min_w(px(180.0))
                    .gap_0p5()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text)
                            .child(title),
                    )
                    .child(div().text_xs().text_color(p.text_muted).child(subtitle)),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .flex_shrink_0()
                    .child(
                        Button::new("acct-leave-cancel")
                            .outline()
                            .compact()
                            .flex_shrink_0()
                            .label(tr("取消", "Cancel"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.pending_leave_action = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("acct-leave-discard")
                            .danger()
                            .compact()
                            .flex_shrink_0()
                            .label(tr("放弃更改", "Discard"))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                match this.active_tab {
                                    PrefTab::Composing => {
                                        this.tabs.composing = None;
                                    }
                                    PrefTab::Privacy => {
                                        this.close_app_lock_form(Some(window), cx);
                                    }
                                    _ => {}
                                }
                                this.execute_leave_action(action, window, cx);
                            })),
                    )
                    .when(can_save_here, |el| {
                        let save_disabled = active_tab == PrefTab::MailAccounts && is_saving;
                        let save_label = if save_disabled {
                            tr("保存中…", "Saving…")
                        } else {
                            tr("保存", "Save")
                        };
                        el.child(
                            Button::new("acct-leave-save")
                                .primary()
                                .compact()
                                .flex_shrink_0()
                                .disabled(save_disabled)
                                .label(save_label)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    match this.active_tab {
                                        PrefTab::Composing => {
                                            this.apply_pending_composing_inputs(cx);
                                            this.execute_leave_action(action, window, cx);
                                        }
                                        PrefTab::Privacy => {
                                            this.pending_leave_action = None;
                                            this.submit_app_lock_form(cx);
                                            cx.notify();
                                        }
                                        _ => {
                                            this.commit_account_editor_save(Some(action), cx);
                                        }
                                    }
                                })),
                        )
                    }),
            )
            .into_any_element()
    }

    fn render_remove_account_confirm_banner(
        &self,
        p: &HylkiPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(acc_id) = self.editing_account_id(cx) else {
            return div().into_any_element();
        };
        h_flex()
            .w_full()
            .px_6()
            .py_2p5()
            .gap_3()
            .flex_wrap()
            .items_center()
            .justify_between()
            .bg(p.danger.opacity(0.10))
            .border_b_1()
            .border_color(p.danger.opacity(0.5))
            .child(
                v_flex()
                    .flex_1()
                    .min_w(px(180.0))
                    .gap_0p5()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.danger)
                            .child(tr("确定移除此邮箱账号？", "Remove this mail account?")),
                    )
                    .child(div().text_xs().text_color(p.text_muted).child(tr(
                        "将删除本地邮件缓存、配置与凭据管理器中的密钥。",
                        "Local mail cache, settings, and stored credentials will be removed.",
                    ))),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .flex_shrink_0()
                    .child(
                        Button::new("acct-remove-cancel")
                            .outline()
                            .compact()
                            .flex_shrink_0()
                            .label(tr("取消", "Cancel"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.set_confirm_remove_in_editor(false, cx);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("acct-remove-confirm")
                            .danger()
                            .compact()
                            .flex_shrink_0()
                            .icon(IconName::Trash)
                            .label(tr("确认移除", "Remove"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.set_confirm_remove_in_editor(false, cx);
                                this.app.update(cx, |app, cx| {
                                    app.delete_account(acc_id, cx);
                                });
                                cx.notify();
                            })),
                    ),
            )
            .into_any_element()
    }

    fn render_content_header(
        &mut self,
        narrow: bool,
        p: &HylkiPalette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let in_editor = self.active_tab == PrefTab::MailAccounts && self.is_account_editor_open(cx);
        let editing_id = self.editing_account_id(cx);
        let demo_mode = self.app.read(cx).demo_mode;
        let can_remove = in_editor && editing_id.is_some() && !demo_mode;
        let can_save = in_editor && !demo_mode;
        let header_title: SharedString = if in_editor {
            if editing_id.is_some() {
                tr("编辑账号", "Edit Account").into()
            } else {
                tr("添加账号", "Add Account").into()
            }
        } else {
            SharedString::from(self.active_tab.label())
        };

        h_flex()
            .h(px(crate::ui::window_controls::HEADER_HEIGHT))
            .w_full()
            .px_4()
            .items_center()
            .justify_between()
            .gap_2()
            .border_b_1()
            .border_color(p.border)
            .bg(p.canvas)
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .items_center()
                    .gap_2()
                    .when(in_editor, |el| {
                        el.child(
                            Button::new("acct-editor-back")
                                .ghost()
                                .compact()
                                .icon(IconName::ArrowLeft)
                                .label(tr("返回", "Back"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.request_leave_editor(
                                        EditorLeaveAction::BackToAccountList,
                                        window,
                                        cx,
                                    );
                                })),
                        )
                    })
                    .when(!in_editor && narrow && self.narrow_show_content, |el| {
                        el.child(
                            Button::new("pref-narrow-back")
                                .ghost()
                                .compact()
                                .icon(IconName::ArrowLeft)
                                .label(tr("返回", "Back"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.narrow_show_content = false;
                                    cx.notify();
                                })),
                        )
                    })
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .items_center()
                            .window_control_area(WindowControlArea::Drag)
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .truncate()
                                    .child(header_title),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .items_center()
                    .gap_1p5()
                    .when(can_remove, |el| {
                        el.child(
                            Button::new("acct-editor-remove")
                                .danger()
                                .compact()
                                .icon(IconName::Trash)
                                .label(tr("移除", "Remove"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let next = !this.is_confirm_remove_in_editor(cx);
                                    this.set_confirm_remove_in_editor(next, cx);
                                    this.pending_leave_action = None;
                                    cx.notify();
                                })),
                        )
                    })
                    .when(can_save, |el| {
                        let is_saving = self.app.read(cx).account_saving;
                        el.child(
                            Button::new("acct-editor-save")
                                .primary()
                                .compact()
                                .disabled(is_saving)
                                .label(if is_saving {
                                    tr("保存中…", "Saving…")
                                } else {
                                    tr("保存", "Save")
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.commit_account_editor_save(
                                        Some(EditorLeaveAction::BackToAccountList),
                                        cx,
                                    );
                                })),
                        )
                    })
                    .child(self.render_window_controls(window, cx)),
            )
            .into_any_element()
    }
}

impl Render for SettingsWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let scale_percent =
            config::clamp_ui_text_scale(self.app.read(cx).prefs.ui_text_scale_percent);
        if self.last_rem_scale != scale_percent {
            window.set_rem_size(px(16.0 * scale_percent as f32 / 100.0));
            self.last_rem_scale = scale_percent;
        }
        let p = theme::current(cx);

        let viewport_w = window.viewport_size().width.as_f32().max(400.0);
        let narrow = viewport_w <= NARROW_BREAKPOINT;
        let show_sidebar = !narrow || !self.narrow_show_content;
        let show_content = !narrow || self.narrow_show_content;
        let sidebar_w = if narrow {
            viewport_w
        } else {
            compute_sidebar_width(viewport_w)
        };

        let header = self.render_content_header(narrow, &p, window, cx);
        let show_tab_subtitle = self.active_tab != PrefTab::MailAccounts;
        let show_unsaved_banner =
            self.pending_leave_action.is_some() && self.has_unsaved_changes_in_active_tab(cx);
        let unsaved_banner = if show_unsaved_banner {
            Some(self.render_unsaved_banner(&p, cx))
        } else {
            None
        };
        let show_remove_confirm = !show_unsaved_banner
            && self.active_tab == PrefTab::MailAccounts
            && self.is_account_editor_open(cx)
            && self.is_confirm_remove_in_editor(cx);
        let remove_confirm_banner = if show_remove_confirm {
            Some(self.render_remove_account_confirm_banner(&p, cx))
        } else {
            None
        };
        let content_area: AnyElement = if self.active_tab == PrefTab::MailAccounts {
            // 账号页不经 `render_tab`（行无统一高亮机制）：丢弃搜索滚动请求，避免悬挂到下次渲染。
            let _ = widgets::take_search_scroll_pending();
            let panel = self.ensure_accounts_panel(window, cx);
            let highlighted = widgets::is_hit(self, "pref-accounts-card");
            let (on_new, on_edit) = Self::account_panel_callbacks(cx);
            let app_entity = self.app.clone();
            panel.update(cx, |panel, cx| {
                if panel.editor_open {
                    accounts::render_editor_page(panel, app_entity, &p, cx)
                } else {
                    accounts::render_list_page(highlighted, app_entity, on_new, on_edit, &p, cx)
                }
            })
        } else {
            let app_entity = self.app.clone();
            pages::render_tab(self, app_entity, &p, window, cx)
        };

        let mail_dir_modal = self.render_mail_dir_modal(&p, cx);
        let mut settings_toasts = None;
        self.app.update(cx, |app, cx| {
            settings_toasts = app.render_settings_window_toasts(window, cx);
        });

        if window.focused(cx).is_none() {
            self.focus_handle.focus(window, cx);
        }
        h_flex()
            .track_focus(&self.focus_handle)
            .relative()
            .size_full()
            .bg(p.canvas)
            .text_color(p.text)
            .on_action(cx.listener(|this, _: &FocusSearch, window, cx| {
                this.open_search(window, cx);
            }))
            .on_action(cx.listener(|this, _: &CloseSettingsWindow, window, cx| {
                this.close_window(window, cx);
            }))
            .on_action(cx.listener(|this, _: &LockApp, _window, cx| {
                this.app.update(cx, |app, cx| {
                    if !app.app_locked && app.has_app_lock_passcode() {
                        app.lock_app(cx);
                    }
                });
            }))
            .on_action(cx.listener(|this, _: &CloseOverlay, window, cx| {
                let action = resolve_esc_overlay_action(
                    this.is_mail_dir_switching(),
                    this.has_pending_mail_dir_switch(),
                    this.is_confirm_remove_in_editor(cx),
                    this.pending_leave_action.is_some(),
                    this.search_open,
                    this.is_app_lock_form_closable(),
                    this.active_tab == PrefTab::MailAccounts && this.is_account_editor_open(cx),
                    window.viewport_size().width.as_f32() <= NARROW_BREAKPOINT
                        && this.narrow_show_content,
                );
                match action {
                    EscOverlayAction::IgnoreWhileMailDirSwitching => {}
                    EscOverlayAction::CancelPendingMailDirSwitch => {
                        this.cancel_mail_dir_switch(cx);
                    }
                    EscOverlayAction::DismissConfirmRemoveInEditor => {
                        this.set_confirm_remove_in_editor(false, cx);
                        cx.notify();
                    }
                    EscOverlayAction::DismissPendingLeaveBanner => {
                        this.pending_leave_action = None;
                        cx.notify();
                    }
                    EscOverlayAction::CloseSearch => {
                        this.close_search(window, cx);
                    }
                    EscOverlayAction::CloseAppLockForm => {
                        this.close_app_lock_form(Some(window), cx);
                    }
                    EscOverlayAction::LeaveAccountEditor => {
                        this.request_leave_editor(EditorLeaveAction::BackToAccountList, window, cx);
                    }
                    EscOverlayAction::CollapseNarrowContent => {
                        this.narrow_show_content = false;
                        cx.notify();
                    }
                    EscOverlayAction::CloseWindow => {
                        this.close_window(window, cx);
                    }
                }
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if !this.search_open || this.search_query.trim().is_empty() {
                    return;
                }
                match event.keystroke.key.as_str() {
                    "up" => {
                        this.move_search_selection(-1, cx);
                        window.prevent_default();
                        cx.stop_propagation();
                    }
                    "down" => {
                        this.move_search_selection(1, cx);
                        window.prevent_default();
                        cx.stop_propagation();
                    }
                    "enter" => {
                        let hits = filter_search_items(&this.search_query);
                        if let Some(&item) =
                            hits.get(this.search_selected_idx).or_else(|| hits.first())
                        {
                            this.activate_search_hit(item, window, cx);
                        }
                        window.prevent_default();
                        cx.stop_propagation();
                    }
                    _ => {}
                }
            }))
            .when(show_sidebar, |el| {
                el.child(self.render_sidebar(sidebar_w, narrow && !show_content, &p, window, cx))
            })
            .when(show_content, |el| {
                el.child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .bg(p.canvas)
                        .child(header)
                        .when_some(unsaved_banner, |el, banner| el.child(banner))
                        .when_some(remove_confirm_banner, |el, banner| el.child(banner))
                        .when(show_tab_subtitle, |el| {
                            el.child(
                                v_flex()
                                    .w_full()
                                    .px_6()
                                    .pt_3()
                                    .pb_3()
                                    .items_center()
                                    .border_b_1()
                                    .border_color(p.border.opacity(0.6))
                                    .child(
                                        div()
                                            .w_full()
                                            .max_w(px(CARD_MAX_WIDTH))
                                            .text_xs()
                                            .text_color(p.text_muted)
                                            .child(SharedString::from(self.active_tab.subtitle())),
                                    ),
                            )
                        })
                        .child(content_area),
                )
            })
            .when_some(settings_toasts, |el, overlay| el.child(overlay))
            .when_some(mail_dir_modal, |el, modal| el.child(modal))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pref_tab_groups_and_sidebar_width_match_linux_spec() {
        assert_eq!(PrefTab::ALL.len(), 21);
        assert!(!PrefTab::ALL.contains(&PrefTab::Mcp));
        assert_eq!(
            PrefTab::ALL
                .iter()
                .filter(|t| t.group() == NavGroup::Accounts)
                .count(),
            9
        );
        assert_eq!(
            PrefTab::ALL
                .iter()
                .filter(|t| t.group() == NavGroup::Settings)
                .count(),
            12
        );
        assert_eq!(compute_sidebar_width(500.0), 180.0);
        assert!((compute_sidebar_width(920.0) - 248.4).abs() < 0.01);
        assert_eq!(compute_sidebar_width(1200.0), 250.0);
    }

    #[test]
    fn validate_translation_endpoint_url_accepts_http_https_and_rejects_invalid() {
        assert_eq!(
            validate_translation_endpoint_url(" http://127.0.0.1:5000/translate/ ").unwrap(),
            "http://127.0.0.1:5000"
        );
        assert_eq!(
            validate_translation_endpoint_url("https://lt.example.com/").unwrap(),
            "https://lt.example.com"
        );
        assert!(validate_translation_endpoint_url("").is_err());
        assert!(validate_translation_endpoint_url("ftp://example.com").is_err());
        assert!(validate_translation_endpoint_url("https://").is_err());
        assert!(validate_translation_endpoint_url("http://user@example.com").is_err());
        assert!(validate_translation_endpoint_url("http://bad host.com").is_err());
    }

    #[test]
    fn unsaved_switch_interception_covers_accounts_composing_and_privacy() {
        assert!(has_unsaved_changes_for_tab(
            PrefTab::MailAccounts,
            true,
            false,
            false
        ));
        assert!(!has_unsaved_changes_for_tab(
            PrefTab::MailAccounts,
            false,
            true,
            true
        ));
        assert!(has_unsaved_changes_for_tab(
            PrefTab::Composing,
            false,
            true,
            false
        ));
        assert!(has_unsaved_changes_for_tab(
            PrefTab::Privacy,
            false,
            false,
            true
        ));
        assert!(!has_unsaved_changes_for_tab(
            PrefTab::General,
            true,
            true,
            true
        ));
    }

    #[test]
    fn search_keyboard_navigation_wraps_and_handles_empty_results() {
        assert_eq!(step_search_selection(0, 1, 0), 0);
        assert_eq!(step_search_selection(0, -1, 0), 0);

        assert_eq!(step_search_selection(0, 1, 3), 1);
        assert_eq!(step_search_selection(2, 1, 3), 0);
        assert_eq!(step_search_selection(0, -1, 3), 2);
        assert_eq!(step_search_selection(5, 1, 3), 0);
    }

    #[test]
    fn esc_overlay_priority_dismisses_confirm_banners_before_closing_search() {
        assert_eq!(
            resolve_esc_overlay_action(true, true, true, true, true, true, true, true),
            EscOverlayAction::IgnoreWhileMailDirSwitching
        );
        assert_eq!(
            resolve_esc_overlay_action(false, true, true, true, true, true, true, true),
            EscOverlayAction::CancelPendingMailDirSwitch
        );
        assert_eq!(
            resolve_esc_overlay_action(false, false, true, true, true, true, true, true),
            EscOverlayAction::DismissConfirmRemoveInEditor
        );
        assert_eq!(
            resolve_esc_overlay_action(false, false, false, true, true, true, true, true),
            EscOverlayAction::DismissPendingLeaveBanner
        );
        assert_eq!(
            resolve_esc_overlay_action(false, false, false, false, true, true, true, true),
            EscOverlayAction::CloseSearch
        );
        assert_eq!(
            resolve_esc_overlay_action(false, false, false, false, false, true, true, true),
            EscOverlayAction::CloseAppLockForm
        );
        assert_eq!(
            resolve_esc_overlay_action(false, false, false, false, false, false, true, true),
            EscOverlayAction::LeaveAccountEditor
        );
        assert_eq!(
            resolve_esc_overlay_action(false, false, false, false, false, false, false, true),
            EscOverlayAction::CollapseNarrowContent
        );
        assert_eq!(
            resolve_esc_overlay_action(false, false, false, false, false, false, false, false),
            EscOverlayAction::CloseWindow
        );
    }
}
