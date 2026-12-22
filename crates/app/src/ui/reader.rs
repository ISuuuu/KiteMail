//! 右栏阅读态（方案文档第三节 1.3）：
//! - 顶部操作栏 48px：左组 / 右组按 `prefs.reader_toolbar()` 分组与排序（第 10 项），
//!   折叠按阅读器窗格可用宽度判定，折叠时右组按原顺序进入「⋯」下拉菜单。
//! - 标题区（内边距 16px 24px 8px）：所属账号邮箱胶囊（浅蓝底蓝字圆角）
//!   + 阅读视图开关与单封邮件亮 / 暗背景切换（B-5）+ 20px 粗体主题。
//! - 卡片式正文（外层滚动、内边距 12px 24px 24px）：阅读器正文底色
//!   圆角 12px、1px border、微阴影、内边距 20px；卡片头部：34x34 头像 +
//!   发件人姓名与 <邮箱> + 真实收件人胶囊 + 右侧时间 + `...` 更多操作菜单
//!   （B-2：标为未读 / 星标切换 / 归档 / 删除 / 导出为 .eml / 复制正文 / 查看原文）；
//!   正文行高 1.6；附件条：横向圆角附件小卡片（接 SaveAttachment + rfd）。
//! - 空状态：居中淡色邮箱图标 + 「选择一封邮件查看正文」。

use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::text::{TextView, TextViewState};
use gpui_kit::component::Icon;
use gpui_kit::component::{h_flex, v_flex, Disableable, Selectable, Sizable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, px, AppContext, Context, DragMoveEvent, Entity, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, Window,
};
use kitemail_mail_core::{AttachmentMeta, MailRequest, MessageDetail, ThreadMessage};

use crate::app::{split_sender, HylkiApp, PopupOcclusionSource, ReceiptCardState};
use crate::theme;
use crate::ui::attachment_drawer::{self, AttachmentDrawerDrag, DrawerAttachment};
use crate::ui::preferences::PrefTab;
use crate::ui::reader_shared::{
    self, action_button, render_attachment_chip, render_find_bar, render_pgp_status_banner,
    render_quote_section, render_receipt_card, render_remote_images_banner, render_spoof_banner,
    render_trust_badge, resolve_reader_body, trust_badge_info, LinkPreviewTooltip, ReaderBodyInput,
    ToolbarMenuOpenHandler,
};
pub(crate) use crate::ui::reader_shared::{
    body_loading, first_snippet_line, format_raw_source, recipient_list,
};
use crate::ui::reader_toolbar;
use crate::ui::{avatar, window_controls};
use crate::webview_host::BodyView;

/// 顶部操作栏高度。
const HEADER_HEIGHT: f32 = 48.0;
/// 卡片头像尺寸。
const CARD_AVATAR: f32 = 34.0;

fn card_translation_menu_action(
    app: &HylkiApp,
    detail: &MessageDetail,
    msg_id: u32,
) -> Option<(&'static str, bool)> {
    if app.is_message_encrypted(detail, msg_id) {
        return None;
    }
    let wired = crate::ui::translate::engine_wired(app);
    let state = app.reader_translations.get(&msg_id);
    let label = crate::ui::translate::card_menu_translation_label(state, wired)?;
    let is_toggle = matches!(
        state,
        Some(st) if matches!(st.run, crate::ui::translate::TranslateRunState::Done(_))
    );
    Some((label, is_toggle))
}

