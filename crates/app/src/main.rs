//! Native Windows GPUI desktop client for Hylki — program entry point.
//!
//! 按方案文档第一节的目录拆分，本文件仅保留程序入口：
//! `--demo` 参数解析、偏好加载与初始主题安装、WindowOptions（默认 1280x800）、
//! 全局快捷键绑定（方案文档五.3）并启动 [`app::HylkiApp`]。全局状态机在
//! `app.rs`，主题系统在 `theme.rs`，三栏与全局视图在 `ui/`（sidebar /
//! message_list / reader / gallery / contacts / preferences / command_palette）。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod app_log;
mod autostart;
mod compose_clipboard;
mod compose_schedule;
pub mod i18n;
mod network_cost;
mod reader_thread_doc;
mod single_instance;
mod sound;
mod sysnotify;
mod theme;
mod tray;
mod ui;
mod webview_dark;
#[cfg(windows)]
mod webview_host;
mod win_idle;

use std::borrow::Cow;

use gpui_kit::assets::AllAssets;
use gpui_kit::{
    px, size, AppContext, AssetSource, Bounds, KeyBinding, Result, SharedString, TitlebarOptions,
    WindowBounds, WindowOptions,
};
use kitemail_mail_core::config;

use crate::app::{
    CloseOverlay, CloseSettingsWindow, DeleteSelectedMessage, FocusSearch, HylkiApp, LockApp,
    NewCompose, OpenCommandPalette, OpenCommandPaletteActions, OpenPreferences,
    OpenShortcutsWindow, QuitApp, RefreshAllAccounts, ReplyAllCurrent, ReplyCurrent,
    SaveComposeDraft, SelectAllMessages, SelectNextMessage, SelectPrevMessage, SendCompose,
    SetReaderPositionBelow, SetReaderPositionHidden, SetReaderPositionRight, SingleKeyArchive,
    SingleKeyBackToList, SingleKeyCompose, SingleKeyDelete, SingleKeyForward, SingleKeyMarkSpam,
    SingleKeyNextCard, SingleKeyNextMessage, SingleKeyPrevCard, SingleKeyPrevMessage,
    SingleKeyReply, SingleKeyReplyAll, SingleKeyToggleRead, SingleKeyToggleStar,
    ToggleAccountsList, ToggleFocusMode, ToggleFullscreen, ToggleTagShortcut1, ToggleTagShortcut2,
    ToggleTagShortcut3, ToggleTagShortcut4, ToggleTagShortcut5, ToggleTagShortcut6,
    ToggleTagShortcut7, ToggleTagShortcut8, ToggleTagShortcut9, UndoLastMove, ViewMessageSource,
    ZoomIn, ZoomOut, ZoomReset,
};

const KITEMAIL_WORDMARK_BLACK: &[u8] =
    include_bytes!("../../../data/welcome/kitemail-wordmark-black.png");
const KITEMAIL_WORDMARK_WHITE: &[u8] =
    include_bytes!("../../../data/welcome/kitemail-wordmark-white.png");
const BRAND_ASSETS: &[(&str, &[u8])] = &[
    (
        "brands/qq.png",
        include_bytes!("../../../data/brands/qq.png"),
    ),
    (
        "brands/netease163.png",
        include_bytes!("../../../data/brands/netease163.png"),
    ),
    (
        "brands/netease126.png",
        include_bytes!("../../../data/brands/netease126.png"),
    ),
    (
        "brands/exmail.png",
        include_bytes!("../../../data/brands/exmail.png"),
    ),
    (
        "brands/aliyun_qiye.png",
        include_bytes!("../../../data/brands/aliyun_qiye.png"),
    ),
    (
        "brands/outlook.png",
        include_bytes!("../../../data/brands/outlook.png"),
    ),
    (
        "brands/gmail.png",
        include_bytes!("../../../data/brands/gmail.png"),
    ),
    (
        "brands/icloud.png",
        include_bytes!("../../../data/brands/icloud.png"),
    ),
    (
        "brands/yahoo.png",
        include_bytes!("../../../data/brands/yahoo.png"),
    ),
    (
        "brands/proton.png",
        include_bytes!("../../../data/brands/proton.png"),
    ),
    (
        "brands/fastmail.png",
        include_bytes!("../../../data/brands/fastmail.png"),
    ),
    (
        "brands/aol.png",
        include_bytes!("../../../data/brands/aol.png"),
    ),
    (
        "brands/zoho.png",
        include_bytes!("../../../data/brands/zoho.png"),
    ),
    (
        "brands/gmx.png",
        include_bytes!("../../../data/brands/gmx.png"),
    ),
    (
        "brands/yandex.png",
        include_bytes!("../../../data/brands/yandex.png"),
    ),
    (
        "brands/mailcom.png",
        include_bytes!("../../../data/brands/mailcom.png"),
    ),
    (
        "brands/stalwart.png",
        include_bytes!("../../../data/brands/stalwart.png"),
    ),
];

