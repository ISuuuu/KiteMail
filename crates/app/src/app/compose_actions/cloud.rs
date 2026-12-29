use crate::app::*;

impl HylkiApp {
    // ---- WP-10-5：定时发送（Send Later） ----

    /// 定时发送下拉里的预设时间（今晚 / 明早 / 明天下午 / 周六 / 周一），
    /// 与 Snooze 共用同一份时间表（对齐原版 `src/ui/later.rs`）。
    pub(crate) fn compose_later_presets(&self) -> Vec<LaterPreset> {
        compose_schedule::later_presets()
    }

    /// 展开「自定义时间…」输入行，预填下一个整点。
    pub(crate) fn begin_custom_compose_schedule(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let at = (chrono::Local::now() + chrono::Duration::hours(1))
            .format("%Y-%m-%d %H:00")
            .to_string();
        self.compose_schedule_open = true;
        self.compose_schedule_error = None;
        self.compose_schedule_input
            .update(cx, |input, cx| input.set_value(at, window, cx));
        self.compose_schedule_input
            .focus_handle(cx)
            .focus(window, cx);
        cx.notify();
    }

    /// 确认手输的定时时间：解析成功后直接排入发件箱。
    pub(crate) fn confirm_custom_compose_schedule(&mut self, cx: &mut Context<Self>) {
        self.confirm_custom_compose_schedule_inner(None, cx);
    }

    pub(crate) fn confirm_custom_compose_schedule_with_window(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.confirm_custom_compose_schedule_inner(Some(window), cx);
    }

    fn confirm_custom_compose_schedule_inner(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let text = self.compose_schedule_input.read(cx).value().to_string();
        match compose_schedule::parse_schedule_input(&text, chrono::Local::now()) {
            Ok(at) => {
                self.compose_schedule_error = None;
                if let Some(win) = window {
                    self.send_compose_scheduled_with_window(at, win, cx);
                } else {
                    self.send_compose_scheduled(at, cx);
                }
            }
            Err(message) => {
                self.compose_schedule_error = Some(SharedString::from(message));
                if let Some(win) = window {
                    self.compose_schedule_input.focus_handle(cx).focus(win, cx);
                }
                cx.notify();
            }
        }
    }

    /// 收起自定义时间输入行（不影响已排期的邮件）。
    pub(crate) fn cancel_custom_compose_schedule(&mut self, cx: &mut Context<Self>) {
        self.compose_schedule_open = false;
        self.compose_schedule_error = None;
        cx.notify();
    }

    /// WP-10-5 拖拽上传附件：把拖进写信区的文件追加到附件列表。
    ///
    /// 目录直接忽略（拖一整个文件夹进来没有意义），同名/同路径的跳过，
    /// 避免重复拖入同一份文件把附件列表撑成一串重复项。
    pub(crate) fn attach_dropped_files(
        &mut self,
        paths: Vec<std::path::PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let total_paths = paths.len();
        let mut added: Vec<String> = Vec::new();
        let mut skipped_dirs = 0usize;
        for path in paths {
            if path.is_dir() {
                skipped_dirs += 1;
                continue;
            }
            let display = path.to_string_lossy().to_string();
            if display.is_empty() || self.compose_attachments.contains(&display) {
                continue;
            }
            self.compose_attachments.push(display.clone());
            added.push(display);
        }
        if !added.is_empty() {
            let msg = if skipped_dirs > 0 {
                format!(
                    "已添加 {} 个附件（已跳过 {skipped_dirs} 个文件夹）",
                    added.len()
                )
            } else {
                format!("已添加 {} 个附件", added.len())
            };
            self.push_compose_or_main_toast(
                "compose-attach-drop",
                ToastKind::Success,
                msg,
                None,
                cx,
            );
            self.schedule_draft_autosave(cx);
            self.maybe_prompt_cloud_upload(&added, cx);
            cx.notify();
        } else if total_paths > 0 && skipped_dirs == total_paths {
            self.push_compose_or_main_toast(
                "compose-attach-drop-dir",
                ToastKind::Warning,
                crate::i18n::tr(
                    "暂不支持直接拖入文件夹，请先压缩后再添加",
                    "Folders cannot be dropped directly. Please zip them first.",
                ),
                None,
                cx,
            );
            cx.notify();
        }
    }

    // ---- 审计第 18 项：超大附件转存云盘（Nextcloud / WebDAV / S3 / Dropbox）并插入分享链接 ----

