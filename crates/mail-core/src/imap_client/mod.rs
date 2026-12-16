//! Async IMAP client supporting TLS and STARTTLS with MIME header/body parsing.

mod actions;
mod bodystructure;
mod connect;
mod fetch;
mod folders;
mod session;
mod sync;

#[cfg(test)]
mod tests;

use std::time::Duration;

use tokio::net::TcpStream;

pub(super) const IO_TIMEOUT: Duration = Duration::from_secs(20);
/// 单封正文拉取的超时：附件较大的邮件给更宽的窗口，但必须封顶，
/// 否则卡住的连接会一直占住发信 / 读信请求的处理队列。
pub(super) const BODY_FETCH_TIMEOUT: Duration = Duration::from_secs(60);
/// 按需下载大附件的超时窗口。
pub(super) const ATTACHMENT_FETCH_TIMEOUT: Duration = Duration::from_secs(180);
/// 内联 `cid:` 图片允许自动随正文一并缓存的上限。
pub(super) const MAX_INLINE_CID_BYTES: usize = 5 * 1024 * 1024;
pub(super) const MAX_INITIAL_FETCH: usize = 100;

pub(super) type TlsStream = async_native_tls::TlsStream<TcpStream>;
pub(crate) type ImapSession = async_imap::Session<TlsStream>;

pub use crate::html_sanitize::*;

pub use actions::{
    append_sent_message, delete_message, delete_uids_in_folder, empty_folder, mark_folder_all_read,
    move_message, set_flag, strip_imap_attachment, undo_move_by_message_id,
};
pub use connect::{
    connect_imap_password, connect_imap_xoauth2, fetch_inbox_quota,
    fetch_inbox_quota_for_account_blocking, fetch_inbox_quota_with_session, parse_quota_response,
    run_idle_inbox_session, verify_login, IdleWatchEvent,
};
pub use fetch::{
    fetch_attachment_section, fetch_message_body, fetch_message_body_with_passphrase,
    fetch_raw_message,
};
pub use folders::{create_folder, delete_folder, fetch_folders, rename_folder};
pub use session::ReusableImapSession;
pub use sync::{
    fetch_folder_headers, fetch_folder_headers_with_flags, fetch_index_texts_batch,
    fetch_older_folder_headers, search_folder_messages, FolderFlagSnapshot,
};
pub(crate) use sync::{fetch_folder_headers_incremental, fetch_older_folder_headers_with_known};

#[cfg(test)]
use actions::{
    auto_empty_expunge_uids, delete_uids_in_session, expunge_selected_uid, move_selected_uid,
    supports_targeted_expunge, uid_set,
};
#[cfg(test)]
use bodystructure::{
    decode_binary_section, decode_rfc2231_param, decode_text_section, plan_bodystructure_fetch,
};
#[cfg(test)]
use connect::{configure_tcp_keepalive, read_imap_greeting, verify_uid_validity};
#[cfg(test)]
use fetch::{parse_header_metadata, select_fallback_attachment, PARTIAL_FETCH_HEADER_FIELDS};
#[cfg(test)]
use session::{ImapSessionConnector, ManagedImapSession};
#[cfg(test)]
use sync::{
    index_batch_entry_from_bytes, index_parts_from_mime, select_history_uids, select_sync_uids,
    validate_fetched_uids,
};
