//! 邮件列表分页、排序筛选、文件夹操作与批量消息动作。

use super::*;

impl HylkiApp {
    pub(super) fn current_view_from_last(last: Option<&str>) -> Option<CurrentView> {
        match last? {
            "unified" => Some(CurrentView::UnifiedInbox),
            "unread" => Some(CurrentView::Unread),
            "starred" => Some(CurrentView::Starred),
            "sent" => Some(CurrentView::Sent),
            "drafts" => Some(CurrentView::Drafts),
            "archive" => Some(CurrentView::Archive),
            "junk" => Some(CurrentView::Junk),
            "trash" => Some(CurrentView::Trash),
            "snoozed" => Some(CurrentView::Snoozed),
            _ => None,
        }
    }

    pub(super) fn merge_loaded_page(&mut self, page: MailPage, cx: &mut Context<Self>) {
        if page.offset > 0 && page.offset == self.current_page.items.len() {
            let existing: HashSet<u32> = self.current_page.items.iter().map(|m| m.id).collect();
            for item in page.items {
                if !existing.contains(&item.id) {
                    self.current_page.items.push(item);
                }
            }
            self.current_page.total = page.total;
        } else {
            let prev_counts: HashMap<u32, u32> = self
                .current_page
                .items
                .iter()
                .map(|m| (m.id, m.thread_count))
                .collect();
            self.current_page = page;
            self.refresh_expanded_threads_after_reload(&prev_counts);
            // 若后台同步推回了默认首屏（如 100 条），而用户此前已向下滚动加载了更多条，
            // 则按当前 loaded_limit 补刷一次以保持已展开列表不回弹。
            if self.list_session.loaded_limit > self.prefs.page_size
                && self.current_page.items.len() < self.list_session.loaded_limit
                && self.current_page.items.len() < self.current_page.total
            {
                self.reload_current_page(cx);
            }
        }
        self.list_view_cache.invalidate();
        if should_auto_select_first_on_page_merge(
            self.selected_message.is_none(),
            self.main_view,
            self.right_mode,
        ) {
            if let Some(first) = self
                .current_page
                .items
                .iter()
                .find(|m| {
                    !self
                        .list_session
                        .pending_removal_ids
                        .contains(&(m.account_id, m.id))
                })
                .cloned()
            {
                // L-6：阅读器关闭或设为仅手动标已读时，首屏自动选中不立即标已读；
                // 延迟模式（"delay"）则调度 2 秒定时器。
                let can_mark = first.unread
                    && !self.app_locked
                    && self.reader_position != ReaderPosition::Hidden;
                let mark_now = can_mark && self.prefs.read_mark_mode == "shown";
                let mark_delay = can_mark && self.prefs.read_mark_mode == "delay";
                self.load_message_detail_for_reader(
                    first.account_id,
                    first.id,
                    first.uid,
                    mark_now,
                    &first.folder_path,
                    self.reader_session.read_mark_generation,
                    cx,
                );
                if mark_delay {
                    self.schedule_delayed_read_mark(
                        self.reader_session.read_mark_generation,
                        first.account_id,
                        first.id,
                        first.uid,
                        first.folder_path.clone(),
                        cx,
                    );
                }
            }
        }
    }

    pub(super) fn refresh_expanded_threads_after_reload(
        &mut self,
        prev_counts: &HashMap<u32, u32>,
    ) {
        self.expanded_threads.retain(|id| {
            self.current_page
                .items
                .iter()
                .any(|m| m.id == *id && m.thread_count > 1)
        });
        self.thread_children_cache.retain(|id, _| {
            self.current_page.items.iter().any(|m| {
                m.id == *id && m.thread_count > 1 && prev_counts.get(id) == Some(&m.thread_count)
            })
        });
        let to_refresh: Vec<(u32, u32, String)> = self
            .current_page
            .items
            .iter()
            .filter(|m| {
                m.thread_count > 1
                    && self.expanded_threads.contains(&m.id)
                    && !self.thread_children_cache.contains_key(&m.id)
            })
            .map(|m| (m.account_id, m.id, m.subject.clone()))
            .collect();
        for (account_id, msg_id, subject) in to_refresh {
            if self.demo_mode {
                let children = self.demo_store.list_thread_summaries(msg_id);
                self.thread_children_cache.insert(msg_id, children);
            } else if let Some(ref w) = self.worker {
                w.send(MailRequest::LoadThreadChildren {
                    account_id,
                    message_id: msg_id,
                    subject,
                });
            }
        }
    }

    pub(crate) fn reset_list_pagination(&mut self) {
        let next = self
            .list_session
            .next_page_request_id
            .wrapping_add(1)
            .max(1);
        self.list_session.next_page_request_id = next;
        self.list_session.page_request_generation = next;
        self.list_session.inflight_page_requests.clear();
        self.list_session.loaded_limit = self.prefs.page_size;
        self.loading_more_local = false;
        self.loading_more_remote = false;
        self.selected_message_ids.clear();
        self.selection_anchor_id = None;
        self.list_view_cache.invalidate();
        self.list_state.reset(0);
    }

    pub(crate) fn effective_list_query(&self) -> String {
        compose_effective_list_query(&self.search_query, self.active_tag_filter.as_deref())
    }

    pub(super) fn is_default_unfiltered_list_params(&self) -> bool {
        self.effective_list_query().trim().is_empty()
            && self.quick_filters == QuickFilterSet::default()
            && self.list_sort == MessageSort::DateNewest
    }

    pub(super) fn active_list_signature(&self) -> Option<ListQuerySignature> {
        if self.demo_mode {
            return None;
        }
        let query = self.effective_list_query();
        let cross_folder_search =
            !query.trim().is_empty() && self.search_scope == SearchScope::AllFolders;
        let view = if cross_folder_search {
            PageViewSignature::AllFoldersSearch {
                account_id: self.search_account_id,
            }
        } else {
            match self.current_view {
                CurrentView::UnifiedInbox => PageViewSignature::UnifiedInbox,
                CurrentView::AccountFolder => PageViewSignature::AccountFolder {
                    folder_id: self.selected_folder_id,
                },
                CurrentView::Drafts => return None,
                other => PageViewSignature::UnifiedView {
                    view: other.unified()?,
                },
            }
        };
        Some(ListQuerySignature {
            view,
            query,
            quick_filters: self.quick_filters,
            sort: self.list_sort,
        })
    }

    pub(super) fn resolve_page_response(
        &mut self,
        request_id: u64,
        matches_req_view: impl Fn(&PageViewSignature) -> bool,
        unsolicited_matches_current_view: bool,
        allow_unsolicited: bool,
    ) -> PageResponseDecision {
        let current_sig = self.active_list_signature();
        let default_unfiltered = self.is_default_unfiltered_list_params();
        let (decision, clear_loading_more) = classify_page_response(
            &mut self.list_session.inflight_page_requests,
            self.list_session.page_request_generation,
            current_sig.as_ref(),
            request_id,
            matches_req_view,
            unsolicited_matches_current_view,
            default_unfiltered,
            allow_unsolicited,
        );
        if clear_loading_more {
            self.loading_more_local = false;
        }
        decision
    }

    pub(crate) fn reload_current_page(&mut self, cx: &mut Context<Self>) {
        let limit = self.list_session.loaded_limit.max(self.prefs.page_size);
        let effective_query = self.effective_list_query();
        let cross_folder_search =
            !effective_query.trim().is_empty() && self.search_scope == SearchScope::AllFolders;
        if self.demo_mode {
            // 演示模式：支持跨文件夹搜索、多条件快捷筛选与 6 种排序。
            self.current_page = if cross_folder_search {
                self.demo_store.search_all_folders(
                    &effective_query,
                    self.quick_filters,
                    self.list_sort,
                    0,
                    limit,
                )
            } else {
                match self.current_view {
                    CurrentView::Unread => {
                        let retained: HashSet<u32> = self
                            .list_session
                            .unread_session_retained_ids
                            .keys()
                            .copied()
                            .collect();
                        let page = self.demo_store.list_unread_page_with_options_with_retained(
                            &effective_query,
                            self.quick_filters,
                            self.list_sort,
                            0,
                            limit,
                            &retained,
                        );
                        self.list_session.record_unread_retained(&page.items);
                        page
                    }
                    CurrentView::Starred => self.demo_store.list_starred_page_with_options(
                        &effective_query,
                        self.quick_filters,
                        self.list_sort,
                        0,
                        limit,
                    ),
                    other => {
                        let folder_id = match other {
                            CurrentView::UnifiedInbox | CurrentView::AccountFolder => {
                                self.selected_folder_id
                            }
                            CurrentView::Sent => DEMO_SENT_ID,
                            CurrentView::Drafts => DEMO_DRAFTS_ID,
                            CurrentView::Archive => DEMO_ARCHIVE_ID,
                            CurrentView::Unread
                            | CurrentView::Starred
                            | CurrentView::Junk
                            | CurrentView::Trash
                            | CurrentView::Snoozed => DEMO_INBOX_ID,
                        };
                        self.demo_store.list_messages_page_with_options(
                            folder_id,
                            &effective_query,
                            self.quick_filters,
                            self.list_sort,
                            0,
                            limit,
                        )
                    }
                }
            };
            cx.notify();
            return;
        }
        // 本地草稿视图：直接由渲染层从 `self.drafts` 合成，无需 worker 请求。
        if self.current_view == CurrentView::Drafts && !cross_folder_search {
            cx.notify();
            return;
        }
        self.send_page_request(0, limit);
    }

    pub(super) fn send_page_request(&mut self, offset: usize, limit: usize) {
        let Some(signature) = self.active_list_signature() else {
            return;
        };
        let quick_filters = self.quick_filters;
        let sort = self.list_sort;
        let effective_query = self.effective_list_query();
        let cross_folder_search =
            !effective_query.trim().is_empty() && self.search_scope == SearchScope::AllFolders;
        if let Some(ref w) = self.worker {
            let request_id = self
                .list_session
                .next_page_request_id
                .wrapping_add(1)
                .max(1);
            self.list_session.next_page_request_id = request_id;
            self.list_session.page_request_generation = request_id;
            if self.list_session.inflight_page_requests.len() >= 32 {
                let cutoff = request_id.saturating_sub(16);
                self.list_session
                    .inflight_page_requests
                    .retain(|id, _| *id >= cutoff);
            }
            self.list_session.inflight_page_requests.insert(
                request_id,
                PendingPageRequest {
                    request_id,
                    signature,
                    offset,
                },
            );
            if cross_folder_search {
                w.send(MailRequest::SearchAllFolders {
                    request_id,
                    query: effective_query,
                    account_id: self.search_account_id,
                    quick_filters,
                    sort,
                    offset,
                    limit,
                });
                return;
            }
            match self.current_view {
                CurrentView::UnifiedInbox => {
                    w.send(MailRequest::LoadUnifiedInbox {
                        request_id,
                        query: effective_query,
                        filter: MessageFilter::All,
                        quick_filters,
                        sort,
                        offset,
                        limit,
                    });
                }
                CurrentView::Unread
                | CurrentView::Starred
                | CurrentView::Sent
                | CurrentView::Archive
                | CurrentView::Junk
                | CurrentView::Trash
                | CurrentView::Snoozed => {
                    if let Some(view) = self.current_view.unified() {
                        let retained_ids = if view == kitemail_mail_core::UnifiedView::Unread {
                            self.list_session
                                .unread_session_retained_ids
                                .keys()
                                .copied()
                                .collect()
                        } else {
                            Vec::new()
                        };
                        w.send(MailRequest::LoadUnifiedView {
                            request_id,
                            view,
                            query: effective_query,
                            filter: MessageFilter::All,
                            quick_filters,
                            sort,
                            offset,
                            limit,
                            retained_ids,
                        });
                    }
                }
                CurrentView::AccountFolder => {
                    w.send(MailRequest::LoadMessagesPage {
                        request_id,
                        folder_id: self.selected_folder_id,
                        query: effective_query,
                        filter: MessageFilter::All,
                        quick_filters,
                        sort,
                        offset,
                        limit,
                    });
                }
                CurrentView::Drafts => {}
            }
        }
    }

    /// 关联 GPUI 主窗口 HWND 到系统托盘（用于隐藏/恢复主窗口）。
    pub(crate) fn select_unified_view(&mut self, view: CurrentView, cx: &mut Context<Self>) {
        // P3：浮层侧栏里点选统一视图即导航完成，收起浮层。
        self.close_sidebar_peek();
        // 路由切换时收起已卸载面板弹层并清理面板级遮挡源，同时清除智能文件夹激活状态。
        self.clear_unmounted_panel_occlusion();
        self.active_smart_folder_id = None;
        self.active_tag_filter = None;
        self.search_account_id = None;
        if self.search_query.trim().is_empty() {
            self.search_scope = SearchScope::ThisFolder;
        }
        self.current_view = view;
        // 视图切换后先解析该视图的有效排序（覆盖 → 默认），再重载列表。
        self.resolve_list_sort_for_current_view();
        self.reset_list_pagination();
        self.clear_selected_message();
        self.reader_session.pending_mark_thread_seen = None;
        self.expanded_threads.clear();
        self.thread_children_cache.clear();
        self.right_mode = RightPaneMode::Reader;
        self.main_view = MainContentView::Mail;
        if self.demo_mode {
            // 演示模式下统一视图映射到对应的演示文件夹。
            self.selected_folder_id = match view {
                CurrentView::UnifiedInbox
                | CurrentView::Unread
                | CurrentView::Starred
                | CurrentView::Junk
                | CurrentView::Trash
                | CurrentView::Snoozed => DEMO_INBOX_ID,
                CurrentView::Sent => DEMO_SENT_ID,
                CurrentView::Drafts => DEMO_DRAFTS_ID,
                CurrentView::Archive => DEMO_ARCHIVE_ID,
                CurrentView::AccountFolder => self.selected_folder_id,
            };
        }
        self.remember_last_location(None);
        self.reload_current_page(cx);
        if !self.demo_mode && !self.mail_dir_switching {
            if let Some(ref w) = self.worker {
                match view {
                    CurrentView::UnifiedInbox => {
                        w.send(MailRequest::SyncUnifiedView { view: None });
                    }
                    CurrentView::Sent
                    | CurrentView::Trash
                    | CurrentView::Junk
                    | CurrentView::Archive
                    | CurrentView::Unread => {
                        if let Some(unified) = view.unified() {
                            w.send(MailRequest::SyncUnifiedView {
                                view: Some(unified),
                            });
                        }
                    }
                    CurrentView::Drafts
                    | CurrentView::Starred
                    | CurrentView::Snoozed
                    | CurrentView::AccountFolder => {}
                }
            }
        }
        cx.notify();
    }

    fn finish_sidebar_filter_transition(&mut self, cx: &mut Context<Self>) {
        self.close_sidebar_peek();
        self.clear_unmounted_panel_occlusion();
        self.main_view = MainContentView::Mail;
        self.right_mode = RightPaneMode::Reader;
        self.current_view = CurrentView::UnifiedInbox;
        self.resolve_list_sort_for_current_view();
        self.reset_list_pagination();
        self.clear_selected_message();
        self.reader_session.pending_mark_thread_seen = None;
        self.expanded_threads.clear();
        self.thread_children_cache.clear();
        self.reload_current_page(cx);
        cx.notify();
    }

    /// WP-07 侧边栏快捷入口（筛选文件夹 / 智能文件夹 / 标签）：
    /// 写入搜索词并切到全部文件夹搜索，立即刷新列表。
    ///
    /// `smart_folder_id` / `account_id` 仅在点击智能文件夹时传入：
    /// 记录激活的文件夹 ID（侧栏选中态按 ID 比较）与绑定的账号作用域
    /// （跨文件夹搜索只覆盖该账号）；其他入口传 `None` 以清除残留状态。
    pub(crate) fn apply_sidebar_query_shortcut(
        &mut self,
        query: String,
        smart_folder_id: Option<u32>,
        account_id: Option<u32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.search_scope = SearchScope::AllFolders;
        self.search_query = query.clone();
        self.active_smart_folder_id = smart_folder_id;
        self.active_tag_filter = None;
        self.search_account_id = account_id;
        self.search_input
            .update(cx, |s, cx| s.set_value(query, window, cx));
        self.finish_sidebar_filter_transition(cx);
    }

