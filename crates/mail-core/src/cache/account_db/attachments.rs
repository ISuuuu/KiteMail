use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rusqlite::{params, OptionalExtension};

use super::folders::infer_folder_role_with_special;
use super::{escape_like, AccountDb};
use crate::cache::{
    collect_attachment_paths, deduplicate_filename, sanitize_attachment_filename, AttachmentRecord,
    CachedAttachment,
};
use crate::config::SpecialFoldersConfig;
use crate::AttachmentMeta;

static ATTACHMENT_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

impl AccountDb {
    pub(super) fn list_attachments_for_messages(
        &self,
        local_msg_ids: &[u32],
    ) -> Result<HashMap<u32, Vec<AttachmentMeta>>, String> {
        let mut out: HashMap<u32, Vec<AttachmentMeta>> = HashMap::new();
        if local_msg_ids.is_empty() {
            return Ok(out);
        }
        for chunk in local_msg_ids.chunks(200) {
            let marks = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "
                SELECT message_id, id, filename, mime_type, size_bytes, downloaded
                FROM attachments
                WHERE message_id IN ({marks})
                ORDER BY message_id ASC, id ASC
                "
            );
            let args: Vec<rusqlite::types::Value> =
                chunk.iter().map(|&id| i64::from(id).into()).collect();
            let mut stmt = self
                .mail_conn
                .prepare(&sql)
                .map_err(|e| format!("批量查询附件列表失败: {e}"))?;
            let raw_rows = stmt
                .query_map(rusqlite::params_from_iter(args.iter()), |row| {
                    Ok((
                        row.get::<_, u32>(0)?,
                        row.get::<_, u32>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, i64>(4)?.max(0) as usize,
                        row.get::<_, i32>(5)? != 0,
                    ))
                })
                .map_err(|e| format!("批量读取附件记录失败: {e}"))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("批量解析附件记录失败: {e}"))?;
            for (local_msg_id, local_att_id, filename, mime_type, size_bytes, downloaded) in
                raw_rows
            {
                out.entry(local_msg_id).or_default().push(AttachmentMeta {
                    id: self.encode(local_att_id)?,
                    filename,
                    mime_type,
                    size_bytes,
                    downloaded,
                });
            }
        }
        Ok(out)
    }

    pub(crate) fn list_attachments(
        &self,
        local_msg_id: u32,
    ) -> Result<Vec<AttachmentMeta>, String> {
        let mut stmt = self
            .mail_conn
            .prepare(
                "
                SELECT id, filename, mime_type, size_bytes, downloaded
                FROM attachments
                WHERE message_id = ?1
                ORDER BY id ASC
                ",
            )
            .map_err(|e| format!("查询附件列表失败: {e}"))?;

        let raw_rows = stmt
            .query_map(params![local_msg_id], |row| {
                Ok((
                    row.get::<_, u32>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?.max(0) as usize,
                    row.get::<_, i32>(4)? != 0,
                ))
            })
            .map_err(|e| format!("读取附件记录失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("解析附件记录失败: {e}"))?;
        let mut out = Vec::with_capacity(raw_rows.len());
        for (local_att_id, filename, mime_type, size_bytes, downloaded) in raw_rows {
            out.push(AttachmentMeta {
                id: self.encode(local_att_id)?,
                filename,
                mime_type,
                size_bytes,
                downloaded,
            });
        }
        Ok(out)
    }

    pub(crate) fn list_cached_attachments(
        &self,
        query: &str,
        fetch_limit: usize,
        special: Option<&SpecialFoldersConfig>,
    ) -> Result<Vec<CachedAttachment>, String> {
        let trimmed = query.trim();
        let (where_clause, pattern) = if trimmed.is_empty() {
            ("", String::new())
        } else {
            (
                "WHERE (a.filename LIKE ?1 ESCAPE '\\' OR m.sender LIKE ?1 ESCAPE '\\' OR m.subject LIKE ?1 ESCAPE '\\')",
                format!("%{}%", escape_like(trimmed)),
            )
        };
        let limit_param = if trimmed.is_empty() { "?1" } else { "?2" };
        let sql = format!(
            "
            SELECT a.id, a.message_id, a.filename, a.mime_type, a.size_bytes,
                   m.sender, m.subject, m.date_display, m.date_ts, a.downloaded,
                   f.path, f.name, f.is_inbox
            FROM attachments a
            JOIN messages m ON m.id = a.message_id
            JOIN folders f ON f.id = m.folder_id
            {where_clause}
            ORDER BY m.date_ts DESC, a.id ASC
            LIMIT {limit_param}
            "
        );
        let mut stmt = self
            .mail_conn
            .prepare(&sql)
            .map_err(|e| format!("准备附件总览查询失败: {e}"))?;
        let limit_val = fetch_limit as i64;
        let query_params: Vec<rusqlite::types::Value> = if trimmed.is_empty() {
            vec![limit_val.into()]
        } else {
            vec![pattern.into(), limit_val.into()]
        };
        let raw_rows = stmt
            .query_map(rusqlite::params_from_iter(query_params.iter()), |row| {
                Ok((
                    row.get::<_, u32>(0)?,
                    row.get::<_, u32>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?.max(0) as usize,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, String>(7)?,
                    row.get::<_, i64>(8)?,
                    row.get::<_, i32>(9)? != 0,
                    row.get::<_, String>(10)?,
                    row.get::<_, String>(11)?,
                    row.get::<_, i32>(12)? != 0,
                ))
            })
            .map_err(|e| format!("执行附件总览查询失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("解析附件总览结果失败: {e}"))?;

        let mut out = Vec::with_capacity(raw_rows.len());
        for (
            local_att_id,
            local_msg_id,
            filename,
            mime_type,
            size_bytes,
            sender,
            subject,
            date_display,
            date_ts,
            downloaded,
            folder_path,
            folder_name,
            is_inbox,
        ) in raw_rows
        {
            let folder_role =
                infer_folder_role_with_special(&folder_name, &folder_path, is_inbox, special);
            out.push(CachedAttachment {
                id: self.encode(local_att_id)?,
                message_id: self.encode(local_msg_id)?,
                account_id: self.account_id,
                filename,
                mime_type,
                size_bytes,
                sender,
                subject,
                date_display,
                date_ts,
                downloaded,
                folder_path,
                folder_role,
            });
        }
        Ok(out)
    }

    pub(crate) fn get_attachment_record(
        &self,
        local_att_id: u32,
    ) -> Result<Option<AttachmentRecord>, String> {
        let row = self
            .mail_conn
            .query_row(
                "
                SELECT a.message_id, f.path, m.uid, m.remote_id,
                       a.filename, a.mime_type, a.size_bytes, a.content,
                       a.storage_path, a.downloaded, a.remote_part, a.transfer_encoding
                FROM attachments a
                JOIN messages m ON m.id = a.message_id
                JOIN folders f ON f.id = m.folder_id
                WHERE a.id = ?1
                ",
                params![local_att_id],
                |row| {
                    Ok((
                        row.get::<_, u32>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, u32>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, i64>(6)?.max(0) as usize,
                        row.get::<_, Vec<u8>>(7)?,
                        row.get::<_, String>(8)?,
                        row.get::<_, i32>(9)? != 0,
                        row.get::<_, String>(10)?,
                        row.get::<_, String>(11)?,
                    ))
                },
            )
            .optional()
            .map_err(|e| format!("读取附件记录失败: {e}"))?;

        let Some((
            local_msg_id,
            folder_path,
            uid,
            remote_msg_id,
            filename,
            mime_type,
            size_bytes,
            content,
            storage_path,
            downloaded,
            remote_part,
            transfer_encoding,
        )) = row
        else {
            return Ok(None);
        };

        let ext_msg_id = self.encode(local_msg_id)?;

        if downloaded {
            if !storage_path.is_empty() {
                if let (Some(dir), Some(resolved)) = (
                    self.attachments_dir.as_deref(),
                    resolve_attachment_disk_path(self.attachments_dir.as_deref(), &storage_path),
                ) {
                    let _ = dir;
                    if let Ok(bytes) = std::fs::read(resolved) {
                        return Ok(Some(AttachmentRecord::Local {
                            message_id: ext_msg_id,
                            filename,
                            mime_type,
                            bytes,
                        }));
                    }
                }
            } else {
                return Ok(Some(AttachmentRecord::Local {
                    message_id: ext_msg_id,
                    filename,
                    mime_type,
                    bytes: content,
                }));
            }
        }

        Ok(Some(AttachmentRecord::PendingRemote {
            message_id: ext_msg_id,
            account_id: self.account_id,
            folder_path,
            uid,
            remote_msg_id,
            filename,
            mime_type,
            size_bytes,
            remote_part,
            transfer_encoding,
        }))
    }

    pub(crate) fn store_downloaded_attachment_bytes(
        &mut self,
        local_att_id: u32,
        bytes: &[u8],
    ) -> Result<usize, String> {
        let tx = self
            .mail_conn
            .transaction()
            .map_err(|e| format!("开启附件落盘事务失败: {e}"))?;
        let old_path: Option<String> = tx
            .query_row(
                "SELECT storage_path FROM attachments WHERE id = ?1",
                params![local_att_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| format!("查询目标附件失败: {e}"))?;
        let Some(old_path) = old_path else {
            return Err("目标附件记录不存在".to_string());
        };

        let mut new_path = String::new();
        let blob: &[u8] = if let Some(dir) = self.attachments_dir.as_deref() {
            new_path = write_attachment_file(dir, local_att_id, bytes)?;
            &[]
        } else {
            bytes
        };

        if let Err(err) = tx.execute(
            "
            UPDATE attachments
            SET size_bytes = ?1,
                content = ?2,
                storage_path = ?3,
                downloaded = 1
            WHERE id = ?4
            ",
            params![bytes.len() as i64, blob, new_path, local_att_id],
        ) {
            if !new_path.is_empty() && new_path != old_path {
                delete_attachment_files(self.attachments_dir.as_deref(), &[new_path]);
            }
            return Err(format!("更新已下载附件状态失败: {err}"));
        }

        if let Err(err) = tx.commit() {
            if !new_path.is_empty() && new_path != old_path {
                delete_attachment_files(self.attachments_dir.as_deref(), &[new_path]);
            }
            return Err(format!("提交附件落盘事务失败: {err}"));
        }

        if !old_path.is_empty() && old_path != new_path {
            delete_attachment_files(self.attachments_dir.as_deref(), &[old_path]);
        }
        Ok(bytes.len())
    }

    pub(crate) fn list_message_attachment_ids(
        &self,
        local_msg_id: u32,
    ) -> Result<Vec<u32>, String> {
        let mut stmt = self
            .mail_conn
            .prepare("SELECT id FROM attachments WHERE message_id = ?1 ORDER BY id ASC")
            .map_err(|e| format!("查询邮件附件 ID 列表失败: {e}"))?;
        let rows = stmt
            .query_map(params![local_msg_id], |row| row.get::<_, u32>(0))
            .map_err(|e| format!("读取邮件附件 ID 列表失败: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("解析邮件附件 ID 列表失败: {e}"))?;
        let mut out = Vec::with_capacity(rows.len());
        for local_id in rows {
            out.push(self.encode(local_id)?);
        }
        Ok(out)
    }

    pub(crate) fn get_attachment_bytes(
        &self,
        local_att_id: u32,
    ) -> Result<Option<(String, String, Vec<u8>)>, String> {
        match self.get_attachment_record(local_att_id)? {
            Some(AttachmentRecord::Local {
                filename,
                mime_type,
                bytes,
                ..
            }) => Ok(Some((filename, mime_type, bytes))),
            _ => Ok(None),
        }
    }

    pub(crate) fn delete_attachment_and_update_uid(
        &mut self,
        local_msg_id: u32,
        local_att_id: u32,
        new_uid: Option<u32>,
    ) -> Result<Vec<AttachmentMeta>, String> {
        if self.read_only {
            return Err("只读缓存连接不允许删除附件缓存".to_string());
        }
        let tx = self
            .mail_conn
            .transaction()
            .map_err(|e| format!("开启删除本地附件事务失败: {e}"))?;
        let old_paths = collect_attachment_paths(
            &tx,
            "SELECT storage_path FROM attachments WHERE id = ?1 AND message_id = ?2 AND storage_path != ''",
            params![local_att_id, local_msg_id],
        )?;
        tx.execute(
            "DELETE FROM attachments WHERE id = ?1 AND message_id = ?2",
            params![local_att_id, local_msg_id],
        )
        .map_err(|e| format!("删除本地附件缓存失败: {e}"))?;
        let remaining_count: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM attachments WHERE message_id = ?1",
                params![local_msg_id],
                |row| row.get(0),
            )
            .unwrap_or(0);
        let has_att = if remaining_count == 0 { 0i64 } else { 1i64 };
        if let Some(uid) = new_uid {
            tx.execute(
                "UPDATE messages SET has_attachment = ?1, uid = ?2 WHERE id = ?3",
                params![has_att, uid, local_msg_id],
            )
            .map_err(|e| format!("更新邮件附件状态失败: {e}"))?;
        } else {
            tx.execute(
                "UPDATE messages SET has_attachment = ?1 WHERE id = ?2",
                params![has_att, local_msg_id],
            )
            .map_err(|e| format!("更新邮件附件状态失败: {e}"))?;
        }
        tx.commit()
            .map_err(|e| format!("提交删除本地附件事务失败: {e}"))?;
        delete_attachment_files(self.attachments_dir.as_deref(), &old_paths);
        self.list_attachments(local_msg_id)
    }

    pub(crate) fn export_message_attachments(
        &self,
        local_msg_id: u32,
        dest_dir: &Path,
    ) -> Result<Vec<PathBuf>, String> {
        let meta_rows: Vec<(u32, String, String)> = {
            let mut stmt = self
                .mail_conn
                .prepare(
                    "SELECT id, filename, storage_path
                     FROM attachments
                     WHERE message_id = ?1 AND downloaded != 0
                     ORDER BY id ASC",
                )
                .map_err(|e| format!("查询邮件附件列表失败: {e}"))?;
            let collected = stmt
                .query_map(params![local_msg_id], |row| {
                    Ok((
                        row.get::<_, u32>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })
                .map_err(|e| format!("读取邮件附件列表失败: {e}"))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("解析邮件附件列表失败: {e}"))?;
            collected
        };

        if meta_rows.is_empty() {
            return Ok(Vec::new());
        }

        let mut dir_created = false;
        let mut used_names: HashSet<String> = HashSet::new();
        let mut exported = Vec::with_capacity(meta_rows.len());
        let mut blob_stmt = self
            .mail_conn
            .prepare_cached("SELECT content FROM attachments WHERE id = ?1")
            .map_err(|e| format!("准备读取内联附件语句失败: {e}"))?;

        for (local_att_id, raw_name, storage_path) in meta_rows {
            if !storage_path.is_empty() {
                let Some(resolved) =
                    resolve_attachment_disk_path(self.attachments_dir.as_deref(), &storage_path)
                else {
                    continue;
                };
                let mut src_file = match std::fs::File::open(&resolved) {
                    Ok(f) => f,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => {
                        return Err(format!(
                            "读取缓存附件文件失败 ({}): {e}",
                            resolved.display()
                        ));
                    }
                };
                if !dir_created {
                    std::fs::create_dir_all(dest_dir).map_err(|e| {
                        format!("创建转发附件临时目录失败 ({}): {e}", dest_dir.display())
                    })?;
                    dir_created = true;
                }
                let safe = sanitize_attachment_filename(&raw_name);
                let unique = deduplicate_filename(&safe, &mut used_names);
                let path = dest_dir.join(unique);
                crate::cache::write_exported_attachment_from_reader(&path, &mut src_file)
                    .map_err(|e| format!("写入转发附件失败 ({}): {e}", path.display()))?;
                exported.push(path);
            } else {
                let bytes: Vec<u8> = match blob_stmt
                    .query_row(params![local_att_id], |row| row.get(0))
                    .optional()
                    .map_err(|e| format!("读取内联附件数据失败: {e}"))?
                {
                    Some(b) => b,
                    None => continue,
                };
                if !dir_created {
                    std::fs::create_dir_all(dest_dir).map_err(|e| {
                        format!("创建转发附件临时目录失败 ({}): {e}", dest_dir.display())
                    })?;
                    dir_created = true;
                }
                let safe = sanitize_attachment_filename(&raw_name);
                let unique = deduplicate_filename(&safe, &mut used_names);
                let path = dest_dir.join(unique);
                crate::cache::write_exported_attachment(&path, &bytes)
                    .map_err(|e| format!("写入转发附件失败 ({}): {e}", path.display()))?;
                exported.push(path);
            }
        }
        Ok(exported)
    }
}

/// Format relative path inside account's `attachments/` using 256 two-hex-digit buckets.
pub(crate) fn sharded_attachment_rel_path(local_att_id: u32) -> String {
    format!("{:02x}/{local_att_id}.bin", local_att_id & 0xff)
}

/// Safely resolve either sharded (`<xx>/<id>.bin`) or flat (`<id>.bin`) relative attachment path.
pub(crate) fn resolve_attachment_disk_path(
    attachments_dir: Option<&Path>,
    storage_path: &str,
) -> Option<PathBuf> {
    let dir = attachments_dir?;
    let trimmed = storage_path.trim().trim_start_matches(['/', '\\']);
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }
    let rel = Path::new(trimmed);
    let mut comps = rel.components();
    let valid = matches!(
        (comps.next(), comps.next(), comps.next()),
        (Some(std::path::Component::Normal(_)), None, None)
            | (
                Some(std::path::Component::Normal(_)),
                Some(std::path::Component::Normal(_)),
                None
            )
    );
    valid.then(|| dir.join(rel))
}

pub(crate) fn delete_attachment_files(attachments_dir: Option<&Path>, paths: &[String]) {
    for rel in paths {
        if let Some(full) = resolve_attachment_disk_path(attachments_dir, rel) {
            let _ = std::fs::remove_file(full);
        }
    }
}

pub(crate) fn write_attachment_file(
    dir: &Path,
    local_att_id: u32,
    bytes: &[u8],
) -> Result<String, String> {
    let bucket_dir = dir.join(format!("{:02x}", local_att_id & 0xff));
    std::fs::create_dir_all(&bucket_dir)
        .map_err(|e| format!("创建附件分桶目录失败 ({}): {e}", bucket_dir.display()))?;
    let rel = sharded_attachment_rel_path(local_att_id);
    let target = dir.join(&rel);
    let pid = std::process::id();
    let (tmp, mut file) = loop {
        let seq = ATTACHMENT_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = bucket_dir.join(format!(".{local_att_id}.{pid}.{seq}.bin.tmp"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(f) => break (candidate, f),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "写入临时附件文件失败 ({}): {e}",
                    candidate.display()
                ));
            }
        }
    };
    if let Err(e) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("写入临时附件文件失败 ({}): {e}", tmp.display()));
    }
    drop(file);

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION};
        use windows_sys::Win32::Storage::FileSystem::{
            MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
        };
        let src: Vec<u16> = tmp.as_os_str().encode_wide().chain(Some(0)).collect();
        let dst: Vec<u16> = target.as_os_str().encode_wide().chain(Some(0)).collect();
        let flags = MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH;
        let mut last_err = None;
        for attempt in 0..8 {
            if unsafe { MoveFileExW(src.as_ptr(), dst.as_ptr(), flags) } != 0 {
                last_err = None;
                break;
            }
            let err = std::io::Error::last_os_error();
            let raw = err.raw_os_error().unwrap_or_default() as u32;
            if (raw == ERROR_SHARING_VIOLATION || raw == ERROR_ACCESS_DENIED) && attempt < 7 {
                last_err = Some(err);
                std::thread::sleep(std::time::Duration::from_millis(10 * (attempt as u64 + 1)));
                continue;
            }
            last_err = Some(err);
            break;
        }
        if let Some(err) = last_err {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("提交附件文件失败 ({}): {err}", target.display()));
        }
    }

    #[cfg(not(windows))]
    if let Err(err) = std::fs::rename(&tmp, &target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("提交附件文件失败 ({}): {err}", target.display()));
    }

    Ok(rel)
}
