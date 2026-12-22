//! 联系人页（方案文档第三节页面 7）：
//! - 左栏：搜索框（变更发 [`ContactsEvent::QueryChanged`]）+ 联系人列表
//!   （姓名 + 邮箱 + 来源徽标 / 往来邮件数胶囊，自定义联系人优先展示）。
//! - 右栏：选中联系人卡片（头像、姓名、邮箱、往来邮件数、备注，
//!   「给 TA 写信」按钮发 [`ContactsEvent::ComposeTo`]；自定义联系人另带
//!   「编辑」「删除」按钮）。
//! - F-5：顶栏「+ 新建联系人」「导入 ▾」「导出 ▾」；新建 / 编辑为页内
//!   居中模态表单（email 必填、重复邮箱校验），删除带内联二次确认。
//!
//! 自包含组件：数据由集成者通过 [`ContactsState::set_contacts`] 注入，
//! 组件内部按搜索词做客户端过滤以便即时反馈。

use std::collections::BTreeSet;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::scroll::{ScrollableElement, Scrollbar};
use gpui_kit::component::Icon;
use gpui_kit::component::{h_flex, v_flex, Disableable, Selectable, Sizable};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    black, div, px, uniform_list, AppContext, Context, Div, EventEmitter, FocusHandle,
    InteractiveElement, IntoElement, KeyDownEvent, ListSizingBehavior, MouseButton, ParentElement,
    Render, ScrollStrategy, SharedString, Stateful, StatefulInteractiveElement, Styled,
    UniformListScrollHandle,
};
use kitemail_mail_core::cache::KnownContact;

use crate::i18n::{current_locale, tr, UiLocale};
use crate::ui::avatar;

/// 左栏宽度。
const LEFT_WIDTH: f32 = 300.0;
/// 联系人行高度。
const ROW_HEIGHT: f32 = 56.0;

/// F-5 导出格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContactExportKind {
    /// vCard 3.0（.vcf）。
    Vcard,
    /// CSV（带 `Name,Email,Notes` 表头）。
    Csv,
}

/// 可选的已启用 CardDAV 同步源（供新建联系人「保存位置」选择器与远端标签展示）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteSourceOption {
    pub id: u32,
    pub name: String,
}

/// 联系人编辑/保存目标。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ContactSaveTarget {
    /// 保存到本机 SQLite `user_contacts`。
    #[default]
    Local,
    /// 同步保存到指定已启用 CardDAV 源；`existing_href` 非空表示更新已有远端联系人。
    Remote {
        source_id: u32,
        existing_href: Option<String>,
        existing_etag: Option<String>,
    },
}

/// 联系人页事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContactsEvent {
    /// 搜索框文本变化（完整当前值）。
    QueryChanged(String),
    /// 请求给指定邮箱写信。
    ComposeTo(String),
    /// F-5 保存联系人（`id == None` 表示新建；校验已在组件内完成）。
    SaveContact {
        id: Option<u32>,
        email: String,
        display_name: String,
        notes: String,
        phone: String,
        organization: String,
        job_title: String,
        birthday: String,
        groups: Vec<String>,
    },
    /// 保存远端 CardDAV 联系人（`existing_href` 为空表示新建并回写服务器）。
    SaveRemoteContact {
        source_id: u32,
        existing_href: Option<String>,
        existing_etag: Option<String>,
        email: String,
        display_name: String,
        notes: String,
        phone: String,
        organization: String,
        job_title: String,
        birthday: String,
        groups: Vec<String>,
    },
    /// F-5 删除自定义联系人（参数为 user_contacts 行 ID）。
    DeleteContact(u32),
    /// 删除远端 CardDAV 联系人（回写服务器并同步清理本地缓存）。
    DeleteRemoteContact {
        source_id: u32,
        href: String,
        etag: Option<String>,
    },
    /// F-5 请求导入 vCard / CSV 文件（对话框由集成者打开）。
    ImportContacts,
    /// F-5 请求把当前列表导出为 vCard / CSV。
    ExportContacts {
        kind: ContactExportKind,
        items: Vec<KnownContact>,
    },
}

/// 编辑表单 8 个字段的快照，用于预填与脏表单比对。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct EditorSnapshot {
    email: String,
    name: String,
    phone: String,
    organization: String,
    job_title: String,
    birthday: String,
    groups: String,
    notes: String,
}

impl EditorSnapshot {
    fn from_contact(contact: &KnownContact) -> Self {
        Self {
            email: contact.email.clone(),
            name: contact.name.clone(),
            phone: contact.phone.clone(),
            organization: contact.organization.clone(),
            job_title: contact.job_title.clone(),
            birthday: contact.birthday.clone(),
            groups: contact.groups.join(", "),
            notes: contact.notes.clone(),
        }
    }

    fn from_aggregated_contact(contact: &KnownContact) -> Self {
        Self {
            email: contact.email.trim().to_string(),
            name: contact.name.trim().to_string(),
            ..Self::default()
        }
    }
}

/// 打开编辑弹窗时的初始焦点目标。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditorInitialFocus {
    Email,
    Name,
}

fn editor_initial_focus(initial: &EditorSnapshot) -> EditorInitialFocus {
    if initial.email.trim().is_empty() {
        EditorInitialFocus::Email
    } else {
        EditorInitialFocus::Name
    }
}

fn custom_contact_editor_id(contact: &KnownContact) -> Option<u32> {
    (contact.custom && contact.id > 0).then_some(contact.id)
}

fn remote_contact_source_id(contact: &KnownContact) -> Option<u32> {
    if contact.remote_synced {
        contact.remote_source_id
    } else {
        None
    }
}

fn remote_edit_target(contact: &KnownContact) -> Option<ContactSaveTarget> {
    let source_id = remote_contact_source_id(contact)?;
    let trimmed_href = contact.remote_href.trim();
    if trimmed_href.is_empty() {
        return None;
    }
    let existing_href = Some(trimmed_href.to_string());
    let existing_etag = {
        let trimmed = contact.remote_etag.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    };
    Some(ContactSaveTarget::Remote {
        source_id,
        existing_href,
        existing_etag,
    })
}

