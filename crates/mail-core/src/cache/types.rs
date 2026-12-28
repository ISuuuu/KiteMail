use std::collections::HashSet;

use serde::{Deserialize, Serialize};

/// 收件箱同步前的新信通知基线快照（仅用于识别本轮真正新到达的未读邮件）。
#[derive(Clone, Debug, Default)]
pub(crate) struct InboxNotifyBaseline {
    pub(crate) uid_validity: u32,
    pub(crate) max_uid: u32,
    pub(crate) min_date_ts: i64,
    pub(crate) existing_local_ids: HashSet<u32>,
}

/// Remote folder metadata returned by IMAP LIST/STATUS.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteFolder {
    pub name: String,
    pub path: String,
    pub unread_count: u32,
    pub total_count: usize,
}

/// Parsed message header batch item ready to commit into the cache.
#[derive(Clone, Debug)]
pub struct CachedHeaderInput {
    pub uid: u32,
    pub message_id: String,
    pub in_reply_to: String,
    pub references_header: String,
    pub sender: String,
    pub recipients: String,
    /// 逗号分隔的抄送人（Cc 头 / Graph ccRecipients），无抄送时为空。
    pub cc: String,
    pub subject: String,
    pub preview: String,
    pub date_ts: i64,
    pub date_display: String,
    pub unread: bool,
    pub flagged: bool,
    pub has_attachment: bool,
}

/// Attachment payload extracted from a fetched RFC 822 / Graph message
/// (or metadata-only placeholder when the payload exceeds the auto-cache threshold).
#[derive(Clone, Debug)]
pub struct CachedAttachmentInput {
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: usize,
    pub content: Option<Vec<u8>>,
    pub remote_part: String,
    pub transfer_encoding: String,
}

impl CachedAttachmentInput {
    /// Construct an already-downloaded attachment payload.
    pub fn downloaded(
        filename: impl Into<String>,
        mime_type: impl Into<String>,
        content: Vec<u8>,
    ) -> Self {
        let size_bytes = content.len();
        Self {
            filename: filename.into(),
            mime_type: mime_type.into(),
            size_bytes,
            content: Some(content),
            remote_part: String::new(),
            transfer_encoding: String::new(),
        }
    }
}

/// Cached attachment joined with its owning message for the gallery view.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedAttachment {
    pub id: u32,
    pub message_id: u32,
    pub account_id: u32,
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: usize,
    pub sender: String,
    pub subject: String,
    pub date_display: String,
    /// F-6 表头日期排序用的 Unix 时间戳（`date_display` 字符串排序无法跨年比较）。
    #[serde(default)]
    pub date_ts: i64,
    #[serde(default = "crate::default_true")]
    pub downloaded: bool,
    #[serde(default)]
    pub folder_path: String,
    #[serde(default)]
    pub folder_role: Option<String>,
}

/// Resolved attachment lookup result: either locally cached bytes or remote
/// download coordinates for an on-demand fetch.
#[derive(Clone, Debug)]
pub enum AttachmentRecord {
    Local {
        message_id: u32,
        filename: String,
        mime_type: String,
        bytes: Vec<u8>,
    },
    PendingRemote {
        message_id: u32,
        account_id: u32,
        folder_path: String,
        uid: u32,
        remote_msg_id: String,
        filename: String,
        mime_type: String,
        size_bytes: usize,
        remote_part: String,
        transfer_encoding: String,
    },
}

/// WP-06：持久化自定义标签（存入 SQLite `tags` 表，支持调色板颜色与 `1..9` 快捷键绑定）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagItem {
    pub id: u32,
    pub name: String,
    pub color: String,
    pub shortcut: Option<u8>,
}

/// 过滤规则的候选邮件快照（正文单独按需读取，查询本身不搬运正文）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FilterCandidateRow {
    /// 作用域邮件 id（可直接用于 `MailRequest`）。
    pub message_id: u32,
    pub uid: u32,
    pub sender: String,
    pub recipients: String,
    pub cc: String,
    pub subject: String,
    pub preview: String,
    /// 已打标签（逗号分隔，原样保留）。
    pub tags: String,
    pub rfc_message_id: String,
    pub date_ts: i64,
    pub unread: bool,
    pub flagged: bool,
    /// 正文是否已在本地缓存（正文条件只对已缓存正文求值）。
    pub body_loaded: bool,
    /// 邮件当前所在文件夹路径。
    pub folder_path: String,
}