/// 为单张会话卡片构造独立的 `...` 更多操作菜单（B-2：回复 / 回复全部 / 转发 /
/// 标为未读 / 星标切换 / 归档 / 删除 / 导出 .eml / 复制正文 / 查看原文）。
fn build_card_more_menu(
    card_detail: std::sync::Arc<MessageDetail>,
    show_raw_source: bool,
    demo_mode: bool,
    eml_exporting: bool,
    translation_action: Option<(&'static str, bool)>,
    cx: &mut Context<HylkiApp>,
) -> gpui_kit::AnyElement {
    let entity = cx.entity();
    let popup_entity = entity.clone();
    let msg_id = card_detail.id;
    let account_id = card_detail.account_id;
    let uid = card_detail.uid;
    let folder_path = card_detail.folder_path.clone();
    let card_flagged = card_detail.flagged;
    let body_for_copy = card_detail.body_text.clone();
    let unsubscribe_url = card_detail.unsubscribe_url.clone();
    let unsubscribe_one_click = card_detail.unsubscribe_one_click;

    Button::new(("reader-card-more", msg_id))
        .ghost()
        .compact()
        .icon(IconName::Ellipsis)
        .tooltip("更多操作")
        .dropdown_menu(move |menu, _, _| {
            let e_reply = entity.clone();
            let e_reply_all = entity.clone();
            let e_forward = entity.clone();
            let e_seen = entity.clone();
            let e_flag = entity.clone();
            let e_archive = entity.clone();
            let e_delete = entity.clone();
            let e_eml = entity.clone();
            let e_copy = entity.clone();
            let e_raw = entity.clone();
            let e_tr = entity.clone();
            let e_unsub = entity.clone();
            let d_reply = std::sync::Arc::clone(&card_detail);
            let d_reply_all = std::sync::Arc::clone(&card_detail);
            let d_forward = std::sync::Arc::clone(&card_detail);
            let copy_text = body_for_copy.clone();
            let folder_seen = folder_path.clone();
            let folder_flag = folder_path.clone();
            let folder_eml = folder_path.clone();
            let unsub_url = unsubscribe_url.clone();
            let mut menu = menu
                .item(
                    PopupMenuItem::new("回复")
                        .icon(Icon::new(IconName::Reply))
                        .on_click(move |_, window, cx| {
                            let d = std::sync::Arc::clone(&d_reply);
                            e_reply.update(cx, |this, cx| {
                                this.start_reply(&d, window, cx);
                            });
                        }),
                )
                .item(
                    PopupMenuItem::new("回复全部")
                        .icon(Icon::new(IconName::ReplyAll))
                        .on_click(move |_, window, cx| {
                            let d = std::sync::Arc::clone(&d_reply_all);
                            e_reply_all.update(cx, |this, cx| {
                                this.start_reply_all(&d, window, cx);
                            });
                        }),
                )
                .item(
                    PopupMenuItem::new("转发")
                        .icon(Icon::new(IconName::Forward))
                        .on_click(move |_, window, cx| {
                            let d = std::sync::Arc::clone(&d_forward);
                            e_forward.update(cx, |this, cx| {
                                this.start_forward(&d, window, cx);
                            });
                        }),
                )
                .separator()
                .item(
                    PopupMenuItem::new("标为未读")
                        .icon(Icon::new(IconName::Mail))
                        .on_click(move |_, _, cx| {
                            let p = folder_seen.clone();
                            e_seen.update(cx, |this, cx| {
                                this.set_row_seen(account_id, msg_id, uid, p, false, cx);
                            });
                        }),
                )
                .item(
                    PopupMenuItem::new(if card_flagged {
                        "取消星标"
                    } else {
                        "加星标"
                    })
                    .icon(if card_flagged {
                        Icon::new(IconName::Star)
                    } else {
                        Icon::new(IconName::StarFill)
                    })
                    .on_click(move |_, _, cx| {
                        let p = folder_flag.clone();
                        e_flag.update(cx, |this, cx| {
                            this.set_row_flagged(account_id, msg_id, uid, p, !card_flagged, cx);
                        });
                    }),
                );
            // 归档 / 删除为服务端移动，演示模式隐藏（与列表行菜单惯例一致）。
            if !demo_mode {
                menu = menu
                    .separator()
                    .item(
                        PopupMenuItem::new("归档")
                            .icon(Icon::new(IconName::Archive))
                            .on_click(move |_, _, cx| {
                                e_archive.update(cx, |this, cx| {
                                    this.archive_message(account_id, msg_id, cx);
                                });
                            }),
                    )
                    .item(
                        PopupMenuItem::new("删除")
                            .icon(Icon::new(IconName::Trash))
                            .on_click(move |_, _, cx| {
                                e_delete.update(cx, |this, cx| {
                                    this.delete_message(account_id, msg_id, cx);
                                });
                            }),
                    );
            }
            menu = menu
                .separator()
                .item(
                    PopupMenuItem::new(if eml_exporting {
                        "导出中..."
                    } else {
                        "导出为 .eml"
                    })
                    .disabled(eml_exporting)
                    .icon(Icon::new(IconName::Download))
                    .on_click(move |_, _, cx| {
                        let p = folder_eml.clone();
                        e_eml.update(cx, |this, cx| {
                            this.request_export_eml(account_id, msg_id, uid, p, cx);
                        });
                    }),
                )
                .item(
                    PopupMenuItem::new("复制邮件正文")
                        .icon(Icon::new(IconName::Copy))
                        .on_click(move |_, _, cx| {
                            let text = copy_text.clone();
                            e_copy.update(cx, |this, cx| this.copy_text_to_clipboard(text, cx));
                        }),
                )
                .item(
                    PopupMenuItem::new(if show_raw_source {
                        "返回正文"
                    } else {
                        "查看邮件原文"
                    })
                    .icon(Icon::new(IconName::FileCode))
                    .on_click(move |_, _, cx| {
                        e_raw.update(cx, |this, cx| this.toggle_raw_source(msg_id, cx));
                    }),
                );
            if let Some((tr_label, is_toggle)) = translation_action {
                let is_loading = tr_label == "正在翻译…";
                menu = menu.item(
                    PopupMenuItem::new(tr_label)
                        .disabled(is_loading)
                        .icon(Icon::new(IconName::Globe))
                        .on_click(move |_, _, cx| {
                            e_tr.update(cx, |this, cx| {
                                if is_toggle {
                                    this.toggle_reader_translation_visibility(msg_id, cx);
                                } else {
                                    this.request_reader_translation(msg_id, true, cx);
                                }
                            });
                        }),
                );
            }
            if let Some(url) = unsub_url {
                menu = menu.separator().item(
                    PopupMenuItem::new("退订")
                        .icon(Icon::new(IconName::MailX))
                        .on_click(move |_, _, cx| {
                            let u = url.clone();
                            e_unsub.update(cx, |this, cx| {
                                this.trigger_unsubscribe(&u, unsubscribe_one_click, cx);
                            });
                        }),
                );
            }
            menu
        })
        .on_open_change(move |open, _, cx| {
            popup_entity.update(cx, |app, cx| {
                app.set_popup_occlusion(PopupOcclusionSource::ReaderCardMenu(msg_id), *open);
                cx.notify();
            });
        })
        .into_any_element()
}

thread_local! {
    static EXPANDED_RECIPIENT_CARDS: std::cell::RefCell<std::collections::HashSet<u32>> =
        std::cell::RefCell::new(std::collections::HashSet::new());
    static SYNCED_THREAD_CURRENT_CARD: std::cell::RefCell<Option<(u64, u32)>> =
        const { std::cell::RefCell::new(None) };
}

fn is_card_recipients_expanded(msg_id: u32) -> bool {
    EXPANDED_RECIPIENT_CARDS.with(|set| set.borrow().contains(&msg_id))
}

fn toggle_card_recipients_expanded(msg_id: u32) {
    EXPANDED_RECIPIENT_CARDS.with(|set| {
        let mut set = set.borrow_mut();
        if !set.remove(&msg_id) {
            set.insert(msg_id);
        }
    });
}

/// 渲染单张邮件正文卡片（用于单封邮件与原生降级视图的多张叠放卡片）。
///
/// `bg_pick` 为 B-5 的单封邮件亮 / 暗背景覆盖（`Some(false)` 强制亮色、
/// `Some(true)` 强制暗色、`None` 跟随主题；会话级状态，不持久化）。
#[allow(clippy::too_many_arguments)]
fn render_message_card(
    account_id: u32,
    msg_id: u32,
    rfc_message_id: &str,
    subject: &str,
    sender: &str,
    recipients: &str,
    cc: &str,
    // 发件人仿冒警告显示模型（三处阅读器共用同一判定，见 `HylkiApp::spoof_warning`）。
    spoof: kitemail_mail_core::verify::SpoofWarning,
    // 已读回执卡片的状态（由 `HylkiApp::receipt_card` 统一判定）。
    receipt_card: ReceiptCardState,
    date_display: &str,
    date_ts: i64,
    date_style: &str,
    clock_style: &str,
    body_text: &str,
    body_html: Option<&str>,
    body_loaded: bool,
    body_pending: bool,
    prefer_plain: bool,
    block_remote_images: bool,
    clean_links: bool,
    show_remote_banner: bool,
    is_collapsed: bool,
    show_raw_source: bool,
    quote_expanded: bool,
    zoom_percent: u32,
    bg_pick: Option<bool>,
    forced_theme_bg: Option<bool>,
    card_chrome: bool,
    always_show_recipients: bool,
    card_attachments: bool,
    attachments: &[AttachmentMeta],
    is_current: bool,
    quick_reply_detail: std::sync::Arc<MessageDetail>,
    more_menu: gpui_kit::AnyElement,
    body_view: BodyView,
    scale_factor: f32,
    p: &theme::HylkiPalette,
    app: &mut HylkiApp,
    cx: &mut Context<HylkiApp>,
) -> gpui_kit::AnyElement {
    let app_for_link = cx.entity().downgrade();
    let app_for_quote_link = app_for_link.clone();
    let (canvas, border, muted_fg, accent) = (p.canvas, p.border, p.text_muted, p.accent);
    let formatted_date =
        kitemail_mail_core::format_message_datetime(date_ts, date_display, date_style, clock_style);
    let (sender_name, sender_email) = split_sender(sender);
    let display_name = if sender_name.is_empty() {
        sender.to_string()
    } else {
        sender_name
    };
    // 「未核验」对用户不是可行动的结论（很多服务商干脆不写校验头），因此只在
    // 有明确结论时显示徽标：已验证 / 可疑 / 认证失败。
    let trust_badge = trust_badge_info(&spoof, p);
    let spoof_banner = spoof.banner;
    let detected_invite = if body_text.contains("BEGIN:VCALENDAR") {
        kitemail_mail_core::invite::parse(body_text)
    } else {
        None
    };
    let has_ics_attachment = attachments
        .iter()
        .any(|a| a.filename.to_ascii_lowercase().ends_with(".ics"));

    // 折叠态：紧凑显示展开箭头 + 头像 + 发件人 + 单行摘要 + 时间 + 更多菜单。
    if is_collapsed {
        let snippet = first_snippet_line(body_text);
        let has_snippet = !snippet.is_empty();
        return h_flex()
            .bg(p.surface_raised)
            .rounded(px(12.0))
            .border_1()
            .border_color(if is_current {
                accent.opacity(0.45)
            } else {
                border
            })
            .shadow_xs()
            .px(px(20.0))
            .py(px(12.0))
            .gap_2()
            .items_center()
            .child(
                h_flex()
                    .id(("reader-card-hdr", msg_id))
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_thread_card_collapsed(msg_id, cx);
                    }))
                    .child(avatar::avatar(&display_name, &sender_email, 28.0))
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(p.text)
                            .child(SharedString::from(display_name)),
                    )
                    .when(has_snippet, |el| {
                        el.child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .text_color(muted_fg)
                                .truncate()
                                .child(SharedString::from(snippet)),
                        )
                    })
                    .when(!has_snippet, |el| el.child(div().flex_1()))
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_xs()
                            .text_color(muted_fg)
                            .child(SharedString::from(formatted_date.clone())),
                    ),
            )
            .child(more_menu)
            .into_any_element();
    }

    let cc_list = recipient_list(cc);
    let recipient_list = recipient_list(recipients);
    let zoom_scale = (zoom_percent.clamp(50, 250) as f32) / 100.0;
    let body_font_px = 14.0 * zoom_scale;
    let forced_dark = bg_pick.or(forced_theme_bg);
    let (body_bg, body_fg) = theme::reader_body_colors(forced_dark.unwrap_or(app.dark_mode));
    let body_muted = body_fg.opacity(0.75);
    let (card_bg, _) = theme::reader_body_colors(app.dark_mode);

    // 决定原生富文本渲染内容：有 HTML 且未切纯文本模式时渲染净化后的 HTML，
    // 否则将纯文本安全转义后通过 TextView::new(&state) 渲染，
    // 并拆出历史引用块以支持默认折叠（`⋯ 显示引用内容 (N 行)`）。
    let (eff_body_text, eff_body_html): (&str, Option<&str>) = if !show_raw_source {
        if let Some(st) = app.reader_translations.get(&msg_id) {
            if st.show_translation {
                if let crate::ui::translate::TranslateRunState::Done(ref t) = st.run {
                    (t.plain_text.as_str(), t.html.as_deref().or(body_html))
                } else {
                    (body_text, body_html)
                }
            } else {
                (body_text, body_html)
            }
        } else {
            (body_text, body_html)
        }
    } else {
        (body_text, body_html)
    };
    let card_pgp_status = app.selected_message.as_ref().and_then(|d| {
        d.thread_messages
            .iter()
            .find(|tm| tm.id == msg_id)
            .and_then(|tm| tm.pgp_status.clone())
            .or_else(|| {
                (is_current || d.id == msg_id)
                    .then(|| d.pgp_status.clone())
                    .flatten()
            })
    });

    let body_view_is_native = body_view == BodyView::Native;
    let body_input = ReaderBodyInput {
        body_view_is_native,
        show_raw_source,
        prefer_plain,
        block_remote_images,
        clean_links,
        need_body_or_blocked_count: true,
        need_native_parts: true,
        rfc_message_id,
        sender,
        recipients,
        cc,
        formatted_date: &formatted_date,
        subject,
        body_text: eff_body_text,
        body_html: eff_body_html,
    };
    let (main_html, quoted_part, blocked_images, new_cache_entry) = resolve_reader_body(
        app.reader_session.reader_body_cache.get(&msg_id),
        &body_input,
    );
    if let Some(entry) = new_cache_entry {
        app.reader_session.reader_body_cache.insert(msg_id, entry);
    }
    let text_state: Option<Entity<TextViewState>> = if body_view != BodyView::Native {
        app.reader_session.reader_text_states.remove(&msg_id);
        None
    } else {
        Some(app.ensure_reader_text_state(msg_id, &main_html, cx))
    };

    let card_attachment_ids: Vec<u32> = attachments.iter().map(|a| a.id).collect();
    let entity_for_att = cx.entity();
    let attachment_rows: Vec<gpui_kit::AnyElement> = attachments
        .iter()
        .map(|att| {
            let att_id = att.id;
            let filename = att.filename.clone();
            let entity_att = entity_for_att.clone();
            render_attachment_chip(("save-att", att_id), att, 240.0, p, move |_, cx| {
                let name = filename.clone();
                entity_att.update(cx, |this, cx| this.save_attachment(att_id, &name, cx));
            })
        })
        .collect();

    v_flex()
        .when(body_view != BodyView::Native, |card| {
            card.flex_1().min_h_0()
        })
        .when(card_chrome, |card| {
            card.bg(card_bg)
                .rounded(px(12.0))
                .border_1()
                .border_color(if is_current {
                    accent.opacity(0.45)
                } else {
                    border
                })
                .shadow_xs()
                .p(px(20.0))
        })
        .when(!card_chrome, |card| card.bg(card_bg).py_2())
        .gap_3()
        .child(
            v_flex()
                .gap_1()
                .child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .child(
                            h_flex()
                                .id(("reader-card-hdr", msg_id))
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .items_center()
                                .gap_2()
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.toggle_thread_card_collapsed(msg_id, cx);
                                }))
                                .child(avatar::avatar(&display_name, &sender_email, CARD_AVATAR))
                                .child(
                                    v_flex()
                                        .min_w_0()
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(gpui_kit::FontWeight::BOLD)
                                                .text_color(p.text)
                                                .truncate()
                                                .child(SharedString::from(display_name)),
                                        )
                                        .when(!sender_email.is_empty(), |el| {
                                            el.child(
                                                div()
                                                    .text_xs()
                                                    .text_color(muted_fg)
                                                    .truncate()
                                                    .child(SharedString::from(format!(
                                                        "<{sender_email}>"
                                                    ))),
                                            )
                                        }),
                                )
                                .when_some(trust_badge, |el, (label, color)| {
                                    el.child(render_trust_badge(label, color, canvas))
                                })
                                .child(div().flex_1())
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .text_xs()
                                        .text_color(muted_fg)
                                        .child(SharedString::from(formatted_date)),
                                ),
                        )
                        .child(
                            Button::new(("card-quick-reply", msg_id))
                                .ghost()
                                .compact()
                                .icon(IconName::Reply)
                                .tooltip("回复")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.start_reply(&quick_reply_detail, window, cx);
                                })),
                        )
                        .child(more_menu),
                )
                .when(!recipient_list.is_empty() || !cc_list.is_empty(), |el| {
                    let temp_expanded =
                        !always_show_recipients && is_card_recipients_expanded(msg_id);
                    let show_lines = always_show_recipients || temp_expanded;
                    if show_lines {
                        el.child(
                            v_flex()
                                // 与发件人姓名块左对齐：头像宽度 + 头部 gap_2。
                                .pl(px(CARD_AVATAR + 8.0))
                                .gap_0p5()
                                .text_xs()
                                .text_color(muted_fg)
                                .when(!recipient_list.is_empty(), |row| {
                                    row.child(div().truncate().child(SharedString::from(format!(
                                        "收件人：{recipient_list}"
                                    ))))
                                })
                                .when(!cc_list.is_empty(), |row| {
                                    row.child(
                                        div()
                                            .truncate()
                                            .child(SharedString::from(format!("抄送：{cc_list}"))),
                                    )
                                })
                                .when(!always_show_recipients, |col| {
                                    col.child(
                                        h_flex().pt_0p5().child(
                                            Button::new(("card-recip-hide", msg_id))
                                                .ghost()
                                                .compact()
                                                .label("收起收件人")
                                                .on_click(cx.listener(move |_, _, _, cx| {
                                                    toggle_card_recipients_expanded(msg_id);
                                                    cx.notify();
                                                })),
                                        ),
                                    )
                                }),
                        )
                    } else {
                        el.child(
                            h_flex().pl(px(CARD_AVATAR + 8.0)).child(
                                Button::new(("card-recip-show", msg_id))
                                    .ghost()
                                    .compact()
                                    .label("查看收件人")
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        toggle_card_recipients_expanded(msg_id);
                                        cx.notify();
                                    })),
                            ),
                        )
                    }
                }),
        )
        .when(show_raw_source, |card| {
            card.child(
                h_flex()
                    .px_3()
                    .py_1()
                    .items_center()
                    .justify_between()
                    .rounded(px(8.0))
                    .bg(canvas)
                    .border_1()
                    .border_color(border)
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                            .text_color(muted_fg)
                            .child("邮件原文视图（原始信头与正文源码）"),
                    )
                    .child(
                        Button::new(("exit-raw-source", msg_id))
                            .outline()
                            .compact()
                            .label("返回正文")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_raw_source(msg_id, cx);
                            })),
                    ),
            )
        })
        .when_some(
            if show_raw_source {
                None
            } else {
                card_pgp_status
            },
            |card, pgp_status| {
                let status_for_retry = pgp_status.clone();
                card.child(render_pgp_status_banner(
                    ("pgp-retry-card", msg_id),
                    &pgp_status,
                    p,
                    move |this: &mut HylkiApp, _, cx| {
                        this.trigger_pgp_decrypt_retry(
                            account_id,
                            msg_id,
                            Some(&status_for_retry),
                            cx,
                        );
                    },
                    cx,
                ))
            },
        )
        .when_some(spoof_banner, |card, warning| {
            card.child(render_spoof_banner(warning, p, true))
        })
        .when(receipt_card.visible(), |card| {
            card.child(render_receipt_card(
                ("send-mdn", msg_id),
                ("ignore-mdn", msg_id),
                receipt_card,
                p,
                move |this: &mut HylkiApp, _, cx| {
                    this.answer_read_receipt(account_id, msg_id, true, false, cx);
                },
                move |this: &mut HylkiApp, _, cx| {
                    this.answer_read_receipt(account_id, msg_id, false, false, cx);
                },
                cx,
            ))
        })
        .when(detected_invite.is_some() || has_ics_attachment, |card| {
            let title = detected_invite
                .as_ref()
                .map(|i| i.summary.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "日历会议邀请 (.ics)".to_string());
            let loc = detected_invite
                .as_ref()
                .map(|i| i.location.clone())
                .unwrap_or_default();
            let org = detected_invite
                .as_ref()
                .and_then(|i| i.organizer.as_ref())
                .map(|o| {
                    if o.name.is_empty() {
                        o.email.clone()
                    } else {
                        format!("{} <{}>", o.name, o.email)
                    }
                })
                .unwrap_or_default();
            let can_reply = detected_invite.as_ref().is_some_and(|inv| {
                inv.organizer
                    .as_ref()
                    .is_some_and(|o| !o.email.trim().is_empty())
            });
            let reply_disabled_reason = if detected_invite.is_none() {
                "无法解析此日程邀请内容，请保存 .ics 附件后在日历应用中处理"
            } else {
                "此日程邀请缺少组织者邮箱，无法直接发送回复"
            };
            let inv_for_accept = detected_invite.clone();
            let inv_for_tentative = detected_invite.clone();
            let inv_for_decline = detected_invite.clone();
            card.child(
                v_flex()
                    .px_3()
                    .py_2()
                    .gap_1p5()
                    .rounded(px(8.0))
                    .bg(canvas)
                    .border_1()
                    .border_color(border)
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .child(SharedString::from(title)),
                            )
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .child(
                                        Button::new(("ics-accept", msg_id))
                                            .outline()
                                            .compact()
                                            .disabled(!can_reply)
                                            .when(!can_reply, |b| b.tooltip(reply_disabled_reason))
                                            .label("接受")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Some(ref inv) = inv_for_accept {
                                                    this.reply_to_calendar_invite(
                                                        account_id, msg_id, inv, "ACCEPTED", cx,
                                                    );
                                                }
                                            })),
                                    )
                                    .child(
                                        Button::new(("ics-tentative", msg_id))
                                            .outline()
                                            .compact()
                                            .disabled(!can_reply)
                                            .when(!can_reply, |b| b.tooltip(reply_disabled_reason))
                                            .label("暂定")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Some(ref inv) = inv_for_tentative {
                                                    this.reply_to_calendar_invite(
                                                        account_id,
                                                        msg_id,
                                                        inv,
                                                        "TENTATIVE",
                                                        cx,
                                                    );
                                                }
                                            })),
                                    )
                                    .child(
                                        Button::new(("ics-decline", msg_id))
                                            .outline()
                                            .compact()
                                            .disabled(!can_reply)
                                            .when(!can_reply, |b| b.tooltip(reply_disabled_reason))
                                            .label("拒绝")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Some(ref inv) = inv_for_decline {
                                                    this.reply_to_calendar_invite(
                                                        account_id, msg_id, inv, "DECLINED", cx,
                                                    );
                                                }
                                            })),
                                    ),
                            ),
                    )
                    .when(!loc.is_empty() || !org.is_empty(), |el| {
                        let meta = [
                            (!org.is_empty()).then(|| format!("组织者：{org}")),
                            (!loc.is_empty()).then(|| format!("地点：{loc}")),
                        ]
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join(" · ");
                        el.child(
                            div()
                                .text_xs()
                                .text_color(muted_fg)
                                .child(SharedString::from(meta)),
                        )
                    }),
            )
        })
        .when(
            !show_raw_source && blocked_images > 0 && show_remote_banner,
            |card| {
                card.child(render_remote_images_banner(
                    ("allow-remote-img", msg_id),
                    blocked_images,
                    p,
                    move |this: &mut HylkiApp, _, cx| {
                        this.allow_remote_images_for(msg_id, cx);
                    },
                    cx,
                ))
            },
        )
        .when_some(text_state, |card, text_state| {
            card.child({
                div()
                    .when(show_raw_source, |el| {
                        el.p_3()
                            .rounded(px(8.0))
                            .bg(canvas)
                            .border_1()
                            .border_color(border)
                            .text_size(px((12.0 * zoom_scale).max(10.0)))
                    })
                    .when(!show_raw_source, |el| el.text_size(px(body_font_px)))
                    .when(forced_dark.is_some(), |el| {
                        el.bg(body_bg)
                            .rounded(px(8.0))
                            .border_1()
                            .border_color(border)
                            .p_2()
                    })
                    .text_color(if body_loaded { body_fg } else { body_muted })
                    .child(
                        TextView::new(&text_state)
                            .image_source(move |uri| {
                                crate::webview_host::mail_image_source(uri, !block_remote_images)
                            })
                            .on_link_click(move |url, event, _, cx| {
                                HylkiApp::open_clicked_mail_link(&app_for_link, url, event, cx);
                            })
                            .link_tooltip(|url, _, cx| {
                                let url = url.clone();
                                cx.new(move |_| LinkPreviewTooltip { url: url.clone() })
                                    .into()
                            }),
                    )
            })
        })
        .when(body_view == BodyView::Loading, |card| {
            card.child(
                body_loading(body_bg, body_muted, body_pending)
                    .flex_1()
                    .min_h_0(),
            )
        })
        .when(body_view == BodyView::Html, |card| {
            #[cfg(windows)]
            {
                if let Some(host) = app.webview.reader_webview.as_ref().cloned() {
                    let visible =
                        app.reader_webview_base_visible() && !app.reader_webview_yields_to_popup();
                    let reserved_bottom = app.reader_webview_bottom_clearance_px();
                    card.child(reader_shared::render_webview_slot(
                        host,
                        visible,
                        scale_factor,
                        Some(reserved_bottom),
                        true,
                    ))
                } else {
                    card.child(
                        body_loading(body_bg, body_muted, body_pending)
                            .flex_1()
                            .min_h_0(),
                    )
                }
            }
            #[cfg(not(windows))]
            card
        })
        .when_some(quoted_part, |card, (q_html, lines)| {
            card.child(render_quote_section(
                ("quote-fold-btn", msg_id),
                SharedString::from(format!("reader-quote-{msg_id}")),
                q_html,
                lines,
                quote_expanded,
                !block_remote_images,
                Some(body_bg),
                body_muted,
                accent.opacity(0.45),
                (body_font_px - 1.0).max(11.0),
                app_for_quote_link.clone(),
                move |this: &mut HylkiApp, _, cx| {
                    this.toggle_quote_expanded(msg_id, cx);
                },
                true,
                cx,
            ))
        })
        .when(!body_loaded && !body_pending, |card| {
            card.child(
                h_flex().child(
                    Button::new(("load-thread-body", msg_id))
                        .outline()
                        .compact()
                        .label("加载完整正文")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(ref w) = this.worker {
                                w.send(MailRequest::LoadMessageBody {
                                    account_id,
                                    message_id: msg_id,
                                });
                                cx.notify();
                            }
                        })),
                ),
            )
        })
        .when(card_attachments && !attachment_rows.is_empty(), |card| {
            let show_save_all = card_attachment_ids.len() >= 2;
            let save_all_ids = card_attachment_ids;
            card.child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .items_center()
                    .pt_2()
                    .border_t_1()
                    .border_color(border)
                    .children(attachment_rows)
                    .when(show_save_all, |row| {
                        row.child(
                            Button::new(("save-all-att-card", msg_id))
                                .outline()
                                .compact()
                                .icon(IconName::Download)
                                .label("保存全部附件")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.save_all_attachments(save_all_ids.clone(), cx);
                                })),
                        )
                    }),
            )
        })
        .into_any_element()
}

