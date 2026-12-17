//! 偏好设置 — 云存储页（支持 Nextcloud / WebDAV / Amazon S3 / Dropbox 表单、OAuth 授权与连接测试）。

use std::collections::BTreeMap;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{h_flex, v_flex, Disableable, Sizable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    div, AnyElement, AppContext, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, Window,
};
use kitemail_mail_core::cloud_storage::{self, CloudProviderKind};
use kitemail_mail_core::config::CloudStorageAccount;
use kitemail_mail_core::{oauth, secrets};

use crate::app::HylkiApp;
use crate::theme::HylkiPalette;
use crate::ui::preferences::widgets::{
    combo_button, empty_state_row, inline_confirm_bar, labeled_field, request_reveal_scroll,
    setting_group, setting_row, status_badge, take_reveal_scroll_anchor, BadgeTone, CARD_MAX_WIDTH,
};
use crate::ui::preferences::SettingsWindow;
use crate::ui::toast::ToastKind;

const CLOUD_PROVIDERS: &[(&str, &str)] = &[
    ("Nextcloud", "Nextcloud"),
    ("WebDAV", "WebDAV"),
    ("Amazon S3 / 兼容对象存储", "S3"),
    ("Dropbox", "Dropbox"),
];

const CLOUD_THRESHOLD_OPTIONS: &[(&str, u32)] = &[
    ("关闭自动上传", 0),
    ("超过 10 MB", 10),
    ("超过 25 MB（推荐）", 25),
    ("超过 50 MB", 50),
    ("超过 100 MB", 100),
];

pub(crate) fn is_dropbox(provider: &str) -> bool {
    CloudProviderKind::parse(provider) == Some(CloudProviderKind::Dropbox)
}

fn load_cloud_secret_for_account(account: &CloudStorageAccount) -> Result<Option<String>, String> {
    if is_dropbox(&account.provider) {
        secrets::load_cloud_oauth_refresh_token(account.id)
    } else {
        secrets::load_cloud_secret_bound(account.id, &account.server_url, &account.username)
    }
}

fn save_cloud_secret_for_account(
    account: &CloudStorageAccount,
    secret: &str,
) -> Result<(), String> {
    if is_dropbox(&account.provider) {
        secrets::save_cloud_oauth_refresh_token(account.id, secret)
    } else {
        secrets::save_cloud_secret_bound(account.id, &account.server_url, &account.username, secret)
    }
}

fn missing_secret_message(provider: &str) -> &'static str {
    match CloudProviderKind::parse(provider) {
        Some(CloudProviderKind::Dropbox) => {
            "该 Dropbox 账号尚未完成 OAuth 授权，请先点击「重新授权 Dropbox」"
        }
        Some(CloudProviderKind::S3) => "该 S3 账号尚未配置 Secret Access Key，请填写后再测试",
        _ => "该云账号尚未配置密码（应用密码），请填写密码后再测试",
    }
}

fn format_dropbox_label(display_name: &str, email: &str, account_id: &str) -> String {
    let display_name = display_name.trim();
    let email = email.trim();
    if !display_name.is_empty() && !email.is_empty() && !display_name.eq_ignore_ascii_case(email) {
        format!("{display_name} ({email})")
    } else if !display_name.is_empty() {
        display_name.to_string()
    } else if !email.is_empty() {
        email.to_string()
    } else {
        account_id.trim().to_string()
    }
}

struct CloudFieldSpec {
    name_placeholder: &'static str,
    url_label: &'static str,
    url_placeholder: &'static str,
    user_label: &'static str,
    user_placeholder: &'static str,
    bucket_label: &'static str,
    bucket_hint: Option<&'static str>,
    bucket_placeholder: &'static str,
    secret_label: &'static str,
    secret_add_hint: Option<&'static str>,
    secret_add_placeholder: &'static str,
    secret_edit_hint: Option<&'static str>,
    secret_edit_placeholder: &'static str,
}

fn field_spec_for_provider(provider: &str) -> CloudFieldSpec {
    match CloudProviderKind::parse(provider).unwrap_or(CloudProviderKind::Nextcloud) {
        CloudProviderKind::Nextcloud => CloudFieldSpec {
            name_placeholder: "账号名称（如：公司 Nextcloud）",
            url_label: "服务器地址",
            url_placeholder: "https://cloud.example.com",
            user_label: "用户名",
            user_placeholder: "Nextcloud 用户名",
            bucket_label: "上传目录（可选）",
            bucket_hint: None,
            bucket_placeholder: "默认 /MailAttachments",
            secret_label: "密码（应用密码）",
            secret_add_hint: Some("仅加密保存于系统凭据管理器"),
            secret_add_placeholder: "密码 / 应用密码（仅存入系统凭据管理器）",
            secret_edit_hint: Some("留空则保留当前已保存密码"),
            secret_edit_placeholder: "留空则保留原密码",
        },
        CloudProviderKind::WebDav => CloudFieldSpec {
            name_placeholder: "账号名称（如：NAS WebDAV）",
            url_label: "WebDAV 根地址",
            url_placeholder: "https://dav.example.com/dav",
            user_label: "用户名",
            user_placeholder: "WebDAV 用户名",
            bucket_label: "上传目录 / 公开链接前缀（可选）",
            bucket_hint: Some("支持「目录」或「目录|https://公开下载前缀」"),
            bucket_placeholder: "如：/MailAttachments 或 /Mail|https://dl.example.com",
            secret_label: "密码",
            secret_add_hint: Some("仅加密保存于系统凭据管理器"),
            secret_add_placeholder: "WebDAV 登录密码",
            secret_edit_hint: Some("留空则保留当前已保存密码"),
            secret_edit_placeholder: "留空则保留原密码",
        },
        CloudProviderKind::S3 => CloudFieldSpec {
            name_placeholder: "账号名称（如：MinIO / R2 / AWS S3）",
            url_label: "Endpoint 地址",
            url_placeholder: "https://s3.amazonaws.com 或 MinIO/R2 Endpoint",
            user_label: "Access Key ID",
            user_placeholder: "Access Key ID",
            bucket_label: "Bucket@Region/前缀",
            bucket_hint: Some("Bucket 必填；Region 省略时默认 us-east-1"),
            bucket_placeholder: "如：my-bucket@us-east-1/mail",
            secret_label: "Secret Access Key",
            secret_add_hint: Some("仅加密保存于系统凭据管理器"),
            secret_add_placeholder: "Secret Access Key",
            secret_edit_hint: Some("留空则保留当前已保存密钥"),
            secret_edit_placeholder: "留空则保留原密钥",
        },
        CloudProviderKind::Dropbox => CloudFieldSpec {
            name_placeholder: "账号名称（如：个人 Dropbox）",
            url_label: "服务器地址",
            url_placeholder: "",
            user_label: "Dropbox App Key",
            user_placeholder: "在 Dropbox App Console 获取的 App Key",
            bucket_label: "上传目录（可选）",
            bucket_hint: None,
            bucket_placeholder: "默认 /MailAttachments",
            secret_label: "OAuth 授权",
            secret_add_hint: None,
            secret_add_placeholder: "",
            secret_edit_hint: None,
            secret_edit_placeholder: "",
        },
    }
}

fn format_account_subtitle(acc: &CloudStorageAccount) -> String {
    let url = acc.server_url.trim();
    let bucket = acc.bucket_or_path.trim();
    if url.is_empty() {
        if bucket.is_empty() {
            format!("{} · App Key: {}", acc.provider, acc.username)
        } else {
            format!("{} · {} (App Key: {})", acc.provider, bucket, acc.username)
        }
    } else if bucket.is_empty() {
        format!("{} · {} ({})", acc.provider, url, acc.username)
    } else {
        format!("{} · {} · {} ({})", acc.provider, url, bucket, acc.username)
    }
}