/// 过滤规则在单个文件夹上的处理进度。
///
/// 收件箱同步只把「新到达邮件」与「待重试项」交给规划器：水位取已处理邮件的
/// UID 与时间上限（IMAP 的 UID 递增，Graph 的 UID 是远端 id 哈希，靠时间兜底），
/// `pending` 记录缺正文待求值与动作失败的 UID，下次同步重试。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FilterFolderState {
    pub max_uid: u32,
    pub max_date_ts: i64,
    pub pending: Vec<u32>,
}

/// Contact aggregated from cached senders/recipients for the contacts view.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnownContact {
    pub name: String,
    pub email: String,
    pub message_count: usize,
    /// 自定义联系人行 ID（聚合联系人恒为 0）。
    #[serde(default)]
    pub id: u32,
    /// 自定义联系人备注（聚合联系人为空）。
    #[serde(default)]
    pub notes: String,
    /// 是否为用户自定义联系人（列表中标注来源徽标并开放编辑 / 删除）。
    #[serde(default)]
    pub custom: bool,
    /// WP-10：电话、组织、职位、生日、分组标签与发信历史统计。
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
    #[serde(default)]
    pub sent_count: usize,
    /// 审计第 20 项：来自 CardDAV 远端同步（`remote_contacts` 缓存，非邮件派生）。
    #[serde(default)]
    pub remote_synced: bool,
    /// CardDAV 远端同步来源 ID（仅来自 `remote_contacts` 的联系人有值）。
    #[serde(default)]
    pub remote_source_id: Option<u32>,
    /// CardDAV 远端资源地址（href）。
    #[serde(default)]
    pub remote_href: String,
    /// CardDAV 远端版本标签（ETag，用于 `If-Match` 并发冲突保护）。
    #[serde(default)]
    pub remote_etag: String,
}

/// 审计第 20 项：联系人聚合来源。自动收集开关只控制「邮件派生」是否进入
/// 写信补全；手工、导入与 CardDAV 远端同步的联系人始终可用。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ContactOrigin {
    /// 从邮件收发记录自动派生（受自动收集开关控制）。
    MailDerived,
    /// 手工维护的联系人（`user_contacts` 表）。
    Manual,
    /// 本地导入的联系人（`user_contacts` 表）。
    Imported,
    /// CardDAV 远端同步的联系人（`remote_contacts` 表）。
    RemoteSynced,
}

/// 审计第 20 项：写信补全可见的来源集合决策（纯函数，可单测）。
///
/// 输入自动收集开关与当前可用的来源集合，返回允许进入写信补全的来源集合：
/// 开关关闭时剔除 [`ContactOrigin::MailDerived`]，其余来源（手工 / 导入 /
/// 已同步的远端联系人）不受影响；开关开启时行为与原来完全一致（全部放行）。
pub fn allowed_contact_origins(
    auto_collect: bool,
    available: &[ContactOrigin],
) -> Vec<ContactOrigin> {
    available
        .iter()
        .copied()
        .filter(|origin| match origin {
            ContactOrigin::MailDerived => auto_collect,
            ContactOrigin::Manual | ContactOrigin::Imported | ContactOrigin::RemoteSynced => true,
        })
        .collect()
}

/// 单个联系人属于哪些来源（手工与导入共用 `user_contacts`，两者都算）。
pub fn contact_origins(custom: bool, remote_synced: bool) -> Vec<ContactOrigin> {
    let mut origins = Vec::new();
    if custom {
        origins.push(ContactOrigin::Manual);
        origins.push(ContactOrigin::Imported);
    }
    if remote_synced {
        origins.push(ContactOrigin::RemoteSynced);
    }
    if origins.is_empty() {
        origins.push(ContactOrigin::MailDerived);
    }
    origins
}

/// 审计第 20 项：该联系人是否允许进入写信补全（自动收集开关关闭时，
/// 邮件派生的候选不再出现；手工 / 导入 / 已同步联系人始终可用）。
pub fn contact_visible_for_compose(auto_collect: bool, custom: bool, remote_synced: bool) -> bool {
    let allowed = allowed_contact_origins(auto_collect, &[ContactOrigin::MailDerived]);
    contact_origins(custom, remote_synced)
        .iter()
        .any(|origin| allowed.contains(origin) || *origin != ContactOrigin::MailDerived)
}