#[cfg(windows)]
pub(crate) fn webview_eligible(
    html: Option<&str>,
    body_pending: bool,
    prefer_plain: bool,
    raw_source: bool,
    collapsed: bool,
) -> bool {
    html.is_some_and(crate::webview_host::supports_document)
        && !body_pending
        && !prefer_plain
        && !raw_source
        && !collapsed
}

pub(crate) fn render(
    app: &mut HylkiApp,
    window: &Window,
    cx: &mut Context<HylkiApp>,
) -> gpui_kit::AnyElement {
    // L-6：阅读器在下方时列表顶栏即窗口顶栏，此处不再重复画窗口控制按钮。
    let pane_top = app.pane_at_window_top();
    render_with_pane_top(app, window, cx, pane_top)
}

/// 同 [`render`]，但由调用方决定是否在阅读器顶栏画窗口控制按钮。
///
/// WP-10-4：内联分屏回复时阅读器在窗格下半部分，窗口控制按钮由上方写信面板承载。
pub(crate) fn render_with_pane_top(
    app: &mut HylkiApp,
    window: &Window,
    cx: &mut Context<HylkiApp>,
    pane_top: bool,
) -> gpui_kit::AnyElement {
    // 避坑清单第 4 条：render 开头先把语义色 Copy 出来。
    let p = theme::current(cx);
    let (canvas, border, muted_fg, accent) = (p.canvas, p.border, p.text_muted, p.accent);
    // B-5 / 第 10 项：折叠判定（偏好「始终折叠」、专注模式与阅读器窗格宽度）要等
    // 当前邮件与配置算好后再做，见下方 `tb_plan`。
    let entity_for_overflow = cx.entity();
    let win_controls = window_controls::render_window_controls("reader-wc", window, cx);

    let Some(detail) = app.selected_message.clone() else {
        return v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(canvas)
            .child(
                h_flex()
                    .h(px(HEADER_HEIGHT))
                    .flex_shrink_0()
                    .items_center()
                    .border_b_1()
                    .border_color(border)
                    .child(window_controls::drag_spacer())
                    .when(pane_top, |bar| bar.child(win_controls)),
            )
            .child(
                v_flex()
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .child(
                        Icon::new(IconName::Mail)
                            .with_size(px(36.0))
                            .text_color(muted_fg),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(muted_fg)
                            .child("选择一封邮件查看正文"),
                    ),
            )
            .into_any_element();
    };

    let owner_label = app.account_label_for(detail.account_id);
    let owner_color = app.account_color_for(detail.account_id).unwrap_or(accent);
    let flagged = detail.flagged;
    let is_unread = app.selected_message_unread();
    let prefer_plain = app.reader_session.reader_prefer_plain;
    let zoom_percent = app.prefs.reader_zoom_percent.clamp(50, 250);
    let forced_theme_bg = match app.prefs.message_theme.as_str() {
        "light" => Some(false),
        "dark" => Some(true),
        _ => None,
    };
    let single_message_card = app.prefs.single_message_card;
    let thread_count = detail.thread_messages.len();
    // 占位详情：正文仍在远端加载中，显示加载提示而不是“加载完整正文”按钮。
    let body_pending = app.reader_session.pending_body_message_id == Some(detail.id);

    // 浮层打开期间正文由 WebView2 快照顶替（见 WebViewHost::set_popup_open），
    // 这里仅在切换邮箱数据目录时降级 WebView2（页内查找与分栏写信均不降级）。
    app.sync_reader_popup_occlusion();
    let unobscured = reader_webview_unobscured(app.mail_dir_switching);

    let date_style = app.prefs.date_style.clone();
    let clock_style = app.prefs.clock_style.clone();
    let clean_links = app.prefs.clean_links;
    let show_remote_banner = app.prefs.show_remote_banner;
    let always_show_recipients = app.prefs.always_show_recipients;
    let card_attachments = app.prefs.card_attachments;
    let show_account_chip = app.prefs.reader_show_account_chip;
    let show_view_switch = app.prefs.reader_show_view_switch;
    let show_theme_switch = app.prefs.reader_show_theme_switch;

    let find_open = app.reader_session.reader_find_open;
    let find_input = app.reader_session.reader_find_input.clone();
    let find_query = app.reader_session.reader_find_query.clone();
    let find_active = app.reader_session.reader_find_active_match;
    let find_total = app.reader_session.reader_find_total_matches;

    // 第 10 项：按 `prefs.reader_toolbar()` 生成左组 / 右组 / 溢出菜单，折叠按
    // 阅读器窗格可用宽度（不是整个窗口宽度）判定；「始终折叠」与专注模式折叠走
    // 同一个渲染条件。配置之外的固定工具（复制正文、新窗口）也参与折叠。
    let layout = app.prefs.reader_toolbar();
    let tr_msg_id = detail.id;
    let tr_action = card_translation_menu_action(app, &detail, detail.id);
    let tr_showing = app
        .reader_translations
        .get(&detail.id)
        .is_some_and(|st| st.show_translation);
    let extra_actions = if tr_action.is_some() { 3 } else { 2 };
    let move_account_id = detail.account_id;
    let move_message_id = detail.id;
    let current_folder_path = detail.folder_path.clone();
    let account_folders: Vec<(String, String)> = app
        .folders_by_account
        .get(&move_account_id)
        .map(|list| {
            list.iter()
                .map(|f| (f.name.clone(), f.path.clone()))
                .collect()
        })
        .unwrap_or_default();
    let tb_context = reader_toolbar::ToolbarContext {
        has_message: true,
        flagged,
        unread: is_unread,
        demo_mode: app.demo_mode,
        find_open,
        has_tags: !app.available_tags.is_empty(),
        has_folders: !account_folders.is_empty(),
    };
    let force_fold_all =
        app.prefs.reader_toolbar_fold_right || (app.focus_mode && app.prefs.focus_fold_toolbar);
    let progressive_plan = reader_toolbar::plan_progressive(
        &layout,
        &tb_context,
        extra_actions,
        app.reader_pane_width(window),
        force_fold_all,
    );
    let tb_plan = progressive_plan.plan;
    let extra_kept = progressive_plan.extra_kept;
    let has_overflow = progressive_plan.has_overflow;

    #[cfg(windows)]
    let body_view = if thread_count <= 1 {
        app.webview.reader_webview_is_thread = false;
        app.webview.reader_thread_synced_folds = None;
        app.webview.reader_thread_synced_meta = None;
        use crate::webview_host::{build_body_document, DocumentAppearance, DocumentMode};
        use std::hash::{Hash, Hasher};

        let tr_state = app.reader_translations.get(&detail.id);
        let tr_active_html = tr_state.and_then(|st| {
            if st.show_translation {
                if let crate::ui::translate::TranslateRunState::Done(ref t) = st.run {
                    return t.html.as_deref();
                }
            }
            None
        });
        let html = tr_active_html.or(detail.body_html.as_deref());
        let tr_cache_sig = tr_state.map(|st| {
            let done = matches!(st.run, crate::ui::translate::TranslateRunState::Done(_));
            (st.generation, done, st.show_translation)
        });
        let block_remote = !app.remote_images_allowed(detail.id);
        let eligible = webview_eligible(
            html,
            body_pending,
            prefer_plain,
            app.reader_session
                .raw_source_message_ids
                .contains(&detail.id),
            app.reader_session
                .collapsed_thread_cards
                .contains(&detail.id),
        );
        let forced_dark = app
            .reader_session
            .message_bg_picks
            .get(&detail.id)
            .copied()
            .or(forced_theme_bg);
        let dark = forced_dark.unwrap_or(app.dark_mode);
        let (background, foreground) = theme::reader_body_colors(dark);
        let appearance = DocumentAppearance {
            dark,
            zoom_percent,
            ui_text_scale_percent: app.prefs.ui_text_scale_percent,
            background,
            foreground,
        };
        let key = html.filter(|_| eligible).map(|_| {
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            detail.id.hash(&mut hasher);
            app.reader_session.selected_detail_rev.hash(&mut hasher);
            appearance.hash(&mut hasher);
            block_remote.hash(&mut hasher);
            false.hash(&mut hasher);
            tr_cache_sig.hash(&mut hasher);
            hasher.finish()
        });
        if key.is_none() && app.webview.reader_webview_key.take().is_some() {
            if let Some(host) = app.webview.reader_webview.clone() {
                cx.defer_in(window, move |this, _, _| {
                    if this.webview.reader_webview_key.is_none() {
                        if host.retire_for_remote_reload(false) {
                            this.webview.reader_webview = None;
                        } else {
                            host.clear_find();
                            let _ = host.load(b"<!doctype html>".to_vec());
                        }
                    }
                });
            }
        }
        let new_key = key.filter(|key| app.webview.reader_webview_key != Some(*key));
        if let Some(key) = new_key {
            let document = build_body_document(html.unwrap(), appearance);
            app.webview.reader_webview_key = Some(key);
            let message_id = detail.id;
            cx.defer_in(window, move |this, window, cx| {
                if this.webview.reader_webview_key != Some(key)
                    || this.selected_message.as_ref().map(|message| message.id) != Some(message_id)
                {
                    return;
                }
                if this
                    .webview
                    .reader_webview
                    .as_ref()
                    .is_some_and(|host| host.retire_for_remote_reload(!block_remote))
                {
                    this.webview.reader_webview = None;
                }
                if let Some(host) = this.ensure_reader_webview(window, cx) {
                    let _ = host.load_document(document, !block_remote, DocumentMode::SingleBody);
                    if this.reader_session.reader_find_open
                        && !this.reader_session.reader_find_query.trim().is_empty()
                    {
                        host.set_find_query(
                            &this.reader_session.reader_find_query,
                            this.reader_session.reader_find_active_match,
                        );
                    } else {
                        host.clear_find();
                    }
                }
                cx.notify();
            });
        }
        let view = BodyView::for_document(
            eligible && unobscured,
            new_key.is_some(),
            app.webview.reader_webview.as_deref(),
        );
        if let Some(host) = app.webview.reader_webview.clone() {
            if view != BodyView::Html || app.reader_webview_yields_to_popup() {
                cx.defer_in(window, move |_, _, _| host.set_visible(false));
            }
        }
        view
    } else {
        use crate::reader_thread_doc::{
            build_thread_document, ThreadCardRenderInput, ThreadDocContext,
        };
        use crate::webview_host::DocumentMode;
        use std::hash::{Hash, Hasher};

        let thread_eligible = !prefer_plain;
        let current_folds = crate::app::sorted_thread_collapsed_ids(
            &detail,
            &app.reader_session.collapsed_thread_cards,
        );
        let current_meta_hash = {
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            for tm in &detail.thread_messages {
                tm.id.hash(&mut hasher);
                tm.flagged.hash(&mut hasher);
                (app.pending_eml_export == Some(tm.id)).hash(&mut hasher);
            }
            hasher.finish()
        };

        let key = thread_eligible.then(|| {
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            true.hash(&mut hasher);
            detail.account_id.hash(&mut hasher);
            detail.thread_messages.len().hash(&mut hasher);
            zoom_percent.hash(&mut hasher);
            app.prefs.ui_text_scale_percent.hash(&mut hasher);
            app.dark_mode.hash(&mut hasher);
            app.prefs.theme_id.hash(&mut hasher);
            date_style.hash(&mut hasher);
            clock_style.hash(&mut hasher);
            show_remote_banner.hash(&mut hasher);
            always_show_recipients.hash(&mut hasher);
            card_attachments.hash(&mut hasher);
            app.demo_mode.hash(&mut hasher);
            app.prefs.read_receipt_policy.hash(&mut hasher);
            // 仿冒警告横幅受开关控制（Suspicious 级别），切换后要重建文档。
            app.prefs.show_spoof_banner.hash(&mut hasher);
            // 头像来源开关影响卡片头像，纳入键以在切换后重建文档。
            app.prefs.use_gravatar.hash(&mut hasher);
            app.prefs.sender_logos.hash(&mut hasher);
            app.prefs.translation_engine.hash(&mut hasher);
            body_pending.hash(&mut hasher);
            for tm in &detail.thread_messages {
                tm.id.hash(&mut hasher);
                tm.subject.hash(&mut hasher);
                tm.body_text.hash(&mut hasher);
                tm.body_html.hash(&mut hasher);
                tm.attachments.len().hash(&mut hasher);
                app.reader_session
                    .raw_source_message_ids
                    .contains(&tm.id)
                    .hash(&mut hasher);
                (!app.remote_images_allowed(tm.id)).hash(&mut hasher);
                if let Some(tr) = app.reader_translations.get(&tm.id) {
                    let tag: u8 = match &tr.run {
                        crate::ui::translate::TranslateRunState::Loading => 1,
                        crate::ui::translate::TranslateRunState::Done(_) => 2,
                        crate::ui::translate::TranslateRunState::Failed(_) => 3,
                    };
                    (true, tr.generation, tag, tr.show_translation).hash(&mut hasher);
                } else {
                    false.hash(&mut hasher);
                }
                // 回执卡片随请求与处理状态（已发 / 已拒绝 / 待投递）重建文档。
                tm.receipt.is_some().hash(&mut hasher);
                tm.receipt_answer.map(|a| a.as_str()).hash(&mut hasher);
                // 投递在途时卡片要先消失，等 worker 回执再按新状态重建。
                app.reader_session
                    .receipt_inflight
                    .contains(&(detail.account_id, tm.id))
                    .hash(&mut hasher);
                let card_dark = app
                    .reader_session
                    .message_bg_picks
                    .get(&tm.id)
                    .copied()
                    .or(forced_theme_bg)
                    .unwrap_or(app.dark_mode);
                card_dark.hash(&mut hasher);
            }
            hasher.finish()
        });

        if key.is_none() && app.webview.reader_webview_key.take().is_some() {
            app.webview.reader_webview_is_thread = false;
            app.webview.reader_thread_synced_folds = None;
            app.webview.reader_thread_synced_meta = None;
            if let Some(host) = app.webview.reader_webview.clone() {
                cx.defer_in(window, move |this, _, _| {
                    if this.webview.reader_webview_key.is_none() {
                        host.clear_find();
                        let _ = host.load(b"<!doctype html>".to_vec());
                    }
                });
            }
        }

        let new_key = key.filter(|key| app.webview.reader_webview_key != Some(*key));
        if let Some(key) = new_key {
            let tr_engine = kitemail_mail_core::translate::EngineKind::from_config(
                &app.prefs.translation_engine,
            );
            let mut card_meta: Vec<(
                ReceiptCardState,
                kitemail_mail_core::verify::SpoofWarning,
                bool,
            )> = Vec::with_capacity(detail.thread_messages.len());
            for tm in &detail.thread_messages {
                let is_current = tm.id == detail.id;
                let is_collapsed = app.reader_session.collapsed_thread_cards.contains(&tm.id);
                let receipt_card = app.receipt_card(
                    detail.account_id,
                    tm.id,
                    tm.receipt.as_ref(),
                    tm.receipt_answer,
                    if is_current {
                        detail.folder_path.as_str()
                    } else {
                        tm.folder_path.as_str()
                    },
                    &tm.sender,
                    &tm.recipients,
                    &tm.cc,
                    !is_collapsed,
                );
                let spoof = app.spoof_warning(
                    detail.account_id,
                    &tm.sender,
                    if is_current {
                        detail.sender_check.as_ref()
                    } else {
                        None
                    },
                    if is_current {
                        detail.auth_results.as_deref()
                    } else {
                        None
                    },
                );
                let encrypted = app.is_message_encrypted(&detail, tm.id);
                card_meta.push((receipt_card, spoof, encrypted));
            }
            let inputs: Vec<ThreadCardRenderInput<'_>> = detail
                .thread_messages
                .iter()
                .zip(card_meta)
                .map(|(tm, (receipt_card, spoof, encrypted))| {
                    let is_current = tm.id == detail.id;
                    let is_collapsed = app.reader_session.collapsed_thread_cards.contains(&tm.id);
                    let card_dark = app
                        .reader_session
                        .message_bg_picks
                        .get(&tm.id)
                        .copied()
                        .or(forced_theme_bg)
                        .unwrap_or(app.dark_mode);
                    ThreadCardRenderInput {
                        message: tm,
                        is_current,
                        is_collapsed,
                        show_raw_source: app.reader_session.raw_source_message_ids.contains(&tm.id),
                        block_remote: !app.remote_images_allowed(tm.id),
                        card_dark,
                        card_pending: is_current && body_pending,
                        eml_exporting: app.pending_eml_export == Some(tm.id),
                        spoof,
                        unsubscribe_url: if is_current {
                            detail.unsubscribe_url.as_deref()
                        } else {
                            None
                        },
                        receipt_card,
                        translation: app.reader_translations.get(&tm.id),
                        encrypted,
                    }
                })
                .collect();
            let initial_anchor = app
                .webview
                .reader_thread_scroll_anchor
                .filter(|(d_id, _, _)| *d_id == detail.id)
                .map(|(_, card_id, offset)| (card_id, offset));
            let ctx = ThreadDocContext {
                detail: &detail,
                cards: &inputs,
                palette: &p,
                app_dark_mode: app.dark_mode,
                zoom_percent,
                ui_text_scale_percent: app.prefs.ui_text_scale_percent,
                date_style: &date_style,
                clock_style: &clock_style,
                show_remote_banner,
                always_show_recipients,
                card_attachments,
                demo_mode: app.demo_mode,
                initial_anchor,
                translation_engine: tr_engine,
            };
            let (document, any_remote_allowed) = build_thread_document(&ctx);
            app.webview.reader_webview_key = Some(key);
            app.webview.reader_webview_is_thread = true;
            app.webview.reader_thread_synced_folds = Some(current_folds.clone());
            app.webview.reader_thread_synced_meta = Some(current_meta_hash);
            let message_id = detail.id;
            SYNCED_THREAD_CURRENT_CARD.with(|cell| {
                *cell.borrow_mut() = None;
            });
            cx.defer_in(window, move |this, window, cx| {
                if this.webview.reader_webview_key != Some(key)
                    || this.selected_message.as_ref().map(|message| message.id) != Some(message_id)
                {
                    return;
                }
                if this
                    .webview
                    .reader_webview
                    .as_ref()
                    .is_some_and(|host| host.retire_for_remote_reload(any_remote_allowed))
                {
                    this.webview.reader_webview = None;
                }
                if let Some(host) = this.ensure_reader_webview(window, cx) {
                    let _ = host.load_document(
                        document,
                        any_remote_allowed,
                        DocumentMode::ThreadContainer,
                    );
                    let (next_ver, _) = host.load_status();
                    SYNCED_THREAD_CURRENT_CARD.with(|cell| {
                        *cell.borrow_mut() = Some((next_ver, message_id));
                    });
                    if this.reader_session.reader_find_open
                        && !this.reader_session.reader_find_query.trim().is_empty()
                    {
                        host.set_find_query(
                            &this.reader_session.reader_find_query,
                            this.reader_session.reader_find_active_match,
                        );
                    } else {
                        host.clear_find();
                    }
                }
                cx.notify();
            });
        }

        let view = BodyView::for_document(
            thread_eligible && unobscured,
            new_key.is_some(),
            app.webview.reader_webview.as_deref(),
        );
        if new_key.is_none() && view == BodyView::Html {
            if let Some(host) = app.webview.reader_webview.clone() {
                let (version, _) = host.load_status();
                if app.webview.reader_thread_synced_folds.as_ref() != Some(&current_folds) {
                    app.webview.reader_thread_synced_folds = Some(current_folds.clone());
                    let ids_json = current_folds
                        .iter()
                        .map(u32::to_string)
                        .collect::<Vec<_>>()
                        .join(",");
                    let script = format!(
                        "window.__kitemailSyncFolded&&window.__kitemailSyncFolded([{ids_json}]);"
                    );
                    let h = host.clone();
                    cx.defer_in(window, move |_, _, _| {
                        if h.load_status() == (version, BodyView::Html) {
                            h.execute_script(&script);
                        }
                    });
                }
                if app.webview.reader_thread_synced_meta != Some(current_meta_hash) {
                    app.webview.reader_thread_synced_meta = Some(current_meta_hash);
                    let meta_items: Vec<String> = detail
                        .thread_messages
                        .iter()
                        .map(|tm| {
                            format!(
                                "{{\"id\":{},\"flagged\":{},\"exporting\":{}}}",
                                tm.id,
                                tm.flagged,
                                app.pending_eml_export == Some(tm.id)
                            )
                        })
                        .collect();
                    let script = format!(
                        "window.__kitemailSyncCardMeta&&window.__kitemailSyncCardMeta([{}]);",
                        meta_items.join(",")
                    );
                    let h = host.clone();
                    cx.defer_in(window, move |_, _, _| {
                        if h.load_status() == (version, BodyView::Html) {
                            h.execute_script(&script);
                        }
                    });
                }
                let current_synced = SYNCED_THREAD_CURRENT_CARD
                    .with(|cell| *cell.borrow() == Some((version, detail.id)));
                if !current_synced {
                    SYNCED_THREAD_CURRENT_CARD.with(|cell| {
                        *cell.borrow_mut() = Some((version, detail.id));
                    });
                    let script = format!(
                        "window.__kitemailSetCurrentCard&&window.__kitemailSetCurrentCard({},true);",
                        detail.id
                    );
                    let h = host.clone();
                    cx.defer_in(window, move |_, _, _| {
                        if h.load_status() == (version, BodyView::Html) {
                            h.execute_script(&script);
                        }
                    });
                }
            }
        }
        if let Some(host) = app.webview.reader_webview.clone() {
            if view != BodyView::Html || app.reader_webview_yields_to_popup() {
                cx.defer_in(window, move |_, _, _| host.set_visible(false));
            }
        }
        view
    };
    #[cfg(not(windows))]
    let body_view = BodyView::Native;
    let body_view = if thread_count <= 1 && body_pending {
        BodyView::Loading
    } else {
        body_view
    };
    let active_native_card_ids: Vec<u32> = if thread_count > 1 {
        if body_view == BodyView::Native {
            detail.thread_messages.iter().map(|tm| tm.id).collect()
        } else {
            Vec::new()
        }
    } else {
        vec![detail.id]
    };
    app.prune_unmounted_occlusion(Some(has_overflow), Some(&active_native_card_ids));

    // 汇总当前会话全部附件 ID（用于顶部「保存全部附件」入口）。
    let all_thread_attachment_ids: Vec<u32> = if thread_count > 1 {
        detail
            .thread_messages
            .iter()
            .flat_map(|tm| tm.attachments.iter().map(|a| a.id))
            .collect()
    } else {
        detail.attachments.iter().map(|a| a.id).collect()
    };
    let any_card_collapsed = thread_count > 1
        && detail
            .thread_messages
            .iter()
            .any(|tm| app.reader_session.collapsed_thread_cards.contains(&tm.id));

    // B-5：标题区亮 / 暗按钮的当前态与目标邮件（多封会话下作用于整条会话）。
    let bg_msg_id = detail.id;
    let bg_thread_ids: Vec<u32> = if thread_count > 1 {
        let mut ids: Vec<u32> = detail.thread_messages.iter().map(|tm| tm.id).collect();
        if !ids.contains(&bg_msg_id) {
            ids.push(bg_msg_id);
        }
        ids
    } else {
        vec![bg_msg_id]
    };
    let bg_msg_picked_dark = app
        .reader_session
        .message_bg_picks
        .get(&bg_msg_id)
        .copied()
        .unwrap_or_else(|| app.effective_message_dark());

    // 构造单卡或原生降级态的多线程叠放卡片列表；多线程由单 WebView2 容器接管时跳过原生卡片构建。
    let cards: Vec<gpui_kit::AnyElement> = if thread_count > 1 {
        if body_view != BodyView::Native {
            Vec::new()
        } else {
            detail
                .thread_messages
                .iter()
                .map(|tm: &ThreadMessage| {
                    let is_current = tm.id == detail.id;
                    let is_collapsed = app.reader_session.collapsed_thread_cards.contains(&tm.id);
                    let show_raw_source =
                        app.reader_session.raw_source_message_ids.contains(&tm.id);
                    let block_remote = !app.remote_images_allowed(tm.id);
                    let card_subject = if tm.subject.trim().is_empty() {
                        detail.subject.clone()
                    } else {
                        tm.subject.clone()
                    };
                    let is_anchor = tm.id == detail.id;
                    let card_detail =
                        std::sync::Arc::new(crate::app::build_thread_card_detail(&detail, tm));
                    let eml_exporting = app.pending_eml_export == Some(tm.id);
                    let tr_menu_action = card_translation_menu_action(app, &detail, tm.id);
                    let quick_reply_detail = std::sync::Arc::clone(&card_detail);
                    let menu = build_card_more_menu(
                        card_detail,
                        show_raw_source,
                        app.demo_mode,
                        eml_exporting,
                        tr_menu_action,
                        cx,
                    );
                    let card_pending = is_current && body_pending;
                    let card_body_view = if card_pending {
                        BodyView::Loading
                    } else {
                        BodyView::Native
                    };
                    // 已读回执：三个阅读入口共用同一判定（卡片可见才可能自动发送）。
                    let receipt_card = app.receipt_card(
                        detail.account_id,
                        tm.id,
                        tm.receipt.as_ref(),
                        tm.receipt_answer,
                        if is_anchor {
                            detail.folder_path.as_str()
                        } else {
                            tm.folder_path.as_str()
                        },
                        &tm.sender,
                        &tm.recipients,
                        &tm.cc,
                        !is_collapsed,
                    );
                    // 发件人仿冒警告：三处阅读器共用同一判定与显示模型。
                    let spoof = app.spoof_warning(
                        detail.account_id,
                        &tm.sender,
                        if is_anchor {
                            detail.sender_check.as_ref()
                        } else {
                            None
                        },
                        if is_anchor {
                            detail.auth_results.as_deref()
                        } else {
                            None
                        },
                    );
                    render_message_card(
                        detail.account_id,
                        tm.id,
                        &tm.rfc_message_id,
                        &card_subject,
                        &tm.sender,
                        &tm.recipients,
                        &tm.cc,
                        spoof,
                        receipt_card,
                        &tm.date_display,
                        tm.date_ts,
                        &date_style,
                        &clock_style,
                        &tm.body_text,
                        tm.body_html.as_deref(),
                        tm.body_loaded,
                        card_pending,
                        prefer_plain,
                        block_remote,
                        clean_links,
                        show_remote_banner,
                        is_collapsed,
                        show_raw_source,
                        app.reader_session
                            .expanded_quote_message_ids
                            .contains(&tm.id),
                        zoom_percent,
                        app.reader_session.message_bg_picks.get(&tm.id).copied(),
                        forced_theme_bg,
                        true,
                        always_show_recipients,
                        card_attachments,
                        &tm.attachments,
                        is_current,
                        quick_reply_detail,
                        menu,
                        card_body_view,
                        window.scale_factor(),
                        &p,
                        app,
                        cx,
                    )
                })
                .collect()
        }
    } else {
        let is_collapsed = app
            .reader_session
            .collapsed_thread_cards
            .contains(&detail.id);
        let show_raw_source = app
            .reader_session
            .raw_source_message_ids
            .contains(&detail.id);
        let block_remote = !app.remote_images_allowed(detail.id);
        let eml_exporting = app.pending_eml_export == Some(detail.id);
        let tr_menu_action = card_translation_menu_action(app, &detail, detail.id);
        let menu = build_card_more_menu(
            std::sync::Arc::clone(&detail),
            show_raw_source,
            app.demo_mode,
            eml_exporting,
            tr_menu_action,
            cx,
        );
        let receipt_card = app.receipt_card(
            detail.account_id,
            detail.id,
            detail.receipt.as_ref(),
            detail.receipt_answer,
            &detail.folder_path,
            &detail.sender,
            &detail.recipients,
            &detail.cc,
            !is_collapsed,
        );
        // 发件人仿冒警告：三处阅读器共用同一判定与显示模型。
        let spoof = app.spoof_warning(
            detail.account_id,
            &detail.sender,
            detail.sender_check.as_ref(),
            detail.auth_results.as_deref(),
        );
        vec![render_message_card(
            detail.account_id,
            detail.id,
            &detail.rfc_message_id,
            &detail.subject,
            &detail.sender,
            &detail.recipients,
            &detail.cc,
            spoof,
            receipt_card,
            &detail.date_display,
            detail.date_ts,
            &date_style,
            &clock_style,
            &detail.body_text,
            detail.body_html.as_deref(),
            !body_pending,
            body_pending,
            prefer_plain,
            block_remote,
            clean_links,
            show_remote_banner,
            is_collapsed,
            show_raw_source,
            app.reader_session
                .expanded_quote_message_ids
                .contains(&detail.id),
            zoom_percent,
            app.reader_session.message_bg_picks.get(&detail.id).copied(),
            forced_theme_bg,
            single_message_card,
            always_show_recipients,
            card_attachments,
            &detail.attachments,
            false,
            std::sync::Arc::clone(&detail),
            menu,
            body_view,
            window.scale_factor(),
            &p,
            app,
            cx,
        )]
    };

    // WP-09：收集底部附件抽屉条目并触发图片附件缩略图懒加载。
    let drawer_items: Vec<DrawerAttachment> = if thread_count > 1 {
        detail
            .thread_messages
            .iter()
            .flat_map(|tm| {
                let mid = tm.id;
                let aid = detail.account_id;
                tm.attachments.iter().map(move |a| DrawerAttachment {
                    account_id: aid,
                    message_id: mid,
                    meta: a.clone(),
                })
            })
            .collect()
    } else {
        detail
            .attachments
            .iter()
            .map(|a| DrawerAttachment {
                account_id: detail.account_id,
                message_id: detail.id,
                meta: a.clone(),
            })
            .collect()
    };
    if !app.reader_session.attachment_drawer_collapsed {
        for item in &drawer_items {
            app.ensure_attachment_thumbnail(
                item.meta.id,
                &item.meta.mime_type,
                item.meta.downloaded,
            );
        }
    }
    let drawer_element = attachment_drawer::render_drawer_with_feedback(
        &drawer_items,
        app.reader_session.attachment_drawer_collapsed,
        app.reader_session.attachment_drawer_height,
        app.reader_session.attachment_drawer_list_view,
        app.reader_session.attachment_drawer_sort_desc,
        app.demo_mode,
        &app.reader_session.attachment_thumb_cache,
        &app.reader_session.stripping_attachment_ids,
        app.reader_session.pending_strip_attachment_id,
        attachment_drawer::DrawerFeedback {
            downloading_ids: Some(&app.reader_session.downloading_attachment_ids),
            saving_all: app.reader_session.saving_all_attachments,
            item_errors: Some(&app.reader_session.attachment_item_errors),
            drawer_error: app.reader_session.attachment_drawer_error.as_ref(),
        },
        cx,
    );

    let tb_press: reader_toolbar::ToolbarPress = {
        let entity = cx.entity();
        Rc::new(move |item, window, cx| {
            entity.update(cx, |app, cx| app.run_reader_toolbar_item(item, window, cx));
        })
    };
    let tb_menu: reader_toolbar::ToolbarMenuBuilder = {
        let e_move = cx.entity();
        let e_tag = cx.entity();
        let e_clear = cx.entity();
        let e_manage = cx.entity();
        let available_tags = app.available_tags.clone();
        let msg_tags = app
            .find_list_summary(move_message_id)
            .map(|m| m.tags.clone())
            .unwrap_or_default();
        reader_shared::build_toolbar_menu(
            account_folders,
            current_folder_path,
            available_tags,
            msg_tags,
            Rc::new(move |path, _, cx| {
                e_move.update(cx, |app, cx| {
                    app.move_message(move_account_id, move_message_id, path, cx);
                });
            }),
            Rc::new(move |tag, _, cx| {
                e_tag.update(cx, |app, cx| {
                    app.toggle_message_tag(move_account_id, move_message_id, &tag, cx);
                });
            }),
            Rc::new(move |_, cx| {
                e_clear.update(cx, |app, cx| {
                    app.clear_message_tags(move_account_id, move_message_id, cx);
                });
            }),
            Rc::new(move |_, cx| {
                e_manage.update(cx, |app, cx| {
                    app.open_settings_on_tab(PrefTab::Tags, cx);
                });
            }),
        )
    };
    let tb_menu_open: ToolbarMenuOpenHandler = {
        let entity = cx.entity();
        Rc::new(move |item, open, _, cx| {
            entity.update(cx, |app, cx| {
                app.set_popup_occlusion(
                    PopupOcclusionSource::ReaderToolbarMenu(crate::app::reader_toolbar_menu_index(
                        item,
                    )),
                    open,
                );
                cx.notify();
            });
        })
    };

    v_flex()
        .flex_1()
        .min_w_0()
        .h_full()
        .bg(canvas)
        .on_drag_move(
            cx.listener(|this, event: &DragMoveEvent<AttachmentDrawerDrag>, _, cx| {
                this.on_attachment_drawer_drag_move(event, cx);
            }),
        )
        // WP-01：点击阅读器不再使列表失焦（对齐 Linux theme.rs：选中行保持
        // accent 纯色高亮，仅写信编辑器 / 搜索输入持焦点时才转中性灰）。
        // 顶部操作栏 48px（空白区可拖拽窗口，最右侧为 Windows 原生窗口控制按钮）。
        .child(
            h_flex()
                .h(px(HEADER_HEIGHT))
                .flex_shrink_0()
                .pl_3()
                .gap_1()
                .items_center()
                .border_b_1()
                .border_color(border)
                // 第 10 项：左组按 `prefs.reader_toolbar()` 的顺序平铺，始终显示；
                // 隐藏项与宿主不支持的项不会出现。
                .child({
                    let render = reader_toolbar::ToolbarRender {
                        context: tb_context,
                        id_prefix: "reader",
                        press: tb_press.clone(),
                        menu: Some(tb_menu.clone()),
                        on_menu_open: Some(tb_menu_open.clone()),
                    };
                    h_flex()
                        .gap_1()
                        .items_center()
                        .children(reader_toolbar::render_items(&tb_plan.left, &render))
                })
                .child(window_controls::drag_spacer())
                // 第 10 项：右组按同一配置顺序平铺；宽度不足时从右往左逐项收入「⋯」菜单。
                .child(
                    h_flex()
                        .gap_1()
                        .pr_1()
                        .items_center()
                        .children({
                            let render = reader_toolbar::ToolbarRender {
                                context: tb_context,
                                id_prefix: "reader",
                                press: tb_press.clone(),
                                menu: Some(tb_menu.clone()),
                                on_menu_open: Some(tb_menu_open.clone()),
                            };
                            reader_toolbar::render_items(&tb_plan.right, &render)
                        })
                        // 配置之外的固定工具：复制正文 / 在新窗口打开 / 翻译（从右往左逐项溢出）。
                        .when(extra_kept >= 1, |el| {
                            el.child(
                                action_button("reader-copy-body", IconName::Copy, "复制正文")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.copy_selected_body(cx);
                                    })),
                            )
                        })
                        .when(extra_kept >= 2, |el| {
                            el.child(
                                action_button(
                                    "reader-popout-btn",
                                    IconName::ExternalLink,
                                    "在新窗口打开邮件",
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        if let Some(detail) = this.selected_message.clone() {
                                            this.pop_out_message_window(detail, cx);
                                        }
                                    },
                                )),
                            )
                        })
                        .when(extra_kept >= 3 && tr_action.is_some(), |el| {
                            let (lbl, is_toggle) = tr_action.unwrap();
                            el.child(
                                Button::new("reader-translate")
                                    .ghost()
                                    .compact()
                                    .icon(IconName::Globe)
                                    .disabled(lbl == "正在翻译…")
                                    .selected(tr_showing)
                                    .tooltip(lbl)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if is_toggle {
                                            this.toggle_reader_translation_visibility(tr_msg_id, cx);
                                        } else {
                                            this.request_reader_translation(tr_msg_id, true, cx);
                                        }
                                    })),
                            )
                        })
                        .when(has_overflow, |el| {
                            let popup_entity = cx.entity();
                            let fold_plan = tb_plan.clone();
                            let fold_context = tb_context;
                            let fold_press = tb_press.clone();
                            let fold_menu = tb_menu.clone();
                            let e_copy = entity_for_overflow.clone();
                            let e_pop = entity_for_overflow.clone();
                            let e_tr = entity_for_overflow.clone();
                            el.child(
                                Button::new("reader-overflow")
                                    .ghost()
                                    .compact()
                                    .icon(IconName::Ellipsis)
                                    .tooltip("更多邮件操作")
                                    .dropdown_menu(move |menu, window, cx| {
                                        let has_group_items = !fold_plan.overflow.is_empty();
                                        let mut menu = reader_toolbar::append_overflow(
                                            menu,
                                            &fold_plan,
                                            &fold_context,
                                            &fold_press,
                                            Some(&fold_menu),
                                            window,
                                            cx,
                                        );
                                        let mut need_sep = has_group_items;
                                        if extra_kept < 3 {
                                            if let Some((lbl, is_toggle)) = tr_action {
                                                if need_sep {
                                                    menu = menu.separator();
                                                    need_sep = false;
                                                }
                                                let e_tr = e_tr.clone();
                                                menu = menu.item(
                                                    PopupMenuItem::new(lbl)
                                                        .disabled(lbl == "正在翻译…")
                                                        .icon(Icon::new(IconName::Globe))
                                                        .on_click(move |_, _, cx| {
                                                            e_tr.update(cx, |app, cx| {
                                                                if is_toggle {
                                                                    app.toggle_reader_translation_visibility(
                                                                        tr_msg_id, cx,
                                                                    );
                                                                } else {
                                                                    app.request_reader_translation(
                                                                        tr_msg_id, true, cx,
                                                                    );
                                                                }
                                                            });
                                                        }),
                                                );
                                            }
                                        }
                                        if extra_kept < 1 {
                                            if need_sep {
                                                menu = menu.separator();
                                                need_sep = false;
                                            }
                                            let e_copy = e_copy.clone();
                                            menu = menu.item(
                                                PopupMenuItem::new("复制正文")
                                                    .icon(Icon::new(IconName::Copy))
                                                    .on_click(move |_, _, cx| {
                                                        e_copy.update(cx, |app, cx| {
                                                            app.copy_selected_body(cx);
                                                        });
                                                    }),
                                            );
                                        }
                                        if extra_kept < 2 {
                                            if need_sep {
                                                menu = menu.separator();
                                            }
                                            let e_pop = e_pop.clone();
                                            menu = menu.item(
                                                PopupMenuItem::new("在新窗口打开邮件")
                                                    .icon(Icon::new(IconName::ExternalLink))
                                                    .on_click(move |_, _, cx| {
                                                        e_pop.update(cx, |app, cx| {
                                                            if let Some(d) =
                                                                app.selected_message.clone()
                                                            {
                                                                app.pop_out_message_window(d, cx);
                                                            }
                                                        });
                                                    }),
                                            );
                                        }
                                        menu
                                    })
                                    .on_open_change(move |open, _, cx| {
                                        popup_entity.update(cx, |app, cx| {
                                            app.set_popup_occlusion(
                                                PopupOcclusionSource::ReaderOverflow,
                                                *open,
                                            );
                                            cx.notify();
                                        });
                                    }),
                            )
                        }),
                )
                // L-6：阅读器在下方时窗口控制按钮由列表顶栏承载，此处不再重复画。
                .when(pane_top, |bar| bar.child(win_controls)),
        )
        // WP-09：阅读器页内查找栏（Ctrl+F）。
        .when(find_open, |root| {
            root.child(render_find_bar(
                "reader",
                &find_input,
                &find_query,
                find_active,
                find_total,
                &p,
                true,
                |this: &mut HylkiApp, _, cx| this.step_reader_find(-1, cx),
                |this: &mut HylkiApp, _, cx| this.step_reader_find(1, cx),
                |this: &mut HylkiApp, window, cx| this.toggle_reader_find(window, cx),
                cx,
            ))
        })
        // 标题区（8px 24px 8px，L-5 实测顶边距）：账号胶囊 + 缩放胶囊 + 可选会话数胶囊
        // + 阅读视图 & 亮暗切换（B-5）+ 展开/折叠全部 & 保存全部附件 + 20px 粗体主题。
        .child(
            v_flex()
                .flex_shrink_0()
                .w_full()
                .pt(px(8.0))
                .px(px(24.0))
                .pb(px(8.0))
                .gap_1()
                // B-5：标题区改为常驻行——右侧新增「阅读视图」与亮 / 暗背景切换按钮。
                .child({
                    let save_all_ids = all_thread_attachment_ids.clone();
                    let save_all_count = save_all_ids.len();
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .flex_wrap()
                        .gap_2()
                        .items_center()
                        .justify_between()
                        .child(
                            h_flex()
                                .min_w_0()
                                .flex_wrap()
                                .gap_2()
                                .items_center()
                                .when(show_account_chip && !owner_label.is_empty(), |row| {
                                    row.child(
                                        div()
                                            .max_w_full()
                                            .truncate()
                                            .px_2()
                                            .py_0p5()
                                            .rounded_full()
                                            .bg(owner_color.opacity(0.14))
                                            .text_color(owner_color)
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .child(SharedString::from(owner_label)),
                                    )
                                })
                                // 缩放胶囊（S-8）：非 100% 时显示，点击重置（Ctrl+0 同效）。
                                .when(zoom_percent != 100, |row| {
                                    row.child(
                                        div()
                                            .id("reader-zoom-pill")
                                            .px_2()
                                            .py_0p5()
                                            .rounded_full()
                                            .border_1()
                                            .border_color(border)
                                            .text_color(accent)
                                            .text_xs()
                                            .cursor_pointer()
                                            .hover(|s| s.bg(p.accent_soft()))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.set_reader_zoom(100, cx);
                                            }))
                                            .child(SharedString::from(format!("{zoom_percent}%"))),
                                    )
                                })
                                .when(thread_count > 1, |row| {
                                    row.child(
                                        div()
                                            .px_2()
                                            .py_0p5()
                                            .rounded_full()
                                            .bg(p.surface_raised)
                                            .border_1()
                                            .border_color(border)
                                            .text_color(muted_fg)
                                            .text_xs()
                                            .child(SharedString::from(format!(
                                                "{thread_count} 封往来会话"
                                            ))),
                                    )
                                }),
                        )
                        .child(
                            h_flex()
                                .min_w_0()
                                .flex_wrap()
                                .gap_1p5()
                                .items_center()
                                // B-5：阅读视图（复用现有 HTML/纯文本切换状态，
                                // 以纯文本渲染剥离 HTML 花哨排版）。
                                .when(show_view_switch, |row| {
                                    row.child(
                                        Button::new("reader-reading-view")
                                            .ghost()
                                            .compact()
                                            .icon(IconName::BookText)
                                            .selected(prefer_plain)
                                            .tooltip(if prefer_plain {
                                                "阅读视图已开启（点击恢复原始排版）"
                                            } else {
                                                "阅读视图（剥离花哨排版，以纯文本渲染）"
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.toggle_reader_plain_mode(cx);
                                            })),
                                    )
                                })
                                // B-5：亮 / 暗背景切换（单封作用于此邮件，多封会话作用于整条会话）。
                                .when(show_theme_switch, |row| {
                                    let bg_ids = bg_thread_ids.clone();
                                    let next_dark = !bg_msg_picked_dark;
                                    row.child(
                                        Button::new("reader-bg-toggle")
                                            .ghost()
                                            .compact()
                                            .icon(if bg_msg_picked_dark {
                                                IconName::Sun
                                            } else {
                                                IconName::Moon
                                            })
                                            .tooltip(if thread_count > 1 {
                                                "切换整条会话亮 / 暗背景（仅本会话）"
                                            } else {
                                                "切换此邮件亮 / 暗背景（仅本会话）"
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if thread_count > 1 {
                                                    this.set_thread_bg_pick(&bg_ids, next_dark, cx);
                                                } else {
                                                    this.toggle_message_bg_pick(bg_msg_id, cx);
                                                }
                                            })),
                                    )
                                })
                                .when(save_all_count >= 2, |row| {
                                    row.child(
                                        Button::new("reader-save-all-attachments")
                                            .outline()
                                            .compact()
                                            .icon(IconName::Download)
                                            .label(SharedString::from(format!(
                                                "保存全部附件 ({save_all_count})"
                                            )))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.save_all_attachments(save_all_ids.clone(), cx);
                                            })),
                                    )
                                })
                                .when(thread_count > 1, |row| {
                                    row.child(
                                        Button::new("reader-toggle-fold-all")
                                            .ghost()
                                            .compact()
                                            .label(if any_card_collapsed {
                                                "展开全部"
                                            } else {
                                                "折叠全部"
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if any_card_collapsed {
                                                    this.expand_all_thread_cards(cx);
                                                } else {
                                                    this.collapse_older_thread_cards(cx);
                                                }
                                            })),
                                    )
                                }),
                        )
                })
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .text_xl()
                        .font_weight(gpui_kit::FontWeight::BOLD)
                        .text_color(p.text)
                        .child(SharedString::from(app.shown_subject_for_reader(&detail))),
                ),
        )
        // 卡片式正文（外层滚动，内边距 12px 24px 24px；多封会话正常态由单 WebView2 容器接管）。
        .child({
            #[cfg(windows)]
            let thread_webview_el: Option<gpui_kit::AnyElement> = if thread_count > 1 {
                if body_view == BodyView::Html {
                    if let Some(host) = app.webview.reader_webview.as_ref().cloned() {
                        let visible = app.reader_webview_base_visible()
                            && !app.reader_webview_yields_to_popup();
                        let scale_factor = window.scale_factor();
                        let reserved_bottom = app.reader_webview_bottom_clearance_px();
                        Some(reader_shared::render_webview_slot(
                            host,
                            visible,
                            scale_factor,
                            Some(reserved_bottom),
                            true,
                        ))
                    } else {
                        None
                    }
                } else if body_view == BodyView::Loading {
                    Some(
                        body_loading(canvas, muted_fg, body_pending)
                            .flex_1()
                            .min_h_0()
                            .into_any_element(),
                    )
                } else {
                    None
                }
            } else {
                None
            };
            #[cfg(not(windows))]
            let thread_webview_el: Option<gpui_kit::AnyElement> = None;

            if let Some(el) = thread_webview_el {
                el
            } else {
                let content = v_flex()
                    .id("reader-scroll")
                    .flex_1()
                    .min_h_0()
                    .pt(px(12.0))
                    .px(px(24.0))
                    .pb(px(24.0))
                    .gap_3()
                    .children(cards);
                if body_view != BodyView::Native && thread_count <= 1 {
                    content.into_any_element()
                } else {
                    content.overflow_y_scrollbar().into_any_element()
                }
            }
        })
        .when_some(drawer_element, |root, drawer| root.child(drawer))
        .into_any_element()
}