    /// 取消当前激活的智能文件夹筛选，清空搜索词与绑定账号作用域并恢复收件箱视图。
    pub(crate) fn clear_smart_folder_filter(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.search_open = false;
        self.search_scope = if self.active_tag_filter.is_some() {
            SearchScope::AllFolders
        } else {
            SearchScope::ThisFolder
        };
        self.search_query = String::new();
        self.active_smart_folder_id = None;
        self.search_account_id = None;
        self.clear_server_search();
        self.search_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.finish_sidebar_filter_transition(cx);
    }

    /// 侧栏「标签」单选切换：点一下选中并跨文件夹按该标签过滤，再点一下取消选中。
    /// 不改写列表顶部搜索框文本，搜索框保持留给手动输入关键词使用。
    pub(crate) fn toggle_sidebar_tag_filter(&mut self, tag_name: String, cx: &mut Context<Self>) {
        self.close_sidebar_peek();
        self.clear_unmounted_panel_occlusion();
        self.main_view = MainContentView::Mail;
        self.right_mode = RightPaneMode::Reader;
        self.current_view = CurrentView::UnifiedInbox;
        if self.demo_mode {
            self.selected_folder_id = DEMO_INBOX_ID;
        }
        self.resolve_list_sort_for_current_view();
        self.active_smart_folder_id = None;
        self.search_account_id = None;
        self.active_tag_filter =
            next_active_tag_filter(self.active_tag_filter.as_deref(), &tag_name);
        if self.active_tag_filter.is_some() {
            self.search_scope = SearchScope::AllFolders;
        } else if self.search_query.trim().is_empty() {
            self.search_scope = SearchScope::ThisFolder;
        }
        self.reset_list_pagination();
        self.clear_selected_message();
        self.reader_session.pending_mark_thread_seen = None;
        self.expanded_threads.clear();
        self.thread_children_cache.clear();
        self.reload_current_page(cx);
        cx.notify();
    }

    /// 打开或切换智能文件夹：命中当前已激活智能文件夹时再次点击取消生效；
    /// 否则按已保存配置解析绑定账号作用域后进入其搜索视图。
    ///
    /// 绑定账号不存在或已停用时不回退为全部账号，而是弹 toast 提示用户重新绑定。
    pub(crate) fn open_smart_folder(
        &mut self,
        folder_id: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if next_active_smart_folder(self.active_smart_folder_id, folder_id).is_none() {
            self.clear_smart_folder_filter(window, cx);
            return;
        }
        let Some(sf) = self
            .prefs
            .smart_folders
            .iter()
            .find(|sf| sf.id == folder_id)
        else {
            return;
        };
        let name = sf.name.clone();
        let scope = resolve_smart_folder_account(&sf.account_email, &self.accounts);
        let account_id = match scope {
            SmartAccountScope::All => None,
            SmartAccountScope::Account(id) => Some(id),
            SmartAccountScope::Missing => {
                self.push_settings_or_main_toast(
                    format!("smart-folder-missing-account-{folder_id}"),
                    ToastKind::Warning,
                    format!("智能文件夹「{name}」绑定的账号不存在或已停用，请重新选择绑定账号"),
                    None,
                    cx,
                );
                return;
            }
        };
        self.apply_sidebar_query_shortcut(sf.query.clone(), Some(sf.id), account_id, window, cx);
    }

    /// 搜索输入框内容变化时同步智能文件夹作用域：
    /// 若激活的智能文件夹查询表达式已不再等于当前搜索词（用户手动编辑了搜索框），
    /// 则清除激活文件夹 ID 与绑定账号作用域，避免普通搜索沿用旧作用域。
    /// 智能文件夹点击路径 `set_value` 写入的就是该文件夹的 query，状态得以保留。
    pub(super) fn sync_smart_folder_scope_with_query(&mut self) {
        let Some(id) = self.active_smart_folder_id else {
            return;
        };
        let Some(sf) = self.prefs.smart_folders.iter().find(|sf| sf.id == id) else {
            self.active_smart_folder_id = None;
            self.search_account_id = None;
            return;
        };
        if sf.query.trim() != self.search_query.trim() {
            self.active_smart_folder_id = None;
            self.search_account_id = None;
        }
    }

    /// WP-07 侧边栏右键「新建子文件夹…」。
    pub(crate) fn begin_create_subfolder(
        &mut self,
        account_id: u32,
        parent_path: String,
        delimiter: char,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.folder_action_error = None;
        self.folder_action_busy = false;
        self.folder_action = Some(FolderActionPrompt::CreateSubfolder {
            account_id,
            parent_path,
            delimiter,
        });
        self.folder_action_input.update(cx, |s, cx| {
            s.set_value("", window, cx);
            s.focus(window, cx);
        });
        cx.notify();
    }

    /// WP-07 侧边栏右键「重命名…」。
    pub(crate) fn begin_rename_folder(
        &mut self,
        account_id: u32,
        folder_id: u32,
        old_path: String,
        current_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.folder_action_error = None;
        self.folder_action_busy = false;
        self.folder_action = Some(FolderActionPrompt::RenameFolder {
            account_id,
            folder_id,
            old_path,
            current_name: current_name.clone(),
        });
        self.folder_action_input.update(cx, |s, cx| {
            s.set_value(current_name, window, cx);
            s.focus(window, cx);
        });
        cx.notify();
    }

    /// WP-07 侧边栏右键「删除…」。
    pub(crate) fn begin_delete_folder(
        &mut self,
        account_id: u32,
        folder_id: u32,
        folder_path: String,
        folder_name: String,
        cx: &mut Context<Self>,
    ) {
        self.folder_action_error = None;
        self.folder_action_busy = false;
        self.folder_action = Some(FolderActionPrompt::DeleteFolder {
            account_id,
            folder_id,
            folder_path,
            folder_name,
        });
        cx.notify();
    }

    pub(crate) fn cancel_folder_action(&mut self, cx: &mut Context<Self>) {
        self.folder_action = None;
        self.folder_action_error = None;
        self.folder_action_busy = false;
        cx.notify();
    }

    pub(crate) fn confirm_folder_action(&mut self, cx: &mut Context<Self>) {
        let Some(action) = self.folder_action.clone() else {
            return;
        };
        if self.folder_action_busy {
            return;
        }
        let input_val = self.folder_action_input.read(cx).value().trim().to_string();
        match &action {
            FolderActionPrompt::CreateSubfolder { .. } if input_val.is_empty() => {
                self.folder_action_error = Some(SharedString::from("请输入新文件夹名称"));
                cx.notify();
                return;
            }
            FolderActionPrompt::RenameFolder { current_name, .. } if input_val.is_empty() => {
                self.folder_action_error = Some(SharedString::from("文件夹名称不能为空"));
                cx.notify();
                return;
            }
            FolderActionPrompt::RenameFolder { current_name, .. } if input_val == *current_name => {
                self.folder_action_error = Some(SharedString::from("新名称与当前名称相同"));
                cx.notify();
                return;
            }
            _ => {}
        }
        if self.demo_mode {
            self.folder_action = None;
            self.folder_action_error = None;
            self.push_toast(
                "demo-folder-op",
                ToastKind::Info,
                "演示模式下不支持修改服务器文件夹",
                None,
                cx,
            );
            return;
        }
        let Some(ref w) = self.worker else {
            self.folder_action_error = Some(SharedString::from("邮件后台线程不可用"));
            cx.notify();
            return;
        };
        let req = match action {
            FolderActionPrompt::CreateSubfolder {
                account_id,
                parent_path,
                delimiter,
            } => {
                let folder_path = if parent_path.is_empty() {
                    input_val
                } else {
                    format!("{parent_path}{delimiter}{input_val}")
                };
                MailRequest::CreateFolder {
                    account_id,
                    folder_path,
                }
            }
            FolderActionPrompt::RenameFolder {
                account_id,
                folder_id,
                old_path,
                ..
            } => MailRequest::RenameFolder {
                account_id,
                folder_id,
                old_path,
                new_name: input_val,
            },
            FolderActionPrompt::DeleteFolder {
                account_id,
                folder_id,
                folder_path,
                ..
            } => MailRequest::DeleteFolder {
                account_id,
                folder_id,
                folder_path,
            },
        };
        match w.send_checked(req) {
            Ok(()) => {
                self.folder_action_error = None;
                self.folder_action_busy = true;
            }
            Err(err) => {
                self.folder_action_error = Some(SharedString::from(err));
            }
        }
        cx.notify();
    }

    pub(crate) fn select_folder(
        &mut self,
        account_id: u32,
        folder_id: u32,
        folder_path: String,
        cx: &mut Context<Self>,
    ) {
        // P3：浮层侧栏里点选文件夹即导航完成，收起浮层。
        self.close_sidebar_peek();
        // 路由切换时收起已卸载面板弹层并清理面板级遮挡源，同时清除智能文件夹激活状态。
        self.clear_unmounted_panel_occlusion();
        self.active_smart_folder_id = None;
        self.active_tag_filter = None;
        self.search_account_id = None;
        if self.search_query.trim().is_empty() {
            self.search_scope = SearchScope::ThisFolder;
        }
        self.selected_folder_id = folder_id;
        self.current_view = CurrentView::AccountFolder;
        // 视图切换后先解析该视图的有效排序（覆盖 → 默认），再重载列表。
        self.resolve_list_sort_for_current_view();
        self.reset_list_pagination();
        self.clear_selected_message();
        self.reader_session.pending_mark_thread_seen = None;
        self.expanded_threads.clear();
        self.thread_children_cache.clear();
        self.right_mode = RightPaneMode::Reader;
        self.main_view = MainContentView::Mail;

        if self.demo_mode {
            self.current_page = self.demo_store.list_messages_page_with_options(
                folder_id,
                &self.search_query,
                self.quick_filters,
                self.list_sort,
                0,
                self.prefs.page_size,
            );
            let first_detail = self
                .current_page
                .items
                .first()
                .and_then(|m| self.demo_message_detail(m.id));
            if let Some(d) = first_detail {
                self.set_selected_message(d);
            } else {
                self.clear_selected_message();
            }
            cx.notify();
            return;
        }

        self.remember_last_location(Some(account_id));
        self.reload_current_page(cx);
        if let Some(ref w) = self.worker {
            w.send(MailRequest::SyncFolder {
                account_id,
                folder_id,
                folder_path,
                user_initiated: true,
            });
        }
        cx.notify();
    }

    /// 在后台线程打开只读缓存库读取单封邮件详情，避免捕获非 `Send` 的 `MailWorkerHandle`。
    pub(crate) fn current_list_collapses_threads(&self) -> bool {
        if self.demo_mode {
            return false;
        }
        if !self.effective_list_query().trim().is_empty()
            && self.search_scope == SearchScope::AllFolders
        {
            return false;
        }
        match self.current_view {
            CurrentView::UnifiedInbox => true,
            CurrentView::AccountFolder => self
                .folders_by_account
                .values()
                .flatten()
                .find(|f| f.id == self.selected_folder_id)
                .is_some_and(|f| is_inbox_folder(&f.name, &f.path)),
            CurrentView::Unread
            | CurrentView::Starred
            | CurrentView::Sent
            | CurrentView::Drafts
            | CurrentView::Archive
            | CurrentView::Junk
            | CurrentView::Trash
            | CurrentView::Snoozed => false,
        }
    }

    pub(crate) fn is_collapsed_thread_head(&self, message_id: u32) -> bool {
        self.current_list_collapses_threads()
            && !self.expanded_threads.contains(&message_id)
            && self
                .current_page
                .items
                .iter()
                .any(|m| m.id == message_id && m.thread_count > 1)
    }

    pub(super) fn mark_thread_same_folder_unread_seen(&mut self, detail: &MessageDetail) {
        for (tm_id, tm_uid, tm_folder_path) in collect_same_folder_unread_thread_targets(detail) {
            self.mark_message_seen_now(detail.account_id, tm_id, tm_uid, &tm_folder_path);
        }
    }

    pub(crate) fn find_list_summary(&self, message_id: u32) -> Option<&MessageSummary> {
        self.current_page
            .items
            .iter()
            .chain(self.server_search_results.iter())
            .chain(self.thread_children_cache.values().flatten())
            .find(|m| m.id == message_id)
    }

    pub(super) fn sync_local_seen_state(&mut self, message_id: u32, seen: bool) {
        if self
            .reader_session
            .popout_message_windows
            .contains_key(&message_id)
        {
            self.reader_session
                .popout_sync_patches
                .entry(message_id)
                .or_default()
                .unread = Some(!seen);
        }
        for item in &mut self.current_page.items {
            if item.id == message_id {
                item.unread = !seen;
            }
        }
        for children in self.thread_children_cache.values_mut() {
            for child in children {
                if child.id == message_id {
                    child.unread = !seen;
                }
            }
        }
        for item in &mut self.server_search_results {
            if item.id == message_id {
                item.unread = !seen;
            }
        }
        if let Some(sel_arc) = self.selected_message.as_mut() {
            if sel_arc.thread_messages.iter().any(|tm| tm.id == message_id) {
                let sel = Arc::make_mut(sel_arc);
                for tm in &mut sel.thread_messages {
                    if tm.id == message_id {
                        tm.unread = !seen;
                    }
                }
            }
        }
    }

    pub(super) fn sync_local_flagged_state(&mut self, message_id: u32, flagged: bool) {
        if self
            .reader_session
            .popout_message_windows
            .contains_key(&message_id)
        {
            self.reader_session
                .popout_sync_patches
                .entry(message_id)
                .or_default()
                .flagged = Some(flagged);
        }
        for item in &mut self.current_page.items {
            if item.id == message_id {
                item.flagged = flagged;
            }
        }
        for children in self.thread_children_cache.values_mut() {
            for child in children {
                if child.id == message_id {
                    child.flagged = flagged;
                }
            }
        }
        for item in &mut self.server_search_results {
            if item.id == message_id {
                item.flagged = flagged;
            }
        }
        if let Some(sel_arc) = self.selected_message.as_mut() {
            if sel_arc.id == message_id
                || sel_arc.thread_messages.iter().any(|tm| tm.id == message_id)
            {
                let sel = Arc::make_mut(sel_arc);
                if sel.id == message_id {
                    sel.flagged = flagged;
                }
                for tm in &mut sel.thread_messages {
                    if tm.id == message_id {
                        tm.flagged = flagged;
                    }
                }
            }
        }
    }

    pub(super) fn mark_message_seen_now(
        &mut self,
        account_id: u32,
        message_id: u32,
        uid: u32,
        folder_path: &str,
    ) {
        if !self.demo_mode {
            if let Some(ref w) = self.worker {
                w.send(MailRequest::SetSeen {
                    account_id,
                    folder_path: folder_path.to_string(),
                    message_id,
                    uid,
                    seen: true,
                });
            }
        }
        self.sync_local_seen_state(message_id, true);
    }

