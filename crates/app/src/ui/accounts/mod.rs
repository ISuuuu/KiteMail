//! 偏好设置 -> 邮箱账号页（对齐 Linux 版双层下钻结构与分组卡片设计）：
//! - 第一层（列表页）：单张 `boxed-list` 账号卡片，支持拖拽排序把手、30px 彩色圆盘头像、
//!   品牌图标 / 蓝底 `IMAP` 胶囊、`Hylki` 来源标记、启用/停用 `Switch`、右箭头进入编辑；
//!   右上方提供「添加账号…」入口。
//! - 第二层（编辑 / 添加页）：由 `SettingsWindow` 顶栏接管返回 / 移除 / 保存，页面内展示
//!   56px 顶部品牌徽章、「邮箱账号」分组（服务商下拉 + 动态 IMAP/SMTP 或 Microsoft OAuth2）、
//!   「外观」分组（72px 实时预览 + 10 色板 + 首字母/Emoji/自定义图片）、
//!   「签名」分组与「同步」分组（逐账号推送覆盖与手动同步）。

mod editor;
mod form;
mod list;
mod providers;
#[cfg(test)]
mod tests;

pub(crate) use editor::render_editor_page;
pub(crate) use form::AccountFormState;
pub(crate) use list::render_list_page;
pub(crate) use providers::{brand_for_account, ProviderKind, ACCOUNT_PROVIDERS};

use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::{h_flex, Disableable, Icon, Selectable, Sizable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, px, AnyElement, App, Context, ElementId, Entity, FontWeight, Hsla, IntoElement,
    ParentElement, Render, SharedString, Styled, Window,
};
use kitemail_mail_core::config::AccountConfig;
use kitemail_mail_core::{markup, signature};

use crate::app::HylkiApp;
use crate::theme::HylkiPalette;
use crate::ui::toast::ToastKind;

/// 账号列表与编辑页卡片最大宽度（640px）。
pub(super) const ACCOUNTS_CARD_MAX_WIDTH: f32 = 640.0;

/// 常用快捷 Emoji 预设列表。
pub(super) const QUICK_EMOJIS: &[&str] = &["💼", "🏠", "📧", "⭐", "🚀", "🎨", "🌿", "📮"];

/// 逐账号实时推送覆盖下拉选项。
pub(super) const PUSH_OVERRIDE_OPTIONS: &[(&str, Option<bool>)] = &[
    ("跟随全局设置", None),
    ("为此账号开启", Some(true)),
    ("为此账号关闭", Some(false)),
];

/// WP-06：账号级轮询周期覆盖下拉选项。
pub(super) const ACCOUNT_SYNC_INTERVAL_OPTIONS: &[(&str, Option<u32>)] = &[
    ("跟随全局设置", None),
    ("仅手动同步", Some(0)),
    ("每 1 分钟", Some(1)),
    ("每 5 分钟", Some(5)),
    ("每 15 分钟", Some(15)),
    ("每 30 分钟", Some(30)),
];

/// WP-06：下载历史邮件时间窗口。
pub(super) const DOWNLOAD_WINDOW_OPTIONS: &[(&str, u32)] = &[
    ("全部历史", 0),
    ("最近 30 天", 30),
    ("最近 90 天", 90),
    ("最近 1 年", 365),
];

/// WP-06：自动清空废纸篓 / 垃圾邮件天数。
pub(super) const AUTO_EMPTY_DAYS_OPTIONS: &[(&str, u32)] = &[
    ("从不自动清空", 0),
    ("超过 7 天", 7),
    ("超过 14 天", 14),
    ("超过 30 天", 30),
];

/// POP3 服务端保留副本的自动删除周期选项。
pub(super) const POP3_DELETE_AFTER_OPTIONS: &[(&str, Option<u32>)] = &[
    ("不自动删除", None),
    ("7 天后", Some(7)),
    ("14 天后", Some(14)),
    ("30 天后", Some(30)),
    ("90 天后", Some(90)),
];

pub(crate) type NewAccountCallback = Rc<dyn Fn(&mut Window, &mut App)>;
pub(crate) type EditAccountCallback = Rc<dyn Fn(u32, &mut Window, &mut App)>;

