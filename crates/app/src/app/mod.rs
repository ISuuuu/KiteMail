//! HylkiApp 全局状态机（从单文件原型 `main.rs` 迁入）。
//!
//! 职责：视图路由（[`RightPaneMode`]）、账号 / 文件夹 / 邮件状态、
//! WorkerEvent 轮询分发、写信与账号配置的动作逻辑，以及主窗口三栏
//! 组装（左栏 / 中栏由 `ui::` 模块渲染）。
//!
//! 本轮（迭代 1）只做「纯重构 + 视觉升级」，所有既有行为不变：
//! --demo、多账号同步、OAuth、搜索、分页、草稿、Outbox 重试、附件保存、
//! 标记已读 / 星标、账号增删配置全部保留。

pub(crate) mod compose_actions;
pub(crate) mod layout_actions;
pub(crate) mod list_actions;
pub(crate) mod reader_actions;
pub(crate) mod state;
#[cfg(test)]
mod tests;
pub(crate) mod worker_events;

pub(crate) use compose_actions::*;
pub(crate) use layout_actions::*;
pub(crate) use list_actions::*;
pub(crate) use reader_actions::*;
pub(crate) use state::*;
pub(crate) use worker_events::*;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::component::menu::{DropdownMenu, PopupMenu, PopupMenuItem};
use gpui_kit::component::resizable::{resize_handle, HandleEdge};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::text::TextViewState;
use gpui_kit::component::{h_flex, v_flex, Disableable, Icon, Sizable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    black, div, img, px, size, AnyWindowHandle, AppContext, Axis, Bounds, ClipboardItem, Context,
    DragMoveEvent, Entity, Focusable, Hsla, Image, InteractiveElement, IntoElement, ListAlignment,
    ListState, MouseButton, ObjectFit, ParentElement, Render, SharedString, Styled, StyledImage,
    TitlebarOptions, Window, WindowAppearance, WindowBounds, WindowOptions,
};
use kitemail_mail_core::app_lock::{
    self, AutoLockTickInput, AutoLockTracker, BackgroundLockPolicy,
};
use kitemail_mail_core::cache::{sanitize_filename, KnownContact, MailDirSwitchMode};
use kitemail_mail_core::cloud_nextcloud::{self, CloudPromptDecision};
use kitemail_mail_core::config::{
    self, AccountConfig, AppPreferences, NotificationButton, NotificationButtons,
    SettingsBackupBundle,
};
use kitemail_mail_core::demo::{
    DemoStore, DEMO_ARCHIVE_ID, DEMO_DRAFTS_ID, DEMO_INBOX_ID, DEMO_SENT_ID,
};
use kitemail_mail_core::markup::ComposeFormat;
use kitemail_mail_core::receipt::ReceiptAnswer;
use kitemail_mail_core::secrets;
use kitemail_mail_core::signature;
use kitemail_mail_core::worker::MailWorkerHandle;
use kitemail_mail_core::{
    background_task_allowed, contacts_io, detect_attachment_reminder_with_template,
    format_reply_header, ComposeDraft, FolderSummary, LocalDraft, MailPage, MailRequest,
    MailTemplate, MessageDetail, MessageFilter, MessageSort, MessageSummary, OutboxItem,
    QuickFilterSet, SearchScope, SendTiming, TaskSource, UndoOutboxOutcome, UserContact,
    WorkerEvent,
};

use crate::compose_schedule::{self, LaterPreset};
use crate::network_cost;
use crate::sound;
use crate::sysnotify::{self, MailNotificationRef, ToastActivation};
use crate::theme;
use crate::tray::{self, TrayCommand, TrayHandle};
use crate::ui::attachment_drawer::{
    self, AttachmentDrawerDrag, DRAWER_DEFAULT_HEIGHT, DRAWER_MAX_HEIGHT, DRAWER_MIN_HEIGHT,
};
use crate::ui::command_palette::{CommandPaletteEvent, CommandPaletteState, PaletteCommand};
use crate::ui::compose_window::ComposeWindow;
use crate::ui::contacts::{ContactExportKind, ContactsEvent, ContactsState, RemoteSourceOption};
use crate::ui::gallery::{GalleryEvent, GalleryState};
use crate::ui::message_window::MessageWindow;
use crate::ui::preferences::{PrefTab, SettingsWindow, SettingsWindowLaunch};
use crate::ui::print_preview::{self, PrintPreviewState};
use crate::ui::toast::{
    self, SendToastStage, SendToastViewModel, ToastAction, ToastActionKind, ToastKind,
    WindowToastQueue, ACTION_TOAST_DURATION, ERROR_TOAST_DURATION, MOVE_UNDO_TOAST_DURATION,
    TRANSIENT_TOAST_DURATION,
};
use crate::ui::{compose, lock_screen, message_list, reader, sidebar, welcome, window_controls};
use crate::win_idle;

/// 全局持有主窗口实体的弱引用，供跨窗口共用控件（如独立阅读窗的工具栏菜单）派发主状态动作。
pub(crate) struct HylkiAppHandle(pub(crate) gpui_kit::WeakEntity<HylkiApp>);

impl gpui_kit::Global for HylkiAppHandle {}

/// 根据偏好 `dark_mode`（`None` 表示跟随系统）与新的系统深浅状态，计算应应用的新 `dark_mode` 与是否需要重绘主题。
fn resolve_system_appearance_update(
    pref_dark_mode: Option<bool>,
    prev_dark_mode: bool,
    system_dark: bool,
) -> (bool, bool) {
    let next_dark_mode = pref_dark_mode.unwrap_or(system_dark);
    let should_apply = pref_dark_mode.is_none() && next_dark_mode != prev_dark_mode;
    (next_dark_mode, should_apply)
}

/// 首次隐藏到托盘的说明气泡是否已发送（进程内仅提示一次）。
static TRAY_HIDE_HINT_SENT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// 隐藏主窗口到托盘；首次隐藏时发送一次气泡说明恢复与退出入口。
pub(crate) fn hide_window_to_tray(tray: &TrayHandle) -> bool {
    if !tray.hide_main_window() {
        return false;
    }
    if !TRAY_HIDE_HINT_SENT.swap(true, std::sync::atomic::Ordering::AcqRel) {
        tray.show_notification(
            "KiteMail 仍在后台运行",
            "点击托盘图标可显示或隐藏主窗口，右键托盘图标可退出。",
            true,
        );
    }
    true
}

