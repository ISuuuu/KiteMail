use std::collections::HashSet;

use async_imap::types::NameAttribute;
use futures::StreamExt;

use super::connect::{connect_imap, imap_timeout};
use crate::cache::RemoteFolder;
use crate::config::AccountConfig;

/// Fetch mailbox folder list from the IMAP server.
pub async fn fetch_folders(
    account: &AccountConfig,
    password: &str,
) -> Result<Vec<RemoteFolder>, String> {
    let mut session = connect_imap(account, password).await?;
    let raw_entries = imap_timeout("拉取文件夹列表", async {
        let mut stream = session
            .list(None, Some("*"))
            .await
            .map_err(|e| format!("{e}"))?;
        let mut raw_entries = Vec::new();
        while let Some(item) = stream.next().await {
            if let Ok(name) = item {
                let (no_select, special_role) = classify_imap_attributes(name.attributes());
                raw_entries.push(RawImapFolderEntry {
                    path: name.name().to_string(),
                    delimiter: name.delimiter().map(str::to_string),
                    no_select,
                    special_role,
                });
            }
        }
        Ok::<Vec<RawImapFolderEntry>, String>(raw_entries)
    })
    .await?;
    let _ = imap_timeout("IMAP 登出", session.logout()).await;

    let mut folders = resolve_imap_folders(&raw_entries);
    if folders.is_empty() {
        folders.push(RemoteFolder {
            name: "收件箱".to_string(),
            path: "INBOX".to_string(),
            unread_count: 0,
            total_count: 0,
        });
    }
    Ok(folders)
}

/// Create a new mailbox `folder_path` on the IMAP server (`CREATE`).
pub async fn create_folder(
    account: &AccountConfig,
    password: &str,
    folder_path: &str,
) -> Result<(), String> {
    let mut session = connect_imap(account, password).await?;
    imap_timeout(
        &format!("创建文件夹 {folder_path}"),
        session.create(folder_path),
    )
    .await?;
    let _ = imap_timeout("IMAP 登出", session.logout()).await;
    Ok(())
}

/// Rename an existing mailbox using a new leaf name and the server hierarchy delimiter.
pub async fn rename_folder(
    account: &AccountConfig,
    password: &str,
    old_path: &str,
    new_name: &str,
) -> Result<Option<(String, Option<String>)>, String> {
    let mut session = connect_imap(account, password).await?;
    let (found, delimiter) = imap_timeout("拉取文件夹列表", async {
        let mut stream = session
            .list(None, Some("*"))
            .await
            .map_err(|e| format!("{e}"))?;
        let mut delimiter = None;
        let mut found = false;
        while let Some(item) = stream.next().await {
            let entry = item.map_err(|e| format!("读取文件夹列表失败: {e}"))?;
            if entry.name() == old_path {
                delimiter = entry.delimiter().map(str::to_owned);
                found = true;
            }
        }
        Ok::<(bool, Option<String>), String>((found, delimiter))
    })
    .await?;
    if !found {
        return Err(format!("文件夹不存在: {old_path}"));
    }
    let new_path = renamed_folder_path(old_path, new_name, delimiter.as_deref());
    if new_path == old_path {
        let _ = imap_timeout("IMAP 登出", session.logout()).await;
        return Ok(None);
    }
    imap_timeout(
        &format!("重命名文件夹 {old_path} -> {new_path}"),
        session.rename(old_path, &new_path),
    )
    .await?;
    let _ = imap_timeout("IMAP 登出", session.logout()).await;
    Ok(Some((new_path, delimiter)))
}

pub(super) fn renamed_folder_path(
    old_path: &str,
    new_name: &str,
    delimiter: Option<&str>,
) -> String {
    match delimiter
        .filter(|d| !d.is_empty())
        .and_then(|d| old_path.rfind(d).map(|i| (d, i)))
    {
        Some((d, i)) => format!("{}{}{}", &old_path[..i], d, new_name),
        None => new_name.to_string(),
    }
}

/// Delete a mailbox `folder_path` on the IMAP server (`DELETE`).
pub async fn delete_folder(
    account: &AccountConfig,
    password: &str,
    folder_path: &str,
) -> Result<(), String> {
    let mut session = connect_imap(account, password).await?;
    imap_timeout(
        &format!("删除文件夹 {folder_path}"),
        session.delete(folder_path),
    )
    .await?;
    let _ = imap_timeout("IMAP 登出", session.logout()).await;
    Ok(())
}

const IMAP_MUTF7_BASE64: base64::engine::GeneralPurpose = base64::engine::GeneralPurpose::new(
    &base64::alphabet::IMAP_MUTF7,
    base64::engine::general_purpose::NO_PAD
        .with_decode_padding_mode(base64::engine::DecodePaddingMode::RequireNone),
);

fn decode_imap_mutf7_run(run: &str) -> Option<String> {
    use base64::Engine;
    let bytes = IMAP_MUTF7_BASE64
        .decode(run)
        .ok()
        .filter(|b| !b.is_empty() && b.len() % 2 == 0)?;
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|p| u16::from_be_bytes([p[0], p[1]]))
        .collect();
    String::from_utf16(&units).ok()
}