    pub(super) fn advance_selection_after_removal(
        &mut self,
        account_id: u32,
        message_id: u32,
        cx: &mut Context<Self>,
    ) {
        self.selected_message_ids.remove(&message_id);
        if self.selection_anchor_id == Some(message_id) {
            self.selection_anchor_id = None;
        }
        let was_displayed = self
            .selected_message
            .as_ref()
            .is_some_and(|m| m.account_id == account_id && m.id == message_id);
        if !was_displayed {
            return;
        }
        // 基于当前可见列表（含展开子邮件与服务端搜索结果）定位下一封，避免跳回顶部。
        let vm = crate::ui::message_list::ensure_view_model(self);
        let visible = collect_visible_message_rows(
            &vm.rows,
            &self.current_page.items,
            &self.server_search_results,
            &self.thread_children_cache,
            &self.list_session.pending_removal_ids,
        );
        let advance_to = find_next_visible_after_removal(
            &visible,
            account_id,
            message_id,
            &self.list_session.pending_removal_ids,
        );
        self.clear_selected_message();
        self.reader_session.selected_message_is_placeholder = false;
        // 先请求相邻邮件正文、后刷新列表：worker 按顺序处理，详情先回、页面后回，
        // 避免 merge_loaded_page 在 selected_message 仍为空时误选第一封。
        if let Some((row_ix, next)) = advance_to {
            self.kbd_cursor_message_id = Some(next.id);
            self.selection_anchor_id = Some(next.id);
            let target_row_ix = vm.message_row_map.get(&next.id).copied().unwrap_or(row_ix);
            self.list_state.scroll_to_reveal_item(target_row_ix);
            self.select_message(
                next.account_id,
                next.id,
                next.uid,
                next.unread,
                &next.folder_path,
                cx,
            );
        } else if self.kbd_cursor_message_id == Some(message_id) {
            self.kbd_cursor_message_id = None;
        }
    }

    pub(super) fn after_message_moved(
        &mut self,
        account_id: u32,
        message_id: u32,
        cx: &mut Context<Self>,
    ) {
        self.advance_selection_after_removal(account_id, message_id, cx);
        self.reload_current_page(cx);
    }

    /// 阅读态归档当前邮件（发 `MailRequest::ArchiveMessage`）。
    pub(crate) fn archive_selected(&mut self, cx: &mut Context<Self>) {
        let Some(detail) = self.selected_message.clone() else {
            return;
        };
        self.archive_message(detail.account_id, detail.id, cx);
    }

    /// 阅读态删除当前邮件（发 `MailRequest::DeleteMessage`）。
    pub(crate) fn delete_selected(&mut self, cx: &mut Context<Self>) {
        let Some(detail) = self.selected_message.clone() else {
            return;
        };
        self.delete_message(detail.account_id, detail.id, cx);
    }

    /// 阅读态标记当前邮件为垃圾邮件（发 `MailRequest::MarkSpam`）。
    pub(crate) fn mark_spam_selected(&mut self, cx: &mut Context<Self>) {
        let Some(detail) = self.selected_message.clone() else {
            return;
        };
        self.mark_spam_message(detail.account_id, detail.id, cx);
    }

    /// 归档指定邮件（右键菜单入口）。
    pub(crate) fn archive_message(
        &mut self,
        account_id: u32,
        message_id: u32,
        cx: &mut Context<Self>,
    ) {
        self.dispatch_optimistic_removal(
            account_id,
            message_id,
            "已归档",
            MailRequest::ArchiveMessage {
                account_id,
                message_id,
            },
            cx,
        );
    }

    /// 删除指定邮件（右键菜单入口）。
    pub(crate) fn delete_message(
        &mut self,
        account_id: u32,
        message_id: u32,
        cx: &mut Context<Self>,
    ) {
        self.dispatch_optimistic_removal(
            account_id,
            message_id,
            "已删除",
            MailRequest::DeleteMessage {
                account_id,
                message_id,
            },
            cx,
        );
    }

    /// 标记指定邮件为垃圾邮件（移动到账号 Junk / Spam 文件夹）。
    pub(crate) fn mark_spam_message(
        &mut self,
        account_id: u32,
        message_id: u32,
        cx: &mut Context<Self>,
    ) {
        self.dispatch_optimistic_removal(
            account_id,
            message_id,
            "已标记为垃圾邮件",
            MailRequest::MarkSpam {
                account_id,
                message_id,
            },
            cx,
        );
    }

    /// 移动指定邮件到目标文件夹（顶栏下拉菜单 / 右键子菜单入口）。
    pub(crate) fn move_message(
        &mut self,
        account_id: u32,
        message_id: u32,
        target_folder_path: String,
        cx: &mut Context<Self>,
    ) {
        self.dispatch_optimistic_removal(
            account_id,
            message_id,
            "已移动",
            MailRequest::MoveMessage {
                account_id,
                message_id,
                target_folder_path,
            },
            cx,
        );
    }

    fn dispatch_optimistic_removal(
        &mut self,
        account_id: u32,
        message_id: u32,
        undo_label: &str,
        request: MailRequest,
        cx: &mut Context<Self>,
    ) {
        if self.demo_mode
            || self
                .list_session
                .pending_removal_ids
                .contains(&(account_id, message_id))
        {
            return;
        }
        if self.worker.is_none() {
            return;
        }
        self.advance_selection_after_removal(account_id, message_id, cx);
        self.list_session
            .pending_removal_ids
            .insert((account_id, message_id));
        if let Some(pending) = self.capture_undo_record(account_id, message_id, undo_label) {
            self.list_session
                .pending_undos
                .insert((account_id, message_id), pending);
        }
        self.list_view_cache.invalidate();
        if let Some(ref w) = self.worker {
            w.send(request);
        }
        cx.notify();
    }

    // ---- B-2 行菜单挂起动作 / F-3 撤销 / .eml 导出 ----

    /// F-3：请求发出前从当前列表捕获撤销前半段信息（原文件夹路径；定位信息由成功回执补全）。
    pub(super) fn capture_undo_record(
        &self,
        account_id: u32,
        message_id: u32,
        action_label: &str,
    ) -> Option<PendingUndo> {
        let msg = self
            .find_list_summary(message_id)
            .filter(|m| m.account_id == account_id)?;
        Some(PendingUndo {
            account_id,
            message_id: msg.id,
            original_folder_path: msg.folder_path.clone(),
            action_label: SharedString::from(action_label.to_string()),
            at: Instant::now(),
        })
    }

