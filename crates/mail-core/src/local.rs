//! Local Maildir & Mbox archive ("On This Computer") storage (#552).
//!
//! # 模块接线状态与边界说明
//! - **当前状态**：已接入 `kitemail-mail-core` 主流程与后台 Worker，作为「本机文件夹 / Maildir 与 Mbox 归档」底层引擎。
//! - **存储路径**：活动根目录位于当前 `mail_data_dir` 下的 `local_archive` 子目录（见 [`local_archive_root_in`]，跟随 `mail_data_dir` 切换）。
//! - **安全与限额边界**：
//!   - [`Maildir::folder_dir`] 通过 [`crate::config::sanitize_windows_component`] 按路径段过滤 `.` / `..`、Windows 非法字符与保留设备名，阻止目录穿越；
//!   - 条目文件名读写/删除/移动均校验单一普通文件名，拒绝路径分隔符与 `..`；
//!   - Windows 下文件标志分隔符采用 `;2,`（而非 Unix 惯例 `:2,`）以规避 NTFS/Windows 路径冒号限制；
//!   - [`parse_mbox`] / [`export_mbox`] 保持向后兼容；流式接口 [`parse_mbox_reader`] / [`import_mbox_to_maildir`] / [`export_mbox_to_writer`] 强制单封上限、总大小上限与单行上限，防止超大或畸形 `.mbox` 导致 OOM。

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use mail_parser::MessageParser;

use crate::config::sanitize_windows_component;
use crate::{LocalArchiveAttachment, LocalArchiveMessageDetail, LocalArchiveMessageSummary};

/// Subdirectory under `mail_data_dir` holding the local Maildir archive.
pub const LOCAL_ARCHIVE_DIR_NAME: &str = "local_archive";

/// Default maximum `.mbox` file / stream size accepted during import (512 MiB).
pub const DEFAULT_MAX_MBOX_TOTAL_BYTES: u64 = 512 * 1024 * 1024;

/// Default maximum single RFC 822 message size accepted during `.mbox` import/export (50 MiB).
pub const DEFAULT_MAX_MBOX_MESSAGE_BYTES: usize = 50 * 1024 * 1024;

/// Default maximum number of messages accepted in a single `.mbox` import/export batch.
pub const DEFAULT_MAX_MBOX_MESSAGES: usize = 50_000;

/// Maximum bytes read from a single Maildir message file into memory (64 MiB).
pub const MAX_MAILDIR_READ_BYTES: u64 = 64 * 1024 * 1024;

const PREVIEW_MAX_CHARS: usize = 200;

static DELIVER_SEQ: AtomicU64 = AtomicU64::new(0);
static EXPORT_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Resolve `<mail_data_dir>/local_archive`.
pub fn local_archive_root_for_mail_dir(mail_data_dir: &Path) -> PathBuf {
    mail_data_dir.join(LOCAL_ARCHIVE_DIR_NAME)
}

/// Resolve the active local archive Maildir root for `app_data_dir`,
/// following any custom `mail_data_dir` configured in `storage.toml`.
pub fn local_archive_root_in(app_data_dir: &Path) -> PathBuf {
    local_archive_root_for_mail_dir(&crate::config::resolve_mail_data_dir_in(app_data_dir))
}

/// Size and count limits enforced by streaming `.mbox` parsers and importers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MboxLimits {
    pub max_total_bytes: u64,
    pub max_message_bytes: usize,
    pub max_messages: usize,
}

impl Default for MboxLimits {
    fn default() -> Self {
        Self {
            max_total_bytes: DEFAULT_MAX_MBOX_TOTAL_BYTES,
            max_message_bytes: DEFAULT_MAX_MBOX_MESSAGE_BYTES,
            max_messages: DEFAULT_MAX_MBOX_MESSAGES,
        }
    }
}

/// Outcome counters returned by streaming `.mbox` import.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MboxImportReport {
    pub imported: usize,
    pub skipped: usize,
    pub bytes_read: u64,
}

/// Message and unread counts for one Maildir folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MaildirFolderStats {
    pub total_count: usize,
    pub unread_count: u32,
}

fn sanitize_folder_segment(raw: &str) -> Option<String> {
    let seg = sanitize_windows_component(raw, false, None)?;
    if matches!(seg.to_ascii_lowercase().as_str(), "cur" | "new" | "tmp") {
        Some(format!("_{seg}"))
    } else {
        Some(seg)
    }
}

fn is_safe_entry_filename(filename: &str) -> bool {
    let trimmed = filename.trim();
    !trimmed.is_empty()
        && trimmed == filename
        && trimmed != "."
        && trimmed != ".."
        && !trimmed.contains('/')
        && !trimmed.contains('\\')
        && !trimmed.contains('\0')
}

fn parse_entry_flags(sub: &str, filename: &str) -> (bool, bool) {
    let flags = filename
        .split_once(":2,")
        .or_else(|| filename.split_once(";2,"))
        .map(|(_, f)| f)
        .unwrap_or("");
    let seen = sub == "cur" && flags.contains('S');
    let flagged = flags.contains('F');
    (!seen, flagged)
}

