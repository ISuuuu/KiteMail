//! Core mail domain models, UI-worker command/event protocol, local SQLite cache,
//! Windows Credential Manager secrets, and IMAP/SMTP worker runtime.

pub mod app_lock;
/// 预留本地数据库静态加密边界（默认发布构建隐藏；需启用 `experimental-protocols` 特性或测试构建）。
#[cfg(any(test, feature = "experimental-protocols"))]
pub mod at_rest;
pub mod auto_empty;
pub mod avatar;
pub mod cache;
pub mod carddav;
pub mod cloud_nextcloud;
pub mod cloud_storage;
pub mod config;
pub mod contacts_io;
pub mod demo;
pub mod download_window;
pub mod filter_plan;
pub mod graph_client;
pub mod html_sanitize;
pub mod imap_client;
pub mod inline;
pub mod invite;
/// JMAP 客户端（RFC 8620 / RFC 8621）。
pub mod jmap;
pub mod link_clean;
/// 本机 Maildir / Mbox 归档存储（"On This Computer"）。
pub mod local;
pub mod markup;
pub mod mcp;
pub mod merge;
pub mod mime;
pub mod oauth;
pub mod pgp;
/// POP3 客户端。
pub mod pop3;
pub mod proxy;
pub mod receipt;
pub mod remote_http;
pub mod search_query;
pub mod secrets;
pub mod signature;
pub mod smtp_client;
pub mod strip;
#[cfg(windows)]
mod sysdate;
pub mod translate;
pub mod update;
pub mod verify;
pub mod worker;

pub use search_query::SearchQuery;
use serde::{Deserialize, Serialize};

use crate::{
    cache::{CachedAttachment, CachedAttachmentInput, KnownContact},
    config::AccountConfig,
};

/// Summary of a configured mail account shown in the left sidebar.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountSummary {
    pub id: u32,
    pub display_name: String,
    pub email: String,
}

impl From<&AccountConfig> for AccountSummary {
    fn from(cfg: &AccountConfig) -> Self {
        Self {
            id: cfg.id,
            display_name: if cfg.display_name.is_empty() {
                cfg.email.clone()
            } else {
                cfg.display_name.clone()
            },
            email: cfg.email.clone(),
        }
    }
}

/// Summary of a mailbox folder belonging to an account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderSummary {
    pub id: u32,
    pub account_id: u32,
    pub name: String,
    pub path: String,
    pub unread_count: u32,
    pub total_count: usize,
    /// Whether the remote server still has older messages beyond what is cached locally.
    #[serde(default)]
    pub has_more_remote: bool,
}

/// Lightweight message row used for virtualized / paginated list rendering.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageSummary {
    pub id: u32,
    pub account_id: u32,
    pub folder_id: u32,
    pub folder_path: String,
    pub uid: u32,
    pub sender: String,
    pub subject: String,
    pub preview: String,
    #[serde(default)]
    pub date_ts: i64,
    pub date_display: String,
    pub unread: bool,
    pub flagged: bool,
    pub has_attachment: bool,
    /// 收件人（B-6：已发送 / 草稿视图列表行显示「致：…」）。
    #[serde(default)]
    pub recipients: String,
    /// 同一会话的邮件总数，`> 1` 时列表行显示计数胶囊（B-4）。
    /// 与阅读器 [`MessageDetail::thread_messages`] 采用一致的归并规则：
    /// 优先按 RFC 头 / Graph `conversationId` 关联，无回复头且无跨邮件引用时再按归一化主题回退；
    /// 锚点不在回收站/垃圾邮件时排除这些文件夹，对跨文件夹副本去重，上限 40。
    #[serde(default)]
    pub thread_count: u32,
    /// 邮件重要性：`0` 普通、`1` 高优先级、`-1` 低优先级。
    #[serde(default)]
    pub importance: i8,
    /// 邮件标签列表（WP-08）。
    #[serde(default)]
    pub tags: Vec<String>,
    /// 是否已回复 / 已转发。
    #[serde(default)]
    pub answered: bool,
    #[serde(default)]
    pub forwarded: bool,
    /// 稍后提醒到期时间戳（`0` 表示未设置）。
    #[serde(default)]
    pub snoozed_until_ts: i64,
}

/// 自动随正文一起缓存的附件体积上限（2 MB）；超过该体积的附件只保存元数据，
/// 在用户预览、保存或转发时按需下载。
pub const AUTO_CACHE_ATTACHMENT_MAX_BYTES: usize = 2 * 1024 * 1024;

pub(crate) fn default_true() -> bool {
    true
}

/// Cached attachment metadata shown in the reading pane.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentMeta {
    pub id: u32,
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: usize,
    #[serde(default = "default_true")]
    pub downloaded: bool,
}

/// One message card within a conversation thread shown in the reading pane.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadMessage {
    pub id: u32,
    #[serde(default)]
    pub rfc_message_id: String,
    #[serde(default)]
    pub subject: String,
    pub sender: String,
    pub recipients: String,
    /// 逗号分隔的抄送人（Cc 头）；无抄送或旧缓存为空串。
    #[serde(default)]
    pub cc: String,
    #[serde(default)]
    pub date_ts: i64,
    pub date_display: String,
    pub body_text: String,
    #[serde(default)]
    pub body_html: Option<String>,
    pub body_loaded: bool,
    #[serde(default)]
    pub unread: bool,
    pub flagged: bool,
    pub attachments: Vec<AttachmentMeta>,
    /// 该会话卡片的 IMAP UID 与所在文件夹（供卡片 `...` 菜单的标记 / 导出操作）。
    #[serde(default)]
    pub uid: u32,
    #[serde(default)]
    pub folder_path: String,
    /// 已读回执请求（结构化信头解析结果；旧缓存为 `None`）。
    #[serde(default)]
    pub receipt: Option<crate::receipt::ReceiptRequest>,
    /// 该邮件的回执处理结果（已发 / 已拒绝 / 待投递）。
    #[serde(default)]
    pub receipt_answer: Option<crate::receipt::ReceiptAnswer>,
    /// OpenPGP 收件处理状态（检测/解密/验签结果；旧缓存或未命中为 `None`）。
    #[serde(default)]
    pub pgp_status: Option<crate::pgp::PgpInboundStatus>,
    /// 结构化日历会议邀请（从正文或已缓存 `.ics` 附件解析；无邀请或无法解析为 `None`）。
    #[serde(default)]
    pub invite: Option<crate::invite::Invite>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageDetail {
    pub id: u32,
    pub account_id: u32,
    pub folder_id: u32,
    pub folder_path: String,
    pub uid: u32,
    pub rfc_message_id: String,
    pub sender: String,
    pub recipients: String,
    /// 逗号分隔的抄送人（Cc 头）；旧缓存为空串。
    #[serde(default)]
    pub cc: String,
    pub subject: String,
    #[serde(default)]
    pub date_ts: i64,
    pub date_display: String,
    pub body_text: String,
    #[serde(default)]
    pub body_html: Option<String>,
    pub flagged: bool,
    pub attachments: Vec<AttachmentMeta>,
    /// Chronological messages belonging to the same conversation thread (empty or 1 item for standalone mails).
    #[serde(default)]
    pub thread_messages: Vec<ThreadMessage>,
    /// F-7 一键退订：`List-Unsubscribe` 头中的第一个可执行地址
    /// （http/https/mailto），正文抓取时随头解析并存入缓存；无该头时为 `None`。
    #[serde(default)]
    pub unsubscribe_url: Option<String>,
    /// F-7 一键退订：是否携带 `List-Unsubscribe-Post: List-Unsubscribe=One-Click`
    /// （RFC 8058），此时可静默 POST 而无需打开浏览器。
    #[serde(default)]
    pub unsubscribe_one_click: bool,
    /// 发件人真实性校验：收件方网关写入的 `Authentication-Results` 头原文
    /// （SPF / DKIM / DMARC 结论由收件服务器判定，本机只解析）。随正文抓取读出；
    /// 空表示缓存中没有该头（旧数据或服务商未写），UI 不显示验证徽标。
    #[serde(default)]
    pub auth_results: Option<String>,
    /// 已读回执（RFC 8098）：从真实信头（`Disposition-Notification-To` /
    /// `Return-Path` / `Original-Recipient`）结构化提取的请求；无该头时为 `None`。
    #[serde(default)]
    pub receipt: Option<crate::receipt::ReceiptRequest>,
    /// 已读回执的处理结果（`None` 表示还没处理过）。按账号 + 稳定邮件标识持久化。
    #[serde(default)]
    pub receipt_answer: Option<crate::receipt::ReceiptAnswer>,
    /// 发件人仿冒判定（结构化 `SenderCheck` 缓存；旧缓存缺头为 `None`，
    /// UI 按「未核验」处理）。
    #[serde(default)]
    pub sender_check: Option<crate::verify::SenderCheck>,
    /// OpenPGP 收件处理状态（检测/解密/验签结果；旧缓存或未命中为 `None`）。
    #[serde(default)]
    pub pgp_status: Option<crate::pgp::PgpInboundStatus>,
    /// 结构化日历会议邀请（从正文或已缓存 `.ics` 附件解析；无邀请或无法解析为 `None`）。
    #[serde(default)]
    pub invite: Option<crate::invite::Invite>,
}

/// 一次完整正文抓取（IMAP `RFC822` / Graph 消息）解析出的载荷；
/// 退订头在抓取时一并读出并随正文落库（对齐原版「正文抓取时读句柄」）。
#[derive(Clone, Debug, Default)]
pub struct FetchedMessageBody {
    pub body_text: String,
    pub body_html: Option<String>,
    pub attachments: Vec<CachedAttachmentInput>,
    pub unsubscribe_url: Option<String>,
    pub unsubscribe_one_click: bool,
    /// `Authentication-Results` 头原文（收件方网关写入的校验结论）。
    pub auth_results: Option<String>,
    /// 已读回执请求（`Disposition-Notification-To` 等真实信头解析结果）。
    pub receipt: Option<crate::receipt::ReceiptRequest>,
    /// 发件人仿冒判定（结构化 `SenderCheck`）：抓取时按 Reply-To /
    /// Return-Path / Authentication-Results 与可信接收域计算并随正文落库；
    /// 旧缓存为 `None`，详情载入时按「未核验」显示。
    pub sender_check: Option<crate::verify::SenderCheck>,
    /// OpenPGP 收件处理状态（抓取路径检测/解密/验签的结果）。
    pub pgp_status: Option<crate::pgp::PgpInboundStatus>,
}