/// 独立账号管理与编辑状态容器（与 `SettingsWindow` 解耦，按需懒加载）。
pub(crate) struct AccountsPanel {
    pub(crate) app: Entity<HylkiApp>,
    pub(crate) form: AccountFormState,
    pub(crate) editor_open: bool,
    pub(crate) confirm_remove_in_editor: bool,
    pub(crate) file_dialog_open: bool,
    pub(crate) highlighted: bool,
    on_new: NewAccountCallback,
    on_edit: EditAccountCallback,
}

impl AccountsPanel {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        app: Entity<HylkiApp>,
        edit_account: Option<&AccountConfig>,
        preset_idx: Option<usize>,
        editor_open: bool,
        on_new: NewAccountCallback,
        on_edit: EditAccountCallback,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut form = AccountFormState::new(edit_account, window, cx);
        if let Some(idx) = preset_idx {
            form.apply_provider_for_new(idx, window, cx);
        }
        Self {
            app,
            form,
            editor_open,
            confirm_remove_in_editor: false,
            file_dialog_open: false,
            highlighted: false,
            on_new,
            on_edit,
        }
    }

    pub(crate) fn is_dirty(&self, cx: &App) -> bool {
        self.editor_open && self.form.is_dirty(cx)
    }

    /// 「导入 HTML…」：选一个 HTML / 文本文件，清洗后放进当前签名。
    /// 本地图片按文件所在目录内联（对齐原版 Import File…）。
    pub(crate) fn import_signature_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.file_dialog_open {
            return;
        }
        self.file_dialog_open = true;
        let generation = self.form.session_generation;
        cx.spawn_in(window, async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    let path = rfd::FileDialog::new()
                        .set_title("选择签名文件")
                        .add_filter("HTML 与文本文件", &["html", "htm", "txt"])
                        .pick_file()?;
                    let res = std::fs::read_to_string(&path).map(|text| {
                        let body = signature::signature_from_source(&text, path.parent());
                        let is_html = markup::looks_like_html(&text);
                        (body, is_html)
                    });
                    Some(res)
                })
                .await;
            let Some(read) = outcome else {
                let _ = this.update(cx, |this, _| this.file_dialog_open = false);
                return;
            };
            let _ = cx.update(|window, cx| {
                this.update(cx, |this, cx| {
                    this.file_dialog_open = false;
                    if !this.editor_open || this.form.session_generation != generation {
                        return;
                    }
                    match read {
                        Ok((body, is_html)) => {
                            this.apply_imported_signature(body, is_html, window, cx);
                        }
                        Err(err) => {
                            let message = format!("读取签名文件失败：{err}");
                            this.app.update(cx, |app, cx| {
                                app.push_toast(
                                    "sig-import-error",
                                    ToastKind::Error,
                                    message,
                                    None,
                                    cx,
                                );
                            });
                        }
                    }
                })
            });
        })
        .detach();
    }

    /// 把导入进来的签名正文放进当前编辑的签名。
    fn apply_imported_signature(
        &mut self,
        body: String,
        is_html: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let idx = self.form.active_sig_idx;
        if let Some(sig) = self.form.signatures.get_mut(idx) {
            sig.is_html = is_html;
            sig.body = body.clone();
        }
        self.form.sig_preview &= is_html;
        self.form
            .signature
            .update(cx, |state, cx| state.set_value(body, window, cx));
        cx.notify();
    }
}

impl Render for AccountsPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = crate::theme::current(cx);
        let app_entity = self.app.clone();
        if self.editor_open {
            render_editor_page(self, app_entity, &p, cx)
        } else {
            render_list_page(
                self.highlighted,
                app_entity,
                self.on_new.clone(),
                self.on_edit.clone(),
                &p,
                cx,
            )
        }
    }
}

pub(super) type FeedbackCloseCallback = Rc<dyn Fn(&mut Window, &mut App)>;