/// 防止手动代理异步凭据读取乱序覆盖的全局单调序号。
static PROXY_SYNC_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl HylkiApp {
    pub(crate) fn new(
        demo_mode: bool,
        prefs: AppPreferences,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);
        let demo_store = Arc::new(DemoStore::new());
        let window_handle = window.window_handle();
        let app_weak_global = cx.entity().downgrade();
        cx.set_global(HylkiAppHandle(app_weak_global));
        let tray = TrayHandle::start(crate::app_icon_png(&prefs.app_icon)).map(Arc::new);
        window.set_window_title("KiteMail");
        // 点右上角关闭按钮时先保存窗口尺寸，再按偏好隐藏到系统托盘（不直接退出），
        // 真正退出由菜单或托盘右键「退出 KiteMail」触发。
        let weak_self = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            if let Some(app) = weak_self.upgrade() {
                let should_hide = app.update(cx, |this, _| {
                    this.save_window_geometry(window);
                    this.prefs.close_to_minimize
                });
                if should_hide {
                    let hidden = app
                        .read(cx)
                        .tray
                        .as_ref()
                        .is_some_and(|t| hide_window_to_tray(t));
                    if !hidden {
                        window.minimize_window();
                    }
                    return false;
                }
                app.update(cx, |this, cx| this.quit_app(cx));
                return false;
            }
            true
        });

        // 事件驱动处理 Windows 系统托盘命令，并在 minimize_to_tray 开启时将最小化窗口自动隐藏到托盘。
        if let Some(ref tray_handle) = tray {
            let mut wakeup_rx = tray_handle.subscribe_wakeup();
            let weak_tray = Arc::downgrade(tray_handle);
            cx.spawn(async move |this, cx| {
                use futures::StreamExt as _;
                loop {
                    let Some(tray_handle) = weak_tray.upgrade() else {
                        break;
                    };
                    let cmds = tray_handle.drain_commands();
                    let minimize_pending = tray_handle.take_minimize_event_pending();
                    let minimized = tray_handle.is_main_window_minimized();
                    if !cmds.is_empty() || minimized {
                        let res = this.update(cx, |app, cx| {
                            if minimized && app.prefs.minimize_to_tray {
                                hide_window_to_tray(&tray_handle);
                            }
                            for cmd in cmds {
                                app.handle_tray_command(cmd, cx);
                            }
                        });
                        if res.is_err() {
                            break;
                        }
                    }
                    if minimize_pending && !minimized {
                        let weak_recheck = weak_tray.clone();
                        let this_recheck = this.clone();
                        cx.spawn(async move |cx| {
                            for _ in 0..3 {
                                cx.background_executor()
                                    .timer(Duration::from_millis(50))
                                    .await;
                                let Some(th) = weak_recheck.upgrade() else {
                                    break;
                                };
                                if th.is_main_window_minimized() {
                                    let _ = this_recheck.update(cx, |app, _| {
                                        if app.prefs.minimize_to_tray {
                                            hide_window_to_tray(&th);
                                        }
                                    });
                                    break;
                                }
                            }
                        })
                        .detach();
                    }
                    drop(tray_handle);
                    if wakeup_rx.next().await.is_none() {
                        break;
                    }
                }
            })
            .detach();
        }

        // 每秒评估一次前台无操作 / 切后台自动锁屏状态与冷却倒计时（正式与演示模式共用）。
        cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(Duration::from_secs(1)).await;
            let res = this.update(cx, |app, cx| app.app_lock_tick(cx));
            if res.is_err() {
                break;
            }
        })
        .detach();

        // 事件驱动消费待处理的 mailto: 写信激活请求（冷启动参数或次实例 WM_COPYDATA 转发）。
        {
            let mut activation_rx = crate::single_instance::subscribe_activation_wakeup();
            cx.spawn(async move |this, cx| {
                use futures::StreamExt as _;
                loop {
                    if crate::single_instance::has_pending_mailto() {
                        let res = this.update(cx, |app, cx| {
                            if let Some(ref tray) = app.tray {
                                tray.show_main_window();
                            }
                            if app.app_locked {
                                app.lock_input_needs_focus = true;
                                cx.notify();
                                return;
                            }
                            let handle = app.window_handle;
                            let entity = cx.entity();
                            cx.defer(move |cx| {
                                let _ = handle.update(cx, |_, window, cx| {
                                    entity.update(cx, |this, cx| {
                                        if let Some(draft) =
                                            crate::single_instance::take_pending_mailto_if_unlocked(
                                                this.app_locked,
                                            )
                                        {
                                            this.start_compose_from_mailto(draft, window, cx);
                                        }
                                    });
                                });
                            });
                        });
                        if res.is_err() {
                            break;
                        }
                    }
                    if activation_rx.next().await.is_none() {
                        break;
                    }
                }
            })
            .detach();
        }

        let data_dir = config::data_dir();
        // 头像来源开关、日期时间格式、界面语言与链接净化开关先交给渲染层，避免首帧使用默认值。
        crate::ui::avatar::set_source_prefs(prefs.use_gravatar, prefs.sender_logos);
        crate::compose_schedule::set_datetime_style(&prefs.date_style, &prefs.clock_style);
        crate::i18n::set_language_pref(&prefs.language);
        crate::webview_host::set_clean_links_enabled(prefs.clean_links);
        // 启动初始化即应用持久化代理配置（在启动 MailWorkerHandle / 发起网络请求之前，且在 demo_mode 提前返回之前）。
        let initial_proxy_pw =
            if !demo_mode && prefs.proxy_mode.trim().eq_ignore_ascii_case("manual") {
                secrets::load_manual_proxy_password().ok().flatten()
            } else {
                None
            };
        kitemail_mail_core::proxy::set_manual_proxy_override(
            kitemail_mail_core::proxy::build_manual_proxy_override(&prefs, initial_proxy_pw),
        );
        let existing_accounts = if demo_mode {
            Vec::new()
        } else {
            config::load_accounts_in(&data_dir).unwrap_or_default()
        };

        // 方案文档五.2：default_view == "last" 时恢复上次浏览的文件夹 / 统一视图
        //（演示模式忽略恢复，仍从统一收件箱开始）。
        let mut start_view = CurrentView::UnifiedInbox;
        let mut start_folder_id = UNIFIED_INBOX_FOLDER_ID;
        if prefs.default_view == "last" && !demo_mode {
            if let Some((account_id, folder_id)) = prefs.last_folder {
                if existing_accounts.iter().any(|a| a.id == account_id) {
                    start_view = CurrentView::AccountFolder;
                    start_folder_id = folder_id;
                }
            } else if let Some(view) = Self::current_view_from_last(prefs.last_view.as_deref()) {
                start_view = view;
            }
        }

        let search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("搜索主题、发件人、正文（支持 from: / has:attachment）...")
        });

        let search_debounce_gen = std::rc::Rc::new(std::cell::Cell::new(0u64));
        cx.subscribe(&search_input, move |this, input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                let next_query = input.read(cx).value().to_string();
                if next_query == this.search_query {
                    return;
                }
                this.search_query = next_query.clone();
                this.sync_smart_folder_scope_with_query();
                this.clear_server_search();
                cx.notify();

                let debounce_gen = search_debounce_gen.get().wrapping_add(1);
                search_debounce_gen.set(debounce_gen);
                let gen_ref = search_debounce_gen.clone();
                cx.spawn(async move |this, cx| {
                    cx.background_executor()
                        .timer(Duration::from_millis(150))
                        .await;
                    if gen_ref.get() != debounce_gen {
                        return;
                    }
                    let _ = this.update(cx, |app, cx| {
                        if gen_ref.get() == debounce_gen && app.search_query == next_query {
                            app.reset_list_pagination();
                            app.reload_current_page(cx);
                        }
                    });
                })
                .detach();
            }
        })
        .detach();

        let compose_to = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::i18n::tr(
                "输入收件人邮箱…",
                "Recipients (name@example.com)",
            ))
        });
        let compose_cc = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::tr("输入抄送邮箱…", "Cc recipients…"))
        });
        let compose_bcc = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::tr("输入密送邮箱…", "Bcc recipients…"))
        });
        cx.subscribe(&compose_to, |this, _input, event: &InputEvent, cx| {
            this.on_recipient_input_event(ComposeAddressField::To, event, cx);
        })
        .detach();
        cx.subscribe(&compose_cc, |this, _input, event: &InputEvent, cx| {
            this.on_recipient_input_event(ComposeAddressField::Cc, event, cx);
        })
        .detach();
        cx.subscribe(&compose_bcc, |this, _input, event: &InputEvent, cx| {
            this.on_recipient_input_event(ComposeAddressField::Bcc, event, cx);
        })
        .detach();
        let compose_subject = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::i18n::tr("输入邮件主题…", "Subject…"))
        });
        // WP-10-2：Reply-To 行（默认折叠在「抄送 / 密送 / Reply-To」开关之后）。
        let compose_reply_to = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::i18n::tr(
                "回信转发到该地址（可留空）",
                "Reply-To address (optional)",
            ))
        });
        // WP-10-2：自定义 From 手输框（对应原版 `custom_from_row`）。
        let compose_from = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::i18n::tr(
                "自定义发件人：Name <addr>",
                "Custom sender: Name <addr>",
            ))
        });
        // WP-10-5：定时发送的自定义时间（默认收起，点「自定义时间…」才展开）。
        let compose_schedule_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::i18n::tr(
                "定时发送时间：YYYY-MM-DD HH:MM",
                "Schedule time: YYYY-MM-DD HH:MM",
            ))
        });
        // WP-10-5：保存模板时的名称输入框（默认取主题）。
        let compose_template_name = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::i18n::tr(
                "模板名称（例如：客户回访）",
                "Template name (e.g., Follow-up)",
            ))
        });
        // WP-10-5：模板名称回车即保存（与「保存」按钮同一条路径）。
        cx.subscribe(
            &compose_template_name,
            |this, _input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.confirm_save_compose_template(cx);
                }
            },
        )
        .detach();
        // WP-10-5：定时时间输入框回车即确认（与「确定」按钮同一条路径）。
        cx.subscribe(
            &compose_schedule_input,
            |this, _input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.confirm_custom_compose_schedule(cx);
                }
            },
        )
        .detach();
        let compose_body = cx.new(|cx| {
            TextareaState::new(window, cx).placeholder(crate::i18n::tr(
                "输入邮件正文…（支持直接粘贴截图或文件）",
                "Write your message… (paste images or files directly)",
            ))
        });
        let compose_link_text = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::tr("显示文字（可选）", "Link text (optional)"))
        });
        let compose_link_url = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::i18n::tr(
                "https://example.com 或 mailto:...",
                "https://example.com or mailto:...",
            ))
        });
        cx.subscribe(
            &compose_link_text,
            |this, _input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    let handle = this.compose_window.unwrap_or(this.window_handle);
                    let focus_handle = this.compose_link_url.focus_handle(cx);
                    cx.defer(move |cx| {
                        let _ = handle.update(cx, |_, win, cx| {
                            focus_handle.focus(win, cx);
                        });
                    });
                }
            },
        )
        .detach();
        cx.subscribe(&compose_link_url, |this, _input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.confirm_compose_link_no_window(cx);
            } else if matches!(event, InputEvent::Change)
                && this.compose_session.compose_link_error.is_some()
            {
                this.compose_session.compose_link_error = None;
                cx.notify();
            }
        })
        .detach();
        // F-4：主题 / 正文变更同样重置 5 秒防抖自动保存定时器；主题回车自动聚焦正文。
        cx.subscribe(
            &compose_subject,
            |this, _input, event: &InputEvent, cx| match event {
                InputEvent::Change => {
                    this.schedule_draft_autosave(cx);
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    let handle = this.compose_window.unwrap_or(this.window_handle);
                    let app_entity = cx.entity();
                    cx.defer(move |cx| {
                        let _ = handle.update(cx, |_, win, cx| {
                            app_entity.update(cx, |app, cx| {
                                app.focus_compose_editor(win, cx);
                            });
                        });
                    });
                }
                _ => {}
            },
        )
        .detach();
        cx.subscribe(&compose_body, |this, _input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                if !this.compose_editor_is_fallback_native() {
                    return;
                }
                let plain = this.compose_body.read(cx).value().to_string();
                this.compose_session.compose_html =
                    kitemail_mail_core::markup::plain_to_html(&plain);
                this.compose_session.compose_plain_cache = plain;
                this.schedule_draft_autosave(cx);
                cx.notify();
            }
        })
        .detach();
        // WP-10-2：自定义 From 与 Reply-To 变更同样参与自动保存；From 手输内容
        // 同步回 `compose_from_addr`，避免切回下拉后丢失。
        cx.subscribe(&compose_from, |this, input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.compose_from_addr = input.read(cx).value().to_string();
                this.schedule_draft_autosave(cx);
                cx.notify();
            }
        })
        .detach();
        cx.subscribe(&compose_reply_to, |this, _input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.schedule_draft_autosave(cx);
                cx.notify();
            }
        })
        .detach();

        let reader_find_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("在邮件正文中查找..."));
        cx.subscribe(
            &reader_find_input,
            |this, input, event: &InputEvent, cx| match event {
                InputEvent::Change => {
                    this.reader_session.reader_find_query = input.read(cx).value().to_string();
                    this.reader_session.reader_find_active_match = 0;
                    this.refresh_reader_find_highlights(cx);
                }
                InputEvent::PressEnter { secondary, shift } => {
                    this.step_reader_find(if *secondary || *shift { -1 } else { 1 }, cx);
                }
                _ => {}
            },
        )
        .detach();

        let lock_passcode_input = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("输入锁屏密码…")
        });
        cx.subscribe(
            &lock_passcode_input,
            |this, _, event: &InputEvent, cx| match event {
                InputEvent::PressEnter { .. } => {
                    if this.has_app_lock_passcode() {
                        this.submit_unlock_passcode(cx);
                    }
                }
                InputEvent::Change
                    if this.has_app_lock_passcode()
                        && this
                            .lock_cooldown_until
                            .is_none_or(|until| until <= Instant::now()) =>
                {
                    this.lock_error = None;
                }
                _ => {}
            },
        )
        .detach();

        let pgp_passphrase_input = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("输入 OpenPGP 私钥口令")
        });
        cx.subscribe(
            &pgp_passphrase_input,
            |this, _, event: &InputEvent, cx| match event {
                InputEvent::PressEnter { .. } => {
                    if this.pgp_passphrase_prompt.is_some() {
                        this.submit_pgp_passphrase(cx);
                    }
                }
                InputEvent::Change => {
                    if let Some(prompt) = this.pgp_passphrase_prompt.as_mut() {
                        if prompt.error.take().is_some() {
                            cx.notify();
                        }
                    }
                }
                _ => {}
            },
        )
        .detach();

        let folder_action_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("输入文件夹名称…"));
        // 文件夹新建 / 重命名提示条：输入框回车即确认（与「确定」按钮同一条路径）。
        cx.subscribe(
            &folder_action_input,
            |this, _input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.confirm_folder_action(cx);
                }
            },
        )
        .detach();

        let initial_rem_scale = config::clamp_ui_text_scale(prefs.ui_text_scale_percent);
        window.set_rem_size(px(16.0 * initial_rem_scale as f32 / 100.0));
        let initial_show_accounts = prefs.show_accounts;
        let initial_sidebar_hidden = prefs.remember_sidebar_collapsed && prefs.sidebar_collapsed;
        let initial_focus_mode = prefs.focus_start_enabled;
        let initial_reader_prefer_plain =
            (initial_focus_mode && prefs.focus_reader_view) || prefs.reader_default_mode == "on";
        let focus_saved_prefer_plain = if initial_focus_mode && prefs.focus_reader_view {
            Some(prefs.reader_default_mode == "on")
        } else {
            None
        };
        let initial_fold_mode = prefs.effective_fold_messages_mode().to_string();

        let system_dark_mode = matches!(
            window.appearance(),
            WindowAppearance::Dark | WindowAppearance::VibrantDark
        );
        let initial_theme_id = theme::static_theme_id(&prefs.theme_id);
        let initial_dark_mode = prefs.dark_mode.unwrap_or(system_dark_mode);
        // L-2/L-6：从持久化偏好恢复三栏宽度与阅读器位置（旧配置缺字段回落默认值）。
        let initial_sidebar_width = prefs
            .sidebar_width
            .unwrap_or(crate::ui::sidebar::SIDEBAR_WIDTH)
            .clamp(SIDEBAR_MIN_WIDTH, SIDEBAR_MAX_WIDTH);
        let initial_sidebar_unified_height = prefs
            .sidebar_unified_height
            .map(|h| h.max(SIDEBAR_UNIFIED_MIN_HEIGHT));
        let initial_list_width = prefs
            .list_width
            .unwrap_or(message_list::LIST_WIDTH)
            .max(LIST_MIN_WIDTH);
        let initial_list_wide = initial_list_width >= LIST_WIDE_ON;
        let initial_list_below_height = prefs
            .list_below_height
            .unwrap_or(BELOW_LIST_DEFAULT_HEIGHT)
            .clamp(BELOW_LIST_MIN_HEIGHT, BELOW_PANE_MIN_HEIGHT * 4.0);
        let initial_reader_position =
            ReaderPosition::from_key(&prefs.reader_position).unwrap_or_default();
        // 当偏好为「跟随系统」且系统是暗色时，补一次主题应用对齐 Windows 外观；
        // 同时监听运行期系统深浅模式切换，确保主窗、设置窗及独立阅读窗实时跟随。
        if prefs.dark_mode.is_none() && system_dark_mode {
            theme::apply(initial_theme_id, true, cx);
        }
        let weak_for_appearance = cx.entity().downgrade();
        window
            .observe_window_appearance(move |window, cx| {
                let system_dark = matches!(
                    window.appearance(),
                    WindowAppearance::Dark | WindowAppearance::VibrantDark
                );
                if let Some(app) = weak_for_appearance.upgrade() {
                    app.update(cx, |this, cx| {
                        this.sync_system_dark_mode(system_dark, cx);
                    });
                }
            })
            .detach();

        let (prefs_err_tx, mut prefs_err_rx) = futures::channel::mpsc::channel::<(u64, String)>(8);
        let prefs_saver = PrefsSaver::spawn(prefs_err_tx);
        cx.spawn(async move |this, cx| {
            use futures::StreamExt as _;
            while let Some((gen, err)) = prefs_err_rx.next().await {
                if this
                    .update(cx, |app, cx| {
                        if app.prefs_save_generation == gen {
                            app.push_settings_or_main_toast(
                                "prefs-save-fail",
                                ToastKind::Error,
                                err,
                                None,
                                cx,
                            );
                        }
                    })
                    .is_err()
                {
                    break;
                }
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

        let (
            worker,
            accounts,
            folders_by_account,
            selected_folder_id,
            current_view,
            current_page,
            selected_message,
            right_mode,
            compose_account_id,
            known_contacts,
            status_line,
            collapsed_thread_cards,
            initial_app_lock_hash,
            initial_app_lock_error,
            initial_app_locked,
            initial_contacts_gen,
            initial_inflight_contacts,
        ) = if demo_mode {
            let demo_contacts = demo_store.list_known_contacts("", 0, 500);
            let current_page = demo_store.list_messages_page(DEMO_INBOX_ID, "", 0, prefs.page_size);
            let mut selected_message = current_page
                .items
                .first()
                .and_then(|msg| demo_store.get_message_detail(msg.id))
                .map(Arc::new);
            if !prefs.thread_newest_first {
                if let Some(ref mut d) = selected_message {
                    Arc::make_mut(d).thread_messages.reverse();
                }
            }
            let initial_collapsed = selected_message
                .as_ref()
                .map(|d| {
                    compute_default_collapsed_cards(
                        d,
                        prefs.thread_newest_first,
                        &initial_fold_mode,
                    )
                })
                .unwrap_or_default();
            let mut folders_by_account = BTreeMap::new();
            folders_by_account.insert(1, demo_store.folders.clone());
            let demo_acc = AccountConfig {
                id: 1,
                display_name: demo_store.accounts[0].display_name.clone(),
                email: demo_store.accounts[0].email.clone(),
                ..Default::default()
            };
            (
                None,
                vec![demo_acc],
                folders_by_account,
                DEMO_INBOX_ID,
                CurrentView::UnifiedInbox,
                current_page,
                selected_message,
                RightPaneMode::Reader,
                1,
                demo_contacts,
                SharedString::from("演示模式 (--demo)：已加载模拟邮件"),
                initial_collapsed,
                None,
                None,
                false,
                0u64,
                HashMap::new(),
            )
        } else {
            let persisted_locked = app_lock::is_lock_persisted_in(&data_dir);
            let resolution =
                resolve_startup_app_lock(secrets::load_app_lock_hash(), persisted_locked);
            if resolution.should_clear_persisted {
                let _ = app_lock::set_lock_persisted_in(&data_dir, false);
            }
            if let Some(ref err) = resolution.error {
                crate::app_log::log("WARN", "app_lock", &format_app_lock_load_error(err));
            }
            let initial_app_lock_hash = resolution.hash;
            let initial_app_lock_error = resolution.error;
            let initial_app_locked = resolution.locked;
            if let Some(ref tray_handle) = tray {
                tray_handle.set_lock_enabled(initial_app_lock_hash.is_some());
            }

            let (worker_evt_tx, mut worker_evt_rx) = futures::channel::mpsc::channel::<()>(16);
            let worker = MailWorkerHandle::spawn_with_notifier(
                data_dir,
                Some(Arc::new(move || {
                    let _ = worker_evt_tx.clone().try_send(());
                })),
            )
            .ok()
            .map(Arc::new);
            let mut init_contacts_gen = 0u64;
            let mut init_inflight_contacts = HashMap::new();
            if let Some(ref w) = worker {
                if !existing_accounts.is_empty() {
                    w.send(MailRequest::LoadAllCached);
                    // WP-10-5：写信模板与缓存一起加载，首次打开写信就有模板可选。
                    w.send(MailRequest::LoadTemplates);
                    init_contacts_gen = 1;
                    init_inflight_contacts.insert(1, String::new());
                    w.send(MailRequest::ListKnownContacts {
                        request_id: 1,
                        query: String::new(),
                        offset: 0,
                        limit: 500,
                        // 联系人页口径：邮件派生统计不受自动收集开关影响。
                        auto_collect: true,
                    });
                    w.send(MailRequest::SyncAllAccounts {
                        user_initiated: false,
                    });
                }
                let weak_worker = Arc::downgrade(w);
                cx.spawn(async move |this, cx| {
                    use futures::StreamExt as _;
                    loop {
                        let Some(w) = weak_worker.upgrade() else {
                            break;
                        };
                        let events = w.drain_events();
                        if !events.is_empty() {
                            if this
                                .update(cx, |app, cx| {
                                    app.apply_worker_events(events, cx);
                                })
                                .is_err()
                            {
                                break;
                            }
                            continue;
                        }
                        if worker_evt_rx.next().await.is_none() {
                            break;
                        }
                    }
                })
                .detach();

                // 方案文档五.2：后台定时刷新——每 30 秒醒来检查一次到期状态，
                // 间隔由偏好 auto_sync_minutes 控制（0 = 手动），demo 模式不轮询。
                // 同时每 24 小时检查一次 keep_downloads_days，自动清理过期正文缓存。
                cx.spawn(async move |this, cx| {
                    let mut last_prune_at: Option<Instant> = None;
                    loop {
                        cx.background_executor()
                            .timer(Duration::from_secs(30))
                            .await;
                        let should_prune = last_prune_at
                            .is_none_or(|t| t.elapsed() >= Duration::from_secs(24 * 3600));
                        let mut pruned_now = false;
                        let res = this.update(cx, |app, cx| {
                            app.auto_sync_tick(cx);
                            if should_prune && !app.demo_mode && app.prefs.keep_downloads_days > 0 {
                                if let Some(ref w) = app.worker {
                                    w.send(MailRequest::PruneExpiredDownloads {
                                        keep_days: app.prefs.keep_downloads_days,
                                    });
                                    pruned_now = true;
                                }
                            }
                        });
                        if res.is_err() {
                            break;
                        }
                        if should_prune && pruned_now {
                            last_prune_at = Some(Instant::now());
                        }
                    }
                })
                .detach();
            }

            let has_account = !existing_accounts.is_empty();
            let compose_account_id = existing_accounts.first().map(|a| a.id).unwrap_or(1);
            let status_line = if has_account {
                SharedString::from("正在从本地缓存加载并同步所有账号...")
            } else {
                SharedString::default()
            };

            // 审计第 8 项：启动时异步识别系统网络计费状态并同步给 worker（避免阻塞 UI 线程 COM 调用）。
            if let Some(ref w) = worker {
                w.send(MailRequest::SetMeteredNetwork {
                    pref_enabled: prefs.metered_save_data,
                    metered: false,
                });
            }

            (
                worker,
                existing_accounts,
                BTreeMap::new(),
                start_folder_id,
                start_view,
                MailPage {
                    folder_id: UNIFIED_INBOX_FOLDER_ID,
                    offset: 0,
                    total: 0,
                    items: Vec::new(),
                },
                None,
                if has_account {
                    RightPaneMode::Reader
                } else {
                    RightPaneMode::Welcome
                },
                compose_account_id,
                Vec::new(),
                status_line,
                HashSet::new(),
                initial_app_lock_hash,
                initial_app_lock_error,
                initial_app_locked,
                init_contacts_gen,
                init_inflight_contacts,
            )
        };

        let initial_lock_error = initial_app_lock_error
            .as_deref()
            .map(format_app_lock_load_error)
            .map(SharedString::from);
        let initial_lock_input_needs_focus = initial_app_locked && initial_app_lock_hash.is_some();

        let mut app = Self {
            focus_handle,
            welcome_step: 0,
            demo_mode,
            demo_store,
            worker,
            mcp: None,
            mcp_last_error: None,
            accounts,
            folders_by_account,
            selected_folder_id,
            current_view,
            list_state: ListState::new(0, ListAlignment::Top, px(240.0)),
            list_view_cache: Default::default(),
            loading_more_local: false,
            loading_more_remote: false,
            current_page,
            selected_message,
            selected_message_ids: HashSet::new(),
            selection_anchor_id: None,
            drafts: Vec::new(),
            templates: Vec::new(),
            outbox_by_account: BTreeMap::new(),
            right_mode,
            search_input,
            search_query: String::new(),
            compose_account_id,
            compose_to,
            compose_cc,
            compose_bcc,
            compose_show_cc_bcc: false,
            compose_from_addr: String::new(),
            compose_from_custom: false,
            compose_from,
            compose_reply_to,
            compose_subject,
            compose_body,
            compose_link_text,
            compose_link_url,
            compose_detached: false,
            compose_window: None,
            compose_schedule_open: false,
            compose_schedule_input: compose_schedule_input.clone(),
            compose_schedule_error: None,
            compose_template_save_open: false,
            compose_template_name: compose_template_name.clone(),
            compose_attachments: Vec::new(),
            compose_confirm_discard: false,
            compose_autocomplete_field: None,
            compose_autocomplete_selected: None,
            compose_to_pills: Vec::new(),
            file_dialog_open: false,
            compose_autosaved_at: None,
            known_contacts,
            available_tags: if demo_mode {
                kitemail_mail_core::demo::demo_tags()
            } else {
                Vec::new()
            },
            folder_action: None,
            folder_action_input,
            folder_action_error: None,
            folder_action_busy: false,
            quitting: false,
            quit_preparing: false,
            compose_attachment_reminder: None,
            compose_cloud_prompt: None,
            compose_cloud_busy: 0,
            reader_translations: HashMap::new(),
            compose_translation: None,
            compose_field_errors: ComposeFieldErrors::default(),
            compose_template_error: None,
            account_verifying: false,
            account_saving: false,
            oauth_in_progress: false,
            welcome_settings_popup: false,
            syncing_accounts: HashSet::new(),
            account_sync_errors: HashMap::new(),
            expanded_account_errors: HashSet::new(),
            outbox_expanded: false,
            focused_outbox_item: None,
            expanded_outbox_errors: HashSet::new(),
            update: UpdateState::default(),
            theme_id: initial_theme_id,
            dark_mode: initial_dark_mode,
            system_dark_mode,
            sidebar_hidden: initial_sidebar_hidden,
            auto_rail_active: false,
            sidebar_peek_open: false,
            list_focused: false,
            kbd_cursor_message_id: None,
            search_open: false,
            list_sort: MessageSort::DateNewest,
            quick_filters: QuickFilterSet::default(),
            filter_date_editing: None,
            filter_cal_year: chrono::Datelike::year(&chrono::Local::now()),
            filter_cal_month: chrono::Datelike::month(&chrono::Local::now()) as u8,
            search_scope: SearchScope::ThisFolder,
            search_account_id: None,
            active_smart_folder_id: None,
            active_tag_filter: None,
            server_search_loading: false,
            server_search_query: String::new(),
            server_search_results: Vec::new(),
            collapsed_accounts: HashSet::new(),
            show_accounts: initial_show_accounts,
            #[cfg(windows)]
            compose_editor_webview: None,
            reader_popup_open: false,
            main_menu_open: false,
            list_filter_open: false,
            print_preview: None,
            pending_eml_export: None,
            prefs: prefs.clone(),
            prefs_saver,
            prefs_save_generation: 0,
            next_contacts_request_id: initial_contacts_gen,
            contacts_request_generation: initial_contacts_gen,
            contacts_search_debounce_gen: 0,
            inflight_contacts_requests: initial_inflight_contacts,
            main_view: MainContentView::Mail,
            active_modal: ActiveModal::None,
            settings_window: None,
            settings_window_opening: false,
            mail_dir_switching: false,
            mail_dir_switching_label: SharedString::default(),
            focus_saved_prefer_plain,
            focus_expanded_accounts: HashSet::new(),
            last_rem_scale: initial_rem_scale,
            palette: None,
            palette_sub: None,
            gallery: None,
            gallery_sub: None,
            contacts: None,
            contacts_sub: None,
            gallery_items: Vec::new(),
            gallery_query: String::new(),
            contacts_query: String::new(),
            gallery_preview_pending: None,
            tray,
            window_handle,
            sidebar_width: initial_sidebar_width,
            sidebar_unified_height: initial_sidebar_unified_height,
            list_wide: initial_list_wide,
            reader_position: initial_reader_position,
            focus_mode: initial_focus_mode,
            expanded_threads: HashSet::new(),
            thread_children_cache: HashMap::new(),
            collapsed_day_groups: HashSet::new(),
            app_locked: initial_app_locked,
            lock_passcode_input,
            lock_error: initial_lock_error,
            lock_verifying: false,
            lock_cooldown_until: None,
            lock_input_needs_focus: initial_lock_input_needs_focus,
            pgp_passphrase_prompt: None,
            pgp_passphrase_input,
            pgp_prompted_failures: HashSet::new(),
            toast_hub: ToastHub {
                status_line,
                toasts: WindowToastQueue::default(),
                compose_toasts: WindowToastQueue::default(),
                settings_toasts: WindowToastQueue::default(),
                toast_expiry_scheduled: false,
            },
            app_lock: AppLockSession {
                app_lock_hash: initial_app_lock_hash,
                lock_failed_attempts: 0,
                lock_tracker: AutoLockTracker::new(Instant::now()),
                restore_detached_compose_on_unlock: false,
            },
            webview: WebViewCoordinator {
                #[cfg(windows)]
                reader_webview: None,
                #[cfg(windows)]
                compose_editor_loaded_key: None,
                #[cfg(windows)]
                reader_webview_key: None,
                #[cfg(windows)]
                reader_webview_warmup_scheduled: false,
                #[cfg(windows)]
                reader_webview_is_thread: false,
                #[cfg(windows)]
                reader_thread_synced_folds: None,
                #[cfg(windows)]
                reader_thread_synced_meta: None,
                #[cfg(windows)]
                reader_thread_scroll_anchor: None,
                row_menu_sub: None,
                row_menu_entity_id: None,
                popup_occlusion_sources: HashSet::new(),
            },
            compose_session: ComposeSession {
                compose_draft_id: None,
                compose_split: false,
                compose_split_height: COMPOSE_SPLIT_DEFAULT_HEIGHT,
                compose_in_reply_to: String::new(),
                pending_forward_msg_id: None,
                compose_cc_pills: Vec::new(),
                compose_bcc_pills: Vec::new(),
                compose_pill_resume: None,
                compose_autosave_generation: 0,
                compose_session_generation: 0,
                compose_autosave_dirty: false,
                compose_autosave_pending: false,
                compose_autosaved_new: false,
                compose_clean_snapshot_hash: None,
                pending_sends: Vec::new(),
                send_ticker_running: false,
                next_send_token: 1,
                compose_translation_generation: 0,
                last_compose_translate_target: None,
                pgp_sign_override: None,
                pgp_encrypt_override: None,
                inline_images: Vec::new(),
                next_inline_image_id: 1,
                compose_pgp_expanded: false,
                inline_image_preview_id: None,
                compose_contact_picker_field: None,
                compose_html: String::new(),
                compose_plain_cache: String::new(),
                compose_editor_text_len: 0,
                compose_editor_doc_version: 1,
                #[cfg(windows)]
                compose_editor_format_state: crate::webview_host::ComposeEditorFormatState::default(
                ),
                compose_editor_selected_text: String::new(),
                #[cfg(windows)]
                compose_editor_last_appearance: None,
                compose_link_open: false,
                compose_link_error: None,
                compose_editor_focus_pending: false,
                compose_editor_fallback: false,
            },
            reader_session: ReaderSession {
                selected_detail_rev: 0,
                selected_message_is_placeholder: false,
                pending_body_message_id: None,
                pending_mark_thread_seen: None,
                print_preview_generation: 0,
                reader_translation_generation: 0,
                downloading_attachment_ids: HashSet::new(),
                saving_all_attachments: false,
                attachment_item_errors: HashMap::new(),
                attachment_drawer_error: None,
                reader_prefer_plain: initial_reader_prefer_plain,
                allowed_remote_image_ids: HashSet::new(),
                collapsed_thread_cards,
                raw_source_message_ids: HashSet::new(),
                expanded_quote_message_ids: HashSet::new(),
                attachment_drawer_collapsed: false,
                attachment_drawer_height: DRAWER_DEFAULT_HEIGHT,
                attachment_drawer_list_view: false,
                attachment_drawer_sort_desc: false,
                attachment_thumb_cache: HashMap::new(),
                attachment_thumb_order: VecDeque::new(),
                attachment_thumb_requested: HashSet::new(),
                stripping_attachment_ids: HashSet::new(),
                pending_strip_attachment_id: None,
                drawer_image_preview: None,
                reader_find_open: false,
                reader_find_input,
                reader_find_query: String::new(),
                reader_find_active_match: 0,
                reader_find_total_matches: 0,
                reader_text_states: HashMap::new(),
                reader_body_cache: HashMap::new(),
                pending_popout_message_ids: std::collections::HashSet::new(),
                popout_message_windows: HashMap::new(),
                popout_sync_patches: HashMap::new(),
                read_mark_generation: 0,
                receipt_inflight: HashSet::new(),
                receipt_auto_attempted: HashSet::new(),
                message_bg_picks: HashMap::new(),
            },
            list_session: ListSession {
                loaded_limit: prefs.page_size,
                backfill: BackfillDriveState::default(),
                network_cost: network_cost::NetworkCostClass::Unknown,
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
                list_width: initial_list_width,
                layout_save_deadline: None,
                layout_save_scheduled: false,
                list_below_height: initial_list_below_height,
                list_column_widths: HashMap::new(),
                unread_session_retained_ids: HashMap::new(),
            },
        };

        if app.demo_mode {
            return app;
        }

        if !app.app_locked {
            if let Some(err) = initial_app_lock_error {
                app.push_toast(
                    "app-lock-load-err",
                    ToastKind::Warning,
                    format_app_lock_load_error(&err),
                    None,
                    cx,
                );
            }
        }

        // 启动时按偏好里的视图排序覆盖恢复当前视图的有效排序。
        app.resolve_list_sort_for_current_view();

        // 审计第 7 项：把旧偏好里的侧栏隐藏文件夹记录迁移进账号配置
        // （账号配置成功落盘后才清理旧记录，失败留待下次启动或首次操作重试）。
        app.migrate_legacy_hidden_folders(cx);

        // 审计第 21 项：偏好里启用了 MCP 时随应用启动本地命名管道服务。
        if app.prefs.mcp_enabled && !app.demo_mode {
            app.sync_mcp_server(cx);
        }

        // 审计第 8 项：后台探测当前系统网络计费状态。
        app.refresh_metered_state(cx);

        // 启动视图非统一收件箱时立即请求对应列表（LoadAllCached 只覆盖收件箱）。
        if app.current_view != CurrentView::UnifiedInbox {
            app.reload_current_page(cx);
        }

        // 启动后延迟检查更新：避开首屏加载，结果只写状态栏（设置中可关闭）。
        // 调试构建的版本号与发布标签不一致，自动检查只会误报，跳过。
        if app.prefs.check_updates && !cfg!(debug_assertions) {
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_secs(10))
                    .await;
                let _ = this.update(cx, |app, cx| app.check_updates(false, cx));
            })
            .detach();
        }
        app
    }

    pub(crate) fn has_open_settings_window(&self) -> bool {
        !self.app_locked && (self.settings_window.is_some() || self.settings_window_opening)
    }

    /// 记录已知来源浮层（菜单 / 弹层 / 弹窗）的开关（按来源独立占坑，幂等无引用计数漂移）。
    pub(crate) fn quit_app(&mut self, cx: &mut Context<Self>) {
        let mut bounds_snapshot = None;
        let _ = self.window_handle.update(cx, |_, window, _| {
            bounds_snapshot = Some(window.window_bounds());
        });
        if let Some(wb) = bounds_snapshot {
            if capture_window_geometry(&mut self.prefs, wb) {
                self.enqueue_preferences_save();
            }
        }
        // L-2：退出前把未及防抖落盘的三栏宽度一并写入，并刷盘待写队列。
        if self.list_session.layout_save_deadline.take().is_some() {
            self.persist_layout_prefs();
        }
        self.prefs_saver.flush();
        if !self.demo_mode
            && self.has_active_compose()
            && self.compose_session.compose_autosave_dirty
        {
            if let Err(err) = self.flush_dirty_compose_draft_sync(cx) {
                self.update.cancel_install();
                self.push_toast(
                    "quit-draft-save-failed",
                    ToastKind::Error,
                    format!("退出前保存草稿失败：{err}"),
                    None,
                    cx,
                );
                cx.notify();
                return;
            }
        }
        self.quitting = true;
        if let Some(failed) = self
            .compose_session
            .pending_sends
            .iter()
            .find(|p| p.enqueue_failed.is_some())
        {
            let token = failed.token;
            self.quitting = false;
            self.update.cancel_install();
            self.push_recovery_toast(
                format!("quit-blocked-failed-{token}"),
                ToastKind::Warning,
                "尚有未保存成功的邮件，请先恢复或放弃后再退出",
                None,
                Some(ToastAction {
                    label: "恢复编辑".into(),
                    primary: true,
                    kind: ToastActionKind::RecoverCompose,
                }),
                cx,
            );
            cx.notify();
            return;
        }
        if !self.demo_mode
            && self
                .compose_session
                .pending_sends
                .iter()
                .any(|p| p.outbox_id.is_none())
        {
            self.toast_hub.status_line = SharedString::from("正在保存待发送邮件，完成后退出…");
            cx.notify();
            return;
        }
        if self
            .compose_session
            .pending_sends
            .iter()
            .any(|p| p.undo_requested)
        {
            self.toast_hub.status_line = SharedString::from("正在完成撤销，然后退出…");
            cx.notify();
            return;
        }
        if self.quit_preparing {
            return;
        }
        if let Some(ref worker) = self.worker {
            // 退出前确保持久化已排队状态，但保留每条记录既有的 `send_at`（撤销窗口与定时发送均不强制提前）。
            if let Err(err) = worker.prepare_quit_now() {
                if !self.compose_session.pending_sends.is_empty() {
                    self.quitting = false;
                    self.update.cancel_install();
                    self.push_toast(
                        "quit-prepare-failed",
                        ToastKind::Error,
                        format!("退出前保存发件队列失败：{err}"),
                        None,
                        cx,
                    );
                    cx.notify();
                    return;
                }
            }
        }
        if let Some((info, package_path)) = self.update.pending_install.take() {
            if let Err(error) = kitemail_mail_core::update::install_package(&info, &package_path) {
                if let Some(parent) = package_path.parent() {
                    let _ = std::fs::remove_dir_all(parent);
                }
                self.quitting = false;
                self.update.downloading = false;
                self.update.download_progress = None;
                self.update.status = None;
                self.update.error = Some(SharedString::from(error));
                self.clear_transient_status_line();
                cx.notify();
                return;
            }
        }
        // 审计第 21 项：退出时在后台线程关闭 MCP 命名管道监听并清理连接，避免阻塞 UI。
        if let Some(srv) = self.mcp.take() {
            std::thread::spawn(move || {
                srv.shutdown();
            });
        }
        self.shutdown_tray();
        cx.quit();
    }

    /// 切换左栏统一导航视图（收件箱 / 星标 / 已发送 / 草稿 / 归档）。
    pub(crate) fn open_settings_edit_account(
        &mut self,
        cfg: Option<AccountConfig>,
        cx: &mut Context<Self>,
    ) {
        self.welcome_settings_popup = false;
        self.open_settings_window(SettingsOpenTarget::EditAccount(cfg.map(Box::new)), cx);
    }

    /// 欢迎页服务商预设入口：在设置窗口「邮箱账号」直接进入新建页并套用对应服务商，保存后自动关闭。
    pub(crate) fn open_settings_preset_account(
        &mut self,
        provider_idx: usize,
        cx: &mut Context<Self>,
    ) {
        self.welcome_settings_popup = true;
        self.open_settings_window(SettingsOpenTarget::PresetAccount(provider_idx), cx);
    }

    /// 欢迎页自定义账号入口：在设置窗口「邮箱账号」进入新建页，保存后自动关闭。
    pub(crate) fn open_welcome_custom_account(&mut self, cx: &mut Context<Self>) {
        self.welcome_settings_popup = true;
        self.open_settings_window(SettingsOpenTarget::EditAccount(None), cx);
    }

    /// 运行时进入演示模式（欢迎页入口 3）：复用 `--demo` 启动路径的初始化。
    pub(crate) fn enter_demo_mode(&mut self, cx: &mut Context<Self>) {
        if self.demo_mode {
            return;
        }
        self.demo_mode = true;
        let current_page =
            self.demo_store
                .list_messages_page(DEMO_INBOX_ID, "", 0, self.prefs.page_size);
        let selected_message = current_page
            .items
            .first()
            .and_then(|msg| self.demo_message_detail(msg.id));
        self.current_page = current_page;
        if let Some(detail) = selected_message {
            self.set_selected_message(detail);
        } else {
            self.clear_selected_message();
        }
        let mut folders_by_account = BTreeMap::new();
        folders_by_account.insert(1, self.demo_store.folders.clone());
        self.folders_by_account = folders_by_account;
        let demo_acc = AccountConfig {
            id: 1,
            display_name: self.demo_store.accounts[0].display_name.clone(),
            email: self.demo_store.accounts[0].email.clone(),
            ..Default::default()
        };
        self.accounts = vec![demo_acc];
        self.selected_folder_id = DEMO_INBOX_ID;
        self.current_view = CurrentView::UnifiedInbox;
        self.available_tags = kitemail_mail_core::demo::demo_tags();
        self.reset_list_pagination();
        self.compose_account_id = 1;
        self.right_mode = RightPaneMode::Reader;
        self.main_view = MainContentView::Mail;
        self.clear_transient_status_line();
        self.push_toast(
            "demo-entered",
            ToastKind::Info,
            "已切换为演示模式（模拟邮箱数据）",
            None,
            cx,
        );
        cx.notify();
    }

    /// 打开统一设置窗口并定位到「邮箱账号」页（菜单 / 欢迎页 / 命令面板入口），保留当前表单选择。
    pub(crate) fn open_account_manager(&mut self, cx: &mut Context<Self>) {
        self.welcome_settings_popup = false;
        self.open_settings_on_tab(PrefTab::MailAccounts, cx);
    }

    /// 确认移除账号：发 `MailRequest::DeleteAccount`（清理配置、缓存与凭据）。
    pub(crate) fn delete_account(&mut self, account_id: u32, cx: &mut Context<Self>) {
        if self.demo_mode {
            return;
        }
        if let Some(ref w) = self.worker {
            w.send(MailRequest::DeleteAccount { account_id });
        }
        cx.notify();
    }

    pub(crate) fn start_outlook_oauth(
        &mut self,
        custom_client_id: String,
        login_hint_email: String,
        editing_account_id: Option<u32>,
        cx: &mut Context<Self>,
    ) {
        if self.demo_mode || self.oauth_in_progress {
            return;
        }
        self.oauth_in_progress = true;
        self.push_settings_or_main_toast(
            "account-oauth",
            ToastKind::Info,
            "正在打开系统浏览器，请在微软页面完成 Outlook 授权...",
            None,
            cx,
        );
        let login_hint = {
            let trimmed = login_hint_email.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        };
        if let Some(ref w) = self.worker {
            w.send(MailRequest::StartMicrosoftOAuth {
                custom_client_id,
                login_hint_email: login_hint,
                editing_account_id,
            });
        }
        self.with_settings_window(cx, |_, _, cx| cx.notify());
        cx.notify();
    }

    pub(crate) fn cancel_outlook_oauth(&mut self, cx: &mut Context<Self>) {
        if !self.oauth_in_progress {
            return;
        }
        self.oauth_in_progress = false;
        if let Some(ref w) = self.worker {
            w.cancel_microsoft_oauth();
        }
        self.push_settings_or_main_toast(
            "account-oauth",
            ToastKind::Info,
            "已取消 Outlook OAuth2 授权",
            None,
            cx,
        );
        self.with_settings_window(cx, |_, _, cx| cx.notify());
        cx.notify();
    }

    pub(crate) fn verify_account_config(
        &mut self,
        config: AccountConfig,
        imap_password: String,
        smtp_password: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let status_msg = match config.auth_backend {
            kitemail_mail_core::config::AuthBackend::Pop3Smtp => "正在验证 POP3 / SMTP 连接...",
            kitemail_mail_core::config::AuthBackend::Jmap => "正在验证 JMAP 连接...",
            _ => "正在验证 IMAP / SMTP 连接...",
        };
        self.account_verifying = true;
        self.push_settings_or_main_toast("account-verify", ToastKind::Info, status_msg, None, cx);
        if let Some(ref w) = self.worker {
            w.send(MailRequest::VerifyAccount {
                config,
                imap_password,
                smtp_password,
            });
        }
        cx.notify();
    }

    pub(crate) fn save_account_config(
        &mut self,
        config: AccountConfig,
        imap_password: String,
        smtp_password: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.account_saving = true;
        self.push_settings_or_main_toast(
            "account-save",
            ToastKind::Info,
            "正在保存凭据并启动同步...",
            None,
            cx,
        );
        if let Some(ref w) = self.worker {
            w.send(MailRequest::SaveAndSyncAccount {
                config,
                imap_password,
                smtp_password,
            });
        }
        cx.notify();
    }

    /// 当前视图对应的远端邮箱是否仍有未拉取的更早历史邮件。
    pub(crate) fn account_email_for(&self, account_id: u32) -> &str {
        self.accounts
            .iter()
            .find(|a| a.id == account_id)
            .map(|a| a.email.as_str())
            .unwrap_or("")
    }

    pub(crate) fn account_label_for(&self, account_id: u32) -> String {
        self.accounts
            .iter()
            .find(|a| a.id == account_id)
            .map(AccountConfig::display_label)
            .unwrap_or_default()
    }

    pub(crate) fn account_color_for(&self, account_id: u32) -> Option<Hsla> {
        self.accounts
            .iter()
            .find(|a| a.id == account_id)
            .map(|a| crate::ui::avatar::account_accent_color(&a.email, a.color.as_deref()))
    }

    pub(crate) fn reorder_accounts(
        &mut self,
        from_idx: usize,
        to_idx: usize,
        cx: &mut Context<Self>,
    ) {
        if self.demo_mode
            || from_idx == to_idx
            || from_idx >= self.accounts.len()
            || to_idx >= self.accounts.len()
        {
            return;
        }
        let moved = self.accounts.remove(from_idx);
        self.accounts.insert(to_idx, moved);
        let account_ids: Vec<u32> = self.accounts.iter().map(|a| a.id).collect();
        if let Some(ref w) = self.worker {
            w.send(MailRequest::ReorderAccounts { account_ids });
        }
        cx.notify();
    }

    pub(crate) fn set_account_enabled(
        &mut self,
        account_id: u32,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        if self.demo_mode {
            return;
        }
        let Some(acc) = self.accounts.iter_mut().find(|a| a.id == account_id) else {
            return;
        };
        if acc.enabled == enabled {
            return;
        }
        acc.enabled = enabled;
        // 任务一：停用写信所用账号时不静默切换写信账号；写信界面会提示用户
        // 明确选择可用账号后才能发送。
        if let Some(ref w) = self.worker {
            w.send(MailRequest::SetAccountEnabled {
                account_id,
                enabled,
            });
        }
        cx.notify();
    }

    /// 写信当前所选发件账号是否不可用（真实账号模式下已停用或不存在），
    /// 写信界面据此提示用户明确选择可用账号。
    pub(crate) fn open_mail_link(&mut self, value: &str, cx: &mut Context<Self>) {
        if let Some(link) = crate::webview_host::prepared_mail_link(value, self.prefs.clean_links) {
            if link.starts_with("mailto:") {
                cx.open_url(&link);
            } else {
                self.open_link(&link, cx);
            }
        }
    }

    pub(crate) fn open_clicked_mail_link(
        app: &gpui_kit::WeakEntity<Self>,
        url: &str,
        event: &gpui_kit::ClickEvent,
        cx: &mut gpui_kit::App,
    ) {
        let activate = match event {
            gpui_kit::ClickEvent::Mouse(click) => matches!(
                click.up.button,
                gpui_kit::MouseButton::Left | gpui_kit::MouseButton::Middle
            ),
            gpui_kit::ClickEvent::Keyboard(_) => true,
            gpui_kit::ClickEvent::Touch(click) => !click.long_press,
        };
        if activate {
            let _ = app.update(cx, |app, cx| app.open_mail_link(url, cx));
        }
    }

    pub(crate) fn open_link(&mut self, url: &str, cx: &mut Context<Self>) {
        let Some(parsed) = crate::webview_host::parse_external_url(url.trim()) else {
            return;
        };
        let safe_url = parsed.as_str();
        if parsed.scheme() == "mailto" {
            cx.open_url(safe_url);
            return;
        }
        let mode = self.prefs.link_open_mode.as_str();
        let candidates = resolve_browser_candidates(mode);
        let exe = candidates.into_iter().find(|p| p.is_file());
        match exe {
            Some(path) => {
                let url_flag = if mode == "firefox" { "-url" } else { "--" };
                if std::process::Command::new(&path)
                    .arg(url_flag)
                    .arg(safe_url)
                    .spawn()
                    .is_err()
                {
                    cx.open_url(safe_url);
                }
            }
            None => {
                // 指定浏览器未找到或配置为系统默认：回退系统默认。
                cx.open_url(safe_url);
            }
        }
    }

    // ---- B-5：标题区视图切换 ----

    /// 切换单封邮件正文的亮 / 暗背景覆盖（会话级，键为邮件 ID；不持久化）。
    /// 首次点击取与当前主题相反的背景，再次点击在亮 / 暗之间切换。
    pub(crate) fn check_updates(&mut self, manual: bool, cx: &mut Context<Self>) {
        if self.update.checking || self.update.downloading {
            return;
        }
        self.update.checking = true;
        self.update.error = None;
        if manual {
            self.update.status = Some(SharedString::from("正在检查更新…"));
        }
        cx.notify();
        let current = app_version();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { kitemail_mail_core::update::check(current) })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.update.checking = false;
                match result {
                    Ok(Some(info)) => {
                        app.update.status = Some(SharedString::from(format!(
                            "发现新版本 v{}（当前 v{}）",
                            info.version, info.current_version
                        )));
                        app.push_toast(
                            "update-available",
                            ToastKind::Info,
                            format!("发现新版本 v{}，可在「关于 KiteMail」中更新", info.version),
                            None,
                            cx,
                        );
                        app.update.info = Some(info);
                    }
                    Ok(None) => {
                        app.update.info = None;
                        app.update.status = Some(SharedString::from("当前已是最新版本"));
                    }
                    Err(error) => {
                        app.update.error = Some(SharedString::from(error));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 下载已发现的更新并安装；安装版静默运行安装包，便携版替换 exe 后重启。
    pub(crate) fn download_and_install_update(&mut self, cx: &mut Context<Self>) {
        use kitemail_mail_core::update::DownloadProgress;
        const PROGRESS_NOTIFY_INTERVAL: Duration = Duration::from_millis(66);

        let Some(info) = self.update.info.clone() else {
            return;
        };
        if self.update.downloading {
            return;
        }
        self.update.downloading = true;
        self.update.download_progress = Some(DownloadProgress {
            downloaded_bytes: 0,
            total_bytes: None,
        });
        self.update.error = None;
        self.update.status = Some(SharedString::from(format!("正在下载 v{}…", info.version)));
        if self.syncing_accounts.is_empty() && !self.mail_dir_switching {
            self.toast_hub.status_line =
                SharedString::from(format!("正在下载更新 v{}…", info.version));
        }
        cx.notify();

        let latest_progress = Arc::new(std::sync::Mutex::new(None::<DownloadProgress>));
        let (mut progress_tx, mut progress_rx) = futures::channel::mpsc::channel::<()>(1);
        let latest_for_ui = Arc::clone(&latest_progress);
        let version_for_ui = info.version.clone();
        cx.spawn(async move |this, cx| {
            use futures::StreamExt as _;
            while progress_rx.next().await.is_some() {
                let progress = latest_for_ui.lock().ok().and_then(|mut g| g.take());
                let Some(progress) = progress else {
                    continue;
                };
                let ok = this
                    .update(cx, |app, cx| {
                        if !app.update.downloading {
                            return;
                        }
                        app.update.download_progress = Some(progress);
                        if app.syncing_accounts.is_empty() && !app.mail_dir_switching {
                            let (summary, _) = format_update_download_progress(Some(progress));
                            app.toast_hub.status_line = SharedString::from(format!(
                                "正在下载更新 v{version_for_ui} · {summary}"
                            ));
                        }
                        cx.notify();
                    })
                    .is_ok();
                if !ok {
                    break;
                }
            }
        })
        .detach();

        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let mut last_notify_at: Option<Instant> = None;
                    let mut last_notified_total: Option<u64> = None;
                    let package_path = kitemail_mail_core::update::download_package_with_progress(
                        &info,
                        |progress| {
                            if let Ok(mut guard) = latest_progress.lock() {
                                *guard = Some(progress);
                            }
                            let now = Instant::now();
                            let completed = progress
                                .total_bytes
                                .is_some_and(|t| progress.downloaded_bytes >= t);
                            let total_changed = progress.total_bytes != last_notified_total;
                            let interval_elapsed = last_notify_at.is_none_or(|prev| {
                                now.duration_since(prev) >= PROGRESS_NOTIFY_INTERVAL
                            });
                            if completed || total_changed || interval_elapsed {
                                last_notify_at = Some(now);
                                last_notified_total = progress.total_bytes;
                                let _ = progress_tx.try_send(());
                            }
                        },
                    )?;
                    drop(progress_tx);
                    Ok::<_, String>((info, package_path))
                })
                .await;
            let _ = this.update(cx, |app, cx| match result {
                Ok((info, package_path)) => {
                    app.update.cancel_install();
                    app.update.pending_install = Some((info, package_path));
                    app.toast_hub.status_line = SharedString::from("正在安装更新，程序即将重启…");
                    cx.notify();
                    app.quit_app(cx);
                }
                Err(error) => {
                    app.update.downloading = false;
                    app.update.download_progress = None;
                    app.update.status = None;
                    app.update.error = Some(SharedString::from(error));
                    app.clear_transient_status_line();
                    cx.notify();
                }
            });
        })
        .detach();
    }

    // ---- 阶段二：文件夹右键动作（对齐原版 sidebar/menus.rs 的 folder_menu_items）----

    /// 右键「刷新此账号」：独立同步指定账号的文件夹与邮件（demo 模式禁用）。
    pub(crate) fn request_remove_account(
        &mut self,
        account_id: u32,
        account_label: String,
        cx: &mut Context<Self>,
    ) {
        if self.demo_mode {
            return;
        }
        self.list_session.pending_remove_account = Some((account_id, account_label));
        self.sync_reader_popup_occlusion();
        cx.notify();
    }

    /// 取消「移除账号」确认。
    pub(crate) fn cancel_remove_account(&mut self, cx: &mut Context<Self>) {
        self.list_session.pending_remove_account = None;
        self.sync_reader_popup_occlusion();
        cx.notify();
    }

    /// 确认移除账号：调用 `delete_account` 清理配置、缓存与凭据。
    pub(crate) fn confirm_remove_account(&mut self, cx: &mut Context<Self>) {
        if let Some((account_id, _)) = self.list_session.pending_remove_account.take() {
            self.sync_reader_popup_occlusion();
            self.delete_account(account_id, cx);
        }
    }

    // ---- 阶段 3：全局路由、偏好、命令面板、快捷键（方案文档第五节）----

    /// 附件总览数据请求（进入视图 / 搜索词变化时触发；demo 模式直接加载模拟附件）。
    pub(super) fn request_gallery_items(&mut self, cx: &mut Context<Self>) {
        if self.demo_mode {
            let items = self
                .demo_store
                .list_cached_attachments(&self.gallery_query, 0, 200);
            self.gallery_items = items.clone();
            if let Some(ref g) = self.gallery {
                g.update(cx, |state, cx| {
                    state.set_items(items);
                    cx.notify();
                });
            }
            return;
        }
        if let Some(ref w) = self.worker {
            w.send(MailRequest::ListCachedAttachments {
                query: self.gallery_query.clone(),
                offset: 0,
                limit: 1000,
            });
        }
    }

    /// 进入附件总览主视图（侧栏底部入口）。
    pub(crate) fn open_gallery(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.gallery.is_none() {
            let entity = cx.new(|cx| GalleryState::new(window, cx));
            let sub = cx.subscribe_in(
                &entity,
                window,
                |this, _gallery, event: &GalleryEvent, _window, cx| match event {
                    GalleryEvent::QueryChanged(query) => {
                        this.gallery_query = query.clone();
                        this.request_gallery_items(cx);
                    }
                    // 账号筛选由组件内部做客户端过滤，无需重新请求。
                    GalleryEvent::AccountFilterChanged(_) => {}
                    GalleryEvent::SaveAttachment(attachment_id) => {
                        this.save_gallery_attachment(*attachment_id, cx);
                    }
                    GalleryEvent::LocateMessage(message_id) => {
                        this.locate_gallery_message(*message_id, cx);
                    }
                    // F-6：图片附件预览——读取本地缓存的附件字节后回填浮层。
                    GalleryEvent::PreviewImage(attachment_id) => {
                        this.fetch_gallery_preview(*attachment_id, cx);
                    }
                    // WP-10：网格视图请求图片缩略图。
                    GalleryEvent::RequestThumbnail(attachment_id) => {
                        if !this.demo_mode {
                            if let Some(ref w) = this.worker {
                                w.send(MailRequest::FetchAttachmentBytes {
                                    attachment_id: *attachment_id,
                                });
                            }
                        }
                    }
                },
            );
            self.gallery = Some(entity);
            self.gallery_sub = Some(sub);
        }
        self.clear_unmounted_panel_occlusion();
        self.main_view = MainContentView::Gallery;
        // P3：切到 Gallery 即导航完成，收起浮层侧栏。
        self.close_sidebar_peek();
        // 同步账号筛选列表并按当前搜索词重新拉取缓存数据。
        let accounts = self
            .accounts
            .iter()
            .filter(|a| a.enabled)
            .map(|a| (a.id, a.display_label()))
            .collect();
        if let Some(ref g) = self.gallery {
            g.update(cx, |state, _cx| {
                state.set_demo_mode(self.demo_mode);
                state.set_accounts(accounts);
            });
        }
        self.request_gallery_items(cx);
        cx.notify();
    }

    /// 附件总览「保存」：复用现有 rfd 保存对话框 + `SaveAttachment` 流程。
    pub(super) fn save_gallery_attachment(&mut self, attachment_id: u32, cx: &mut Context<Self>) {
        if self.demo_mode {
            if let Some(ref g) = self.gallery {
                g.update(cx, |state, cx| {
                    state.set_item_error(attachment_id, "演示模式下不支持导出真实附件");
                    cx.notify();
                });
            }
            return;
        }
        if let Some(ref g) = self.gallery {
            g.update(cx, |state, cx| {
                state.set_saving(attachment_id, true);
                cx.notify();
            });
        }
        let filename = self
            .gallery_items
            .iter()
            .find(|item| item.id == attachment_id)
            .map(|item| item.filename.clone())
            .unwrap_or_else(|| "attachment".to_string());
        self.save_attachment(attachment_id, &filename, cx);
    }

    /// 附件总览「定位到原邮件」：切回三栏并加载该邮件正文。
    pub(super) fn locate_gallery_message(&mut self, message_id: u32, cx: &mut Context<Self>) {
        if self.demo_mode {
            self.clear_unmounted_panel_occlusion();
            self.main_view = MainContentView::Mail;
            self.right_mode = RightPaneMode::Reader;
            if let Some(detail) = self.demo_message_detail(message_id) {
                self.set_selected_message(detail);
            } else {
                self.clear_selected_message();
            }
            cx.notify();
            return;
        }
        let Some(item) = self
            .gallery_items
            .iter()
            .find(|item| item.message_id == message_id)
        else {
            return;
        };
        let account_id = item.account_id;
        self.clear_unmounted_panel_occlusion();
        self.main_view = MainContentView::Mail;
        self.right_mode = RightPaneMode::Reader;
        self.reader_session.read_mark_generation =
            self.reader_session.read_mark_generation.wrapping_add(1);
        let gen = self.reader_session.read_mark_generation;
        self.load_message_detail_for_reader(account_id, message_id, 0, false, "", gen, cx);
        cx.notify();
    }

    // ---- F-6 附件总览图片预览 ----

    /// 网格 / 列表中的图片附件点击预览：请求读取本地缓存的附件字节。
    /// demo 模式无真实字节，直接以占位浮层展示。
    pub(crate) fn fetch_gallery_preview(&mut self, attachment_id: u32, cx: &mut Context<Self>) {
        self.gallery_preview_pending = Some(attachment_id);
        if self.demo_mode {
            if let Some(ref g) = self.gallery {
                g.update(cx, |state, cx| {
                    state.set_preview_unavailable();
                    cx.notify();
                });
            }
            cx.notify();
            return;
        }
        if let Some(ref w) = self.worker {
            w.send(MailRequest::FetchAttachmentBytes { attachment_id });
        }
        cx.notify();
    }

    // ---- F-7 一键退订 ----

    // ---- 已读回执（RFC 8098）：三个阅读入口的统一处理 ----

    pub(crate) fn send_known_contacts_request(&mut self, query: String, auto_collect: bool) {
        let Some(ref w) = self.worker else {
            return;
        };
        let request_id = self.next_contacts_request_id.wrapping_add(1).max(1);
        self.next_contacts_request_id = request_id;
        self.contacts_request_generation = request_id;
        if self.inflight_contacts_requests.len() >= 32 {
            let cutoff = request_id.saturating_sub(16);
            self.inflight_contacts_requests
                .retain(|id, _| *id >= cutoff);
        }
        self.inflight_contacts_requests
            .insert(request_id, query.clone());
        w.send(MailRequest::ListKnownContacts {
            request_id,
            query,
            offset: 0,
            limit: 500,
            auto_collect,
        });
    }

    pub(crate) fn invalidate_contacts_requests(&mut self) {
        let next = self.next_contacts_request_id.wrapping_add(1).max(1);
        self.next_contacts_request_id = next;
        self.contacts_request_generation = next;
        self.inflight_contacts_requests.clear();
    }

    /// 账号的全部发信身份（主地址 + 别名）；判定与发信都按此比对。
    pub(super) fn request_known_contacts(&mut self, cx: &mut Context<Self>) {
        if self.demo_mode {
            let items = self
                .demo_store
                .list_known_contacts(&self.contacts_query, 0, 500);
            if let Some(ref c) = self.contacts {
                c.update(cx, |state, cx| {
                    state.set_contacts(items);
                    cx.notify();
                });
            }
            return;
        }
        self.send_known_contacts_request(self.contacts_query.clone(), true);
    }

    /// 联系人搜索输入 150ms 防抖调度：输入变化先递增世代号，到期且仍是最新输入再发查询。
    pub(super) fn schedule_contacts_search(&mut self, cx: &mut Context<Self>) {
        self.contacts_search_debounce_gen = self.contacts_search_debounce_gen.wrapping_add(1);
        let debounce_gen = self.contacts_search_debounce_gen;
        if self.demo_mode {
            self.request_known_contacts(cx);
            return;
        }
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(150))
                .await;
            let _ = this.update(cx, |app, cx| {
                if app.contacts_search_debounce_gen == debounce_gen {
                    app.request_known_contacts(cx);
                }
            });
        })
        .detach();
    }

    /// 进入联系人主视图（侧栏底部入口）。
    pub(crate) fn open_contacts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.contacts.is_none() {
            let entity = cx.new(|cx| ContactsState::new(window, cx));
            let sub = cx.subscribe_in(
                &entity,
                window,
                |this, _contacts, event: &ContactsEvent, window, cx| match event {
                    ContactsEvent::QueryChanged(query) => {
                        this.contacts_query = query.clone();
                        this.invalidate_contacts_requests();
                        this.schedule_contacts_search(cx);
                    }
                    ContactsEvent::ComposeTo(email) => {
                        this.compose_to_contact(email.clone(), window, cx);
                    }
                    ContactsEvent::SaveContact {
                        id,
                        email,
                        display_name,
                        notes,
                        phone,
                        organization,
                        job_title,
                        birthday,
                        groups,
                    } => {
                        this.save_user_contact(
                            *id,
                            email.clone(),
                            display_name.clone(),
                            notes.clone(),
                            phone.clone(),
                            organization.clone(),
                            job_title.clone(),
                            birthday.clone(),
                            groups.clone(),
                            cx,
                        );
                    }
                    ContactsEvent::SaveRemoteContact {
                        source_id,
                        existing_href,
                        existing_etag,
                        email,
                        display_name,
                        notes,
                        phone,
                        organization,
                        job_title,
                        birthday,
                        groups,
                    } => {
                        this.save_remote_contact(
                            *source_id,
                            existing_href.clone(),
                            existing_etag.clone(),
                            email.clone(),
                            display_name.clone(),
                            notes.clone(),
                            phone.clone(),
                            organization.clone(),
                            job_title.clone(),
                            birthday.clone(),
                            groups.clone(),
                            cx,
                        );
                    }
                    ContactsEvent::DeleteContact(contact_id) => {
                        this.delete_user_contact(*contact_id, cx);
                    }
                    ContactsEvent::DeleteRemoteContact {
                        source_id,
                        href,
                        etag,
                    } => {
                        this.delete_remote_contact(*source_id, href.clone(), etag.clone(), cx);
                    }
                    ContactsEvent::ImportContacts => {
                        this.import_contacts_file(cx);
                    }
                    ContactsEvent::ExportContacts { kind, items } => {
                        this.export_contacts(*kind, items.clone(), cx);
                    }
                },
            );
            self.contacts = Some(entity);
            self.contacts_sub = Some(sub);
        }
        if let Some(ref c) = self.contacts {
            let sources = self.enabled_contact_source_options();
            c.update(cx, |state, _cx| {
                state.set_demo_mode(self.demo_mode);
                state.set_remote_sources(sources);
            });
        }
        self.clear_unmounted_panel_occlusion();
        self.main_view = MainContentView::Contacts;
        // P3：切到联系人页即导航完成，收起浮层侧栏。
        self.close_sidebar_peek();
        self.request_known_contacts(cx);
        cx.notify();
    }

    /// 联系人页「给 TA 写信」：切回三栏并预填收件人。
    pub(super) fn compose_to_contact(
        &mut self,
        email: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_unmounted_panel_occlusion();
        self.main_view = MainContentView::Mail;
        self.start_new_compose(window, cx);
        self.set_recipient_field_text(ComposeAddressField::To, &email, window, cx);
        cx.notify();
    }

    // ---- F-5 用户联系人 CRUD 与导入 / 导出 ----

    /// 保存用户联系人（新建或编辑；去重校验已在联系人页完成）。
    #[allow(clippy::too_many_arguments)]
    pub(super) fn save_user_contact(
        &mut self,
        id: Option<u32>,
        email: String,
        display_name: String,
        notes: String,
        phone: String,
        organization: String,
        job_title: String,
        birthday: String,
        groups: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        if self.demo_mode {
            if let Some(ref c) = self.contacts {
                c.update(cx, |state, cx| {
                    state.set_feedback(false, "演示模式下不支持修改联系人数据库");
                    cx.notify();
                });
            }
            self.push_toast(
                "contacts-demo",
                ToastKind::Info,
                "演示模式下不支持修改联系人数据库",
                None,
                cx,
            );
            cx.notify();
            return;
        }
        if let Some(ref w) = self.worker {
            w.send(MailRequest::SaveUserContact {
                contact: UserContact {
                    id: id.unwrap_or(0),
                    email,
                    display_name,
                    notes,
                    phone,
                    organization,
                    job_title,
                    birthday,
                    groups,
                },
            });
            if let Some(ref c) = self.contacts {
                c.update(cx, |state, cx| {
                    state.set_feedback(true, "已保存联系人");
                    cx.notify();
                });
            }
            self.push_toast(
                "contact-saved",
                ToastKind::Success,
                "已保存联系人",
                None,
                cx,
            );
        }
        cx.notify();
    }

    fn enabled_contact_source_options(&self) -> Vec<RemoteSourceOption> {
        self.prefs
            .contact_sources
            .iter()
            .filter(|s| s.enabled)
            .map(|s| RemoteSourceOption {
                id: s.id,
                name: if s.name.trim().is_empty() {
                    s.server_url.clone()
                } else {
                    s.name.clone()
                },
            })
            .collect()
    }

    /// 向指定 CardDAV 源新建或更新联系人（结果经 WorkerEvent 异步回执）。
    #[allow(clippy::too_many_arguments)]
    pub(super) fn save_remote_contact(
        &mut self,
        source_id: u32,
        existing_href: Option<String>,
        existing_etag: Option<String>,
        email: String,
        display_name: String,
        notes: String,
        phone: String,
        organization: String,
        job_title: String,
        birthday: String,
        groups: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        if self.demo_mode {
            if let Some(ref c) = self.contacts {
                c.update(cx, |state, cx| {
                    state.set_feedback(false, "演示模式下不支持同步远端联系人");
                    cx.notify();
                });
            }
            self.push_toast(
                "contacts-demo",
                ToastKind::Info,
                "演示模式下不支持同步远端联系人",
                None,
                cx,
            );
            cx.notify();
            return;
        }
        if let Some(ref w) = self.worker {
            w.send(MailRequest::SaveRemoteContact {
                source_id,
                existing_href,
                existing_etag,
                contact: UserContact {
                    id: 0,
                    email,
                    display_name,
                    notes,
                    phone,
                    organization,
                    job_title,
                    birthday,
                    groups,
                },
            });
            if let Some(ref c) = self.contacts {
                c.update(cx, |state, cx| {
                    state.set_feedback(true, "正在同步保存联系人至服务器...");
                    cx.notify();
                });
            }
        }
        cx.notify();
    }

    /// 从指定 CardDAV 源删除联系人（结果经 WorkerEvent 异步回执）。
    pub(super) fn delete_remote_contact(
        &mut self,
        source_id: u32,
        href: String,
        etag: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.demo_mode {
            if let Some(ref c) = self.contacts {
                c.update(cx, |state, cx| {
                    state.set_feedback(false, "演示模式下不支持删除远端联系人");
                    cx.notify();
                });
            }
            cx.notify();
            return;
        }
        if let Some(ref w) = self.worker {
            w.send(MailRequest::DeleteRemoteContact {
                source_id,
                href,
                etag,
            });
            if let Some(ref c) = self.contacts {
                c.update(cx, |state, cx| {
                    state.set_feedback(true, "正在从服务器删除联系人...");
                    cx.notify();
                });
            }
        }
        cx.notify();
    }

    /// 删除用户联系人（仅自定义联系人可删，`contact_id` 为行 ID）。
    pub(super) fn delete_user_contact(&mut self, contact_id: u32, cx: &mut Context<Self>) {
        if self.demo_mode {
            if let Some(ref c) = self.contacts {
                c.update(cx, |state, cx| {
                    state.set_feedback(false, "演示模式下不支持删除联系人");
                    cx.notify();
                });
            }
            cx.notify();
            return;
        }
        if let Some(ref w) = self.worker {
            w.send(MailRequest::DeleteUserContact { contact_id });
            if let Some(ref c) = self.contacts {
                c.update(cx, |state, cx| {
                    state.set_feedback(true, "已删除联系人");
                    cx.notify();
                });
            }
            self.push_toast(
                "contact-deleted",
                ToastKind::Success,
                "已删除联系人",
                None,
                cx,
            );
        }
        cx.notify();
    }

    /// 联系人导入：rfd 选择 .vcf / .csv 文件，按内容特征识别格式解析后批量入库。
    pub(super) fn import_contacts_file(&mut self, cx: &mut Context<Self>) {
        if self.demo_mode {
            if let Some(ref c) = self.contacts {
                c.update(cx, |state, cx| {
                    state.set_feedback(false, "演示模式下不支持导入联系人");
                    cx.notify();
                });
            }
            cx.notify();
            return;
        }
        if self.file_dialog_open {
            return;
        }
        self.file_dialog_open = true;
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    let path = rfd::FileDialog::new()
                        .add_filter("联系人文件 (vCard / CSV)", &["vcf", "csv"])
                        .pick_file()?;
                    let text = match std::fs::read_to_string(&path) {
                        Ok(text) => text,
                        Err(e) => return Some(Err(format!("读取联系人文件失败：{e}"))),
                    };
                    // 按扩展名或内容特征（BEGIN:VCARD）识别格式；解析失败的行被跳过。
                    let contacts = if contacts_io::looks_like_vcard(&path, &text) {
                        contacts_io::parse_vcards(&text)
                    } else {
                        contacts_io::parse_csv_contacts(&text)
                    };
                    Some(Ok(contacts))
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.file_dialog_open = false;
                let Some(res) = outcome else {
                    return;
                };
                let contacts = match res {
                    Ok(c) => c,
                    Err(err) => {
                        if let Some(ref c) = app.contacts {
                            let m = err.clone();
                            c.update(cx, |state, cx| {
                                state.set_feedback(false, m);
                                cx.notify();
                            });
                        }
                        app.push_toast("contacts-import-err", ToastKind::Error, err, None, cx);
                        cx.notify();
                        return;
                    }
                };
                if contacts.is_empty() {
                    let msg = "未在文件中找到带邮箱的联系人（支持 vCard 与 CSV）";
                    if let Some(ref c) = app.contacts {
                        c.update(cx, |state, cx| {
                            state.set_feedback(false, msg);
                            cx.notify();
                        });
                    }
                    app.push_toast("contacts-import-empty", ToastKind::Warning, msg, None, cx);
                    cx.notify();
                    return;
                }
                let count = contacts.len();
                if let Some(ref w) = app.worker {
                    if let Some(ref c) = app.contacts {
                        c.update(cx, |state, cx| {
                            state.set_feedback(true, format!("正在导入 {count} 个联系人..."));
                            cx.notify();
                        });
                    }
                    w.send(MailRequest::ImportUserContacts { contacts });
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 联系人导出：把联系人页当前列表写入 vCard / CSV 文件（demo 模式同样可用）。
    pub(super) fn export_contacts(
        &mut self,
        kind: ContactExportKind,
        items: Vec<KnownContact>,
        cx: &mut Context<Self>,
    ) {
        if items.is_empty() {
            if let Some(ref c) = self.contacts {
                c.update(cx, |state, cx| {
                    state.set_feedback(false, "暂无可导出的联系人");
                    cx.notify();
                });
            }
            cx.notify();
            return;
        }
        let count = items.len();
        if self.file_dialog_open {
            return;
        }
        self.file_dialog_open = true;
        let (title, filter_label, filter_exts, default_name) = match kind {
            ContactExportKind::Vcard => (
                "导出 vCard 联系人",
                "vCard 文件",
                &["vcf"][..],
                "contacts.vcf",
            ),
            ContactExportKind::Csv => ("导出 CSV 联系人", "CSV 文件", &["csv"][..], "contacts.csv"),
        };
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    let dest = rfd::FileDialog::new()
                        .set_title(title)
                        .add_filter(filter_label, filter_exts)
                        .set_file_name(default_name)
                        .save_file()?;
                    let user_contacts: Vec<UserContact> = items
                        .iter()
                        .map(|c| UserContact {
                            id: c.id,
                            email: c.email.clone(),
                            display_name: c.name.clone(),
                            notes: c.notes.clone(),
                            phone: c.phone.clone(),
                            organization: c.organization.clone(),
                            job_title: c.job_title.clone(),
                            birthday: c.birthday.clone(),
                            groups: c.groups.clone(),
                        })
                        .collect();
                    let content = match kind {
                        ContactExportKind::Vcard => contacts_io::export_vcards(&user_contacts),
                        ContactExportKind::Csv => contacts_io::export_csv(&user_contacts),
                    };
                    let res = std::fs::write(&dest, content);
                    Some((dest, res))
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.file_dialog_open = false;
                let Some((dest, res)) = outcome else {
                    return;
                };
                match res {
                    Ok(()) => {
                        let msg = format!("已导出 {} 个联系人至 {}", count, dest.display());
                        if let Some(ref c) = app.contacts {
                            let m = msg.clone();
                            c.update(cx, |state, cx| {
                                state.set_feedback(true, m);
                                cx.notify();
                            });
                        }
                        app.push_toast("contacts-exported", ToastKind::Success, msg, None, cx);
                    }
                    Err(e) => {
                        let err = format!("写入联系人文件失败：{e}");
                        if let Some(ref c) = app.contacts {
                            let m = err.clone();
                            c.update(cx, |state, cx| {
                                state.set_feedback(false, m);
                                cx.notify();
                            });
                        }
                        app.push_toast("contacts-export-err", ToastKind::Error, err, None, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 打开统一设置窗口（侧栏菜单 / 命令面板 / Ctrl+,）。
    pub(crate) fn open_preferences(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.app_locked {
            return;
        }
        let tab = if self.prefs.settings_open_accounts {
            PrefTab::MailAccounts
        } else {
            PrefTab::General
        };
        self.open_settings_on_tab(tab, cx);
    }

    /// 打开独立设置窗口并切换到指定分类页。
    pub(crate) fn open_settings_on_tab(&mut self, tab: PrefTab, cx: &mut Context<Self>) {
        self.welcome_settings_popup = false;
        self.open_settings_window(SettingsOpenTarget::Tab(tab), cx);
    }

    pub(super) fn with_settings_window(
        &self,
        cx: &Context<Self>,
        f: impl FnOnce(&mut SettingsWindow, &mut Window, &mut Context<SettingsWindow>) + 'static,
    ) {
        if self.app_locked {
            return;
        }
        let Some((handle, entity)) = self.settings_window.clone() else {
            return;
        };
        cx.spawn(async move |_, cx| {
            cx.update(|cx| {
                let _ = handle.update(cx, |_, window, cx| {
                    entity.update(cx, |win, cx| f(win, window, cx));
                });
            });
        })
        .detach();
    }

    pub(super) fn open_settings_window(
        &mut self,
        target: SettingsOpenTarget,
        cx: &mut Context<Self>,
    ) {
        if self.app_locked || self.settings_window_opening {
            return;
        }
        self.settings_window_opening = true;
        let existing = self.settings_window.clone();
        let initial_prefs = self.prefs.clone();
        let app_entity = cx.entity();

        cx.spawn(async move |this, cx| {
            let outcome: Option<(AnyWindowHandle, Entity<SettingsWindow>)> = cx.update(|cx| {
                if app_entity.read(cx).app_locked {
                    return None;
                }
                if let Some((handle, entity)) = existing {
                    let target_copy = target.clone();
                    let ok = handle.update(cx, |_, window, cx| {
                        window.activate_window();
                        entity.update(cx, |win, cx| match target_copy {
                            SettingsOpenTarget::Tab(tab) => win.select_tab(tab, window, cx),
                            // 任务二：跳转到指定账号编辑 / 新建前先走未保存确认
                            //（保存 / 放弃 / 继续编辑），保存成功后再执行跳转。
                            SettingsOpenTarget::EditAccount(Some(ref cfg)) => {
                                win.request_edit_account_editor(cfg.id, window, cx);
                            }
                            SettingsOpenTarget::EditAccount(None) => {
                                win.request_new_account_editor(window, cx);
                            }
                            SettingsOpenTarget::PresetAccount(idx) => {
                                win.request_preset_account_editor(idx, window, cx);
                            }
                        });
                    });
                    if ok.is_ok() {
                        return Some((handle, entity));
                    }
                }

                let (initial_tab, edit_acc, preset_idx, open_account_editor) = match target {
                    SettingsOpenTarget::Tab(tab) => (tab, None, None, false),
                    SettingsOpenTarget::EditAccount(cfg) => {
                        (PrefTab::MailAccounts, cfg.map(|b| *b), None, true)
                    }
                    SettingsOpenTarget::PresetAccount(idx) => {
                        (PrefTab::MailAccounts, None, Some(idx), true)
                    }
                };

                let centered = Bounds::centered(None, size(px(920.0), px(848.0)), cx);
                let options = WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(centered)),
                    titlebar: Some(TitlebarOptions {
                        title: Some("偏好设置".into()),
                        appears_transparent: true,
                        traffic_light_position: None,
                    }),
                    ..Default::default()
                };
                match gpui_kit::open_window(options, cx, move |window, cx| {
                    window.set_window_title("偏好设置");
                    cx.new(|cx| {
                        SettingsWindow::new(
                            app_entity,
                            SettingsWindowLaunch {
                                initial_prefs,
                                initial_tab,
                                edit_account: edit_acc,
                                preset_idx,
                                open_account_editor,
                            },
                            window,
                            cx,
                        )
                    })
                }) {
                    Ok((handle, entity)) => {
                        #[cfg(target_os = "windows")]
                        crate::apply_window_icon();
                        Some((handle, entity))
                    }
                    Err(_) => None,
                }
            });

            let _ = this.update(cx, |app, cx| {
                app.settings_window_opening = false;
                if app.app_locked {
                    if let Some((handle, _)) = outcome {
                        cx.defer(move |cx| {
                            let _ = handle.update(cx, |_, window, _| window.remove_window());
                        });
                    }
                    return;
                }
                app.settings_window = outcome;
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn clear_settings_window_ref(&mut self) {
        self.settings_window = None;
        self.settings_window_opening = false;
        self.welcome_settings_popup = false;
        self.toast_hub.settings_toasts = WindowToastQueue::default();
    }

    /// 审计第 7 项：隐藏 / 恢复文件夹的唯一保存操作。
    ///
    /// 生效来源是 `AccountConfig.hidden_folders`（键为账号 ID + 远端完整路径）。
    /// 账号表单、右键隐藏与右键恢复都走这里，写入磁盘后完整侧栏与图标窄轨读同一份
    /// 账号配置，两条渲染路径同时刷新。
    pub(crate) fn set_folder_hidden(
        &mut self,
        account_id: u32,
        path: &str,
        hidden: bool,
        cx: &mut Context<Self>,
    ) {
        // 首次操作前先把旧偏好记录迁移走，避免新写入的状态又被旧数据盖回去。
        self.migrate_legacy_hidden_folders(cx);
        let Some(account) = self.accounts.iter_mut().find(|a| a.id == account_id) else {
            return;
        };
        if !account.set_folder_hidden(path, hidden) {
            return;
        }
        let account = account.clone();
        self.save_hidden_folders(&account, cx);
        cx.notify();
    }

    /// 审计第 7 项：取消该账号全部隐藏文件夹（账号右键「显示全部隐藏文件夹」）。
    pub(crate) fn show_all_hidden_folders(&mut self, account_id: u32, cx: &mut Context<Self>) {
        self.migrate_legacy_hidden_folders(cx);
        let Some(account) = self.accounts.iter_mut().find(|a| a.id == account_id) else {
            return;
        };
        if !account.clear_hidden_folders() {
            return;
        }
        let account = account.clone();
        self.save_hidden_folders(&account, cx);
        cx.notify();
    }

    /// 隐藏列表落盘：只改 `accounts.toml` 中该账号的 `hidden_folders`，
    /// 不触碰凭据与其他账号设置。
    pub(super) fn save_hidden_folders(&mut self, account: &AccountConfig, cx: &mut Context<Self>) {
        if self.demo_mode {
            return;
        }
        if let Err(e) = config::upsert_account_in(&config::data_dir(), account.clone()) {
            self.push_settings_or_main_toast(
                "hidden-folders-save-fail",
                ToastKind::Error,
                e,
                None,
                cx,
            );
        }
    }

    /// 审计第 7 项：启动或首次操作时把旧偏好 `prefs.sidebar_hidden_folders`
    /// 按账号合并进 `AccountConfig.hidden_folders` 并去重。
    ///
    /// 只有账号配置成功落盘后才清理旧记录；失败时保留旧记录，下次启动或操作时重试，
    /// 不会出现「旧记录已删、账号配置没写进去」而丢失用户隐藏列表的情况。
    /// 指向已删除账号的旧记录按 mail-core 里的说明（见
    /// [`config::migrate_sidebar_hidden_folders`]）一并丢弃。
    pub(crate) fn migrate_legacy_hidden_folders(&mut self, cx: &mut Context<Self>) {
        if self.demo_mode || self.prefs.sidebar_hidden_folders.is_empty() {
            return;
        }
        let outcome = config::migrate_sidebar_hidden_folders(&mut self.accounts, &self.prefs);
        let pending: Vec<AccountConfig> = self
            .accounts
            .iter()
            .filter(|a| outcome.changed_account_ids.contains(&a.id))
            .cloned()
            .collect();
        let data_dir = config::data_dir();
        let mut failure: Option<String> = None;
        for account in pending {
            if let Err(e) = config::upsert_account_in(&data_dir, account) {
                failure = Some(e);
                break;
            }
        }
        if let Some(e) = failure {
            self.push_settings_or_main_toast(
                "hidden-folders-migrate-fail",
                ToastKind::Error,
                format!("{e}（旧版隐藏文件夹记录已保留，下次启动或操作时重试）"),
                None,
                cx,
            );
            return;
        }
        self.mutate_preferences(cx, config::commit_hidden_folder_migration);
        if outcome.migrated > 0 {
            self.toast_hub.status_line =
                SharedString::from("已把旧版侧栏隐藏文件夹记录迁移到账号设置");
        }
    }

    /// 设置页「试听」：解析当前音色后异步播放，与实际通知共用
    /// [`sound::play`] 入口，可反复点击重听。不做任何偏好写入。
    pub(crate) fn preview_notification_sound(&self) {
        sound::preview(&self.prefs.notification_sound);
    }

    /// 把当前 `self.prefs` 经序列化异步落盘通道写入磁盘。
    pub(super) fn enqueue_preferences_save(&mut self) {
        self.prefs_save_generation = self.prefs_save_generation.wrapping_add(1);
        self.prefs_saver.enqueue(
            self.prefs_save_generation,
            config::data_dir(),
            self.prefs.clone(),
        );
    }

    /// 应用偏好变更并统一触发对应副作用与异步序列化落盘。
    pub(crate) fn mutate_preferences(
        &mut self,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut AppPreferences),
    ) {
        let prev = self.prefs.clone();
        f(&mut self.prefs);
        self.apply_preferences_snapshot(&prev, cx);
    }

    /// 应用偏好变更并经序列化通道原子落盘；落盘失败时回滚内存变更、弹错误提示并返回 `Err`，
    /// 供需要基于落盘结果做内联提示或阻止后续动作的设置页调用。
    pub(crate) fn try_mutate_preferences(
        &mut self,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut AppPreferences),
    ) -> Result<(), String> {
        let prev = self.prefs.clone();
        f(&mut self.prefs);
        self.normalize_preferences_bounds();
        self.prefs_save_generation = self.prefs_save_generation.wrapping_add(1);
        if let Err(e) = self
            .prefs_saver
            .save_sync(config::data_dir(), self.prefs.clone())
        {
            self.prefs = prev;
            self.push_settings_or_main_toast(
                "prefs-save-fail",
                ToastKind::Error,
                e.clone(),
                None,
                cx,
            );
            cx.notify();
            return Err(e);
        }
        self.apply_preferences_side_effects(&prev, cx);
        Ok(())
    }

    pub(super) fn normalize_preferences_bounds(&mut self) {
        self.prefs.ui_text_scale_percent =
            config::clamp_ui_text_scale(self.prefs.ui_text_scale_percent);
        self.prefs.reader_zoom_percent = config::clamp_reader_zoom(self.prefs.reader_zoom_percent);
        self.prefs.app_lock_idle_minutes =
            config::normalize_app_lock_idle_minutes(self.prefs.app_lock_idle_minutes);
        self.prefs.app_lock_background_timeout =
            config::normalize_app_lock_background_timeout(&self.prefs.app_lock_background_timeout)
                .to_string();
    }

    pub(super) fn sync_system_dark_mode(&mut self, system_dark: bool, cx: &mut Context<Self>) {
        if self.system_dark_mode == system_dark {
            return;
        }
        self.system_dark_mode = system_dark;
        let (next_dark, should_apply) =
            resolve_system_appearance_update(self.prefs.dark_mode, self.dark_mode, system_dark);
        if should_apply {
            self.dark_mode = next_dark;
            theme::apply(self.theme_id, self.dark_mode, cx);
            cx.notify();
        }
    }

    pub(super) fn apply_preferences_snapshot(
        &mut self,
        prev: &AppPreferences,
        cx: &mut Context<Self>,
    ) {
        self.normalize_preferences_bounds();
        self.enqueue_preferences_save();
        self.apply_preferences_side_effects(prev, cx);
    }

    pub(super) fn apply_preferences_side_effects(
        &mut self,
        prev: &AppPreferences,
        cx: &mut Context<Self>,
    ) {
        let page_size_changed = self.prefs.page_size != prev.page_size;
        let sync_changed = self.prefs.auto_sync_minutes != prev.auto_sync_minutes;
        let theme_changed =
            self.prefs.theme_id != prev.theme_id || self.prefs.dark_mode != prev.dark_mode;
        let thread_order_changed = self.prefs.thread_newest_first != prev.thread_newest_first;
        let fold_changed =
            self.prefs.effective_fold_messages_mode() != prev.effective_fold_messages_mode();
        let reader_pos_changed = self.prefs.reader_position != prev.reader_position;
        let show_accounts_changed = self.prefs.show_accounts != prev.show_accounts;
        let default_reader_mode_changed =
            self.prefs.reader_default_mode != prev.reader_default_mode;
        let focus_reader_view_changed = self.prefs.focus_reader_view != prev.focus_reader_view;
        let keep_downloads_changed = self.prefs.keep_downloads_days != prev.keep_downloads_days;

        if reader_pos_changed {
            self.reader_position = ReaderPosition::from_key(&self.prefs.reader_position)
                .unwrap_or(ReaderPosition::Right);
        }
        if show_accounts_changed {
            self.show_accounts = self.prefs.show_accounts;
        }
        if theme_changed {
            self.theme_id = theme::static_theme_id(&self.prefs.theme_id);
            self.dark_mode = self.prefs.dark_mode.unwrap_or(self.system_dark_mode);
            theme::apply(self.theme_id, self.dark_mode, cx);
        }
        let prev_locale = crate::i18n::current_locale();
        crate::i18n::set_language_pref(&self.prefs.language);
        let next_locale = crate::i18n::current_locale();
        if self.prefs.language != prev.language || prev_locale != next_locale {
            if let Some(ref tray) = self.tray {
                tray.set_tooltip(crate::tray::format_tray_tooltip(
                    self.unified_unread_count(),
                ));
            }
            cx.refresh_windows();
            self.with_settings_window(cx, |_, _, cx| cx.notify());
        }
        if self.prefs.app_icon != prev.app_icon {
            #[cfg(target_os = "windows")]
            crate::apply_window_icon_for(&self.prefs.app_icon);
            if let Some(ref tray) = self.tray {
                tray.set_icon_png(crate::app_icon_png(&self.prefs.app_icon));
            }
        }
        if sync_changed {
            // 全局轮询间隔改了：各账号的到期时间按新间隔重算（保留已有同步时刻）。
            let now = Instant::now();
            for last in self.list_session.poll_last_sync.values_mut() {
                *last = now;
            }
        }
        if page_size_changed {
            self.reset_list_pagination();
            self.reload_current_page(cx);
        }
        if thread_order_changed {
            let mut rev_dirty = false;
            if let Some(ref mut detail) = self.selected_message {
                if detail.thread_messages.len() > 1 {
                    Arc::make_mut(detail).thread_messages.reverse();
                    rev_dirty = true;
                }
            }
            if rev_dirty {
                self.bump_selected_detail_rev();
            }
        }
        if fold_changed || thread_order_changed {
            let fold_mode = self.prefs.effective_fold_messages_mode().to_string();
            if let Some(ref detail) = self.selected_message {
                self.reader_session.collapsed_thread_cards = compute_default_collapsed_cards(
                    detail,
                    self.prefs.thread_newest_first,
                    &fold_mode,
                );
            }
        }
        // 审计第 9 项：在专注模式内改「简化阅读视图」仍走进入 / 退出专注的
        // 保存与恢复逻辑，退出后回到用户原来的阅读视图。
        if focus_reader_view_changed && self.focus_mode {
            self.sync_focus_reader_view();
        }
        if default_reader_mode_changed && !(self.focus_mode && self.prefs.focus_reader_view) {
            match self.prefs.reader_default_mode.as_str() {
                "on" => self.reader_session.reader_prefer_plain = true,
                "off" => self.reader_session.reader_prefer_plain = false,
                _ => {}
            }
        }
        if keep_downloads_changed && self.prefs.keep_downloads_days > 0 {
            if let Some(ref w) = self.worker {
                w.send(MailRequest::PruneExpiredDownloads {
                    keep_days: self.prefs.keep_downloads_days,
                });
            }
        }
        if self.prefs.use_gravatar != prev.use_gravatar
            || self.prefs.sender_logos != prev.sender_logos
        {
            // 头像来源按新开关重新分层：丢弃旧结论与队列去重，阅读器 / 列表 / HTML 卡片
            // 下一帧统一按新的层级解析。
            crate::ui::avatar::set_source_prefs(self.prefs.use_gravatar, self.prefs.sender_logos);
            self.bump_selected_detail_rev();
        }
        if self.prefs.date_style != prev.date_style || self.prefs.clock_style != prev.clock_style {
            crate::compose_schedule::set_datetime_style(
                &self.prefs.date_style,
                &self.prefs.clock_style,
            );
        }
        if self.prefs.contact_sources != prev.contact_sources {
            if let Some(ref c) = self.contacts {
                let sources = self.enabled_contact_source_options();
                c.update(cx, |state, cx| {
                    state.set_remote_sources(sources);
                    cx.notify();
                });
            }
            if self.main_view == MainContentView::Contacts {
                self.request_known_contacts(cx);
            }
        }
        if self.prefs.clean_links != prev.clean_links {
            crate::webview_host::set_clean_links_enabled(self.prefs.clean_links);
            self.bump_selected_detail_rev();
        }
        // 审计第 8 项：省流总开关变更时同步 worker 内存标志；恢复可后台执行
        // （开关关闭或当前网络非计费）时复用现有调度唤醒续排历史索引。
        if self.prefs.metered_save_data != prev.metered_save_data {
            if let Some(ref w) = self.worker {
                w.send(MailRequest::SetMeteredNetwork {
                    pref_enabled: self.prefs.metered_save_data,
                    metered: self.network_metered(),
                });
            }
            self.maybe_drive_backfill(cx);
        }
        // 审计第 21 项：MCP 偏好变更即时生效 —— 能力开关仅更新共享状态，
        // 启用 / 路径变更重启本地命名管道监听。
        if self.prefs.mcp_enabled != prev.mcp_enabled
            || self.prefs.mcp_socket_path != prev.mcp_socket_path
            || self.prefs.mcp_allow_read != prev.mcp_allow_read
            || self.prefs.mcp_allow_search != prev.mcp_allow_search
            || self.prefs.mcp_allow_draft != prev.mcp_allow_draft
            || self.prefs.mcp_allow_modify_flags != prev.mcp_allow_modify_flags
        {
            self.sync_mcp_server(cx);
        }
        if self.prefs.proxy_mode != prev.proxy_mode
            || self.prefs.manual_proxy_scheme != prev.manual_proxy_scheme
            || self.prefs.manual_proxy_host != prev.manual_proxy_host
            || self.prefs.manual_proxy_port != prev.manual_proxy_port
            || self.prefs.manual_proxy_username != prev.manual_proxy_username
            || self.prefs.manual_proxy_bypass != prev.manual_proxy_bypass
        {
            self.sync_manual_proxy_runtime(cx);
        }
        cx.notify();
    }

    /// 同步手动代理运行时覆盖：非手动模式或演示模式直接同步生效，手动模式在后台读取凭据后校验序号再热更新。
    pub(crate) fn sync_manual_proxy_runtime(&self, cx: &mut Context<Self>) {
        use std::sync::atomic::Ordering;

        let seq = PROXY_SYNC_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
        if !self.prefs.proxy_mode.trim().eq_ignore_ascii_case("manual") || self.demo_mode {
            kitemail_mail_core::proxy::set_manual_proxy_override(
                kitemail_mail_core::proxy::build_manual_proxy_override(&self.prefs, None),
            );
            return;
        }

        cx.spawn(async move |this, cx| {
            let password = cx
                .background_executor()
                .spawn(async move { secrets::load_manual_proxy_password().ok().flatten() })
                .await;
            let _ = this.update(cx, |app, cx| {
                if PROXY_SYNC_SEQ.load(Ordering::SeqCst) != seq {
                    return;
                }
                let mode =
                    kitemail_mail_core::proxy::build_manual_proxy_override(&app.prefs, password);
                kitemail_mail_core::proxy::set_manual_proxy_override(mode);
                app.with_settings_window(cx, |_, _, cx| cx.notify());
                cx.notify();
            });
        })
        .detach();
    }

    /// 凭据落盘或清除完成后立即同步运行时代理覆盖，并使挂起的异步凭据读取失效。
    pub(crate) fn apply_manual_proxy_override_now(
        &self,
        password: Option<String>,
        cx: &mut Context<Self>,
    ) {
        use std::sync::atomic::Ordering;

        let _ = PROXY_SYNC_SEQ.fetch_add(1, Ordering::SeqCst);
        let mode = kitemail_mail_core::proxy::build_manual_proxy_override(&self.prefs, password);
        kitemail_mail_core::proxy::set_manual_proxy_override(mode);
        self.with_settings_window(cx, |_, _, cx| cx.notify());
        cx.notify();
    }

    /// 审计第 21 项：按当前 MCP 偏好同步本地命名管道服务生命周期。
    pub(super) fn sync_mcp_server(&mut self, cx: &mut Context<Self>) {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::sync::Mutex;

        static MCP_SYNC_SEQ: AtomicU64 = AtomicU64::new(0);
        static MCP_LIFECYCLE_LOCK: Mutex<()> = Mutex::new(());
        static MCP_PENDING_SERVER: Mutex<Option<Arc<kitemail_mail_core::mcp::McpServerHandle>>> =
            Mutex::new(None);

        let caps = kitemail_mail_core::mcp::McpCaps::from_prefs(&self.prefs);
        let path = kitemail_mail_core::mcp::normalize_pipe_path(&self.prefs.mcp_socket_path);
        let enabled = self.prefs.mcp_enabled && !self.demo_mode;
        if let Some(srv) = self.mcp.as_ref() {
            srv.set_caps(caps);
            if enabled && srv.status().path == path {
                return;
            }
        }

        let old_srv = self.mcp.take();
        self.mcp_last_error = None;
        if !enabled && old_srv.is_none() && MCP_SYNC_SEQ.load(Ordering::SeqCst) == 0 {
            return;
        }

        let seq = MCP_SYNC_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
        let data_dir = config::data_dir();
        let locked = self.app_locked;

        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    let _lifecycle_guard = MCP_LIFECYCLE_LOCK
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);

                    if let Some(old) = old_srv {
                        old.shutdown();
                        drop(old);
                    }
                    if let Some(unclaimed) = MCP_PENDING_SERVER
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take()
                    {
                        unclaimed.shutdown();
                        drop(unclaimed);
                    }

                    if !enabled || MCP_SYNC_SEQ.load(Ordering::SeqCst) != seq {
                        return None;
                    }

                    let (status_tx, status_rx) = futures::channel::mpsc::unbounded::<()>();
                    let on_status_change: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                        let _ = status_tx.unbounded_send(());
                    });

                    match kitemail_mail_core::mcp::McpServerHandle::start_with_callback(
                        data_dir,
                        path,
                        caps,
                        locked,
                        Some(on_status_change),
                    ) {
                        Ok(srv) => {
                            if MCP_SYNC_SEQ.load(Ordering::SeqCst) != seq {
                                srv.shutdown();
                                drop(srv);
                                return None;
                            }
                            *MCP_PENDING_SERVER
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                                Some(Arc::clone(&srv));
                            Some(Ok((srv, status_rx)))
                        }
                        Err(err) => Some(Err(err)),
                    }
                })
                .await;

            let Some(result) = outcome else {
                return;
            };

            let fallback_srv = result.as_ref().ok().map(|(srv, _)| Arc::clone(srv));
            let update_res = this.update(cx, |app, cx| {
                if MCP_SYNC_SEQ.load(Ordering::SeqCst) != seq {
                    // 已有更新的同步请求，丢弃过期结果；若包含未领用句柄，将由后续任务或退出清理。
                    return;
                }
                match result {
                    Ok((srv, mut status_rx)) => {
                        {
                            let mut pending = MCP_PENDING_SERVER
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            if pending.as_ref().is_some_and(|p| Arc::ptr_eq(p, &srv)) {
                                *pending = None;
                            }
                        }
                        srv.set_locked(app.app_locked);
                        srv.set_caps(kitemail_mail_core::mcp::McpCaps::from_prefs(&app.prefs));
                        app.mcp = Some(srv);
                        app.mcp_last_error = None;
                        app.with_settings_window(cx, |_, _, cx| cx.notify());
                        cx.notify();

                        cx.spawn(async move |this, cx| {
                            use futures::StreamExt as _;
                            while status_rx.next().await.is_some() {
                                while status_rx.try_recv().is_ok() {}
                                let res = this.update(cx, |app, cx| {
                                    app.with_settings_window(cx, |_, _, cx| cx.notify());
                                    cx.notify();
                                });
                                if res.is_err() {
                                    break;
                                }
                            }
                        })
                        .detach();
                    }
                    Err(message) => {
                        app.mcp = None;
                        app.mcp_last_error = Some(SharedString::from(message.clone()));
                        app.push_settings_or_main_toast(
                            "mcp-start-failed",
                            ToastKind::Error,
                            message,
                            None,
                            cx,
                        );
                        app.with_settings_window(cx, |_, _, cx| cx.notify());
                        cx.notify();
                    }
                }
            });

            if update_res.is_err() {
                if let Some(srv) = fallback_srv {
                    let mut pending = MCP_PENDING_SERVER
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if pending.as_ref().is_some_and(|p| Arc::ptr_eq(p, &srv)) {
                        *pending = None;
                    }
                    drop(pending);
                    std::thread::spawn(move || {
                        srv.shutdown();
                    });
                }
            }
        })
        .detach();
    }

    /// 审计第 21 项：把当前锁屏状态同步给 MCP 服务（下一次请求即时生效）。
    pub(crate) fn sync_mcp_lock(&self) {
        if let Some(ref srv) = self.mcp {
            srv.set_locked(self.app_locked);
        }
        if !self.app_locked && crate::single_instance::has_pending_mailto() {
            crate::single_instance::notify_activation_wakeup();
        }
    }

    pub(crate) fn set_push_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.mutate_preferences(cx, |p| p.push_enabled = enabled);
        if let Some(ref w) = self.worker {
            w.send(MailRequest::SetPushEnabled { enabled });
        }
        cx.notify();
    }

    pub(crate) fn set_show_accounts(&mut self, visible: bool, cx: &mut Context<Self>) {
        self.show_accounts = visible;
        self.mutate_preferences(cx, |p| p.show_accounts = visible);
        cx.notify();
    }

    pub(crate) fn clear_body_caches(&mut self, cx: &mut Context<Self>) {
        if self.demo_mode {
            return;
        }
        if self.worker.is_some() {
            self.push_settings_or_main_toast(
                "clear-body-cache",
                ToastKind::Info,
                "正在清理正文缓存...",
                None,
                cx,
            );
            if let Some(ref w) = self.worker {
                w.send(MailRequest::ClearBodyCaches);
            }
        }
        cx.notify();
    }

    pub(crate) fn change_mail_data_dir(
        &mut self,
        target_dir: Option<std::path::PathBuf>,
        mode: MailDirSwitchMode,
        import_accounts: Vec<AccountConfig>,
        cx: &mut Context<Self>,
    ) {
        if self.demo_mode {
            return;
        }
        let Some(ref w) = self.worker else {
            let current_dir = config::resolve_mail_data_dir_in(&config::data_dir());
            self.push_settings_or_main_toast(
                "mail-dir-changed",
                ToastKind::Error,
                "邮件后台服务未就绪，无法切换目录",
                None,
                cx,
            );
            self.with_settings_window(cx, move |win, _, cx| {
                win.on_mail_data_dir_changed(
                    false,
                    &current_dir,
                    "邮件后台服务未就绪，无法切换目录",
                    cx,
                );
            });
            return;
        };
        let label = match mode {
            MailDirSwitchMode::MigrateCurrent => "正在迁移邮件数据并重新加载...",
            MailDirSwitchMode::ReuseExisting => "正在切换邮件存储目录并重新加载...",
        };
        self.mail_dir_switching = true;
        self.mail_dir_switching_label = SharedString::from(label);
        self.toast_hub.status_line = self.mail_dir_switching_label.clone();
        w.reset_read_cache();
        w.send(MailRequest::ChangeMailDataDir {
            target_dir,
            mode,
            import_accounts,
        });
        cx.notify();
    }

    pub(crate) fn import_discovered_accounts(
        &mut self,
        import_accounts: Vec<AccountConfig>,
        cx: &mut Context<Self>,
        on_done: impl FnOnce(Result<usize, String>, &mut gpui_kit::AsyncApp) + 'static,
    ) {
        if self.demo_mode {
            cx.spawn(async move |_, cx| {
                on_done(Ok(0), cx);
            })
            .detach();
            return;
        }
        let data_dir = config::data_dir();
        cx.spawn(async move |this, cx| {
            let io_res = cx
                .background_executor()
                .spawn(async move {
                    let existing = config::load_accounts_in(&data_dir)?;
                    let (merged, added) = kitemail_mail_core::cache::merge_imported_accounts(
                        &existing,
                        &import_accounts,
                    );
                    if added == 0 {
                        return Ok(None);
                    }
                    let _verified = config::validate_discovered_account_import(
                        &data_dir,
                        &existing,
                        &import_accounts,
                        &merged,
                    )?;
                    config::save_accounts_in(&data_dir, &merged)?;
                    config::register_known_data_dir(&data_dir);
                    Ok::<Option<(Vec<AccountConfig>, usize)>, String>(Some((merged, added)))
                })
                .await;

            let callback_res = match io_res {
                Ok(Some((merged, added))) => {
                    let _ = this.update(cx, |app, cx| {
                        if app.demo_mode {
                            return;
                        }
                        app.accounts = merged;
                        if !app
                            .accounts
                            .iter()
                            .any(|a| a.id == app.compose_account_id && a.enabled)
                        {
                            if let Some(first) = app
                                .accounts
                                .iter()
                                .find(|a| a.enabled)
                                .or_else(|| app.accounts.first())
                            {
                                app.compose_account_id = first.id;
                            }
                        }
                        if !app.accounts.is_empty() && app.right_mode == RightPaneMode::Welcome {
                            app.right_mode = RightPaneMode::Reader;
                        }
                        app.selected_folder_id = UNIFIED_INBOX_FOLDER_ID;
                        app.current_view = CurrentView::UnifiedInbox;
                        app.reset_list_pagination();
                        app.list_session.backfill.on_scope_refresh();
                        if let Some(ref w) = app.worker {
                            w.reset_read_cache();
                            w.send(MailRequest::SetPushEnabled {
                                enabled: app.prefs.push_enabled,
                            });
                            w.send(MailRequest::LoadAllCached);
                        }
                        app.push_settings_or_main_toast(
                            "import-discovered-accounts",
                            ToastKind::Success,
                            format!("已导入 {added} 个关联账号配置，正在加载本地邮件..."),
                            None,
                            cx,
                        );
                        cx.notify();
                    });
                    Ok(added)
                }
                Ok(None) => Ok(0),
                Err(err) => Err(err),
            };
            on_done(callback_res, cx);
        })
        .detach();
    }

    pub(crate) fn apply_imported_backup(
        &mut self,
        bundle: SettingsBackupBundle,
        cx: &mut Context<Self>,
        on_done: impl FnOnce(Result<usize, String>, &mut gpui_kit::AsyncApp) + 'static,
    ) {
        if self.demo_mode {
            let msg = "演示模式下不允许导入配置备份".to_string();
            self.push_settings_or_main_toast(
                "import-backup-demo",
                ToastKind::Info,
                msg.clone(),
                None,
                cx,
            );
            cx.spawn(async move |_, cx| {
                on_done(Err(msg), cx);
            })
            .detach();
            return;
        }
        let prefs_saver = self.prefs_saver.clone();
        let data_dir = config::data_dir();
        cx.spawn(async move |this, cx| {
            let io_res = cx
                .background_executor()
                .spawn(async move {
                    prefs_saver.flush();
                    let (sanitized_prefs, count) =
                        config::import_settings_bundle_in(&data_dir, &bundle)?;
                    Ok::<(AppPreferences, Vec<AccountConfig>, usize), String>((
                        sanitized_prefs,
                        bundle.accounts,
                        count,
                    ))
                })
                .await;

            let mut aborted_demo = false;
            let callback_res = match io_res {
                Ok((sanitized_prefs, accounts, count)) => {
                    let _ = this.update(cx, |app, cx| {
                        if app.demo_mode {
                            aborted_demo = true;
                            return;
                        }
                        let prev = app.prefs.clone();
                        app.prefs = sanitized_prefs;
                        app.accounts = accounts;
                        if !app
                            .accounts
                            .iter()
                            .any(|a| a.id == app.compose_account_id && a.enabled)
                        {
                            if let Some(first) = app
                                .accounts
                                .iter()
                                .find(|a| a.enabled)
                                .or_else(|| app.accounts.first())
                            {
                                app.compose_account_id = first.id;
                            }
                        }
                        if app.accounts.is_empty() {
                            app.right_mode = RightPaneMode::Welcome;
                        } else if app.right_mode == RightPaneMode::Welcome {
                            app.right_mode = RightPaneMode::Reader;
                        }
                        app.clear_selected_message();
                        app.selected_message_ids.clear();
                        app.selection_anchor_id = None;
                        app.active_smart_folder_id = None;
                        app.active_tag_filter = None;
                        app.folders_by_account.clear();
                        app.selected_folder_id = UNIFIED_INBOX_FOLDER_ID;
                        app.current_view = CurrentView::UnifiedInbox;
                        app.reset_list_pagination();
                        app.list_session.backfill.on_scope_refresh();
                        if let Some(ref w) = app.worker {
                            w.reset_read_cache();
                            w.send(MailRequest::SetPushEnabled {
                                enabled: app.prefs.push_enabled,
                            });
                            w.send(MailRequest::LoadAllCached);
                        }
                        app.apply_preferences_snapshot(&prev, cx);
                        app.push_settings_or_main_toast(
                            "import-backup",
                            ToastKind::Success,
                            format!("已导入配置备份（{count} 个账号配置）"),
                            None,
                            cx,
                        );
                    });
                    if aborted_demo {
                        Err("演示模式下不允许导入配置备份".to_string())
                    } else {
                        Ok(count)
                    }
                }
                Err(err) => Err(err),
            };
            on_done(callback_res, cx);
        })
        .detach();
    }

    /// 关闭当前浮层并卸载对应实体（命令面板 / 快捷键 / 关于）。
    pub(crate) fn close_modal(&mut self, cx: &mut Context<Self>) {
        self.active_modal = ActiveModal::None;
        self.palette = None;
        self.palette_sub = None;
        cx.notify();
    }

    /// 打开命令面板浮层（侧栏菜单 / Ctrl+K）；`actions_only` 为 true 时
    /// 预填 `>` 仅筛选操作命令（Ctrl+Shift+K，对齐原版「actions only」）。
    pub(crate) fn open_command_palette(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        actions_only: bool,
    ) {
        self.active_modal = ActiveModal::CommandPalette;
        if self.palette.is_none() {
            let commands = self.palette_commands();
            let entity = cx.new(|cx| CommandPaletteState::new(window, cx, commands, actions_only));
            let sub = cx.subscribe_in(
                &entity,
                window,
                |this, _palette, event: &CommandPaletteEvent, window, cx| match event {
                    CommandPaletteEvent::CommandExecuted(command) => {
                        this.execute_palette_command(*command, window, cx);
                    }
                    CommandPaletteEvent::Closed => this.close_modal(cx),
                },
            );
            self.palette = Some(entity);
            self.palette_sub = Some(sub);
        }
        let names = self.palette_folder_names();
        if let Some(ref p) = self.palette {
            p.update(cx, |state, _cx| state.set_folder_names(names));
        }
        cx.notify();
    }

    /// 固定命令 + 选中邮件操作 + 统一视图 / 联系人 / 附件入口 +
    /// 遍历 folders_by_account 生成的文件夹跳转命令。
    pub(super) fn palette_commands(&self) -> Vec<PaletteCommand> {
        let mut commands = vec![
            PaletteCommand::NewCompose,
            PaletteCommand::RefreshAll,
            PaletteCommand::ToggleUnifiedInbox,
            PaletteCommand::OpenAccountSettings,
            PaletteCommand::OpenPreferences,
            PaletteCommand::ToggleTheme,
        ];
        // 对当前选中邮件的操作：无选中时不显示（对齐原版 acts_on_selection）；
        // 归档 / 删除仅真实账号可用（demo 模式下右键菜单同样隐藏）。
        if self.selected_message.is_some() {
            commands.push(PaletteCommand::ReplySelected);
            commands.push(PaletteCommand::MarkUnreadSelected);
            commands.push(PaletteCommand::ToggleStarSelected);
            if !self.demo_mode {
                commands.push(PaletteCommand::ArchiveSelected);
                commands.push(PaletteCommand::DeleteSelected);
            }
        }
        // 统一视图与联系人 / 附件入口（原版命令面板的 go-to 分组）。
        commands.push(PaletteCommand::GoStarred);
        commands.push(PaletteCommand::GoSent);
        commands.push(PaletteCommand::GoDrafts);
        commands.push(PaletteCommand::GoArchive);
        commands.push(PaletteCommand::OpenContacts);
        commands.push(PaletteCommand::OpenGallery);
        for (account_id, folder) in
            palette_visible_folders(&self.accounts, &self.folders_by_account)
        {
            commands.push(PaletteCommand::GoFolder {
                account_id,
                folder_id: folder.id,
            });
        }
        commands
    }

    /// GoFolder 命令的显示名（多账号时带账号前缀）。
    pub(super) fn palette_folder_names(&self) -> Vec<(u32, u32, String)> {
        let multi_account = self.accounts.iter().filter(|a| a.enabled).count() > 1;
        palette_visible_folders(&self.accounts, &self.folders_by_account)
            .map(|(account_id, folder)| {
                let account_label = self.account_label_for(account_id);
                let name = if multi_account {
                    format!("{account_label} / {}", folder.name)
                } else {
                    folder.name.clone()
                };
                (account_id, folder.id, name)
            })
            .collect()
    }

    /// 分发命令面板选中的命令到现有动作。
    pub(super) fn execute_palette_command(
        &mut self,
        command: PaletteCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match command {
            PaletteCommand::NewCompose => {
                self.main_view = MainContentView::Mail;
                self.start_new_compose(window, cx);
            }
            PaletteCommand::RefreshAll => {
                self.main_view = MainContentView::Mail;
                self.refresh_all(cx);
            }
            PaletteCommand::ToggleUnifiedInbox => {
                self.main_view = MainContentView::Mail;
                self.select_unified_view(CurrentView::UnifiedInbox, cx);
            }
            PaletteCommand::OpenAccountSettings => {
                self.close_modal(cx);
                self.open_account_manager(cx);
                return;
            }
            PaletteCommand::OpenPreferences => {
                // 先关闭命令面板再打开偏好设置，避免下方 close_modal 误关刚打开的偏好设置。
                self.close_modal(cx);
                self.main_view = MainContentView::Mail;
                self.open_preferences(window, cx);
                return;
            }
            PaletteCommand::ToggleTheme => {
                self.toggle_theme(cx);
            }
            PaletteCommand::GoStarred => {
                self.main_view = MainContentView::Mail;
                self.select_unified_view(CurrentView::Starred, cx);
            }
            PaletteCommand::GoSent => {
                self.main_view = MainContentView::Mail;
                self.select_unified_view(CurrentView::Sent, cx);
            }
            PaletteCommand::GoDrafts => {
                self.main_view = MainContentView::Mail;
                self.select_unified_view(CurrentView::Drafts, cx);
            }
            PaletteCommand::GoArchive => {
                self.main_view = MainContentView::Mail;
                self.select_unified_view(CurrentView::Archive, cx);
            }
            PaletteCommand::OpenContacts => {
                self.close_modal(cx);
                self.open_contacts(window, cx);
                return;
            }
            PaletteCommand::OpenGallery => {
                self.close_modal(cx);
                self.open_gallery(window, cx);
                return;
            }
            PaletteCommand::ReplySelected => {
                let Some(detail) = self.selected_message.clone() else {
                    return;
                };
                self.close_modal(cx);
                self.main_view = MainContentView::Mail;
                self.start_reply(&detail, window, cx);
                return;
            }
            PaletteCommand::ArchiveSelected => {
                self.archive_selected(cx);
            }
            PaletteCommand::DeleteSelected => {
                self.delete_selected(cx);
            }
            PaletteCommand::MarkUnreadSelected => {
                let Some(detail) = self.selected_message.clone() else {
                    return;
                };
                self.set_row_seen(
                    detail.account_id,
                    detail.id,
                    detail.uid,
                    detail.folder_path.clone(),
                    false,
                    cx,
                );
            }
            PaletteCommand::ToggleStarSelected => {
                let Some(detail) = self.selected_message.clone() else {
                    return;
                };
                self.toggle_flagged(&detail, cx);
            }
            PaletteCommand::GoFolder {
                account_id,
                folder_id,
            } => {
                self.main_view = MainContentView::Mail;
                let folder_path = self
                    .folders_by_account
                    .get(&account_id)
                    .and_then(|folders| folders.iter().find(|f| f.id == folder_id))
                    .map(|folder| folder.path.clone())
                    .unwrap_or_default();
                self.select_folder(account_id, folder_id, folder_path, cx);
            }
        }
        self.close_modal(cx);
    }

    /// 凭据管理器读取异常时，由锁屏界面或隐私设置页触发的重试读取方法。
    ///
    /// - 再次读取失败时严禁清除持久化锁定标记，继续保持 Fail-Closed 锁定与错误提示；
    /// - 读取到已有哈希时恢复解锁输入框；
    /// - 仅当返回 `Ok(None)`（凭据管理器明确无锁屏密码）时才清理持久化标记并允许进入主界面。
    pub(crate) fn reload_app_lock_hash(&mut self, cx: &mut Context<Self>) {
        if self.demo_mode || self.lock_verifying {
            return;
        }
        self.lock_verifying = true;
        cx.notify();

        let data_dir = config::data_dir();
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    let load_result = secrets::load_app_lock_hash();
                    let persisted_locked = app_lock::is_lock_persisted_in(&data_dir);
                    let resolution = resolve_startup_app_lock(load_result, persisted_locked);
                    if resolution.should_clear_persisted {
                        let _ = app_lock::set_lock_persisted_in(&data_dir, false);
                    }
                    resolution
                })
                .await;

            let _ = this.update(cx, |app, cx| {
                app.lock_verifying = false;
                if let Some(err) = outcome.error {
                    let formatted = format_app_lock_load_error(&err);
                    crate::app_log::log("WARN", "app_lock", &formatted);
                    app.lock_error = Some(SharedString::from(formatted.clone()));
                    if !app.app_locked {
                        app.push_settings_or_main_toast(
                            "app-lock-load-err",
                            ToastKind::Warning,
                            formatted,
                            None,
                            cx,
                        );
                    }
                } else if let Some(hash) = outcome.hash {
                    app.app_lock.app_lock_hash = Some(hash);
                    if let Some(ref tray) = app.tray {
                        tray.set_lock_enabled(true);
                    }
                    app.lock_error = None;
                    if app.app_locked {
                        app.lock_input_needs_focus = true;
                    } else {
                        app.push_settings_or_main_toast(
                            "app-lock-load-err",
                            ToastKind::Success,
                            "已重新读取锁屏密码配置",
                            None,
                            cx,
                        );
                    }
                } else {
                    app.app_lock.app_lock_hash = None;
                    if let Some(ref tray) = app.tray {
                        tray.set_lock_enabled(false);
                    }
                    app.lock_error = None;
                    if app.app_locked {
                        app.app_locked = false;
                        app.sync_mcp_lock();
                        app.app_lock.lock_failed_attempts = 0;
                        app.lock_cooldown_until = None;
                        app.app_lock.lock_tracker.reset_after_unlock(Instant::now());
                        app.restore_settings_window_after_unlock(cx);
                        if std::mem::take(&mut app.app_lock.restore_detached_compose_on_unlock) {
                            app.pop_out_compose(cx);
                        }
                    }
                }
                app.with_settings_window(cx, |_, _, cx| cx.notify());
                cx.notify();
            });
        })
        .detach();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StartupAppLockResolution {
    pub(super) hash: Option<String>,
    pub(super) locked: bool,
    pub(super) should_clear_persisted: bool,
    pub(super) error: Option<String>,
}