/// 用户手动维护的联系人（`user_contacts` 表行）；`id == 0` 表示待插入的新联系人。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserContact {
    pub id: u32,
    pub email: String,
    pub display_name: String,
    pub notes: String,
    #[serde(default)]
    pub phone: String,
    #[serde(default)]
    pub organization: String,
    #[serde(default)]
    pub job_title: String,
    #[serde(default)]
    pub birthday: String,
    #[serde(default)]
    pub groups: Vec<String>,
}

/// Persisted local compose draft recoverable across restarts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalDraft {
    pub id: u32,
    pub account_id: u32,
    pub to_addr: String,
    /// Comma-separated Cc addresses (empty when unset).
    pub cc_addr: String,
    /// Comma-separated Bcc addresses (empty when unset).
    pub bcc_addr: String,
    pub subject: String,
    pub body_text: String,
    pub in_reply_to: String,
    /// 自定义发件人（`Name <addr>` 或纯地址）；空表示使用账号默认身份。
    pub from_addr: String,
    /// `Reply-To` 行（WP-10 第 2 项）；空表示不写该信头。
    pub reply_to: String,
    /// 正文格式（`ComposeFormat::as_str`，WP-10 第 3 项）；空 / 未知按富文本处理。
    pub body_format: String,
    pub attachment_paths: Vec<String>,
    pub updated_at: i64,
}

/// WP-10-5 写信模板（`Save as Template`）：收件人 + 主题 + 正文的整套快照，
/// 选中后直接填回写信器。与草稿不同，模板不绑定账号、不参与自动保存。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailTemplate {
    pub id: u32,
    pub name: String,
    pub to_addr: String,
    pub cc_addr: String,
    pub bcc_addr: String,
    pub subject: String,
    pub body_text: String,
    /// 正文格式（`ComposeFormat::as_str`）；空 / 未知按富文本处理。
    pub body_format: String,
    pub attachment_paths: Vec<String>,
    pub created_at: i64,
}

/// One page of message summaries returned from the cache or demo store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MailPage {
    pub folder_id: u32,
    pub offset: usize,
    pub total: usize,
    pub items: Vec<MessageSummary>,
}

/// Draft fields submitted from the compose / reply pane.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComposeDraft {
    pub to: String,
    /// Comma-separated Cc addresses (empty when unset).
    pub cc: String,
    /// Comma-separated Bcc addresses (empty when unset).
    pub bcc: String,
    pub subject: String,
    pub body: String,
    pub in_reply_to: String,
    /// 自定义发件人（`Name <addr>` 或纯地址）；空表示使用账号默认身份。
    pub from_addr: String,
    /// `Reply-To` 行；空表示不写该信头。
    pub reply_to: String,
    /// 正文格式（`ComposeFormat::as_str`，WP-10 第 3 项）；空 / 未知按富文本处理。
    pub body_format: String,
    /// WP-10-3 按正文格式预先算好的 HTML（`Some` 时发 multipart/alternative，
    /// 纯文本模式为 `None`）。草稿本身仍只存源文本 + 会话级格式。
    pub body_html: Option<String>,
    pub attachment_paths: Vec<String>,
}

/// Lifecycle state of a persisted Outbox entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OutboxStatus {
    Queued,
    Sending,
    /// SMTP connection dropped or timed out before confirmation; never auto-resend.
    Uncertain,
    Failed,
}

impl OutboxStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Sending => "sending",
            Self::Uncertain => "uncertain",
            Self::Failed => "failed",
        }
    }

    // 保持直接关联方法签名以兼容 `cache::global_db::OutboxStatus::from_str` 调用。
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(value: &str) -> Self {
        match value {
            "sending" => Self::Sending,
            "uncertain" => Self::Uncertain,
            "failed" => Self::Failed,
            _ => Self::Queued,
        }
    }
}

/// Persisted outgoing message record in the local Outbox journal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutboxItem {
    pub id: u32,
    pub account_id: u32,
    pub to_addr: String,
    /// Comma-separated Cc addresses (empty when unset).
    pub cc_addr: String,
    /// Comma-separated Bcc addresses (empty when unset).
    pub bcc_addr: String,
    pub subject: String,
    pub body_text: String,
    pub in_reply_to: String,
    /// 自定义发件人（`Name <addr>` 或纯地址）；空表示使用账号默认身份。
    pub from_addr: String,
    /// `Reply-To` 行；空表示不写该信头。
    pub reply_to: String,
    /// 正文格式（`ComposeFormat::as_str`）；空表示历史默认富文本。
    pub body_format: String,
    /// 投递用的 HTML 正文（`Some` 时发 multipart/alternative）。
    pub body_html: Option<String>,
    pub attachment_paths: Vec<String>,
    pub status: OutboxStatus,
    pub last_error: String,
    /// 持久化投递截止 UTC 时间戳（秒）；`None` 表示立即发送。
    pub send_at: Option<i64>,
}

/// Unified cross-account views backed by dedicated cache queries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnifiedView {
    Unread,
    Starred,
    Sent,
    Archive,
    Junk,
    Trash,
    Snoozed,
}

/// Server/cache-side single-choice filter (kept for backward compatibility).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum MessageFilter {
    #[default]
    All,
    Unread,
    Starred,
}

/// Multi-select quick filter conditions applied to message list queries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuickFilterSet {
    pub unread: bool,
    pub starred: bool,
    pub has_attachment: bool,
    pub today: bool,
    #[serde(default)]
    pub to_me: bool,
    #[serde(default)]
    pub from_contacts: bool,
    #[serde(default)]
    pub high_importance: bool,
    #[serde(default)]
    pub tagged: bool,
    #[serde(default)]
    pub date_from_ts: Option<i64>,
    #[serde(default)]
    pub date_to_ts: Option<i64>,
}

impl QuickFilterSet {
    /// Convert legacy single-choice [`MessageFilter`] into a [`QuickFilterSet`].
    pub fn from_message_filter(filter: MessageFilter) -> Self {
        match filter {
            MessageFilter::All => Self::default(),
            MessageFilter::Unread => Self {
                unread: true,
                ..Self::default()
            },
            MessageFilter::Starred => Self {
                starred: true,
                ..Self::default()
            },
        }
    }

    /// True when no quick filter condition is enabled.
    pub fn is_empty(self) -> bool {
        !self.unread
            && !self.starred
            && !self.has_attachment
            && !self.today
            && !self.to_me
            && !self.from_contacts
            && !self.high_importance
            && !self.tagged
            && self.date_from_ts.is_none()
            && self.date_to_ts.is_none()
    }

    /// Number of active quick filter conditions.
    pub fn active_count(self) -> usize {
        usize::from(self.unread)
            + usize::from(self.starred)
            + usize::from(self.has_attachment)
            + usize::from(self.today)
            + usize::from(self.to_me)
            + usize::from(self.from_contacts)
            + usize::from(self.high_importance)
            + usize::from(self.tagged)
            + usize::from(self.date_from_ts.is_some() || self.date_to_ts.is_some())
    }

    /// Clear all active quick filter conditions.
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// Human-readable labels of active quick filters.
    pub fn active_labels(self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.unread {
            out.push("仅未读");
        }
        if self.starred {
            out.push("仅星标");
        }
        if self.has_attachment {
            out.push("含附件");
        }
        if self.to_me {
            out.push("直接发给我");
        }
        if self.from_contacts {
            out.push("来自联系人");
        }
        if self.high_importance {
            out.push("高优先级");
        }
        if self.tagged {
            out.push("含标签");
        }
        if self.today {
            out.push("今天");
        }
        if self.date_from_ts.is_some() || self.date_to_ts.is_some() {
            out.push("日期范围");
        }
        out
    }
}

/// Sort order for message list queries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum MessageSort {
    #[default]
    DateNewest,
    DateOldest,
    SenderAsc,
    SenderDesc,
    SubjectAsc,
    SubjectDesc,
    UnreadFirst,
    StarredFirst,
    AccountAsc,
    AccountDesc,
    AttachmentFirst,
    ImportanceFirst,
    TagsAsc,
    DueAsc,
    DueDesc,
    RecipientsAsc,
    RecipientsDesc,
    RepliedFirst,
}

impl MessageSort {
    /// All 6 sort orders in menu display order.
    pub const ALL: [Self; 6] = [
        Self::DateNewest,
        Self::DateOldest,
        Self::SenderAsc,
        Self::SubjectAsc,
        Self::UnreadFirst,
        Self::StarredFirst,
    ];

    /// Localized Chinese label for the sort dropdown.
    pub fn label(self) -> &'static str {
        match self {
            Self::DateNewest => "日期（最新优先）",
            Self::DateOldest => "日期（最早优先）",
            Self::SenderAsc => "发件人（A-Z）",
            Self::SenderDesc => "发件人（Z-A）",
            Self::SubjectAsc => "主题（A-Z）",
            Self::SubjectDesc => "主题（Z-A）",
            Self::UnreadFirst => "未读优先",
            Self::StarredFirst => "星标优先",
            Self::AccountAsc => "账号（A-Z）",
            Self::AccountDesc => "账号（Z-A）",
            Self::AttachmentFirst => "含附件优先",
            Self::ImportanceFirst => "高优先级优先",
            Self::TagsAsc => "标签（A-Z）",
            Self::DueAsc => "截止日期（较早优先）",
            Self::DueDesc => "截止日期（较晚优先）",
            Self::RecipientsAsc => "收件人（A-Z）",
            Self::RecipientsDesc => "收件人（Z-A）",
            Self::RepliedFirst => "已回复优先",
        }
    }

    /// Whether date-group headers (`今天` / `昨天` / `最近 7 天` / `最近 14 天` / `更早`) should be shown.
    pub fn uses_date_groups(self) -> bool {
        matches!(self, Self::DateNewest | Self::DateOldest)
    }
}

/// Search scope for local message search.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SearchScope {
    #[default]
    ThisFolder,
    AllFolders,
}

/// Local Unix timestamp for the start of today (00:00:00 local time).
pub fn start_of_today_ts() -> i64 {
    use chrono::TimeZone;
    let today = chrono::Local::now().date_naive();
    today
        .and_hms_opt(0, 0, 0)
        .and_then(|dt| chrono::Local.from_local_datetime(&dt).earliest())
        .map(|dt| dt.timestamp())
        .unwrap_or(0)
}

/// All 5 collapsible date-group labels in chronological order.
pub const DATE_GROUP_LABELS: [&str; 5] = ["今天", "昨天", "最近 7 天", "最近 14 天", "更早"];