/// 统一状态反馈横幅（带状态图标、描边底色与可选关闭按钮）。
pub(super) fn render_feedback_banner(
    ok: bool,
    msg: SharedString,
    close: Option<(ElementId, FeedbackCloseCallback)>,
    p: &HylkiPalette,
) -> AnyElement {
    let fg = if ok { p.accent } else { p.danger };
    let border_col = fg.opacity(0.45);
    let bg_col = if ok {
        p.accent_soft()
    } else {
        p.danger.opacity(0.10)
    };
    let status_icon = if ok {
        IconName::CircleCheck
    } else {
        IconName::TriangleAlert
    };

    h_flex()
        .w_full()
        .px_3()
        .py_2()
        .gap_2()
        .items_center()
        .justify_between()
        .rounded(px(8.0))
        .border_1()
        .border_color(border_col)
        .bg(bg_col)
        .child(
            h_flex()
                .flex_1()
                .min_w_0()
                .gap_2()
                .items_center()
                .child(Icon::new(status_icon).small().text_color(fg))
                .child(div().flex_1().min_w_0().text_xs().text_color(fg).child(msg)),
        )
        .when_some(close, |el, (id, close_cb)| {
            el.child(
                Button::new(id)
                    .ghost()
                    .compact()
                    .icon(IconName::X)
                    .tooltip("关闭提示")
                    .on_click(move |_, window, cx| {
                        close_cb(window, cx);
                    }),
            )
        })
        .into_any_element()
}

/// 2 项加密协议分段切换（SSL/TLS / STARTTLS）。
pub(super) fn render_security_segmented(
    id_prefix: &'static str,
    tls_selected: bool,
    demo_mode: bool,
    p: &HylkiPalette,
    on_change: impl Fn(bool, &mut Window, &mut App) + 'static,
) -> AnyElement {
    render_security_segmented_with_labels(
        id_prefix,
        tls_selected,
        demo_mode,
        "SSL/TLS",
        "STARTTLS",
        p,
        on_change,
    )
}

/// 自定义标签的 2 项加密协议分段切换。
pub(super) fn render_security_segmented_with_labels(
    id_prefix: &'static str,
    tls_selected: bool,
    demo_mode: bool,
    tls_label: &'static str,
    starttls_label: &'static str,
    p: &HylkiPalette,
    on_change: impl Fn(bool, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let cb = Rc::new(on_change);
    let cb_starttls = Rc::clone(&cb);
    h_flex()
        .gap_1()
        .p_0p5()
        .rounded(px(8.0))
        .bg(p.surface)
        .border_1()
        .border_color(p.border)
        .child(
            Button::new((id_prefix, 0usize))
                .ghost()
                .compact()
                .disabled(demo_mode)
                .selected(tls_selected)
                .label(tls_label)
                .on_click(move |_, window, cx| {
                    cb(true, window, cx);
                }),
        )
        .child(
            Button::new((id_prefix, 1usize))
                .ghost()
                .compact()
                .disabled(demo_mode)
                .selected(!tls_selected)
                .label(starttls_label)
                .on_click(move |_, window, cx| {
                    cb_starttls(false, window, cx);
                }),
        )
        .into_any_element()
}

/// 表单内标准输入行（左固定标签 + 右全宽输入区域）。
pub(super) fn form_entry_row(label: &str, control: AnyElement, muted_fg: Hsla) -> AnyElement {
    h_flex()
        .w_full()
        .min_h(px(52.0))
        .px_4()
        .py_2()
        .gap_3()
        .items_center()
        .child(
            div()
                .w(px(128.0))
                .flex_shrink_0()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(muted_fg)
                .child(SharedString::from(label.to_string())),
        )
        .child(div().flex_1().min_w_0().child(control))
        .into_any_element()
}

/// 表单内多行/双行输入行（左标签顶部对齐首行控件）。
pub(super) fn form_entry_row_top(label: &str, control: AnyElement, muted_fg: Hsla) -> AnyElement {
    h_flex()
        .w_full()
        .min_h(px(56.0))
        .px_4()
        .py_2p5()
        .gap_3()
        .items_start()
        .child(
            div()
                .w(px(128.0))
                .pt_1p5()
                .flex_shrink_0()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(muted_fg)
                .child(SharedString::from(label.to_string())),
        )
        .child(div().flex_1().min_w_0().child(control))
        .into_any_element()
}