pub(super) fn format_app_lock_load_error(err: &str) -> String {
    format!("无法读取 Windows 凭据管理器中的锁屏密码：{err}")
}

/// 启动或重试阶段根据「凭据管理器读取结果 + 持久化锁定标记」判定初始锁定状态。
///
/// 遇到 `Err(_)` 时严禁清除持久化锁定标记：若上次退出处于锁定态，必须 Fail-Closed 保持锁定。
pub(super) fn resolve_startup_app_lock(
    load_result: Result<Option<String>, String>,
    persisted_locked: bool,
) -> StartupAppLockResolution {
    match load_result {
        Ok(Some(hash)) => StartupAppLockResolution {
            hash: Some(hash),
            locked: persisted_locked,
            should_clear_persisted: false,
            error: None,
        },
        Ok(None) => StartupAppLockResolution {
            hash: None,
            locked: false,
            should_clear_persisted: persisted_locked,
            error: None,
        },
        Err(err) => StartupAppLockResolution {
            hash: None,
            locked: persisted_locked,
            should_clear_persisted: false,
            error: Some(err),
        },
    }
}

#[cfg(windows)]
fn query_windows_app_paths(exe_name: &str) -> Vec<std::path::PathBuf> {
    use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE};
    use winreg::RegKey;

    let subkey = format!(
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\{}",
        exe_name
    );
    let mut out = Vec::new();
    for root_hkey in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
        let root = RegKey::predef(root_hkey);
        if let Ok(key) = root.open_subkey_with_flags(&subkey, KEY_QUERY_VALUE) {
            if let Ok(raw) = key.get_value::<String, _>("") {
                let trimmed = raw.trim().trim_matches('"').trim();
                if !trimmed.is_empty() {
                    out.push(std::path::PathBuf::from(trimmed));
                }
            }
        }
    }
    out
}