// GPUI Kit 给文本控件设置 `Input` 键盘上下文。匹配阶段就让出这些按键，
// 文本控件才能收到字母和标点。
const OUTSIDE_TEXT_INPUT: Option<&str> = Some("!Input");
#[cfg(target_os = "windows")]
pub(crate) const APP_ICON_PNG: &[u8] =
    include_bytes!("../../../data/icons/hicolor/256x256/apps/co.hyprlab.Hylki.png");
#[cfg(target_os = "windows")]
const APP_ICON_MIDNIGHT_PNG: &[u8] = include_bytes!("../../../data/icons/variants/midnight.png");
#[cfg(target_os = "windows")]
const APP_ICON_EMERALD_PNG: &[u8] = include_bytes!("../../../data/icons/variants/emerald.png");
#[cfg(target_os = "windows")]
const APP_ICON_AMBER_PNG: &[u8] = include_bytes!("../../../data/icons/variants/amber.png");
#[cfg(not(target_os = "windows"))]
pub(crate) const APP_ICON_PNG: &[u8] = &[];

/// 按变体 ID 返回嵌入的应用图标 PNG 字节切片（非 Windows 返回空切片）。
pub(crate) fn app_icon_png(icon_id: &str) -> &'static [u8] {
    #[cfg(target_os = "windows")]
    {
        match kitemail_mail_core::config::normalize_app_icon(icon_id) {
            "midnight" => APP_ICON_MIDNIGHT_PNG,
            "emerald" => APP_ICON_EMERALD_PNG,
            "amber" => APP_ICON_AMBER_PNG,
            _ => APP_ICON_PNG,
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = icon_id;
        &[]
    }
}

const DEFAULT_WINDOW_WIDTH: f32 = 1280.0;
const DEFAULT_WINDOW_HEIGHT: f32 = 800.0;
const MIN_WINDOW_WIDTH: f32 = 640.0;
const MIN_WINDOW_HEIGHT: f32 = 480.0;
const MAX_WINDOW_WIDTH: f32 = 7680.0;
const MAX_WINDOW_HEIGHT: f32 = 4320.0;

/// 从持久化偏好解析初始窗口逻辑尺寸（异常/缺失值回落默认 1280x800）。
fn resolve_window_size(prefs: &config::AppPreferences) -> (f32, f32) {
    match (prefs.window_width, prefs.window_height) {
        (Some(w), Some(h)) if w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0 => (
            w.clamp(MIN_WINDOW_WIDTH, MAX_WINDOW_WIDTH),
            h.clamp(MIN_WINDOW_HEIGHT, MAX_WINDOW_HEIGHT),
        ),
        _ => (DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT),
    }
}

/// 组合 GPUI Kit 完整 Lucide 图标库与 Hylki 内嵌欢迎页 Logo 资源。
struct HylkiAssets;