pub(crate) fn validate_add_cloud_account(
    provider: &str,
    name: &str,
    url: &str,
    user: &str,
    bucket: &str,
    password: &str,
) -> Result<(String, String, String, String, String), &'static str> {
    let Some(kind) = CloudProviderKind::parse(provider) else {
        return Err("不支持的云存储提供商");
    };
    let name = name.trim().to_string();
    let url = if kind == CloudProviderKind::Dropbox {
        String::new()
    } else {
        url.trim().to_string()
    };
    let user = user.trim().to_string();
    let bucket = bucket.trim().to_string();
    let password = password.trim().to_string();
    if name.is_empty() {
        return Err("请填写账号名称");
    }
    match kind {
        CloudProviderKind::Nextcloud | CloudProviderKind::WebDav => {
            if url.is_empty() {
                return Err("请填写账号名称与服务器地址");
            }
            if user.is_empty() {
                return Err("请填写用户名");
            }
            if password.is_empty() {
                return Err("请填写密码（应用密码）");
            }
        }
        CloudProviderKind::S3 => {
            if url.is_empty() {
                return Err("请填写 Endpoint 地址");
            }
            if user.is_empty() {
                return Err("请填写 Access Key ID");
            }
            if bucket.is_empty() {
                return Err("请填写 Bucket@Region/前缀（Bucket 必填）");
            }
            if password.is_empty() {
                return Err("请填写 Secret Access Key");
            }
        }
        CloudProviderKind::Dropbox => {
            if user.is_empty() {
                return Err("请填写 Dropbox App Key");
            }
            if password.is_empty() {
                return Err("请先点击通过浏览器授权 Dropbox");
            }
        }
    }
    Ok((name, url, user, bucket, password))
}

#[allow(dead_code)]
pub(crate) fn validate_edit_cloud_account(
    name: &str,
    url: &str,
    user: &str,
    bucket: &str,
    password: &str,
) -> Result<(String, String, String, String, Option<String>), &'static str> {
    validate_edit_cloud_account_for_provider("Nextcloud", name, url, user, bucket, password)
}

pub(crate) fn validate_edit_cloud_account_for_provider(
    provider: &str,
    name: &str,
    url: &str,
    user: &str,
    bucket: &str,
    password: &str,
) -> Result<(String, String, String, String, Option<String>), &'static str> {
    let Some(kind) = CloudProviderKind::parse(provider) else {
        return Err("不支持的云存储提供商");
    };
    let name = name.trim().to_string();
    let url = if kind == CloudProviderKind::Dropbox {
        String::new()
    } else {
        url.trim().to_string()
    };
    let user = user.trim().to_string();
    let bucket = bucket.trim().to_string();
    let password = password.trim().to_string();
    if name.is_empty() {
        return Err("请填写账号名称");
    }
    match kind {
        CloudProviderKind::Nextcloud | CloudProviderKind::WebDav => {
            if url.is_empty() {
                return Err("请填写账号名称与服务器地址");
            }
            if user.is_empty() {
                return Err("请填写用户名");
            }
        }
        CloudProviderKind::S3 => {
            if url.is_empty() {
                return Err("请填写 Endpoint 地址");
            }
            if user.is_empty() {
                return Err("请填写 Access Key ID");
            }
            if bucket.is_empty() {
                return Err("请填写 Bucket@Region/前缀（Bucket 必填）");
            }
        }
        CloudProviderKind::Dropbox => {
            if user.is_empty() {
                return Err("请填写 Dropbox App Key");
            }
        }
    }
    let secret = (!password.is_empty()).then_some(password);
    Ok((name, url, user, bucket, secret))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CloudTestTarget {
    Form,
    Edit(u32),
    Account(u32),
}

pub(crate) struct CloudStorageTabState {
    pub(crate) provider: String,
    pub(crate) name_input: Entity<InputState>,
    pub(crate) url_input: Entity<InputState>,
    pub(crate) user_input: Entity<InputState>,
    pub(crate) bucket_input: Entity<InputState>,
    pub(crate) password_input: Entity<InputState>,
    pub(crate) editing_id: Option<u32>,
    pub(crate) edit_name_input: Entity<InputState>,
    pub(crate) edit_url_input: Entity<InputState>,
    pub(crate) edit_user_input: Entity<InputState>,
    pub(crate) edit_bucket_input: Entity<InputState>,
    pub(crate) edit_password_input: Entity<InputState>,
    pub(crate) pending_delete_id: Option<u32>,
    pub(crate) status: BTreeMap<u32, (bool, SharedString)>,
    pub(crate) testing: bool,
    pub(crate) testing_target: Option<CloudTestTarget>,
    pub(crate) dropbox_authorizing: bool,
    pub(crate) pending_dropbox_refresh_token: Option<String>,
    pub(crate) pending_dropbox_label: Option<String>,
    pub(crate) edit_dropbox_refresh_token: Option<String>,
    pub(crate) edit_dropbox_label: Option<String>,
}

impl CloudStorageTabState {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<SettingsWindow>) -> Self {
        let spec = field_spec_for_provider("Nextcloud");
        Self {
            provider: "Nextcloud".to_string(),
            name_input: cx.new(|cx| InputState::new(window, cx).placeholder(spec.name_placeholder)),
            url_input: cx.new(|cx| InputState::new(window, cx).placeholder(spec.url_placeholder)),
            user_input: cx.new(|cx| InputState::new(window, cx).placeholder(spec.user_placeholder)),
            bucket_input: cx
                .new(|cx| InputState::new(window, cx).placeholder(spec.bucket_placeholder)),
            password_input: cx.new(|cx| {
                InputState::new(window, cx)
                    .masked(true)
                    .placeholder(spec.secret_add_placeholder)
            }),
            editing_id: None,
            edit_name_input: cx.new(|cx| InputState::new(window, cx).placeholder("账号名称")),
            edit_url_input: cx
                .new(|cx| InputState::new(window, cx).placeholder(spec.url_placeholder)),
            edit_user_input: cx
                .new(|cx| InputState::new(window, cx).placeholder(spec.user_placeholder)),
            edit_bucket_input: cx
                .new(|cx| InputState::new(window, cx).placeholder(spec.bucket_placeholder)),
            edit_password_input: cx.new(|cx| {
                InputState::new(window, cx)
                    .masked(true)
                    .placeholder(spec.secret_edit_placeholder)
            }),
            pending_delete_id: None,
            status: BTreeMap::new(),
            testing: false,
            testing_target: None,
            dropbox_authorizing: false,
            pending_dropbox_refresh_token: None,
            pending_dropbox_label: None,
            edit_dropbox_refresh_token: None,
            edit_dropbox_label: None,
        }
    }
}

impl SettingsWindow {
    pub(crate) fn ensure_cloud_storage_state(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> &mut CloudStorageTabState {
        self.tabs
            .cloud_storage
            .get_or_insert_with(|| CloudStorageTabState::new(window, cx))
    }

    fn sync_cloud_add_placeholders(
        &self,
        provider: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.cloud_storage.as_ref() else {
            return;
        };
        let spec = field_spec_for_provider(provider);
        let name_in = tab.name_input.clone();
        let url_in = tab.url_input.clone();
        let user_in = tab.user_input.clone();
        let bucket_in = tab.bucket_input.clone();
        let pwd_in = tab.password_input.clone();
        name_in.update(cx, |s, cx| {
            s.set_placeholder(spec.name_placeholder, window, cx)
        });
        url_in.update(cx, |s, cx| {
            s.set_placeholder(spec.url_placeholder, window, cx)
        });
        user_in.update(cx, |s, cx| {
            s.set_placeholder(spec.user_placeholder, window, cx)
        });
        bucket_in.update(cx, |s, cx| {
            s.set_placeholder(spec.bucket_placeholder, window, cx)
        });
        pwd_in.update(cx, |s, cx| {
            s.set_placeholder(spec.secret_add_placeholder, window, cx)
        });
    }

    fn sync_cloud_edit_placeholders(
        &self,
        provider: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.cloud_storage.as_ref() else {
            return;
        };
        let spec = field_spec_for_provider(provider);
        let url_in = tab.edit_url_input.clone();
        let user_in = tab.edit_user_input.clone();
        let bucket_in = tab.edit_bucket_input.clone();
        let pwd_in = tab.edit_password_input.clone();
        url_in.update(cx, |s, cx| {
            s.set_placeholder(spec.url_placeholder, window, cx)
        });
        user_in.update(cx, |s, cx| {
            s.set_placeholder(spec.user_placeholder, window, cx)
        });
        bucket_in.update(cx, |s, cx| {
            s.set_placeholder(spec.bucket_placeholder, window, cx)
        });
        pwd_in.update(cx, |s, cx| {
            s.set_placeholder(spec.secret_edit_placeholder, window, cx)
        });
    }

    /// 清空云账号添加表单（含密码输入框与 Dropbox OAuth 暂存状态）。
    pub(crate) fn clear_cloud_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.cloud_storage.as_mut() else {
            return;
        };
        tab.pending_dropbox_refresh_token = None;
        tab.pending_dropbox_label = None;
        let name_in = tab.name_input.clone();
        let url_in = tab.url_input.clone();
        let user_in = tab.user_input.clone();
        let bucket_in = tab.bucket_input.clone();
        let pwd_in = tab.password_input.clone();
        name_in.update(cx, |s, cx| s.set_value("", window, cx));
        url_in.update(cx, |s, cx| s.set_value("", window, cx));
        user_in.update(cx, |s, cx| s.set_value("", window, cx));
        bucket_in.update(cx, |s, cx| s.set_value("", window, cx));
        pwd_in.update(cx, |s, cx| s.set_value("", window, cx));
    }

