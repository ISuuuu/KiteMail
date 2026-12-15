//! 偏好设置 — 备份与导入导出页。

use std::path::PathBuf;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{h_flex, v_flex, Disableable, Icon, Sizable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, px, rgb, AnyElement, Context, Entity, FontWeight, Hsla, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, Window,
};
use kitemail_mail_core::config::{self, AccountConfig, SettingsBackupBundle};

use crate::app::HylkiApp;
use crate::theme::{HylkiPalette, THEME_LIST};
use crate::ui::preferences::widgets::{
    feedback_banner_dismissible, info_row, is_hit, setting_group, setting_row, status_badge,
    BadgeTone, CARD_MAX_WIDTH,
};
use crate::ui::preferences::SettingsWindow;

#[derive(Default)]
pub(crate) struct BackupTabState {
    pub(crate) pending_backup_import: Option<(PathBuf, SettingsBackupBundle)>,
    pub(crate) backup_feedback: Option<(bool, SharedString)>,
    pub(crate) last_exported_path: Option<PathBuf>,
    pub(crate) importing_backup: bool,
}

/// 将备份中的 `theme_id` 映射为中文显示名称（查 `crate::theme::THEME_LIST`）。
fn theme_display_name(theme_id: &str) -> String {
    THEME_LIST
        .iter()
        .find(|(id, _)| *id == theme_id)
        .map(|(_, label)| (*label).to_string())
        .unwrap_or_else(|| format!("系统（未知方案 {theme_id}）"))
}