#[cfg(not(windows))]
fn query_windows_app_paths(_exe_name: &str) -> Vec<std::path::PathBuf> {
    Vec::new()
}

/// 命令面板账号启用判定（未命中配置账号时按可见处理，兼容演示模式）。
fn palette_account_enabled(accounts: &[AccountConfig], account_id: u32) -> bool {
    accounts
        .iter()
        .find(|a| a.id == account_id)
        .map(|a| a.enabled)
        .unwrap_or(true)
}

/// 命令面板可见账号文件夹枚举（供 `palette_commands` 与 `palette_folder_names` 共用）。
fn palette_visible_folders<'a>(
    accounts: &'a [AccountConfig],
    folders_by_account: &'a BTreeMap<u32, Vec<FolderSummary>>,
) -> impl Iterator<Item = (u32, &'a FolderSummary)> {
    folders_by_account
        .iter()
        .filter(|(&account_id, _)| palette_account_enabled(accounts, account_id))
        .flat_map(|(&account_id, folders)| folders.iter().map(move |folder| (account_id, folder)))
}

fn resolve_browser_candidates(mode: &str) -> Vec<std::path::PathBuf> {
    let (exe_name, rel_subpath) = match mode {
        "edge" => ("msedge.exe", r"Microsoft\Edge\Application\msedge.exe"),
        "chrome" => ("chrome.exe", r"Google\Chrome\Application\chrome.exe"),
        "firefox" => ("firefox.exe", r"Mozilla Firefox\firefox.exe"),
        _ => return Vec::new(),
    };
    let mut paths = query_windows_app_paths(exe_name);
    for env_var in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
        if let Some(base) = std::env::var_os(env_var).filter(|v| !v.is_empty()) {
            paths.push(std::path::PathBuf::from(base).join(rel_subpath));
        }
    }
    paths
}