/// Classify a message's Unix timestamp into a 5-tier date-group header
/// (`今天`, `昨天`, `最近 7 天`, `最近 14 天`, `更早`) relative to `now_ts` in the local timezone.
pub fn date_group_label(date_ts: i64, now_ts: i64) -> &'static str {
    if date_ts <= 0 {
        return "更早";
    }
    let Some(msg_dt) = chrono::DateTime::from_timestamp(date_ts, 0) else {
        return "更早";
    };
    let Some(now_dt) = chrono::DateTime::from_timestamp(now_ts, 0) else {
        return "更早";
    };
    let msg_day = msg_dt.with_timezone(&chrono::Local).date_naive();
    let today = now_dt.with_timezone(&chrono::Local).date_naive();
    let delta_days = today.signed_duration_since(msg_day).num_days();
    if delta_days <= 0 {
        "今天"
    } else if delta_days == 1 {
        "昨天"
    } else if delta_days <= 6 {
        "最近 7 天"
    } else if delta_days <= 13 {
        "最近 14 天"
    } else {
        "更早"
    }
}

/// 发送时机语义（立即发送 / 撤销缓冲秒数 / 用户选定的定时发送 UTC 秒级时间戳）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendTiming {
    Immediate,
    DelaySecs(u8),
    ScheduledAt(i64),
}

/// 撤销排队发件箱记录的事务结果。
#[derive(Clone, Debug, PartialEq, Eq)]
// 保留未装箱的 `LocalDraft` 字段以维持 `worker` 与 `app` 的公开模式匹配接口。
#[allow(clippy::large_enum_variant)]
pub enum UndoOutboxOutcome {
    Restored { draft_id: u32, draft: LocalDraft },
    AlreadySending,
    NotFound,
}

/// 一次过滤规则运行的结果统计（自动执行与手动运行共用）。
///
/// 计数的口径以真实执行结果为准：动作失败时保留邮件真实状态，并计入
/// `failed`，不把失败当作成功。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FilterRunReport {
    /// 交给规划器的邮件数。
    pub scanned: usize,
    /// 至少命中一条规则的邮件数。
    pub matched: usize,
    /// 全部动作成功的邮件数。
    pub succeeded: usize,
    /// 有动作失败的邮件数（邮件状态按实际结果保留）。
    pub failed: usize,
    /// 缺正文进入待处理、下次同步再求值的邮件数。
    pub deferred: usize,
    /// 已发起的自动转发数。
    pub forwarded: usize,
    /// 是否由用户手动触发。
    pub manual: bool,
}

impl FilterRunReport {
    /// 是否发生了需要告诉用户的事（没有命中与待处理时不打扰界面）。
    pub fn has_news(&self) -> bool {
        self.scanned > 0 && (self.matched > 0 || self.deferred > 0 || self.failed > 0)
    }

    /// 一行中文摘要，供状态栏与设置页反馈使用。
    pub fn summary(&self) -> String {
        let mut text = format!(
            "过滤规则：扫描 {} 封，命中 {} 封，成功 {} 封",
            self.scanned, self.matched, self.succeeded
        );
        if self.failed > 0 {
            text.push_str(&format!("，失败 {} 封（已保留原状态）", self.failed));
        }
        if self.deferred > 0 {
            text.push_str(&format!("，待正文 {} 封", self.deferred));
        }
        if self.forwarded > 0 {
            text.push_str(&format!("，已转发 {} 封", self.forwarded));
        }
        text
    }
}

/// 审计第 8 项：任务来源，用于按流量计费网络下的分类放行。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskSource {
    /// 后台自动触发：历史索引、正文预取、未主动请求的远程图片等。
    Background,
    /// 用户显式触发：手动同步、打开邮件正文、主动下载附件、发信等。
    Explicit,
}

/// 审计第 8 项：判定某类任务在当前计费省流状态下是否允许执行。
///
/// - 总开关关闭（`metered_pref_on == false`）时行为与原来完全一致：全部放行。
/// - 显式任务（用户主动发起）始终放行。
/// - 后台任务仅在「开关开启且系统网络被判定为按流量计费」时屏蔽；
///   计费状态未知（`Unknown` 归一化为非计费）时同样放行。
pub fn background_task_allowed(
    metered_pref_on: bool,
    network_metered: bool,
    source: TaskSource,
) -> bool {
    if !metered_pref_on || matches!(source, TaskSource::Explicit) {
        return true;
    }
    !network_metered
}

/// Summary of a folder inside the local "On This Computer" Maildir archive.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalArchiveFolder {
    pub path: String,
    pub name: String,
    pub unread_count: u32,
    pub total_count: usize,
}

/// Lightweight message row for a local Maildir archive folder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalArchiveMessageSummary {
    pub folder_path: String,
    pub filename: String,
    pub sender: String,
    pub recipients: String,
    pub subject: String,
    pub preview: String,
    pub date_ts: i64,
    pub date_display: String,
    pub unread: bool,
    pub flagged: bool,
    pub has_attachment: bool,
    pub size_bytes: u64,
}

/// One page of local archive message summaries.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalArchivePage {
    pub folder_path: String,
    pub offset: usize,
    pub total: usize,
    pub items: Vec<LocalArchiveMessageSummary>,
}

/// Attachment metadata extracted from a local archive RFC 822 message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalArchiveAttachment {
    pub index: usize,
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: usize,
}

/// Full parsed content of one local Maildir archive message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalArchiveMessageDetail {
    pub folder_path: String,
    pub filename: String,
    pub rfc_message_id: String,
    pub sender: String,
    pub recipients: String,
    pub cc: String,
    pub subject: String,
    pub date_ts: i64,
    pub date_display: String,
    pub body_text: String,
    pub body_html: Option<String>,
    pub unread: bool,
    pub flagged: bool,
    pub attachments: Vec<LocalArchiveAttachment>,
}

/// Source selection for exporting messages to `.mbox` or Maildir.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ArchiveExportSource {
    /// Export all cached messages in a specific account folder.
    AccountFolder { account_id: u32, folder_id: u32 },
    /// Export selected cached messages by their scoped `message_id`s.
    Messages { message_ids: Vec<u32> },
    /// Export all messages in a local Maildir archive folder.
    LocalArchiveFolder { folder_path: String },
}

/// Target format for archive export.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ArchiveExportFormat {
    Mbox,
    Maildir,
}