    /// F-3：写入可撤销记录并弹出 15 秒带撤销按钮的 Toast（新记录覆盖旧记录）。
    pub(super) fn set_last_move_undo(&mut self, record: UndoRecord, cx: &mut Context<Self>) {
        let at = record.at;
        let label = record.action_label.clone();
        self.list_session.last_move_undo = Some(record);
        self.push_toast_with_duration(
            "last-move-undo",
            ToastKind::Info,
            format!("{label}邮件"),
            Some(ToastAction {
                label: "撤销 (Ctrl+Z)".into(),
                primary: true,
                kind: ToastActionKind::UndoLastMove,
            }),
            MOVE_UNDO_TOAST_DURATION,
            cx,
        );
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_secs(UNDO_TTL_SECS))
                .await;
            let _ = this.update(cx, |app, cx| {
                if app
                    .list_session
                    .last_move_undo
                    .as_ref()
                    .is_some_and(|r| r.at == at)
                {
                    app.list_session.last_move_undo = None;
                    app.toast_hub.toasts.dismiss_by_key("last-move-undo");
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// F-3：撤销最近一次移动 / 删除 / 归档——邮件已不在本地缓存，走专用
    /// `UndoMessageMove`（服务端按 Message-ID 定位后移回原文件夹），不再记录新的撤销。
    pub(crate) fn undo_last_move(&mut self, cx: &mut Context<Self>) {
        let Some(record) = self.list_session.last_move_undo.take() else {
            return;
        };
        self.toast_hub.toasts.dismiss_by_key("last-move-undo");
        if self.worker.is_some() {
            self.push_toast(
                "undo-move-progress",
                ToastKind::Info,
                format!("正在撤销{}，移回原文件夹...", record.action_label),
                None,
                cx,
            );
            if let Some(ref w) = self.worker {
                w.send(MailRequest::UndoMessageMove {
                    account_id: record.account_id,
                    message_id: record.message_id,
                    rfc_message_id: record.rfc_message_id,
                    current_folder_path: record.current_folder_path,
                    original_folder_path: record.original_folder_path,
                });
            }
        }
        cx.notify();
    }

    /// B-2：列表行菜单的回复 / 复制正文 / 查看原文入口。
    ///
    /// 详情已就绪（demo 或当前选中）时立即执行；否则挂起动作并按需加载正文。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn begin_row_action(
        &mut self,
        action: PendingRowAction,
        account_id: u32,
        message_id: u32,
        uid: u32,
        unread: bool,
        folder_path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.demo_mode {
            if let Some(detail) = self.demo_message_detail(message_id) {
                self.right_mode = RightPaneMode::Reader;
                // 查看原文 / 回复针对当前显示的邮件：先切换选中再执行动作。
                self.set_selected_message(detail.clone());
                self.run_row_action(action, &detail, window, cx);
            }
            cx.notify();
            return;
        }
        if self
            .selected_message
            .as_ref()
            .is_some_and(|d| d.id == message_id)
        {
            if let Some(detail) = self.selected_message.clone() {
                self.run_row_action(action, &detail, window, cx);
            }
            cx.notify();
            return;
        }
        self.right_mode = RightPaneMode::Reader;
        self.list_session.pending_row_action = Some((message_id, action));
        self.request_message_detail(account_id, message_id, uid, unread, folder_path);
        cx.notify();
    }

    /// 执行已就绪的行菜单动作（B-2）。
    pub(super) fn run_row_action(
        &mut self,
        action: PendingRowAction,
        detail: &MessageDetail,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            PendingRowAction::Reply => {
                self.start_reply(detail, window, cx);
            }
            PendingRowAction::ReplyAll => {
                self.start_reply_all(detail, window, cx);
            }
            PendingRowAction::Forward => {
                self.start_forward(detail, window, cx);
            }
            PendingRowAction::EditAsNew => self.start_edit_as_new(detail, window, cx),
            PendingRowAction::CopyBody => {
                let text = detail.body_text.clone();
                self.copy_text_to_clipboard(text, cx);
            }
            PendingRowAction::ViewSource => {
                self.reader_session.raw_source_message_ids.insert(detail.id);
                self.reader_session
                    .collapsed_thread_cards
                    .remove(&detail.id);
                cx.notify();
            }
        }
    }

    /// 正文加载完成后执行挂起的行菜单动作（MessageBodyLoaded 回调入口）。
    pub(super) fn finish_pending_row_action(
        &mut self,
        detail: &MessageDetail,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((msg_id, action)) = self.list_session.pending_row_action.take() else {
            return;
        };
        if msg_id != detail.id {
            // 回执与挂起动作不匹配（用户切换了目标）：放回等待对应正文。
            self.list_session.pending_row_action = Some((msg_id, action));
            return;
        }
        self.run_row_action(action, detail, window, cx);
    }

    /// B-2：请求导出 .eml——真实账号异步抓取原文（导出中…），演示模式直接合成。
    pub(crate) fn inbox_folder_path(&self, account_id: u32) -> Option<String> {
        self.folders_by_account
            .get(&account_id)?
            .iter()
            .find(|f| {
                f.path.eq_ignore_ascii_case("INBOX")
                    || f.name.eq_ignore_ascii_case("INBOX")
                    || f.name == "收件箱"
            })
            .map(|f| f.path.clone())
    }

    /// 判定指定文件夹是否为回收站 / 垃圾邮件文件夹（B-2 菜单语义切换）。
    pub(crate) fn folder_is_trash_or_junk(&self, account_id: u32, folder_id: u32) -> bool {
        self.folders_by_account
            .get(&account_id)
            .and_then(|list| list.iter().find(|f| f.id == folder_id))
            .is_some_and(|f| is_trash_or_junk_folder(&f.name, &f.path))
    }

    /// B-6：当前列表视图是否显示收件人（统一已发送 / 草稿视图 / 账号 Sent 文件夹）。
    pub(crate) fn list_view_shows_recipients(&self) -> bool {
        if let Some(key) = self.list_view_key() {
            if let Some(&recipients) = self.prefs.list_view_recipients.get(&key) {
                return recipients;
            }
        }
        self.list_view_recipients_default()
    }

    /// 显示对象的视图默认值（不含弹层覆盖；对齐 Linux `names_recipients_by_default`）。
    pub(super) fn list_view_recipients_default(&self) -> bool {
        match self.current_view {
            CurrentView::Sent | CurrentView::Drafts => true,
            CurrentView::AccountFolder => self
                .folders_by_account
                .values()
                .flatten()
                .find(|f| f.id == self.selected_folder_id)
                .is_some_and(|f| is_sent_folder(&f.name, &f.path)),
            CurrentView::UnifiedInbox
            | CurrentView::Unread
            | CurrentView::Starred
            | CurrentView::Archive
            | CurrentView::Junk
            | CurrentView::Trash
            | CurrentView::Snoozed => false,
        }
    }

    /// 弹层「发件人 / 收件人」切换：与视图默认相同则移除覆盖
    /// （对齐 Linux `keep_names`，Sent 文件夹日后改回默认时仍显示收件人）。
    pub(crate) fn set_list_show_recipients(&mut self, recipients: bool, cx: &mut Context<Self>) {
        if let Some(key) = self.list_view_key() {
            let default = self.list_view_recipients_default();
            self.mutate_preferences(cx, |prefs| {
                if recipients == default {
                    prefs.list_view_recipients.remove(&key);
                } else {
                    prefs.list_view_recipients.insert(key.clone(), recipients);
                }
            });
        }
        cx.notify();
    }

    // ---- 多选与批量操作 ----

    /// 按跨源顺序解析当前多选邮件摘要（覆盖当前分页、服务端搜索结果、已展开会话子邮件，按 ID 去重）。
    pub(crate) fn selected_target_summaries(&self) -> Vec<MessageSummary> {
        collect_selected_target_summaries(
            &self.selected_message_ids,
            &self.current_page.items,
            &self.server_search_results,
            &self.thread_children_cache,
        )
    }

    /// Ctrl+点击切换某封邮件的多选状态，并更新范围选择锚点。
    pub(crate) fn toggle_message_selection(&mut self, message_id: u32, cx: &mut Context<Self>) {
        if self.selected_message_ids.is_empty() {
            if let Some(sel) = self.selected_message.as_ref() {
                if sel.id != message_id {
                    self.selected_message_ids.insert(sel.id);
                }
            }
        }
        if !self.selected_message_ids.remove(&message_id) {
            self.selected_message_ids.insert(message_id);
        }
        self.selection_anchor_id = Some(message_id);
        cx.notify();
    }

    /// Shift+点击基于当前可见行范围进行多选（`additive` 为 true 时保留现有选中并追加）。
    pub(crate) fn select_message_range(
        &mut self,
        target_id: u32,
        additive: bool,
        cx: &mut Context<Self>,
    ) {
        let visible_ids =
            crate::ui::message_list::visible_message_ids_from_model(&self.list_view_cache.model);
        let anchor = self
            .selection_anchor_id
            .or_else(|| self.selected_message.as_ref().map(|m| m.id));
        let (next_ids, next_anchor) = crate::ui::message_list::compute_shift_range_selection(
            &visible_ids,
            anchor,
            target_id,
            additive,
            &self.selected_message_ids,
        );
        self.selected_message_ids = next_ids;
        self.selection_anchor_id = Some(next_anchor);
        cx.notify();
    }

    /// Ctrl+A 全选当前可见邮件列表中的所有邮件（草稿视图忽略）。
    pub(crate) fn select_all_visible_messages(&mut self, cx: &mut Context<Self>) {
        if self.current_view == CurrentView::Drafts {
            return;
        }
        let visible_ids =
            crate::ui::message_list::visible_message_ids_from_model(&self.list_view_cache.model);
        if visible_ids.is_empty() {
            return;
        }
        self.selected_message_ids = visible_ids.iter().copied().collect();
        if self
            .selection_anchor_id
            .is_none_or(|anchor| !self.selected_message_ids.contains(&anchor))
        {
            self.selection_anchor_id = visible_ids.first().copied();
        }
        cx.notify();
    }

    /// 取消当前多选。
    pub(crate) fn clear_message_selection(&mut self, cx: &mut Context<Self>) {
        self.selected_message_ids.clear();
        self.selection_anchor_id = None;
        cx.notify();
    }

    fn apply_batch_seen(
        &mut self,
        targets: Vec<MessageSummary>,
        seen: bool,
        cx: &mut Context<Self>,
    ) {
        if targets.is_empty() {
            return;
        }
        for msg in &targets {
            self.sync_local_seen_state(msg.id, seen);
            if !self.demo_mode {
                if let Some(ref w) = self.worker {
                    w.send(MailRequest::SetSeen {
                        account_id: msg.account_id,
                        folder_path: msg.folder_path.clone(),
                        message_id: msg.id,
                        uid: msg.uid,
                        seen,
                    });
                }
                if seen && self.is_collapsed_thread_head(msg.id) {
                    let msg_id = msg.id;
                    self.spawn_cached_detail_lookup(msg_id, cx, move |app, res, cx| {
                        if let Some((cached_meta, _)) = res {
                            app.mark_thread_same_folder_unread_seen(&cached_meta);
                            cx.notify();
                        }
                    });
                }
            }
        }
        self.push_toast(
            "batch-mark-read",
            ToastKind::Success,
            if seen {
                format!("已将 {} 封邮件标为已读", targets.len())
            } else {
                format!("已将 {} 封邮件标为未读", targets.len())
            },
            None,
            cx,
        );
        self.selected_message_ids.clear();
        self.selection_anchor_id = None;
        cx.notify();
    }

    /// 批量将当前多选邮件标为已读。
    pub(crate) fn batch_mark_read(&mut self, cx: &mut Context<Self>) {
        let targets = self.selected_target_summaries();
        self.apply_batch_seen(targets, true, cx);
    }

    /// 批量切换当前多选邮件的已读/未读状态（若存在未读则全部标为已读，否则全部标为未读）。
    pub(crate) fn batch_toggle_read(&mut self, cx: &mut Context<Self>) {
        let targets = self.selected_target_summaries();
        if targets.is_empty() {
            return;
        }
        let next_seen = targets.iter().any(|m| m.unread);
        self.apply_batch_seen(targets, next_seen, cx);
    }

    /// 批量按指定状态设置已读/未读（供右键菜单调用）。
    pub(crate) fn batch_set_seen(&mut self, seen: bool, cx: &mut Context<Self>) {
        let targets = self.selected_target_summaries();
        self.apply_batch_seen(targets, seen, cx);
    }

    fn apply_batch_flagged(
        &mut self,
        targets: Vec<MessageSummary>,
        next_flagged: bool,
        cx: &mut Context<Self>,
    ) {
        if targets.is_empty() {
            return;
        }
        for msg in &targets {
            self.sync_local_flagged_state(msg.id, next_flagged);
            if !self.demo_mode {
                if let Some(ref w) = self.worker {
                    w.send(MailRequest::SetFlagged {
                        account_id: msg.account_id,
                        folder_path: msg.folder_path.clone(),
                        message_id: msg.id,
                        uid: msg.uid,
                        flagged: next_flagged,
                    });
                }
            }
        }
        self.push_toast(
            "batch-flagged",
            ToastKind::Success,
            if next_flagged {
                format!("已为 {} 封邮件加星标", targets.len())
            } else {
                format!("已取消 {} 封邮件的星标", targets.len())
            },
            None,
            cx,
        );
        self.selected_message_ids.clear();
        self.selection_anchor_id = None;
        cx.notify();
    }

    /// 批量加星标（若全部已加星则批量取消星标）。
    pub(crate) fn batch_toggle_flagged(&mut self, cx: &mut Context<Self>) {
        let targets = self.selected_target_summaries();
        if targets.is_empty() {
            return;
        }
        let next_flagged = !targets.iter().all(|m| m.flagged);
        self.apply_batch_flagged(targets, next_flagged, cx);
    }

    /// 批量按指定状态设置星标（供右键菜单调用）。
    pub(crate) fn batch_set_flagged(&mut self, flagged: bool, cx: &mut Context<Self>) {
        let targets = self.selected_target_summaries();
        self.apply_batch_flagged(targets, flagged, cx);
    }

    /// 批量归档当前多选邮件（按 `(account_id, message_id)` 独立记录撤销槽并乐观隐藏）。
    pub(crate) fn batch_archive(&mut self, cx: &mut Context<Self>) {
        self.dispatch_batch_optimistic_removal(
            "batch-archive",
            "已归档",
            "正在批量归档",
            |msg| MailRequest::ArchiveMessage {
                account_id: msg.account_id,
                message_id: msg.id,
            },
            cx,
        );
    }

    /// 批量删除当前多选邮件（按 `(account_id, message_id)` 独立记录撤销槽并乐观隐藏）。
    pub(crate) fn batch_delete(&mut self, cx: &mut Context<Self>) {
        self.dispatch_batch_optimistic_removal(
            "batch-delete",
            "已删除",
            "正在批量删除",
            |msg| MailRequest::DeleteMessage {
                account_id: msg.account_id,
                message_id: msg.id,
            },
            cx,
        );
    }

    /// 批量标记当前多选邮件为垃圾邮件。
    pub(crate) fn batch_mark_spam(&mut self, cx: &mut Context<Self>) {
        self.dispatch_batch_optimistic_removal(
            "batch-spam",
            "已标记为垃圾邮件",
            "正在批量标记",
            |msg| MailRequest::MarkSpam {
                account_id: msg.account_id,
                message_id: msg.id,
            },
            cx,
        );
    }

    /// 批量移动当前多选邮件到目标文件夹。
    pub(crate) fn batch_move(&mut self, target_folder_path: String, cx: &mut Context<Self>) {
        self.dispatch_batch_optimistic_removal(
            "batch-move",
            "已移动",
            "正在批量移动",
            |msg| MailRequest::MoveMessage {
                account_id: msg.account_id,
                message_id: msg.id,
                target_folder_path: target_folder_path.clone(),
            },
            cx,
        );
    }

    fn dispatch_batch_optimistic_removal(
        &mut self,
        toast_id: &'static str,
        undo_label: &str,
        toast_verb: &str,
        make_request: impl Fn(&MessageSummary) -> MailRequest,
        cx: &mut Context<Self>,
    ) {
        if self.demo_mode || self.worker.is_none() {
            return;
        }
        let targets: Vec<MessageSummary> = self
            .selected_target_summaries()
            .into_iter()
            .filter(|m| {
                !self
                    .list_session
                    .pending_removal_ids
                    .contains(&(m.account_id, m.id))
            })
            .collect();
        if targets.is_empty() {
            return;
        }

        let displayed_target = self
            .selected_message
            .as_ref()
            .filter(|sel| {
                targets
                    .iter()
                    .any(|m| m.account_id == sel.account_id && m.id == sel.id)
            })
            .map(|sel| (sel.account_id, sel.id));

        let prev_pending = self.list_session.pending_removal_ids.clone();
        for msg in &targets {
            self.list_session
                .pending_removal_ids
                .insert((msg.account_id, msg.id));
            if let Some(pending) = self.capture_undo_record(msg.account_id, msg.id, undo_label) {
                self.list_session
                    .pending_undos
                    .insert((msg.account_id, msg.id), pending);
            }
        }

        if let Some((sel_aid, sel_mid)) = displayed_target {
            let vm = crate::ui::message_list::ensure_view_model(self);
            let visible = collect_visible_message_rows(
                &vm.rows,
                &self.current_page.items,
                &self.server_search_results,
                &self.thread_children_cache,
                &prev_pending,
            );
            let advance_to = find_next_visible_after_removal(
                &visible,
                sel_aid,
                sel_mid,
                &self.list_session.pending_removal_ids,
            );
            self.clear_selected_message();
            self.reader_session.selected_message_is_placeholder = false;
            if let Some((row_ix, next)) = advance_to {
                self.kbd_cursor_message_id = Some(next.id);
                let target_row_ix = vm.message_row_map.get(&next.id).copied().unwrap_or(row_ix);
                self.list_state.scroll_to_reveal_item(target_row_ix);
                self.select_message(
                    next.account_id,
                    next.id,
                    next.uid,
                    next.unread,
                    &next.folder_path,
                    cx,
                );
            } else if self.kbd_cursor_message_id == Some(sel_mid) {
                self.kbd_cursor_message_id = None;
            }
        }

        if let Some(ref w) = self.worker {
            for msg in &targets {
                w.send(make_request(msg));
            }
        }
        self.list_view_cache.invalidate();
        let suffix = if toast_id == "batch-spam" {
            "为垃圾邮件"
        } else {
            ""
        };
        self.push_toast(
            toast_id,
            ToastKind::Info,
            format!("{toast_verb} {} 封邮件{suffix}...", targets.len()),
            None,
            cx,
        );
        self.selected_message_ids.clear();
        self.selection_anchor_id = None;
        cx.notify();
    }

    /// 批量复制当前多选邮件到指定账号与文件夹。
    pub(crate) fn batch_copy_to(
        &mut self,
        target_account_id: u32,
        target_folder_path: String,
        cx: &mut Context<Self>,
    ) {
        if self.demo_mode {
            return;
        }
        let targets = self.selected_target_summaries();
        if targets.is_empty() {
            return;
        }
        if let Some(ref w) = self.worker {
            for msg in &targets {
                w.send(MailRequest::CopyMessage {
                    account_id: msg.account_id,
                    message_id: msg.id,
                    target_account_id,
                    target_folder_path: target_folder_path.clone(),
                });
            }
        }
        self.push_toast(
            "batch-copy",
            ToastKind::Info,
            format!("正在批量复制 {} 封邮件...", targets.len()),
            None,
            cx,
        );
        self.selected_message_ids.clear();
        self.selection_anchor_id = None;
        cx.notify();
    }

    /// 批量切换多选邮件的指定标签（若全部包含该标签则全部移除，否则全部添加）。
    pub(crate) fn batch_toggle_tag(&mut self, tag: &str, cx: &mut Context<Self>) {
        let targets = self.selected_target_summaries();
        if targets.is_empty() {
            return;
        }
        let all_have = targets
            .iter()
            .all(|m| m.tags.iter().any(|t| t.eq_ignore_ascii_case(tag)));
        for msg in &targets {
            let mut next_tags = msg.tags.clone();
            if all_have {
                next_tags.retain(|t| !t.eq_ignore_ascii_case(tag));
            } else if !next_tags.iter().any(|t| t.eq_ignore_ascii_case(tag)) {
                next_tags.push(tag.to_string());
            }
            self.apply_message_tags_locally(msg.id, &next_tags);
            if !self.demo_mode {
                if let Some(ref w) = self.worker {
                    w.send(MailRequest::SetMessageTags {
                        account_id: msg.account_id,
                        message_id: msg.id,
                        tags: next_tags,
                    });
                }
            } else {
                Arc::make_mut(&mut self.demo_store).set_message_tags(msg.id, next_tags);
            }
        }
        self.push_toast(
            "batch-tags",
            ToastKind::Success,
            format!("已批量更新 {} 封邮件的标签：{tag}", targets.len()),
            None,
            cx,
        );
        self.selected_message_ids.clear();
        self.selection_anchor_id = None;
        cx.notify();
    }

    /// 批量清除多选邮件的所有标签。
    pub(crate) fn batch_clear_tags(&mut self, cx: &mut Context<Self>) {
        let targets = self.selected_target_summaries();
        if targets.is_empty() {
            return;
        }
        for msg in &targets {
            self.apply_message_tags_locally(msg.id, &[]);
            if !self.demo_mode {
                if let Some(ref w) = self.worker {
                    w.send(MailRequest::SetMessageTags {
                        account_id: msg.account_id,
                        message_id: msg.id,
                        tags: Vec::new(),
                    });
                }
            } else {
                Arc::make_mut(&mut self.demo_store).set_message_tags(msg.id, Vec::new());
            }
        }
        self.push_toast(
            "batch-tags-cleared",
            ToastKind::Success,
            format!("已清除 {} 封邮件的标签", targets.len()),
            None,
            cx,
        );
        self.selected_message_ids.clear();
        self.selection_anchor_id = None;
        cx.notify();
    }

    /// 批量设置稍后提醒（Snooze）。
    pub(crate) fn batch_snooze(&mut self, until_ts: i64, label: &str, cx: &mut Context<Self>) {
        let targets = self.selected_target_summaries();
        if targets.is_empty() {
            return;
        }
        let target_ids: HashSet<u32> = targets.iter().map(|m| m.id).collect();
        for m in &mut self.current_page.items {
            if target_ids.contains(&m.id) {
                m.snoozed_until_ts = until_ts;
            }
        }
        for m in &mut self.server_search_results {
            if target_ids.contains(&m.id) {
                m.snoozed_until_ts = until_ts;
            }
        }
        for children in self.thread_children_cache.values_mut() {
            for m in children {
                if target_ids.contains(&m.id) {
                    m.snoozed_until_ts = until_ts;
                }
            }
        }
        if !self.demo_mode {
            if let Some(ref w) = self.worker {
                for msg in &targets {
                    w.send(MailRequest::SnoozeMessage {
                        account_id: msg.account_id,
                        message_id: msg.id,
                        until_ts,
                    });
                }
            }
        }
        self.push_toast(
            "batch-snooze",
            ToastKind::Success,
            if until_ts > 0 {
                format!("已为 {} 封邮件设置稍后提醒：{label}", targets.len())
            } else {
                format!("已取消 {} 封邮件的稍后提醒", targets.len())
            },
            None,
            cx,
        );
        self.selected_message_ids.clear();
        self.selection_anchor_id = None;
        cx.notify();
    }

    /// 列表行「标记已读 / 未读」：真实账号走 `SetSeen`，演示模式仅本地切换。
    pub(crate) fn set_row_seen(
        &mut self,
        account_id: u32,
        message_id: u32,
        uid: u32,
        folder_path: String,
        seen: bool,
        cx: &mut Context<Self>,
    ) {
        self.sync_local_seen_state(message_id, seen);
        if self.demo_mode {
            cx.notify();
            return;
        }
        if let Some(ref w) = self.worker {
            w.send(MailRequest::SetSeen {
                account_id,
                folder_path,
                message_id,
                uid,
                seen,
            });
        }
        if seen && self.is_collapsed_thread_head(message_id) {
            if let Some(detail) = self
                .selected_message
                .as_ref()
                .filter(|d| {
                    d.id == message_id && !self.reader_session.selected_message_is_placeholder
                })
                .cloned()
            {
                self.mark_thread_same_folder_unread_seen(&detail);
            } else {
                self.spawn_cached_detail_lookup(message_id, cx, move |app, res, cx| {
                    if let Some((cached_meta, _)) = res {
                        app.mark_thread_same_folder_unread_seen(&cached_meta);
                        cx.notify();
                    }
                });
            }
        }
        cx.notify();
    }

    /// 列表行「加星 / 取消星标」：真实账号走 `SetFlagged`，演示模式仅本地切换。
    pub(crate) fn set_row_flagged(
        &mut self,
        account_id: u32,
        message_id: u32,
        uid: u32,
        folder_path: String,
        flagged: bool,
        cx: &mut Context<Self>,
    ) {
        self.sync_local_flagged_state(message_id, flagged);
        if self.demo_mode {
            cx.notify();
            return;
        }
        if let Some(ref w) = self.worker {
            w.send(MailRequest::SetFlagged {
                account_id,
                folder_path,
                message_id,
                uid,
                flagged,
            });
        }
        cx.notify();
    }

    /// 删除本地草稿（草稿视图右键菜单入口，走现有 `DeleteLocalDraft`）。
    pub(crate) fn delete_row_draft(&mut self, draft_id: u32, cx: &mut Context<Self>) {
        if self.demo_mode {
            return;
        }
        if let Some(ref w) = self.worker {
            w.send(MailRequest::DeleteLocalDraft { draft_id });
        }
        cx.notify();
    }

    /// 把本地草稿合成为中栏列表行（草稿视图，真实账号模式）。
    pub(crate) fn draft_row_summary(&self, draft: &LocalDraft) -> MessageSummary {
        let subject = if draft.subject.trim().is_empty() {
            "(无主题草稿)".to_string()
        } else {
            draft.subject.clone()
        };
        let preview = draft
            .body_text
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .chars()
            .take(120)
            .collect::<String>();
        let owner_email = self.account_email_for(draft.account_id).to_string();
        MessageSummary {
            id: draft.id,
            account_id: draft.account_id,
            folder_id: 0,
            folder_path: String::new(),
            uid: 0,
            sender: if owner_email.is_empty() {
                "草稿".to_string()
            } else {
                format!("草稿 · {owner_email}")
            },
            subject,
            preview,
            date_ts: draft.updated_at,
            // 本地草稿不展示时钟时间（避免 UI 层引入时区处理）。
            date_display: String::new(),
            unread: false,
            flagged: false,
            has_attachment: !draft.attachment_paths.is_empty(),
            // B-6：草稿视图列表行显示「致：收件人」。
            recipients: draft.to_addr.clone(),
            thread_count: 1,
            importance: 0,
            tags: Vec::new(),
            answered: false,
            forwarded: false,
            snoozed_until_ts: 0,
        }
    }

    /// 展开 / 折叠 Cc / Bcc / Reply-To 输入行（方案文档页面 3 + WP-10-2）。
    pub(crate) fn toggle_account_sync_error_detail(
        &mut self,
        account_id: u32,
        cx: &mut Context<Self>,
    ) {
        if !self.expanded_account_errors.remove(&account_id) {
            self.expanded_account_errors.insert(account_id);
        }
        cx.notify();
    }

    pub(crate) fn dismiss_account_sync_error(&mut self, account_id: u32, cx: &mut Context<Self>) {
        self.account_sync_errors.remove(&account_id);
        self.expanded_account_errors.remove(&account_id);
        cx.notify();
    }

    /// 把撤销缓冲的内容恢复到写信页（原草稿已随落盘交接删除，恢复后由自动保存重建）。
    pub(crate) fn current_view_has_more_remote(&self) -> bool {
        if self.demo_mode || !self.effective_list_query().trim().is_empty() {
            return false;
        }
        match self.current_view {
            // 任务四：统一视图只统计 `enabled && in_unified` 账号（与列表、
            // 未读数、分页拉取同范围）；退出统一视图的账号在独立文件夹视图
            // 走 AccountFolder 分支，不受影响。
            CurrentView::UnifiedInbox => {
                unified_view_has_more_remote(&self.accounts, &self.folders_by_account)
            }
            CurrentView::AccountFolder => self
                .folders_by_account
                .values()
                .flatten()
                .find(|f| f.id == self.selected_folder_id)
                .is_some_and(|f| f.has_more_remote),
            CurrentView::Unread
            | CurrentView::Starred
            | CurrentView::Sent
            | CurrentView::Drafts
            | CurrentView::Archive
            | CurrentView::Junk
            | CurrentView::Trash
            | CurrentView::Snoozed => false,
        }
    }

    /// 滚动位置接近底部（距底不足约 3 行高度）或短页未占满视口且仍有更多数据时自动预加载下一批 100 条。
    pub(crate) fn maybe_preload_more(&mut self, cx: &mut Context<Self>) {
        if self.current_view == CurrentView::Drafts && !self.demo_mode {
            return;
        }
        let has_more = self.current_page.items.len() < self.current_page.total
            || self.current_view_has_more_remote();
        let max_y = self.list_state.max_offset_for_scrollbar().y.abs();
        let offset_y = (-self.list_state.scroll_px_offset_for_scrollbar().y).max(px(0.0));
        if should_preload_more(has_more, max_y <= px(0.0), offset_y + px(240.0) >= max_y) {
            self.trigger_load_more(cx);
        }
    }

    /// 立即预加载下一批邮件（优先从本地缓存/Demo 追加，本地见底后再向远端拉取更早批次）。
    pub(crate) fn trigger_load_more(&mut self, cx: &mut Context<Self>) {
        if self.current_view == CurrentView::Drafts && !self.demo_mode {
            return;
        }
        let batch = self.prefs.page_size.max(1);
        let loaded = self.current_page.items.len();

        // 1. 本地缓存或演示数据还有剩余：直接追加下一批。
        if loaded < self.current_page.total {
            if self.loading_more_local {
                return;
            }
            self.list_session.loaded_limit = loaded + batch;
            if self.demo_mode {
                self.reload_current_page(cx);
            } else {
                self.loading_more_local = true;
                self.send_page_request(loaded, batch);
                cx.notify();
            }
            return;
        }

        // 2. 本地已见底，但远端服务器仍有更早历史邮件：发起增量拉取。
        if self.current_view_has_more_remote() && !self.loading_more_remote {
            self.loading_more_remote = true;
            self.list_session.loaded_limit = loaded + batch;
            let target_folder = match self.current_view {
                CurrentView::UnifiedInbox => UNIFIED_INBOX_FOLDER_ID,
                CurrentView::AccountFolder => self.selected_folder_id,
                _ => return,
            };
            self.toast_hub.status_line = SharedString::from("正在预加载更早的邮件...");
            if let Some(ref w) = self.worker {
                w.send(MailRequest::LoadOlderMessages {
                    folder_id: target_folder,
                    limit: batch,
                });
            }
            cx.notify();
        }
    }

    /// 审计第 8 项：当前系统网络是否按「计费」处理（`Unknown` 归一化为非计费）。
    pub(crate) fn unified_unread_count(&self) -> u32 {
        self.folders_by_account
            .iter()
            .filter(|(&account_id, _)| {
                self.accounts
                    .iter()
                    .find(|a| a.id == account_id)
                    .map(|a| a.enabled && a.in_unified)
                    .unwrap_or(true)
            })
            .flat_map(|(_, folders)| folders.iter())
            .filter(|f| {
                f.path.eq_ignore_ascii_case("INBOX")
                    || f.name.eq_ignore_ascii_case("INBOX")
                    || f.name.contains("收件箱")
            })
            .map(|f| f.unread_count)
            .sum()
    }

    pub(crate) fn account_expanded(&self, account_id: u32) -> bool {
        !self.collapsed_accounts.contains(&account_id)
    }

    // ---- 迭代 1 新增的纯视觉动作 ----

    /// 菜单「切换亮/暗主题」：即时生效，并把选择固化为 `Some(bool)` 持久化。
    pub(crate) fn list_view_key(&self) -> Option<String> {
        match self.current_view {
            CurrentView::UnifiedInbox => Some("unified\tInbox".into()),
            CurrentView::Unread => Some("unified\tUnread".into()),
            CurrentView::Starred => Some("unified\tStarred".into()),
            CurrentView::Sent => Some("unified\tSent".into()),
            CurrentView::Drafts => Some("drafts".into()),
            CurrentView::Archive => Some("unified\tArchive".into()),
            CurrentView::Junk => Some("unified\tJunk".into()),
            CurrentView::Trash => Some("unified\tTrash".into()),
            CurrentView::Snoozed => Some("unified\tSnoozed".into()),
            CurrentView::AccountFolder => {
                for (account_id, folders) in &self.folders_by_account {
                    if let Some(f) = folders.iter().find(|f| f.id == self.selected_folder_id) {
                        return Some(format!(
                            "{}\t{}",
                            self.account_email_for(*account_id),
                            f.path
                        ));
                    }
                }
                None
            }
        }
    }

    /// 全局默认排序（未配置时为「日期最新优先」）。
    pub(super) fn list_default_sort(&self) -> MessageSort {
        self.prefs
            .list_default_sort
            .unwrap_or(MessageSort::DateNewest)
    }

    /// 把当前视图的有效排序（视图覆盖 → 全局默认）同步进 `list_sort`；
    /// 供切换视图 / 文件夹与启动恢复调用（随后由调用方统一重载列表）。
    pub(crate) fn resolve_list_sort_for_current_view(&mut self) {
        self.list_sort = self
            .list_view_key()
            .and_then(|key| self.prefs.list_view_sorts.get(&key).copied())
            .unwrap_or_else(|| self.list_default_sort());
    }

    /// 弹层 / 列头选排序：写入当前视图，与全局默认相同则移除该视图覆盖
    /// （对齐 Linux `keep_sort`），并重载列表。
    pub(crate) fn set_list_sort(&mut self, sort: MessageSort, cx: &mut Context<Self>) {
        if let Some(key) = self.list_view_key() {
            let default = self.list_default_sort();
            self.mutate_preferences(cx, |prefs| {
                if sort == default {
                    prefs.list_view_sorts.remove(&key);
                } else {
                    prefs.list_view_sorts.insert(key.clone(), sort);
                }
            });
        }
        if self.list_sort != sort {
            self.list_sort = sort;
            self.reset_list_pagination();
            self.reload_current_page(cx);
        } else {
            cx.notify();
        }
    }

    /// 「应用于所有文件夹」：当前排序写成全局默认并清空各视图覆盖。
    pub(crate) fn apply_list_sort_to_all_folders(&mut self, cx: &mut Context<Self>) {
        let sort = self.list_sort;
        self.mutate_preferences(cx, |prefs| {
            prefs.list_default_sort = Some(sort);
            prefs.list_view_sorts.clear();
        });
        cx.notify();
    }

    /// 是否存在视图排序覆盖（决定「应用于所有文件夹」是否可用）。
    pub(crate) fn list_sort_overrides_active(&self) -> bool {
        !self.prefs.list_view_sorts.is_empty()
    }

    /// 弹层点击「起始日期 / 结束日期」切换日历编辑端，并把日历视图跳到该端
    /// 所在月份（对齐 Linux：切换端显示该端的日期）。
    pub(crate) fn set_filter_date_editing(&mut self, end: Option<DateEnd>) {
        self.filter_date_editing = end;
        let days = self.filter_range_days();
        let day = match end {
            Some(DateEnd::From) => days[0],
            Some(DateEnd::To) => days[1],
            None => None,
        };
        if let Some(day) = day {
            self.filter_cal_year = chrono::Datelike::year(&day);
            self.filter_cal_month = chrono::Datelike::month(&day) as u8;
        }
    }

    /// 当前日期区间的两端日历日（起始日、结束日；结束日由排除上限 - 1s 还原）。
    pub(crate) fn filter_range_days(&self) -> [Option<chrono::NaiveDate>; 2] {
        [
            self.quick_filters.date_from_ts.and_then(ts_to_local_day),
            self.quick_filters
                .date_to_ts
                .and_then(|ts| ts.checked_sub(1))
                .and_then(ts_to_local_day),
        ]
    }

    /// 日历点击某日：写入当前编辑端（两端均未编辑时先设起始日），
    /// 选完起始日后自动切到结束日（对齐 Linux DateRange 点击语义）。
    pub(crate) fn set_filter_date_day(&mut self, day: chrono::NaiveDate, cx: &mut Context<Self>) {
        let end = self.filter_date_editing.unwrap_or(DateEnd::From);
        let [mut from, mut to] = self.filter_range_days();
        match end {
            DateEnd::From => from = Some(day),
            DateEnd::To => to = Some(day),
        }
        self.filter_date_editing = Some(next_filter_date_editing(Some(end)));
        self.apply_filter_date_days(from, to, cx);
    }

    /// 写入日期区间（两端倒置时按日期排序）。时间边界：起日当地日界作包含
    /// 下限、结束日次日当地日界作排除上限（SQL `date_ts >= from` / `< to`）。
    pub(crate) fn apply_filter_date_days(
        &mut self,
        from: Option<chrono::NaiveDate>,
        to: Option<chrono::NaiveDate>,
        cx: &mut Context<Self>,
    ) {
        let (from, to) = match (from, to) {
            (Some(a), Some(b)) if a > b => (Some(b), Some(a)),
            other => other,
        };
        self.set_quick_filter_date_range(
            from.map(local_day_start_ts),
            to.map(|d| local_day_start_ts(d.succ_opt().unwrap_or(d))),
            cx,
        );
    }

    /// 「清除日期」：只清时间范围并退出编辑态。
    pub(crate) fn clear_filter_dates(&mut self, cx: &mut Context<Self>) {
        self.filter_date_editing = None;
        self.set_quick_filter_date_range(None, None, cx);
    }

    /// 弹层日历「上一月 / 下一月」导航（年份钳制在 1970..=2100）。
    pub(crate) fn shift_filter_calendar_month(&mut self, delta: i32) {
        let (year, month) =
            clamp_calendar_month(self.filter_cal_year, self.filter_cal_month, delta);
        self.filter_cal_year = year;
        self.filter_cal_month = month;
    }

    /// 弹层把日历跳到今天所在月（点选未设置的一端时给一个就近起点）。
    pub(crate) fn jump_filter_calendar_to_today(&mut self) {
        let today = chrono::Local::now().date_naive();
        self.filter_cal_year = chrono::Datelike::year(&today);
        self.filter_cal_month = chrono::Datelike::month(&today) as u8;
    }

    pub(crate) fn toggle_quick_filter_unread(&mut self, cx: &mut Context<Self>) {
        self.quick_filters.unread = !self.quick_filters.unread;
        self.reset_list_pagination();
        self.reload_current_page(cx);
    }

    pub(crate) fn toggle_quick_filter_starred(&mut self, cx: &mut Context<Self>) {
        self.quick_filters.starred = !self.quick_filters.starred;
        self.reset_list_pagination();
        self.reload_current_page(cx);
    }

    pub(crate) fn toggle_quick_filter_attachment(&mut self, cx: &mut Context<Self>) {
        self.quick_filters.has_attachment = !self.quick_filters.has_attachment;
        self.reset_list_pagination();
        self.reload_current_page(cx);
    }

    pub(crate) fn toggle_quick_filter_today(&mut self, cx: &mut Context<Self>) {
        self.quick_filters.today = !self.quick_filters.today;
        self.reset_list_pagination();
        self.reload_current_page(cx);
    }

    pub(crate) fn toggle_quick_filter_to_me(&mut self, cx: &mut Context<Self>) {
        self.quick_filters.to_me = !self.quick_filters.to_me;
        self.reset_list_pagination();
        self.reload_current_page(cx);
    }

    pub(crate) fn toggle_quick_filter_from_contacts(&mut self, cx: &mut Context<Self>) {
        self.quick_filters.from_contacts = !self.quick_filters.from_contacts;
        self.reset_list_pagination();
        self.reload_current_page(cx);
    }

    pub(crate) fn toggle_quick_filter_high_importance(&mut self, cx: &mut Context<Self>) {
        self.quick_filters.high_importance = !self.quick_filters.high_importance;
        self.reset_list_pagination();
        self.reload_current_page(cx);
    }

    pub(crate) fn toggle_quick_filter_tagged(&mut self, cx: &mut Context<Self>) {
        self.quick_filters.tagged = !self.quick_filters.tagged;
        self.reset_list_pagination();
        self.reload_current_page(cx);
    }

    pub(crate) fn set_quick_filter_date_range(
        &mut self,
        from_ts: Option<i64>,
        to_ts: Option<i64>,
        cx: &mut Context<Self>,
    ) {
        self.quick_filters.date_from_ts = from_ts;
        self.quick_filters.date_to_ts = to_ts;
        self.reset_list_pagination();
        self.reload_current_page(cx);
    }

    /// WP-08：宽表列宽查询（带默认宽度）。
    pub(crate) fn column_width(&self, col: kitemail_mail_core::config::ListColumn) -> f32 {
        use kitemail_mail_core::config::ListColumn;
        if let Some(&w) = self.list_session.list_column_widths.get(&col) {
            return w;
        }
        match col {
            ListColumn::Star => 22.0,
            ListColumn::Replied => 28.0,
            ListColumn::Attachment => 22.0,
            ListColumn::Importance => 22.0,
            ListColumn::Sender | ListColumn::Recipients => 140.0,
            ListColumn::Correspondents => 150.0,
            ListColumn::Account => 96.0,
            ListColumn::Tags => 96.0,
            ListColumn::Date | ListColumn::Due => 86.0,
            ListColumn::Subject => 220.0,
        }
    }

    /// WP-08：拖拽列分隔线实时调整列宽（32px..=500px）。
    pub(crate) fn on_column_drag_move(
        &mut self,
        event: &DragMoveEvent<ColumnResizeDrag>,
        cx: &mut Context<Self>,
    ) {
        let drag = event.drag(cx);
        let delta = event.event.position.x.as_f32() - drag.start_x;
        let next = (drag.start_width + delta).clamp(32.0, 500.0);
        if self
            .list_session
            .list_column_widths
            .get(&drag.column)
            .is_some_and(|prev| (next - *prev).abs() < 0.01)
        {
            return;
        }
        self.list_session
            .list_column_widths
            .insert(drag.column, next);
        cx.notify();
    }

    /// WP-08：展开 / 收起会话内联子邮件树。
    pub(crate) fn toggle_thread_expand(&mut self, msg: &MessageSummary, cx: &mut Context<Self>) {
        if self.expanded_threads.contains(&msg.id) {
            self.expanded_threads.remove(&msg.id);
            cx.notify();
            return;
        }
        self.expanded_threads.insert(msg.id);
        if self.demo_mode {
            let children = self.demo_store.list_thread_summaries(msg.id);
            self.thread_children_cache.insert(msg.id, children);
            cx.notify();
        } else if !self.thread_children_cache.contains_key(&msg.id) {
            if let Some(ref w) = self.worker {
                w.send(MailRequest::LoadThreadChildren {
                    account_id: msg.account_id,
                    message_id: msg.id,
                    subject: msg.subject.clone(),
                });
            }
            cx.notify();
        } else {
            cx.notify();
        }
    }

    /// WP-08：切换日期分组折叠/展开。
    pub(crate) fn toggle_day_group(&mut self, label: &str, cx: &mut Context<Self>) {
        if self.collapsed_day_groups.contains(label) {
            self.collapsed_day_groups.remove(label);
        } else {
            self.collapsed_day_groups.insert(label.to_string());
        }
        cx.notify();
    }

    pub(crate) fn collapse_all_day_groups(&mut self, cx: &mut Context<Self>) {
        for label in kitemail_mail_core::DATE_GROUP_LABELS {
            self.collapsed_day_groups.insert(label.to_string());
        }
        cx.notify();
    }

    pub(crate) fn expand_all_day_groups(&mut self, cx: &mut Context<Self>) {
        self.collapsed_day_groups.clear();
        cx.notify();
    }

    /// 将最新标签同步到当前已加载的所有消息摘要视图，并失效列表缓存。
    pub(crate) fn apply_message_tags_locally(&mut self, message_id: u32, tags: &[String]) {
        for m in &mut self.current_page.items {
            if m.id == message_id {
                m.tags = tags.to_vec();
            }
        }
        for m in &mut self.server_search_results {
            if m.id == message_id {
                m.tags = tags.to_vec();
            }
        }
        for children in self.thread_children_cache.values_mut() {
            for m in children {
                if m.id == message_id {
                    m.tags = tags.to_vec();
                }
            }
        }
        self.list_view_cache.invalidate();
    }

    /// WP-08：切换邮件标签（右键菜单 / 阅读器工具栏共用）。
    pub(crate) fn toggle_message_tag(
        &mut self,
        account_id: u32,
        message_id: u32,
        tag: &str,
        cx: &mut Context<Self>,
    ) {
        let mut next_tags = self
            .find_list_summary(message_id)
            .map(|m| m.tags.clone())
            .unwrap_or_default();
        if let Some(pos) = next_tags.iter().position(|t| t.eq_ignore_ascii_case(tag)) {
            next_tags.remove(pos);
        } else {
            next_tags.push(tag.to_string());
        }
        self.apply_message_tags_locally(message_id, &next_tags);
        if !self.demo_mode {
            if let Some(ref w) = self.worker {
                w.send(MailRequest::SetMessageTags {
                    account_id,
                    message_id,
                    tags: next_tags,
                });
            }
        } else {
            Arc::make_mut(&mut self.demo_store).set_message_tags(message_id, next_tags);
            self.push_toast(
                "tags-updated",
                ToastKind::Success,
                format!("已更新标签：{tag}"),
                None,
                cx,
            );
        }
        cx.notify();
    }

    pub(crate) fn clear_message_tags(
        &mut self,
        account_id: u32,
        message_id: u32,
        cx: &mut Context<Self>,
    ) {
        self.apply_message_tags_locally(message_id, &[]);
        if !self.demo_mode {
            if let Some(ref w) = self.worker {
                w.send(MailRequest::SetMessageTags {
                    account_id,
                    message_id,
                    tags: Vec::new(),
                });
            }
        } else {
            Arc::make_mut(&mut self.demo_store).set_message_tags(message_id, Vec::new());
            self.push_toast(
                "tags-cleared",
                ToastKind::Success,
                "已清除邮件标签",
                None,
                cx,
            );
        }
        cx.notify();
    }

    /// WP-08：稍后提醒（Snooze）。
    pub(crate) fn snooze_message(
        &mut self,
        account_id: u32,
        message_id: u32,
        until_ts: i64,
        label: &str,
        cx: &mut Context<Self>,
    ) {
        for m in &mut self.current_page.items {
            if m.id == message_id {
                m.snoozed_until_ts = until_ts;
            }
        }
        if !self.demo_mode {
            if let Some(ref w) = self.worker {
                w.send(MailRequest::SnoozeMessage {
                    account_id,
                    message_id,
                    until_ts,
                });
            }
        } else {
            self.push_toast(
                "msg-snooze",
                ToastKind::Success,
                if until_ts > 0 {
                    format!("已设置稍后提醒：{label}")
                } else {
                    "已取消稍后提醒".to_string()
                },
                None,
                cx,
            );
        }
        cx.notify();
    }

    /// WP-08：跨账号复制到文件夹。
    pub(crate) fn copy_message_to(
        &mut self,
        account_id: u32,
        message_id: u32,
        target_account_id: u32,
        target_folder_path: String,
        cx: &mut Context<Self>,
    ) {
        if self.demo_mode {
            self.push_toast(
                "msg-copy-demo",
                ToastKind::Info,
                format!("演示模式：已模拟复制到 {target_folder_path}"),
                None,
                cx,
            );
            cx.notify();
            return;
        }
        if let Some(ref w) = self.worker {
            w.send(MailRequest::CopyMessage {
                account_id,
                message_id,
                target_account_id,
                target_folder_path,
            });
        }
        cx.notify();
    }

    /// WP-08：将发件人添加到通讯录。
    pub(crate) fn add_sender_to_contacts(&mut self, sender: &str, cx: &mut Context<Self>) {
        let (name, email) = split_sender(sender);
        let target_email = if email.is_empty() {
            sender.trim().to_string()
        } else {
            email
        };
        if target_email.is_empty() {
            return;
        }
        let display_name = if name.is_empty() {
            target_email.clone()
        } else {
            name
        };
        self.save_user_contact(
            None,
            target_email.clone(),
            display_name,
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            Vec::new(),
            cx,
        );
        self.push_toast(
            "add-sender-contact",
            ToastKind::Success,
            format!("已将 {target_email} 添加到通讯录"),
            None,
            cx,
        );
        cx.notify();
    }

    /// WP-08：以此邮件创建过滤器。
    pub(crate) fn create_filter_from_message(
        &mut self,
        sender: &str,
        subject: &str,
        cx: &mut Context<Self>,
    ) {
        let (_, email) = split_sender(sender);
        let addr = if email.is_empty() {
            sender.trim().to_string()
        } else {
            email
        };
        self.push_toast(
            "create-filter-tpl",
            ToastKind::Info,
            format!("已生成过滤条件模板：发件人={addr}，主题包含「{subject}」"),
            None,
            cx,
        );
        cx.notify();
    }

    pub(crate) fn is_list_initial_loading(&self) -> bool {
        !self.list_session.inflight_page_requests.is_empty() || self.server_search_loading
    }

    pub(crate) fn clear_quick_filters(&mut self, cx: &mut Context<Self>) {
        self.quick_filters.clear();
        self.filter_date_editing = None;
        self.reset_list_pagination();
        self.reload_current_page(cx);
    }

    /// 清除所有列表筛选（含快捷筛选、日期编辑态与侧栏标签筛选）。
    pub(crate) fn clear_all_list_filters(&mut self, cx: &mut Context<Self>) {
        self.quick_filters.clear();
        self.filter_date_editing = None;
        if self.active_tag_filter.take().is_some() && self.search_query.trim().is_empty() {
            self.search_scope = SearchScope::ThisFolder;
        }
        self.reset_list_pagination();
        self.reload_current_page(cx);
    }

    /// 展开列表搜索栏并聚焦输入框。
    pub(crate) fn open_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_open = true;
        self.search_input.update(cx, |s, cx| {
            s.focus(window, cx);
        });
        cx.notify();
    }