fn email_conflicts_with_existing(
    contacts: &[KnownContact],
    email: &str,
    editor_id: Option<u32>,
    target: &ContactSaveTarget,
) -> bool {
    contacts.iter().any(|c| {
        if !c.email.eq_ignore_ascii_case(email) {
            return false;
        }
        match target {
            ContactSaveTarget::Local => c.id != editor_id.unwrap_or(0),
            ContactSaveTarget::Remote {
                source_id,
                existing_href: Some(href),
                ..
            } => {
                let is_self = c.remote_synced
                    && c.remote_source_id == Some(*source_id)
                    && !href.is_empty()
                    && c.remote_href == *href;
                if is_self {
                    false
                } else {
                    c.id != 0 || (c.remote_synced && c.remote_source_id == Some(*source_id))
                }
            }
            ContactSaveTarget::Remote {
                source_id,
                existing_href: None,
                ..
            } => c.remote_synced && c.remote_source_id == Some(*source_id),
        }
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PendingDelete {
    Local {
        id: u32,
        name: String,
        email: String,
    },
    Remote {
        source_id: u32,
        href: String,
        etag: Option<String>,
        name: String,
        email: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseTrigger {
    BackdropOrCancel,
    Escape,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditorCloseAction {
    CloseImmediately,
    PromptDiscard,
    HideDiscardPrompt,
}

fn resolve_editor_close_action(
    is_dirty: bool,
    confirm_discard: bool,
    trigger: CloseTrigger,
) -> EditorCloseAction {
    if !is_dirty {
        EditorCloseAction::CloseImmediately
    } else if !confirm_discard {
        EditorCloseAction::PromptDiscard
    } else {
        match trigger {
            CloseTrigger::BackdropOrCancel => EditorCloseAction::PromptDiscard,
            CloseTrigger::Escape => EditorCloseAction::HideDiscardPrompt,
        }
    }
}

/// F-5 新建 / 编辑联系人的模态表单状态。
struct ContactEditor {
    /// 编辑的自定义联系人行 ID；`None` 表示新建或远端编辑。
    id: Option<u32>,
    /// 保存目标（本机通讯录或指定 CardDAV 源）。
    target: ContactSaveTarget,
    /// 是否在表单中展示「保存位置」选择器（仅新建且存在已启用 CardDAV 源时为 true）。
    show_target_picker: bool,
    name_input: gpui_kit::Entity<InputState>,
    email_input: gpui_kit::Entity<InputState>,
    phone_input: gpui_kit::Entity<InputState>,
    org_input: gpui_kit::Entity<InputState>,
    title_input: gpui_kit::Entity<InputState>,
    birthday_input: gpui_kit::Entity<InputState>,
    groups_input: gpui_kit::Entity<InputState>,
    notes_input: gpui_kit::Entity<InputState>,
    initial: EditorSnapshot,
    current: EditorSnapshot,
    confirm_discard: bool,
    /// 校验错误提示（邮箱为空 / 缺少 @ / 重复）。
    error: Option<SharedString>,
}

impl ContactEditor {
    fn is_dirty(&self) -> bool {
        self.current != self.initial
    }
}

#[derive(Clone, Debug)]
struct ContactsFeedback {
    ok: bool,
    message: SharedString,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContactBadgeKind {
    Custom,
    Cloud,
    Count(usize),
}

impl ContactBadgeKind {
    fn label(self) -> SharedString {
        match self {
            Self::Custom => SharedString::from(tr("自定义", "Custom")),
            Self::Cloud => SharedString::from(tr("云端", "Cloud")),
            Self::Count(n) => SharedString::from(n.to_string()),
        }
    }
}

/// 预计算的联系人列表虚拟行视图模型，避免滚动/重绘热路径重复构造字符串。
#[derive(Clone, Debug, PartialEq, Eq)]
struct ContactRowViewModel {
    contact_ix: usize,
    name: SharedString,
    email: SharedString,
    custom: bool,
    badge: ContactBadgeKind,
}

/// 联系人视图状态（独立 Entity，由 HylkiApp 挂载）。
pub struct ContactsState {
    focus_handle: FocusHandle,
    scroll_handle: UniformListScrollHandle,
    search_input: gpui_kit::Entity<InputState>,
    /// 当前搜索词。
    query: String,
    /// WP-10 当前选中的分组筛选（`None` = 全部）。
    selected_group: Option<String>,
    /// 集成者注入的联系人（set_contacts 时按自定义优先 + 邮件数降序排列）。
    contacts: Vec<KnownContact>,
    /// 缓存排序去重后的分组列表（仅在 set_contacts 时重算）。
    cached_groups: Vec<String>,
    /// 缓存当前搜索/分组过滤后的联系人下标列表（指向 `contacts`）。
    cached_visible: Vec<usize>,
    /// 预计算的虚拟列表行视图模型（与 `cached_visible` 同步重建）。
    cached_rows: Vec<ContactRowViewModel>,
    /// 当前选中的联系人下标（指向过滤后的列表）。
    selected: usize,
    /// F-5 演示模式（CRUD 与导入按钮禁用）。
    demo_mode: bool,
    /// F-5 当前打开的新建 / 编辑表单（`None` 表示未打开）。
    editor: Option<ContactEditor>,
    /// F-5 待确认删除的联系人（区分本机与远端 CardDAV）。
    confirm_delete: Option<PendingDelete>,
    /// 当前已启用的 CardDAV 同步源列表（供新建弹窗「保存位置」选择器使用）。
    remote_sources: Vec<RemoteSourceOption>,
    /// 导入/导出及局部操作反馈。
    feedback: Option<ContactsFeedback>,
    /// 联系人自定义照片操作反馈 `(成功与否, 提示文本)`。
    photo_feedback: Option<(bool, SharedString)>,
    /// 正在打开照片文件选择器或执行保存/删除，防止重复弹出对话框。
    photo_busy: bool,
}

impl EventEmitter<ContactsEvent> for ContactsState {}

impl ContactsState {
    pub fn new(window: &mut gpui_kit::Window, cx: &mut Context<Self>) -> Self {
        let search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(tr(
                "搜索姓名、邮箱、组织或分组...",
                "Search name, email, org, or group...",
            ))
        });
        cx.subscribe(&search_input, |this, input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                let query = input.read(cx).value().to_string();
                this.query = query.clone();
                this.rebuild_visible_cache();
                this.select_index(0);
                this.confirm_delete = None;
                cx.emit(ContactsEvent::QueryChanged(query));
                cx.notify();
            }
        })
        .detach();
        Self {
            focus_handle: cx.focus_handle(),
            scroll_handle: UniformListScrollHandle::new(),
            search_input,
            query: String::new(),
            selected_group: None,
            contacts: Vec::new(),
            cached_groups: Vec::new(),
            cached_visible: Vec::new(),
            cached_rows: Vec::new(),
            selected: 0,
            demo_mode: false,
            editor: None,
            confirm_delete: None,
            remote_sources: Vec::new(),
            feedback: None,
            photo_feedback: None,
            photo_busy: false,
        }
    }

    /// 注入联系人列表；内部按自定义优先 + 往来邮件数降序排序，并按稳定标识保留选中项。
    pub fn set_contacts(&mut self, items: Vec<KnownContact>) {
        let prev_identity = self.selected_identity();
        self.contacts = sort_contacts_desc(items);
        self.cached_groups = compute_all_groups(&self.contacts);
        if let Some(ref g) = self.selected_group {
            if !self.cached_groups.iter().any(|cg| cg == g) {
                self.selected_group = None;
            }
        }
        self.rebuild_visible_cache();
        let next =
            resolve_selected_index(&self.contacts, &self.cached_visible, prev_identity.as_ref());
        self.select_index(next);
    }

    /// 注入演示模式标记（CRUD / 导入按钮禁用，与全局 demo 惯例一致）。
    pub fn set_demo_mode(&mut self, demo: bool) {
        self.demo_mode = demo;
    }

    /// 注入已启用的 CardDAV 通讯录源（用于新建弹窗「保存位置」选择器与远端标签展示）。
    pub fn set_remote_sources(&mut self, sources: Vec<RemoteSourceOption>) {
        self.remote_sources = sources;
    }

    pub fn set_feedback(&mut self, ok: bool, message: impl Into<SharedString>) {
        self.feedback = Some(ContactsFeedback {
            ok,
            message: message.into(),
        });
    }

    pub fn dismiss_overlay(&mut self) -> bool {
        if self.editor.is_some() {
            self.request_close_editor(CloseTrigger::Escape);
            return true;
        }
        self.confirm_delete.take().is_some()
    }

    fn request_close_editor(&mut self, trigger: CloseTrigger) {
        let Some(ed) = self.editor.as_mut() else {
            return;
        };
        match resolve_editor_close_action(ed.is_dirty(), ed.confirm_discard, trigger) {
            EditorCloseAction::CloseImmediately => {
                self.editor = None;
            }
            EditorCloseAction::PromptDiscard => {
                ed.confirm_discard = true;
            }
            EditorCloseAction::HideDiscardPrompt => {
                ed.confirm_discard = false;
            }
        }
    }

    fn subscribe_editor_field(
        input: &gpui_kit::Entity<InputState>,
        window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
        update_field: impl Fn(&mut EditorSnapshot, String) + 'static,
    ) {
        cx.subscribe_in(
            input,
            window,
            move |this, input, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    let value = input.read(cx).value().to_string();
                    let mut needs_notify = false;
                    if let Some(ref mut ed) = this.editor {
                        update_field(&mut ed.current, value);
                        if ed.confirm_discard {
                            ed.confirm_discard = false;
                            needs_notify = true;
                        }
                    }
                    let should_revalidate = this.editor.as_ref().is_some_and(|e| e.error.is_some());
                    if should_revalidate {
                        let err = this.validate_editor_email(cx);
                        if let Some(ref mut ed) = this.editor {
                            ed.error = err;
                        }
                        needs_notify = true;
                    }
                    if needs_notify {
                        cx.notify();
                    }
                }
                InputEvent::PressEnter { .. } if this.editor.is_some() => {
                    this.submit_editor(window, cx);
                }
                _ => {}
            },
        )
        .detach();
    }

    fn init_editor(
        &mut self,
        id: Option<u32>,
        target: ContactSaveTarget,
        show_target_picker: bool,
        initial: EditorSnapshot,
        window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        self.confirm_delete = None;
        let make = |placeholder: &'static str,
                    initial_val: &str,
                    window: &mut gpui_kit::Window,
                    cx: &mut Context<Self>| {
            let val = initial_val.to_string();
            cx.new(|cx| {
                let state = InputState::new(window, cx).placeholder(placeholder);
                if val.is_empty() {
                    state
                } else {
                    state.default_value(val)
                }
            })
        };
        let email_input = make(
            tr(
                "邮箱地址（必填，如 user@example.com）",
                "Email address (required, e.g. user@example.com)",
            ),
            &initial.email,
            window,
            cx,
        );
        let name_input = make(
            tr("显示名称（可选）", "Display name (optional)"),
            &initial.name,
            window,
            cx,
        );
        let phone_input = make(
            tr("电话号码（可选）", "Phone number (optional)"),
            &initial.phone,
            window,
            cx,
        );
        let org_input = make(
            tr("公司 / 组织（可选）", "Company / Organization (optional)"),
            &initial.organization,
            window,
            cx,
        );
        let title_input = make(
            tr("职位（可选）", "Job title (optional)"),
            &initial.job_title,
            window,
            cx,
        );
        let birthday_input = make(
            tr("生日，如 1995-01-02", "Birthday, e.g. 1995-01-02"),
            &initial.birthday,
            window,
            cx,
        );
        let groups_input = make(
            tr(
                "分组标签，逗号分隔（如 工作, 客户）",
                "Groups, comma-separated (e.g. Work, Clients)",
            ),
            &initial.groups,
            window,
            cx,
        );
        let notes_input = make(
            tr("备注（可选）", "Notes (optional)"),
            &initial.notes,
            window,
            cx,
        );

        Self::subscribe_editor_field(&email_input, window, cx, |s, v| s.email = v);
        Self::subscribe_editor_field(&name_input, window, cx, |s, v| s.name = v);
        Self::subscribe_editor_field(&phone_input, window, cx, |s, v| s.phone = v);
        Self::subscribe_editor_field(&org_input, window, cx, |s, v| s.organization = v);
        Self::subscribe_editor_field(&title_input, window, cx, |s, v| s.job_title = v);
        Self::subscribe_editor_field(&birthday_input, window, cx, |s, v| s.birthday = v);
        Self::subscribe_editor_field(&groups_input, window, cx, |s, v| s.groups = v);
        Self::subscribe_editor_field(&notes_input, window, cx, |s, v| s.notes = v);

        match editor_initial_focus(&initial) {
            EditorInitialFocus::Email => email_input.update(cx, |s, cx| s.focus(window, cx)),
            EditorInitialFocus::Name => name_input.update(cx, |s, cx| s.focus(window, cx)),
        }

        self.editor = Some(ContactEditor {
            id,
            target,
            show_target_picker,
            name_input,
            email_input,
            phone_input,
            org_input,
            title_input,
            birthday_input,
            groups_input,
            notes_input,
            current: initial.clone(),
            initial,
            confirm_discard: false,
            error: None,
        });
        cx.notify();
    }

    fn set_editor_target(&mut self, target: ContactSaveTarget, cx: &mut Context<Self>) {
        let should_revalidate = if let Some(ref mut ed) = self.editor {
            ed.target = target;
            ed.error.is_some()
        } else {
            return;
        };
        if should_revalidate {
            let err = self.validate_editor_email(cx);
            if let Some(ref mut ed) = self.editor {
                ed.error = err;
            }
        }
        cx.notify();
    }

    fn validate_editor_email(&self, cx: &Context<Self>) -> Option<SharedString> {
        let editor = self.editor.as_ref()?;
        let email = editor.email_input.read(cx).value().trim().to_string();
        if email.is_empty() || !email.contains('@') {
            Some(SharedString::from(tr(
                "请填写有效的邮箱地址（需包含 @）",
                "Please enter a valid email address (must contain @)",
            )))
        } else if email_conflicts_with_existing(&self.contacts, &email, editor.id, &editor.target) {
            Some(SharedString::from(if current_locale() == UiLocale::EnUs {
                format!("A contact with email {email} already exists")
            } else {
                format!("已存在邮箱为 {email} 的联系人")
            }))
        } else {
            None
        }
    }

    /// 打开新建联系人表单。
    fn open_new_editor(&mut self, window: &mut gpui_kit::Window, cx: &mut Context<Self>) {
        let show_picker = !self.remote_sources.is_empty();
        self.init_editor(
            None,
            ContactSaveTarget::Local,
            show_picker,
            EditorSnapshot::default(),
            window,
            cx,
        );
    }

    /// 打开编辑联系人表单（预填当前值）。
    fn open_edit_editor(
        &mut self,
        contact: &KnownContact,
        window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        self.init_editor(
            custom_contact_editor_id(contact),
            ContactSaveTarget::Local,
            false,
            EditorSnapshot::from_contact(contact),
            window,
            cx,
        );
    }

    /// 打开远端 CardDAV 联系人编辑表单（提交后同步至服务器）。
    fn open_remote_edit_editor(
        &mut self,
        contact: &KnownContact,
        window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        let Some(target) = remote_edit_target(contact) else {
            return;
        };
        self.init_editor(
            None,
            target,
            false,
            EditorSnapshot::from_contact(contact),
            window,
            cx,
        );
    }

    /// 从非自定义聚合联系人预填姓名与邮箱打开新建弹窗。
    fn open_new_from_aggregated(
        &mut self,
        contact: &KnownContact,
        window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) {
        let show_picker = !self.remote_sources.is_empty();
        self.init_editor(
            None,
            ContactSaveTarget::Local,
            show_picker,
            EditorSnapshot::from_aggregated_contact(contact),
            window,
            cx,
        );
    }

    /// 校验并提交表单：邮箱必填、需含 @、不得与其它联系人重复；失败就地提示并聚焦异常字段。
    fn submit_editor(&mut self, window: &mut gpui_kit::Window, cx: &mut Context<Self>) {
        if let Some(err) = self.validate_editor_email(cx) {
            if let Some(editor) = self.editor.as_mut() {
                editor.error = Some(err);
                editor.confirm_discard = false;
                let email_input = editor.email_input.clone();
                email_input.update(cx, |s, cx| s.focus(window, cx));
            }
            cx.notify();
            return;
        }
        let Some(editor) = self.editor.as_ref() else {
            return;
        };
        let email = editor.email_input.read(cx).value().trim().to_string();
        let name = editor.name_input.read(cx).value().trim().to_string();
        let phone = editor.phone_input.read(cx).value().trim().to_string();
        let organization = editor.org_input.read(cx).value().trim().to_string();
        let job_title = editor.title_input.read(cx).value().trim().to_string();
        let birthday = editor.birthday_input.read(cx).value().trim().to_string();
        let groups: Vec<String> = editor
            .groups_input
            .read(cx)
            .value()
            .split([',', '，'])
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let notes = editor.notes_input.read(cx).value().trim().to_string();
        let id = editor.id;
        let target = editor.target.clone();
        self.editor = None;
        match target {
            ContactSaveTarget::Local => {
                cx.emit(ContactsEvent::SaveContact {
                    id,
                    email,
                    display_name: name,
                    notes,
                    phone,
                    organization,
                    job_title,
                    birthday,
                    groups,
                });
            }
            ContactSaveTarget::Remote {
                source_id,
                existing_href,
                existing_etag,
            } => {
                cx.emit(ContactsEvent::SaveRemoteContact {
                    source_id,
                    existing_href,
                    existing_etag,
                    email,
                    display_name: name,
                    notes,
                    phone,
                    organization,
                    job_title,
                    birthday,
                    groups: Vec::new(),
                });
            }
        }
        cx.notify();
    }

    fn selected_identity(&self) -> Option<ContactIdentity> {
        if self.cached_visible.is_empty() {
            return None;
        }
        let vis_idx = self.selected.min(self.cached_visible.len() - 1);
        let contact = self.contacts.get(*self.cached_visible.get(vis_idx)?)?;
        Some(ContactIdentity {
            id: contact.id,
            email: contact.email.clone(),
        })
    }

    fn rebuild_visible_cache(&mut self) {
        self.cached_visible =
            compute_visible_indices(&self.contacts, self.selected_group.as_deref(), &self.query);
        self.cached_rows = build_row_view_models(&self.contacts, &self.cached_visible);
    }

    fn select_index(&mut self, ix: usize) {
        let prev_identity = self.selected_identity();
        self.confirm_delete = None;
        if self.cached_rows.is_empty() {
            self.selected = 0;
            if prev_identity.is_some() {
                self.photo_feedback = None;
            }
            return;
        }
        let clamped = ix.min(self.cached_rows.len() - 1);
        self.selected = clamped;
        if self.selected_identity() != prev_identity {
            self.photo_feedback = None;
        }
        self.scroll_handle
            .scroll_to_item(clamped, ScrollStrategy::Nearest);
    }

    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.cached_rows.is_empty() {
            return;
        }
        let max_ix = self.cached_rows.len() - 1;
        let cur = self.selected.min(max_ix) as isize;
        let next = (cur + delta).clamp(0, max_ix as isize) as usize;
        if next != self.selected {
            self.select_index(next);
            cx.notify();
        }
    }

    fn emit_export(&self, kind: ContactExportKind, cx: &mut Context<Self>) {
        let items: Vec<KnownContact> = self
            .cached_visible
            .iter()
            .filter_map(|&ix| self.contacts.get(ix).cloned())
            .collect();
        cx.emit(ContactsEvent::ExportContacts { kind, items });
        cx.notify();
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ContactIdentity {
    id: u32,
    email: String,
}

/// 收集并去重排序所有非空分组标签（O(N·G log G)）。
fn compute_all_groups(contacts: &[KnownContact]) -> Vec<String> {
    let mut set: BTreeSet<&str> = BTreeSet::new();
    for c in contacts {
        for g in &c.groups {
            if !g.is_empty() {
                set.insert(g.as_str());
            }
        }
    }
    set.into_iter().map(str::to_string).collect()
}

/// 计算匹配当前分组与搜索词的联系人下标列表。
fn compute_visible_indices(
    contacts: &[KnownContact],
    selected_group: Option<&str>,
    query: &str,
) -> Vec<usize> {
    let q_lower = query.trim().to_lowercase();
    contacts
        .iter()
        .enumerate()
        .filter(|(_, c)| {
            selected_group.is_none_or(|g| c.groups.iter().any(|cg| cg == g))
                && contact_matches_lower(c, &q_lower)
        })
        .map(|(ix, _)| ix)
        .collect()
}

/// 根据刷新前的稳定标识（优先自定义联系人 `id`，其次大小写无关邮箱）解析新的可见下标。
fn resolve_selected_index(
    contacts: &[KnownContact],
    visible_indices: &[usize],
    prev: Option<&ContactIdentity>,
) -> usize {
    let Some(prev) = prev else {
        return 0;
    };
    if prev.id > 0 {
        if let Some(pos) = visible_indices
            .iter()
            .position(|&ix| contacts.get(ix).is_some_and(|c| c.id == prev.id))
        {
            return pos;
        }
    }
    if !prev.email.is_empty() {
        if let Some(pos) = visible_indices.iter().position(|&ix| {
            contacts
                .get(ix)
                .is_some_and(|c| c.email.eq_ignore_ascii_case(&prev.email))
        }) {
            return pos;
        }
    }
    0
}

/// 自定义联系人优先，其余按往来邮件数降序（同数按姓名升序稳定次序）。
fn sort_contacts_desc(mut items: Vec<KnownContact>) -> Vec<KnownContact> {
    items.sort_by(|a, b| {
        b.custom
            .cmp(&a.custom)
            .then_with(|| b.message_count.cmp(&a.message_count))
            .then_with(|| a.name.cmp(&b.name))
    });
    items
}

fn contact_matches_lower(contact: &KnownContact, q_lower: &str) -> bool {
    q_lower.is_empty()
        || contact.name.to_lowercase().contains(q_lower)
        || contact.email.to_lowercase().contains(q_lower)
        || contact.organization.to_lowercase().contains(q_lower)
        || contact.phone.to_lowercase().contains(q_lower)
        || contact
            .groups
            .iter()
            .any(|g| g.to_lowercase().contains(q_lower))
}

/// 搜索词匹配：空串匹配全部；否则忽略大小写的子串匹配姓名、邮箱、组织、电话或分组。
#[cfg(test)]
fn contact_matches(contact: &KnownContact, query: &str) -> bool {
    contact_matches_lower(contact, &query.trim().to_lowercase())
}

fn build_row_view_models(
    contacts: &[KnownContact],
    visible_indices: &[usize],
) -> Vec<ContactRowViewModel> {
    visible_indices
        .iter()
        .filter_map(|&contact_ix| {
            let contact = contacts.get(contact_ix)?;
            let badge = if contact.custom {
                ContactBadgeKind::Custom
            } else if remote_contact_source_id(contact).is_some() && contact.message_count == 0 {
                ContactBadgeKind::Cloud
            } else {
                ContactBadgeKind::Count(contact.message_count)
            };
            Some(ContactRowViewModel {
                contact_ix,
                name: SharedString::from(contact.name.clone()),
                email: SharedString::from(contact.email.clone()),
                custom: contact.custom,
                badge,
            })
        })
        .collect()
}

/// 联系人行（头像 + 姓名/邮箱 + 邮件数胶囊）。
fn contact_row(
    ix: usize,
    row: &ContactRowViewModel,
    is_selected: bool,
    p: &crate::theme::HylkiPalette,
) -> Stateful<Div> {
    let (text, muted_fg, accent, accent_fg, accent_soft) =
        (p.text, p.text_muted, p.accent, p.accent_fg, p.accent_soft());
    h_flex()
        .id(("contact-row", ix))
        .h(px(ROW_HEIGHT))
        .mx_2()
        .px_2()
        .gap_2()
        .items_center()
        .rounded(px(8.0))
        .cursor_pointer()
        .when(!is_selected, |el| el.hover(move |s| s.bg(accent_soft)))
        // 选中联系人：实心 accent 底 + accent_fg 字，无常驻边框（复刻原版 row:selected）。
        .when(is_selected, |el| el.bg(accent))
        .child(avatar::avatar(&row.name, &row.email, 32.0))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_0p5()
                .child(
                    div()
                        .text_sm()
                        .font_weight(if is_selected {
                            gpui_kit::FontWeight::SEMIBOLD
                        } else {
                            gpui_kit::FontWeight::MEDIUM
                        })
                        // 选中行整体使用 accent_fg 字（原版选中行全部前景取 accent 前景）。
                        .text_color(if is_selected { accent_fg } else { text })
                        .truncate()
                        .child(row.name.clone()),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(if is_selected { accent_fg } else { muted_fg })
                        .truncate()
                        .child(row.email.clone()),
                ),
        )
        .child(
            div()
                .rounded_full()
                .px_1p5()
                .h(px(18.0))
                .min_w(px(20.0))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .text_xs()
                .when(is_selected, |pill| pill.bg(accent).text_color(accent_fg))
                .when(!is_selected, |pill| {
                    pill.bg(accent_soft).text_color(muted_fg)
                })
                // F-5：自定义联系人以「自定义」徽标标注来源（替代邮件数胶囊）。
                .child(row.badge.label()),
        )
}

impl Render for ContactsState {
    fn render(
        &mut self,
        _window: &mut gpui_kit::Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        // 避坑清单第 4 条：render 开头先把语义色 Copy 成局部变量。
        let p = crate::theme::current(cx);
        let (canvas, surface, border, text, muted_fg, accent_soft) = (
            p.canvas,
            p.surface,
            p.border,
            p.text,
            p.text_muted,
            p.accent_soft(),
        );

        let visible_len = self.cached_rows.len();
        let selected = if visible_len == 0 {
            0
        } else {
            self.selected.min(visible_len - 1)
        };
        let selected_contact = self
            .cached_rows
            .get(selected)
            .and_then(|row| self.contacts.get(row.contact_ix));

        // F-5：「导入 ▾」下拉（vCard / CSV 由集成者按文件特征识别）。
        let entity = cx.entity();
        let import_button = Button::new("contact-import")
            .ghost()
            .compact()
            .icon(IconName::Upload)
            .tooltip(tr(
                "导入联系人（vCard / CSV）",
                "Import contacts (vCard / CSV)",
            ))
            .disabled(self.demo_mode)
            .dropdown_menu(move |menu, _, _| {
                let entity = entity.clone();
                menu.item(
                    PopupMenuItem::new(tr(
                        "导入 vCard / CSV 文件...",
                        "Import vCard / CSV File...",
                    ))
                    .on_click(move |_, _, cx| {
                        entity.update(cx, |_this, cx| {
                            cx.emit(ContactsEvent::ImportContacts);
                            cx.notify();
                        });
                    }),
                )
            });

        // F-5：「导出 ▾」下拉，导出当前过滤后的联系人列表（点击时再按需组装）。
        let entity = cx.entity();
        let export_button = Button::new("contact-export")
            .ghost()
            .compact()
            .icon(IconName::Download)
            .disabled(visible_len == 0)
            .tooltip(if visible_len == 0 {
                tr("暂无可导出的联系人", "No contacts to export")
            } else {
                tr("导出联系人", "Export contacts")
            })
            .dropdown_menu(move |menu, _, _| {
                let entity_vcf = entity.clone();
                let entity_csv = entity.clone();
                menu.item(
                    PopupMenuItem::new(tr("导出为 vCard (.vcf)", "Export as vCard (.vcf)"))
                        .on_click(move |_, _, cx| {
                            entity_vcf.update(cx, |this, cx| {
                                this.emit_export(ContactExportKind::Vcard, cx);
                            });
                        }),
                )
                .item(
                    PopupMenuItem::new(tr("导出为 CSV (.csv)", "Export as CSV (.csv)")).on_click(
                        move |_, _, cx| {
                            entity_csv.update(cx, |this, cx| {
                                this.emit_export(ContactExportKind::Csv, cx);
                            });
                        },
                    ),
                )
            });

        let detail_card = match selected_contact {
            None => {
                v_flex()
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .child(
                        Icon::new(IconName::CircleUser)
                            .with_size(px(28.0))
                            .text_color(muted_fg),
                    )
                    .child(div().text_sm().text_color(muted_fg).child(
                        if self.contacts.is_empty() {
                            tr(
                                "暂无联系人（同步邮件后自动聚合）",
                                "No contacts yet (auto-collected after syncing mail)",
                            )
                        } else {
                            tr("无匹配的联系人", "No matching contacts")
                        },
                    ))
            }
            Some(contact) => {
                let name = contact.name.clone();
                let email = contact.email.clone();
                let count = contact.message_count;
                let sent_count = contact.sent_count;
                let notes = contact.notes.clone();
                let phone = contact.phone.clone();
                let organization = contact.organization.clone();
                let job_title = contact.job_title.clone();
                let birthday = contact.birthday.clone();
                let groups = contact.groups.clone();
                let is_custom = contact.custom && contact.id > 0;
                let remote_source_id = remote_contact_source_id(contact);
                let is_remote = remote_source_id.is_some();
                let remote_source_label = remote_source_id.map(|sid| {
                    self.remote_sources
                        .iter()
                        .find(|s| s.id == sid)
                        .map(|s| format!("CardDAV · {}", s.name))
                        .unwrap_or_else(|| "CardDAV".to_string())
                });
                let remote_href = contact.remote_href.trim().to_string();
                let remote_etag = {
                    let t = contact.remote_etag.trim();
                    (!t.is_empty()).then(|| t.to_string())
                };
                let remote_edit_contact = contact.clone();
                let compose_email = email.clone();
                let edit_contact = contact.clone();
                let save_aggregated_contact = contact.clone();
                let delete_id = contact.id;
                let delete_name = contact.name.clone();
                let delete_email = contact.email.clone();
                let remote_delete_name = contact.name.clone();
                let remote_delete_email = contact.email.clone();
                let has_custom_photo = kitemail_mail_core::avatar::contact_photo_path(
                    &kitemail_mail_core::config::data_dir(),
                    &email,
                )
                .is_some();
                let photo_email_set = email.clone();
                let photo_email_clear = email.clone();
                let valid_photo_email =
                    kitemail_mail_core::avatar::contact_photo_hash(&email).is_some();
                let photo_feedback = self.photo_feedback.clone();
                let org_line = match (organization.is_empty(), job_title.is_empty()) {
                    (false, false) => format!("{organization} · {job_title}"),
                    (false, true) => organization,
                    (true, false) => job_title,
                    (true, true) => String::new(),
                };
                v_flex()
                        .w(px(440.0))
                        .max_w_full()
                        .px_5()
                        .py_5()
                        .gap_3()
                        .bg(surface)
                        .rounded(px(12.0))
                        .border_1()
                        .border_color(border)
                        .items_center()
                        .child(avatar::avatar(&name, &email, 56.0))
                        .child(
                            h_flex()
                                .gap_1p5()
                                .items_center()
                                .justify_center()
                                .child(
                                    Button::new("contact-set-photo")
                                        .outline()
                                        .compact()
                                        .label(tr("设置照片", "Set Photo"))
                                        .icon(IconName::Image)
                                        .disabled(self.photo_busy || !valid_photo_email)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if this.photo_busy {
                                                return;
                                            }
                                            this.photo_busy = true;
                                            this.photo_feedback = None;
                                            let target_email = photo_email_set.clone();
                                            cx.notify();
                                            cx.spawn(async move |this, cx| {
                                                let data_dir =
                                                    kitemail_mail_core::config::data_dir();
                                                let email_bg = target_email.clone();
                                                let outcome = cx
                                                    .background_executor()
                                                    .spawn(async move {
                                                        let path = rfd::FileDialog::new()
                                                            .set_title(tr(
                                                                "选择联系人照片",
                                                                "Choose Contact Photo",
                                                            ))
                                                            .add_filter(
                                                                tr("图片文件", "Image Files"),
                                                                &[
                                                                    "png", "jpg", "jpeg", "webp",
                                                                    "gif", "bmp",
                                                                ],
                                                            )
                                                            .pick_file()?;
                                                        Some(
                                                            kitemail_mail_core::avatar::save_contact_photo_from_file(
                                                                &data_dir,
                                                                &email_bg,
                                                                &path,
                                                            ),
                                                        )
                                                    })
                                                    .await;
                                                let _ = this.update(cx, |this, cx| {
                                                    this.photo_busy = false;
                                                    if let Some(res) = outcome {
                                                        let same_contact = this
                                                            .selected_identity()
                                                            .is_some_and(|id| {
                                                                id.email.eq_ignore_ascii_case(
                                                                    &target_email,
                                                                )
                                                            });
                                                        match res {
                                                            Ok(_) => {
                                                                avatar::invalidate_contact_photo(
                                                                    &target_email,
                                                                );
                                                                if same_contact {
                                                                    this.photo_feedback = Some((
                                                                        true,
                                                                        SharedString::from(tr(
                                                                            "已更新联系人照片",
                                                                            "Contact photo updated",
                                                                        )),
                                                                    ));
                                                                }
                                                            }
                                                            Err(err) => {
                                                                if same_contact {
                                                                    this.photo_feedback = Some((
                                                                        false,
                                                                        SharedString::from(err),
                                                                    ));
                                                                }
                                                            }
                                                        }
                                                    }
                                                    cx.notify();
                                                });
                                            })
                                            .detach();
                                        })),
                                )
                                .when(has_custom_photo, |el| {
                                    el.child(
                                        Button::new("contact-clear-photo")
                                            .ghost()
                                            .compact()
                                            .label(tr("清除照片", "Remove Photo"))
                                            .icon(IconName::Trash)
                                            .disabled(self.photo_busy)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if this.photo_busy {
                                                    return;
                                                }
                                                this.photo_busy = true;
                                                this.photo_feedback = None;
                                                let target_email = photo_email_clear.clone();
                                                cx.notify();
                                                cx.spawn(async move |this, cx| {
                                                    let data_dir =
                                                        kitemail_mail_core::config::data_dir();
                                                    let email_bg = target_email.clone();
                                                    let res = cx
                                                        .background_executor()
                                                        .spawn(async move {
                                                            kitemail_mail_core::avatar::delete_contact_photo(
                                                                &data_dir,
                                                                &email_bg,
                                                            )
                                                        })
                                                        .await;
                                                    let _ = this.update(cx, |this, cx| {
                                                        this.photo_busy = false;
                                                        let same_contact = this
                                                            .selected_identity()
                                                            .is_some_and(|id| {
                                                                id.email.eq_ignore_ascii_case(
                                                                    &target_email,
                                                                )
                                                            });
                                                        match res {
                                                            Ok(_) => {
                                                                avatar::invalidate_contact_photo(
                                                                    &target_email,
                                                                );
                                                                if same_contact {
                                                                    this.photo_feedback = Some((
                                                                        true,
                                                                        SharedString::from(tr(
                                                                            "已清除联系人照片",
                                                                            "Contact photo removed",
                                                                        )),
                                                                    ));
                                                                }
                                                            }
                                                            Err(err) => {
                                                                if same_contact {
                                                                    this.photo_feedback = Some((
                                                                        false,
                                                                        SharedString::from(err),
                                                                    ));
                                                                }
                                                            }
                                                        }
                                                        cx.notify();
                                                    });
                                                })
                                                .detach();
                                            })),
                                    )
                                }),
                        )
                        .when_some(photo_feedback, |el, (ok, msg)| {
                            el.child(
                                div()
                                    .text_xs()
                                    .text_color(if ok { muted_fg } else { p.danger })
                                    .child(msg),
                            )
                        })
                        .child(
                            div()
                                .text_base()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(text)
                                .child(SharedString::from(name)),
                        )
                        .child(
                            div()
                                .text_sm()
                                .text_color(muted_fg)
                                .child(SharedString::from(email)),
                        )
                        .child(
                            h_flex()
                                .gap_1p5()
                                .items_center()
                                .flex_wrap()
                                .justify_center()
                                .child(
                                    Icon::new(IconName::Mail)
                                        .with_size(px(14.0))
                                        .text_color(muted_fg),
                                )
                                .when(is_custom, |el| {
                                    // F-5：自定义联系人展示来源徽标。
                                    el.child(
                                        div()
                                            .rounded_full()
                                            .px_1p5()
                                            .bg(accent_soft)
                                            .text_xs()
                                            .text_color(muted_fg)
                                            .child(tr("自定义", "Custom")),
                                    )
                                })
                                .when_some(remote_source_label, |el, label| {
                                    el.child(
                                        div()
                                            .rounded_full()
                                            .px_1p5()
                                            .bg(accent_soft)
                                            .text_xs()
                                            .text_color(muted_fg)
                                            .child(SharedString::from(label)),
                                    )
                                })
                                .child(div().text_xs().text_color(muted_fg).child(
                                    SharedString::from(if current_locale() == UiLocale::EnUs {
                                        format!("{count} exchanged · {sent_count} sent")
                                    } else {
                                        format!("往来 {count} 封 · 发信 {sent_count} 封")
                                    }),
                                )),
                        )
                        .when(!groups.is_empty(), |el| {
                            el.child(h_flex().gap_1().flex_wrap().justify_center().children(
                                groups.into_iter().map(|g| {
                                    div()
                                        .rounded_full()
                                        .px_2()
                                        .py_0p5()
                                        .bg(accent_soft)
                                        .text_xs()
                                        .text_color(text)
                                        .child(SharedString::from(g))
                                }),
                            ))
                        })
                        .when(
                            !phone.is_empty()
                                || !org_line.is_empty()
                                || !birthday.is_empty()
                                || !notes.is_empty(),
                            |el| {
                                el.child(
                                    v_flex()
                                        .w_full()
                                        .p_3()
                                        .gap_1p5()
                                        .rounded(px(8.0))
                                        .border_1()
                                        .border_color(border)
                                        .when(!org_line.is_empty(), |card| {
                                            card.child(
                                                h_flex()
                                                    .justify_between()
                                                    .gap_2()
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(muted_fg)
                                                            .child(tr("组织 / 职位", "Organization / Title")),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(text)
                                                            .child(SharedString::from(org_line)),
                                                    ),
                                            )
                                        })
                                        .when(!phone.is_empty(), |card| {
                                            card.child(
                                                h_flex()
                                                    .justify_between()
                                                    .gap_2()
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(muted_fg)
                                                            .child(tr("电话", "Phone")),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(text)
                                                            .child(SharedString::from(phone)),
                                                    ),
                                            )
                                        })
                                        .when(!birthday.is_empty(), |card| {
                                            card.child(
                                                h_flex()
                                                    .justify_between()
                                                    .gap_2()
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(muted_fg)
                                                            .child(tr("生日", "Birthday")),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(text)
                                                            .child(SharedString::from(birthday)),
                                                    ),
                                            )
                                        })
                                        .when(!notes.is_empty(), |card| {
                                            card.child(
                                                h_flex()
                                                    .justify_between()
                                                    .gap_2()
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(muted_fg)
                                                            .child(tr("备注", "Notes")),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(text)
                                                            .child(SharedString::from(notes)),
                                                    ),
                                            )
                                        }),
                                )
                            },
                        )
                        .child(
                            Button::new("contact-compose")
                                .primary()
                                .label(tr("给 TA 写信", "Send Email"))
                                .icon(IconName::Mail)
                                .rounded(px(8.0))
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.emit(ContactsEvent::ComposeTo(compose_email.clone()));
                                    cx.notify();
                                })),
                        )
                        // F-5：自定义联系人的「编辑 / 删除」；删除带内联二次确认；
                        // demo 模式禁用。
                        .when(is_custom, |el| {
                            let confirming_delete = matches!(
                                &self.confirm_delete,
                                Some(PendingDelete::Local { id, .. }) if *id == delete_id
                            );
                            let delete_target = if delete_name.trim().is_empty() {
                                delete_email.clone()
                            } else {
                                format!("{delete_name} ({delete_email})")
                            };
                            let confirm_bar = h_flex()
                                .gap_1p5()
                                .items_center()
                                .child(div().text_xs().text_color(text).child(SharedString::from(
                                    if current_locale() == UiLocale::EnUs {
                                        format!("Delete \"{delete_target}\"?")
                                    } else {
                                        format!("确认删除「{delete_target}」？")
                                    },
                                )))
                                .child(
                                    Button::new("contact-delete-no")
                                        .outline()
                                        .compact()
                                        .label(tr("取消", "Cancel"))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.confirm_delete = None;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new("contact-delete-yes")
                                        .danger()
                                        .compact()
                                        .label(tr("确认删除", "Delete"))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.confirm_delete = None;
                                            cx.emit(ContactsEvent::DeleteContact(delete_id));
                                            cx.notify();
                                        })),
                                );
                            let action_bar = h_flex()
                                .gap_1p5()
                                .items_center()
                                .child(
                                    Button::new("contact-edit")
                                        .outline()
                                        .compact()
                                        .label(tr("编辑", "Edit"))
                                        .icon(IconName::Pencil)
                                        .disabled(self.demo_mode)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.open_edit_editor(&edit_contact, window, cx);
                                        })),
                                )
                                .child(
                                    Button::new("contact-delete")
                                        .outline()
                                        .compact()
                                        .label(tr("删除", "Delete"))
                                        .icon(IconName::Trash)
                                        .disabled(self.demo_mode)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.confirm_delete = Some(PendingDelete::Local {
                                                id: delete_id,
                                                name: delete_name.clone(),
                                                email: delete_email.clone(),
                                            });
                                            cx.notify();
                                        })),
                                );
                            el.child(if confirming_delete {
                                confirm_bar
                            } else {
                                action_bar
                            })
                        })
                        .when_some(remote_source_id, |el, sid| {
                            let confirming_remote_delete = matches!(
                                &self.confirm_delete,
                                Some(PendingDelete::Remote { source_id, href, .. })
                                    if *source_id == sid && *href == remote_href
                            );
                            let delete_target = if remote_delete_name.trim().is_empty() {
                                remote_delete_email.clone()
                            } else {
                                format!("{remote_delete_name} ({remote_delete_email})")
                            };
                            let confirm_href = remote_href.clone();
                            let confirm_etag = remote_etag.clone();
                            let ask_href = remote_href.clone();
                            let ask_etag = remote_etag.clone();
                            let can_delete_remote = !self.demo_mode && !remote_href.is_empty();
                            let confirm_bar = h_flex()
                                .gap_1p5()
                                .flex_wrap()
                                .items_center()
                                .justify_center()
                                .child(div().text_xs().text_color(text).child(SharedString::from(
                                    if current_locale() == UiLocale::EnUs {
                                        format!("Delete \"{delete_target}\" from server?")
                                    } else {
                                        format!("确认从服务器删除「{delete_target}」？")
                                    },
                                )))
                                .child(
                                    Button::new("contact-remote-delete-no")
                                        .outline()
                                        .compact()
                                        .label(tr("取消", "Cancel"))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.confirm_delete = None;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new("contact-remote-delete-yes")
                                        .danger()
                                        .compact()
                                        .label(tr("确认删除", "Delete"))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.confirm_delete = None;
                                            cx.emit(ContactsEvent::DeleteRemoteContact {
                                                source_id: sid,
                                                href: confirm_href.clone(),
                                                etag: confirm_etag.clone(),
                                            });
                                            cx.notify();
                                        })),
                                );
                            let action_bar = h_flex()
                                .gap_1p5()
                                .flex_wrap()
                                .items_center()
                                .justify_center()
                                .child(
                                    Button::new("contact-remote-edit")
                                        .outline()
                                        .compact()
                                        .label(tr("编辑（同步至服务器）", "Edit (Sync to Server)"))
                                        .icon(IconName::Pencil)
                                        .disabled(self.demo_mode || remote_href.is_empty())
                                        .when(remote_href.is_empty(), |b| {
                                            b.tooltip(tr(
                                                "缺少远端资源地址，请先刷新通讯录",
                                                "Missing remote address; refresh contacts first",
                                            ))
                                        })
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.open_remote_edit_editor(
                                                &remote_edit_contact,
                                                window,
                                                cx,
                                            );
                                        })),
                                )
                                .child(
                                    Button::new("contact-remote-delete")
                                        .outline()
                                        .compact()
                                        .label(tr("删除（同步至服务器）", "Delete (Sync to Server)"))
                                        .icon(IconName::Trash)
                                        .disabled(!can_delete_remote)
                                        .tooltip(if remote_href.is_empty() {
                                            tr(
                                                "缺少远端资源地址，请先刷新通讯录",
                                                "Missing remote address; refresh contacts first",
                                            )
                                        } else {
                                            tr(
                                                "从 CardDAV 服务器删除此联系人",
                                                "Delete this contact from the CardDAV server",
                                            )
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.confirm_delete = Some(PendingDelete::Remote {
                                                source_id: sid,
                                                href: ask_href.clone(),
                                                etag: ask_etag.clone(),
                                                name: remote_delete_name.clone(),
                                                email: remote_delete_email.clone(),
                                            });
                                            cx.notify();
                                        })),
                                );
                            el.child(if confirming_remote_delete {
                                confirm_bar
                            } else {
                                action_bar
                            })
                        })
                        .when(!is_custom && !is_remote, |el| {
                            el.child(
                                Button::new("contact-save-to-book")
                                    .outline()
                                    .compact()
                                    .label(tr("保存到通讯录并编辑", "Save to Contacts & Edit"))
                                    .icon(IconName::UserPlus)
                                    .disabled(self.demo_mode)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_new_from_aggregated(
                                            &save_aggregated_contact,
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                        })
            }
        };

        // F-5：新建 / 编辑联系人表单浮层（遮罩 + 居中卡片，Esc 语义由全局
        // CloseOverlay 处理；有未保存改动时拦截遮罩 / 取消 / Esc 并二次确认）。
        let editor_overlay = if let Some(editor) = self.editor.as_ref() {
            let p = &p;
            let is_new = editor.id.is_none() && matches!(editor.target, ContactSaveTarget::Local);
            let is_remote_target = matches!(editor.target, ContactSaveTarget::Remote { .. });
            let modal_title = if editor.id.is_some() {
                tr("编辑联系人", "Edit Contact")
            } else if matches!(
                editor.target,
                ContactSaveTarget::Remote {
                    existing_href: Some(_),
                    ..
                }
            ) {
                tr(
                    "编辑联系人（同步至服务器）",
                    "Edit Contact (Sync to Server)",
                )
            } else if is_new || matches!(editor.target, ContactSaveTarget::Remote { .. }) {
                tr("新建联系人", "New Contact")
            } else {
                tr("编辑联系人", "Edit Contact")
            };
            let save_label = if is_remote_target {
                tr("保存并同步", "Save & Sync")
            } else {
                tr("保存", "Save")
            };
            let target_picker = if editor.show_target_picker {
                let current_label = match &editor.target {
                    ContactSaveTarget::Local => tr("本机通讯录", "Local Address Book").to_string(),
                    ContactSaveTarget::Remote { source_id, .. } => self
                        .remote_sources
                        .iter()
                        .find(|s| s.id == *source_id)
                        .map(|s| {
                            if current_locale() == UiLocale::EnUs {
                                format!("CardDAV: {}", s.name)
                            } else {
                                format!("CardDAV：{}", s.name)
                            }
                        })
                        .unwrap_or_else(|| format!("CardDAV (#{source_id})")),
                };
                let sources = self.remote_sources.clone();
                let entity = cx.entity();
                Some(
                    v_flex()
                        .gap_1()
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.text_muted)
                                .child(tr("保存位置", "Save Location")),
                        )
                        .child(
                            Button::new("contact-editor-target")
                                .outline()
                                .compact()
                                .w_full()
                                .label(SharedString::from(current_label))
                                .dropdown_menu(move |menu, _, _| {
                                    let entity_local = entity.clone();
                                    let mut menu = menu.item(
                                        PopupMenuItem::new(tr("本机通讯录", "Local Address Book"))
                                            .on_click(move |_, _, cx| {
                                                entity_local.update(cx, |this, cx| {
                                                    this.set_editor_target(
                                                        ContactSaveTarget::Local,
                                                        cx,
                                                    );
                                                });
                                            }),
                                    );
                                    for src in &sources {
                                        let entity_src = entity.clone();
                                        let sid = src.id;
                                        let label = if current_locale() == UiLocale::EnUs {
                                            format!("CardDAV: {}", src.name)
                                        } else {
                                            format!("CardDAV：{}", src.name)
                                        };
                                        menu = menu.item(PopupMenuItem::new(label).on_click(
                                            move |_, _, cx| {
                                                entity_src.update(cx, |this, cx| {
                                                    this.set_editor_target(
                                                        ContactSaveTarget::Remote {
                                                            source_id: sid,
                                                            existing_href: None,
                                                            existing_etag: None,
                                                        },
                                                        cx,
                                                    );
                                                });
                                            },
                                        ));
                                    }
                                    menu
                                }),
                        ),
                )
            } else {
                None
            };
            let error_text = editor.error.clone();
            let confirm_discard = editor.confirm_discard;
            div()
                .absolute()
                .top(px(0.0))
                .left(px(0.0))
                .size_full()
                .bg(black().opacity(0.4))
                .occlude()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.request_close_editor(CloseTrigger::BackdropOrCancel);
                        cx.notify();
                    }),
                )
                .child(
                    h_flex()
                        .size_full()
                        .min_h_0()
                        .p_4()
                        .items_center()
                        .justify_center()
                        .child(
                            v_flex()
                                .w(px(400.0))
                                .max_w_full()
                                .max_h_full()
                                .overflow_hidden()
                                .bg(p.surface)
                                .rounded(px(12.0))
                                .border_1()
                                .border_color(p.border)
                                .shadow_xl()
                                .p_4()
                                .gap_3()
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation();
                                })
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .text_base()
                                        .font_weight(gpui_kit::FontWeight::BOLD)
                                        .text_color(p.text)
                                        .child(modal_title),
                                )
                                .child(
                                    div().flex_1().min_h_0().overflow_hidden().child(
                                        v_flex()
                                            .id("contact-editor-body")
                                            .size_full()
                                            .overflow_y_scrollbar()
                                            .gap_2()
                                            .when_some(target_picker, |col, picker| {
                                                col.child(picker)
                                            })
                                            .child(
                                                v_flex()
                                                    .gap_1()
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(p.text_muted)
                                                            .child(tr(
                                                                "邮箱（必填）",
                                                                "Email (required)",
                                                            )),
                                                    )
                                                    .child(Input::new(&editor.email_input))
                                                    .when_some(error_text, |col, err| {
                                                        col.child(
                                                            div()
                                                                .text_xs()
                                                                .text_color(p.danger)
                                                                .child(err),
                                                        )
                                                    }),
                                            )
                                            .child(
                                                v_flex()
                                                    .gap_1()
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(p.text_muted)
                                                            .child(tr("显示名称", "Display Name")),
                                                    )
                                                    .child(Input::new(&editor.name_input)),
                                            )
                                            .child(
                                                h_flex()
                                                    .gap_2()
                                                    .child(
                                                        v_flex()
                                                            .flex_1()
                                                            .gap_1()
                                                            .child(
                                                                div()
                                                                    .text_xs()
                                                                    .text_color(p.text_muted)
                                                                    .child(tr("电话", "Phone")),
                                                            )
                                                            .child(Input::new(&editor.phone_input)),
                                                    )
                                                    .child(
                                                        v_flex()
                                                            .flex_1()
                                                            .gap_1()
                                                            .child(
                                                                div()
                                                                    .text_xs()
                                                                    .text_color(p.text_muted)
                                                                    .child(tr("生日", "Birthday")),
                                                            )
                                                            .child(Input::new(
                                                                &editor.birthday_input,
                                                            )),
                                                    ),
                                            )
                                            .child(
                                                h_flex()
                                                    .gap_2()
                                                    .child(
                                                        v_flex()
                                                            .flex_1()
                                                            .gap_1()
                                                            .child(
                                                                div()
                                                                    .text_xs()
                                                                    .text_color(p.text_muted)
                                                                    .child(tr(
                                                                        "组织 / 公司",
                                                                        "Organization / Company",
                                                                    )),
                                                            )
                                                            .child(Input::new(&editor.org_input)),
                                                    )
                                                    .child(
                                                        v_flex()
                                                            .flex_1()
                                                            .gap_1()
                                                            .child(
                                                                div()
                                                                    .text_xs()
                                                                    .text_color(p.text_muted)
                                                                    .child(tr("职位", "Job Title")),
                                                            )
                                                            .child(Input::new(&editor.title_input)),
                                                    ),
                                            )
                                            .when(!is_remote_target, |col| {
                                                col.child(
                                                    v_flex()
                                                        .gap_1()
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .text_color(p.text_muted)
                                                                .child(tr(
                                                                    "分组标签（逗号分隔）",
                                                                    "Groups (comma-separated)",
                                                                )),
                                                        )
                                                        .child(Input::new(&editor.groups_input)),
                                                )
                                            })
                                            .child(
                                                v_flex()
                                                    .gap_1()
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(p.text_muted)
                                                            .child(tr("备注", "Notes")),
                                                    )
                                                    .child(Input::new(&editor.notes_input)),
                                            ),
                                    ),
                                )
                                .child(if confirm_discard {
                                    h_flex()
                                        .flex_shrink_0()
                                        .flex_wrap()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .p_2()
                                        .rounded(px(8.0))
                                        .border_1()
                                        .border_color(p.danger.opacity(0.4))
                                        .bg(p.danger.opacity(0.08))
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                .text_color(p.text)
                                                .child(tr(
                                                    "有未保存的改动，确定放弃？",
                                                    "Discard unsaved changes?",
                                                )),
                                        )
                                        .child(
                                            h_flex()
                                                .gap_1p5()
                                                .items_center()
                                                .child(
                                                    Button::new("contact-editor-discard-keep")
                                                        .outline()
                                                        .compact()
                                                        .label(tr("继续编辑", "Keep Editing"))
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            if let Some(ref mut ed) = this.editor {
                                                                ed.confirm_discard = false;
                                                            }
                                                            cx.notify();
                                                        })),
                                                )
                                                .child(
                                                    Button::new("contact-editor-discard-drop")
                                                        .danger()
                                                        .compact()
                                                        .label(tr("放弃改动", "Discard"))
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.editor = None;
                                                            cx.notify();
                                                        })),
                                                ),
                                        )
                                } else {
                                    h_flex()
                                        .flex_shrink_0()
                                        .justify_end()
                                        .gap_2()
                                        .child(
                                            Button::new("contact-editor-cancel")
                                                .outline()
                                                .compact()
                                                .label(tr("取消", "Cancel"))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.request_close_editor(
                                                        CloseTrigger::BackdropOrCancel,
                                                    );
                                                    cx.notify();
                                                })),
                                        )
                                        .child(
                                            Button::new("contact-editor-save")
                                                .primary()
                                                .compact()
                                                .label(save_label)
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.submit_editor(window, cx);
                                                })),
                                        )
                                }),
                        ),
                )
        } else {
            div()
        };

        v_flex()
            .relative()
            .size_full()
            .bg(canvas)
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if this.editor.is_some() || this.confirm_delete.is_some() {
                    return;
                }
                let mods = &event.keystroke.modifiers;
                if mods.control || mods.alt || mods.platform {
                    return;
                }
                match event.keystroke.key.as_str() {
                    "up" => {
                        this.move_selection(-1, cx);
                        window.prevent_default();
                        cx.stop_propagation();
                    }
                    "down" => {
                        this.move_selection(1, cx);
                        window.prevent_default();
                        cx.stop_propagation();
                    }
                    "home" if this.focus_handle.is_focused(window) => {
                        this.select_index(0);
                        cx.notify();
                        window.prevent_default();
                        cx.stop_propagation();
                    }
                    "end" if this.focus_handle.is_focused(window) => {
                        let last = this.cached_rows.len().saturating_sub(1);
                        this.select_index(last);
                        cx.notify();
                        window.prevent_default();
                        cx.stop_propagation();
                    }
                    _ => {}
                }
            }))
            .when_some(self.feedback.clone(), |root, fb| {
                let color = if fb.ok { p.text } else { p.danger };
                let bg = if fb.ok {
                    p.accent_soft()
                } else {
                    p.danger.opacity(0.10)
                };
                root.child(
                    h_flex()
                        .px_4()
                        .py_1p5()
                        .justify_between()
                        .items_center()
                        .bg(bg)
                        .border_b_1()
                        .border_color(if fb.ok {
                            p.border
                        } else {
                            p.danger.opacity(0.4)
                        })
                        .child(div().text_xs().text_color(color).child(fb.message))
                        .child(
                            Button::new("contacts-feedback-close")
                                .ghost()
                                .compact()
                                .icon(IconName::X)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.feedback = None;
                                    cx.notify();
                                })),
                        ),
                )
            })
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    // 左栏：搜索框 + 联系人列表。
                    .child(
                        v_flex()
                            .w(px(LEFT_WIDTH))
                            .h_full()
                            .flex_shrink_0()
                            .bg(surface)
                            .border_r_1()
                            .border_color(border)
                            .child(
                                h_flex()
                                    .h(px(48.0))
                                    .flex_shrink_0()
                                    .px_2()
                                    .gap_2()
                                    .items_center()
                                    .border_b_1()
                                    .border_color(border)
                                    .child(
                                        Icon::new(IconName::Users)
                                            .with_size(px(16.0))
                                            .text_color(muted_fg),
                                    )
                                    .child(
                                        div()
                                            .text_base()
                                            .font_weight(gpui_kit::FontWeight::BOLD)
                                            .text_color(text)
                                            .child(tr("联系人", "Contacts")),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_xs()
                                            .text_color(muted_fg)
                                            .truncate()
                                            .child(SharedString::from(
                                                if current_locale() == UiLocale::EnUs {
                                                    format!("{visible_len}")
                                                } else {
                                                    format!("{visible_len} 人")
                                                },
                                            )),
                                    )
                                    // F-5：新建 / 导入 / 导出入口；demo 模式下新建与导入禁用。
                                    .child(
                                        Button::new("contact-new")
                                            .outline()
                                            .compact()
                                            .icon(IconName::UserPlus)
                                            .tooltip(tr("新建联系人", "New Contact"))
                                            .disabled(self.demo_mode)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.open_new_editor(window, cx);
                                            })),
                                    )
                                    .child(import_button)
                                    .child(export_button),
                            )
                            .child(
                                div()
                                    .px_2()
                                    .py_2()
                                    .flex_shrink_0()
                                    .child(Input::new(&self.search_input)),
                            )
                            .when(!self.cached_groups.is_empty(), |col| {
                                let selected_group = self.selected_group.clone();
                                col.child(
                                    h_flex()
                                        .px_2()
                                        .pb_2()
                                        .gap_1()
                                        .flex_wrap()
                                        .child(
                                            Button::new("contact-group-all")
                                                .ghost()
                                                .compact()
                                                .selected(selected_group.is_none())
                                                .label(tr("全部", "All"))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.selected_group = None;
                                                    this.rebuild_visible_cache();
                                                    this.select_index(0);
                                                    cx.notify();
                                                })),
                                        )
                                        .children(self.cached_groups.iter().enumerate().map(
                                            |(i, g)| {
                                                let is_sel =
                                                    selected_group.as_deref() == Some(g.as_str());
                                                let g_click = g.clone();
                                                Button::new(("contact-group", i))
                                                    .ghost()
                                                    .compact()
                                                    .selected(is_sel)
                                                    .label(g.clone())
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.selected_group = Some(g_click.clone());
                                                        this.rebuild_visible_cache();
                                                        this.select_index(0);
                                                        cx.notify();
                                                    }))
                                            },
                                        )),
                                )
                            })
                            .child(
                                div()
                                    .relative()
                                    .flex_1()
                                    .min_h_0()
                                    .when(visible_len == 0, |el| {
                                        el.py_1().child(
                                            div()
                                                .px_3()
                                                .py_2()
                                                .text_xs()
                                                .text_color(muted_fg)
                                                .child(if self.contacts.is_empty() {
                                                    tr("暂无联系人", "No contacts")
                                                } else {
                                                    tr("无匹配的联系人", "No matching contacts")
                                                }),
                                        )
                                    })
                                    .when(visible_len > 0, |el| {
                                        el.child(
                                            uniform_list(
                                                "contacts-list",
                                                visible_len,
                                                cx.processor(
                                                    move |this,
                                                          range: std::ops::Range<usize>,
                                                          _window,
                                                          cx| {
                                                        let p = crate::theme::current(cx);
                                                        let selected = this.selected.min(
                                                            this.cached_rows
                                                                .len()
                                                                .saturating_sub(1),
                                                        );
                                                        range
                                                            .filter_map(|ix| {
                                                                let row =
                                                                    this.cached_rows.get(ix)?;
                                                                Some(
                                                                    contact_row(
                                                                        ix,
                                                                        row,
                                                                        ix == selected,
                                                                        &p,
                                                                    )
                                                                    .on_click(cx.listener(
                                                                        move |this,
                                                                              _,
                                                                              window,
                                                                              cx| {
                                                                            this.select_index(ix);
                                                                            this.focus_handle
                                                                                .focus(window, cx);
                                                                            cx.notify();
                                                                        },
                                                                    )),
                                                                )
                                                            })
                                                            .collect()
                                                    },
                                                ),
                                            )
                                            .size_full()
                                            .py_1()
                                            .with_sizing_behavior(ListSizingBehavior::Auto)
                                            .track_scroll(&self.scroll_handle),
                                        )
                                        .child(Scrollbar::vertical(&self.scroll_handle))
                                    }),
                            ),
                    )
                    // 右栏：选中联系人卡片。
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .child(
                                h_flex()
                                    .h(px(crate::ui::window_controls::HEADER_HEIGHT))
                                    .flex_shrink_0()
                                    .w_full()
                                    .items_center()
                                    .border_b_1()
                                    .border_color(border)
                                    .pr(px(140.0))
                                    .child(crate::ui::window_controls::drag_spacer()),
                            )
                            .child(
                                v_flex()
                                    .id("contact-detail-pane")
                                    .flex_1()
                                    .min_w_0()
                                    .min_h_0()
                                    .overflow_y_scrollbar()
                                    .p_4()
                                    .child(
                                        v_flex()
                                            .w_full()
                                            .min_h_full()
                                            .items_center()
                                            .justify_center()
                                            .child(detail_card),
                                    ),
                            ),
                    ),
            )
            // F-5：新建 / 编辑联系人模态（页内居中卡片 + 遮罩）。
            .when(self.editor.is_some(), |root| root.child(editor_overlay))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contact(name: &str, email: &str, count: usize) -> KnownContact {
        KnownContact {
            name: name.to_string(),
            email: email.to_string(),
            message_count: count,
            ..KnownContact::default()
        }
    }

    #[test]
    fn contact_matches_is_case_insensitive_substring() {
        let c = contact("Marcus Chen", "Marcus@Studio.dev", 3);
        assert!(contact_matches(&c, ""));
        assert!(contact_matches(&c, "marcus"));
        assert!(contact_matches(&c, "  CHEN "));
        assert!(contact_matches(&c, "studio.dev"));
        assert!(!contact_matches(&c, "zhang"));
    }

    #[test]
    fn sort_contacts_desc_orders_by_message_count() {
        let sorted = sort_contacts_desc(vec![
            contact("低", "low@example.com", 1),
            contact("高", "high@example.com", 9),
            contact("中", "mid@example.com", 4),
            contact("同数", "tie@example.com", 4),
        ]);
        let names: Vec<&str> = sorted.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["高", "中", "同数", "低"]);
    }

    #[test]
    fn sort_contacts_desc_puts_custom_contacts_first() {
        let mut custom = contact("自定义", "custom@example.com", 0);
        custom.custom = true;
        let sorted = sort_contacts_desc(vec![
            contact("高", "high@example.com", 9),
            custom.clone(),
            contact("低", "low@example.com", 1),
        ]);
        assert!(sorted[0].custom);
        assert_eq!(sorted[0].email, "custom@example.com");
        assert!(!sorted[1].custom);
        assert_eq!(sorted[1].name, "高");
    }

    #[test]
    fn compute_all_groups_dedups_and_sorts_ignoring_empty() {
        let mut a = contact("A", "a@example.com", 1);
        a.groups = vec!["工作".to_string(), "".to_string(), "VIP".to_string()];
        let mut b = contact("B", "b@example.com", 2);
        b.groups = vec!["VIP".to_string(), "家庭".to_string()];
        assert_eq!(
            compute_all_groups(&[a, b]),
            vec!["VIP".to_string(), "家庭".to_string(), "工作".to_string()]
        );
    }

    #[test]
    fn compute_visible_indices_filters_by_group_and_query() {
        let mut a = contact("Alice", "alice@acme.test", 5);
        a.groups = vec!["工作".to_string()];
        let mut b = contact("Bob", "bob@home.test", 3);
        b.groups = vec!["家庭".to_string()];
        let c = contact("Charlie", "charlie@acme.test", 1);
        let list = [a, b, c];

        assert_eq!(compute_visible_indices(&list, None, ""), vec![0, 1, 2]);
        assert_eq!(compute_visible_indices(&list, Some("工作"), ""), vec![0]);
        assert_eq!(compute_visible_indices(&list, None, "ACME"), vec![0, 2]);
        assert_eq!(
            compute_visible_indices(&list, Some("工作"), "charlie"),
            Vec::<usize>::new()
        );
    }

    #[test]
    fn resolve_selected_index_preserves_contact_by_id_or_email_across_refresh() {
        let mut custom_bob = contact("Bob", "bob@example.com", 1);
        custom_bob.custom = true;
        custom_bob.id = 42;
        let alice = contact("Alice", "alice@example.com", 10);
        let carol = contact("Carol", "carol@example.com", 2);
        let list = sort_contacts_desc(vec![alice.clone(), custom_bob.clone(), carol.clone()]);
        let visible = compute_visible_indices(&list, None, "");

        // 按自定义联系人 ID 保留（即便邮箱已修改、排序位置变化）。
        let mut updated_bob = custom_bob;
        updated_bob.email = "bob.new@example.com".to_string();
        let list2 = sort_contacts_desc(vec![carol.clone(), updated_bob, alice.clone()]);
        let visible2 = compute_visible_indices(&list2, None, "");
        let prev_custom = ContactIdentity {
            id: 42,
            email: "bob@example.com".to_string(),
        };
        let idx = resolve_selected_index(&list2, &visible2, Some(&prev_custom));
        assert_eq!(list2[visible2[idx]].id, 42);

        // 按邮箱（大小写无关）保留聚合联系人（id == 0）。
        let mut dave = contact("Dave", "dave@example.com", 99);
        dave.custom = false;
        let list3 = sort_contacts_desc(vec![carol, dave, alice]);
        let visible3 = compute_visible_indices(&list3, None, "");
        let prev_agg = ContactIdentity {
            id: 0,
            email: "ALICE@EXAMPLE.COM".to_string(),
        };
        let idx_alice = resolve_selected_index(&list3, &visible3, Some(&prev_agg));
        assert_eq!(list3[visible3[idx_alice]].email, "alice@example.com");

        // 找不到目标时回退到 0。
        let missing = ContactIdentity {
            id: 999,
            email: "gone@example.com".to_string(),
        };
        assert_eq!(resolve_selected_index(&list, &visible, Some(&missing)), 0);
    }

    #[test]
    fn build_row_view_models_precomputes_badges_and_indices() {
        let mut custom = contact("Custom", "custom@example.com", 0);
        custom.custom = true;
        let regular = contact("Alice", "alice@example.com", 12);
        let list = vec![custom, regular];
        let rows = build_row_view_models(&list, &[1, 0]);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].contact_ix, 1);
        assert_eq!(rows[0].name.as_ref(), "Alice");
        assert_eq!(rows[0].badge.label().as_ref(), "12");
        assert!(!rows[0].custom);
        assert_eq!(rows[1].contact_ix, 0);
        assert_eq!(rows[1].badge.label().as_ref(), "自定义");
        assert!(rows[1].custom);
    }

    #[test]
    fn resolve_editor_close_action_guards_dirty_form_without_losing_edits() {
        assert_eq!(
            resolve_editor_close_action(false, false, CloseTrigger::BackdropOrCancel),
            EditorCloseAction::CloseImmediately
        );
        assert_eq!(
            resolve_editor_close_action(false, false, CloseTrigger::Escape),
            EditorCloseAction::CloseImmediately
        );

        assert_eq!(
            resolve_editor_close_action(true, false, CloseTrigger::BackdropOrCancel),
            EditorCloseAction::PromptDiscard
        );
        assert_eq!(
            resolve_editor_close_action(true, false, CloseTrigger::Escape),
            EditorCloseAction::PromptDiscard
        );

        assert_eq!(
            resolve_editor_close_action(true, true, CloseTrigger::BackdropOrCancel),
            EditorCloseAction::PromptDiscard
        );
        assert_eq!(
            resolve_editor_close_action(true, true, CloseTrigger::Escape),
            EditorCloseAction::HideDiscardPrompt
        );
    }

    #[test]
    fn editor_snapshot_dirty_detection_tracks_all_fields_and_reverts() {
        let initial = EditorSnapshot {
            email: "alice@example.com".to_string(),
            name: "Alice".to_string(),
            ..EditorSnapshot::default()
        };
        let mut current = initial.clone();
        assert_eq!(current, initial);

        current.phone = "13800138000".to_string();
        assert_ne!(current, initial);
        current.phone.clear();
        assert_eq!(current, initial);

        current.notes = "VIP 客户".to_string();
        assert_ne!(current, initial);
    }

    #[test]
    fn prefill_from_aggregated_contact_fills_name_and_email_with_new_id() {
        let aggregated = KnownContact {
            name: "  Alice Chen ".to_string(),
            email: " alice@example.com ".to_string(),
            message_count: 14,
            sent_count: 6,
            id: 0,
            custom: false,
            phone: "123456".to_string(),
            organization: "Acme".to_string(),
            job_title: "CTO".to_string(),
            birthday: "1990-01-01".to_string(),
            groups: vec!["工作".to_string()],
            notes: "自动聚合".to_string(),
            remote_synced: true,
            ..KnownContact::default()
        };
        assert_eq!(custom_contact_editor_id(&aggregated), None);
        let snap = EditorSnapshot::from_aggregated_contact(&aggregated);
        assert_eq!(snap.name, "Alice Chen");
        assert_eq!(snap.email, "alice@example.com");
        assert!(snap.phone.is_empty());
        assert!(snap.organization.is_empty());
        assert!(snap.job_title.is_empty());
        assert!(snap.birthday.is_empty());
        assert!(snap.groups.is_empty());
        assert!(snap.notes.is_empty());

        let mut custom = aggregated;
        custom.custom = true;
        custom.id = 77;
        assert_eq!(custom_contact_editor_id(&custom), Some(77));
        let full = EditorSnapshot::from_contact(&custom);
        assert_eq!(full.phone, "123456");
        assert_eq!(full.groups, "工作");
    }

    #[test]
    fn remote_contact_helpers_and_conflict_checks_handle_remote_and_local_targets() {
        let local_custom = KnownContact {
            id: 10,
            name: "Local".to_string(),
            email: "alice@example.com".to_string(),
            custom: true,
            ..KnownContact::default()
        };
        let remote_a = KnownContact {
            name: "Remote A".to_string(),
            email: "bob@example.com".to_string(),
            remote_synced: true,
            remote_source_id: Some(7),
            remote_href: "https://dav.example.com/books/bob.vcf".to_string(),
            remote_etag: "\"etag-1\"".to_string(),
            ..KnownContact::default()
        };
        let remote_b = KnownContact {
            name: "Remote B".to_string(),
            email: "carol@example.com".to_string(),
            remote_synced: true,
            remote_source_id: Some(7),
            remote_href: "https://dav.example.com/books/carol.vcf".to_string(),
            remote_etag: "\"etag-2\"".to_string(),
            ..KnownContact::default()
        };
        let mail_only = KnownContact {
            name: "Mail Only".to_string(),
            email: "dave@example.com".to_string(),
            message_count: 5,
            ..KnownContact::default()
        };
        let list = [local_custom, remote_a.clone(), remote_b, mail_only.clone()];

        // 仅 remote_synced && remote_source_id.is_some() 识别为远端可同步联系人；
        // 旧缓存缺少 remote_href 时不得返回新建目标，避免误造重复联系人。
        assert_eq!(remote_contact_source_id(&mail_only), None);
        assert_eq!(remote_edit_target(&mail_only), None);
        let remote_missing_href = KnownContact {
            remote_href: "   ".to_string(),
            ..remote_a.clone()
        };
        assert_eq!(remote_edit_target(&remote_missing_href), None);
        assert_eq!(
            remote_edit_target(&remote_a),
            Some(ContactSaveTarget::Remote {
                source_id: 7,
                existing_href: Some("https://dav.example.com/books/bob.vcf".to_string()),
                existing_etag: Some("\"etag-1\"".to_string()),
            })
        );

        // 编辑远端联系人本身时不应被判定为邮箱重复，但改成同源他人邮箱应冲突。
        let edit_target = remote_edit_target(&remote_a).unwrap();
        assert!(!email_conflicts_with_existing(
            &list,
            "BOB@example.com",
            None,
            &edit_target
        ));
        assert!(email_conflicts_with_existing(
            &list,
            "carol@example.com",
            None,
            &edit_target
        ));
        assert!(email_conflicts_with_existing(
            &list,
            "alice@example.com",
            None,
            &edit_target
        ));

        // 新建远端联系人到同一源时校验同源重复；非远端聚合邮箱仍允许新建。
        let new_remote_target = ContactSaveTarget::Remote {
            source_id: 7,
            existing_href: None,
            existing_etag: None,
        };
        assert!(email_conflicts_with_existing(
            &list,
            "bob@example.com",
            None,
            &new_remote_target
        ));
        assert!(!email_conflicts_with_existing(
            &list,
            "dave@example.com",
            None,
            &new_remote_target
        ));

        // 本机联系人校验保持原行为不变。
        assert!(email_conflicts_with_existing(
            &list,
            "alice@example.com",
            None,
            &ContactSaveTarget::Local
        ));
        assert!(!email_conflicts_with_existing(
            &list,
            "alice@example.com",
            Some(10),
            &ContactSaveTarget::Local
        ));
        assert!(!email_conflicts_with_existing(
            &list,
            "dave@example.com",
            None,
            &ContactSaveTarget::Local
        ));

        // 行视图模型：纯远端且无往来邮件时显示「云端」。
        let rows = build_row_view_models(&list, &[0, 1, 3]);
        assert_eq!(rows[0].badge.label().as_ref(), "自定义");
        assert_eq!(rows[1].badge.label().as_ref(), "云端");
        assert_eq!(rows[2].badge.label().as_ref(), "5");
    }

    #[test]
    fn editor_initial_focus_picks_email_when_blank_and_name_when_prefilled() {
        assert_eq!(
            editor_initial_focus(&EditorSnapshot::default()),
            EditorInitialFocus::Email
        );
        assert_eq!(
            editor_initial_focus(&EditorSnapshot {
                email: "   ".to_string(),
                name: "Bob".to_string(),
                ..EditorSnapshot::default()
            }),
            EditorInitialFocus::Email
        );
        assert_eq!(
            editor_initial_focus(&EditorSnapshot {
                email: "bob@example.com".to_string(),
                name: String::new(),
                ..EditorSnapshot::default()
            }),
            EditorInitialFocus::Name
        );
    }
}