fn is_regular_non_symlink(path: &Path) -> std::io::Result<bool> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    let ft = meta.file_type();
    if ft.is_symlink() {
        return Ok(false);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return Ok(false);
        }
    }
    Ok(ft.is_file())
}

fn collect_folders_recursive(
    dir: &Path,
    prefix: &str,
    out: &mut Vec<String>,
) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if matches!(name.as_str(), "cur" | "new" | "tmp") {
            continue;
        }
        let path = entry.path();
        let rel = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        if path.join("cur").is_dir() {
            out.push(rel.clone());
        }
        collect_folders_recursive(&path, &rel, out)?;
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct Maildir {
    root: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaildirEntry {
    pub path: PathBuf,
    pub filename: String,
    pub unread: bool,
    pub flagged: bool,
}

impl Maildir {
    pub fn open(root: impl Into<PathBuf>) -> std::io::Result<Self> {
        let root = root.into();
        fs::create_dir_all(&root)?;
        let store = Self { root };
        store.ensure_folder("INBOX")?;
        Ok(store)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn folder_dir(&self, folder: &str) -> PathBuf {
        let segments: Vec<String> = folder
            .split(['/', '\\'])
            .filter_map(sanitize_folder_segment)
            .collect();
        if segments.is_empty() || (segments.len() == 1 && segments[0].eq_ignore_ascii_case("INBOX"))
        {
            self.root.join("INBOX")
        } else {
            let mut path = self.root.clone();
            for seg in segments {
                path.push(seg);
            }
            path
        }
    }

    pub fn ensure_folder(&self, folder: &str) -> std::io::Result<PathBuf> {
        let base = self.folder_dir(folder);
        fs::create_dir_all(base.join("cur"))?;
        fs::create_dir_all(base.join("new"))?;
        fs::create_dir_all(base.join("tmp"))?;
        Ok(base)
    }

    pub fn list_folders(&self) -> std::io::Result<Vec<String>> {
        let mut folders = Vec::new();
        collect_folders_recursive(&self.root, "", &mut folders)?;
        folders.sort();
        Ok(folders)
    }

    pub fn deliver(&self, folder: &str, raw_rfc822: &[u8], seen: bool) -> std::io::Result<PathBuf> {
        let base = self.ensure_folder(folder)?;
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let pid = std::process::id();
        let sep = if cfg!(windows) { ";2," } else { ":2," };
        let flags = if seen {
            format!("{sep}S")
        } else {
            sep.to_string()
        };
        let (filename, tmp, mut file) = loop {
            let seq = DELIVER_SEQ.fetch_add(1, Ordering::Relaxed);
            let filename = format!("{nanos}.{pid}_{seq}.kitemail{flags}");
            let tmp = base.join("tmp").join(&filename);
            match OpenOptions::new().write(true).create_new(true).open(&tmp) {
                Ok(file) => break (filename, tmp, file),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        };
        if let Err(e) = file.write_all(raw_rfc822).and_then(|()| file.sync_all()) {
            drop(file);
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        drop(file);
        let dest = base.join(if seen { "cur" } else { "new" }).join(&filename);
        if let Err(e) = fs::rename(&tmp, &dest) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        Ok(dest)
    }

    pub fn list_entries(&self, folder: &str) -> std::io::Result<Vec<MaildirEntry>> {
        let base = self.folder_dir(folder);
        let mut out = Vec::new();
        for sub in ["new", "cur"] {
            let dir = base.join(sub);
            if !dir.is_dir() {
                continue;
            }
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                let path = entry.path();
                if !is_regular_non_symlink(&path).unwrap_or(false) {
                    continue;
                }
                let filename = entry.file_name().to_string_lossy().into_owned();
                let (unread, flagged) = parse_entry_flags(sub, &filename);
                out.push(MaildirEntry {
                    path,
                    filename,
                    unread,
                    flagged,
                });
            }
        }
        out.sort_by(|a, b| a.filename.cmp(&b.filename));
        Ok(out)
    }

    /// Locate a single entry inside `folder` (`new/` or `cur/`), rejecting traversal names.
    pub fn find_entry(
        &self,
        folder: &str,
        filename: &str,
    ) -> std::io::Result<Option<MaildirEntry>> {
        if !is_safe_entry_filename(filename) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "非法的 Maildir 条目文件名",
            ));
        }
        let base = self.folder_dir(folder);
        for sub in ["new", "cur"] {
            let path = base.join(sub).join(filename);
            if is_regular_non_symlink(&path)? {
                let (unread, flagged) = parse_entry_flags(sub, filename);
                return Ok(Some(MaildirEntry {
                    path,
                    filename: filename.to_string(),
                    unread,
                    flagged,
                }));
            }
        }
        Ok(None)
    }

    /// Read raw RFC 822 bytes of a single Maildir entry with size protection.
    pub fn read_entry(&self, folder: &str, filename: &str) -> std::io::Result<Vec<u8>> {
        let entry = self.find_entry(folder, filename)?.ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("找不到归档邮件条目：{filename}"),
            )
        })?;
        let meta = fs::metadata(&entry.path)?;
        if meta.len() > MAX_MAILDIR_READ_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "归档邮件体积 ({} 字节) 超过单封读取上限 ({MAX_MAILDIR_READ_BYTES} 字节)",
                    meta.len()
                ),
            ));
        }
        fs::read(&entry.path)
    }

    /// Delete a single Maildir entry by filename. Returns `true` if removed, `false` if absent.
    pub fn delete_entry(&self, folder: &str, filename: &str) -> std::io::Result<bool> {
        let Some(entry) = self.find_entry(folder, filename)? else {
            return Ok(false);
        };
        fs::remove_file(&entry.path)?;
        Ok(true)
    }

    /// Move a Maildir entry from `src_folder` to `dest_folder`, preserving `new`/`cur` and flags.
    pub fn move_entry(
        &self,
        src_folder: &str,
        filename: &str,
        dest_folder: &str,
    ) -> std::io::Result<PathBuf> {
        let entry = self.find_entry(src_folder, filename)?.ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("找不到待移动的归档邮件条目：{filename}"),
            )
        })?;
        let src_base = self.folder_dir(src_folder);
        let dest_base = self.ensure_folder(dest_folder)?;
        if src_base == dest_base {
            return Ok(entry.path);
        }
        let sub = if entry.path.parent().and_then(|p| p.file_name())
            == Some(std::ffi::OsStr::new("new"))
        {
            "new"
        } else {
            "cur"
        };
        let dest_sub = dest_base.join(sub);
        let candidate = dest_sub.join(&entry.filename);
        let dest_path = if !candidate.exists() {
            candidate
        } else {
            let suffix = entry
                .filename
                .find(":2,")
                .or_else(|| entry.filename.find(";2,"))
                .map(|idx| &entry.filename[idx..])
                .unwrap_or(if cfg!(windows) { ";2," } else { ":2," });
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let pid = std::process::id();
            loop {
                let seq = DELIVER_SEQ.fetch_add(1, Ordering::Relaxed);
                let next = dest_sub.join(format!("{nanos}.{pid}_{seq}.kitemail{suffix}"));
                if !next.exists() {
                    break next;
                }
            }
        };
        fs::rename(&entry.path, &dest_path)?;
        Ok(dest_path)
    }

    /// Count total and unread entries in `folder` without loading message payloads.
    pub fn folder_stats(&self, folder: &str) -> std::io::Result<MaildirFolderStats> {
        let entries = self.list_entries(folder)?;
        let total_count = entries.len();
        let unread_count = entries.iter().filter(|e| e.unread).count() as u32;
        Ok(MaildirFolderStats {
            total_count,
            unread_count,
        })
    }

    /// Streamingly import an `.mbox` file into `folder`, enforcing size and count limits.
    pub fn import_mbox_file(
        &self,
        folder: &str,
        mbox_path: &Path,
        seen: bool,
        limits: MboxLimits,
    ) -> Result<MboxImportReport, String> {
        let meta = fs::metadata(mbox_path)
            .map_err(|e| format!("无法读取 Mbox 文件 ({}): {e}", mbox_path.display()))?;
        if !meta.is_file() {
            return Err(format!(
                "所选路径不是有效的 Mbox 文件 ({})",
                mbox_path.display()
            ));
        }
        if meta.len() > limits.max_total_bytes {
            return Err(format!(
                "Mbox 文件过大（{} 字节），超过单次导入上限（{} 字节）",
                meta.len(),
                limits.max_total_bytes
            ));
        }
        let file = File::open(mbox_path)
            .map_err(|e| format!("打开 Mbox 文件失败 ({}): {e}", mbox_path.display()))?;
        let reader = BufReader::new(file);
        self.ensure_folder(folder)
            .map_err(|e| format!("创建目标归档文件夹「{folder}」失败: {e}"))?;
        parse_mbox_reader_with_limits(reader, limits, |raw| {
            self.deliver(folder, &raw, seen)
                .map(|_| ())
                .map_err(|e| format!("写入本地 Maildir 归档失败: {e}"))
        })
    }

    /// Streamingly export all entries in `folder` to `dest_path` in Mboxrd format (atomic replace).
    pub fn export_folder_to_mbox(&self, folder: &str, dest_path: &Path) -> Result<usize, String> {
        if dest_path.is_dir() {
            return Err(format!(
                "目标路径是目录而非 .mbox 文件 ({})",
                dest_path.display()
            ));
        }
        let entries = self
            .list_entries(folder)
            .map_err(|e| format!("列出归档文件夹「{folder}」邮件失败: {e}"))?;
        if entries.is_empty() {
            return Err(format!("归档文件夹「{folder}」中没有可导出的邮件"));
        }
        let parent = dest_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)
            .map_err(|e| format!("创建导出目录失败 ({}): {e}", parent.display()))?;
        let (tmp_path, file) = create_sibling_temp_file(parent, "mbox-export")?;
        let write_res = (|| -> Result<usize, String> {
            let mut writer = BufWriter::new(file);
            let mut count = 0usize;
            for entry in &entries {
                let raw = self
                    .read_entry(folder, &entry.filename)
                    .map_err(|e| format!("读取归档邮件 {} 失败: {e}", entry.filename))?;
                export_mbox_message_to_writer(&mut writer, &raw)
                    .map_err(|e| format!("写入 Mbox 失败: {e}"))?;
                count += 1;
            }
            writer
                .flush()
                .map_err(|e| format!("刷新导出缓冲失败: {e}"))?;
            let inner = writer
                .into_inner()
                .map_err(|e| format!("完成导出缓冲失败: {e}"))?;
            inner
                .sync_all()
                .map_err(|e| format!("同步导出文件到磁盘失败: {e}"))?;
            Ok(count)
        })();
        match write_res {
            Ok(count) => {
                atomic_replace_file(&tmp_path, dest_path)
                    .map_err(|e| format!("写入导出文件失败 ({}): {e}", dest_path.display()))?;
                Ok(count)
            }
            Err(e) => {
                let _ = fs::remove_file(&tmp_path);
                Err(e)
            }
        }
    }
}