impl AssetSource for HylkiAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        match path {
            "welcome/kitemail-wordmark-black.png" => {
                Ok(Some(Cow::Borrowed(KITEMAIL_WORDMARK_BLACK)))
            }
            "welcome/kitemail-wordmark-white.png" => {
                Ok(Some(Cow::Borrowed(KITEMAIL_WORDMARK_WHITE)))
            }
            _ => {
                if let Some((_, bytes)) = BRAND_ASSETS
                    .iter()
                    .find(|(asset_path, _)| *asset_path == path)
                {
                    return Ok(Some(Cow::Borrowed(bytes)));
                }
                AllAssets.load(path)
            }
        }
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut items = AllAssets.list(path)?;
        for extra in [
            "welcome/kitemail-wordmark-black.png",
            "welcome/kitemail-wordmark-white.png",
        ]
        .into_iter()
        .chain(BRAND_ASSETS.iter().map(|(asset_path, _)| *asset_path))
        {
            if extra.starts_with(path) {
                items.push(extra.into());
            }
        }
        Ok(items)
    }
}

#[cfg(target_os = "windows")]
static ACTIVE_APP_ICON: std::sync::Mutex<&'static str> = std::sync::Mutex::new("default");

/// 在 Windows 运行时把指定变体的 256×256 PNG 图标直接设置给当前 UI 线程的顶层窗口，
/// 覆盖窗口左上角标题栏、任务栏与 Alt+Tab 图标（Vista+ CreateIconFromResourceEx 原生支持 PNG）。
#[cfg(target_os = "windows")]
pub(crate) fn apply_window_icon_for(icon_id: &str) {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    use windows::core::BOOL;
    use windows::Win32::Foundation::{HWND, LPARAM, TRUE, WPARAM};
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateIconFromResourceEx, EnumThreadWindows, SendMessageW, HICON, ICON_BIG, ICON_SMALL,
        LR_DEFAULTCOLOR, WM_SETICON,
    };

    struct Icons {
        big: HICON,
        small: HICON,
    }

    static CACHED_ICONS: OnceLock<Mutex<HashMap<&'static str, (usize, usize)>>> = OnceLock::new();

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let icons = &*(lparam.0 as *const Icons);
        if !icons.big.is_invalid() {
            SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(ICON_BIG as usize)),
                Some(LPARAM(icons.big.0 as isize)),
            );
        }
        if !icons.small.is_invalid() {
            SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(ICON_SMALL as usize)),
                Some(LPARAM(icons.small.0 as isize)),
            );
        }
        TRUE
    }

    let normalized = kitemail_mail_core::config::normalize_app_icon(icon_id);
    if let Ok(mut active) = ACTIVE_APP_ICON.lock() {
        *active = normalized;
    }

    let cache = CACHED_ICONS.get_or_init(|| Mutex::new(HashMap::new()));
    let (big, small) = {
        let mut guard = cache.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(&pair) = guard.get(normalized) {
            pair
        } else {
            let png = app_icon_png(normalized);
            let pair = unsafe {
                let big = CreateIconFromResourceEx(png, true, 0x0003_0000, 64, 64, LR_DEFAULTCOLOR)
                    .unwrap_or_default();
                let small =
                    CreateIconFromResourceEx(png, true, 0x0003_0000, 32, 32, LR_DEFAULTCOLOR)
                        .unwrap_or_default();
                (big.0 as usize, small.0 as usize)
            };
            guard.insert(normalized, pair);
            pair
        }
    };

    unsafe {
        let icons = Icons {
            big: HICON(big as *mut core::ffi::c_void),
            small: HICON(small as *mut core::ffi::c_void),
        };
        let _ = EnumThreadWindows(
            GetCurrentThreadId(),
            Some(enum_proc),
            LPARAM((&icons as *const Icons) as isize),
        );
    }
}

/// 使用当前激活的应用图标变体刷新当前 UI 线程全部顶层窗口图标。
#[cfg(target_os = "windows")]
pub(crate) fn apply_window_icon() {
    let active = *ACTIVE_APP_ICON.lock().unwrap_or_else(|p| p.into_inner());
    apply_window_icon_for(active);
}

struct HylkiHttpClient;

impl gpui_kit::http_client::HttpClient for HylkiHttpClient {
    fn user_agent(&self) -> Option<&gpui_kit::http_client::http::HeaderValue> {
        None
    }

    fn proxy(&self) -> Option<&gpui_kit::http_client::Url> {
        None
    }