#[cfg(test)]
mod app_lock_startup_tests {
    use super::*;

    #[test]
    fn resolves_present_hash_with_persisted_true_and_false() {
        let locked = resolve_startup_app_lock(Ok(Some("hash-1".to_string())), true);
        assert_eq!(
            locked,
            StartupAppLockResolution {
                hash: Some("hash-1".to_string()),
                locked: true,
                should_clear_persisted: false,
                error: None,
            }
        );

        let unlocked = resolve_startup_app_lock(Ok(Some("hash-1".to_string())), false);
        assert_eq!(
            unlocked,
            StartupAppLockResolution {
                hash: Some("hash-1".to_string()),
                locked: false,
                should_clear_persisted: false,
                error: None,
            }
        );
    }

    #[test]
    fn resolves_absent_hash_and_clears_stale_persisted_flag() {
        let stale = resolve_startup_app_lock(Ok(None), true);
        assert_eq!(
            stale,
            StartupAppLockResolution {
                hash: None,
                locked: false,
                should_clear_persisted: true,
                error: None,
            }
        );

        let clean = resolve_startup_app_lock(Ok(None), false);
        assert_eq!(
            clean,
            StartupAppLockResolution {
                hash: None,
                locked: false,
                should_clear_persisted: false,
                error: None,
            }
        );
    }