/// Commands sent from the GPUI frontend to the mail worker.
#[derive(Clone, Debug)]
pub enum MailRequest {
    VerifyAccount {
        config: AccountConfig,
        imap_password: String,
        smtp_password: Option<String>,
    },
    SaveAndSyncAccount {
        config: AccountConfig,
        imap_password: String,
        smtp_password: Option<String>,
    },
    StartMicrosoftOAuth {
        custom_client_id: String,
        /// 表单中已填写的邮箱，非空时作为 OAuth `login_hint` 预填登录页账号框。
        login_hint_email: Option<String>,
        editing_account_id: Option<u32>,
    },
    DeleteAccount {
        account_id: u32,
    },
    LoadAllCached,
    SyncAllAccounts {
        user_initiated: bool,
    },
    SyncAccount {
        account_id: u32,
        user_initiated: bool,
    },
    SyncFolder {
        account_id: u32,
        folder_id: u32,
        folder_path: String,
        user_initiated: bool,
    },
    /// 静默刷新统一视图对应的各账号远端文件夹（由后端按统一视图账号范围、
    /// 去重与冷却/脏标记策略执行，不弹成功或失败 Toast）。
    SyncUnifiedView {
        /// `None` 表示统一收件箱（`UnifiedInbox`）；`Some(view)` 表示对应角色统一视图。
        view: Option<UnifiedView>,
    },
    LoadUnifiedInbox {
        request_id: u64,
        query: String,
        filter: MessageFilter,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
    },
    LoadMessagesPage {
        request_id: u64,
        folder_id: u32,
        query: String,
        filter: MessageFilter,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
    },
    /// Cross-account / cross-folder local search (excludes Trash/Junk by default, deduped by message_id).
    ///
    /// `account_id` 为 `Some(id)` 时仅搜索该账号（智能文件夹绑定账号作用域），
    /// `None` 表示搜索全部已启用账号。
    SearchAllFolders {
        request_id: u64,
        query: String,
        account_id: Option<u32>,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
    },
    /// Online remote server search (IMAP UID SEARCH / Microsoft Graph `$search`).
    SearchServer {
        query: String,
        account_id: Option<u32>,
    },
    LoadMessageBody {
        account_id: u32,
        message_id: u32,
    },
    /// 忽略本地 `body_loaded` 缓存强制重新拉取正文并执行 OpenPGP 解密/验签。
    ReloadMessageBody {
        account_id: u32,
        message_id: u32,
        pgp_passphrase: Option<crate::pgp::TransientPassphrase>,
    },
    /// Fetch the complete raw RFC 822 message bytes for .eml export
    /// (IMAP `UID FETCH (BODY.PEEK[])` / Graph `/$value`).
    FetchRawMessage {
        account_id: u32,
        message_id: u32,
        uid: u32,
        folder_path: String,
    },
    SetSeen {
        account_id: u32,
        folder_path: String,
        message_id: u32,
        uid: u32,
        seen: bool,
    },
    SetFlagged {
        account_id: u32,
        folder_path: String,
        message_id: u32,
        uid: u32,
        flagged: bool,
    },
    ArchiveMessage {
        account_id: u32,
        message_id: u32,
    },
    DeleteMessage {
        account_id: u32,
        message_id: u32,
    },
    MoveMessage {
        account_id: u32,
        message_id: u32,
        target_folder_path: String,
    },
    /// F-3 撤销移动 / 删除 / 归档：在 `current_folder_path` 中按 RFC Message-ID
    /// 定位邮件并移回 `original_folder_path`（邮件已不在本地缓存，需服务端检索）。
    UndoMessageMove {
        account_id: u32,
        message_id: u32,
        rfc_message_id: String,
        current_folder_path: String,
        original_folder_path: String,
    },
    MarkSpam {
        account_id: u32,
        message_id: u32,
    },
    ExportForwardAttachments {
        message_id: u32,
    },
    SaveAttachment {
        attachment_id: u32,
        dest_path: std::path::PathBuf,
    },
    SaveAllAttachments {
        attachment_ids: Vec<u32>,
        dest_dir: std::path::PathBuf,
    },
    /// Strip an attachment from a message on the IMAP server (#289), replacing
    /// its MIME part with a `text/x-moz-deleted` placeholder to reclaim quota.
    StripAttachment {
        account_id: u32,
        message_id: u32,
        attachment_id: u32,
        attachment_name: String,
        size_bytes: usize,
    },
    SaveLocalDraft {
        draft: LocalDraft,
    },
    DeleteLocalDraft {
        draft_id: u32,
    },
    /// WP-10-5 保存 / 覆盖一条写信模板（`template.id == 0` 为新建）。
    SaveTemplate {
        template: MailTemplate,
    },
    /// WP-10-5 删除一条写信模板。
    DeleteTemplate {
        template_id: u32,
    },
    /// WP-10-5 重新加载模板列表（启动与读写后刷新 UI）。
    LoadTemplates,
    SendDraft {
        account_id: u32,
        draft: ComposeDraft,
        local_draft_id: Option<u32>,
        /// 撤销发送 / 入队追踪令牌（用于 `OutboxEnqueued` / `OutboxEnqueueFailed` 回执匹配）。
        undo_token: u64,
        /// 发送时机（立即 / 缓冲秒数 / 定时发送绝对 UTC 时间戳）。
        timing: SendTiming,
        pgp_override: crate::pgp::OutboundPgpOverride,
        pgp_passphrase: Option<crate::pgp::TransientPassphrase>,
    },
    RetryOutboxItem {
        account_id: u32,
        outbox_id: u32,
        pgp_passphrase: Option<crate::pgp::TransientPassphrase>,
    },
    /// 移除发件箱记录：删除 `Queued` / `Failed` / `Uncertain` 状态记录；正在投递（`Sending`）的记录不可删除。
    DeleteOutboxItem {
        account_id: u32,
        outbox_id: u32,
    },
    PrepareQuit,
    /// 将发件箱中的 `Queued` 或 `Failed` 记录恢复为草稿并从发件箱移除；`Sending` 返回 `AlreadySending`，`Uncertain` 返回 `NotFound`。
    UndoOutboxItem {
        account_id: u32,
        outbox_id: u32,
        token: u64,
    },
    LoadUnifiedView {
        request_id: u64,
        view: UnifiedView,
        query: String,
        filter: MessageFilter,
        quick_filters: QuickFilterSet,
        sort: MessageSort,
        offset: usize,
        limit: usize,
        /// 会话内需继续保留显示的外部消息 ID（目前仅 `UnifiedView::Unread` 使用：
        /// 曾在该视图出现过的邮件即使已读，只要程序未退出仍继续展示）。
        retained_ids: Vec<u32>,
    },
    ListCachedAttachments {
        query: String,
        offset: usize,
        limit: usize,
    },
    ListKnownContacts {
        request_id: u64,
        query: String,
        offset: usize,
        limit: usize,
        /// 审计第 20 项：自动收集开关状态。`false` 时邮件派生候选不出现在
        /// 结果里（手工 / 导入 / 已同步的 CardDAV 联系人始终保留）；
        /// 联系人页统计请求传 `true` 保持原口径。
        auto_collect: bool,
    },
    /// Fetch the next batch of older messages from the remote server for `folder_id`
    /// (`0` = all inbox folders across configured accounts).
    LoadOlderMessages {
        folder_id: u32,
        limit: usize,
    },
    /// 任务四后台历史索引：拉取一小批更早邮件入库（worker 自选下一个待索引的
    /// 统一收件箱文件夹）。单队列事件驱动：批次完成后由 app 端决定是否续排，
    /// 已入队的读信、搜索和发信请求自然插队，同一时刻最多一个在途批次。
    BackfillHistoryBatch,
    /// Clear all cached message bodies (headers and accounts are kept).
    ClearBodyCaches,
    /// 按保留天数清理本地已过期正文与附件缓存（0 = 永久保留）。
    PruneExpiredDownloads {
        keep_days: u32,
    },
    /// Batch-mark every message in `folder_path` as read on the server
    /// (IMAP: chunked `UID STORE +FLAGS (\Seen)`; Graph: per-message update
    /// over cached unread messages), zero the folder's local unread count
    /// and emit refreshed folders.
    MarkFolderAllRead {
        account_id: u32,
        folder_id: u32,
        folder_path: String,
    },
    /// Empty a Trash / Junk folder on the server: IMAP marks every message
    /// `\Deleted` and expunges. Not supported for Graph accounts (dropped in
    /// the UI); clears the folder's local cache and emits refreshed folders.
    EmptyFolder {
        account_id: u32,
        folder_id: u32,
        folder_path: String,
    },
    /// F-4 草稿自动保存：静默变体（不回发「草稿已保存」状态行，仅回发
    /// `DraftsUpdated` 与 `DraftSaved`，避免打字期间状态栏抖动）。
    AutosaveLocalDraft {
        draft: LocalDraft,
    },
    /// F-5 用户联系人写入（`id == 0` 插入，其余按 id 更新；邮箱唯一冲突报错）。
    SaveUserContact {
        contact: UserContact,
    },
    /// F-5 删除用户联系人（仅 `user_contacts` 表中的自定义联系人可删）。
    DeleteUserContact {
        contact_id: u32,
    },
    /// F-5 批量导入用户联系人（按邮箱去重，已存在的跳过）。
    ImportUserContacts {
        contacts: Vec<UserContact>,
    },
    /// 向指定已启用 CardDAV 源新建或更新联系人（`existing_href` 为空表示新建）。
    SaveRemoteContact {
        source_id: u32,
        existing_href: Option<String>,
        existing_etag: Option<String>,
        contact: UserContact,
    },
    /// 从指定已启用 CardDAV 源删除联系人。
    DeleteRemoteContact {
        source_id: u32,
        href: String,
        etag: Option<String>,
    },
    /// F-6 附件总览图片预览：读取本地缓存的附件字节。
    FetchAttachmentBytes {
        attachment_id: u32,
    },
    /// F-7 一键退订（RFC 8058）：对 https 句柄 POST `List-Unsubscribe=One-Click`。
    UnsubscribeOneClick {
        url: String,
    },
    /// Enable or disable background IMAP IDLE / Graph pulse push watchers.
    SetPushEnabled {
        enabled: bool,
    },
    /// Persist reordered account list in `accounts.toml`.
    ReorderAccounts {
        account_ids: Vec<u32>,
    },
    /// Enable or disable a single account in `accounts.toml` and update watchers/sync.
    SetAccountEnabled {
        account_id: u32,
        enabled: bool,
    },
    /// WP-08: Load lightweight summaries for all messages in a conversation thread.
    LoadThreadChildren {
        account_id: u32,
        message_id: u32,
        subject: String,
    },
    /// WP-08: Replace tags on a cached message.
    SetMessageTags {
        account_id: u32,
        message_id: u32,
        tags: Vec<String>,
    },
    /// WP-08: Snooze or unsnooze a message until `until_ts` (`0` = clear snooze).
    SnoozeMessage {
        account_id: u32,
        message_id: u32,
        until_ts: i64,
    },
    /// WP-08: Copy a message to another folder (same account or cross-account).
    CopyMessage {
        account_id: u32,
        message_id: u32,
        target_account_id: u32,
        target_folder_path: String,
    },
    /// WP-07: Load all custom tags from SQLite for the sidebar Tags section.
    ListTags,
    /// WP-07: Create a new IMAP folder (or subfolder) on the server and refresh folders.
    CreateFolder {
        account_id: u32,
        folder_path: String,
    },
    /// WP-07: Rename a custom IMAP folder on the server and update local cache.
    RenameFolder {
        account_id: u32,
        folder_id: u32,
        old_path: String,
        new_name: String,
    },
    /// WP-07: Delete a custom IMAP folder on the server and remove it from local cache.
    DeleteFolder {
        account_id: u32,
        folder_id: u32,
        folder_path: String,
    },
    /// 屏蔽发件人名单变更后的存量清理：worker 扫描各账号收件箱，把命中邮件
    /// 移入该账号有效废纸篓（界面线程不再直接开库扫描）。
    SweepBlockedSenders,
    /// 手动在现有邮件上运行过滤规则：`folder_ids` 为空表示各启用账号的收件箱，
    /// 否则只处理这些文件夹（`folder_id` 需属于某个启用账号）。
    RunFilterRules {
        folder_ids: Vec<u32>,
    },
    /// 切换邮件数据存储目录（复用目标目录已有邮件或迁移当前邮件）。
    ChangeMailDataDir {
        /// `None` 表示恢复默认目录（`<app_data_dir>\mail`）。
        target_dir: Option<std::path::PathBuf>,
        mode: cache::MailDirSwitchMode,
        /// 随目录切换一并导入的关联账号配置（来自目标目录上级配置库）。
        import_accounts: Vec<config::AccountConfig>,
    },
    /// 已读回执（RFC 8098）：对一封邮件的回执请求给出答复。
    ///
    /// `send == false` 只记录「不发送」（此后不再询问）；`send == true` 构造 MDN
    /// 并投递，服务端确认受理后才记为已发，失败留在「待投递」以便重试。
    AnswerReadReceipt {
        account_id: u32,
        message_id: u32,
        send: bool,
        /// 由策略 `always` 自动触发（写进 MDN 的 `MDN-sent-automatically`）。
        automatic: bool,
    },
    /// 审计第 8 项：同步网络计费省流状态到 worker（内存标志，避免每个任务都查系统）。
    ///
    /// `metered` 已由前端归一化：总开关关闭或系统状态未知时为 `false`；
    /// worker 收到后用 [`background_task_allowed`] 屏蔽后台历史索引批次。
    SetMeteredNetwork {
        pref_enabled: bool,
        metered: bool,
    },
    /// 列出本机归档（`local_archive` Maildir）中的所有文件夹及统计信息。
    ListLocalArchiveFolders,
    /// 分页列出指定本机归档文件夹中的邮件摘要。
    ListLocalArchiveMessages {
        folder_path: String,
        offset: usize,
        limit: usize,
    },
    /// 读取本机归档单封邮件的解析后正文与附件元数据。
    LoadLocalArchiveMessage {
        folder_path: String,
        filename: String,
    },
    /// 在本机归档中新建（或确保存在）文件夹。
    CreateLocalArchiveFolder {
        folder_path: String,
    },
    /// 从本机归档文件夹中删除指定邮件条目。
    DeleteLocalArchiveMessage {
        folder_path: String,
        filename: String,
    },
    /// 将本机归档中的一封邮件移动到另一个本机归档文件夹。
    MoveLocalArchiveMessage {
        src_folder: String,
        filename: String,
        dest_folder: String,
    },
    /// 流式导入 `.mbox` 文件到本机归档指定文件夹。
    ImportMboxToLocalArchive {
        mbox_path: std::path::PathBuf,
        target_folder: String,
    },
    /// 将账号缓存文件夹、选中邮件或本机归档文件夹导出为 `.mbox` 文件或 Maildir 目录。
    ExportArchive {
        source: ArchiveExportSource,
        format: ArchiveExportFormat,
        dest_path: std::path::PathBuf,
    },
}

/// Events emitted from the mail worker back to the GPUI frontend.
/// 一次收件箱同步中确认新到达且仍保持未读的邮件摘要，用于驱动桌面新邮件通知。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewInboxMail {
    pub account_id: u32,
    pub folder_id: u32,
    pub message_id: u32,
    pub uid: u32,
    pub rfc_message_id: String,
    pub remote_id: String,
    pub sender: String,
    pub subject: String,
    pub date_ts: i64,
}