    fn send(
        &self,
        req: gpui_kit::http_client::Request<gpui_kit::http_client::AsyncBody>,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = gpui_kit::Result<
                        gpui_kit::http_client::Response<gpui_kit::http_client::AsyncBody>,
                    >,
                > + Send
                + 'static,
        >,
    > {
        let url = req.uri().to_string();
        Box::pin(async move {
            let (status, content_type, bytes) =
                kitemail_mail_core::remote_http::fetch_remote_image_async(url)
                    .await
                    .map_err(std::io::Error::other)?;
            let mut builder = gpui_kit::http_client::Response::builder().status(status);
            if !content_type.is_empty() {
                builder = builder.header("Content-Type", content_type);
            }
            builder
                .body(gpui_kit::http_client::AsyncBody::from(bytes))
                .map_err(|e| std::io::Error::other(e).into())
        })
    }
}

fn main() {
    app_log::install_panic_hook();

    let initial_mailto = single_instance::extract_mailto_arg(std::env::args().skip(1));

    // 单实例：已有 Hylki 在运行时把它的窗口还原到前台（含隐藏到托盘的情况），
    // 本进程直接退出，不再启动第二个实例。守卫持有到进程结束。
    let Some(_instance_guard) = single_instance::acquire_or_activate(initial_mailto.as_deref())
    else {
        return;
    };

    app_log::log(
        "INFO",
        "startup",
        &format!("KiteMail 启动 (pid={})", std::process::id()),
    );

    ui::print_preview::cleanup_print_temp_files();

    // 在启动 GPUI 与托盘线程前向系统注册进程 AUMID，确保后续 Toast/托盘通知归属正确。
    sysnotify::register_aumid();

    let demo_mode = std::env::args().any(|arg| arg == "--demo");

    // 注册 Hylki 欢迎页 Logo 与完整 Lucide 图标资源。
    gpui_kit::application()
        .with_assets(HylkiAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            cx.set_http_client(std::sync::Arc::new(HylkiHttpClient));

            // 阶段 3：读取持久化偏好并按 theme_id / dark_mode 安装初始主题
            //（dark_mode: None 跟随系统时先保持现有默认亮色，由用户切换时固化）。
            let prefs = config::load_preferences_in(&config::data_dir()).unwrap_or_default();
            i18n::set_language_pref(&prefs.language);
            theme::apply(
                theme::static_theme_id(&prefs.theme_id),
                prefs.dark_mode.unwrap_or(false),
                cx,
            );

            // 方案文档五.3：全局快捷键（动作监听在 HylkiApp 根节点注册）。
            cx.bind_keys(vec![
                KeyBinding::new("ctrl-n", NewCompose, None),
                KeyBinding::new("ctrl-k", OpenCommandPalette, None),
                // Ctrl+Shift+K：命令面板预填 `>`，仅筛选操作命令（对齐原版）。
                KeyBinding::new("ctrl-shift-k", OpenCommandPaletteActions, None),
                KeyBinding::new("ctrl-f", FocusSearch, None),
                // `/` 亦展开中栏搜索栏（输入框聚焦时正常输入斜杠）。
                KeyBinding::new("/", FocusSearch, OUTSIDE_TEXT_INPUT),
                // F-1 阶段三组合键修正：Ctrl+R 是「回复」（原误绑刷新），刷新仅保留 F5。
                KeyBinding::new("ctrl-r", ReplyCurrent, None),
                KeyBinding::new("ctrl-shift-r", ReplyAllCurrent, None),
                // Ctrl+U 查看 / 收起当前阅读邮件的原文（再按返回正文）。
                KeyBinding::new("ctrl-u", ViewMessageSource, None),
                KeyBinding::new("f5", RefreshAllAccounts, None),
                KeyBinding::new("ctrl-enter", SendCompose, None),
                KeyBinding::new("ctrl-s", SaveComposeDraft, None),
                KeyBinding::new("ctrl-,", OpenPreferences, None),
                KeyBinding::new("ctrl-shift-l", LockApp, None),
                KeyBinding::new("ctrl-q", QuitApp, None),
                // 阅读器正文字号缩放（Ctrl+= 放大 / Ctrl+- 缩小 / Ctrl+0 重置）。
                KeyBinding::new("ctrl-=", ZoomIn, None),
                KeyBinding::new("ctrl--", ZoomOut, None),
                KeyBinding::new("ctrl-0", ZoomReset, None),
                KeyBinding::new("delete", DeleteSelectedMessage, OUTSIDE_TEXT_INPUT),
                // F-3：撤销最近一次移动 / 删除 / 归档（状态栏轻量撤销条的快捷键）。
                KeyBinding::new("ctrl-z", UndoLastMove, OUTSIDE_TEXT_INPUT),
                KeyBinding::new("down", SelectNextMessage, OUTSIDE_TEXT_INPUT),
                KeyBinding::new("up", SelectPrevMessage, OUTSIDE_TEXT_INPUT),
                KeyBinding::new("ctrl-a", SelectAllMessages, OUTSIDE_TEXT_INPUT),
                KeyBinding::new("escape", CloseOverlay, None),
                // 阶段二主菜单动作：显示/隐藏账号列表、全屏、快捷键帮助。
                KeyBinding::new("ctrl-shift-a", ToggleAccountsList, None),
                KeyBinding::new("f11", ToggleFullscreen, None),
                KeyBinding::new("ctrl-w", CloseSettingsWindow, None),
                // L-6：阅读器位置（右侧 / 下方 / 关闭）与专注模式（对齐原版 #475）。
                KeyBinding::new("ctrl-alt-1", SetReaderPositionRight, None),
                KeyBinding::new("ctrl-alt-2", SetReaderPositionBelow, None),
                KeyBinding::new("ctrl-alt-3", SetReaderPositionHidden, None),
                KeyBinding::new("ctrl-shift-f", ToggleFocusMode, None),
                // F1 与 `?` 都绑：Windows 上 Shift+/ 实际产生 `?` 键（gpui 会
                // 清除 shift 修饰），而部分布局/平台仍按 shift-/ 上报（原版
                // 同样对两种写法都注册兜底）。
                KeyBinding::new("f1", OpenShortcutsWindow, None),
                KeyBinding::new("shift-/", OpenShortcutsWindow, OUTSIDE_TEXT_INPUT),
                KeyBinding::new("?", OpenShortcutsWindow, OUTSIDE_TEXT_INPUT),
                // ---- F-1 阶段三：单键快捷键（偏好「启用单键快捷键」可整体关闭）----
                // j / k 与 ↓ / ↑ 并存（↓↑ 绑定原动作不受偏好控制）。
                KeyBinding::new("j", SingleKeyNextMessage, OUTSIDE_TEXT_INPUT),
                KeyBinding::new("k", SingleKeyPrevMessage, OUTSIDE_TEXT_INPUT),
                KeyBinding::new("r", SingleKeyReply, OUTSIDE_TEXT_INPUT),
                // 回复全部：Windows 上 Shift+R 上报 {key:"r", shift:true}，"R" 解析后
                // 归一化为同一目标键（parse 对单字符大写键自动加 shift），二者等价；
                // 同时注册 "shift-r" 兜底部分布局 / 平台（与上方 `?` 双绑做法一致）。
                KeyBinding::new("R", SingleKeyReplyAll, OUTSIDE_TEXT_INPUT),
                KeyBinding::new("shift-r", SingleKeyReplyAll, OUTSIDE_TEXT_INPUT),
                KeyBinding::new("f", SingleKeyForward, OUTSIDE_TEXT_INPUT),
                KeyBinding::new("a", SingleKeyArchive, OUTSIDE_TEXT_INPUT),
                KeyBinding::new("d", SingleKeyDelete, OUTSIDE_TEXT_INPUT),
                KeyBinding::new("backspace", SingleKeyDelete, OUTSIDE_TEXT_INPUT),
                // `!` 同 `?`：Windows 上 Shift+1 实际产生 `!` 键（shift 修饰被清除）。
                KeyBinding::new("!", SingleKeyMarkSpam, OUTSIDE_TEXT_INPUT),
                KeyBinding::new("s", SingleKeyToggleStar, OUTSIDE_TEXT_INPUT),
                KeyBinding::new("m", SingleKeyToggleRead, OUTSIDE_TEXT_INPUT),
                KeyBinding::new("c", SingleKeyCompose, OUTSIDE_TEXT_INPUT),
                KeyBinding::new("u", SingleKeyBackToList, OUTSIDE_TEXT_INPUT),
                KeyBinding::new("w", SingleKeyNextCard, OUTSIDE_TEXT_INPUT),
                KeyBinding::new("b", SingleKeyPrevCard, OUTSIDE_TEXT_INPUT),
                // S-05：数字快捷键 1..9（输入框聚焦时不拦截）。
                KeyBinding::new("1", ToggleTagShortcut1, OUTSIDE_TEXT_INPUT),
                KeyBinding::new("2", ToggleTagShortcut2, OUTSIDE_TEXT_INPUT),
                KeyBinding::new("3", ToggleTagShortcut3, OUTSIDE_TEXT_INPUT),
                KeyBinding::new("4", ToggleTagShortcut4, OUTSIDE_TEXT_INPUT),
                KeyBinding::new("5", ToggleTagShortcut5, OUTSIDE_TEXT_INPUT),
                KeyBinding::new("6", ToggleTagShortcut6, OUTSIDE_TEXT_INPUT),
                KeyBinding::new("7", ToggleTagShortcut7, OUTSIDE_TEXT_INPUT),
                KeyBinding::new("8", ToggleTagShortcut8, OUTSIDE_TEXT_INPUT),
                KeyBinding::new("9", ToggleTagShortcut9, OUTSIDE_TEXT_INPUT),
            ]);

            let (win_w, win_h) = resolve_window_size(&prefs);
            let centered = Bounds::centered(None, size(px(win_w), px(win_h)), cx);
            let window_bounds = if prefs.window_maximized {
                WindowBounds::Maximized(centered)
            } else {
                WindowBounds::Windowed(centered)
            };
            let options = WindowOptions {
                window_bounds: Some(window_bounds),
                titlebar: Some(TitlebarOptions {
                    title: Some("KiteMail".into()),
                    appears_transparent: true,
                    traffic_light_position: None,
                }),
                ..Default::default()
            };
            let start_fullscreen = prefs.start_fullscreen;
            let initial_app_icon = prefs.app_icon.clone();
            let (_window_handle, app_entity) =
                gpui_kit::open_window(options, cx, move |window, cx| {
                    if start_fullscreen {
                        window.toggle_fullscreen();
                    }
                    cx.new(|cx| HylkiApp::new(demo_mode, prefs, window, cx))
                })
                .expect("failed to open KiteMail Windows window");

            #[cfg(target_os = "windows")]
            apply_window_icon_for(&initial_app_icon);

            let main_hwnd = tray::find_current_thread_main_hwnd();
            app_entity.read(cx).attach_main_hwnd(main_hwnd);
        });
}

