use std::collections::HashSet;
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection};

use crate::config;

/// SQL predicate matching every account's Sent folder by friendly name or raw path.
pub(crate) const SENT_FOLDER_MATCH: &str = "(f.name = '已发送' OR UPPER(f.path) LIKE '%SENT%')";

/// SQL predicate matching every account's Archive folder by friendly name or raw path.
pub(crate) const ARCHIVE_FOLDER_MATCH: &str = "(f.name = '归档' OR UPPER(f.path) LIKE '%ARCHIVE%')";

/// SQL predicate matching every account's Trash/Deleted folder by friendly name or raw path.
pub(crate) const TRASH_FOLDER_MATCH: &str =
    "(f.name = '已删除' OR UPPER(f.path) LIKE '%TRASH%' OR UPPER(f.path) LIKE '%DELETED%')";

/// SQL predicate matching every account's Junk/Spam folder by friendly name or raw path.
pub(crate) const JUNK_FOLDER_MATCH: &str =
    "(f.name = '垃圾邮件' OR UPPER(f.path) LIKE '%JUNK%' OR UPPER(f.path) LIKE '%SPAM%')";
pub(crate) const SPAM_FOLDER_MATCH: &str = JUNK_FOLDER_MATCH;

/// Normalize a subject line for conversation grouping by stripping common
/// reply/forward prefixes (`Re:`, `Fwd:`, `Fw:`, `回复:`, `转发:`).
pub fn normalize_thread_subject(subject: &str) -> String {
    let mut s = subject.trim();
    loop {
        let lower = s.to_ascii_lowercase();
        let stripped = if lower.starts_with("re:") {
            Some(&s[3..])
        } else if lower.starts_with("fwd:") {
            Some(&s[4..])
        } else if lower.starts_with("fw:") {
            Some(&s[3..])
        } else {
            s.strip_prefix("回复：")
                .or_else(|| s.strip_prefix("回复:"))
                .or_else(|| s.strip_prefix("转发："))
                .or_else(|| s.strip_prefix("转发:"))
        };
        match stripped {
            Some(rest) => s = rest.trim_start(),
            None => break,
        }
    }
    s.trim().to_lowercase()
}

/// Extract normalized RFC Message-ID tokens (without angle brackets, lowercased)
/// from `Message-ID`, `In-Reply-To`, `References`, or Graph `conversationId` headers.
pub fn extract_rfc_message_ids(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut ids = Vec::new();
    let mut rest = trimmed;
    while let Some(open) = rest.find('<') {
        let after_open = &rest[open + 1..];
        let Some(close) = after_open.find('>') else {
            break;
        };
        let token = after_open[..close].trim().to_ascii_lowercase();
        if !token.is_empty() && !ids.contains(&token) {
            ids.push(token);
        }
        rest = &after_open[close + 1..];
    }
    if ids.is_empty() {
        for part in trimmed.split_whitespace() {
            let token = part
                .trim_matches(|c| c == '<' || c == '>' || c == ',' || c == ';')
                .trim()
                .to_ascii_lowercase();
            if !token.is_empty() && !ids.contains(&token) {
                ids.push(token);
            }
        }
    }
    ids
}

pub(crate) fn is_trash_folder(name: &str, path: &str) -> bool {
    let upper_path = path.to_ascii_uppercase();
    name == "已删除" || upper_path.contains("TRASH") || upper_path.contains("DELETED")
}

pub(crate) fn is_junk_folder(name: &str, path: &str) -> bool {
    let upper_path = path.to_ascii_uppercase();
    name == "垃圾邮件"
        || upper_path.contains("JUNK")
        || upper_path.contains("SPAM")
        || upper_path.contains("BULK")
}

/// Strip characters that Windows forbids in file names and trim surrounding whitespace / dots;
/// fall back to `attachment` when nothing usable remains.
pub fn sanitize_filename(name: &str) -> String {
    crate::config::sanitize_windows_filename(name, "attachment")
}

