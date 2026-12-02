//! 偏好设置 — MCP 本地服务页（按需初始化管道路径输入框与状态）。

use gpui_kit::component::button::Button;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{h_flex, v_flex, Disableable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, AnyElement, AppContext, Context, Entity, IntoElement, ParentElement, SharedString, Styled,
    Window,
};
use kitemail_mail_core::config::AppPreferences;

use crate::app::HylkiApp;
use crate::theme::HylkiPalette;
use crate::ui::preferences::widgets::{
    feedback_banner, mcp_pref_switch, setting_group, setting_row, CARD_MAX_WIDTH,
};
use crate::ui::preferences::SettingsWindow;

pub(crate) struct McpTabState {
    pub(crate) socket_input: Entity<InputState>,
    pub(crate) feedback: Option<(bool, SharedString)>,
}

impl McpTabState {
    pub(crate) fn new(
        prefs: &AppPreferences,
        window: &mut Window,
        cx: &mut Context<SettingsWindow>,
    ) -> Self {
        Self {
            socket_input: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(r"\\.\pipe\kitemail-mcp")
                    .default_value(prefs.mcp_socket_path.clone())
            }),
            feedback: None,
        }
    }
}

impl SettingsWindow {
    pub(crate) fn ensure_mcp_state(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> &mut McpTabState {
        if self.tabs.mcp.is_none() {
            let prefs = self.app.read(cx).prefs.clone();
            self.tabs.mcp = Some(McpTabState::new(&prefs, window, cx));
        }
        self.tabs.mcp.as_mut().expect("mcp state initialized")
    }

    pub(crate) fn sync_mcp_inputs_from_prefs(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.mcp.as_ref() else {
            return;
        };
        let socket_path = self.app.read(cx).prefs.mcp_socket_path.clone();
        let socket_input = tab.socket_input.clone();
        socket_input.update(cx, |s, cx| s.set_value(socket_path, window, cx));
        if let Some(tab) = self.tabs.mcp.as_mut() {
            tab.feedback = None;
        }
    }
}

pub(crate) fn render_mcp(
    win: &mut SettingsWindow,
    app_entity: Entity<HylkiApp>,
    p: &HylkiPalette,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let _ = win.ensure_mcp_state(window, cx);
    let Some(tab) = win.tabs.mcp.as_ref() else {
        return div().into_any_element();
    };
    let (prefs, demo_mode, app_locked_now) = {
        let app = app_entity.read(cx);
        (app.prefs.clone(), app.demo_mode, app.app_locked)
    };
    let hl = win.highlighted_row_id;
    let app_save = app_entity.clone();

    let mcp_status = app_entity.read(cx).mcp.as_ref().map(|srv| srv.status());
    let mcp_start_error = app_entity.read(cx).mcp_last_error.clone();
    let (status_text, status_ok) = match &mcp_status {
        Some(s) if s.listening => (
            format!("监听中 · 活动连接 {} · {}", s.active_connections, s.path),
            true,
        ),
        Some(s) => match &s.last_error {
            Some(err) => (format!("已停止 · {err}"), false),
            None => ("已停止".to_string(), false),
        },
        None if prefs.mcp_enabled && !demo_mode => match &mcp_start_error {
            Some(err) => (format!("已停止 · 启动失败：{err}"), false),
            None => (
                "已停止 · 启动失败，请更换 MCP 管道路径后重试".to_string(),
                false,
            ),
        },
        None => ("未启用".to_string(), false),
    };
    let mut status_line_text =
        format!("运行状态：{status_text} · 协议：JSON Lines（每行一个 JSON 请求-响应）");
    if app_locked_now {
        status_line_text.push_str(" · 应用已锁定：所有请求将被拒绝");
    }
    let status_row = div()
        .px_4()
        .py_2()
        .text_xs()
        .text_color(if status_ok { p.text } else { p.text_muted })
        .child(SharedString::from(status_line_text));

    let server_group = setting_group(
        "MCP 服务",
        Some("外部 AI 助手通过当前用户命名管道访问本地邮件；默认路径 \\\\.\\pipe\\kitemail-mcp，仅当前用户可连接；每次请求现场校验能力、账号范围与锁屏状态"),
        CARD_MAX_WIDTH,
        vec![
            setting_row(
                "pref-mcp-enabled",
                "启用本地 MCP Server",
                Some("开启后启动当前用户命名管道监听；禁用或退出时立即停止并清理连接"),
                mcp_pref_switch(
                    "sw-mcp-enabled",
                    prefs.mcp_enabled,
                    demo_mode,
                    app_entity.clone(),
                    |p, v| p.mcp_enabled = v,
                ),
                demo_mode,
                hl == Some("pref-mcp-enabled"),
                p,
            ),
            status_row.into_any_element(),
            h_flex()
                .w_full()
                .px_4()
                .py_3()
                .gap_2()
                .items_center()
                .child(div().flex_1().child(Input::new(&tab.socket_input).cleanable(true)))
                .child(
                    Button::new("mcp-save-socket")
                        .outline()
                        .compact()
                        .disabled(demo_mode)
                        .label("保存路径")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let tab = this.ensure_mcp_state(window, cx);
                            let path = tab.socket_input.read(cx).value().trim().to_string();
                            let normalized =
                                kitemail_mail_core::mcp::normalize_pipe_path(&path);
                            app_save.update(cx, |app, cx| {
                                let normalized = normalized.clone();
                                app.mutate_preferences(cx, move |p| {
                                    p.mcp_socket_path = normalized;
                                });
                            });
                            this.ensure_mcp_state(window, cx).feedback = Some((
                                true,
                                format!("已保存 MCP 命名管道路径：{normalized}").into(),
                            ));
                            cx.notify();
                        })),
                )
                .into_any_element(),
        ],
        p,
    );

    let perms_group = setting_group(
        "工具权限",
        Some("外部 AI 助手仅可调用已授权的工具；不允许直接发信或永久删信；开关变更对当前连接的下一次请求立即生效"),
        CARD_MAX_WIDTH,
        vec![
            setting_row(
                "pref-mcp-read",
                "允许读取邮件内容",
                Some("读信能力：list_inbox 列出统一收件箱 / get_message 获取邮件详情"),
                mcp_pref_switch(
                    "sw-mcp-read",
                    prefs.mcp_allow_read,
                    demo_mode,
                    app_entity.clone(),
                    |p, v| p.mcp_allow_read = v,
                ),
                demo_mode,
                false,
                p,
            ),
            setting_row(
                "pref-mcp-search",
                "允许搜索邮件",
                Some("搜索能力：search_mail 跨文件夹检索全部已启用账号的本地缓存"),
                mcp_pref_switch(
                    "sw-mcp-search",
                    prefs.mcp_allow_search,
                    demo_mode,
                    app_entity.clone(),
                    |p, v| p.mcp_allow_search = v,
                ),
                demo_mode,
                false,
                p,
            ),
            setting_row(
                "pref-mcp-draft",
                "允许创建草稿",
                Some("创建 / 编辑待您审核发送的草稿（暂未开放）"),
                mcp_pref_switch(
                    "sw-mcp-draft",
                    prefs.mcp_allow_draft,
                    demo_mode,
                    app_entity.clone(),
                    |p, v| p.mcp_allow_draft = v,
                ),
                demo_mode,
                false,
                p,
            ),
            setting_row(
                "pref-mcp-flags",
                "允许标记已读 / 星标 / 标签",
                Some("整理收件箱状态与分类标签（暂未开放）"),
                mcp_pref_switch(
                    "sw-mcp-flags",
                    prefs.mcp_allow_modify_flags,
                    demo_mode,
                    app_entity,
                    |p, v| p.mcp_allow_modify_flags = v,
                ),
                demo_mode,
                false,
                p,
            ),
        ],
        p,
    );

    v_flex()
        .w_full()
        .gap_5()
        .when_some(feedback_banner(tab.feedback.as_ref(), p), |el, b| {
            el.child(b)
        })
        .child(server_group)
        .child(perms_group)
        .into_any_element()
}