#[derive(Clone, Debug)]
pub enum WorkerEvent {
    AccountVerified {
        ok: bool,
        message: String,
    },
    AccountSaved {
        account: AccountConfig,
    },
    AccountDeleted {
        account_id: u32,
    },
    /// Full reordered/updated account list emitted after reorder or enable toggle.
    AccountsUpdated {
        accounts: Vec<AccountConfig>,
    },
    FoldersLoaded {
        account_id: u32,
        folders: Vec<FolderSummary>,
    },
    /// 收件箱同步（排除首次建库、UIDVALIDITY 重置、历史回溯与撤销移动）确认有真正新到达的未读邮件。
    /// `messages` 按 `date_ts DESC, uid DESC` 排序（最新在前），已完成屏蔽名单与过滤规则处理。
    NewInboxMessages {
        account_id: u32,
        folder_id: u32,
        messages: Vec<NewInboxMail>,
    },
    MessagesPageLoaded {
        request_id: u64,
        page: MailPage,
    },
    MessageBodyLoaded(MessageDetail),
    /// Complete raw MIME bytes fetched for one message (.eml export).
    RawMessageFetched {
        message_id: u32,
        bytes: Vec<u8>,
    },
    DraftsUpdated {
        drafts: Vec<LocalDraft>,
    },
    OutboxUpdated {
        account_id: u32,
        items: Vec<OutboxItem>,
    },
    /// WP-10-5 写信模板列表（加载 / 保存 / 删除后推送）。
    TemplatesUpdated {
        templates: Vec<MailTemplate>,
    },
    /// 撤销发送缓冲：待发记录已持久化到发件箱（Queued + 到期时间），
    /// UI 据此绑定撤销 / 立即发送目标，并确认原草稿已交接落盘。
    QuitPrepared {
        result: Result<(), String>,
    },
    OutboxUndoResult {
        token: u64,
        account_id: u32,
        outbox_id: u32,
        result: Result<UndoOutboxOutcome, String>,
    },
    OutboxEnqueueFailed {
        token: u64,
        message: String,
        recovered_draft_id: Option<u32>,
    },
    OutboxEnqueued {
        token: u64,
        account_id: u32,
        outbox_id: u32,
        /// 实际持久化的 UTC 到期时间戳（秒）；立即发送为 `None`。
        send_at: Option<i64>,
        /// 是否属于用户定时发送（与短时撤销缓冲区分）。
        scheduled: bool,
    },
    /// Microsoft OAuth 重授权返回了与编辑中账号不一致的邮箱：保留原账号、凭据与
    /// 缓存完全不动，提示用户重新选择原邮箱授权或通过「添加账号」流程接入新邮箱。
    OAuthRebindRejected {
        account_id: Option<u32>,
        returned_email: String,
    },
    /// 编辑已有账号重新授权成功：仅新令牌已写入 Keyring，账号配置与缓存未动，
    /// UI 提示后保留当前编辑表单（不清空未保存的修改）。
    OAuthReauthorized {
        account_id: u32,
        email: String,
    },
    DraftSent {
        account_id: u32,
        outbox_id: u32,
        subject: String,
        pgp_warning: Option<String>,
    },
    /// 邮件已由服务端接收，但保存到 IMAP「已发送」文件夹失败。
    SentCopySaveFailed {
        account_id: u32,
        outbox_id: u32,
        subject: String,
        message: String,
    },
    /// 发件箱记录投递失败或结果待确认（替代通用 Error 避免重复提示）。
    OutboxDeliveryFailed {
        account_id: u32,
        outbox_id: u32,
        status: OutboxStatus,
        subject: String,
        message: String,
    },
    /// 文件夹同步/打开失败或已在服务端移除（含 `[NONEXISTENT]` 与 404）。
    FolderSyncFailed {
        account_id: u32,
        folder_id: u32,
        folder_path: String,
        folder_name: String,
        user_initiated: bool,
        removed_from_server: bool,
        message: String,
    },
    /// 单文件夹远端同步完成并写入本地缓存（供统一视图与会话线程增量刷新）。
    FolderSynced {
        account_id: u32,
        folder_id: u32,
        folder_path: String,
        folder_name: String,
    },
    /// 过滤规则运行结果（收件箱同步后的自动执行与设置页的手动运行共用）。
    FilterRulesFinished {
        /// 涉及账号；手动运行覆盖多个账号时为 `None`。
        account_id: Option<u32>,
        report: FilterRunReport,
    },
    /// 单账号同步结束，携带未成功同步的文件夹详情，避免笼统报「同步完成」。
    AccountSyncFinished {
        account_id: u32,
        user_initiated: bool,
        failed_folders: Vec<(String, String)>,
    },
    /// 正文远程抓取失败（与选中邮件匹配，不清理无关待处理状态）。
    MessageBodyLoadFailed {
        account_id: u32,
        message_id: u32,
        message: String,
    },
    /// .eml 原文拉取失败。
    EmlExportFailed {
        account_id: u32,
        message_id: u32,
        message: String,
    },
    /// 已读回执的答复结果：`answer` 是落盘后的状态（失败留在 `Pending` 可重试，
    /// 未落盘为 `None`），`result` 只在投递失败时带原因。
    ReceiptAnswered {
        account_id: u32,
        message_id: u32,
        answer: Option<receipt::ReceiptAnswer>,
        result: Result<(), String>,
    },
    AttachmentSaved {
        path: std::path::PathBuf,
    },
    AttachmentsSaved {
        count: usize,
        dest_dir: std::path::PathBuf,
    },
    /// 某个按需下载的远程附件已落盘缓存。
    AttachmentDownloaded {
        message_id: u32,
        attachment_id: u32,
        size_bytes: usize,
    },
    /// An attachment was stripped from its message on the server (#289).
    AttachmentStripped {
        account_id: u32,
        message_id: u32,
        attachment_id: u32,
        attachments: Vec<AttachmentMeta>,
    },
    /// Stripping an attachment from the server failed.
    AttachmentStripFailed {
        account_id: u32,
        message_id: u32,
        attachment_id: u32,
        message: String,
    },
    /// A message was moved to the account's archive folder on the server and
    /// removed from the local cache; the UI should refresh its lists.
    /// `dest_folder_path` / `rfc_message_id` 供撤销使用；`dest_folder_path` 为空
    /// 表示无法定位邮件（不提供撤销）。
    MessageArchived {
        account_id: u32,
        message_id: u32,
        dest_folder_path: String,
        rfc_message_id: String,
    },
    /// A message was moved to the account's trash folder (or permanently
    /// deleted) on the server and removed from the local cache.
    MessageDeleted {
        account_id: u32,
        message_id: u32,
        dest_folder_path: String,
        rfc_message_id: String,
    },
    /// A page of cross-folder local search results was loaded.
    AllFoldersSearchLoaded {
        request_id: u64,
        page: MailPage,
    },
    /// Online server search results (IMAP / Graph) for `query`.
    ServerSearchResults {
        query: String,
        items: Vec<MessageSummary>,
    },
    /// A message was moved to an explicit target folder on the server and
    /// removed from the old folder's local cache.
    MessageMoved {
        account_id: u32,
        message_id: u32,
        target_folder_path: String,
        rfc_message_id: String,
    },
    /// A message was moved to the account's spam/junk folder on the server and
    /// removed from the old folder's local cache.
    MessageMarkedSpam {
        account_id: u32,
        message_id: u32,
        dest_folder_path: String,
        rfc_message_id: String,
    },
    /// Cached attachments of a forwarded message were exported to a temp directory.
    ForwardAttachmentsExported {
        message_id: u32,
        paths: Vec<String>,
    },
    /// A page of one unified view (starred / sent / archive) was loaded.
    UnifiedViewLoaded {
        request_id: u64,
        view: UnifiedView,
        page: MailPage,
    },
    /// A page of cached attachments was loaded for the gallery view.
    CachedAttachmentsLoaded {
        items: Vec<CachedAttachment>,
    },
    /// Aggregated known contacts were loaded for the contacts view.
    KnownContactsLoaded {
        request_id: u64,
        items: Vec<KnownContact>,
    },
    /// WP-08: Thread children summaries loaded for inline list expansion.
    ThreadChildrenLoaded {
        account_id: u32,
        head_message_id: u32,
        children: Vec<MessageSummary>,
    },
    /// WP-08: Message tags updated.
    MessageTagsUpdated {
        account_id: u32,
        message_id: u32,
        tags: Vec<String>,
    },
    /// WP-08: Message snoozed or unsnoozed.
    MessageSnoozed {
        account_id: u32,
        message_id: u32,
        until_ts: i64,
    },
    /// WP-08: Message copied to target folder.
    MessageCopied {
        message_id: u32,
        target_account_id: u32,
        target_folder_path: String,
    },
    /// WP-07: Custom tags loaded for the sidebar Tags section.
    TagsLoaded {
        tags: Vec<cache::TagItem>,
    },
    /// F-4 草稿落库完成（含新增分配的本地 ID；写信页据此绑定 `compose_draft_id`
    /// 并在自动保存后显示「草稿已自动保存 HH:MM」）。
    DraftSaved {
        draft_id: u32,
    },
    /// F-5 批量导入结果（`skipped` 为因邮箱重复被跳过的条数）。
    ContactsImported {
        added: usize,
        skipped: usize,
    },
    /// F-6 附件总览图片预览所需的附件字节（仅图片附件点击时抓取）。
    AttachmentBytesFetched {
        attachment_id: u32,
        filename: String,
        mime_type: String,
        bytes: Vec<u8>,
    },
    /// Result of fetching an older batch of messages from the remote server.
    OlderMessagesLoaded {
        folder_id: u32,
        fetched_count: usize,
        has_more_remote: bool,
    },
    /// 任务四后台历史索引：单文件夹单批完成。`folder_id == 0` 表示已无待索引
    /// 目标（全部拉完或全部放弃），app 端据此停止续排；`has_more_remote` 为
    /// 处理后是否仍有待索引的收件箱（已过滤停用 / 退出统一视图 / 本会话放弃）。
    BackfillHistoryBatchDone {
        folder_id: u32,
        fetched_count: usize,
        body_only: bool,
        has_more_remote: bool,
    },
    /// 邮件存储目录切换结果（成功或失败）。
    MailDataDirChanged {
        ok: bool,
        mail_data_dir: std::path::PathBuf,
        message: String,
    },
    /// 本机归档文件夹列表加载完成。
    LocalArchiveFoldersLoaded {
        folders: Vec<LocalArchiveFolder>,
    },
    /// 本机归档文件夹邮件摘要分页加载完成。
    LocalArchiveMessagesLoaded {
        page: LocalArchivePage,
    },
    /// 本机归档单封邮件详情加载完成。
    LocalArchiveMessageLoaded {
        detail: LocalArchiveMessageDetail,
    },
    /// 本机归档邮件条目已删除。
    LocalArchiveMessageDeleted {
        folder_path: String,
        filename: String,
    },
    /// 本机归档邮件条目已移动。
    LocalArchiveMessageMoved {
        src_folder: String,
        filename: String,
        dest_folder: String,
    },
    /// `.mbox` 文件流式导入本机归档完成。
    MboxImported {
        target_folder: String,
        imported: usize,
        skipped: usize,
    },
    /// 邮件导出为 `.mbox` 或 Maildir 完成（含成功/失败计数与错误摘要）。
    ArchiveExported {
        format: ArchiveExportFormat,
        dest_path: std::path::PathBuf,
        exported: usize,
        failed: usize,
        errors: Vec<String>,
    },
    /// CardDAV 远端联系人保存成功（本地缓存与联系人列表已同步刷新）。
    RemoteContactSaved {
        source_id: u32,
        email: String,
        display_name: String,
    },
    /// CardDAV 远端联系人删除成功（本地缓存与联系人列表已同步刷新）。
    RemoteContactDeleted {
        source_id: u32,
        href: String,
    },
    /// CardDAV 远端联系人写入/删除失败（含 412 版本冲突等）。
    RemoteContactWriteFailed {
        source_id: u32,
        message: String,
    },
    Status {
        account_id: Option<u32>,
        text: String,
    },
    Error {
        account_id: Option<u32>,
        message: String,
    },
}