/// Decode IMAP Modified UTF-7 (RFC 3501 §5.1.3) mailbox names for display.
/// Invalid or already-UTF-8 sequences are passed through unchanged.
pub(crate) fn decode_imap_mutf7(name: &str) -> String {
    if !name.contains('&') {
        return name.to_string();
    }

    let bytes = name.as_bytes();
    let mut out = String::with_capacity(name.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'&' {
            let rest = &name[i..];
            let ch = rest.chars().next().unwrap_or('\u{fffd}');
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if bytes.get(i + 1) == Some(&b'-') {
            out.push('&');
            i += 2;
            continue;
        }
        match bytes[i + 1..].iter().position(|&b| b == b'-') {
            Some(end) => {
                let run = &name[i + 1..i + 1 + end];
                match decode_imap_mutf7_run(run) {
                    Some(text) => {
                        out.push_str(&text);
                        i += end + 2;
                    }
                    None => {
                        out.push('&');
                        i += 1;
                    }
                }
            }
            None => {
                out.push('&');
                i += 1;
            }
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum ImapSpecialRole {
    Inbox,
    Sent,
    Drafts,
    Trash,
    Junk,
    Archive,
}

impl ImapSpecialRole {
    fn friendly_name(self) -> &'static str {
        match self {
            Self::Inbox => "收件箱",
            Self::Sent => "已发送",
            Self::Drafts => "草稿箱",
            Self::Trash => "已删除",
            Self::Junk => "垃圾邮件",
            Self::Archive => "归档",
        }
    }

    fn from_leaf_name(leaf: &str) -> Option<Self> {
        match leaf.trim().to_ascii_lowercase().as_str() {
            "sent" | "sent messages" | "sent items" | "sent mail" | "已发送" | "已发邮件" => {
                Some(Self::Sent)
            }
            "drafts" | "draft" | "草稿" | "草稿箱" => Some(Self::Drafts),
            "trash" | "deleted" | "deleted messages" | "deleted items" | "bin" | "已删除"
            | "已删除邮件" | "废纸篓" => Some(Self::Trash),
            "junk" | "junk email" | "spam" | "垃圾邮件" => Some(Self::Junk),
            "archive" | "归档" | "存档" => Some(Self::Archive),
            _ => None,
        }
    }
}

pub(super) struct RawImapFolderEntry {
    pub(super) path: String,
    pub(super) delimiter: Option<String>,
    pub(super) no_select: bool,
    pub(super) special_role: Option<ImapSpecialRole>,
}

pub(super) fn classify_imap_attributes(
    attrs: &[NameAttribute<'_>],
) -> (bool, Option<ImapSpecialRole>) {
    let mut no_select = false;
    let mut special_role = None;
    for attr in attrs {
        match attr {
            NameAttribute::NoSelect => no_select = true,
            NameAttribute::Extension(s) => {
                let lower = s.trim().to_ascii_lowercase();
                if lower == "\\noselect" || lower == "noselect" {
                    no_select = true;
                }
            }
            NameAttribute::Sent if special_role.is_none() => {
                special_role = Some(ImapSpecialRole::Sent);
            }
            NameAttribute::Drafts if special_role.is_none() => {
                special_role = Some(ImapSpecialRole::Drafts);
            }
            NameAttribute::Trash if special_role.is_none() => {
                special_role = Some(ImapSpecialRole::Trash);
            }
            NameAttribute::Junk if special_role.is_none() => {
                special_role = Some(ImapSpecialRole::Junk);
            }
            NameAttribute::Archive if special_role.is_none() => {
                special_role = Some(ImapSpecialRole::Archive);
            }
            _ => {}
        }
    }
    (no_select, special_role)
}

fn is_role_placement(path: &str, delimiter: Option<&str>) -> bool {
    let parts: Vec<&str> = match delimiter.filter(|d| !d.is_empty()) {
        Some(d) => path.split(d).collect(),
        None => vec![path],
    };
    match parts.as_slice() {
        [_] => true,
        [parent, _] => parent.eq_ignore_ascii_case("INBOX") || parent.starts_with('['),
        _ => false,
    }
}

pub(super) fn resolve_imap_folders(entries: &[RawImapFolderEntry]) -> Vec<RemoteFolder> {
    let mut present_special_roles = HashSet::new();
    for entry in entries {
        if entry.no_select {
            continue;
        }
        if entry.path.eq_ignore_ascii_case("INBOX") {
            present_special_roles.insert(ImapSpecialRole::Inbox);
        } else if let Some(role) = entry.special_role {
            present_special_roles.insert(role);
        }
    }

    let mut folders = Vec::with_capacity(entries.len());
    for entry in entries {
        if entry.no_select {
            continue;
        }
        let delim = entry.delimiter.as_deref().filter(|d| !d.is_empty());
        let leaf_raw = match delim {
            Some(d) => entry.path.rsplit(d).next().unwrap_or(&entry.path),
            None => entry.path.as_str(),
        };
        let decoded_leaf = decode_imap_mutf7(leaf_raw);
        let display = if entry.path.eq_ignore_ascii_case("INBOX") {
            ImapSpecialRole::Inbox.friendly_name().to_string()
        } else if let Some(role) = entry.special_role {
            role.friendly_name().to_string()
        } else if is_role_placement(&entry.path, delim) {
            match ImapSpecialRole::from_leaf_name(&decoded_leaf) {
                Some(candidate) if !present_special_roles.contains(&candidate) => {
                    candidate.friendly_name().to_string()
                }
                _ if !decoded_leaf.is_empty() => decoded_leaf,
                _ => entry.path.clone(),
            }
        } else if !decoded_leaf.is_empty() {
            decoded_leaf
        } else {
            entry.path.clone()
        };
        folders.push(RemoteFolder {
            name: display,
            path: entry.path.clone(),
            unread_count: 0,
            total_count: 0,
        });
    }
    folders
}