pub(crate) fn create_sibling_temp_file(
    parent: &Path,
    prefix: &str,
) -> Result<(PathBuf, File), String> {
    let pid = std::process::id();
    loop {
        let seq = EXPORT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".kitemail-{prefix}-{pid}-{seq}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "创建导出临时文件失败 ({}): {e}",
                    candidate.display()
                ));
            }
        }
    }
}

pub(crate) fn atomic_replace_file(tmp_path: &Path, dest_path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION};
        use windows_sys::Win32::Storage::FileSystem::{
            MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
        };
        let src: Vec<u16> = tmp_path.as_os_str().encode_wide().chain(Some(0)).collect();
        let dst: Vec<u16> = dest_path.as_os_str().encode_wide().chain(Some(0)).collect();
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
            let _ = fs::remove_file(tmp_path);
            return Err(err);
        }
        Ok(())
    }

    #[cfg(not(windows))]
    {
        if let Err(err) = fs::rename(tmp_path, dest_path) {
            let _ = fs::remove_file(tmp_path);
            return Err(err);
        }
        Ok(())
    }
}

fn is_mboxrd_from_line(line: &[u8]) -> bool {
    let rest = line
        .iter()
        .position(|&b| b != b'>')
        .map_or(&[][..], |idx| &line[idx..]);
    rest.starts_with(b"From ")
}

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_line_bytes: usize,
) -> std::io::Result<usize> {
    out.clear();
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            return Ok(out.len());
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if out.len().saturating_add(take) > max_line_bytes {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("Mbox 单行长度超过上限 ({max_line_bytes} 字节)"),
                ));
            }
            out.extend_from_slice(&buf[..take]);
            reader.consume(take);
            return Ok(out.len());
        }
        let len = buf.len();
        if out.len().saturating_add(len) > max_line_bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("Mbox 单行长度超过上限 ({max_line_bytes} 字节)"),
            ));
        }
        out.extend_from_slice(buf);
        reader.consume(len);
    }
}