/// 判定阅读器正文 WebView2 是否未处于强制降级态（浮层改由快照顶替，分栏写信保持裁剪显示）。
pub(crate) fn reader_webview_unobscured(mail_dir_switching: bool) -> bool {
    !mail_dir_switching
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn webview_requires_loaded_html_without_native_only_features() {
        let html = Some("<p>Hello</p>");
        assert!(webview_eligible(html, false, false, false, false));
        assert!(webview_eligible(
            Some(r#"<p><a href="mailto:team@makenotion.com">Email</a></p>"#),
            false,
            false,
            false,
            false
        ));
        assert!(webview_eligible(
            Some("<blockquote>quote</blockquote>"),
            false,
            false,
            false,
            false
        ));
        assert!(webview_eligible(
            Some(r#"<div class="gmail_quote">quote</div>"#),
            false,
            false,
            false,
            false
        ));
        assert!(webview_eligible(
            Some("<img src=cid:example>"),
            false,
            false,
            false,
            false
        ));
        assert!(!webview_eligible(None, false, false, false, false));
        assert!(!webview_eligible(Some(""), false, false, false, false));
        assert!(!webview_eligible(Some("   "), false, false, false, false));

        assert!(!webview_eligible(html, true, false, false, false));
        assert!(!webview_eligible(html, false, true, false, false));
        assert!(!webview_eligible(html, false, false, true, false));
        assert!(!webview_eligible(html, false, false, false, true));
    }

    #[test]
    fn first_snippet_line_skips_blank_lines() {
        assert_eq!(first_snippet_line("\n  \n  你好世界  \n第二行"), "你好世界");
        assert_eq!(first_snippet_line("   \n\t "), "");
    }

    #[test]
    fn format_raw_source_includes_headers_and_optional_html() {
        let raw = format_raw_source(
            "<id@example.com>",
            "Alice <a@example.com>",
            "b@example.com",
            "c@example.com",
            "10:00",
            "主题",
            "纯文本正文",
            Some("<p>HTML正文</p>"),
        );
        assert!(raw.contains("Message-ID: <id@example.com>"));
        assert!(raw.contains("From: Alice <a@example.com>"));
        assert!(raw.contains("To: b@example.com"));
        assert!(raw.contains("Cc: c@example.com"));
        assert!(raw.contains("Subject: 主题"));
        assert!(raw.contains("纯文本正文"));
        assert!(raw.contains("<p>HTML正文</p>"));
    }

    #[test]
    fn reader_webview_stays_unobscured_regardless_of_find_bar() {
        // 页内查找打开、浮层快照顶替、分栏写信时均不降级 WebView2；仅切换数据目录时隐藏。
        assert!(reader_webview_unobscured(false));
        assert!(!reader_webview_unobscured(true));
    }
}