#[cfg(test)]
mod tests {
    use gpui_kit::assets::IconName;
    use gpui_kit::{AssetSource, KeyBinding, KeyContext, Keymap, Keystroke};

    use super::{
        FocusSearch, HylkiAssets, SingleKeyArchive, SingleKeyDelete, SingleKeyForward,
        SingleKeyToggleStar, ToggleTagShortcut1, OUTSIDE_TEXT_INPUT,
    };

    #[test]
    fn typing_in_text_inputs_bypasses_mail_shortcuts() {
        let keymap = Keymap::new(vec![
            KeyBinding::new("a", SingleKeyArchive, OUTSIDE_TEXT_INPUT),
            KeyBinding::new("s", SingleKeyToggleStar, OUTSIDE_TEXT_INPUT),
            KeyBinding::new("d", SingleKeyDelete, OUTSIDE_TEXT_INPUT),
            KeyBinding::new("f", SingleKeyForward, OUTSIDE_TEXT_INPUT),
            KeyBinding::new("/", FocusSearch, OUTSIDE_TEXT_INPUT),
            KeyBinding::new("1", ToggleTagShortcut1, OUTSIDE_TEXT_INPUT),
        ]);
        let root = KeyContext::parse("Root").unwrap();
        let input = KeyContext::parse("Input").unwrap();
        for key in ["a", "s", "d", "f", "/", "1"] {
            let stroke = [Keystroke::parse(key).unwrap()];
            assert_eq!(
                keymap
                    .bindings_for_input(&stroke, std::slice::from_ref(&root))
                    .0
                    .len(),
                1
            );
            let (bindings, pending) =
                keymap.bindings_for_input(&stroke, &[root.clone(), input.clone()]);
            assert!(bindings.is_empty());
            assert!(!pending);
        }
    }