/// Streamingly parse an Mboxrd/Mboxo stream line-by-line with strict size and count limits.
pub fn parse_mbox_reader_with_limits<R: BufRead, F>(
    mut reader: R,
    limits: MboxLimits,
    mut on_message: F,
) -> Result<MboxImportReport, String>
where
    F: FnMut(Vec<u8>) -> Result<(), String>,
{
    let max_line_bytes = limits.max_message_bytes.max(1024).saturating_add(64);
    let mut line = Vec::new();
    let mut current = Vec::new();
    let mut in_msg = false;
    let mut report = MboxImportReport::default();

    let flush_message = |current: &mut Vec<u8>,
                         report: &mut MboxImportReport,
                         on_message: &mut F|
     -> Result<(), String> {
        if current.is_empty() || current.iter().all(|b| b.is_ascii_whitespace()) {
            current.clear();
            report.skipped = report.skipped.saturating_add(1);
            return Ok(());
        }
        if report.imported >= limits.max_messages {
            return Err(format!(
                "Mbox 邮件数量超过单次导入上限（{} 封）",
                limits.max_messages
            ));
        }
        on_message(std::mem::take(current))?;
        report.imported = report.imported.saturating_add(1);
        Ok(())
    };

    loop {
        let read_len = read_bounded_line(&mut reader, &mut line, max_line_bytes)
            .map_err(|e| format!("流式读取 Mbox 失败: {e}"))?;
        if read_len == 0 {
            break;
        }
        report.bytes_read = report.bytes_read.saturating_add(read_len as u64);
        if report.bytes_read > limits.max_total_bytes {
            return Err(format!(
                "Mbox 数据总大小超过上限（{} 字节）",
                limits.max_total_bytes
            ));
        }

        if line.starts_with(b"From ") {
            if in_msg {
                flush_message(&mut current, &mut report, &mut on_message)?;
            }
            in_msg = true;
            continue;
        }
        if in_msg {
            let unescaped = if line.starts_with(b">") && is_mboxrd_from_line(&line) {
                &line[1..]
            } else {
                &line[..]
            };
            if current.len().saturating_add(unescaped.len()) > limits.max_message_bytes {
                return Err(format!(
                    "单封邮件大小超过上限（{} 字节）",
                    limits.max_message_bytes
                ));
            }
            current.extend_from_slice(unescaped);
        }
    }

    if in_msg {
        flush_message(&mut current, &mut report, &mut on_message)?;
    }
    Ok(report)
}

