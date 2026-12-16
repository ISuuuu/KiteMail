//! 偏好设置 — 备份与导入导出页。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{h_flex, v_flex, Disableable, Icon, Sizable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, px, rgb, AnyElement, AppContext, Context, Entity, FontWeight, Hsla, InteractiveElement,
    IntoElement, ParentElement, SharedString, StatefulInteractiveElement, Styled, Window,
};
use kitemail_mail_core::config::{self, AccountConfig, SettingsBackupBundle};
use kitemail_mail_core::{
    ArchiveExportFormat, ArchiveExportSource, FolderSummary, LocalArchiveFolder, MailRequest,
};

use crate::app::{default_mbox_export_filename, HylkiApp};
use crate::theme::{HylkiPalette, THEME_LIST};
use crate::ui::preferences::widgets::{
    combo_button_dynamic, empty_row, feedback_banner_dismissible, info_row, is_hit, labeled_field,
    segmented_control, setting_group, setting_row, status_badge, BadgeTone, CARD_MAX_WIDTH,
};
use crate::ui::preferences::SettingsWindow;

pub(crate) const DEFAULT_IMPORT_ARCHIVE_FOLDER: &str = "Imported";
pub(crate) const FALLBACK_IMPORT_ARCHIVE_FOLDER: &str = "INBOX";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NormalizedArchiveFolder {
    pub(crate) folder: String,
    pub(crate) warning: Option<&'static str>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BackupExportTarget {
    AccountFolder { account_id: u32, folder_id: u32 },
    LocalArchiveFolder { folder_path: String },
}

impl BackupExportTarget {
    fn encode_key(&self) -> String {
        match self {
            Self::AccountFolder {
                account_id,
                folder_id,
            } => format!("acc:{account_id}:{folder_id}"),
            Self::LocalArchiveFolder { folder_path } => format!("local:{folder_path}"),
        }
    }

