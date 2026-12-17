//! 偏好设置内容分页路由（各 Tab 视图与按需状态已拆至 `tabs/` 子模块）。

use crate::app::HylkiApp;
use crate::theme::HylkiPalette;
use crate::ui::preferences::tabs::{
    appearance, backup, cloud_storage, composing, contacts_sources, datetime, filters, focus_mode,
    general, mcp, message_list, openpgp, privacy, reading, senders, sidebar, smart_folders, system,
    tags, translation,
};
use crate::ui::preferences::widgets::{
    arm_reveal_scroll_anchor, arm_search_scroll_anchor, reveal_scroll_anchor_consumed,
    search_scroll_anchor_consumed, take_reveal_scroll_pending, take_search_scroll_pending,
    CARD_MAX_WIDTH,
};
use crate::ui::preferences::{PrefTab, SettingsWindow};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::v_flex;
use gpui_kit::{
    div, px, AnyElement, Context, Entity, InteractiveElement, IntoElement, ParentElement,
    ScrollAnchor, SharedString, StatefulInteractiveElement, Styled, Window,
};

/// 渲染 `MailAccounts` 之外的其余 21 个偏好设置页。
pub(crate) fn render_tab(
    win: &mut SettingsWindow,
    app_entity: Entity<HylkiApp>,
    p: &HylkiPalette,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    // 搜索跳转来的本帧渲染：把滚动锚点交给高亮行（`setting_row` 领取挂载），
    // 行位置在渲染帧中被记录，随后 `scroll_to` 在下一帧把该行滚进视口。
    let mut scroll_anchor = None;
    if take_search_scroll_pending() {
        let anchor = ScrollAnchor::for_handle(win.content_scroll.clone());
        arm_search_scroll_anchor(Some(anchor.clone()));
        scroll_anchor = Some(anchor);
    }
    let mut reveal_anchor = None;
    if let Some(target_id) = take_reveal_scroll_pending() {
        let anchor = ScrollAnchor::for_handle(win.content_scroll.clone());
        arm_reveal_scroll_anchor(Some((target_id, anchor.clone())));
        reveal_anchor = Some(anchor);
    }

    let body = match win.active_tab {
        PrefTab::MailAccounts => div().into_any_element(),
        PrefTab::Tags => tags::render_tags(win, app_entity, p, window, cx),
        PrefTab::Filters => filters::render_filters(win, app_entity, p, window, cx),
        PrefTab::SmartFolders => {
            smart_folders::render_smart_folders(win, app_entity, p, window, cx)
        }
        PrefTab::Senders => senders::render_senders(win, app_entity, p, window, cx),
        PrefTab::OpenPgp => openpgp::render_openpgp(win, app_entity, p, window, cx),
        PrefTab::CloudStorage => {
            cloud_storage::render_cloud_storage(win, app_entity, p, window, cx)
        }
        PrefTab::Translation => translation::render_translation(win, app_entity, p, window, cx),
        PrefTab::ContactsSources => {
            contacts_sources::render_contacts_sources(win, app_entity, p, window, cx)
        }
        PrefTab::General => general::render_general(win, app_entity, p, cx),
        PrefTab::Appearance => appearance::render_appearance(win, app_entity, p, cx),
        PrefTab::FocusMode => focus_mode::render_focus_mode(win, app_entity, p, cx),
        PrefTab::Sidebar => sidebar::render_sidebar(win, app_entity, p, cx),
        PrefTab::MessageList => message_list::render_message_list(win, app_entity, p, cx),
        PrefTab::Conversations => reading::render_conversations(win, app_entity, p, cx),
        PrefTab::Reading => reading::render_reading(win, app_entity, p, cx),
        PrefTab::Composing => composing::render_composing(win, app_entity, p, window, cx),
        PrefTab::Privacy => privacy::render_privacy(win, app_entity, p, window, cx),
        PrefTab::Mcp => mcp::render_mcp(win, app_entity, p, window, cx),
        PrefTab::DateTime => datetime::render_date_time(win, app_entity, p, cx),
        PrefTab::System => system::render_system(win, app_entity, p, window, cx),
        PrefTab::Backup => backup::render_backup(win, app_entity, p, window, cx),
    };

    if let Some(anchor) = scroll_anchor {
        if search_scroll_anchor_consumed() {
            anchor.scroll_to(window, cx);
        } else {
            // 高亮行未出现（如账号编辑页），丢弃锚点避免悬挂到下一帧。
            arm_search_scroll_anchor(None);
        }
    }
    if let Some(anchor) = reveal_anchor {
        if reveal_scroll_anchor_consumed() {
            anchor.scroll_to(window, cx);
        } else {
            arm_reveal_scroll_anchor(None);
        }
    }

    v_flex()
        .id(SharedString::from(format!(
            "pref-scroll-{:?}",
            win.active_tab
        )))
        .track_scroll(&win.content_scroll)
        .flex_1()
        .min_h_0()
        .overflow_y_scrollbar()
        .px_6()
        .py_5()
        .items_center()
        .child(
            v_flex()
                .w_full()
                .max_w(px(CARD_MAX_WIDTH))
                .gap_5()
                .child(body),
        )
        .into_any_element()
}