/// Format a Unix timestamp for message list rows according to `date_style` and `clock_style`.
///
/// 显式设置只覆盖自己那一项；`"system"` 跟随系统（Windows 下读
/// `GetDateFormatEx` / `GetTimeFormatEx` 的本地写法）。只有缺有效时间戳、
/// 或系统格式读不出来时，才把 `fallback` 原样交回。
pub fn format_message_date(
    date_ts: i64,
    fallback: &str,
    date_style: &str,
    clock_style: &str,
    now_ts: i64,
) -> String {
    let Some((local_msg, local_now)) = local_pair(date_ts, now_ts) else {
        return fallback.to_string();
    };
    if local_msg.date_naive() == local_now.date_naive() {
        return format_clock_part(&local_msg, clock_style);
    }
    use chrono::Datelike;
    if local_msg.year() == local_now.year() {
        return format_month_day_part(&local_msg, date_style);
    }
    format_year_month_day_part(&local_msg, date_style)
}

/// Format a Unix timestamp with date and time for reading-pane headers.
pub fn format_message_datetime(
    date_ts: i64,
    fallback: &str,
    date_style: &str,
    clock_style: &str,
) -> String {
    // 无有效时间戳：与列表行一致，把预格式化字符串原样交回。
    if date_ts <= 0 {
        return fallback.to_string();
    }
    let Some(msg_dt) = chrono::DateTime::from_timestamp(date_ts, 0) else {
        return fallback.to_string();
    };
    let local_msg = msg_dt.with_timezone(&chrono::Local);
    let date_part = format_year_month_day_part(&local_msg, date_style);
    let time_part = format_clock_part(&local_msg, clock_style);
    format!("{date_part} {time_part}")
}

/// 消息时间与「现在」的本地时间；时间戳缺失或超出范围时 `None`。
fn local_pair(
    date_ts: i64,
    now_ts: i64,
) -> Option<(
    chrono::DateTime<chrono::Local>,
    chrono::DateTime<chrono::Local>,
)> {
    // 无有效时间戳：只有这一种情况才该退回预格式化字符串。
    if date_ts <= 0 {
        return None;
    }
    let msg_dt = chrono::DateTime::from_timestamp(date_ts, 0)?;
    let now_dt = chrono::DateTime::from_timestamp(now_ts, 0)?;
    Some((
        msg_dt.with_timezone(&chrono::Local),
        now_dt.with_timezone(&chrono::Local),
    ))
}

fn format_clock_part(dt: &chrono::DateTime<chrono::Local>, clock_style: &str) -> String {
    use chrono::Timelike;
    match clock_style {
        // 显式制式写死英文 AM/PM：界面的其他时间标签也用同一写法。
        "12h" => {
            let (is_pm, hour12) = dt.hour12();
            let suffix = if is_pm { "PM" } else { "AM" };
            format!("{hour12}:{:02} {suffix}", dt.minute())
        }
        "24h" => dt.format("%H:%M").to_string(),
        // 跟随系统：12／24 小时与 AM/PM 写法都由桌面决定；读不出来退回 24 小时。
        _ => system_clock(dt).unwrap_or_else(|| dt.format("%H:%M").to_string()),
    }
}

/// 日期字段的排列顺序。「跟随系统」时由系统短日期探测得出。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[allow(clippy::enum_variant_names)]
enum DateOrder {
    MonthFirst,
    DayFirst,
    YearFirst,
}

/// 系统短日期的写法：字段顺序，以及日与月之间是否带点（德语 `25.12.2026`）。
#[derive(Clone, Copy, Debug)]
struct SystemDateStyle {
    order: DateOrder,
    day_dot: bool,
}

/// 从系统短日期里读字段顺序：25 日与 12 月不会互相混淆，谁先出现谁在前。
/// 认不出的写法返回 `None`，让调用方退回固定数字格式。
fn date_order_from_probe(probe: &str) -> Option<DateOrder> {
    let day = probe.find("25");
    let month = probe.find("12");
    let year = probe.find("2026");
    match (year, day, month) {
        (Some(y), Some(d), Some(m)) if y < d && y < m => Some(DateOrder::YearFirst),
        (_, Some(d), Some(m)) if d < m => Some(DateOrder::DayFirst),
        (_, Some(_), Some(_)) => Some(DateOrder::MonthFirst),
        _ => None,
    }
}

/// 按系统顺序拼出日期部分；`year` 为空即「当年只写月日」。
fn assemble_date(
    style: SystemDateStyle,
    month: u32,
    month_name: &str,
    day: u32,
    year: Option<i32>,
) -> String {
    match (style.order, year) {
        (DateOrder::YearFirst, Some(y)) => format!("{y}-{month:02}-{day:02}"),
        (DateOrder::YearFirst, None) => format!("{month:02}-{day:02}"),
        (DateOrder::MonthFirst, Some(y)) => format!("{month_name} {day}, {y}"),
        (DateOrder::MonthFirst, None) => format!("{month_name} {day}"),
        (DateOrder::DayFirst, Some(y)) if style.day_dot => format!("{day}. {month_name} {y}"),
        (DateOrder::DayFirst, Some(y)) => format!("{day} {month_name} {y}"),
        (DateOrder::DayFirst, None) if style.day_dot => format!("{day}. {month_name}"),
        (DateOrder::DayFirst, None) => format!("{day} {month_name}"),
    }
}

/// 「跟随系统」的日期部分；系统格式读不出来时 `None`。
fn system_date_part(dt: &chrono::DateTime<chrono::Local>, with_year: bool) -> Option<String> {
    use chrono::Datelike;
    let style = system_date_style()?;
    // 年首顺序（中日韩等）写数字月，用不上本地月份名。
    let month_name = match style.order {
        DateOrder::YearFirst => String::new(),
        _ => system_month_name(dt.month())?,
    };
    Some(assemble_date(
        style,
        dt.month(),
        &month_name,
        dt.day(),
        with_year.then_some(dt.year()),
    ))
}

/// 系统日期 / 时钟的读取入口：非 Windows 平台没有可比对的设置，直接 `None`。
#[cfg(windows)]
fn system_date_style() -> Option<SystemDateStyle> {
    sysdate::style()
}

#[cfg(not(windows))]
fn system_date_style() -> Option<SystemDateStyle> {
    None
}

#[cfg(windows)]
fn system_month_name(month: u32) -> Option<String> {
    sysdate::month_name(month)
}

#[cfg(not(windows))]
fn system_month_name(_month: u32) -> Option<String> {
    None
}

#[cfg(windows)]
fn system_clock(dt: &chrono::DateTime<chrono::Local>) -> Option<String> {
    sysdate::clock(dt)
}

#[cfg(not(windows))]
fn system_clock(_dt: &chrono::DateTime<chrono::Local>) -> Option<String> {
    None
}

/// 读取当前系统用户区域标签（BCP 47，例如 `zh-CN`、`en-US`）。
#[cfg(windows)]
pub fn system_locale_tag() -> Option<String> {
    sysdate::locale_tag()
}

/// 非 Windows 平台暂不探测系统区域标签，返回 `None`。
#[cfg(not(windows))]
pub fn system_locale_tag() -> Option<String> {
    None
}

/// 压掉系统格式里多余的空白（有些区域给月份补空格）与首尾空白。
#[cfg(windows)]
fn collapse_spaces(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn month_abbr(month: u32) -> &'static str {
    match month {
        1 => "Jan",
        2 => "Feb",
        3 => "Mar",
        4 => "Apr",
        5 => "May",
        6 => "Jun",
        7 => "Jul",
        8 => "Aug",
        9 => "Sep",
        10 => "Oct",
        11 => "Nov",
        _ => "Dec",
    }
}

fn format_month_day_part(dt: &chrono::DateTime<chrono::Local>, date_style: &str) -> String {
    use chrono::Datelike;
    let m = dt.month();
    let d = dt.day();
    match date_style {
        "month_first" => format!("{} {d}", month_abbr(m)),
        "day_first" => format!("{d} {}", month_abbr(m)),
        "year_first" => format!("{m:02}-{d:02}"),
        // 跟随系统：顺序取本机写法，年月日版式仍与本应用其他日期一致。
        _ => system_date_part(dt, false).unwrap_or_else(|| format!("{m:02}-{d:02}")),
    }
}

fn format_year_month_day_part(dt: &chrono::DateTime<chrono::Local>, date_style: &str) -> String {
    use chrono::Datelike;
    let y = dt.year();
    let m = dt.month();
    let d = dt.day();
    match date_style {
        "month_first" => format!("{} {d}, {y}", month_abbr(m)),
        "day_first" => format!("{d} {} {y}", month_abbr(m)),
        "year_first" => format!("{y}-{m:02}-{d:02}"),
        _ => system_date_part(dt, true).unwrap_or_else(|| format!("{y}-{m:02}-{d:02}")),
    }
}

/// Detect whether subject or user-authored compose body mentions an attachment keyword
/// without any attached files. Quoted reply/forward blocks, `>` quote lines and the
/// `-- ` signature block are ignored (ported from the Linux app's
/// `mail::attachment_reminder`). Keywords starting with a letter must match at the
/// start of a word, so "reattached" does not trigger "attach"; keywords starting
/// with any other character (Chinese words such as "附件") match anywhere, since
/// Chinese carries no whitespace word boundaries.
pub fn detect_attachment_reminder(subject: &str, body: &str, keywords_csv: &str) -> Option<String> {
    detect_attachment_reminder_with_template(subject, body, keywords_csv, "")
}