/// F-7：从 `List-Unsubscribe` 头的值中提取第一个可执行的退订地址。
pub fn extract_unsubscribe_url(header_value: &str) -> Option<String> {
    let value = header_value.trim();
    if value.is_empty() {
        return None;
    }
    let mut candidates: Vec<&str> = Vec::new();
    let mut rest = value;
    while let Some(open) = rest.find('<') {
        let after_open = &rest[open + 1..];
        match after_open.find('>') {
            Some(close) => {
                candidates.push(after_open[..close].trim());
                rest = &after_open[close + 1..];
            }
            None => {
                candidates.push(after_open.trim());
                break;
            }
        }
    }
    if candidates.is_empty() {
        candidates = value
            .split([',', ';', ' ', '\t'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
    }
    candidates
        .into_iter()
        .map(|c| c.trim_end_matches(',').trim())
        .find(|c| {
            c.to_ascii_lowercase().starts_with("https://")
                || c.to_ascii_lowercase().starts_with("http://")
                || c.to_ascii_lowercase().starts_with("mailto:")
        })
        .map(str::to_string)
}

/// F-7：判断 `List-Unsubscribe-Post` 头是否为 RFC 8058 的 `List-Unsubscribe=One-Click`。
pub fn is_one_click_post(header_value: &str) -> bool {
    header_value
        .trim()
        .trim_matches('"')
        .split([',', ';'])
        .any(|part| {
            let compact: String = part.chars().filter(|c| !c.is_whitespace()).collect();
            compact.eq_ignore_ascii_case("List-Unsubscribe=One-Click")
        })
}

/// Compute a non-colliding file path in `dir` for `filename`, appending `(1)`, `(2)`, ...
pub fn unique_attachment_path(dir: &Path, filename: &str) -> PathBuf {
    let safe_name = sanitize_attachment_filename(filename);

    let candidate = dir.join(&safe_name);
    if !candidate.exists() {
        return candidate;
    }

    let path_obj = Path::new(&safe_name);
    let stem = path_obj
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(&safe_name);
    let ext = path_obj.extension().and_then(|e| e.to_str());

    let mut idx = 1usize;
    loop {
        let numbered = match ext {
            Some(e) if !e.is_empty() => format!("{stem} ({idx}).{e}"),
            _ => format!("{stem} ({idx})"),
        };
        let next = dir.join(numbered);
        if !next.exists() {
            return next;
        }
        idx += 1;
    }
}

pub(crate) fn sync_message_rfc_refs(
    conn: &Connection,
    message_row_id: u32,
    message_id: &str,
    in_reply_to: &str,
    references_header: &str,
) -> Result<(), String> {
    {
        let mut del_stmt = conn
            .prepare_cached("DELETE FROM message_rfc_refs WHERE message_row_id = ?1")
            .map_err(|e| format!("准备清理旧 RFC 会话索引失败: {e}"))?;
        del_stmt
            .execute(params![message_row_id])
            .map_err(|e| format!("清理旧 RFC 会话索引失败: {e}"))?;
    }

    let mut tokens: HashSet<String> = HashSet::new();
    for tok in extract_rfc_message_ids(message_id)
        .into_iter()
        .chain(extract_rfc_message_ids(in_reply_to))
        .chain(extract_rfc_message_ids(references_header))
    {
        tokens.insert(tok);
    }
    if tokens.is_empty() {
        return Ok(());
    }

    let mut stmt = conn
        .prepare_cached(
            "INSERT OR IGNORE INTO message_rfc_refs (message_row_id, token)
             VALUES (?1, ?2)",
        )
        .map_err(|e| format!("准备写入 RFC 会话索引失败: {e}"))?;
    for tok in tokens {
        stmt.execute(params![message_row_id, tok])
            .map_err(|e| format!("写入 RFC 会话索引失败: {e}"))?;
    }
    Ok(())
}

pub(crate) fn collect_attachment_paths<P: rusqlite::Params>(
    conn: &Connection,
    sql: &str,
    params: P,
) -> Result<Vec<String>, String> {
    let mut stmt = conn
        .prepare(sql)
        .map_err(|e| format!("准备查询附件路径失败: {e}"))?;
    let rows = stmt
        .query_map(params, |row| row.get::<_, String>(0))
        .map_err(|e| format!("读取附件路径失败: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("收集附件路径失败: {e}"))?;
    Ok(rows)
}

pub(crate) fn split_address(raw: &str) -> (String, String) {
    let trimmed = raw.trim();
    if let (Some(start), Some(end)) = (trimmed.find('<'), trimmed.find('>')) {
        if start < end {
            return (
                trimmed[..start].trim().to_string(),
                trimmed[start + 1..end].trim().to_string(),
            );
        }
    }
    (String::new(), trimmed.to_string())
}

pub(crate) fn sanitize_attachment_filename(raw: &str) -> String {
    let base = Path::new(raw)
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("attachment.bin");
    config::sanitize_windows_filename(base, "attachment.bin")
}

pub(crate) const DELETED_ACCOUNT_MARKER: &str = ".deleted";

pub(crate) fn is_deleted_account_dir(dir: &Path) -> bool {
    dir.join(DELETED_ACCOUNT_MARKER).exists()
}

pub(in crate::cache) fn sweep_deleted_account_dirs(mail_data_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(mail_data_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let path = entry.path();
        let is_tombstone =
            name.to_string_lossy().starts_with(".deleted-") || is_deleted_account_dir(&path);
        if !is_tombstone {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        let is_reparse = {
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                meta.file_type().is_symlink() || meta.file_attributes() & 0x400 != 0
            }
            #[cfg(not(windows))]
            {
                meta.file_type().is_symlink()
            }
        };
        if !is_reparse && meta.is_dir() {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

#[cfg(windows)]
fn volume_supports_named_streams(path: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{GetVolumeInformationW, GetVolumePathNameW};
    const FILE_NAMED_STREAMS: u32 = 0x0004_0000;

    let path_w: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut vol_buf = vec![0u16; 261];
    if unsafe { GetVolumePathNameW(path_w.as_ptr(), vol_buf.as_mut_ptr(), vol_buf.len() as u32) }
        == 0
    {
        return true;
    }
    let mut fs_flags: u32 = 0;
    if unsafe {
        GetVolumeInformationW(
            vol_buf.as_ptr(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut fs_flags,
            std::ptr::null_mut(),
            0,
        )
    } == 0
    {
        return true;
    }
    (fs_flags & FILE_NAMED_STREAMS) != 0
}

pub(crate) fn deduplicate_filename(filename: &str, used: &mut HashSet<String>) -> String {
    let lower = filename.to_lowercase();
    if used.insert(lower) {
        return filename.to_string();
    }
    let path = Path::new(filename);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(filename);
    let ext = path.extension().and_then(|e| e.to_str());
    for idx in 1..10_000 {
        let candidate = match ext {
            Some(e) if !e.is_empty() => format!("{stem} ({idx}).{e}"),
            _ => format!("{stem} ({idx})"),
        };
        if used.insert(candidate.to_lowercase()) {
            return candidate;
        }
    }
    filename.to_string()
}

/// Write an untrusted mail attachment to disk atomically and mark it with
/// Windows Mark-of-the-Web (`Zone.Identifier` / `ZoneId=3`).
pub(crate) fn write_exported_attachment(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut cursor = std::io::Cursor::new(bytes);
    write_exported_attachment_from_reader(path, &mut cursor)
}

/// Stream an untrusted mail attachment to disk atomically and mark it with
/// Windows Mark-of-the-Web (`Zone.Identifier` / `ZoneId=3`).
pub(crate) fn write_exported_attachment_from_reader(
    path: &Path,
    reader: &mut dyn std::io::Read,
) -> std::io::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT_EXPORT: AtomicU64 = AtomicU64::new(0);
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let (temp, mut file) = loop {
        let temp = parent.join(format!(
            ".kitemail-export-{}-{}.tmp",
            std::process::id(),
            NEXT_EXPORT.fetch_add(1, Ordering::Relaxed)
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
        {
            Ok(file) => break (temp, file),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };
    let result = (|| {
        std::io::copy(reader, &mut file)?;
        file.sync_all()?;
        drop(file);
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            use windows_sys::Win32::Foundation::{
                ERROR_INVALID_NAME, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED,
            };
            use windows_sys::Win32::Storage::FileSystem::{
                MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
            };
            let mut stream = temp.as_os_str().to_os_string();
            stream.push(":Zone.Identifier");
            if let Err(e) = std::fs::write(&stream, b"[ZoneTransfer]\r\nZoneId=3\r\n") {
                let raw = e.raw_os_error().map(|c| c as u32);
                let ads_unsupported = matches!(
                    raw,
                    Some(c) if c == ERROR_NOT_SUPPORTED
                        || c == ERROR_INVALID_PARAMETER
                        || c == ERROR_INVALID_NAME
                        || c == 120
                        || c == 282
                ) || e.kind() == std::io::ErrorKind::Unsupported
                    || !volume_supports_named_streams(&temp);
                if !ads_unsupported {
                    return Err(std::io::Error::new(
                        e.kind(),
                        format!("无法设置 Windows 来源标记，原目标未更改: {e}"),
                    ));
                }
            }
            let source: Vec<u16> = temp.as_os_str().encode_wide().chain(Some(0)).collect();
            let dest: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
            if unsafe {
                MoveFileExW(
                    source.as_ptr(),
                    dest.as_ptr(),
                    MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                )
            } == 0
            {
                return Err(std::io::Error::last_os_error());
            }
        }
        #[cfg(not(windows))]
        std::fs::rename(&temp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}