    /// 读取云盘账号凭据：Dropbox 走 OAuth Refresh Token，其余走按地址与用户名绑定的系统凭据。
    pub(in crate::app) fn load_cloud_account_secret(
        account: &config::CloudStorageAccount,
    ) -> Result<Option<String>, String> {
        if kitemail_mail_core::cloud_storage::CloudProviderKind::parse(&account.provider)
            == Some(kitemail_mail_core::cloud_storage::CloudProviderKind::Dropbox)
        {
            secrets::load_cloud_oauth_refresh_token(account.id)
        } else {
            secrets::load_cloud_secret_bound(account.id, &account.server_url, &account.username)
        }
    }

    /// 当前可用的云盘账号：首个已启用且关键字段配置完整的云存储账号。
    pub(in crate::app) fn ready_cloud_account(&self) -> Option<config::CloudStorageAccount> {
        self.prefs
            .cloud_accounts
            .iter()
            .find(|a| {
                a.enabled && kitemail_mail_core::cloud_storage::is_cloud_account_configured(a)
            })
            .cloned()
    }

    /// 删除单个已挂载附件，并同步从云盘待确认队列移除对应路径。
    pub(crate) fn remove_compose_attachment(&mut self, idx: usize, cx: &mut Context<Self>) {
        if idx < self.compose_attachments.len() {
            let removed = self.compose_attachments.remove(idx);
            remove_attachment_from_cloud_prompt(&mut self.compose_cloud_prompt, &removed);
            // F-4：附件变化属于写信内容变更，重置自动保存定时器。
            self.schedule_draft_autosave(cx);
            cx.notify();
        }
    }