/// 格式化备份中包含的账号邮箱清单；超过 5 个时截断并标注“等 N 个”。
fn format_backup_accounts_summary(accounts: &[AccountConfig]) -> String {
    let total = accounts.len();
    if total == 0 {
        return "0 个（仅恢复偏好设置）".to_string();
    }
    let preview = accounts
        .iter()
        .take(5)
        .map(|acc| acc.email.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    if total > 5 {
        format!("{preview} 等 {total} 个")
    } else {
        preview
    }
}

impl SettingsWindow {
    pub(crate) fn export_settings_backup(&mut self, cx: &mut Context<Self>) {
        if self.file_dialog_open || self.app.read(cx).demo_mode {
            return;
        }
        self.file_dialog_open = true;
        let data_dir = config::data_dir();
        let prefs_saver = self.app.read(cx).prefs_saver.clone();
        cx.spawn(async move |this, cx| {
            enum ExportOutcome {
                Cancelled,
                BundleErr(String),
                Written(Result<std::path::PathBuf, String>),
            }
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    prefs_saver.flush();
                    let exported = match config::export_settings_bundle_in(&data_dir) {
                        Ok(s) => s,
                        Err(e) => return ExportOutcome::BundleErr(e),
                    };
                    let Some(dest) = rfd::FileDialog::new()
                        .set_file_name("kitemail-settings-backup.toml")
                        .add_filter("KiteMail 配置备份 (*.toml)", &["toml"])
                        .save_file()
                    else {
                        return ExportOutcome::Cancelled;
                    };
                    match std::fs::write(&dest, exported) {
                        Ok(()) => ExportOutcome::Written(Ok(dest)),
                        Err(e) => ExportOutcome::Written(Err(format!("写出备份文件失败: {e}"))),
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.file_dialog_open = false;
                match outcome {
                    ExportOutcome::Cancelled => {}
                    ExportOutcome::BundleErr(e) => {
                        this.tabs.backup_mut().last_exported_path = None;
                        this.tabs.backup_mut().backup_feedback =
                            Some((false, SharedString::from(e)));
                        cx.notify();
                    }
                    ExportOutcome::Written(Ok(dest)) => {
                        this.tabs.backup_mut().last_exported_path = Some(dest.clone());
                        this.tabs.backup_mut().backup_feedback = Some((
                            true,
                            SharedString::from(format!("配置备份已保存至：{}", dest.display())),
                        ));
                        cx.notify();
                    }
                    ExportOutcome::Written(Err(e)) => {
                        this.tabs.backup_mut().last_exported_path = None;
                        this.tabs.backup_mut().backup_feedback =
                            Some((false, SharedString::from(e)));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub(crate) fn open_backup_folder(
        &mut self,
        file_path: &std::path::Path,
        cx: &mut Context<Self>,
    ) {
        let folder = file_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(file_path)
            .to_path_buf();
        cx.spawn(async move |this, cx| {
            let err = cx
                .background_executor()
                .spawn(async move {
                    if !folder.exists() {
                        return Some(format!("备份所在文件夹不存在：{}", folder.display()));
                    }
                    #[cfg(windows)]
                    let res = std::process::Command::new(
                        crate::ui::preferences::tabs::system::explorer_exe_path(),
                    )
                    .arg(&folder)
                    .spawn();
                    #[cfg(not(windows))]
                    let res = std::process::Command::new("xdg-open").arg(&folder).spawn();
                    res.err()
                        .map(|e| format!("打开备份所在文件夹失败 ({}): {e}", folder.display()))
                })
                .await;
            if let Some(message) = err {
                let _ = this.update(cx, |win, cx| {
                    win.tabs.backup_mut().backup_feedback =
                        Some((false, SharedString::from(message)));
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(crate) fn pick_settings_backup(&mut self, cx: &mut Context<Self>) {
        if self.file_dialog_open || self.app.read(cx).demo_mode {
            return;
        }
        self.file_dialog_open = true;
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    let src = rfd::FileDialog::new()
                        .add_filter("KiteMail 配置备份 (*.toml)", &["toml"])
                        .pick_file()?;
                    let res = match std::fs::read_to_string(&src) {
                        Ok(text) => {
                            config::parse_settings_bundle(&text).map(|bundle| (src, bundle))
                        }
                        Err(e) => Err(format!("读取失败: {e}")),
                    };
                    Some(res)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.file_dialog_open = false;
                let Some(res) = outcome else {
                    return;
                };
                this.tabs.backup_mut().last_exported_path = None;
                match res {
                    Ok((src, bundle)) => {
                        this.tabs.backup_mut().pending_backup_import = Some((src, bundle));
                        this.tabs.backup_mut().backup_feedback = None;
                    }
                    Err(e) => {
                        this.tabs.backup_mut().pending_backup_import = None;
                        this.tabs.backup_mut().backup_feedback =
                            Some((false, SharedString::from(e)));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn confirm_import_backup(
        &mut self,
        app_entity: &Entity<HylkiApp>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.tabs.backup_mut().importing_backup {
            return;
        }
        let Some((_, bundle)) = self.tabs.backup_mut().pending_backup_import.take() else {
            return;
        };
        self.tabs.backup_mut().importing_backup = true;
        self.tabs.backup_mut().backup_feedback = None;
        self.tabs.backup_mut().last_exported_path = None;
        cx.notify();

        let window_handle = window.window_handle();
        let win_weak = cx.entity().downgrade();
        app_entity.update(cx, |app, cx| {
            app.apply_imported_backup(bundle, cx, move |import_res, cx| {
                let _ = window_handle.update(cx, |_, window, cx| {
                    let _ = win_weak.update(cx, |this, cx| {
                        this.tabs.backup_mut().importing_backup = false;
                        match import_res {
                            Ok(acc_count) => {
                                this.sync_compose_inputs_from_prefs(window, cx);
                                this.sync_translation_inputs_from_prefs(window, cx);
                                this.sync_mcp_inputs_from_prefs(window, cx);
                                let msg = if acc_count > 0 {
                                    format!(
                                        "备份导入成功：已恢复偏好设置及 {acc_count} 个账号服务器配置。请前往「邮箱账号」补充授权码或重新授权。"
                                    )
                                } else {
                                    "备份导入成功：已恢复偏好设置（未包含邮箱账号；如需新增账号请前往「邮箱账号」补充授权码或重新授权）。"
                                        .to_string()
                                };
                                this.tabs.backup_mut().backup_feedback =
                                    Some((true, SharedString::from(msg)));
                            }
                            Err(e) => {
                                this.tabs.backup_mut().backup_feedback =
                                    Some((false, SharedString::from(e)));
                            }
                        }
                        cx.notify();
                    });
                });
            });
        });
    }
}

pub(crate) fn render_backup(
    win: &mut SettingsWindow,
    app_entity: Entity<HylkiApp>,
    p: &HylkiPalette,
    _window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let _ = win.tabs.backup_mut();
    let tab = win.tabs.backup_ref().expect("backup tab state initialized");
    let demo_mode = app_entity.read(cx).demo_mode;
    let warn_color = Hsla::from(rgb(0xd9_77_06));

    let app_apply = app_entity.clone();
    let win_weak_dismiss = cx.entity().downgrade();
    let mut stack = v_flex().w_full().max_w(px(CARD_MAX_WIDTH)).gap_5();

    if demo_mode {
        stack = stack.child(
            h_flex()
                .w_full()
                .px_3p5()
                .py_2p5()
                .gap_2p5()
                .items_center()
                .rounded(px(8.0))
                .bg(warn_color.opacity(0.10))
                .border_1()
                .border_color(warn_color.opacity(0.35))
                .child(
                    Icon::new(IconName::TriangleAlert)
                        .small()
                        .flex_shrink_0()
                        .text_color(warn_color),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_0p5()
                        .child(
                            h_flex()
                                .items_center()
                                .gap_2()
                                .child(status_badge("演示模式", BadgeTone::Warning, p))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(p.text)
                                        .child("演示模式下不可执行备份与恢复"),
                                ),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.text_muted)
                                .child("当前处于内存模拟状态，导出与恢复配置已禁用；请退出演示模式后再管理配置文件。"),
                        ),
                ),
        );
    }

    if let Some(banner) = feedback_banner_dismissible(
        "btn-dismiss-backup-feedback",
        tab.backup_feedback.as_ref(),
        p,
        move |_, cx| {
            let _ = win_weak_dismiss.update(cx, |this, cx| {
                let bk = this.tabs.backup_mut();
                bk.backup_feedback = None;
                bk.last_exported_path = None;
                cx.notify();
            });
        },
    ) {
        let export_ok = tab.backup_feedback.as_ref().is_some_and(|(ok, _)| *ok);
        let exported_path = tab.last_exported_path.clone().filter(|_| export_ok);
        stack = stack.child(v_flex().w_full().gap_1p5().child(banner).when_some(
            exported_path,
            |el, dest| {
                let dest_for_click = dest.clone();
                el.child(
                    h_flex()
                        .w_full()
                        .px_3()
                        .py_1p5()
                        .gap_2()
                        .items_center()
                        .justify_between()
                        .rounded(px(8.0))
                        .bg(p.surface_raised)
                        .border_1()
                        .border_color(p.border)
                        .child(
                            div()
                                .id("bk-exported-path")
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .font_family("Consolas")
                                .text_xs()
                                .text_color(p.text_muted)
                                .tooltip({
                                    let dest_tip = dest.display().to_string();
                                    move |window, cx| {
                                        Tooltip::new(dest_tip.clone()).build(window, cx)
                                    }
                                })
                                .child(dest.display().to_string()),
                        )
                        .child(
                            Button::new("btn-backup-open-folder")
                                .outline()
                                .compact()
                                .xsmall()
                                .flex_shrink_0()
                                .icon(IconName::FolderOpen)
                                .label("打开所在文件夹")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.open_backup_folder(&dest_for_click, cx);
                                })),
                        ),
                )
            },
        ));
    }

    stack = stack
        .child(setting_group(
            "导出配置备份",
            Some("生成可移植的 .toml 备份文件，用于跨设备迁移或重装后恢复"),
            CARD_MAX_WIDTH,
            vec![
                setting_row(
                    "pref-backup-export",
                    "导出当前偏好与账号配置",
                    Some("保存为 .toml 文件以便迁移或重装后快速恢复"),
                    Button::new("btn-backup-export")
                        .primary()
                        .compact()
                        .disabled(demo_mode || tab.importing_backup)
                        .icon(IconName::Download)
                        .label("导出备份...")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.export_settings_backup(cx);
                        }))
                        .into_any_element(),
                    demo_mode,
                    is_hit(win, "pref-backup-export"),
                    p,
                ),
                h_flex()
                    .w_full()
                    .px_4()
                    .py_2p5()
                    .gap_2p5()
                    .items_start()
                    .bg(p.canvas.opacity(0.65))
                    .child(
                        Icon::new(IconName::Shield)
                            .small()
                            .flex_shrink_0()
                            .text_color(p.accent),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(p.text)
                                            .child("安全边界"),
                                    )
                                    .child(status_badge(
                                        "不含密码、OAuth 令牌与邮件正文",
                                        BadgeTone::Accent,
                                        p,
                                    )),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.text_muted)
                                    .child("仅导出界面偏好设置与账号服务器参数；本地邮件、联系人、标签、翻译密钥与应用锁密码均保留在本机。"),
                            ),
                    )
                    .into_any_element(),
            ],
            p,
        ))
        .child(setting_group(
            "导入与恢复配置",
            Some("选择先前导出的 .toml 备份文件，预览内容后确认写回配置文件并立即应用"),
            CARD_MAX_WIDTH,
            vec![setting_row(
                "pref-backup-import",
                "从备份文件恢复",
                Some("不会覆盖现有 Windows 凭据管理器中的密码或令牌"),
                Button::new("btn-backup-pick")
                    .outline()
                    .compact()
                    .disabled(demo_mode || tab.importing_backup)
                    .icon(IconName::Upload)
                    .label("选择备份文件...")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.pick_settings_backup(cx);
                    }))
                    .into_any_element(),
                demo_mode,
                is_hit(win, "pref-backup-import"),
                p,
            )],
            p,
        ));

    if let Some((ref path, ref bundle)) = tab.pending_backup_import {
        let path_str = path.display().to_string();
        let accounts_summary = format_backup_accounts_summary(&bundle.accounts);
        let theme_label = theme_display_name(&bundle.preferences.theme_id);

        stack = stack.child(setting_group(
            "待确认恢复的备份预览",
            None,
            CARD_MAX_WIDTH,
            vec![
                h_flex()
                    .w_full()
                    .px_4()
                    .py_2p5()
                    .gap_2()
                    .items_center()
                    .bg(warn_color.opacity(0.12))
                    .child(
                        Icon::new(IconName::TriangleAlert)
                            .small()
                            .flex_shrink_0()
                            .text_color(warn_color),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.danger)
                            .child("恢复将覆盖当前全部偏好设置与账号服务器配置"),
                    )
                    .into_any_element(),
                h_flex()
                    .id("bk-path")
                    .w_full()
                    .min_h(px(44.0))
                    .px_4()
                    .py_2()
                    .gap_3()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text)
                            .child("源文件"),
                    )
                    .child(
                        div()
                            .id("bk-path-val")
                            .flex_1()
                            .max_w(px(380.0))
                            .min_w_0()
                            .truncate()
                            .text_right()
                            .font_family("Consolas")
                            .text_xs()
                            .text_color(p.text_muted)
                            .tooltip({
                                let path_tip = path_str.clone();
                                move |window, cx| Tooltip::new(path_tip.clone()).build(window, cx)
                            })
                            .child(path_str),
                    )
                    .into_any_element(),
                h_flex()
                    .id("bk-acc")
                    .w_full()
                    .min_h(px(44.0))
                    .px_4()
                    .py_2()
                    .gap_3()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.text)
                            .child("包含邮箱账号"),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_right()
                            .text_xs()
                            .text_color(p.text_muted)
                            .child(accounts_summary),
                    )
                    .into_any_element(),
                info_row("bk-theme", "主题方案", theme_label, false, p),
                h_flex()
                    .w_full()
                    .px_4()
                    .py_3()
                    .items_center()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("bk-cancel")
                            .outline()
                            .compact()
                            .disabled(tab.importing_backup)
                            .label("取消")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.tabs.backup_mut().pending_backup_import = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("bk-confirm")
                            .danger()
                            .compact()
                            .disabled(demo_mode || tab.importing_backup)
                            .label(if tab.importing_backup {
                                "正在导入..."
                            } else {
                                "确认恢复并覆盖配置"
                            })
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.confirm_import_backup(&app_apply, window, cx);
                            })),
                    )
                    .into_any_element(),
            ],
            p,
        ));
    }

    stack.into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_display_name_maps_known_and_unknown_ids() {
        assert_eq!(theme_display_name("system"), "系统");
        assert_eq!(theme_display_name("default"), "经典蓝");
        assert_eq!(theme_display_name("midnight"), "子夜");
        assert_eq!(theme_display_name("tidal"), "海潮");
        assert_eq!(theme_display_name("rose"), "玫瑰");
        assert_eq!(theme_display_name("earth"), "大地");
        assert_eq!(theme_display_name("forest"), "森林");
        assert_eq!(
            theme_display_name("custom_unknown"),
            "系统（未知方案 custom_unknown）"
        );
    }

    #[test]
    fn format_backup_accounts_summary_handles_empty_up_to_5_and_truncated() {
        assert_eq!(
            format_backup_accounts_summary(&[]),
            "0 个（仅恢复偏好设置）"
        );

        let mk = |email: &str| AccountConfig {
            email: email.to_string(),
            ..Default::default()
        };
        let two = vec![mk("a@xx.com"), mk("b@yy.com")];
        assert_eq!(format_backup_accounts_summary(&two), "a@xx.com, b@yy.com");

        let five = vec![
            mk("a@1.com"),
            mk("b@2.com"),
            mk("c@3.com"),
            mk("d@4.com"),
            mk("e@5.com"),
        ];
        assert_eq!(
            format_backup_accounts_summary(&five),
            "a@1.com, b@2.com, c@3.com, d@4.com, e@5.com"
        );

        let seven = vec![
            mk("a@1.com"),
            mk("b@2.com"),
            mk("c@3.com"),
            mk("d@4.com"),
            mk("e@5.com"),
            mk("f@6.com"),
            mk("g@7.com"),
        ];
        assert_eq!(
            format_backup_accounts_summary(&seven),
            "a@1.com, b@2.com, c@3.com, d@4.com, e@5.com 等 7 个"
        );
    }
}