    /// 新增表单中发起 Dropbox OAuth2 PKCE 浏览器授权，成功后暂存 Refresh Token。
    pub(crate) fn start_dropbox_oauth_for_form(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab = self.ensure_cloud_storage_state(window, cx);
        if tab.dropbox_authorizing || tab.testing {
            return;
        }
        let app_key = tab.user_input.read(cx).value().trim().to_string();
        if app_key.is_empty() {
            self.push_feedback_toast("pref-cloud-storage", false, "请先填写 Dropbox App Key", cx);
            return;
        }
        tab.dropbox_authorizing = true;
        self.push_toast(
            "pref-cloud-storage",
            ToastKind::Info,
            "正在打开系统浏览器进行 Dropbox 授权，请在浏览器中完成确认…",
            cx,
        );
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { oauth::run_dropbox_oauth_login(&app_key) })
                .await;
            let prefill = this
                .update(cx, |this, cx| {
                    let handle = this.window_handle;
                    let mut prefill_target = None;
                    let mut feedback: Option<(bool, String)> = None;
                    if let Some(tab) = this.tabs.cloud_storage.as_mut() {
                        tab.dropbox_authorizing = false;
                        match result {
                            Ok(res) => {
                                let label = format_dropbox_label(
                                    &res.display_name,
                                    &res.email,
                                    &res.account_id,
                                );
                                if is_dropbox(&tab.provider) {
                                    tab.pending_dropbox_refresh_token = Some(res.refresh_token);
                                    tab.pending_dropbox_label = Some(label.clone());
                                    if tab.name_input.read(cx).value().trim().is_empty() {
                                        let name_suffix = if res.display_name.trim().is_empty() {
                                            label.clone()
                                        } else {
                                            res.display_name.trim().to_string()
                                        };
                                        prefill_target = Some((
                                            handle,
                                            tab.name_input.clone(),
                                            format!("Dropbox ({name_suffix})"),
                                        ));
                                    }
                                }
                                feedback = Some((
                                    true,
                                    format!("Dropbox 授权成功：{label}，请点击「添加云盘」保存"),
                                ));
                            }
                            Err(err) => {
                                feedback = Some((false, format!("Dropbox 授权失败：{err}")));
                            }
                        }
                    }
                    if let Some((ok, msg)) = feedback {
                        this.push_feedback_toast("pref-cloud-storage", ok, msg, cx);
                    }
                    cx.notify();
                    prefill_target
                })
                .ok()
                .flatten();
            if let Some((handle, name_input, suggested_name)) = prefill {
                let _ = handle.update(cx, |_, window, cx| {
                    name_input.update(cx, |s, cx| s.set_value(suggested_name, window, cx));
                });
            }
        })
        .detach();
    }

    /// 内联编辑已有 Dropbox 账号时通过浏览器重新授权，成功后暂存新的 Refresh Token。
    pub(crate) fn start_dropbox_oauth_for_edit(&mut self, account_id: u32, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.cloud_storage.as_mut() else {
            return;
        };
        if tab.dropbox_authorizing || tab.testing {
            return;
        }
        let app_key = tab.edit_user_input.read(cx).value().trim().to_string();
        if app_key.is_empty() {
            self.push_feedback_toast("pref-cloud-storage", false, "请先填写 Dropbox App Key", cx);
            return;
        }
        tab.dropbox_authorizing = true;
        self.push_toast(
            "pref-cloud-storage",
            ToastKind::Info,
            "正在打开系统浏览器重新授权 Dropbox，请在浏览器中完成确认…",
            cx,
        );
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { oauth::run_dropbox_oauth_login(&app_key) })
                .await;
            let _ = this.update(cx, |this, cx| {
                let mut feedback: Option<(bool, String)> = None;
                if let Some(tab) = this.tabs.cloud_storage.as_mut() {
                    tab.dropbox_authorizing = false;
                    match result {
                        Ok(res) => {
                            let label = format_dropbox_label(
                                &res.display_name,
                                &res.email,
                                &res.account_id,
                            );
                            if tab.editing_id == Some(account_id) {
                                tab.edit_dropbox_refresh_token = Some(res.refresh_token);
                                tab.edit_dropbox_label = Some(label.clone());
                            }
                            feedback = Some((
                                true,
                                format!("Dropbox 重新授权成功：{label}，请点击「保存」生效"),
                            ));
                        }
                        Err(err) => {
                            feedback = Some((false, format!("Dropbox 授权失败：{err}")));
                        }
                    }
                }
                if let Some((ok, msg)) = feedback {
                    this.push_feedback_toast("pref-cloud-storage", ok, msg, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 测试未保存表单：只探测连接，不写凭据管理器、不改配置。
    pub(crate) fn test_cloud_form_connection(
        &mut self,
        account: CloudStorageAccount,
        password: String,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.cloud_storage.as_mut() else {
            return;
        };
        if tab.testing || tab.dropbox_authorizing {
            return;
        }
        tab.testing = true;
        tab.testing_target = Some(CloudTestTarget::Form);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { cloud_storage::verify_cloud_account(&account, &password) })
                .await;
            let _ = this.update(cx, |this, cx| {
                let mut feedback = None;
                if let Some(tab) = this.tabs.cloud_storage.as_mut() {
                    tab.testing = false;
                    tab.testing_target = None;
                    feedback = Some(match result {
                        Ok(display) => (true, format!("连接成功：{display}")),
                        Err(err) => (false, format!("连接失败：{err}")),
                    });
                }
                if let Some((ok, msg)) = feedback {
                    this.push_feedback_toast("pref-cloud-storage", ok, msg, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 测试内联编辑表单连接：填写新凭据（或重新授权）时直接探测；留空时读取已保存凭据（不写回配置）。
    pub(crate) fn test_cloud_edit_connection(
        &mut self,
        old_account: CloudStorageAccount,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab = self.ensure_cloud_storage_state(window, cx);
        if tab.testing || tab.dropbox_authorizing {
            return;
        }
        let kind = CloudProviderKind::parse(&old_account.provider);
        let is_dbx = kind == Some(CloudProviderKind::Dropbox);
        let server_url = if is_dbx {
            String::new()
        } else {
            tab.edit_url_input.read(cx).value().trim().to_string()
        };
        let username = tab.edit_user_input.read(cx).value().trim().to_string();
        let bucket_or_path = tab.edit_bucket_input.read(cx).value().trim().to_string();
        let password = tab.edit_password_input.read(cx).value().trim().to_string();
        if is_dbx {
            if username.is_empty() {
                self.push_feedback_toast(
                    "pref-cloud-storage",
                    false,
                    "请先填写 Dropbox App Key",
                    cx,
                );
                return;
            }
        } else if server_url.is_empty() || username.is_empty() {
            self.push_feedback_toast(
                "pref-cloud-storage",
                false,
                "请先填写服务器地址与用户名 / Access Key",
                cx,
            );
            return;
        } else if kind == Some(CloudProviderKind::S3) && bucket_or_path.is_empty() {
            self.push_feedback_toast(
                "pref-cloud-storage",
                false,
                "请先填写 S3 Bucket@Region/前缀",
                cx,
            );
            return;
        }

        let account_id = old_account.id;
        let new_secret = if is_dbx {
            tab.edit_dropbox_refresh_token.clone()
        } else {
            (!password.is_empty()).then_some(password)
        };
        let probe_account = CloudStorageAccount {
            id: account_id,
            provider: old_account.provider.clone(),
            name: old_account.name.clone(),
            server_url,
            username,
            bucket_or_path,
            enabled: old_account.enabled,
        };

        tab.testing = true;
        tab.testing_target = Some(CloudTestTarget::Edit(account_id));
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let secret = match new_secret {
                        Some(s) => s,
                        None => load_cloud_secret_for_account(&old_account)?.ok_or_else(|| {
                            missing_secret_message(&old_account.provider).to_string()
                        })?,
                    };
                    cloud_storage::verify_cloud_account(&probe_account, &secret)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let mut feedback = None;
                if let Some(tab) = this.tabs.cloud_storage.as_mut() {
                    tab.testing = false;
                    tab.testing_target = None;
                    feedback = Some(match result {
                        Ok(display) => (true, format!("连接成功：{display}")),
                        Err(err) => (false, format!("连接失败：{err}")),
                    });
                }
                if let Some((ok, msg)) = feedback {
                    this.push_feedback_toast("pref-cloud-storage", ok, msg, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 新建云账号时先把凭据写入系统凭据管理器（进入异步前先加并发锁），
    /// 写入成功后再触发连接测试。
    pub(crate) fn save_cloud_account_secret_and_test(
        &mut self,
        account: CloudStorageAccount,
        password: String,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.cloud_storage.as_mut() else {
            return;
        };
        if tab.testing {
            return;
        }
        let account_id = account.id;
        let account_name = account.name.clone();
        let account_for_save = account.clone();
        tab.testing = true;
        tab.testing_target = Some(CloudTestTarget::Account(account_id));
        tab.status.insert(
            account_id,
            (true, SharedString::from("正在保存凭据并测试连接…")),
        );
        cx.notify();
        cx.spawn(async move |this, cx| {
            let save_res = cx
                .background_executor()
                .spawn(async move { save_cloud_secret_for_account(&account_for_save, &password) })
                .await;
            let _ = this.update(cx, |this, cx| match save_res {
                Ok(()) => {
                    if let Some(tab) = this.tabs.cloud_storage.as_mut() {
                        tab.testing = false;
                        tab.testing_target = None;
                    }
                    this.run_cloud_connection_test(account, cx);
                }
                Err(err) => {
                    if let Some(tab) = this.tabs.cloud_storage.as_mut() {
                        tab.testing = false;
                        tab.testing_target = None;
                        tab.status
                            .insert(account_id, (false, SharedString::from(err.clone())));
                    }
                    this.push_feedback_toast(
                        "pref-cloud-storage",
                        false,
                        format!("云盘「{account_name}」保存凭据失败：{err}"),
                        cx,
                    );
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 异步测试云账号连接：按提供商分发探测并回显中文结果。
    pub(crate) fn run_cloud_connection_test(
        &mut self,
        account: CloudStorageAccount,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.cloud_storage.as_mut() else {
            return;
        };
        if tab.testing || tab.dropbox_authorizing {
            return;
        }
        let account_id = account.id;
        let account_name = account.name.clone();
        tab.testing = true;
        tab.testing_target = Some(CloudTestTarget::Account(account_id));
        tab.status
            .insert(account_id, (true, SharedString::from("正在测试连接…")));
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let secret = load_cloud_secret_for_account(&account)?
                        .ok_or_else(|| missing_secret_message(&account.provider).to_string())?;
                    cloud_storage::verify_cloud_account(&account, &secret)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let mut feedback = None;
                if let Some(tab) = this.tabs.cloud_storage.as_mut() {
                    tab.testing = false;
                    tab.testing_target = None;
                    match result {
                        Ok(display) => {
                            tab.status.insert(
                                account_id,
                                (true, SharedString::from(format!("已连接 · {display}"))),
                            );
                            feedback =
                                Some((true, format!("云盘「{account_name}」连接成功：{display}")));
                        }
                        Err(err) => {
                            tab.status
                                .insert(account_id, (false, SharedString::from(err.clone())));
                            feedback =
                                Some((false, format!("云盘「{account_name}」连接失败：{err}")));
                        }
                    }
                }
                if let Some((ok, msg)) = feedback {
                    this.push_feedback_toast("pref-cloud-storage", ok, msg, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn start_edit_cloud_account(
        &mut self,
        account: &CloudStorageAccount,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab = self.ensure_cloud_storage_state(window, cx);
        if tab.testing || tab.dropbox_authorizing {
            return;
        }
        tab.editing_id = Some(account.id);
        tab.pending_delete_id = None;
        tab.edit_dropbox_refresh_token = None;
        tab.edit_dropbox_label = None;
        let name_in = tab.edit_name_input.clone();
        let url_in = tab.edit_url_input.clone();
        let user_in = tab.edit_user_input.clone();
        let bucket_in = tab.edit_bucket_input.clone();
        let pwd_in = tab.edit_password_input.clone();
        name_in.update(cx, |s, cx| s.set_value(account.name.clone(), window, cx));
        url_in.update(cx, |s, cx| {
            s.set_value(account.server_url.clone(), window, cx)
        });
        user_in.update(cx, |s, cx| {
            s.set_value(account.username.clone(), window, cx)
        });
        bucket_in.update(cx, |s, cx| {
            s.set_value(account.bucket_or_path.clone(), window, cx)
        });
        pwd_in.update(cx, |s, cx| s.set_value("", window, cx));
        self.sync_cloud_edit_placeholders(&account.provider, window, cx);
        cx.notify();
    }

    pub(crate) fn cancel_edit_cloud_account(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab = self.ensure_cloud_storage_state(window, cx);
        if tab.testing || tab.dropbox_authorizing {
            return;
        }
        tab.editing_id = None;
        tab.edit_dropbox_refresh_token = None;
        tab.edit_dropbox_label = None;
        let pwd_in = tab.edit_password_input.clone();
        pwd_in.update(cx, |s, cx| s.set_value("", window, cx));
        cx.notify();
    }

    pub(crate) fn save_edit_cloud_account(
        &mut self,
        old_account: CloudStorageAccount,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab = self.ensure_cloud_storage_state(window, cx);
        if tab.testing || tab.dropbox_authorizing {
            return;
        }
        let is_dbx = is_dropbox(&old_account.provider);
        let raw_name = tab.edit_name_input.read(cx).value().to_string();
        let raw_url = if is_dbx {
            String::new()
        } else {
            tab.edit_url_input.read(cx).value().to_string()
        };
        let raw_user = tab.edit_user_input.read(cx).value().to_string();
        let raw_bucket = tab.edit_bucket_input.read(cx).value().to_string();
        let raw_pwd = if is_dbx {
            tab.edit_dropbox_refresh_token.clone().unwrap_or_default()
        } else {
            tab.edit_password_input.read(cx).value().to_string()
        };
        let (new_name, new_url, new_user, new_bucket, new_secret) =
            match validate_edit_cloud_account_for_provider(
                &old_account.provider,
                &raw_name,
                &raw_url,
                &raw_user,
                &raw_bucket,
                &raw_pwd,
            ) {
                Ok(v) => v,
                Err(msg) => {
                    self.push_feedback_toast("pref-cloud-storage", false, msg, cx);
                    return;
                }
            };

        let account_id = old_account.id;
        let old_url = old_account.server_url.clone();
        let old_user = old_account.username.clone();
        let endpoint_changed = new_url != old_url.trim() || new_user != old_user.trim();
        let had_new_secret = new_secret.is_some();

        tab.testing = true;
        self.push_toast(
            "pref-cloud-storage",
            ToastKind::Info,
            format!("正在保存云盘「{new_name}」…"),
            cx,
        );
        cx.notify();

        let url_for_bg = new_url.clone();
        let user_for_bg = new_user.clone();
        cx.spawn(async move |this, cx| {
            let secret_res = cx
                .background_executor()
                .spawn(async move {
                    if is_dbx {
                        if let Some(token) = new_secret {
                            secrets::save_cloud_oauth_refresh_token(account_id, &token)?;
                        }
                    } else if let Some(pwd) = new_secret {
                        secrets::save_cloud_secret_bound(
                            account_id,
                            &url_for_bg,
                            &user_for_bg,
                            &pwd,
                        )?;
                    } else if endpoint_changed {
                        let existing =
                            secrets::load_cloud_secret_bound(account_id, &old_url, &old_user)?
                                .ok_or_else(|| "修改服务器地址或用户名时请填写密码".to_string())?;
                        secrets::save_cloud_secret_bound(
                            account_id,
                            &url_for_bg,
                            &user_for_bg,
                            &existing,
                        )?;
                    }
                    Ok::<(), String>(())
                })
                .await;

            let clear_handle = this
                .update(cx, |this, cx| {
                    if let Err(err) = secret_res {
                        if let Some(tab) = this.tabs.cloud_storage.as_mut() {
                            tab.testing = false;
                        }
                        this.push_feedback_toast(
                            "pref-cloud-storage",
                            false,
                            format!("保存云盘凭据失败：{err}"),
                            cx,
                        );
                        cx.notify();
                        return None;
                    }

                    let mut found = false;
                    let save_err = this.app.update(cx, |app, cx| {
                        app.try_mutate_preferences(cx, |prefs| {
                            if let Some(a) =
                                prefs.cloud_accounts.iter_mut().find(|x| x.id == account_id)
                            {
                                a.name = new_name.clone();
                                a.server_url = new_url.clone();
                                a.username = new_user.clone();
                                a.bucket_or_path = new_bucket.clone();
                                found = true;
                            }
                        })
                        .err()
                    });

                    let handle = this.window_handle;
                    let mut feedback = None;
                    let pwd_in = if let Some(tab) = this.tabs.cloud_storage.as_mut() {
                        tab.testing = false;
                        if let Some(err) = save_err {
                            feedback = Some((false, format!("保存云盘账号失败：{err}")));
                            None
                        } else {
                            tab.editing_id = None;
                            tab.edit_dropbox_refresh_token = None;
                            tab.edit_dropbox_label = None;
                            if !found {
                                feedback =
                                    Some((false, "该云存储账号已被删除，无法保存修改".to_string()));
                            } else {
                                if endpoint_changed || had_new_secret {
                                    tab.status.remove(&account_id);
                                }
                                feedback = Some((true, format!("已更新云存储账号「{new_name}」")));
                            }
                            Some(tab.edit_password_input.clone())
                        }
                    } else {
                        None
                    };
                    if let Some((ok, msg)) = feedback {
                        this.push_feedback_toast("pref-cloud-storage", ok, msg, cx);
                    }
                    cx.notify();
                    pwd_in.map(|input| (handle, input))
                })
                .ok()
                .flatten();

            if let Some((handle, input)) = clear_handle {
                let _ = handle.update(cx, |_, window, cx| {
                    input.update(cx, |s, cx| s.set_value("", window, cx));
                });
            }
        })
        .detach();
    }
}

pub(crate) fn render_cloud_storage(
    win: &mut SettingsWindow,
    app_entity: Entity<HylkiApp>,
    p: &HylkiPalette,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let _ = win.ensure_cloud_storage_state(window, cx);
    let Some(tab) = win.tabs.cloud_storage.as_ref() else {
        return div().into_any_element();
    };
    let (prefs, demo_mode) = {
        let app = app_entity.read(cx);
        (app.prefs.clone(), app.demo_mode)
    };
    let hl = win.highlighted_row_id;

    let threshold_label = CLOUD_THRESHOLD_OPTIONS
        .iter()
        .find(|(_, v)| *v == prefs.cloud_auto_upload_threshold_mb)
        .map(|(l, _)| *l)
        .unwrap_or("超过 25 MB（推荐）");
    let has_usable_cloud = prefs
        .cloud_accounts
        .iter()
        .any(|a| a.enabled && cloud_storage::is_cloud_account_configured(a));
    let app_th = app_entity.clone();
    let policy_group = setting_group(
        "超大附件自动转存",
        Some("写信附件体积超过阈值时提示上传到已启用的云盘并插入只读分享链接（确认前保留原附件）"),
        CARD_MAX_WIDTH,
        vec![setting_row(
            "pref-cloud-threshold",
            "自动上传阈值",
            Some("支持 Nextcloud / WebDAV / Amazon S3 / Dropbox"),
            h_flex()
                .items_center()
                .gap_2()
                .when(!has_usable_cloud, |el| {
                    el.child(status_badge("尚未配置可用云盘", BadgeTone::Muted, p))
                })
                .child(combo_button(
                    "cb-cloud-threshold",
                    threshold_label,
                    CLOUD_THRESHOLD_OPTIONS,
                    prefs.cloud_auto_upload_threshold_mb,
                    demo_mode,
                    move |val, _, cx| {
                        app_th.update(cx, |app, cx| {
                            app.mutate_preferences(cx, |prefs| {
                                prefs.cloud_auto_upload_threshold_mb = val;
                            });
                        });
                    },
                ))
                .into_any_element(),
            demo_mode,
            hl == Some("pref-cloud-threshold"),
            p,
        )],
        p,
    );

    let mut rows: Vec<AnyElement> = Vec::new();
    if prefs.cloud_accounts.is_empty() {
        rows.push(empty_state_row(
            IconName::Upload,
            "尚未添加云存储账号",
            Some("可在下方添加 Nextcloud / WebDAV / Amazon S3 / Dropbox 云盘账号以启用超大附件自动转存"),
            p,
        ));
    } else {
        for (idx, acc) in prefs.cloud_accounts.iter().enumerate() {
            let app_tog = app_entity.clone();
            let app_del = app_entity.clone();
            let id = acc.id;
            let is_editing = tab.editing_id == Some(id);
            if is_editing {
                let acc_for_test = acc.clone();
                let acc_for_save = acc.clone();
                let edit_is_dropbox = is_dropbox(&acc.provider);
                let spec = field_spec_for_provider(&acc.provider);
                let is_testing_edit =
                    tab.testing && tab.testing_target == Some(CloudTestTarget::Edit(id));
                let edit_reauthed = tab.edit_dropbox_refresh_token.is_some();
                let edit_auth_badge = if edit_reauthed {
                    status_badge(
                        format!(
                            "已重新授权 · {}",
                            tab.edit_dropbox_label.as_deref().unwrap_or("Dropbox")
                        ),
                        BadgeTone::Success,
                        p,
                    )
                } else {
                    status_badge("留空将保留当前已保存 OAuth 授权", BadgeTone::Muted, p)
                };
                rows.push(
                    v_flex()
                        .w_full()
                        .px_4()
                        .py_3p5()
                        .gap_3()
                        .bg(p.accent.opacity(0.06))
                        .child(h_flex().w_full().items_center().justify_between().child(
                            status_badge(
                                format!("正在编辑 · {}", acc.provider),
                                BadgeTone::Accent,
                                p,
                            ),
                        ))
                        .when(edit_is_dropbox, |form| {
                            form.child(
                                h_flex()
                                    .w_full()
                                    .gap_3()
                                    .items_start()
                                    .child(labeled_field(
                                        "账号名称",
                                        None,
                                        Input::new(&tab.edit_name_input)
                                            .cleanable(true)
                                            .into_any_element(),
                                        p,
                                    ))
                                    .child(labeled_field(
                                        spec.user_label,
                                        None,
                                        Input::new(&tab.edit_user_input)
                                            .cleanable(true)
                                            .into_any_element(),
                                        p,
                                    )),
                            )
                            .child(
                                h_flex()
                                    .w_full()
                                    .gap_3()
                                    .items_end()
                                    .child(labeled_field(
                                        spec.bucket_label,
                                        spec.bucket_hint,
                                        Input::new(&tab.edit_bucket_input)
                                            .cleanable(true)
                                            .into_any_element(),
                                        p,
                                    ))
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .gap_1p5()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(p.text)
                                                    .child(spec.secret_label),
                                            )
                                            .child(
                                                h_flex()
                                                    .items_center()
                                                    .gap_2()
                                                    .flex_wrap()
                                                    .child(
                                                        Button::new((
                                                            "cloud-edit-dropbox-auth",
                                                            idx,
                                                        ))
                                                        .outline()
                                                        .compact()
                                                        .disabled(
                                                            demo_mode
                                                                || tab.testing
                                                                || tab.dropbox_authorizing,
                                                        )
                                                        .icon(IconName::Globe)
                                                        .label(if tab.dropbox_authorizing {
                                                            "等待浏览器授权…"
                                                        } else {
                                                            "重新授权 Dropbox"
                                                        })
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.start_dropbox_oauth_for_edit(
                                                                    id, cx,
                                                                );
                                                            },
                                                        )),
                                                    )
                                                    .child(edit_auth_badge),
                                            ),
                                    ),
                            )
                        })
                        .when(!edit_is_dropbox, |form| {
                            form.child(
                                h_flex()
                                    .w_full()
                                    .gap_3()
                                    .items_start()
                                    .child(labeled_field(
                                        "账号名称",
                                        None,
                                        Input::new(&tab.edit_name_input)
                                            .cleanable(true)
                                            .into_any_element(),
                                        p,
                                    ))
                                    .child(labeled_field(
                                        spec.url_label,
                                        None,
                                        Input::new(&tab.edit_url_input)
                                            .cleanable(true)
                                            .into_any_element(),
                                        p,
                                    )),
                            )
                            .child(
                                h_flex()
                                    .w_full()
                                    .gap_3()
                                    .items_start()
                                    .child(labeled_field(
                                        spec.user_label,
                                        None,
                                        Input::new(&tab.edit_user_input)
                                            .cleanable(true)
                                            .into_any_element(),
                                        p,
                                    ))
                                    .child(labeled_field(
                                        spec.bucket_label,
                                        spec.bucket_hint,
                                        Input::new(&tab.edit_bucket_input)
                                            .cleanable(true)
                                            .into_any_element(),
                                        p,
                                    )),
                            )
                            .child(
                                h_flex().w_full().gap_3().items_start().child(labeled_field(
                                    spec.secret_label,
                                    spec.secret_edit_hint,
                                    Input::new(&tab.edit_password_input)
                                        .mask_toggle()
                                        .cleanable(true)
                                        .into_any_element(),
                                    p,
                                )),
                            )
                        })
                        .child(
                            h_flex()
                                .w_full()
                                .justify_end()
                                .gap_2()
                                .items_center()
                                .child(
                                    Button::new(("cloud-edit-test", idx))
                                        .outline()
                                        .compact()
                                        .disabled(
                                            demo_mode || tab.testing || tab.dropbox_authorizing,
                                        )
                                        .label(if is_testing_edit {
                                            "测试中…"
                                        } else {
                                            "测试连接"
                                        })
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.test_cloud_edit_connection(
                                                acc_for_test.clone(),
                                                window,
                                                cx,
                                            );
                                        })),
                                )
                                .child(
                                    Button::new(("cloud-edit-cancel", idx))
                                        .outline()
                                        .compact()
                                        .disabled(tab.testing || tab.dropbox_authorizing)
                                        .label("取消")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.cancel_edit_cloud_account(window, cx);
                                        })),
                                )
                                .child(
                                    Button::new(("cloud-edit-save", idx))
                                        .primary()
                                        .compact()
                                        .disabled(
                                            demo_mode || tab.testing || tab.dropbox_authorizing,
                                        )
                                        .icon(IconName::Check)
                                        .label("保存")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.save_edit_cloud_account(
                                                acc_for_save.clone(),
                                                window,
                                                cx,
                                            );
                                        })),
                                ),
                        )
                        .into_any_element(),
                );
                continue;
            }
            let sub = format_account_subtitle(acc);
            let status = tab.status.get(&id).cloned();
            let is_testing_account =
                tab.testing && tab.testing_target == Some(CloudTestTarget::Account(id));
            let is_pending_delete = tab.pending_delete_id == Some(id);
            let reveal_id = format!("cloud-del-confirm-{id}");
            let acc_for_test = acc.clone();
            let acc_for_edit = acc.clone();
            let acc_name_del = acc.name.clone();
            let win_del_cancel = cx.entity();
            let win_del_confirm = cx.entity();

            rows.push(
                v_flex()
                    .w_full()
                    .px_4()
                    .py_2p5()
                    .gap_2()
                    .when(is_pending_delete, |el| el.bg(p.danger.opacity(0.03)))
                    .child(
                        h_flex()
                            .w_full()
                            .gap_3()
                            .items_center()
                            .justify_between()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_1()
                                    .when(!acc.enabled, |el| el.opacity(0.6))
                                    .child(
                                        h_flex()
                                            .w_full()
                                            .min_w_0()
                                            .items_center()
                                            .gap_1p5()
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .truncate()
                                                    .text_sm()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(if acc.enabled {
                                                        p.text
                                                    } else {
                                                        p.text_muted
                                                    })
                                                    .child(SharedString::from(acc.name.clone())),
                                            )
                                            .child(status_badge(
                                                if acc.enabled {
                                                    "已启用"
                                                } else {
                                                    "已停用"
                                                },
                                                if acc.enabled {
                                                    BadgeTone::Success
                                                } else {
                                                    BadgeTone::Muted
                                                },
                                                p,
                                            ))
                                            .when(is_testing_account, |row| {
                                                row.child(status_badge(
                                                    "测试中…",
                                                    BadgeTone::Warning,
                                                    p,
                                                ))
                                            })
                                            .when_some(
                                                if is_testing_account {
                                                    None
                                                } else {
                                                    status.as_ref()
                                                },
                                                |row, (ok, _)| {
                                                    row.child(status_badge(
                                                        if *ok {
                                                            "已连接"
                                                        } else {
                                                            "连接异常"
                                                        },
                                                        if *ok {
                                                            BadgeTone::Accent
                                                        } else {
                                                            BadgeTone::Danger
                                                        },
                                                        p,
                                                    ))
                                                },
                                            ),
                                    )
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .text_xs()
                                            .text_color(p.text_muted)
                                            .child(SharedString::from(sub)),
                                    )
                                    .when_some(status, |row, (ok, msg)| {
                                        row.child(
                                            div()
                                                .min_w_0()
                                                .truncate()
                                                .text_xs()
                                                .text_color(if ok { p.accent } else { p.danger })
                                                .child(msg),
                                        )
                                    }),
                            )
                            .child(
                                v_flex()
                                    .flex_shrink_0()
                                    .items_end()
                                    .gap_1p5()
                                    .child(
                                        h_flex().items_center().gap_1p5().child(
                                            Button::new(("cloud-test", idx))
                                                .outline()
                                                .compact()
                                                .xsmall()
                                                .disabled(
                                                    demo_mode
                                                        || tab.testing
                                                        || tab.dropbox_authorizing,
                                                )
                                                .label(if is_testing_account {
                                                    "测试中…"
                                                } else {
                                                    "测试连接"
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.run_cloud_connection_test(
                                                        acc_for_test.clone(),
                                                        cx,
                                                    );
                                                })),
                                        ),
                                    )
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .gap_1p5()
                                            .child(
                                                Switch::new(("cloud-sw", idx))
                                                    .checked(acc.enabled)
                                                    .disabled(demo_mode)
                                                    .on_click(cx.listener(
                                                        move |_, checked, _, cx| {
                                                            let checked = *checked;
                                                            app_tog.update(cx, |app, cx| {
                                                                app.mutate_preferences(
                                                                    cx,
                                                                    |prefs| {
                                                                        if let Some(a) = prefs
                                                                            .cloud_accounts
                                                                            .iter_mut()
                                                                            .find(|x| x.id == id)
                                                                        {
                                                                            a.enabled = checked;
                                                                        }
                                                                    },
                                                                );
                                                            });
                                                        },
                                                    )),
                                            )
                                            .child(
                                                Button::new(("cloud-edit", idx))
                                                    .ghost()
                                                    .compact()
                                                    .xsmall()
                                                    .disabled(
                                                        demo_mode
                                                            || tab.testing
                                                            || tab.dropbox_authorizing,
                                                    )
                                                    .icon(IconName::Pencil)
                                                    .tooltip("编辑")
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.start_edit_cloud_account(
                                                                &acc_for_edit,
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                            )
                                            .child(
                                                Button::new(("cloud-del", idx))
                                                    .ghost()
                                                    .compact()
                                                    .xsmall()
                                                    .disabled(
                                                        demo_mode
                                                            || tab.testing
                                                            || tab.dropbox_authorizing,
                                                    )
                                                    .icon(IconName::Trash)
                                                    .tooltip("删除")
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            let tab = this
                                                                .ensure_cloud_storage_state(
                                                                    window, cx,
                                                                );
                                                            let next = if tab
                                                                .pending_delete_id
                                                                == Some(id)
                                                            {
                                                                None
                                                            } else {
                                                                Some(id)
                                                            };
                                                            tab.pending_delete_id = next;
                                                            if next.is_some() {
                                                                request_reveal_scroll(format!(
                                                                    "cloud-del-confirm-{id}"
                                                                ));
                                                            }
                                                            cx.notify();
                                                        },
                                                    )),
                                            ),
                                    ),
                            ),
                    )
                    .when(is_pending_delete, |el| {
                        let acc_name_for_msg = acc_name_del.clone();
                        let acc_name_for_fb = acc_name_del.clone();
                        el.child(
                            div()
                                .id(("cloud-del-confirm-anchor", id))
                                .w_full()
                                .anchor_scroll(take_reveal_scroll_anchor(&reveal_id))
                                .child(inline_confirm_bar(
                            "cloud-del-confirm",
                            format!(
                                "确定删除云盘「{}」？将同时清除已保存的系统凭据。",
                                acc_name_for_msg
                            ),
                            "确认删除",
                            move |_, cx| {
                                win_del_cancel.update(cx, |w, cx| {
                                    if let Some(tab) = w.tabs.cloud_storage.as_mut() {
                                        tab.pending_delete_id = None;
                                    }
                                    cx.notify();
                                });
                            },
                            move |_, cx| {
                                let save_err = app_del.update(cx, |app, cx| {
                                    app.try_mutate_preferences(cx, |prefs| {
                                        prefs.cloud_accounts.retain(|x| x.id != id);
                                    })
                                    .err()
                                });
                                win_del_confirm.update(cx, |w, cx| {
                                    let mut feedback = None;
                                    if let Some(tab) = w.tabs.cloud_storage.as_mut() {
                                        tab.pending_delete_id = None;
                                        if let Some(err) = save_err {
                                            feedback = Some((
                                                false,
                                                format!("删除云盘账号失败：{err}"),
                                            ));
                                        } else {
                                            if tab.editing_id == Some(id) {
                                                tab.editing_id = None;
                                                tab.edit_dropbox_refresh_token = None;
                                                tab.edit_dropbox_label = None;
                                            }
                                            tab.status.remove(&id);
                                            let secret_res = secrets::delete_cloud_secret(id);
                                            feedback = Some(match secret_res {
                                                Ok(()) => (
                                                    true,
                                                    format!(
                                                        "已删除云盘「{acc_name_for_fb}」并清除系统凭据"
                                                    ),
                                                ),
                                                Err(err) => (
                                                    false,
                                                    format!("已移除配置，但清理凭据失败：{err}"),
                                                ),
                                            });
                                        }
                                    }
                                    if let Some((ok, msg)) = feedback {
                                        w.push_feedback_toast("pref-cloud-storage", ok, msg, cx);
                                    }
                                    cx.notify();
                                });
                            },
                            p,
                        )))
                    })
                    .into_any_element(),
            );
        }
    }

    let (provider_lbl, provider_cur) = CLOUD_PROVIDERS
        .iter()
        .find(|(_, v)| *v == tab.provider)
        .copied()
        .unwrap_or(("Nextcloud", "Nextcloud"));
    let add_is_dropbox = is_dropbox(&tab.provider);
    let add_spec = field_spec_for_provider(&tab.provider);
    let form_disabled = demo_mode || tab.testing || tab.dropbox_authorizing;
    let is_testing_form = tab.testing && tab.testing_target == Some(CloudTestTarget::Form);
    let add_authed = tab.pending_dropbox_refresh_token.is_some();
    let add_auth_badge = if add_authed {
        status_badge(
            format!(
                "已授权 · {}",
                tab.pending_dropbox_label.as_deref().unwrap_or("Dropbox")
            ),
            BadgeTone::Success,
            p,
        )
    } else {
        status_badge("尚未授权", BadgeTone::Muted, p)
    };
    let win_cp = cx.entity();
    let app_add = app_entity.clone();
    let add_form = v_flex()
        .w_full()
        .px_4()
        .py_3p5()
        .gap_3()
        .child(
            h_flex()
                .w_full()
                .gap_3()
                .items_start()
                .child(labeled_field(
                    "服务提供商",
                    None,
                    combo_button(
                        "cb-cloud-provider",
                        provider_lbl,
                        CLOUD_PROVIDERS,
                        provider_cur,
                        demo_mode || tab.testing || tab.dropbox_authorizing,
                        move |val, window, cx| {
                            win_cp.update(cx, |w, cx| {
                                let next_provider = val.to_string();
                                if let Some(tab) = w.tabs.cloud_storage.as_mut() {
                                    tab.provider = next_provider.clone();
                                    tab.pending_dropbox_refresh_token = None;
                                    tab.pending_dropbox_label = None;
                                }
                                w.sync_cloud_add_placeholders(&next_provider, window, cx);
                                cx.notify();
                            });
                        },
                    ),
                    p,
                ))
                .child(labeled_field(
                    "账号名称",
                    None,
                    Input::new(&tab.name_input)
                        .cleanable(true)
                        .disabled(demo_mode)
                        .into_any_element(),
                    p,
                )),
        )
        .when(add_is_dropbox, |form| {
            form.child(
                h_flex()
                    .w_full()
                    .gap_3()
                    .items_start()
                    .child(labeled_field(
                        add_spec.user_label,
                        None,
                        Input::new(&tab.user_input)
                            .cleanable(true)
                            .disabled(demo_mode)
                            .into_any_element(),
                        p,
                    ))
                    .child(labeled_field(
                        add_spec.bucket_label,
                        add_spec.bucket_hint,
                        Input::new(&tab.bucket_input)
                            .cleanable(true)
                            .disabled(demo_mode)
                            .into_any_element(),
                        p,
                    )),
            )
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(p.text)
                                    .child(add_spec.secret_label),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.text_muted)
                                    .child("OAuth Refresh Token 仅存入系统凭据管理器"),
                            ),
                    )
                    .child(
                        h_flex().items_center().gap_2().child(add_auth_badge).child(
                            Button::new("cloud-dropbox-oauth-btn")
                                .outline()
                                .compact()
                                .disabled(form_disabled)
                                .icon(IconName::Globe)
                                .label(if tab.dropbox_authorizing {
                                    "等待浏览器授权…"
                                } else if add_authed {
                                    "重新授权 Dropbox"
                                } else {
                                    "通过浏览器授权 Dropbox"
                                })
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.start_dropbox_oauth_for_form(window, cx);
                                })),
                        ),
                    ),
            )
        })
        .when(!add_is_dropbox, |form| {
            form.child(
                v_flex()
                    .w_full()
                    .gap_3()
                    .child(
                        h_flex()
                            .w_full()
                            .gap_3()
                            .items_start()
                            .child(labeled_field(
                                add_spec.url_label,
                                None,
                                Input::new(&tab.url_input)
                                    .cleanable(true)
                                    .disabled(demo_mode)
                                    .into_any_element(),
                                p,
                            ))
                            .child(labeled_field(
                                add_spec.user_label,
                                None,
                                Input::new(&tab.user_input)
                                    .cleanable(true)
                                    .disabled(demo_mode)
                                    .into_any_element(),
                                p,
                            )),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .gap_3()
                            .items_start()
                            .child(labeled_field(
                                add_spec.bucket_label,
                                add_spec.bucket_hint,
                                Input::new(&tab.bucket_input)
                                    .cleanable(true)
                                    .disabled(demo_mode)
                                    .into_any_element(),
                                p,
                            ))
                            .child(labeled_field(
                                add_spec.secret_label,
                                add_spec.secret_add_hint,
                                Input::new(&tab.password_input)
                                    .mask_toggle()
                                    .cleanable(true)
                                    .disabled(demo_mode)
                                    .into_any_element(),
                                p,
                            )),
                    ),
            )
        })
        .child(
            h_flex()
                .w_full()
                .justify_end()
                .gap_2()
                .items_center()
                .child(
                    Button::new("cloud-form-test-btn")
                        .outline()
                        .compact()
                        .disabled(form_disabled)
                        .label(if is_testing_form {
                            "测试中…"
                        } else {
                            "测试连接"
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let tab = this.ensure_cloud_storage_state(window, cx);
                            let provider = tab.provider.clone();
                            let kind = CloudProviderKind::parse(&provider);
                            let is_dbx = kind == Some(CloudProviderKind::Dropbox);
                            let server_url = if is_dbx {
                                String::new()
                            } else {
                                tab.url_input.read(cx).value().trim().to_string()
                            };
                            let username = tab.user_input.read(cx).value().trim().to_string();
                            let bucket_or_path =
                                tab.bucket_input.read(cx).value().trim().to_string();
                            let password = if is_dbx {
                                tab.pending_dropbox_refresh_token
                                    .clone()
                                    .unwrap_or_default()
                            } else {
                                tab.password_input.read(cx).value().trim().to_string()
                            };
                            if is_dbx {
                                if username.is_empty() {
                                    this.push_feedback_toast(
                                        "pref-cloud-storage",
                                        false,
                                        "请先填写 Dropbox App Key",
                                        cx,
                                    );
                                    return;
                                }
                                if password.is_empty() {
                                    this.push_feedback_toast(
                                        "pref-cloud-storage",
                                        false,
                                        "请先点击通过浏览器授权 Dropbox",
                                        cx,
                                    );
                                    return;
                                }
                            } else {
                                if server_url.is_empty() || username.is_empty() {
                                    this.push_feedback_toast(
                                        "pref-cloud-storage",
                                        false,
                                        "请先填写服务器地址与用户名 / Access Key",
                                        cx,
                                    );
                                    return;
                                }
                                if kind == Some(CloudProviderKind::S3) && bucket_or_path.is_empty()
                                {
                                    this.push_feedback_toast(
                                        "pref-cloud-storage",
                                        false,
                                        "请先填写 S3 Bucket@Region/前缀",
                                        cx,
                                    );
                                    return;
                                }
                                if password.is_empty() {
                                    this.push_feedback_toast(
                                        "pref-cloud-storage",
                                        false,
                                        "请先填写密码 / 密钥",
                                        cx,
                                    );
                                    return;
                                }
                            }
                            this.test_cloud_form_connection(
                                CloudStorageAccount {
                                    id: 0,
                                    provider,
                                    name: "（未保存表单）".to_string(),
                                    server_url,
                                    username,
                                    bucket_or_path,
                                    enabled: false,
                                },
                                password,
                                cx,
                            );
                        })),
                )
                .child(
                    Button::new("cloud-add-btn")
                        .primary()
                        .compact()
                        .disabled(form_disabled)
                        .icon(IconName::Plus)
                        .label("添加云盘")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let tab = this.ensure_cloud_storage_state(window, cx);
                            if tab.testing || tab.dropbox_authorizing {
                                return;
                            }
                            let is_dbx = is_dropbox(&tab.provider);
                            let raw_name = tab.name_input.read(cx).value().to_string();
                            let raw_url = if is_dbx {
                                String::new()
                            } else {
                                tab.url_input.read(cx).value().to_string()
                            };
                            let raw_user = tab.user_input.read(cx).value().to_string();
                            let raw_bucket = tab.bucket_input.read(cx).value().to_string();
                            let raw_pwd = if is_dbx {
                                tab.pending_dropbox_refresh_token
                                    .clone()
                                    .unwrap_or_default()
                            } else {
                                tab.password_input.read(cx).value().to_string()
                            };
                            let (name, url, user, bucket, password) =
                                match validate_add_cloud_account(
                                    &tab.provider,
                                    &raw_name,
                                    &raw_url,
                                    &raw_user,
                                    &raw_bucket,
                                    &raw_pwd,
                                ) {
                                    Ok(v) => v,
                                    Err(msg) => {
                                        this.push_feedback_toast(
                                            "pref-cloud-storage",
                                            false,
                                            msg,
                                            cx,
                                        );
                                        return;
                                    }
                                };
                            let provider = tab.provider.clone();
                            let mut new_account = None;
                            let save_err = app_add.update(cx, |app, cx| {
                                app.try_mutate_preferences(cx, |prefs| {
                                    let next_id = prefs
                                        .cloud_accounts
                                        .iter()
                                        .map(|a| a.id)
                                        .max()
                                        .unwrap_or(0)
                                        + 1;
                                    let account = CloudStorageAccount {
                                        id: next_id,
                                        provider,
                                        name,
                                        server_url: url,
                                        username: user,
                                        bucket_or_path: bucket,
                                        enabled: true,
                                    };
                                    prefs.cloud_accounts.push(account.clone());
                                    new_account = Some(account);
                                })
                                .err()
                            });
                            if let Some(err) = save_err {
                                this.push_feedback_toast(
                                    "pref-cloud-storage",
                                    false,
                                    format!("添加云存储账号失败：{err}"),
                                    cx,
                                );
                                cx.notify();
                                return;
                            }
                            this.clear_cloud_form(window, cx);
                            this.push_feedback_toast(
                                "pref-cloud-storage",
                                true,
                                "已添加云存储账号配置",
                                cx,
                            );
                            if let Some(account) = new_account {
                                this.save_cloud_account_secret_and_test(account, password, cx);
                            }
                            cx.notify();
                        })),
                ),
        )
        .into_any_element();

    v_flex()
        .w_full()
        .gap_5()
        .child(policy_group)
        .child(setting_group("云存储账号", None, CARD_MAX_WIDTH, rows, p))
        .child(setting_group(
            "添加云存储账号",
            Some("支持 Nextcloud / WebDAV / Amazon S3 兼容对象存储 / Dropbox"),
            CARD_MAX_WIDTH,
            vec![add_form],
            p,
        ))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::{
        is_dropbox, validate_add_cloud_account, validate_edit_cloud_account,
        validate_edit_cloud_account_for_provider, CLOUD_PROVIDERS,
    };

    #[test]
    fn cloud_providers_list_exposes_all_four_without_unavailable_labels() {
        assert_eq!(CLOUD_PROVIDERS.len(), 4);
        for (label, value) in CLOUD_PROVIDERS {
            assert!(!label.contains("暂未开放"));
            assert!(!value.contains("暂未开放"));
        }
        assert!(is_dropbox("Dropbox"));
        assert!(!is_dropbox("Nextcloud"));
    }

    #[test]
    fn add_cloud_account_supports_nextcloud_webdav_s3_and_dropbox() {
        assert!(validate_add_cloud_account(
            "Nextcloud",
            "公司网盘",
            "https://cloud.example.com",
            "alice",
            "/Mail",
            ""
        )
        .is_err());
        assert!(validate_add_cloud_account(
            "Nextcloud",
            "公司网盘",
            "https://cloud.example.com",
            "   ",
            "/Mail",
            "secret"
        )
        .is_err());
        assert!(validate_add_cloud_account(
            "UnknownProvider",
            "Test",
            "https://example.com",
            "alice",
            "",
            "secret"
        )
        .is_err());

        let nc = validate_add_cloud_account(
            "Nextcloud",
            " 公司网盘 ",
            " https://cloud.example.com ",
            " alice ",
            " /Mail ",
            " app-pwd ",
        )
        .expect("valid nextcloud account");
        assert_eq!(
            nc,
            (
                "公司网盘".to_string(),
                "https://cloud.example.com".to_string(),
                "alice".to_string(),
                "/Mail".to_string(),
                "app-pwd".to_string(),
            )
        );

        let dav = validate_add_cloud_account(
            "WebDAV",
            " NAS WebDAV ",
            " https://dav.example.com ",
            " bob ",
            " /Mail|https://dl.example.com ",
            " dav-pwd ",
        )
        .expect("valid webdav account");
        assert_eq!(dav.0, "NAS WebDAV");
        assert_eq!(dav.3, "/Mail|https://dl.example.com");

        assert!(validate_add_cloud_account("WebDAV", "NAS", "", "bob", "", "dav-pwd").is_err());

        assert!(validate_add_cloud_account(
            "S3",
            "S3",
            "https://s3.example.com",
            "AKIAEXAMPLE",
            "   ",
            "secret"
        )
        .is_err());
        let s3 = validate_add_cloud_account(
            "S3",
            " MinIO ",
            " https://s3.example.com ",
            " AKIAEXAMPLE ",
            " my-bucket@us-east-1/mail ",
            " secret-key ",
        )
        .expect("valid s3 account");
        assert_eq!(s3.3, "my-bucket@us-east-1/mail");

        assert!(validate_add_cloud_account(
            "Dropbox",
            "个人 Dropbox",
            "",
            "dbx_app_key",
            "/Mail",
            ""
        )
        .is_err());
        let dbx = validate_add_cloud_account(
            "Dropbox",
            " 个人 Dropbox ",
            "https://ignored.example.com",
            " dbx_app_key ",
            " /Mail ",
            " refresh_tok_123 ",
        )
        .expect("valid dropbox account");
        assert_eq!(dbx.1, "");
        assert_eq!(dbx.2, "dbx_app_key");
        assert_eq!(dbx.4, "refresh_tok_123");
    }

    #[test]
    fn edit_cloud_account_blank_password_preserves_existing_secret() {
        let kept = validate_edit_cloud_account(
            " 公司网盘 ",
            " https://cloud.example.com ",
            " alice ",
            " /Mail ",
            "   ",
        )
        .expect("blank password should be allowed on edit");
        assert_eq!(kept.4, None);

        let replaced = validate_edit_cloud_account(
            "公司网盘",
            "https://cloud.example.com",
            "alice",
            "",
            "new-secret",
        )
        .expect("non-empty password should override");
        assert_eq!(replaced.4.as_deref(), Some("new-secret"));

        assert!(validate_edit_cloud_account(
            "公司网盘",
            "https://cloud.example.com",
            "",
            "",
            "new-secret"
        )
        .is_err());

        let dav_kept = validate_edit_cloud_account_for_provider(
            "WebDAV",
            "NAS",
            "https://dav.example.com",
            "bob",
            "",
            "",
        )
        .expect("webdav edit without new password");
        assert_eq!(dav_kept.4, None);

        assert!(validate_edit_cloud_account_for_provider(
            "S3",
            "S3",
            "https://s3.example.com",
            "AKIA",
            "",
            ""
        )
        .is_err());
        let s3_ok = validate_edit_cloud_account_for_provider(
            "S3",
            "S3",
            "https://s3.example.com",
            "AKIA",
            "my-bucket",
            "",
        )
        .expect("s3 edit with bucket");
        assert_eq!(s3_ok.4, None);

        let dbx_ok = validate_edit_cloud_account_for_provider(
            "Dropbox",
            "我的 Dropbox",
            "",
            "app_key_1",
            "/Mail",
            "",
        )
        .expect("dropbox edit allows blank url and blank token");
        assert_eq!(dbx_ok.1, "");
        assert_eq!(dbx_ok.4, None);
    }
}
