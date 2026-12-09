//! 偏好设置 — 备份与导入导出页。

use std::path::PathBuf;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::{h_flex, v_flex, Disableable};
use gpui_kit::{
    div, px, AnyElement, Context, Entity, IntoElement, ParentElement, SharedString, Styled, Window,
};
use kitemail_mail_core::config::{self, SettingsBackupBundle};

use crate::app::HylkiApp;
use crate::theme::HylkiPalette;
use crate::ui::preferences::widgets::{
    info_row, is_hit, setting_group, setting_row, CARD_MAX_WIDTH,
};
use crate::ui::preferences::SettingsWindow;

#[derive(Default)]
pub(crate) struct BackupTabState {
    pub(crate) pending_backup_import: Option<(PathBuf, SettingsBackupBundle)>,
    pub(crate) backup_feedback: Option<(bool, SharedString)>,
    pub(crate) importing_backup: bool,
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
                        this.tabs.backup_mut().backup_feedback =
                            Some((false, SharedString::from(e)));
                        cx.notify();
                    }
                    ExportOutcome::Written(Ok(dest)) => {
                        this.tabs.backup_mut().backup_feedback = Some((
                            true,
                            SharedString::from(format!("配置备份已保存至：{}", dest.display())),
                        ));
                        cx.notify();
                    }
                    ExportOutcome::Written(Err(e)) => {
                        this.tabs.backup_mut().backup_feedback =
                            Some((false, SharedString::from(e)));
                        cx.notify();
                    }
                }
            });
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
                                this.tabs.backup_mut().backup_feedback = Some((
                                    true,
                                    SharedString::from(format!(
                                        "备份导入成功：已恢复偏好设置及 {acc_count} 个账号服务器配置"
                                    )),
                                ));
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

    let app_apply = app_entity.clone();
    let mut stack = v_flex().w_full().max_w(px(CARD_MAX_WIDTH)).gap_5();

    if let Some((ok, ref msg)) = tab.backup_feedback {
        stack = stack.child(
            div()
                .px_3()
                .py_2()
                .rounded(px(8.0))
                .bg(if ok {
                    p.accent.opacity(0.12)
                } else {
                    p.danger.opacity(0.12)
                })
                .text_xs()
                .text_color(if ok { p.accent } else { p.danger })
                .child(msg.clone()),
        );
    }

    stack = stack
        .child(setting_group(
            "导出配置备份",
            Some("生成可移植的 TOML 备份文件（仅包含偏好设置与账号服务器参数；不会包含邮箱密码、OAuth 令牌、本地邮件、自定义标签、本地联系人、翻译接口密钥及应用锁密码）"),
            CARD_MAX_WIDTH,
            vec![setting_row(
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
            )],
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
        stack = stack.child(setting_group(
            "待确认恢复的备份预览",
            Some("确认后将立即覆盖偏好设置与账号清单，并重启同步相关配置"),
            CARD_MAX_WIDTH,
            vec![
                info_row("bk-path", "源文件", path.display().to_string(), false, p),
                info_row(
                    "bk-acc",
                    "包含邮箱账号",
                    format!("{} 个", bundle.accounts.len()),
                    false,
                    p,
                ),
                info_row(
                    "bk-theme",
                    "主题方案",
                    bundle.preferences.theme_id.clone(),
                    false,
                    p,
                ),
                h_flex()
                    .px_4()
                    .py_3()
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
                            .primary()
                            .compact()
                            .disabled(demo_mode || tab.importing_backup)
                            .label(if tab.importing_backup {
                                "正在导入..."
                            } else {
                                "确认导入并生效"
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