    /// 清空搜索词、复位 search_scope 并关闭搜索栏（去重为单次重载，避免双重重载）。
    pub(crate) fn clear_and_close_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let plan = compute_clear_and_close_search_plan(
            &self.search_query,
            self.search_scope,
            self.active_tag_filter.is_some(),
            self.active_smart_folder_id.is_some(),
            self.search_account_id.is_some(),
            !self.server_search_results.is_empty(),
        );
        self.search_open = false;
        // 先清空 search_query 再同步 InputState，避免 InputEvent::Change 触发二次重载。
        self.search_query.clear();
        self.search_input.update(cx, |s, cx| {
            s.set_value("", window, cx);
        });
        self.active_smart_folder_id = None;
        self.search_account_id = None;
        self.search_scope = plan.next_scope;
        self.clear_server_search();
        if plan.needs_reload {
            self.reset_list_pagination();
            self.reload_current_page(cx);
        } else {
            cx.notify();
        }
    }

    pub(crate) fn set_search_scope(&mut self, scope: SearchScope, cx: &mut Context<Self>) {
        if self.search_scope != scope {
            self.search_scope = scope;
            self.reset_list_pagination();
            self.reload_current_page(cx);
        } else {
            cx.notify();
        }
    }

    pub(crate) fn clear_server_search(&mut self) {
        self.server_search_loading = false;
        self.server_search_query.clear();
        self.server_search_results.clear();
    }

    pub(crate) fn trigger_server_search(&mut self, cx: &mut Context<Self>) {
        let query = self.search_query.trim().to_string();
        if query.chars().count() < 2 || self.demo_mode || self.server_search_loading {
            return;
        }
        let account_id = if self.search_scope == SearchScope::ThisFolder
            && self.current_view == CurrentView::AccountFolder
        {
            self.folders_by_account
                .iter()
                .find(|(_, fs)| fs.iter().any(|f| f.id == self.selected_folder_id))
                .map(|(aid, _)| *aid)
        } else {
            None
        };
        self.server_search_loading = true;
        self.server_search_query = query.clone();
        self.toast_hub.status_line = SharedString::from(format!("正在搜索服务器：{query}..."));
        if let Some(ref w) = self.worker {
            w.send(MailRequest::SearchServer { query, account_id });
        }
        cx.notify();
    }

    pub(crate) fn toggle_account_expanded(&mut self, account_id: u32, cx: &mut Context<Self>) {
        if self.collapsed_accounts.contains(&account_id) {
            self.collapsed_accounts.remove(&account_id);
        } else {
            self.collapsed_accounts.insert(account_id);
        }
        cx.notify();
    }

    // ---- 阶段二：主菜单补齐（对齐原版 boot.rs / window.rs 的菜单动作）----

    /// 主菜单「显示 / 隐藏账号列表」（Ctrl+Shift+A）：对齐原版
    /// `app.show-accounts`——隐藏或恢复侧栏的账号区段（统一导航保持不动，
    /// 不是隐藏整个侧栏，故不复用 toggle_sidebar）。
    pub(crate) fn toggle_accounts_list(&mut self, cx: &mut Context<Self>) {
        let next = !self.show_accounts;
        self.set_show_accounts(next, cx);
    }

    /// F11 全屏切换（对齐原版 `win.fullscreen`）。
    pub(crate) fn mark_folder_all_read(
        &mut self,
        account_id: u32,
        folder_id: u32,
        folder_path: String,
        cx: &mut Context<Self>,
    ) {
        if self.demo_mode {
            return;
        }
        let current_folder =
            self.current_view == CurrentView::AccountFolder && self.selected_folder_id == folder_id;
        if current_folder || self.current_view == CurrentView::UnifiedInbox {
            for item in self
                .current_page
                .items
                .iter_mut()
                .filter(|m| m.folder_id == folder_id)
            {
                item.unread = false;
            }
        }
        if self.worker.is_some() {
            self.push_toast(
                "mark-folder-read",
                ToastKind::Info,
                "正在将文件夹全部标为已读...",
                None,
                cx,
            );
            if let Some(ref w) = self.worker {
                w.send(MailRequest::MarkFolderAllRead {
                    account_id,
                    folder_id,
                    folder_path,
                });
            }
        }
        cx.notify();
    }

    /// 统一收件箱行右键「全部标为已读」：对所有账号的收件箱批量发起，
    /// 并乐观清除当前统一收件箱页面的未读标记（demo 模式禁用）。
    pub(crate) fn mark_all_inboxes_read(&mut self, cx: &mut Context<Self>) {
        if self.demo_mode {
            return;
        }
        let targets: Vec<(u32, u32, String)> = self
            .folders_by_account
            .values()
            .flatten()
            .filter(|f| f.path.eq_ignore_ascii_case("INBOX") || f.name.contains("收件箱"))
            .map(|f| (f.account_id, f.id, f.path.clone()))
            .collect();
        if targets.is_empty() {
            return;
        }
        if let Some(ref w) = self.worker {
            for (account_id, folder_id, folder_path) in &targets {
                w.send(MailRequest::MarkFolderAllRead {
                    account_id: *account_id,
                    folder_id: *folder_id,
                    folder_path: folder_path.clone(),
                });
            }
        }
        if self.current_view == CurrentView::UnifiedInbox {
            let inbox_folder_ids: HashSet<u32> = targets.iter().map(|(_, id, _)| *id).collect();
            for item in self.current_page.items.iter_mut() {
                if inbox_folder_ids.contains(&item.folder_id) {
                    item.unread = false;
                }
            }
        }
        self.push_toast(
            "mark-all-inboxes-read",
            ToastKind::Info,
            format!("正在把 {} 个账号的收件箱全部标为已读...", targets.len()),
            None,
            cx,
        );
        cx.notify();
    }

    /// 右键 Trash / Junk「清空文件夹…」：进入二次确认（对齐原版
    /// Empty Trash… 的确认交互；Graph 账号已在菜单禁用）。
    pub(crate) fn request_empty_folder(
        &mut self,
        account_id: u32,
        folder_id: u32,
        folder_path: String,
        folder_name: String,
        cx: &mut Context<Self>,
    ) {
        self.list_session.pending_empty_folder =
            Some((account_id, folder_id, folder_path, folder_name));
        self.sync_reader_popup_occlusion();
        cx.notify();
    }

    /// 取消「清空文件夹」确认。
    pub(crate) fn cancel_empty_folder(&mut self, cx: &mut Context<Self>) {
        self.list_session.pending_empty_folder = None;
        self.sync_reader_popup_occlusion();
        cx.notify();
    }

    /// 确认清空：发 `MailRequest::EmptyFolder` 并乐观清空当前列表中该文件夹的条目。
    pub(crate) fn confirm_empty_folder(&mut self, cx: &mut Context<Self>) {
        let Some((account_id, folder_id, folder_path, _)) =
            self.list_session.pending_empty_folder.take()
        else {
            return;
        };
        self.sync_reader_popup_occlusion();
        if self.current_view == CurrentView::AccountFolder && self.selected_folder_id == folder_id {
            self.current_page.items.clear();
            self.current_page.total = 0;
            self.clear_selected_message();
        }
        if self.worker.is_some() {
            self.push_toast(
                "empty-folder",
                ToastKind::Info,
                "正在清空文件夹...",
                None,
                cx,
            );
            if let Some(ref w) = self.worker {
                w.send(MailRequest::EmptyFolder {
                    account_id,
                    folder_id,
                    folder_path,
                });
            }
        }
        cx.notify();
    }

    /// 通用归档导出入口：弹出文件/目录选择框，确认后派发 `MailRequest::ExportArchive` 并置状态栏提示。
    pub(crate) fn export_archive_with_dialog(
        &mut self,
        source: kitemail_mail_core::ArchiveExportSource,
        format: kitemail_mail_core::ArchiveExportFormat,
        suggested_name: String,
        cx: &mut Context<Self>,
    ) {
        if self.demo_mode {
            self.push_toast(
                "archive-export-demo",
                ToastKind::Warning,
                "演示模式下不支持导出真实归档文件",
                None,
                cx,
            );
            return;
        }
        if self.file_dialog_open {
            return;
        }
        self.file_dialog_open = true;
        let default_file = default_mbox_export_filename(&suggested_name);
        cx.spawn(async move |this, cx| {
            let dest = cx
                .background_executor()
                .spawn(async move {
                    match format {
                        kitemail_mail_core::ArchiveExportFormat::Mbox => rfd::FileDialog::new()
                            .set_title("导出为 .mbox 归档")
                            .set_file_name(&default_file)
                            .add_filter("Mbox 邮件归档 (*.mbox)", &["mbox", "mbx"])
                            .save_file(),
                        kitemail_mail_core::ArchiveExportFormat::Maildir => rfd::FileDialog::new()
                            .set_title("选择导出 Maildir 目标文件夹")
                            .pick_folder(),
                    }
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.file_dialog_open = false;
                let Some(dest_path) = dest else {
                    cx.notify();
                    return;
                };
                if let Some(ref w) = app.worker {
                    app.toast_hub.status_line = SharedString::from("正在导出归档...");
                    w.send(MailRequest::ExportArchive {
                        source,
                        format,
                        dest_path,
                    });
                } else {
                    app.push_toast(
                        "archive-export-no-worker",
                        ToastKind::Error,
                        "后台邮件服务未就绪，无法导出归档",
                        None,
                        cx,
                    );
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 从侧边栏账号文件夹右键菜单触发：导出指定文件夹为 `.mbox` 或 `Maildir`。
    pub(crate) fn export_folder_archive(
        &mut self,
        account_id: u32,
        folder_id: u32,
        folder_name: &str,
        format: kitemail_mail_core::ArchiveExportFormat,
        cx: &mut Context<Self>,
    ) {
        self.export_archive_with_dialog(
            kitemail_mail_core::ArchiveExportSource::AccountFolder {
                account_id,
                folder_id,
            },
            format,
            folder_name.to_string(),
            cx,
        );
    }

    /// 导出当前选中的多封（或单封）邮件为 `.mbox` 归档文件。
    pub(crate) fn export_selected_messages_as_mbox(&mut self, cx: &mut Context<Self>) {
        if self.demo_mode {
            self.push_toast(
                "archive-export-demo",
                ToastKind::Warning,
                "演示模式下不支持导出真实归档文件",
                None,
                cx,
            );
            return;
        }
        if self.current_view == CurrentView::Drafts {
            self.push_toast(
                "archive-export-drafts",
                ToastKind::Warning,
                "草稿箱暂不支持直接导出为 .mbox 归档",
                None,
                cx,
            );
            return;
        }
        let ids = collect_export_selected_message_ids(
            &self.selected_message_ids,
            self.selected_message.as_ref().map(|m| m.id),
            &self.current_page.items,
        );
        if ids.is_empty() {
            self.push_toast(
                "archive-export-empty",
                ToastKind::Warning,
                "请先选择要导出的邮件",
                None,
                cx,
            );
            return;
        }
        let suggested = selected_messages_export_filename(
            &ids,
            &self.current_page.items,
            self.selected_message.as_deref(),
        );
        self.export_archive_with_dialog(
            kitemail_mail_core::ArchiveExportSource::Messages { message_ids: ids },
            kitemail_mail_core::ArchiveExportFormat::Mbox,
            suggested,
            cx,
        );
    }

    /// 切换视图 / 文件夹时把「上次位置」写入偏好并落盘（切换频率低，同步写可接受）。
    pub(super) fn remember_last_location(&mut self, folder_account_id: Option<u32>) {
        if self.demo_mode {
            return;
        }
        match self.current_view {
            CurrentView::UnifiedInbox => {
                self.prefs.last_view = Some("unified".to_string());
                self.prefs.last_folder = None;
            }
            CurrentView::Unread => {
                self.prefs.last_view = Some("unread".to_string());
                self.prefs.last_folder = None;
            }
            CurrentView::Starred => {
                self.prefs.last_view = Some("starred".to_string());
                self.prefs.last_folder = None;
            }
            CurrentView::Sent => {
                self.prefs.last_view = Some("sent".to_string());
                self.prefs.last_folder = None;
            }
            CurrentView::Drafts => {
                self.prefs.last_view = Some("drafts".to_string());
                self.prefs.last_folder = None;
            }
            CurrentView::Archive => {
                self.prefs.last_view = Some("archive".to_string());
                self.prefs.last_folder = None;
            }
            CurrentView::Junk => {
                self.prefs.last_view = Some("junk".to_string());
                self.prefs.last_folder = None;
            }
            CurrentView::Trash => {
                self.prefs.last_view = Some("trash".to_string());
                self.prefs.last_folder = None;
            }
            CurrentView::Snoozed => {
                self.prefs.last_view = Some("snoozed".to_string());
                self.prefs.last_folder = None;
            }
            CurrentView::AccountFolder => {
                if let Some(account_id) = folder_account_id {
                    self.prefs.last_view = None;
                    self.prefs.last_folder = Some((account_id, self.selected_folder_id));
                }
            }
        }
        self.enqueue_preferences_save();
    }

    /// 检查当前窗口焦点是否位于任意文本输入框（防止 Delete / 方向键与打字冲突；
    /// P3 起也供邮件行渲染判定「列表焦点近似态」使用）。
    pub(super) fn select_adjacent_message(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.current_view == CurrentView::Drafts && !self.demo_mode {
            return;
        }
        let vm = crate::ui::message_list::ensure_view_model(self);
        let visible = collect_visible_message_rows(
            &vm.rows,
            &self.current_page.items,
            &self.server_search_results,
            &self.thread_children_cache,
            &self.list_session.pending_removal_ids,
        );
        let current_idx = self.selected_message.as_ref().and_then(|sel| {
            visible
                .iter()
                .position(|(_, m)| m.id == sel.id)
                .or_else(|| {
                    visible.iter().position(|(_, m)| {
                        self.is_collapsed_thread_head(m.id)
                            && sel.thread_messages.iter().any(|tm| tm.id == m.id)
                    })
                })
        });
        let Some(next_idx) = next_adjacent_index(current_idx, visible.len(), delta) else {
            return;
        };
        let (row_ix, msg) = visible[next_idx].clone();
        // P3：键盘导航视为列表持焦点，并把键盘游标移到该行（对齐 Linux j/k 的
        // .kbd-cursor：点击行后由行点击处理器清除）。
        self.list_focused = true;
        self.kbd_cursor_message_id = Some(msg.id);
        self.selected_message_ids.clear();
        self.selection_anchor_id = Some(msg.id);
        let target_row_ix = vm.message_row_map.get(&msg.id).copied().unwrap_or(row_ix);
        self.list_state.scroll_to_reveal_item(target_row_ix);
        self.select_message(
            msg.account_id,
            msg.id,
            msg.uid,
            msg.unread,
            &msg.folder_path,
            cx,
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PageResponseDecision {
    Apply,
    Drop,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn classify_page_response(
    inflight: &mut HashMap<u64, PendingPageRequest>,
    latest_request_id: u64,
    current_sig: Option<&ListQuerySignature>,
    request_id: u64,
    matches_req_view: impl Fn(&PageViewSignature) -> bool,
    unsolicited_matches_current_view: bool,
    default_unfiltered: bool,
    allow_unsolicited: bool,
) -> (PageResponseDecision, bool) {
    if request_id > 0 {
        let Some(req) = inflight.remove(&request_id) else {
            return (PageResponseDecision::Drop, inflight.is_empty());
        };
        let is_fresh = req.request_id == latest_request_id
            && current_sig == Some(&req.signature)
            && matches_req_view(&req.signature.view);
        let clear_loading = is_fresh || inflight.is_empty();
        let decision = if is_fresh {
            PageResponseDecision::Apply
        } else {
            PageResponseDecision::Drop
        };
        (decision, clear_loading)
    } else {
        let decision =
            if allow_unsolicited && unsolicited_matches_current_view && default_unfiltered {
                PageResponseDecision::Apply
            } else {
                PageResponseDecision::Drop
            };
        (decision, false)
    }
}

pub(crate) fn should_preload_more(
    has_more: bool,
    fits_in_viewport: bool,
    near_bottom: bool,
) -> bool {
    has_more && (fits_in_viewport || near_bottom)
}

pub(crate) fn should_auto_select_first_on_page_merge(
    selected_is_none: bool,
    main_view: MainContentView,
    right_mode: RightPaneMode,
) -> bool {
    selected_is_none && main_view == MainContentView::Mail && right_mode == RightPaneMode::Reader
}

pub(crate) fn find_next_visible_after_removal(
    visible: &[(usize, MessageSummary)],
    account_id: u32,
    message_id: u32,
    pending_removal_ids: &HashSet<(u32, u32)>,
) -> Option<(usize, MessageSummary)> {
    let idx = visible
        .iter()
        .position(|(_, m)| m.account_id == account_id && m.id == message_id)?;
    if let Some(neighbor_idx) = next_index_after_removal(idx, visible.len()) {
        let (row_ix, m) = &visible[neighbor_idx];
        if (m.account_id, m.id) != (account_id, message_id)
            && !pending_removal_ids.contains(&(m.account_id, m.id))
        {
            return Some((*row_ix, m.clone()));
        }
    }
    for (row_ix, m) in visible.iter().skip(idx + 1) {
        if (m.account_id, m.id) != (account_id, message_id)
            && !pending_removal_ids.contains(&(m.account_id, m.id))
        {
            return Some((*row_ix, m.clone()));
        }
    }
    for (row_ix, m) in visible.iter().take(idx).rev() {
        if !pending_removal_ids.contains(&(m.account_id, m.id)) {
            return Some((*row_ix, m.clone()));
        }
    }
    None
}

pub(crate) fn collect_visible_message_rows(
    rows: &[crate::ui::message_list::ListRowModel],
    page_items: &[MessageSummary],
    remote_items: &[MessageSummary],
    thread_children_cache: &HashMap<u32, Vec<MessageSummary>>,
    pending_removal_ids: &HashSet<(u32, u32)>,
) -> Vec<(usize, MessageSummary)> {
    let mut visible = Vec::with_capacity(rows.len());
    for (row_ix, row) in rows.iter().enumerate() {
        match row.kind {
            crate::ui::message_list::ListRowKind::Message { source, .. } => {
                let msg = match source {
                    crate::ui::message_list::MessageSourceIndex::Page(ix) => page_items.get(ix),
                    crate::ui::message_list::MessageSourceIndex::RemoteSearch(ix) => {
                        remote_items.get(ix)
                    }
                };
                if let Some(m) = msg {
                    if !pending_removal_ids.contains(&(m.account_id, m.id)) {
                        visible.push((row_ix, m.clone()));
                    }
                }
            }
            crate::ui::message_list::ListRowKind::ThreadChild {
                parent_id,
                child_index,
                ..
            } => {
                if let Some(m) = thread_children_cache
                    .get(&parent_id)
                    .and_then(|children| children.get(child_index))
                {
                    if !pending_removal_ids.contains(&(m.account_id, m.id)) {
                        visible.push((row_ix, m.clone()));
                    }
                }
            }
            crate::ui::message_list::ListRowKind::DateHeader { .. }
            | crate::ui::message_list::ListRowKind::Draft { .. } => {}
        }
    }
    visible
}

pub(crate) fn next_adjacent_index(
    current: Option<usize>,
    len: usize,
    delta: isize,
) -> Option<usize> {
    if len == 0 {
        return None;
    }
    match current {
        None => {
            if delta >= 0 {
                Some(0)
            } else {
                Some(len - 1)
            }
        }
        Some(idx) => {
            let next = idx as isize + delta;
            if next < 0 || next >= len as isize {
                None
            } else {
                Some(next as usize)
            }
        }
    }
}

/// F-2：删除 / 归档后自动推进的目标下标——优先选中同位置的后一封（原 `removed + 1`，
/// 移除后即原位），已是最后一封则选上一封；列表只剩这一封时不选。
pub(crate) fn next_index_after_removal(removed: usize, len: usize) -> Option<usize> {
    if len <= 1 {
        return None;
    }
    if removed + 1 < len {
        Some(removed + 1)
    } else {
        Some(removed - 1)
    }
}

/// 判定文件夹是否为已删除 / 废纸篓（对齐 cache.rs 的 TRASH_FOLDER_MATCH）。
pub(crate) fn is_trash_folder(name: &str, path: &str) -> bool {
    let upper = path.to_ascii_uppercase();
    name == "已删除" || upper.contains("TRASH") || upper.contains("DELETED")
}

/// 判定文件夹是否为垃圾邮件（对齐 cache.rs 的 JUNK_FOLDER_MATCH）。
pub(crate) fn is_junk_folder(name: &str, path: &str) -> bool {
    let upper = path.to_ascii_uppercase();
    name == "垃圾邮件" || upper.contains("JUNK") || upper.contains("SPAM")
}

/// 判定文件夹是否为归档（对齐 cache.rs 的 ARCHIVE_FOLDER_MATCH）。
pub(crate) fn is_archive_folder(name: &str, path: &str) -> bool {
    name == "归档" || path.to_ascii_uppercase().contains("ARCHIVE")
}

/// B-2：判定文件夹是否为回收站 / 垃圾邮件（语义对齐 cache.rs 的
/// TRASH_FOLDER_MATCH / JUNK_FOLDER_MATCH 与原版 FolderKind::Trash / Junk）。
pub(crate) fn is_trash_or_junk_folder(name: &str, path: &str) -> bool {
    is_trash_folder(name, path) || is_junk_folder(name, path)
}

/// B-6：判定文件夹是否为已发送（语义对齐 cache.rs 的 SENT_FOLDER_MATCH）。
pub(crate) fn is_sent_folder(name: &str, path: &str) -> bool {
    name == "已发送" || path.to_ascii_uppercase().contains("SENT")
}

/// 判定文件夹是否为收件箱（兼容 IMAP `INBOX` 与 Graph 显示名「收件箱」）。
pub(crate) fn is_inbox_folder(name: &str, path: &str) -> bool {
    path.eq_ignore_ascii_case("INBOX") || name.eq_ignore_ascii_case("INBOX") || name == "收件箱"
}

pub(super) fn matches_configured_or_fallback(
    configured_path: Option<&str>,
    folder_name: &str,
    folder_path: &str,
    fallback: impl FnOnce(&str, &str) -> bool,
) -> bool {
    if let Some(custom) = configured_path.map(str::trim).filter(|s| !s.is_empty()) {
        if folder_path.eq_ignore_ascii_case(custom) {
            return true;
        }
    }
    fallback(folder_name, folder_path)
}

pub(super) fn is_account_sent_folder(
    name: &str,
    path: &str,
    special: Option<&config::SpecialFoldersConfig>,
) -> bool {
    matches_configured_or_fallback(special.map(|s| s.sent.as_str()), name, path, is_sent_folder)
}

pub(super) fn folder_matches_current_view(
    current_view: CurrentView,
    selected_folder_id: u32,
    synced_folder_id: u32,
    folder_name: &str,
    folder_path: &str,
    special: Option<&config::SpecialFoldersConfig>,
) -> bool {
    match current_view {
        CurrentView::AccountFolder => selected_folder_id == synced_folder_id,
        CurrentView::UnifiedInbox | CurrentView::Unread => {
            is_inbox_folder(folder_name, folder_path)
        }
        CurrentView::Sent => is_account_sent_folder(folder_name, folder_path, special),
        CurrentView::Trash => matches_configured_or_fallback(
            special.map(|s| s.trash.as_str()),
            folder_name,
            folder_path,
            is_trash_folder,
        ),
        CurrentView::Junk => matches_configured_or_fallback(
            special.map(|s| s.junk.as_str()),
            folder_name,
            folder_path,
            is_junk_folder,
        ),
        CurrentView::Archive => matches_configured_or_fallback(
            special.map(|s| s.archive.as_str()),
            folder_name,
            folder_path,
            is_archive_folder,
        ),
        CurrentView::Starred | CurrentView::Snoozed | CurrentView::Drafts => false,
    }
}

/// 收集折叠会话中同文件夹内的其它未读成员 `(id, uid, folder_path)`，
/// 供点击/快捷键将整组收件箱代表行标为已读时一并同步。
pub(super) fn collect_same_folder_unread_thread_targets(
    detail: &MessageDetail,
) -> Vec<(u32, u32, String)> {
    if detail.folder_path.is_empty() {
        return Vec::new();
    }
    detail
        .thread_messages
        .iter()
        .filter(|tm| {
            tm.id != detail.id
                && tm.unread
                && tm.folder_path.eq_ignore_ascii_case(&detail.folder_path)
        })
        .map(|tm| (tm.id, tm.uid, tm.folder_path.clone()))
        .collect()
}

/// 在列表页中定位当前选中详情对应的行下标；若停留在折叠会话的旧卡片上，
/// 则回退到所属折叠会话的代表行。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ContactsResponseDecision {
    ApplyBoth,
    ApplyComposeOnly,
    UnsolicitedRefreshSearch,
    Drop,
}

pub(crate) fn classify_contacts_response(
    inflight: &mut HashMap<u64, String>,
    latest_request_id: u64,
    current_query: &str,
    known_contacts_empty: bool,
    request_id: u64,
) -> ContactsResponseDecision {
    if request_id > 0 {
        let Some(req_query) = inflight.remove(&request_id) else {
            return ContactsResponseDecision::Drop;
        };
        let is_latest = request_id == latest_request_id;
        if is_latest && req_query == current_query {
            ContactsResponseDecision::ApplyBoth
        } else if is_latest && req_query.is_empty() && known_contacts_empty {
            ContactsResponseDecision::ApplyComposeOnly
        } else {
            ContactsResponseDecision::Drop
        }
    } else if current_query.trim().is_empty() {
        ContactsResponseDecision::ApplyBoth
    } else {
        ContactsResponseDecision::UnsolicitedRefreshSearch
    }
}

#[cfg(test)]
pub(super) fn resolve_selected_list_index(
    items: &[MessageSummary],
    selected: &MessageDetail,
    collapsed_head_pred: impl Fn(u32) -> bool,
) -> Option<usize> {
    items.iter().position(|m| m.id == selected.id).or_else(|| {
        items.iter().position(|m| {
            collapsed_head_pred(m.id) && selected.thread_messages.iter().any(|tm| tm.id == m.id)
        })
    })
}

/// 智能文件夹绑定账号的解析结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SmartAccountScope {
    /// 未绑定账号：搜索全部已启用账号。
    All,
    /// 绑定到某个启用中的账号（账号 ID）。
    Account(u32),
    /// 绑定的账号不存在或已停用：进入搜索前需提示用户重新绑定，
    /// 绝不回退为全部账号。
    Missing,
}

/// 将智能文件夹保存的绑定账号邮箱解析为当前账号列表中的作用域。
///
/// 邮箱比较大小写不敏感；只接受 `enabled == true` 的账号。
/// `account_email` 为空（未绑定）时返回 `All`。
pub(crate) fn resolve_smart_folder_account(
    account_email: &str,
    accounts: &[AccountConfig],
) -> SmartAccountScope {
    let email = account_email.trim();
    if email.is_empty() {
        return SmartAccountScope::All;
    }
    accounts
        .iter()
        .find(|acc| acc.enabled && acc.email.trim().eq_ignore_ascii_case(email))
        .map(|acc| SmartAccountScope::Account(acc.id))
        .unwrap_or(SmartAccountScope::Missing)
}

/// 按智能文件夹已保存的图标键返回侧栏图标（对应设置页 `SMART_ICON_OPTIONS`）。
///
/// 未知键（包括空串）统一回退为 `FolderSearch`。
pub(crate) fn smart_folder_icon(key: &str) -> gpui_kit::assets::IconName {
    use gpui_kit::assets::IconName;
    match key.trim() {
        "star" => IconName::Star,
        "inbox" => IconName::Inbox,
        "tag" => IconName::Tag,
        "filter" => IconName::ListFilter,
        _ => IconName::FolderSearch,
    }
}

/// 侧栏智能文件夹单选切换：命中当前已激活智能文件夹时取消激活（返回 `None`），否则激活新文件夹。
pub(crate) fn next_active_smart_folder(current: Option<u32>, clicked_id: u32) -> Option<u32> {
    if current == Some(clicked_id) {
        None
    } else {
        Some(clicked_id)
    }
}

/// 侧栏标签单选切换：命中当前已选中标签时取消选中（返回 `None`），否则切换为新标签。
pub(crate) fn next_active_tag_filter(current: Option<&str>, clicked_tag: &str) -> Option<String> {
    if current.is_some_and(|active| active.eq_ignore_ascii_case(clicked_tag)) {
        None
    } else {
        Some(clicked_tag.to_string())
    }
}

/// 将列表搜索框输入与侧栏选中标签组合成传给后端/演示库的查询串。
///
/// 侧栏标签过滤条件放在最前，避免搜索框中未闭合引号吞掉 `tag:` 操作符。
pub(crate) fn compose_effective_list_query(search_query: &str, active_tag: Option<&str>) -> String {
    let trimmed_search = search_query.trim();
    let Some(tag) = active_tag.map(str::trim).filter(|t| !t.is_empty()) else {
        return search_query.to_string();
    };
    let sanitized = tag.replace('"', "");
    if sanitized.is_empty() {
        return search_query.to_string();
    }
    let tag_token = if sanitized.chars().any(char::is_whitespace) {
        format!("tag:\"{sanitized}\"")
    } else {
        format!("tag:{sanitized}")
    };
    if trimmed_search.is_empty() {
        tag_token
    } else {
        format!("{tag_token} {trimmed_search}")
    }
}

/// 生成安全的 `.mbox` 导出默认文件名（去除非法字符并确保以 `.mbox` 结尾）。
pub(crate) fn default_mbox_export_filename(name_hint: &str) -> String {
    let trimmed = name_hint.trim();
    let stem = trimmed
        .strip_suffix(".mbox")
        .or_else(|| trimmed.strip_suffix(".MBOX"))
        .or_else(|| trimmed.strip_suffix(".mbx"))
        .or_else(|| trimmed.strip_suffix(".MBX"))
        .unwrap_or(trimmed);
    let safe = config::sanitize_windows_filename(stem, "archive-export");
    format!("{safe}.mbox")
}

/// 按当前列表显示顺序收集待导出的选中邮件 ID；若未多选则回退为当前激活阅读邮件。
pub(crate) fn collect_selected_target_summaries(
    selected_ids: &HashSet<u32>,
    page_items: &[MessageSummary],
    server_search_results: &[MessageSummary],
    thread_children_cache: &HashMap<u32, Vec<MessageSummary>>,
) -> Vec<MessageSummary> {
    if selected_ids.is_empty() {
        return Vec::new();
    }
    let mut seen = HashSet::with_capacity(selected_ids.len());
    let mut out = Vec::with_capacity(selected_ids.len());
    for msg in page_items
        .iter()
        .chain(server_search_results.iter())
        .chain(thread_children_cache.values().flatten())
    {
        if selected_ids.contains(&msg.id) && seen.insert(msg.id) {
            out.push(msg.clone());
        }
    }
    out
}

pub(crate) fn collect_export_selected_message_ids(
    selected_ids: &HashSet<u32>,
    active_message_id: Option<u32>,
    page_items: &[MessageSummary],
) -> Vec<u32> {
    if selected_ids.is_empty() {
        return active_message_id.into_iter().collect();
    }
    let mut ordered = Vec::with_capacity(selected_ids.len());
    let mut seen = HashSet::with_capacity(selected_ids.len());
    for item in page_items {
        if selected_ids.contains(&item.id) && seen.insert(item.id) {
            ordered.push(item.id);
        }
    }
    let mut extra: Vec<u32> = selected_ids
        .iter()
        .copied()
        .filter(|id| !seen.contains(id))
        .collect();
    extra.sort_unstable();
    ordered.extend(extra);
    ordered
}

/// 为「导出选中邮件」生成默认文件名基干：单封取主题，多封取数量摘要。
pub(crate) fn selected_messages_export_filename(
    ids: &[u32],
    page_items: &[MessageSummary],
    selected_detail: Option<&MessageDetail>,
) -> String {
    if ids.len() == 1 {
        let target_id = ids[0];
        if let Some(subject) = page_items
            .iter()
            .find(|m| m.id == target_id)
            .map(|m| m.subject.as_str())
            .or_else(|| {
                selected_detail
                    .filter(|d| d.id == target_id)
                    .map(|d| d.subject.as_str())
            })
        {
            if !subject.trim().is_empty() {
                return subject.trim().to_string();
            }
        }
    }
    if ids.is_empty() {
        "archive-export".to_string()
    } else {
        format!("selected-{}-messages", ids.len())
    }
}

#[cfg(test)]
mod archive_export_tests {
    use super::*;

    fn msg(id: u32, subject: &str) -> MessageSummary {
        MessageSummary {
            id,
            account_id: 1,
            folder_id: 10,
            folder_path: "INBOX".to_string(),
            uid: id,
            sender: "a@example.com".to_string(),
            recipients: "b@example.com".to_string(),
            subject: subject.to_string(),
            preview: String::new(),
            date_ts: 1000,
            date_display: "10:00".to_string(),
            unread: false,
            flagged: false,
            has_attachment: false,
            thread_count: 1,
            importance: 0,
            tags: Vec::new(),
            answered: false,
            forwarded: false,
            snoozed_until_ts: 0,
        }
    }

    #[test]
    fn default_mbox_export_filename_sanitizes_and_avoids_double_extension() {
        assert_eq!(default_mbox_export_filename("收件箱"), "收件箱.mbox");
        assert_eq!(
            default_mbox_export_filename("Work/2026:Q1?.mbox"),
            "Work_2026_Q1_.mbox"
        );
        assert_eq!(default_mbox_export_filename("   "), "archive-export.mbox");
        assert_eq!(default_mbox_export_filename("CON"), "_CON.mbox");
    }

    #[test]
    fn collect_export_selected_message_ids_preserves_page_order_and_falls_back_to_active() {
        let page = vec![msg(30, "C"), msg(10, "A"), msg(20, "B")];
        let selected = HashSet::from([20, 30, 5]);
        assert_eq!(
            collect_export_selected_message_ids(&selected, Some(10), &page),
            vec![30, 20, 5]
        );
        assert_eq!(
            collect_export_selected_message_ids(&HashSet::new(), Some(10), &page),
            vec![10]
        );
        assert!(collect_export_selected_message_ids(&HashSet::new(), None, &page).is_empty());
    }

    #[test]
    fn selected_messages_export_filename_uses_subject_for_single_and_count_for_multi() {
        let page = vec![msg(10, "季度报表: 2026"), msg(20, "第二封")];
        assert_eq!(
            selected_messages_export_filename(&[10], &page, None),
            "季度报表: 2026"
        );
        assert_eq!(
            selected_messages_export_filename(&[10, 20], &page, None),
            "selected-2-messages"
        );
        assert_eq!(
            selected_messages_export_filename(&[], &page, None),
            "archive-export"
        );
    }

    #[test]
    fn collect_selected_target_summaries_resolves_across_page_remote_and_thread_children() {
        let page = vec![msg(1, "PageMsg"), msg(2, "Duplicate")];
        let remote = vec![msg(2, "DuplicateRemote"), msg(3, "RemoteMsg")];
        let mut thread_children = HashMap::new();
        thread_children.insert(1, vec![msg(4, "ThreadChild"), msg(1, "DuplicateChild")]);
        let selected = HashSet::from([1, 2, 3, 4, 999]);

        let resolved =
            collect_selected_target_summaries(&selected, &page, &remote, &thread_children);
        let ids: Vec<u32> = resolved.iter().map(|m| m.id).collect();
        let subjects: Vec<&str> = resolved.iter().map(|m| m.subject.as_str()).collect();
        assert_eq!(ids, vec![1, 2, 3, 4]);
        assert_eq!(
            subjects,
            vec!["PageMsg", "Duplicate", "RemoteMsg", "ThreadChild"]
        );
        assert!(collect_selected_target_summaries(
            &HashSet::new(),
            &page,
            &remote,
            &thread_children
        )
        .is_empty());
    }
}

/// 选完起始日期后自动切换到结束日，结束日保持在结束端。
pub(crate) fn next_filter_date_editing(current: Option<DateEnd>) -> DateEnd {
    match current.unwrap_or(DateEnd::From) {
        DateEnd::From => DateEnd::To,
        DateEnd::To => DateEnd::To,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ClearSearchPlan {
    pub(crate) next_scope: SearchScope,
    pub(crate) needs_reload: bool,
}

pub(crate) fn compute_clear_and_close_search_plan(
    search_query: &str,
    current_scope: SearchScope,
    has_active_tag_filter: bool,
    has_smart_folder: bool,
    has_search_account: bool,
    has_server_results: bool,
) -> ClearSearchPlan {
    let next_scope = if has_active_tag_filter {
        SearchScope::AllFolders
    } else {
        SearchScope::ThisFolder
    };
    let needs_reload = !search_query.is_empty()
        || has_smart_folder
        || has_search_account
        || has_server_results
        || current_scope != next_scope;
    ClearSearchPlan {
        next_scope,
        needs_reload,
    }
}

#[cfg(test)]
mod search_and_date_tests {
    use super::*;

    #[test]
    fn selecting_from_date_switches_editing_end_to_to() {
        assert_eq!(next_filter_date_editing(None), DateEnd::To);
        assert_eq!(next_filter_date_editing(Some(DateEnd::From)), DateEnd::To);
        assert_eq!(next_filter_date_editing(Some(DateEnd::To)), DateEnd::To);
    }

    #[test]
    fn clear_and_close_search_plan_resets_scope_and_dedups_reload() {
        // 无搜索词且 scope 已是默认：无需重载。
        let idle = compute_clear_and_close_search_plan(
            "",
            SearchScope::ThisFolder,
            false,
            false,
            false,
            false,
        );
        assert_eq!(
            idle,
            ClearSearchPlan {
                next_scope: SearchScope::ThisFolder,
                needs_reload: false,
            }
        );

        // 有搜索词且无标签筛选：复位为 ThisFolder 并触发单次重载。
        let with_query = compute_clear_and_close_search_plan(
            "invoice",
            SearchScope::AllFolders,
            false,
            false,
            false,
            false,
        );
        assert_eq!(
            with_query,
            ClearSearchPlan {
                next_scope: SearchScope::ThisFolder,
                needs_reload: true,
            }
        );

        // 存在侧栏标签筛选时保持 AllFolders。
        let with_tag = compute_clear_and_close_search_plan(
            "invoice",
            SearchScope::AllFolders,
            true,
            false,
            false,
            false,
        );
        assert_eq!(
            with_tag,
            ClearSearchPlan {
                next_scope: SearchScope::AllFolders,
                needs_reload: true,
            }
        );

        // 仅切换了 scope（无搜索词）也应复位并重载。
        let scope_only = compute_clear_and_close_search_plan(
            "",
            SearchScope::AllFolders,
            false,
            false,
            false,
            false,
        );
        assert_eq!(
            scope_only,
            ClearSearchPlan {
                next_scope: SearchScope::ThisFolder,
                needs_reload: true,
            }
        );
    }
}