/// Like [`detect_attachment_reminder`], while also recognizing a custom
/// `reply_header_template` as a quoted-reply separator so words inside the
/// quoted original (e.g. `"attached"`) do not trigger false positives.
pub fn detect_attachment_reminder_with_template(
    subject: &str,
    body: &str,
    keywords_csv: &str,
    reply_header_template: &str,
) -> Option<String> {
    let hay = strip_quoted_and_signature_with_template(subject, body, reply_header_template)
        .to_lowercase();
    keywords_csv
        .split([',', '，'])
        .map(str::trim)
        .filter(|kw| !kw.is_empty())
        .find(|kw| mentions_keyword(&hay, &kw.to_lowercase()))
        .map(|kw| kw.to_string())
}

fn is_builtin_or_common_reply_header(trimmed: &str) -> bool {
    if trimmed == "------------------ 原始邮件 ------------------"
        || trimmed == "------------------ 转发邮件 ------------------"
        || trimmed == "-----Original Message-----"
        || trimmed == "---------- Forwarded message ---------"
    {
        return true;
    }
    if trimmed.starts_with("On ") && (trimmed.ends_with("wrote:") || trimmed.ends_with("wrote："))
    {
        return true;
    }
    trimmed.ends_with("写道：") || trimmed.ends_with("写道:")
}

fn matches_custom_reply_header_line(trimmed: &str, template: &str) -> bool {
    let first_tpl_line = template
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    if first_tpl_line.is_empty() {
        return false;
    }
    let mut normalized = first_tpl_line.to_string();
    for ph in ["{name}", "{address}", "{date}", "{time}", "{subject}"] {
        normalized = normalized.replace(ph, "\x00");
    }
    let parts: Vec<&str> = normalized.split('\x00').collect();
    if parts.iter().all(|p| p.trim().is_empty()) {
        return false;
    }
    let mut rest = trimmed;
    for (idx, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        if idx == 0 {
            let Some(after) = rest.strip_prefix(part) else {
                return false;
            };
            rest = after;
        } else if idx == parts.len() - 1 {
            return rest.ends_with(part);
        } else {
            let Some(pos) = rest.find(part) else {
                return false;
            };
            rest = &rest[pos + part.len()..];
        }
    }
    true
}

/// The subject plus the user-authored part of `body`: the lines after a quoted
/// reply separator, the lines starting with `>` and everything from the `-- `
/// signature marker on are left out — quoted originals and signature disclaimers
/// are not the user saying that something is attached.
fn strip_quoted_and_signature_with_template(
    subject: &str,
    body: &str,
    reply_header_template: &str,
) -> String {
    let mut authored = String::with_capacity(subject.len() + body.len() + 2);
    authored.push_str(subject);
    authored.push('\n');
    for line in body.lines() {
        let trimmed = line.trim();
        if is_builtin_or_common_reply_header(trimmed)
            || matches_custom_reply_header_line(trimmed, reply_header_template)
        {
            break;
        }
        if trimmed.starts_with('>') {
            continue;
        }
        // 标准签名分隔行（`-- `，用户常丢尾部空格写成 `--`）：其后整块剥离。
        if trimmed == "--" {
            break;
        }
        authored.push_str(line);
        authored.push('\n');
    }
    authored
}

/// Whether the lowercased `kw` occurs in the lowercased `hay`: a keyword that
/// starts with an ASCII letter must start a word (mirrors the Linux app's
/// `starts_word`), any other keyword matches anywhere — CJK characters count
/// as letters, but Chinese words carry no whitespace boundaries.
fn mentions_keyword(hay: &str, kw: &str) -> bool {
    if kw.is_empty() {
        return false;
    }
    let first = kw.chars().next().unwrap();
    if !first.is_ascii_alphabetic() {
        return hay.contains(kw);
    }
    hay.match_indices(kw).any(|(at, _)| {
        hay[..at]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric())
    })
}

/// Format the attribution header placed above quoted messages in replies.
///
/// An empty template returns the built-in Chinese attribution block; custom templates
/// substitute `{name}`, `{address}`, `{date}`, `{time}`, and `{subject}`.
pub fn format_reply_header(
    template: &str,
    sender: &str,
    date_display: &str,
    subject: &str,
) -> String {
    let tpl = template.trim();
    if tpl.is_empty() {
        return format!(
            "------------------ 原始邮件 ------------------\n发件人：{sender}\n时间：{date_display}\n主题：{subject}"
        );
    }
    let (name, address) = if let (Some(open), Some(close)) = (sender.find('<'), sender.rfind('>')) {
        if close > open {
            (
                sender[..open].trim().to_string(),
                sender[open + 1..close].trim().to_string(),
            )
        } else {
            (sender.trim().to_string(), sender.trim().to_string())
        }
    } else {
        (sender.trim().to_string(), sender.trim().to_string())
    };
    let name_out = if name.is_empty() {
        address.clone()
    } else {
        name
    };
    let (date_part, time_part) = split_reply_date_and_time(date_display);
    tpl.replace("{name}", &name_out)
        .replace("{address}", &address)
        .replace("{date}", date_part)
        .replace("{time}", time_part)
        .replace("{subject}", subject)
}