    #[test]
    fn all_assets_serves_ui_lucide_icons_and_wordmarks() {
        assert!(HylkiAssets
            .load("welcome/kitemail-wordmark-black.png")
            .unwrap()
            .is_some());
        assert!(HylkiAssets
            .load("welcome/kitemail-wordmark-white.png")
            .unwrap()
            .is_some());
        for icon in [
            IconName::RefreshCw,
            IconName::Menu,
            IconName::Plus,
            IconName::Inbox,
            IconName::Star,
            IconName::StarFill,
            IconName::Send,
            IconName::FilePen,
            IconName::Archive,
            IconName::Trash,
            IconName::Reply,
            IconName::ReplyAll,
            IconName::Forward,
            IconName::Mail,
            IconName::MailOpen,
            IconName::Copy,
            IconName::Ellipsis,
            IconName::ListFilter,
            IconName::Paperclip,
            IconName::CircleUser,
            IconName::LogOut,
            IconName::Minus,
            IconName::Square,
            IconName::X,
            IconName::Ban,
            IconName::FolderClosed,
            IconName::ArrowLeft,
            IconName::GripVertical,
            IconName::Image,
        ] {
            let bytes = HylkiAssets
                .load(&icon.path())
                .expect("asset source load should not error");
            assert!(
                bytes.is_some(),
                "icon {:?} ({}) must be present in HylkiAssets",
                icon,
                icon.path()
            );
        }
    }