/// Streamingly parse an Mboxrd/Mboxo reader into individual RFC 822 messages under `limits`.
pub fn parse_mbox_reader<R: BufRead>(
    reader: R,
    limits: MboxLimits,
) -> Result<Vec<Vec<u8>>, String> {
    let mut messages = Vec::new();
    parse_mbox_reader_with_limits(reader, limits, |msg| {
        messages.push(msg);
        Ok(())
    })?;
    Ok(messages)
}

/// Streamingly import an `.mbox` file into a [`Maildir`] folder under `limits`.
pub fn import_mbox_to_maildir(
    maildir: &Maildir,
    folder: &str,
    mbox_path: &Path,
    limits: MboxLimits,
) -> Result<MboxImportReport, String> {
    maildir.import_mbox_file(folder, mbox_path, true, limits)
}

/// Split an Mboxrd/Mboxo file into individual RFC 822 raw messages.
pub fn parse_mbox(mbox_bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut messages = Vec::new();
    let mut current: Vec<u8> = Vec::new();
    let mut in_msg = false;

    for line in mbox_bytes.split_inclusive(|&b| b == b'\n') {
        if line.starts_with(b"From ") {
            if in_msg && !current.is_empty() {
                messages.push(std::mem::take(&mut current));
            }
            in_msg = true;
            continue;
        }
        if in_msg {
            let unescaped = if line.starts_with(b">") && is_mboxrd_from_line(line) {
                &line[1..]
            } else {
                line
            };
            current.extend_from_slice(unescaped);
        }
    }
    if in_msg && !current.is_empty() {
        messages.push(current);
    }
    messages
}

/// Write a single raw RFC 822 message into an Mboxrd writer with reversible `From ` escaping.
pub fn export_mbox_message_to_writer<W: Write>(
    writer: &mut W,
    raw_rfc822: &[u8],
) -> std::io::Result<()> {
    writer.write_all(b"From MAILER-DAEMON Thu Jan  1 00:00:00 1970\n")?;
    for line in raw_rfc822.split_inclusive(|&b| b == b'\n') {
        if is_mboxrd_from_line(line) {
            writer.write_all(b">")?;
        }
        writer.write_all(line)?;
    }
    if !raw_rfc822.ends_with(b"\n") {
        writer.write_all(b"\n")?;
    }
    writer.write_all(b"\n")?;
    Ok(())
}

/// Streamingly export multiple raw RFC 822 messages into an Mboxrd writer.
pub fn export_mbox_to_writer<'a, W, I>(writer: &mut W, messages: I) -> std::io::Result<usize>
where
    W: Write,
    I: IntoIterator<Item = &'a [u8]>,
{
    let mut count = 0usize;
    for raw in messages {
        export_mbox_message_to_writer(writer, raw)?;
        count += 1;
    }
    Ok(count)
}

/// Export raw RFC 822 messages into reversible Mboxrd format.
pub fn export_mbox(messages: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    let _ = export_mbox_to_writer(&mut out, messages.iter().copied());
    out
}

fn format_parsed_address(addr: &mail_parser::Addr<'_>) -> String {
    match (addr.name(), addr.address()) {
        (Some(name), Some(email)) if !name.trim().is_empty() => {
            format!("{} <{}>", name.trim(), email)
        }
        (_, Some(email)) => email.to_string(),
        (Some(name), None) => name.to_string(),
        _ => "(未知)".to_string(),
    }
}

fn format_address_list(list: Option<&mail_parser::Address<'_>>) -> String {
    list.map(|addrs| {
        addrs
            .iter()
            .map(format_parsed_address)
            .collect::<Vec<_>>()
            .join(", ")
    })
    .unwrap_or_default()
}

fn format_parsed_date(msg: &mail_parser::Message<'_>) -> (i64, String) {
    match msg.date() {
        Some(dt) => {
            let ts = dt.to_timestamp();
            let display = chrono::DateTime::from_timestamp(ts, 0)
                .map(|utc| {
                    utc.with_timezone(&chrono::Local)
                        .format("%m-%d %H:%M")
                        .to_string()
                })
                .unwrap_or_default();
            (ts, display)
        }
        None => (0, String::new()),
    }
}

/// Parse a local Maildir entry's raw RFC 822 bytes into a lightweight list summary.
pub fn parse_local_message_summary(
    folder_path: &str,
    entry: &MaildirEntry,
    raw: &[u8],
    size_bytes: u64,
) -> LocalArchiveMessageSummary {
    let Some(msg) = MessageParser::default().parse(raw) else {
        return LocalArchiveMessageSummary {
            folder_path: folder_path.to_string(),
            filename: entry.filename.clone(),
            sender: "(未知发件人)".to_string(),
            recipients: String::new(),
            subject: "(无法解析标题)".to_string(),
            preview: String::new(),
            date_ts: 0,
            date_display: String::new(),
            unread: entry.unread,
            flagged: entry.flagged,
            has_attachment: false,
            size_bytes,
        };
    };

    let sender = msg
        .from()
        .and_then(|addrs| addrs.first())
        .map(format_parsed_address)
        .unwrap_or_else(|| "(未知发件人)".to_string());
    let recipients = format_address_list(msg.to());
    let subject = msg
        .subject()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("(无主题)")
        .to_string();
    let (date_ts, date_display) = format_parsed_date(&msg);
    let has_attachment = msg.attachments().next().is_some();

    let snippet_source = if let Some(text) = msg.body_text(0) {
        text.into_owned()
    } else if let Some(html) = msg.body_html(0) {
        crate::imap_client::html_to_readable_text(&html)
    } else {
        String::new()
    };
    let preview: String = snippet_source
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(PREVIEW_MAX_CHARS)
        .collect();

    LocalArchiveMessageSummary {
        folder_path: folder_path.to_string(),
        filename: entry.filename.clone(),
        sender,
        recipients,
        subject,
        preview,
        date_ts,
        date_display,
        unread: entry.unread,
        flagged: entry.flagged,
        has_attachment,
        size_bytes,
    }
}