    /// 附件统一入口的超阈值判断：按当前全部普通附件的累计体积判断是否超过自动上传阈值，
    /// 且配置了可用的云盘账号（含本地凭据）时，只挂出确认横幅
    /// （中文说明将上传并替换为分享链接），用户确认前不改动任何附件；
    /// 若账号缺少本地凭据，则提示前往云存储设置补全后再上传，不弹确认横幅。
    pub(crate) fn maybe_prompt_cloud_upload(
        &mut self,
        added_paths: &[String],
        cx: &mut Context<Self>,
    ) {
        if added_paths.is_empty() || self.compose_attachments.is_empty() {
            return;
        }
        let Some(account) = self.ready_cloud_account() else {
            return;
        };
        let threshold_mb = self.prefs.cloud_auto_upload_threshold_mb;
        if threshold_mb == 0 {
            return;
        }
        let current_attachments = self.compose_attachments.clone();
        let existing_paths = self.compose_cloud_prompt.clone().unwrap_or_default();
        let generation = self.compose_session.compose_session_generation;
        cx.spawn(async move |this, cx| {
            let attachments_bg = current_attachments.clone();
            let account_bg = account.clone();
            let (size_by_path, secret_res) = cx
                .background_executor()
                .spawn(async move {
                    let mut size_by_path = std::collections::HashMap::new();
                    for p in existing_paths.iter().chain(attachments_bg.iter()) {
                        size_by_path
                            .entry(p.clone())
                            .or_insert_with(|| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0));
                    }
                    let secret_res = Self::load_cloud_account_secret(&account_bg);
                    (size_by_path, secret_res)
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                if app.compose_session.compose_session_generation != generation {
                    return;
                }
                let has_ready_account = app
                    .ready_cloud_account()
                    .is_some_and(|cur| cur.id == account.id);
                let cumulative_bytes =
                    cumulative_attachments_bytes(&app.compose_attachments, &size_by_path);
                if cloud_nextcloud::cloud_prompt_decision(
                    threshold_mb,
                    has_ready_account,
                    cumulative_bytes,
                ) == CloudPromptDecision::Prompt
                {
                    match secret_res {
                        Ok(Some(_)) => {
                            let live_attachments = app.compose_attachments.clone();
                            let prompt = app.compose_cloud_prompt.get_or_insert_with(Vec::new);
                            prompt.retain(|p| live_attachments.contains(p));
                            if let Some(full_total) = merge_cloud_prompt_paths_and_total(
                                prompt,
                                &live_attachments,
                                &size_by_path,
                            ) {
                                compose::seed_cloud_prompt_size_cache(prompt, full_total);
                            }
                            if prompt.is_empty() {
                                app.compose_cloud_prompt = None;
                            }
                            cx.notify();
                        }
                        Ok(None) => {
                            let is_dropbox =
                                kitemail_mail_core::cloud_storage::CloudProviderKind::parse(
                                    &account.provider,
                                ) == Some(
                                    kitemail_mail_core::cloud_storage::CloudProviderKind::Dropbox,
                                );
                            let msg = if is_dropbox {
                                format!(
                                    "云盘「{}」尚未完成 OAuth 授权，请前往「设置 → 云存储」完成授权后再上传",
                                    account.name
                                )
                            } else {
                                format!(
                                    "云盘「{}」尚未配置凭据，请前往「设置 → 云存储」补全凭据后再上传",
                                    account.name
                                )
                            };
                            app.push_compose_or_main_toast(
                                "compose-cloud-missing-secret",
                                ToastKind::Warning,
                                msg,
                                None,
                                cx,
                            );
                        }
                        Err(err) => {
                            app.push_compose_or_main_toast(
                                "compose-cloud-secret-error",
                                ToastKind::Warning,
                                format!("读取云盘「{}」凭据失败：{err}", account.name),
                                None,
                                cx,
                            );
                        }
                    }
                }
            });
        })
        .detach();
    }

    /// 用户确认：逐个把待上传附件转存云盘（后台线程），确认前原附件一律保留。
    pub(crate) fn confirm_cloud_upload(&mut self, cx: &mut Context<Self>) {
        let Some(paths) = self.compose_cloud_prompt.take() else {
            return;
        };
        let paths = intersect_cloud_prompt_with_attachments(paths, &self.compose_attachments);
        if paths.is_empty() {
            cx.notify();
            return;
        }
        let Some(account) = self.ready_cloud_account() else {
            cx.notify();
            return;
        };
        let generation = self.compose_session.compose_session_generation;
        self.compose_cloud_busy += paths.len();
        for path in paths {
            self.spawn_cloud_upload(account.clone(), path, generation, cx);
        }
        cx.notify();
    }

    /// 用户取消：保留全部原附件并撤下提示条。
    pub(crate) fn dismiss_cloud_upload(&mut self, cx: &mut Context<Self>) {
        if self.compose_cloud_prompt.take().is_some() {
            cx.notify();
        }
    }

    /// 后台上传单个附件；成功后把分享链接追加到草稿正文并移除对应普通附件。
    ///
    /// 失败、取消或草稿会话已切换时保留原附件；过期上传结果（代际号不匹配）
    /// 一律丢弃，不触碰当前写信内容。
    pub(in crate::app) fn spawn_cloud_upload(
        &mut self,
        account: config::CloudStorageAccount,
        path: String,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    let uploaded = Self::load_cloud_account_secret(&account)
                        .and_then(|secret| {
                            secret.ok_or_else(|| {
                                if kitemail_mail_core::cloud_storage::CloudProviderKind::parse(
                                    &account.provider,
                                ) == Some(
                                    kitemail_mail_core::cloud_storage::CloudProviderKind::Dropbox,
                                ) {
                                    "Dropbox 账号尚未完成 OAuth 授权，请到设置中重新授权"
                                        .to_string()
                                } else {
                                    "云账号尚未配置凭据，请到设置中补填".to_string()
                                }
                            })
                        })
                        .and_then(|secret| {
                            kitemail_mail_core::cloud_storage::upload_and_share_cloud_account(
                                &account,
                                &secret,
                                std::path::Path::new(&path),
                            )
                        });
                    (path, uploaded)
                })
                .await;
            let Ok(handle) = this.update(cx, |app, cx| {
                if !cloud_nextcloud::upload_result_is_stale(
                    generation,
                    app.compose_session.compose_session_generation,
                ) {
                    app.compose_cloud_busy = app.compose_cloud_busy.saturating_sub(1);
                    cx.notify();
                }
                app.compose_window.unwrap_or(app.window_handle)
            }) else {
                return;
            };
            let _ = handle.update(cx, |_, window, cx| {
                let _ = this.update(cx, |app, cx| {
                    let (path, result) = outcome;
                    // 草稿会话已切换：丢弃过期上传结果，不改动当前写信内容。
                    if cloud_nextcloud::upload_result_is_stale(
                        generation,
                        app.compose_session.compose_session_generation,
                    ) {
                        return;
                    }
                    match result {
                        Ok(share) => {
                            let before_len = app.compose_attachments.len();
                            app.compose_attachments.retain(|p| *p != path);
                            if app.compose_attachments.len() < before_len {
                                let line = cloud_nextcloud::compose_link_line(
                                    &share.file_name,
                                    &share.share_url,
                                    share.size_bytes,
                                );
                                let escaped_name = share
                                    .file_name
                                    .replace('&', "&amp;")
                                    .replace('<', "&lt;")
                                    .replace('>', "&gt;");
                                let escaped_url = share
                                    .share_url
                                    .replace('&', "&amp;")
                                    .replace('"', "&quot;")
                                    .replace('<', "&lt;")
                                    .replace('>', "&gt;");
                                let size_label =
                                    cloud_nextcloud::human_size(share.size_bytes);
                                let snippet_html = if share
                                    .share_url
                                    .starts_with("https://")
                                    || share.share_url.starts_with("http://")
                                {
                                    format!(
                                        "<p>📎 <a href=\"{escaped_url}\">{escaped_name}</a> ({size_label})</p>"
                                    )
                                } else {
                                    kitemail_mail_core::markup::plain_to_html(&line)
                                };
                                #[cfg(windows)]
                                if let Some((_, ref host)) = app.compose_editor_webview {
                                    if host.load_status().1
                                        == crate::webview_host::BodyView::Html
                                    {
                                        host.exec_editor_command(
                                            "insertHtmlAtCaret",
                                            &crate::webview_host::encode_js_string_literal(
                                                &snippet_html,
                                            ),
                                        );
                                    } else {
                                        let next = format!(
                                            "{}{snippet_html}",
                                            app.compose_session.compose_html
                                        );
                                        app.set_compose_html_content(next, false, window, cx);
                                    }
                                } else {
                                    let next = format!(
                                        "{}{snippet_html}",
                                        app.compose_session.compose_html
                                    );
                                    app.set_compose_html_content(next, false, window, cx);
                                }
                                #[cfg(not(windows))]
                                {
                                    let next = format!(
                                        "{}{snippet_html}",
                                        app.compose_session.compose_html
                                    );
                                    app.set_compose_html_content(next, false, window, cx);
                                }
                                app.schedule_draft_autosave(cx);
                                app.push_compose_or_main_toast(
                                    "cloud-upload-done",
                                    ToastKind::Success,
                                    format!("已上传 {} 并插入分享链接", share.file_name),
                                    None,
                                    cx,
                                );
                            }
                        }
                        Err(err) => {
                            // 上传失败：保留原附件，仅给出明确提示。
                            app.push_compose_or_main_toast(
                                "cloud-upload-fail",
                                ToastKind::Error,
                                format!("云盘上传失败，已保留原附件：{err}"),
                                None,
                                cx,
                            );
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }
}

/// 合并待上传云盘的附件列表，并按已有大小映射计算全部已挂载文件的总字节数；
/// 若存在未统计到的路径则返回 `None`（交由渲染缓存后台补算）。
pub(in crate::app) fn merge_cloud_prompt_paths_and_total(
    prompt: &mut Vec<String>,
    new_paths: &[String],
    size_by_path: &std::collections::HashMap<String, u64>,
) -> Option<u64> {
    for path in new_paths {
        if !prompt.iter().any(|existing| existing == path) {
            prompt.push(path.clone());
        }
    }
    let mut total = 0u64;
    for path in prompt.iter() {
        let bytes = size_by_path.get(path).copied()?;
        total = total.saturating_add(bytes);
    }
    Some(total)
}

/// 按当前全部普通附件累计计算字节数（不重复计入同一路径）。
pub(crate) fn cumulative_attachments_bytes(
    attachments: &[String],
    size_by_path: &std::collections::HashMap<String, u64>,
) -> u64 {
    let mut seen = HashSet::new();
    let mut total = 0u64;
    for path in attachments {
        if seen.insert(path.as_str()) {
            total = total.saturating_add(size_by_path.get(path).copied().unwrap_or(0));
        }
    }
    total
}

/// 将待上传云盘队列与当前保留的普通附件列表取交集，避免已删除附件仍被上传。
pub(crate) fn intersect_cloud_prompt_with_attachments(
    prompt_paths: Vec<String>,
    attachments: &[String],
) -> Vec<String> {
    prompt_paths
        .into_iter()
        .filter(|p| attachments.contains(p))
        .collect()
}

/// 删除单个附件时同步从云盘待确认队列移除对应路径（清空时置为 `None`）。
pub(crate) fn remove_attachment_from_cloud_prompt(
    prompt: &mut Option<Vec<String>>,
    removed_path: &str,
) {
    if let Some(paths) = prompt.as_mut() {
        paths.retain(|p| p != removed_path);
        if paths.is_empty() {
            *prompt = None;
        }
    }
}