    #[test]
    fn bundled_brand_icons_exist() {
        for (path, _) in super::BRAND_ASSETS {
            let bytes = HylkiAssets
                .load(path)
                .expect("asset source load should not error");
            assert!(
                bytes.is_some_and(|b| !b.is_empty()),
                "brand asset {path} must be present and non-empty in HylkiAssets"
            );
        }
    }

    #[test]
    fn resolve_window_size_uses_persisted_values_and_clamps_outliers() {
        use super::{
            resolve_window_size, DEFAULT_WINDOW_HEIGHT, DEFAULT_WINDOW_WIDTH, MAX_WINDOW_HEIGHT,
            MAX_WINDOW_WIDTH, MIN_WINDOW_HEIGHT, MIN_WINDOW_WIDTH,
        };
        use kitemail_mail_core::config::AppPreferences;

        let defaults = AppPreferences::default();
        assert_eq!(
            resolve_window_size(&defaults),
            (DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT)
        );

        let custom = AppPreferences {
            window_width: Some(1440.0),
            window_height: Some(920.0),
            ..Default::default()
        };
        assert_eq!(resolve_window_size(&custom), (1440.0, 920.0));

        let tiny = AppPreferences {
            window_width: Some(100.0),
            window_height: Some(100.0),
            ..Default::default()
        };
        assert_eq!(
            resolve_window_size(&tiny),
            (MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT)
        );

        let huge = AppPreferences {
            window_width: Some(99999.0),
            window_height: Some(99999.0),
            ..Default::default()
        };
        assert_eq!(
            resolve_window_size(&huge),
            (MAX_WINDOW_WIDTH, MAX_WINDOW_HEIGHT)
        );

        let invalid = AppPreferences {
            window_width: Some(f32::NAN),
            window_height: Some(800.0),
            ..Default::default()
        };
        assert_eq!(
            resolve_window_size(&invalid),
            (DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT)
        );
    }
}