    fn decode_key(key: &str) -> Option<Self> {
        if let Some(rest) = key.strip_prefix("acc:") {
            let (acc_str, folder_str) = rest.split_once(':')?;
            let account_id = acc_str.parse().ok()?;
            let folder_id = folder_str.parse().ok()?;
            Some(Self::AccountFolder {
                account_id,
                folder_id,
            })
        } else {
            key.strip_prefix("local:")
                .map(|folder_path| Self::LocalArchiveFolder {
                    folder_path: folder_path.to_string(),
                })
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BackupExportOption {
    pub(crate) target: BackupExportTarget,
    pub(crate) label: String,
    pub(crate) suggested_filename: String,
}

pub(crate) struct BackupTabState {
    pub(crate) pending_backup_import: Option<(PathBuf, SettingsBackupBundle)>,
    pub(crate) backup_feedback: Option<(bool, SharedString)>,
    pub(crate) last_exported_path: Option<PathBuf>,
    pub(crate) importing_backup: bool,

    // ---- 本机邮件归档（Mbox / Maildir）状态 ----
    pub(crate) import_folder_input: Option<Entity<InputState>>,
    pub(crate) importing_mbox: bool,
    pub(crate) exporting_archive: bool,
    pub(crate) archive_folders: Vec<LocalArchiveFolder>,
    pub(crate) archive_loading: bool,
    pub(crate) archive_loaded: bool,
    pub(crate) selected_export_target: Option<BackupExportTarget>,
    pub(crate) export_format: ArchiveExportFormat,
    pub(crate) archive_feedback: Option<(bool, SharedString)>,
    pub(crate) last_archive_exported_path: Option<PathBuf>,
}

impl Default for BackupTabState {
    fn default() -> Self {
        Self {
            pending_backup_import: None,
            backup_feedback: None,
            last_exported_path: None,
            importing_backup: false,
            import_folder_input: None,
            importing_mbox: false,
            exporting_archive: false,
            archive_folders: Vec::new(),
            archive_loading: false,
            archive_loaded: false,
            selected_export_target: None,
            export_format: ArchiveExportFormat::Mbox,
            archive_feedback: None,
            last_archive_exported_path: None,
        }
    }
}

fn is_windows_reserved_segment(seg: &str) -> bool {
    let base = seg.split('.').next().unwrap_or(seg).to_ascii_lowercase();
    matches!(
        base.as_str(),
        "con"
            | "prn"
            | "aux"
            | "nul"
            | "com1"
            | "com2"
            | "com3"
            | "com4"
            | "com5"
            | "com6"
            | "com7"
            | "com8"
            | "com9"
            | "lpt1"
            | "lpt2"
            | "lpt3"
            | "lpt4"
            | "lpt5"
            | "lpt6"
            | "lpt7"
            | "lpt8"
            | "lpt9"
    )
}

/// 归一化 `.mbox` 导入目标本机归档文件夹名；空值或非法路径段时安全回退为 `"INBOX"` 并返回提示。
pub(crate) fn normalize_import_archive_folder(raw: &str) -> NormalizedArchiveFolder {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return NormalizedArchiveFolder {
            folder: FALLBACK_IMPORT_ARCHIVE_FOLDER.to_string(),
            warning: Some("目标文件夹名为空，已回退为「INBOX」"),
        };
    }
    let mut segments = Vec::new();
    for part in trimmed.split(['/', '\\']) {
        let seg = part.trim();
        if seg.is_empty() {
            continue;
        }
        if seg == "." || seg == ".." {
            return NormalizedArchiveFolder {
                folder: FALLBACK_IMPORT_ARCHIVE_FOLDER.to_string(),
                warning: Some("目标文件夹名包含无效路径段，已回退为「INBOX」"),
            };
        }
        if seg
            .chars()
            .any(|c| matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*') || c.is_control())
        {
            return NormalizedArchiveFolder {
                folder: FALLBACK_IMPORT_ARCHIVE_FOLDER.to_string(),
                warning: Some("目标文件夹名包含非法字符，已回退为「INBOX」"),
            };
        }
        let seg_clean = seg.trim_end_matches(['.', ' ']);
        if seg_clean.is_empty() {
            return NormalizedArchiveFolder {
                folder: FALLBACK_IMPORT_ARCHIVE_FOLDER.to_string(),
                warning: Some("目标文件夹名包含无效路径段，已回退为「INBOX」"),
            };
        }
        if matches!(
            seg_clean.to_ascii_lowercase().as_str(),
            "cur" | "new" | "tmp"
        ) {
            return NormalizedArchiveFolder {
                folder: FALLBACK_IMPORT_ARCHIVE_FOLDER.to_string(),
                warning: Some("不能使用 Maildir 保留段（cur / new / tmp），已回退为「INBOX」"),
            };
        }
        if is_windows_reserved_segment(seg_clean) {
            return NormalizedArchiveFolder {
                folder: FALLBACK_IMPORT_ARCHIVE_FOLDER.to_string(),
                warning: Some("目标文件夹名使用了系统保留名称，已回退为「INBOX」"),
            };
        }
        segments.push(seg_clean.to_string());
    }
    if segments.is_empty() {
        return NormalizedArchiveFolder {
            folder: FALLBACK_IMPORT_ARCHIVE_FOLDER.to_string(),
            warning: Some("目标文件夹名无效，已回退为「INBOX」"),
        };
    }
    if segments.len() == 1 && segments[0].eq_ignore_ascii_case(FALLBACK_IMPORT_ARCHIVE_FOLDER) {
        return NormalizedArchiveFolder {
            folder: FALLBACK_IMPORT_ARCHIVE_FOLDER.to_string(),
            warning: None,
        };
    }
    NormalizedArchiveFolder {
        folder: segments.join("/"),
        warning: None,
    }
}

/// 返回归档导出格式的中文显示标签。
pub(crate) fn archive_export_format_label(format: ArchiveExportFormat) -> &'static str {
    match format {
        ArchiveExportFormat::Mbox => ".mbox 单文件",
        ArchiveExportFormat::Maildir => "Maildir 目录",
    }
}

/// 格式化本机归档文件夹的邮件数与未读数摘要。
pub(crate) fn format_local_archive_folder_stats(folder: &LocalArchiveFolder) -> String {
    if folder.unread_count > 0 {
        format!(
            "{} 封邮件 · {} 封未读",
            folder.total_count, folder.unread_count
        )
    } else {
        format!("{} 封邮件", folder.total_count)
    }
}

/// 汇总可选导出目标（已缓存账号文件夹 + 本机归档文件夹）并生成下拉标签与默认文件名。
pub(crate) fn build_backup_export_options(
    accounts: &[AccountConfig],
    folders_by_account: &BTreeMap<u32, Vec<FolderSummary>>,
    archive_folders: &[LocalArchiveFolder],
) -> Vec<BackupExportOption> {
    let mut out = Vec::new();
    for acc in accounts {
        let Some(folders) = folders_by_account.get(&acc.id) else {
            continue;
        };
        let acc_label = acc.display_label();
        for folder in folders {
            let folder_display = if folder.name.trim().is_empty() {
                folder.path.as_str()
            } else {
                folder.name.as_str()
            };
            out.push(BackupExportOption {
                target: BackupExportTarget::AccountFolder {
                    account_id: acc.id,
                    folder_id: folder.id,
                },
                label: format!(
                    "{acc_label} · {folder_display}（{} 封）",
                    folder.total_count
                ),
                suggested_filename: format!("{acc_label}-{folder_display}"),
            });
        }
    }
    for folder in archive_folders {
        out.push(BackupExportOption {
            target: BackupExportTarget::LocalArchiveFolder {
                folder_path: folder.path.clone(),
            },
            label: format!("本机归档 · {}（{} 封）", folder.path, folder.total_count),
            suggested_filename: folder.path.replace(['/', '\\'], "-"),
        });
    }
    out
}

/// 格式化归档导出结果横幅文案。
pub(crate) fn format_archive_export_feedback(
    ok: bool,
    message: &str,
    first_error: Option<&str>,
) -> String {
    if ok {
        message.to_string()
    } else if let Some(err) = first_error.map(str::trim).filter(|s| !s.is_empty()) {
        format!("{message}（详情：{err}）")
    } else {
        message.to_string()
    }
}

/// 格式化本机归档概览摘要行。
pub(crate) fn format_local_archive_overview_summary(folders: &[LocalArchiveFolder]) -> String {
    if folders.is_empty() {
        return "0 个本机归档文件夹".to_string();
    }
    let total_msgs: usize = folders.iter().map(|f| f.total_count).sum();
    let total_unread: u32 = folders.iter().map(|f| f.unread_count).sum();
    if total_unread > 0 {
        format!(
            "{} 个文件夹 · 共 {total_msgs} 封邮件（{total_unread} 封未读）",
            folders.len()
        )
    } else {
        format!("{} 个文件夹 · 共 {total_msgs} 封邮件", folders.len())
    }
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
        let folder = if file_path.is_dir() {
            file_path.to_path_buf()
        } else {
            file_path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(file_path)
                .to_path_buf()
        };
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

    fn ensure_backup_archive_initialized(
        &mut self,
        demo_mode: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let needs_input = self.tabs.backup_mut().import_folder_input.is_none();
        if needs_input {
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("目标归档文件夹名，默认 Imported")
                    .default_value(DEFAULT_IMPORT_ARCHIVE_FOLDER)
            });
            cx.subscribe(&input, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            })
            .detach();
            self.tabs.backup_mut().import_folder_input = Some(input);
        }
        let should_load = {
            let bk = self.tabs.backup_mut();
            !demo_mode && !bk.archive_loaded && !bk.archive_loading
        };
        if should_load {
            self.request_local_archive_folders(cx);
        }
    }

    pub(crate) fn request_local_archive_folders(&mut self, cx: &mut Context<Self>) {
        if self.app.read(cx).demo_mode {
            let bk = self.tabs.backup_mut();
            bk.archive_loading = false;
            bk.archive_loaded = true;
            return;
        }
        if let Some(ref w) = self.app.read(cx).worker {
            let bk = self.tabs.backup_mut();
            bk.archive_loading = true;
            w.send(MailRequest::ListLocalArchiveFolders);
        } else {
            let bk = self.tabs.backup_mut();
            bk.archive_loading = false;
            bk.archive_loaded = true;
        }
    }

    pub(crate) fn pick_and_import_mbox(&mut self, cx: &mut Context<Self>) {
        if self.file_dialog_open || self.app.read(cx).demo_mode {
            return;
        }
        let (busy, raw_folder) = {
            let bk = self.tabs.backup_mut();
            let busy = bk.importing_mbox || bk.exporting_archive || bk.importing_backup;
            let raw = bk
                .import_folder_input
                .as_ref()
                .map(|input| input.read(cx).value().to_string())
                .unwrap_or_else(|| DEFAULT_IMPORT_ARCHIVE_FOLDER.to_string());
            (busy, raw)
        };
        if busy {
            return;
        }
        let target_folder = normalize_import_archive_folder(&raw_folder).folder;
        self.file_dialog_open = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let picked = cx
                .background_executor()
                .spawn(async move {
                    rfd::FileDialog::new()
                        .set_title("选择要导入的 .mbox 邮件归档")
                        .add_filter("Mbox 邮件归档 (*.mbox, *.mbx)", &["mbox", "mbx"])
                        .pick_file()
                })
                .await;
            let _ = this.update(cx, |win, cx| {
                win.file_dialog_open = false;
                let Some(mbox_path) = picked else {
                    cx.notify();
                    return;
                };
                let status_text = format!("正在导入 Mbox 到「{target_folder}」...");
                let mut sent = false;
                win.app.update(cx, |app, cx| {
                    if let Some(ref w) = app.worker {
                        app.toast_hub.status_line = SharedString::from(status_text.clone());
                        w.send(MailRequest::ImportMboxToLocalArchive {
                            mbox_path,
                            target_folder: target_folder.clone(),
                        });
                        sent = true;
                    }
                    cx.notify();
                });
                let bk = win.tabs.backup_mut();
                bk.last_archive_exported_path = None;
                if sent {
                    bk.importing_mbox = true;
                    bk.archive_feedback = None;
                } else {
                    bk.importing_mbox = false;
                    bk.archive_feedback = Some((
                        false,
                        SharedString::from("后台邮件服务未就绪，无法导入 Mbox"),
                    ));
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn export_archive_with_target(
        &mut self,
        target: BackupExportTarget,
        format: ArchiveExportFormat,
        suggested_name: String,
        cx: &mut Context<Self>,
    ) {
        if self.file_dialog_open || self.app.read(cx).demo_mode {
            return;
        }
        {
            let bk = self.tabs.backup_mut();
            if bk.importing_mbox || bk.exporting_archive || bk.importing_backup {
                return;
            }
        }
        self.file_dialog_open = true;
        let default_file = default_mbox_export_filename(&suggested_name);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let dest = cx
                .background_executor()
                .spawn(async move {
                    match format {
                        ArchiveExportFormat::Mbox => rfd::FileDialog::new()
                            .set_title("导出为 .mbox 归档")
                            .set_file_name(&default_file)
                            .add_filter("Mbox 邮件归档 (*.mbox)", &["mbox", "mbx"])
                            .save_file(),
                        ArchiveExportFormat::Maildir => rfd::FileDialog::new()
                            .set_title("选择导出 Maildir 目标目录")
                            .pick_folder(),
                    }
                })
                .await;
            let _ = this.update(cx, |win, cx| {
                win.file_dialog_open = false;
                let Some(dest_path) = dest else {
                    cx.notify();
                    return;
                };
                let source = match target {
                    BackupExportTarget::AccountFolder {
                        account_id,
                        folder_id,
                    } => ArchiveExportSource::AccountFolder {
                        account_id,
                        folder_id,
                    },
                    BackupExportTarget::LocalArchiveFolder { folder_path } => {
                        ArchiveExportSource::LocalArchiveFolder { folder_path }
                    }
                };
                let mut sent = false;
                win.app.update(cx, |app, cx| {
                    if let Some(ref w) = app.worker {
                        app.toast_hub.status_line = SharedString::from("正在导出归档...");
                        w.send(MailRequest::ExportArchive {
                            source,
                            format,
                            dest_path,
                        });
                        sent = true;
                    }
                    cx.notify();
                });
                let bk = win.tabs.backup_mut();
                bk.last_archive_exported_path = None;
                if sent {
                    bk.exporting_archive = true;
                    bk.archive_feedback = None;
                } else {
                    bk.exporting_archive = false;
                    bk.archive_feedback = Some((
                        false,
                        SharedString::from("后台邮件服务未就绪，无法导出归档"),
                    ));
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn on_local_archive_folders_loaded(
        &mut self,
        folders: Vec<LocalArchiveFolder>,
        cx: &mut Context<Self>,
    ) {
        let bk = self.tabs.backup_mut();
        bk.archive_folders = folders;
        bk.archive_loading = false;
        bk.archive_loaded = true;
        cx.notify();
    }

    pub(crate) fn on_mbox_imported(
        &mut self,
        _target_folder: &str,
        message: &str,
        cx: &mut Context<Self>,
    ) {
        {
            let bk = self.tabs.backup_mut();
            bk.importing_mbox = false;
            bk.last_archive_exported_path = None;
            bk.archive_feedback = Some((true, SharedString::from(message.to_string())));
        }
        self.request_local_archive_folders(cx);
        cx.notify();
    }

    pub(crate) fn on_archive_exported(
        &mut self,
        ok: bool,
        dest_path: &Path,
        message: &str,
        first_error: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let should_update = self.tabs.backup_ref().is_some_and(|bk| {
            bk.exporting_archive || self.active_tab == crate::ui::preferences::PrefTab::Backup
        });
        if !should_update {
            return;
        }
        let formatted = format_archive_export_feedback(ok, message, first_error);
        let bk = self.tabs.backup_mut();
        bk.exporting_archive = false;
        bk.archive_feedback = Some((ok, SharedString::from(formatted)));
        bk.last_archive_exported_path = Some(dest_path.to_path_buf());
        cx.notify();
    }

    pub(crate) fn on_local_archive_worker_error(&mut self, message: &str, cx: &mut Context<Self>) {
        let active_archive_op = self
            .tabs
            .backup_ref()
            .is_some_and(|bk| bk.importing_mbox || bk.exporting_archive || bk.archive_loading);
        if !active_archive_op {
            return;
        }
        let bk = self.tabs.backup_mut();
        bk.importing_mbox = false;
        bk.exporting_archive = false;
        bk.archive_loading = false;
        bk.last_archive_exported_path = None;
        bk.archive_feedback = Some((false, SharedString::from(message.to_string())));
        cx.notify();
    }
}

pub(crate) fn render_backup(
    win: &mut SettingsWindow,
    app_entity: Entity<HylkiApp>,
    p: &HylkiPalette,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let demo_mode = app_entity.read(cx).demo_mode;
    win.ensure_backup_archive_initialized(demo_mode, window, cx);
    let tab = win.tabs.backup_ref().expect("backup tab state initialized");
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

    stack = stack.child(render_local_archive_section(
        win,
        &app_entity,
        demo_mode,
        p,
        cx,
    ));

    stack.into_any_element()
}

fn render_local_archive_section(
    win: &SettingsWindow,
    app_entity: &Entity<HylkiApp>,
    demo_mode: bool,
    p: &HylkiPalette,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let tab = win.tabs.backup_ref().expect("backup tab state initialized");
    let busy = tab.importing_backup || tab.importing_mbox || tab.exporting_archive;

    let raw_folder = tab
        .import_folder_input
        .as_ref()
        .map(|input| input.read(cx).value().to_string())
        .unwrap_or_else(|| DEFAULT_IMPORT_ARCHIVE_FOLDER.to_string());
    let normalized = normalize_import_archive_folder(&raw_folder);
    let import_hint = normalized
        .warning
        .map(|w| w.to_string())
        .unwrap_or_else(|| {
            format!(
                "将导入至本机归档「{}」（支持多级路径如 Work/2026）",
                normalized.folder
            )
        });

    let (accounts, folders_by_account) = {
        let app = app_entity.read(cx);
        (app.accounts.clone(), app.folders_by_account.clone())
    };
    let export_options =
        build_backup_export_options(&accounts, &folders_by_account, &tab.archive_folders);
    let selected_option = tab
        .selected_export_target
        .as_ref()
        .and_then(|target| export_options.iter().find(|opt| &opt.target == target))
        .or_else(|| export_options.first())
        .cloned();
    let current_export_key = selected_option
        .as_ref()
        .map(|opt| opt.target.encode_key())
        .unwrap_or_default();
    let current_export_label = selected_option
        .as_ref()
        .map(|opt| opt.label.clone())
        .unwrap_or_else(|| "暂无可用文件夹".to_string());
    let combo_options: Vec<(SharedString, String)> = export_options
        .iter()
        .map(|opt| {
            (
                SharedString::from(opt.label.clone()),
                opt.target.encode_key(),
            )
        })
        .collect();
    let export_format = tab.export_format;
    let export_format_label = archive_export_format_label(export_format);

    let win_weak_dismiss = cx.entity().downgrade();
    let mut section = v_flex().w_full().max_w(px(CARD_MAX_WIDTH)).gap_5();

    if let Some(banner) = feedback_banner_dismissible(
        "btn-dismiss-archive-feedback",
        tab.archive_feedback.as_ref(),
        p,
        move |_, cx| {
            let _ = win_weak_dismiss.update(cx, |this, cx| {
                let bk = this.tabs.backup_mut();
                bk.archive_feedback = None;
                bk.last_archive_exported_path = None;
                cx.notify();
            });
        },
    ) {
        let exported_path = tab.last_archive_exported_path.clone();
        section = section.child(v_flex().w_full().gap_1p5().child(banner).when_some(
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
                                .id("bk-archive-exported-path")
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
                            Button::new("btn-archive-open-folder")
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

    let import_folder_field = tab.import_folder_input.as_ref().map(|input| {
        div()
            .w_full()
            .px_4()
            .py_3()
            .child(labeled_field(
                "目标本机归档文件夹",
                Some(import_hint.as_str()),
                Input::new(input)
                    .cleanable(true)
                    .disabled(demo_mode || busy)
                    .into_any_element(),
                p,
            ))
            .into_any_element()
    });

    let mut archive_rows: Vec<AnyElement> = Vec::new();
    if let Some(field_row) = import_folder_field {
        archive_rows.push(field_row);
    }
    archive_rows.push(setting_row(
        "pref-archive-mbox",
        "导入 .mbox 到本机归档",
        Some(if tab.importing_mbox {
            "正在后台流式导入 Mbox 邮件到本机 Maildir 归档..."
        } else {
            "选择本地 .mbox / .mbx 文件，导入后可在本机离线保存"
        }),
        h_flex()
            .items_center()
            .gap_2()
            .when(tab.importing_mbox, |row| {
                row.child(status_badge("正在导入 Mbox...", BadgeTone::Accent, p))
            })
            .child(
                Button::new("btn-archive-import-mbox")
                    .primary()
                    .compact()
                    .disabled(demo_mode || busy)
                    .icon(IconName::Upload)
                    .label(if tab.importing_mbox {
                        "正在导入 Mbox..."
                    } else {
                        "选择 .mbox 文件并导入"
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.pick_and_import_mbox(cx);
                    })),
            )
            .into_any_element(),
        demo_mode || busy,
        is_hit(win, "pref-archive-mbox"),
        p,
    ));

    let win_weak_target = cx.entity().downgrade();
    let win_weak_fmt = cx.entity().downgrade();
    archive_rows.push(
        v_flex()
            .w_full()
            .px_4()
            .py_3()
            .gap_3()
            .child(
                h_flex()
                    .w_full()
                    .gap_3()
                    .flex_wrap()
                    .items_end()
                    .child(labeled_field(
                        "导出源文件夹",
                        Some("支持已缓存的账号文件夹或当前本机归档文件夹"),
                        combo_button_dynamic(
                            "bk-archive-export-source",
                            current_export_label,
                            combo_options,
                            current_export_key,
                            demo_mode || busy || export_options.is_empty(),
                            move |key, _, cx| {
                                if let Some(target) = BackupExportTarget::decode_key(&key) {
                                    let _ = win_weak_target.update(cx, |this, cx| {
                                        this.tabs.backup_mut().selected_export_target =
                                            Some(target);
                                        cx.notify();
                                    });
                                }
                            },
                        ),
                        p,
                    ))
                    .child(
                        v_flex()
                            .flex_shrink_0()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text_muted)
                                    .child("导出格式"),
                            )
                            .child(segmented_control(
                                "bk-archive-export-fmt",
                                &[
                                    (
                                        ".mbox 单文件",
                                        Some(IconName::FileText),
                                        ArchiveExportFormat::Mbox,
                                    ),
                                    (
                                        "Maildir 目录",
                                        Some(IconName::Folder),
                                        ArchiveExportFormat::Maildir,
                                    ),
                                ],
                                export_format,
                                demo_mode || busy,
                                p,
                                move |fmt, _, cx| {
                                    let _ = win_weak_fmt.update(cx, |this, cx| {
                                        this.tabs.backup_mut().export_format = fmt;
                                        cx.notify();
                                    });
                                },
                            )),
                    ),
            )
            .into_any_element(),
    );

    let export_disabled = demo_mode || busy || selected_option.is_none();
    let export_desc = if demo_mode {
        "演示模式下不可导出真实本地归档"
    } else if tab.exporting_archive {
        "正在后台导出邮件归档，请稍候..."
    } else if selected_option.is_none() {
        "暂无可导出的账号文件夹或本机归档文件夹"
    } else {
        "支持导出为标准 .mbox 单文件或 Maildir 目录（优先使用本地缓存，缺失正文自动远端拉取）"
    };
    let selected_for_export = selected_option.clone();
    archive_rows.push(setting_row(
        "pref-archive-export",
        format!("导出文件夹为 {export_format_label}"),
        Some(export_desc),
        h_flex()
            .items_center()
            .gap_2()
            .when(tab.exporting_archive, |row| {
                row.child(status_badge("正在导出归档...", BadgeTone::Accent, p))
            })
            .child(
                Button::new("btn-archive-export")
                    .outline()
                    .compact()
                    .disabled(export_disabled)
                    .icon(IconName::Download)
                    .label(if tab.exporting_archive {
                        "正在导出..."
                    } else {
                        "导出归档..."
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(ref opt) = selected_for_export {
                            this.export_archive_with_target(
                                opt.target.clone(),
                                export_format,
                                opt.suggested_filename.clone(),
                                cx,
                            );
                        }
                    })),
            )
            .into_any_element(),
        export_disabled,
        is_hit(win, "pref-archive-export"),
        p,
    ));

    section = section.child(setting_group(
        "本机邮件归档（Mbox / Maildir）",
        Some("导入离线 .mbox 邮件包至本机 Maildir 归档，或将任意文件夹导出为 .mbox / Maildir"),
        CARD_MAX_WIDTH,
        archive_rows,
        p,
    ));

    let overview_summary = if demo_mode {
        "演示模式下已禁用本机归档访问".to_string()
    } else if tab.archive_loading && !tab.archive_loaded {
        "正在读取本机归档目录...".to_string()
    } else {
        format_local_archive_overview_summary(&tab.archive_folders)
    };
    let mut overview_rows: Vec<AnyElement> = vec![setting_row(
        "pref-archive-overview",
        "本机归档概览",
        Some(&overview_summary),
        Button::new("btn-archive-refresh")
            .outline()
            .compact()
            .xsmall()
            .disabled(demo_mode || tab.archive_loading || busy)
            .icon(IconName::RefreshCw)
            .label(if tab.archive_loading {
                "读取中..."
            } else {
                "刷新"
            })
            .on_click(cx.listener(|this, _, _, cx| {
                this.request_local_archive_folders(cx);
                cx.notify();
            }))
            .into_any_element(),
        demo_mode,
        is_hit(win, "pref-archive-overview"),
        p,
    )];

    if demo_mode {
        overview_rows.push(empty_row(
            "演示模式下不读取或修改真实本机归档目录；请退出演示模式后使用。",
            p,
        ));
    } else if tab.archive_loading && !tab.archive_loaded {
        overview_rows.push(empty_row("正在读取本机归档文件夹...", p));
    } else if tab.archive_folders.is_empty() {
        overview_rows.push(empty_row(
            "当前本机归档为空，可从上方导入 .mbox 文件创建本地归档。",
            p,
        ));
    } else {
        for (idx, folder) in tab.archive_folders.iter().enumerate() {
            let folder_path = folder.path.clone();
            let suggested_name = folder.path.replace(['/', '\\'], "-");
            let stats = format_local_archive_folder_stats(folder);
            let row_disabled = busy || folder.total_count == 0;
            overview_rows.push(
                h_flex()
                    .id(("bk-archive-folder-row", idx))
                    .w_full()
                    .min_h(px(48.0))
                    .px_4()
                    .py_2()
                    .gap_3()
                    .items_center()
                    .justify_between()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_2p5()
                            .items_center()
                            .child(
                                Icon::new(IconName::Folder)
                                    .small()
                                    .flex_shrink_0()
                                    .text_color(p.accent),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(p.text)
                                            .truncate()
                                            .child(SharedString::from(folder.path.clone())),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.text_muted)
                                            .child(SharedString::from(stats)),
                                    ),
                            ),
                    )
                    .child(
                        Button::new(("bk-archive-quick-mbox", idx))
                            .outline()
                            .compact()
                            .xsmall()
                            .flex_shrink_0()
                            .disabled(row_disabled)
                            .icon(IconName::Download)
                            .label("导出 .mbox")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.export_archive_with_target(
                                    BackupExportTarget::LocalArchiveFolder {
                                        folder_path: folder_path.clone(),
                                    },
                                    ArchiveExportFormat::Mbox,
                                    suggested_name.clone(),
                                    cx,
                                );
                            })),
                    )
                    .into_any_element(),
            );
        }
    }

    section = section.child(setting_group(
        "本机归档文件夹",
        Some("展示当前本机 Maildir 归档中的所有文件夹，支持一键导出为 .mbox"),
        CARD_MAX_WIDTH,
        overview_rows,
        p,
    ));

    section.into_any_element()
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

    #[test]
    fn normalize_import_archive_folder_handles_defaults_paths_and_invalid_inputs() {
        assert_eq!(
            normalize_import_archive_folder("Imported"),
            NormalizedArchiveFolder {
                folder: "Imported".to_string(),
                warning: None,
            }
        );
        assert_eq!(
            normalize_import_archive_folder(" Work\\2026 / Q1 "),
            NormalizedArchiveFolder {
                folder: "Work/2026/Q1".to_string(),
                warning: None,
            }
        );
        assert_eq!(
            normalize_import_archive_folder("inbox"),
            NormalizedArchiveFolder {
                folder: "INBOX".to_string(),
                warning: None,
            }
        );

        for bad in [
            "",
            "   ",
            "///",
            "..",
            "Work/../Secret",
            "bad:name",
            "cur",
            "CON",
        ] {
            let res = normalize_import_archive_folder(bad);
            assert_eq!(
                res.folder, "INBOX",
                "input={bad:?} should fallback to INBOX"
            );
            assert!(res.warning.is_some(), "input={bad:?} should emit warning");
        }
    }

    #[test]
    fn archive_export_labels_and_target_summary_formatting() {
        assert_eq!(
            archive_export_format_label(ArchiveExportFormat::Mbox),
            ".mbox 单文件"
        );
        assert_eq!(
            archive_export_format_label(ArchiveExportFormat::Maildir),
            "Maildir 目录"
        );

        let acc = AccountConfig {
            id: 2,
            email: "work@example.com".to_string(),
            label: Some("工作邮箱".to_string()),
            ..Default::default()
        };
        let mut folders_map = BTreeMap::new();
        folders_map.insert(
            2,
            vec![FolderSummary {
                id: 11,
                account_id: 2,
                name: "收件箱".to_string(),
                path: "INBOX".to_string(),
                unread_count: 3,
                total_count: 25,
                has_more_remote: false,
            }],
        );
        let local_folders = vec![
            LocalArchiveFolder {
                path: "Imported".to_string(),
                name: "Imported".to_string(),
                unread_count: 2,
                total_count: 10,
            },
            LocalArchiveFolder {
                path: "Old/2024".to_string(),
                name: "2024".to_string(),
                unread_count: 0,
                total_count: 5,
            },
        ];

        let opts = build_backup_export_options(&[acc], &folders_map, &local_folders);
        assert_eq!(opts.len(), 3);
        assert_eq!(opts[0].label, "工作邮箱 · 收件箱（25 封）");
        assert_eq!(
            opts[0].target,
            BackupExportTarget::AccountFolder {
                account_id: 2,
                folder_id: 11
            }
        );
        assert_eq!(opts[1].label, "本机归档 · Imported（10 封）");
        assert_eq!(opts[2].suggested_filename, "Old-2024");

        assert_eq!(
            format_local_archive_folder_stats(&local_folders[0]),
            "10 封邮件 · 2 封未读"
        );
        assert_eq!(
            format_local_archive_folder_stats(&local_folders[1]),
            "5 封邮件"
        );
        assert_eq!(
            format_local_archive_overview_summary(&local_folders),
            "2 个文件夹 · 共 15 封邮件（2 封未读）"
        );
        assert_eq!(
            format_local_archive_overview_summary(&[]),
            "0 个本机归档文件夹"
        );
    }

    #[test]
    fn backup_export_target_key_roundtrips() {
        let acc = BackupExportTarget::AccountFolder {
            account_id: 7,
            folder_id: 99,
        };
        assert_eq!(BackupExportTarget::decode_key(&acc.encode_key()), Some(acc));

        let local = BackupExportTarget::LocalArchiveFolder {
            folder_path: "Imported/2026".to_string(),
        };
        assert_eq!(
            BackupExportTarget::decode_key(&local.encode_key()),
            Some(local)
        );
        assert_eq!(BackupExportTarget::decode_key("unknown:1"), None);
    }
}