fn split_reply_date_and_time(date_display: &str) -> (&str, &str) {
    let s = date_display.trim();
    if s.is_empty() {
        return ("", "");
    }
    // 兼容 12 小时制末尾 `" AM"` / `" PM"`：先剥离后缀再按最后一个空格切出时间部分。
    if let Some((before_meridiem, meridiem)) = s.rsplit_once(' ') {
        if meridiem.eq_ignore_ascii_case("AM") || meridiem.eq_ignore_ascii_case("PM") {
            let before_trim = before_meridiem.trim_end();
            if let Some((d, t)) = before_trim.rsplit_once(' ') {
                if t.contains(':') {
                    let time_start =
                        s.len() - (before_trim.len() - d.len() - 1 + 1 + meridiem.len());
                    return (d.trim(), s[time_start..].trim());
                }
            }
            if before_trim.contains(':') {
                return ("", s);
            }
        }
    }
    match s.rsplit_once(' ') {
        Some((d, t)) if t.contains(':') => (d.trim(), t.trim()),
        _ if s.contains(':') => ("", s),
        _ => (s, s),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_task_allowed_follows_pref_and_source() {
        // 总开关关闭：无论网络与任务来源，行为与原来一致（全部放行）。
        assert!(background_task_allowed(false, true, TaskSource::Background));
        assert!(background_task_allowed(
            false,
            false,
            TaskSource::Background
        ));
        assert!(background_task_allowed(false, true, TaskSource::Explicit));
        // 总开关开启：显式任务始终放行，后台任务仅在非计费网络放行。
        assert!(background_task_allowed(true, false, TaskSource::Background));
        assert!(!background_task_allowed(true, true, TaskSource::Background));
        assert!(background_task_allowed(true, true, TaskSource::Explicit));
        assert!(background_task_allowed(true, false, TaskSource::Explicit));
    }

    #[test]
    fn date_group_label_classifies_today_yesterday_week_and_older() {
        use chrono::TimeZone;
        // 固定一个本地中午基准时间，避免跨午夜或夏令时边界抖动。
        let base_day = chrono::NaiveDate::from_ymd_opt(2026, 6, 15).unwrap();
        let noon = |days_ago: i64| -> i64 {
            let day = base_day - chrono::Duration::days(days_ago);
            let dt = day.and_hms_opt(12, 0, 0).unwrap();
            chrono::Local
                .from_local_datetime(&dt)
                .earliest()
                .unwrap()
                .timestamp()
        };
        let now_ts = noon(0);
        assert_eq!(date_group_label(now_ts, now_ts), "今天");
        assert_eq!(date_group_label(now_ts + 3600, now_ts), "今天");
        assert_eq!(date_group_label(noon(1), now_ts), "昨天");
        assert_eq!(date_group_label(noon(2), now_ts), "最近 7 天");
        assert_eq!(date_group_label(noon(6), now_ts), "最近 7 天");
        assert_eq!(date_group_label(noon(7), now_ts), "最近 14 天");
        assert_eq!(date_group_label(noon(13), now_ts), "最近 14 天");
        assert_eq!(date_group_label(noon(14), now_ts), "更早");
        assert_eq!(date_group_label(noon(30), now_ts), "更早");
        assert_eq!(date_group_label(0, now_ts), "更早");
    }

    #[test]
    fn quick_filter_set_and_sort_metadata() {
        let mut qf = QuickFilterSet::default();
        assert!(qf.is_empty());
        assert_eq!(qf.active_count(), 0);
        qf.unread = true;
        qf.has_attachment = true;
        qf.today = true;
        assert!(!qf.is_empty());
        assert_eq!(qf.active_count(), 3);
        assert_eq!(qf.active_labels(), vec!["仅未读", "含附件", "今天"]);
        qf.clear();
        assert!(qf.is_empty());

        assert_eq!(MessageSort::ALL.len(), 6);
        assert!(MessageSort::DateNewest.uses_date_groups());
        assert!(MessageSort::DateOldest.uses_date_groups());
        assert!(!MessageSort::SenderAsc.uses_date_groups());
        assert!(!MessageSort::SubjectAsc.uses_date_groups());
        assert!(!MessageSort::UnreadFirst.uses_date_groups());
        assert!(!MessageSort::StarredFirst.uses_date_groups());
    }

    #[test]
    fn date_formatting_respects_system_fallback_and_explicit_styles() {
        use chrono::TimeZone;
        let dt = chrono::Local
            .with_ymd_and_hms(2025, 8, 23, 17, 40, 0)
            .single()
            .unwrap();
        let ts = dt.timestamp();
        let now_same_day = chrono::Local
            .with_ymd_and_hms(2025, 8, 23, 20, 0, 0)
            .single()
            .unwrap()
            .timestamp();
        let now_next_year = chrono::Local
            .with_ymd_and_hms(2026, 1, 10, 9, 0, 0)
            .single()
            .unwrap()
            .timestamp();

        // 有有效时间戳就按系统格式写，不再把预格式化字符串原样交回。
        let system_date = format_message_date(ts, "原始日期", "system", "system", now_next_year);
        assert_ne!(system_date, "原始日期");
        assert!(system_date.contains("23"), "{system_date}");
        assert_eq!(
            format_message_date(ts, "fallback", "system", "12h", now_same_day),
            "5:40 PM"
        );
        assert_eq!(
            format_message_date(ts, "fallback", "system", "24h", now_same_day),
            "17:40"
        );
        assert_eq!(
            format_message_date(ts, "fallback", "month_first", "24h", now_next_year),
            "Aug 23, 2025"
        );
        assert_eq!(
            format_message_date(ts, "fallback", "day_first", "24h", now_next_year),
            "23 Aug 2025"
        );
        assert_eq!(
            format_message_date(ts, "fallback", "year_first", "24h", now_next_year),
            "2025-08-23"
        );
        assert_eq!(
            format_message_datetime(ts, "fallback", "day_first", "12h"),
            "23 Aug 2025 5:40 PM"
        );
    }

    /// 测试用本地时间（不受机器时区影响：`Local` 里取到的就是同一个钟点）。
    fn local_at(y: i32, m: u32, d: u32, h: u32, min: u32) -> chrono::DateTime<chrono::Local> {
        use chrono::TimeZone;
        chrono::Local
            .with_ymd_and_hms(y, m, d, h, min, 0)
            .single()
            .unwrap()
    }

    #[test]
    fn date_order_reads_day_month_and_year_first_from_probe() {
        // 系统短日期里谁先出现，谁就是本机放在前面的字段。
        assert_eq!(
            date_order_from_probe("12/25/2026"),
            Some(DateOrder::MonthFirst)
        );
        assert_eq!(
            date_order_from_probe("25.12.2026"),
            Some(DateOrder::DayFirst)
        );
        assert_eq!(
            date_order_from_probe("25/12/2026"),
            Some(DateOrder::DayFirst)
        );
        assert_eq!(
            date_order_from_probe("2026年12月25日"),
            Some(DateOrder::YearFirst)
        );
        assert_eq!(
            date_order_from_probe("2026-12-25"),
            Some(DateOrder::YearFirst)
        );
        // 认不出的写法交给固定格式。
        assert_eq!(date_order_from_probe(""), None);
        assert_eq!(date_order_from_probe("25 Dec"), None);
    }

    #[test]
    fn assembled_date_follows_the_detected_order() {
        let month_first = SystemDateStyle {
            order: DateOrder::MonthFirst,
            day_dot: false,
        };
        let day_first = SystemDateStyle {
            order: DateOrder::DayFirst,
            day_dot: false,
        };
        let day_dot = SystemDateStyle {
            order: DateOrder::DayFirst,
            day_dot: true,
        };
        let year_first = SystemDateStyle {
            order: DateOrder::YearFirst,
            day_dot: false,
        };
        // 月 / 日 / 年。
        assert_eq!(
            assemble_date(month_first, 8, "Aug", 23, Some(2025)),
            "Aug 23, 2025"
        );
        // 当年只写月日。
        assert_eq!(assemble_date(month_first, 8, "Aug", 23, None), "Aug 23");
        // 日 / 月 / 年，德语式日与月之间带点。
        assert_eq!(
            assemble_date(day_first, 8, "Aug", 23, Some(2025)),
            "23 Aug 2025"
        );
        assert_eq!(assemble_date(day_dot, 8, "Aug", 23, None), "23. Aug");
        // 年 / 月 / 日写数字。
        assert_eq!(assemble_date(year_first, 8, "", 23, None), "08-23");
        assert_eq!(
            assemble_date(year_first, 8, "", 23, Some(2025)),
            "2025-08-23"
        );
    }

    #[test]
    fn system_clock_follows_the_machine_dial() {
        let dt = local_at(2025, 8, 23, 17, 40);
        // 系统时钟：24 小时制写 17:40、12 小时制写 5:40 PM，两种都是「跟随系统」。
        let system = format_clock_part(&dt, "system");
        assert!(system.contains("40"), "{system}");
        assert!(system.contains("17") || system.contains('5'), "{system}");
        // 显式制式不受系统设置影响。
        assert_eq!(format_clock_part(&dt, "24h"), "17:40");
        assert_eq!(format_clock_part(&dt, "12h"), "5:40 PM");
        // 无桌面 / 读取失败时不 panic，仍给出可读时间。
        assert!(!format_clock_part(&dt, "system").is_empty());
    }

    #[test]
    fn explicit_date_keeps_the_system_clock() {
        let ts = local_at(2025, 8, 23, 17, 40).timestamp();
        // 日期显式、时钟跟随系统：日期部分不被系统顺序改写，时钟仍按系统制式。
        let mixed = format_message_datetime(ts, "fallback", "day_first", "system");
        assert!(mixed.starts_with("23 Aug 2025 "), "{mixed}");
        assert!(mixed.len() > "23 Aug 2025 ".len(), "{mixed}");
        assert_eq!(
            format_message_datetime(ts, "fallback", "day_first", "24h"),
            "23 Aug 2025 17:40"
        );
        // 日期跟随系统、时钟显式，同一时间戳两条路径都可用。
        let mixed_clock = format_message_datetime(ts, "fallback", "system", "12h");
        assert!(mixed_clock.ends_with("5:40 PM"), "{mixed_clock}");
        assert!(mixed_clock.contains("23"), "{mixed_clock}");
    }

    #[test]
    fn missing_timestamp_falls_back_without_panicking() {
        // 缺有效时间戳：静默退回预格式化字符串，列表 / 阅读 / 打印三处一致。
        assert_eq!(
            format_message_date(0, "原始日期", "system", "system", 1_770_000_000),
            "原始日期"
        );
        assert_eq!(
            format_message_datetime(0, "原始日期", "system", "system"),
            "原始日期"
        );
        assert_eq!(
            format_message_datetime(-1, "原始日期", "day_first", "12h"),
            "原始日期"
        );
    }

    #[test]
    fn attachment_reminder_detects_authored_text_and_ignores_quotes() {
        let kw = "附件, attachment, attached";
        assert_eq!(
            detect_attachment_reminder("汇报", "请查收附件。", kw).as_deref(),
            Some("附件")
        );
        assert_eq!(
            detect_attachment_reminder("See attached report", "Hello", kw).as_deref(),
            Some("attached")
        );
        let quoted_only = "好的，收到。\n\n> See attachment below\n------------------ 原始邮件 ------------------\n请查收附件";
        assert_eq!(
            detect_attachment_reminder("Re: 汇报", quoted_only, kw),
            None
        );
    }

    #[test]
    fn attachment_reminder_ignores_quoted_lines() {
        let kw = "attach, attached";
        // 引用行（含缩进引用）里的 "attached" 不是用户本人所说。
        let quoted = "Thanks, got it.\n\nOn Monday, Ada wrote:\n> The file is attached.\n  > > attachment below";
        assert_eq!(detect_attachment_reminder("Re: Hi", quoted, kw), None);
        // 自己正文里提到时仍命中（kw 首个命中词为 "attach"）。
        assert_eq!(
            detect_attachment_reminder("Re: Hi", "Thanks.\nHere it is attached.", kw).as_deref(),
            Some("attach")
        );
    }

    #[test]
    fn attachment_reminder_ignores_signature_block() {
        let kw = "attach, attached";
        // `-- ` 签名块中的 "find attached" 不应误报（回复签名带 attached 的邮件）。
        let with_sig = "好的，收到。\n-- \nFind attached my latest report.";
        assert_eq!(detect_attachment_reminder("", with_sig, kw), None);
        // 用户丢掉尾部空格写成 `--` 时同样剥离。
        let dash_no_space = "好的，收到。\n--\nFind attached my latest report.";
        assert_eq!(detect_attachment_reminder("", dash_no_space, kw), None);
        // 签名之前的正文仍参与检测。
        assert_eq!(
            detect_attachment_reminder("", "The report is ready, see attached file.", kw)
                .as_deref(),
            Some("attach")
        );
    }

    #[test]
    fn attachment_reminder_word_boundary_vs_substring() {
        // 词首命中：词边界匹配。
        let kw = "attach";
        assert_eq!(
            detect_attachment_reminder("", "Please find the report attached.", kw).as_deref(),
            Some("attach")
        );
        // 词中命中不算：reattached 内嵌 attach，不应误报。
        assert_eq!(
            detect_attachment_reminder("", "He reattached nothing.", kw),
            None
        );
        assert_eq!(
            detect_attachment_reminder("", "Nothing to see here.", kw),
            None
        );
    }

    #[test]
    fn attachment_reminder_chinese_keywords_match_within_words() {
        // 中文无空格词边界，任何位置的命中都算："见附" 出现在 "见附件" 中。
        let kw = "附件, 附上, 见附";
        assert_eq!(
            detect_attachment_reminder("", "请查收附件。", kw).as_deref(),
            Some("附件")
        );
        assert_eq!(
            detect_attachment_reminder("", "合同已附上，请查收。", kw).as_deref(),
            Some("附上")
        );
        assert_eq!(
            detect_attachment_reminder("", "详见附页。", kw).as_deref(),
            Some("见附")
        );
        assert_eq!(detect_attachment_reminder("", "今天天气不错。", kw), None);
    }

    #[test]
    fn reply_header_formats_default_and_custom_templates() {
        let def = format_reply_header("", "Alice <a@example.com>", "2026-08-23 14:05", "Hi");
        assert!(def.contains("------------------ 原始邮件 ------------------"));
        assert!(def.contains("发件人：Alice <a@example.com>"));

        let custom = format_reply_header(
            "On {date} at {time}, {name} <{address}> wrote:",
            "Alice <a@example.com>",
            "2026-08-23 14:05",
            "Hi",
        );
        assert_eq!(
            custom,
            "On 2026-08-23 at 14:05, Alice <a@example.com> wrote:"
        );

        let custom_12h = format_reply_header(
            "On {date} at {time}, {name} wrote:",
            "Alice <a@example.com>",
            "Nov 22, 2026 2:30 PM",
            "Hi",
        );
        assert_eq!(custom_12h, "On Nov 22, 2026 at 2:30 PM, Alice wrote:");

        let custom_time_only = format_reply_header(
            "[{date}|{time}] {name}",
            "Alice <a@example.com>",
            "14:20",
            "Hi",
        );
        assert_eq!(custom_time_only, "[|14:20] Alice");

        let quoted_with_custom_hdr =
            "收到，谢谢！\n\nFrom: Bob <b@example.com> on 2026-08-23\nSee attached file.";
        assert_eq!(
            detect_attachment_reminder_with_template(
                "Re: Hi",
                quoted_with_custom_hdr,
                "attached,附件",
                "From: {name} <{address}> on {date}",
            ),
            None
        );
        let quoted_en =
            "收到，谢谢！\n\nOn Nov 22, 2026 at 2:30 PM, Bob wrote:\nSee attached file.";
        assert_eq!(
            detect_attachment_reminder("Re: Hi", quoted_en, "attached,附件"),
            None
        );
    }
}