/// Parse a local Maildir entry's raw RFC 822 bytes into a full reading-pane detail payload.
pub fn parse_local_message_detail(
    folder_path: &str,
    entry: &MaildirEntry,
    raw: &[u8],
) -> Result<LocalArchiveMessageDetail, String> {
    use mail_parser::MimeHeaders as _;

    let parsed = MessageParser::default()
        .parse(raw)
        .ok_or_else(|| "解析本机归档邮件内容失败".to_string())?;

    let body_html = parsed
        .body_html(0)
        .map(|h| crate::mime::resolve_cid_inline_images(&parsed, h.into_owned()));
    let body_text = if let Some(text) = parsed.body_text(0) {
        text.into_owned()
    } else if let Some(ref html) = body_html {
        crate::imap_client::html_to_readable_text(html)
    } else {
        "(此邮件无可读正文)".to_string()
    };

    let sender = parsed
        .from()
        .and_then(|addrs| addrs.first())
        .map(format_parsed_address)
        .unwrap_or_else(|| "(未知发件人)".to_string());
    let recipients = format_address_list(parsed.to());
    let cc = format_address_list(parsed.cc());
    let subject = parsed
        .subject()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("(无主题)")
        .to_string();
    let rfc_message_id = parsed.message_id().unwrap_or_default().to_string();
    let (date_ts, date_display) = format_parsed_date(&parsed);

    let attachments = parsed
        .attachments()
        .enumerate()
        .map(|(index, att)| {
            let filename = att
                .attachment_name()
                .unwrap_or("attachment.bin")
                .to_string();
            let mime_type = att
                .content_type()
                .map(|ct| match ct.subtype() {
                    Some(sub) => format!("{}/{}", ct.ctype(), sub),
                    None => ct.ctype().to_string(),
                })
                .unwrap_or_else(|| "application/octet-stream".to_string());
            LocalArchiveAttachment {
                index,
                filename,
                mime_type,
                size_bytes: att.contents().len(),
            }
        })
        .collect();

    Ok(LocalArchiveMessageDetail {
        folder_path: folder_path.to_string(),
        filename: entry.filename.clone(),
        rfc_message_id,
        sender,
        recipients,
        cc,
        subject,
        date_ts,
        date_display,
        body_text,
        body_html,
        unread: entry.unread,
        flagged: entry.flagged,
        attachments,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn temp_dir_for(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("hylki-{tag}-{}-{id}", std::process::id()))
    }

    #[test]
    fn maildir_deliver_and_list_and_mbox_roundtrip() {
        let dir = temp_dir_for("maildir");
        let _ = fs::remove_dir_all(&dir);
        let md = Maildir::open(&dir).unwrap();
        let raw = b"From: a@example.com\r\nSubject: Test\r\n\r\nHello\r\n";
        md.deliver("Archive", raw, true).unwrap();

        let folders = md.list_folders().unwrap();
        assert!(folders.contains(&"INBOX".to_string()));
        assert!(folders.contains(&"Archive".to_string()));

        let entries = md.list_entries("Archive").unwrap();
        assert_eq!(entries.len(), 1);
        assert!(!entries[0].unread);

        let mbox = export_mbox(&[raw]);
        let parsed = parse_mbox(&mbox);
        assert_eq!(parsed.len(), 1);
        assert!(String::from_utf8_lossy(&parsed[0]).contains("Subject: Test"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn folder_dir_blocks_traversal_and_sanitizes_windows_names() {
        let root = PathBuf::from("C:\\mailroot");
        let md = Maildir { root: root.clone() };
        assert_eq!(md.folder_dir(".."), root.join("INBOX"));
        assert_eq!(md.folder_dir("../escape"), root.join("escape"));
        assert_eq!(md.folder_dir("a/../../b"), root.join("a").join("b"));
        assert_eq!(md.folder_dir("CON"), root.join("_CON"));
        assert_eq!(md.folder_dir("aux.txt"), root.join("_aux.txt"));
        assert_eq!(md.folder_dir("bad<name>:?*. "), root.join("bad_name____"));
    }

    #[test]
    fn mbox_roundtrip_preserves_non_utf8_bytes_losslessly() {
        let raw_gbk = b"From: a@example.com\r\nSubject: =?gbk?b?test?=\r\n\r\n\xd6\xd0\xce\xc4\xff\x00\x80\nFrom escaped line\n";
        let mbox = export_mbox(&[raw_gbk]);
        let parsed = parse_mbox(&mbox);
        assert_eq!(parsed.len(), 1);
        assert!(parsed[0].starts_with(raw_gbk));
    }

    #[test]
    fn deliver_rapid_sequence_never_collides() {
        let dir = temp_dir_for("maildir-seq");
        let _ = fs::remove_dir_all(&dir);
        let md = Maildir::open(&dir).unwrap();
        for i in 0..16 {
            md.deliver("INBOX", format!("msg {i}").as_bytes(), false)
                .unwrap();
        }
        let entries = md.list_entries("INBOX").unwrap();
        assert_eq!(entries.len(), 16);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reserved_maildir_subdirs_are_prefixed_and_nested_folders_list_recursively() {
        let dir = temp_dir_for("maildir-nested");
        let _ = fs::remove_dir_all(&dir);
        let md = Maildir::open(&dir).unwrap();

        assert_eq!(md.folder_dir("cur"), dir.join("_cur"));
        assert_eq!(md.folder_dir("INBOX/cur"), dir.join("INBOX").join("_cur"));
        assert_eq!(
            md.folder_dir("Archive/NEW/sub"),
            dir.join("Archive").join("_NEW").join("sub")
        );

        md.deliver("Work/2025/Q1", b"Subject: q1\r\n\r\nhi\r\n", true)
            .unwrap();
        md.deliver("INBOX/cur", b"Subject: sub\r\n\r\nok\r\n", false)
            .unwrap();

        let folders = md.list_folders().unwrap();
        assert!(folders.contains(&"INBOX".to_string()), "{folders:?}");
        assert!(folders.contains(&"INBOX/_cur".to_string()), "{folders:?}");
        assert!(folders.contains(&"Work/2025/Q1".to_string()), "{folders:?}");
        assert!(
            !folders.iter().any(|f| f.ends_with("/cur") || f == "cur"),
            "{folders:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mboxrd_from_escaping_is_reversible_across_multiple_depths() {
        let raw = b"From: a@example.com\nSubject: mboxrd\n\nFrom line\n>From quoted\n>>From double\n>Normal quote\n";
        let mbox = export_mbox(&[raw]);
        let mbox_str = String::from_utf8_lossy(&mbox);
        assert!(mbox_str.contains("\n>From line\n"), "{mbox_str}");
        assert!(mbox_str.contains("\n>>From quoted\n"), "{mbox_str}");
        assert!(mbox_str.contains("\n>>>From double\n"), "{mbox_str}");
        assert!(mbox_str.contains("\n>Normal quote\n"), "{mbox_str}");

        let parsed = parse_mbox(&mbox);
        assert_eq!(parsed.len(), 1);
        assert_eq!(
            parsed[0],
            b"From: a@example.com\nSubject: mboxrd\n\nFrom line\n>From quoted\n>>From double\n>Normal quote\n\n"
        );
    }

    #[test]
    fn streaming_mbox_reader_enforces_size_count_and_line_limits() {
        let m1 = b"From: a@example.com\nSubject: One\n\nBody1\n";
        let m2 = b"From: b@example.com\nSubject: Two\n\nBody2\n";
        let mbox = export_mbox(&[m1, m2]);

        // Normal streaming parse succeeds and skips empty blocks.
        let mut with_empty = mbox.clone();
        with_empty.extend_from_slice(b"From empty@example.com\n\n\n");
        let mut collected = Vec::new();
        let report =
            parse_mbox_reader_with_limits(Cursor::new(&with_empty), MboxLimits::default(), |msg| {
                collected.push(msg);
                Ok(())
            })
            .unwrap();
        assert_eq!(report.imported, 2);
        assert_eq!(report.skipped, 1);
        assert_eq!(collected.len(), 2);

        // Single message size limit rejection.
        let tiny_msg_limit = MboxLimits {
            max_total_bytes: 1024 * 1024,
            max_message_bytes: 20,
            max_messages: 100,
        };
        let err = parse_mbox_reader(Cursor::new(&mbox), tiny_msg_limit).unwrap_err();
        assert!(err.contains("单封邮件大小超过上限"), "{err}");

        // Total byte limit rejection.
        let tiny_total_limit = MboxLimits {
            max_total_bytes: 32,
            max_message_bytes: 1024 * 1024,
            max_messages: 100,
        };
        let err = parse_mbox_reader(Cursor::new(&mbox), tiny_total_limit).unwrap_err();
        assert!(err.contains("总大小超过上限"), "{err}");

        // Message count limit rejection.
        let tiny_count_limit = MboxLimits {
            max_total_bytes: 1024 * 1024,
            max_message_bytes: 1024 * 1024,
            max_messages: 1,
        };
        let err = parse_mbox_reader(Cursor::new(&mbox), tiny_count_limit).unwrap_err();
        assert!(err.contains("数量超过"), "{err}");

        // Malformed single giant line without newline is bounded before OOM.
        let giant_line = format!("From a@b\n{}", "A".repeat(4096));
        let line_limit = MboxLimits {
            max_total_bytes: 1024 * 1024,
            max_message_bytes: 100,
            max_messages: 10,
        };
        let err = parse_mbox_reader(Cursor::new(giant_line.as_bytes()), line_limit).unwrap_err();
        assert!(err.contains("单行长度超过上限"), "{err}");
    }

    #[test]
    fn maildir_read_move_delete_stats_and_export_import_roundtrip() {
        let dir = temp_dir_for("maildir-ops");
        let _ = fs::remove_dir_all(&dir);
        let md = Maildir::open(&dir).unwrap();

        let raw1 = b"From: Alice <alice@example.com>\r\nTo: Bob <bob@example.com>\r\nSubject: First\r\nDate: Mon, 15 Jun 2026 10:00:00 +0000\r\nMessage-ID: <m1@example.com>\r\n\r\nHello world\r\n";
        let raw2 =
            b"From: Carol <carol@example.com>\r\nSubject: Second\r\n\r\nFrom inside body\r\n";

        md.deliver("InboxArchive", raw1, false).unwrap();
        md.deliver("InboxArchive", raw2, true).unwrap();

        let stats = md.folder_stats("InboxArchive").unwrap();
        assert_eq!(stats.total_count, 2);
        assert_eq!(stats.unread_count, 1);

        let entries = md.list_entries("InboxArchive").unwrap();
        assert_eq!(entries.len(), 2);

        // Read & parse summary + detail.
        let bytes = md.read_entry("InboxArchive", &entries[0].filename).unwrap();
        let summary =
            parse_local_message_summary("InboxArchive", &entries[0], &bytes, bytes.len() as u64);
        assert_eq!(summary.subject, "First");
        assert_eq!(summary.sender, "Alice <alice@example.com>");
        assert!(summary.preview.contains("Hello world"));

        let detail = parse_local_message_detail("InboxArchive", &entries[0], &bytes).unwrap();
        assert_eq!(detail.rfc_message_id, "m1@example.com");
        assert!(detail.body_text.contains("Hello world"));

        // Path traversal on entry filename is rejected.
        assert!(md.read_entry("InboxArchive", "../secret").is_err());
        assert!(md.delete_entry("InboxArchive", "sub/file").is_err());

        // Move one entry to another folder and verify stats.
        let moved_name = entries[0].filename.clone();
        md.move_entry("InboxArchive", &moved_name, "Moved").unwrap();
        assert_eq!(md.folder_stats("InboxArchive").unwrap().total_count, 1);
        assert_eq!(md.folder_stats("Moved").unwrap().total_count, 1);
        assert_eq!(md.folder_stats("Moved").unwrap().unread_count, 1);

        // Export Moved -> .mbox, then import into Reimported.
        let mbox_file = dir.join("export.mbox");
        let exported = md.export_folder_to_mbox("Moved", &mbox_file).unwrap();
        assert_eq!(exported, 1);

        let report =
            import_mbox_to_maildir(&md, "Reimported", &mbox_file, MboxLimits::default()).unwrap();
        assert_eq!(report.imported, 1);
        assert_eq!(report.skipped, 0);

        let reimported = md.list_entries("Reimported").unwrap();
        assert_eq!(reimported.len(), 1);
        let re_bytes = md
            .read_entry("Reimported", &reimported[0].filename)
            .unwrap();
        let re_detail =
            parse_local_message_detail("Reimported", &reimported[0], &re_bytes).unwrap();
        assert_eq!(re_detail.subject, "First");
        assert!(re_detail.body_text.contains("Hello world"));

        // Delete entry.
        assert!(md.delete_entry("Moved", &moved_name).unwrap());
        assert!(!md.delete_entry("Moved", &moved_name).unwrap());
        assert_eq!(md.folder_stats("Moved").unwrap().total_count, 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_mbox_rejects_oversized_file_before_opening_stream() {
        let dir = temp_dir_for("mbox-file-limit");
        let _ = fs::remove_dir_all(&dir);
        let md = Maildir::open(&dir).unwrap();
        let mbox_file = dir.join("big.mbox");
        let mbox = export_mbox(&[b"Subject: Big\n\n0123456789abcdef0123456789abcdef\n"]);
        fs::write(&mbox_file, &mbox).unwrap();

        let err = import_mbox_to_maildir(
            &md,
            "INBOX",
            &mbox_file,
            MboxLimits {
                max_total_bytes: 16,
                max_message_bytes: 1024,
                max_messages: 10,
            },
        )
        .unwrap_err();
        assert!(err.contains("Mbox 文件过大"), "{err}");
        assert_eq!(md.folder_stats("INBOX").unwrap().total_count, 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_archive_root_follows_mail_data_dir_switch() {
        let app_dir = temp_dir_for("archive-root");
        let _ = fs::remove_dir_all(&app_dir);
        fs::create_dir_all(&app_dir).unwrap();

        assert_eq!(
            local_archive_root_in(&app_dir),
            app_dir.join("mail").join("local_archive")
        );

        let custom = app_dir.join("custom-mail");
        crate::config::save_storage_config_in(
            &app_dir,
            &crate::config::StorageConfig {
                mail_data_dir: Some(custom.to_string_lossy().into_owned()),
            },
        )
        .unwrap();
        assert_eq!(
            local_archive_root_in(&app_dir),
            custom.join("local_archive")
        );

        let _ = fs::remove_dir_all(&app_dir);
    }
}
