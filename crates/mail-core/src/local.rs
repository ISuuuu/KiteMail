//! Local Maildir & Mbox archive ("On This Computer") storage (#552).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::is_windows_reserved_name;

static DELIVER_SEQ: AtomicU64 = AtomicU64::new(0);

fn sanitize_folder_segment(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return None;
    }
    let cleaned: String = trimmed
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            other => other,
        })
        .collect();
    let cleaned = cleaned.trim_matches(|c| c == '.' || c == ' ');
    if cleaned.is_empty() {
        return None;
    }
    if is_windows_reserved_name(cleaned) {
        Some(format!("_{cleaned}"))
    } else {
        Some(cleaned.to_string())
    }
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
        std::fs::create_dir_all(&root)?;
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
        std::fs::create_dir_all(base.join("cur"))?;
        std::fs::create_dir_all(base.join("new"))?;
        std::fs::create_dir_all(base.join("tmp"))?;
        Ok(base)
    }

    pub fn list_folders(&self) -> std::io::Result<Vec<String>> {
        let mut folders = Vec::new();
        for entry in std::fs::read_dir(&self.root)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() && path.join("cur").is_dir() {
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    folders.push(name.to_string());
                }
            }
        }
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
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
            {
                Ok(file) => break (filename, tmp, file),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        };
        if let Err(e) = file.write_all(raw_rfc822).and_then(|()| file.sync_all()) {
            drop(file);
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        drop(file);
        let dest = base.join(if seen { "cur" } else { "new" }).join(&filename);
        if let Err(e) = std::fs::rename(&tmp, &dest) {
            let _ = std::fs::remove_file(&tmp);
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
            for entry in std::fs::read_dir(dir)? {
                let entry = entry?;
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let filename = entry.file_name().to_string_lossy().into_owned();
                let flags = filename
                    .split_once(":2,")
                    .or_else(|| filename.split_once(";2,"))
                    .map(|(_, f)| f)
                    .unwrap_or("");
                let seen = sub == "cur" && flags.contains('S');
                let flagged = flags.contains('F');
                out.push(MaildirEntry {
                    path,
                    filename,
                    unread: !seen,
                    flagged,
                });
            }
        }
        Ok(out)
    }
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
            let unescaped = line
                .strip_prefix(b">")
                .filter(|r| r.starts_with(b"From "))
                .unwrap_or(line);
            current.extend_from_slice(unescaped);
        }
    }
    if in_msg && !current.is_empty() {
        messages.push(current);
    }
    messages
}

/// Export raw RFC 822 messages into Mbox format.
pub fn export_mbox(messages: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for raw in messages {
        out.extend_from_slice(b"From MAILER-DAEMON Thu Jan  1 00:00:00 1970\n");
        for line in raw.split_inclusive(|&b| b == b'\n') {
            if line.starts_with(b"From ") {
                out.push(b'>');
            }
            out.extend_from_slice(line);
        }
        if !raw.ends_with(b"\n") {
            out.push(b'\n');
        }
        out.push(b'\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maildir_deliver_and_list_and_mbox_roundtrip() {
        let dir = std::env::temp_dir().join(format!("hylki-maildir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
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
        let _ = std::fs::remove_dir_all(&dir);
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
        let dir = std::env::temp_dir().join(format!("hylki-maildir-seq-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let md = Maildir::open(&dir).unwrap();
        for i in 0..16 {
            md.deliver("INBOX", format!("msg {i}").as_bytes(), false)
                .unwrap();
        }
        let entries = md.list_entries("INBOX").unwrap();
        assert_eq!(entries.len(), 16);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