    #[test]
    fn fails_closed_on_credential_error_without_clearing_persisted_flag() {
        let fail_closed =
            resolve_startup_app_lock(Err("credential vault unavailable".to_string()), true);
        assert_eq!(
            fail_closed,
            StartupAppLockResolution {
                hash: None,
                locked: true,
                should_clear_persisted: false,
                error: Some("credential vault unavailable".to_string()),
            }
        );

        let unlocked_with_err =
            resolve_startup_app_lock(Err("credential vault unavailable".to_string()), false);
        assert_eq!(
            unlocked_with_err,
            StartupAppLockResolution {
                hash: None,
                locked: false,
                should_clear_persisted: false,
                error: Some("credential vault unavailable".to_string()),
            }
        );
    }

    #[test]
    fn system_appearance_update_only_reapplies_when_following_system() {
        assert_eq!(
            resolve_system_appearance_update(None, false, true),
            (true, true)
        );
        assert_eq!(
            resolve_system_appearance_update(None, true, true),
            (true, false)
        );
        assert_eq!(
            resolve_system_appearance_update(Some(false), false, true),
            (false, false)
        );
        assert_eq!(
            resolve_system_appearance_update(Some(true), true, false),
            (true, false)
        );
    }

    #[test]
    fn palette_filters_out_disabled_accounts_consistently() {
        let enabled_acc = AccountConfig {
            id: 1,
            enabled: true,
            ..AccountConfig::default()
        };
        let disabled_acc = AccountConfig {
            id: 2,
            enabled: false,
            ..AccountConfig::default()
        };
        let accounts = vec![enabled_acc, disabled_acc];

        let mut folders_by_account = BTreeMap::new();
        folders_by_account.insert(
            1,
            vec![FolderSummary {
                id: 10,
                account_id: 1,
                name: "收件箱".to_string(),
                path: "INBOX".to_string(),
                unread_count: 0,
                total_count: 0,
                has_more_remote: false,
            }],
        );
        folders_by_account.insert(
            2,
            vec![FolderSummary {
                id: 20,
                account_id: 2,
                name: "已停用收件箱".to_string(),
                path: "INBOX".to_string(),
                unread_count: 0,
                total_count: 0,
                has_more_remote: false,
            }],
        );
        folders_by_account.insert(
            99,
            vec![FolderSummary {
                id: 990,
                account_id: 99,
                name: "演示收件箱".to_string(),
                path: "INBOX".to_string(),
                unread_count: 0,
                total_count: 0,
                has_more_remote: false,
            }],
        );

        let visible: Vec<(u32, u32)> = palette_visible_folders(&accounts, &folders_by_account)
            .map(|(acc_id, f)| (acc_id, f.id))
            .collect();
        assert_eq!(visible, vec![(1, 10), (99, 990)]);
    }
}
