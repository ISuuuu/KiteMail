//! Minimal async POP3 client (RFC 1939 / RFC 2449 / RFC 2595) over TCP / TLS (`async_native_tls`).
//!
//! # 模块接线状态与边界说明
//! - **特性门控**：受 `kitemail-mail-core` 的 `experimental-protocols` Cargo 特性门控保护（默认发布构建不暴露；单元测试与开启 `--features experimental-protocols` 时编译可用）。
//! - **当前状态**：协议层与增量游标工具已就绪，待后续接入账号配置与 `worker` 同步流水线。
//! - **安全与代理边界**：
//!   - TCP 建连走 [`crate::proxy::connect_tcp_with_proxy`]（兼容系统代理、环境变量与手动代理）；
//!   - 仅支持 `SecurityMode::Tls`（隐式 TLS，默认 995）与 `SecurityMode::StartTls`（显式 `STLS` 升级，默认 110），均强制 TLS 1.2+ 与主机名/证书校验；
//!   - `STLS` 握手严格检查 `BufReader` 缓冲，若检测到服务端提前注入额外明文字节则立即中止升级；
//!   - [`Pop3Config`] 在 `Debug` 中脱敏并在 `Drop` 时清零口令，命令错误消息自动对 `PASS` 脱敏。

use std::collections::HashSet;
use std::future::Future;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};

use crate::config::SecurityMode;

const POP3_CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const POP3_IO_TIMEOUT: Duration = Duration::from_secs(20);
const POP3_MAX_STATUS_LINE_BYTES: usize = 64 * 1024;
const POP3_MAX_LINE_BYTES: usize = 1024 * 1024;
const POP3_MAX_MULTILINE_BYTES: usize = 50 * 1024 * 1024;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pop3Config {
    pub host: String,
    pub port: u16,
    #[serde(default)]
    pub security: SecurityMode,
    pub username: String,
    pub password: String,
}

impl Pop3Config {
    pub fn new(
        host: impl Into<String>,
        port: u16,
        security: SecurityMode,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        Self {
            host: host.into(),
            port,
            security,
            username: username.into(),
            password: password.into(),
        }
    }

    pub fn default_port(security: SecurityMode) -> u16 {
        match security {
            SecurityMode::Tls => 995,
            SecurityMode::StartTls => 110,
        }
    }

    pub fn zeroize(&mut self) {
        crate::secrets::zeroize_string(&mut self.password);
    }
}

impl Drop for Pop3Config {
    fn drop(&mut self) {
        self.zeroize();
    }
}

impl std::fmt::Debug for Pop3Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pop3Config")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("security", &self.security)
            .field("username", &self.username)
            .field("password", &"***")
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pop3Stat {
    pub count: usize,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pop3Uidl {
    pub seq: usize,
    pub uid: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pop3FetchedMessage {
    pub seq: usize,
    pub uid: String,
    pub raw: Vec<u8>,
}

trait AsyncReadWrite: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncReadWrite for T {}

pub struct Pop3Client {
    reader: BufReader<Box<dyn AsyncReadWrite>>,
}

fn build_tls_connector() -> async_native_tls::TlsConnector {
    async_native_tls::TlsConnector::new()
        .min_protocol_version(Some(async_native_tls::Protocol::Tlsv12))
}

fn redact_pop3_cmd(cmd: &str) -> &str {
    let trimmed = cmd.trim_start();
    if trimmed
        .as_bytes()
        .get(..4)
        .is_some_and(|b| b.eq_ignore_ascii_case(b"PASS"))
        && trimmed
            .as_bytes()
            .get(4)
            .is_none_or(|b| b.is_ascii_whitespace())
    {
        "PASS ***"
    } else {
        cmd
    }
}

fn trim_crlf(mut line: &[u8]) -> &[u8] {
    if let Some(rest) = line.strip_suffix(b"\n") {
        line = rest;
    }
    if let Some(rest) = line.strip_suffix(b"\r") {
        line = rest;
    }
    line
}

fn unstuff_pop3_line(line: &[u8]) -> &[u8] {
    line.strip_prefix(b".").unwrap_or(line)
}

/// 从服务端 `UIDL` 列表中筛选尚未同步的邮件，保持服务端顺序并对重复 UID 去重。
pub fn select_pending_uidls(uidls: &[Pop3Uidl], seen_uids: &HashSet<String>) -> Vec<Pop3Uidl> {
    let mut batch_seen = HashSet::new();
    uidls
        .iter()
        .filter(|item| {
            !item.uid.is_empty()
                && !seen_uids.contains(&item.uid)
                && batch_seen.insert(item.uid.as_str())
        })
        .cloned()
        .collect()
}

/// 裁剪本地已读 UIDL 游标集合，仅保留仍存在于服务端 `UIDL` 列表中的记录。
pub fn prune_missing_seen_uids(uidls: &[Pop3Uidl], seen_uids: &HashSet<String>) -> HashSet<String> {
    let active: HashSet<&str> = uidls
        .iter()
        .filter(|item| !item.uid.is_empty())
        .map(|item| item.uid.as_str())
        .collect();
    seen_uids
        .iter()
        .filter(|uid| active.contains(uid.as_str()))
        .cloned()
        .collect()
}

/// 判断 `CAPA` 返回的能力列表中是否包含指定能力标识（大小写不敏感）。
pub fn has_capability(capabilities: &[String], capability: &str) -> bool {
    let target = capability.trim();
    if target.is_empty() {
        return false;
    }
    capabilities.iter().any(|line| {
        line.split_whitespace()
            .next()
            .is_some_and(|tag| tag.eq_ignore_ascii_case(target))
    })
}

impl Pop3Client {
    pub async fn connect(cfg: &Pop3Config) -> Result<Self, String> {
        let host = cfg.host.trim();
        if host.is_empty() {
            return Err("POP3 主机地址不能为空".to_string());
        }
        if cfg.port == 0 {
            return Err("POP3 端口不能为 0".to_string());
        }

        let tcp = crate::proxy::connect_tcp_with_proxy(host, cfg.port, POP3_CONNECT_TIMEOUT)
            .await
            .map_err(|e| format!("POP3 连接失败: {e}"))?;

        let stream: Box<dyn AsyncReadWrite> = match cfg.security {
            SecurityMode::Tls => {
                let connector = build_tls_connector();
                let tls = tokio::time::timeout(POP3_CONNECT_TIMEOUT, connector.connect(host, tcp))
                    .await
                    .map_err(|_| "POP3 TLS 握手超时".to_string())?
                    .map_err(|e| format!("POP3 TLS 握手失败: {e}"))?;
                Box::new(tls)
            }
            SecurityMode::StartTls => Box::new(tcp),
        };

        let host_owned = host.to_string();
        Self::handshake_and_login_with(stream, cfg, move |raw_stream| async move {
            let connector = build_tls_connector();
            let tls = tokio::time::timeout(
                POP3_CONNECT_TIMEOUT,
                connector.connect(&host_owned, raw_stream),
            )
            .await
            .map_err(|_| "POP3 STLS TLS 握手超时".to_string())?
            .map_err(|e| format!("POP3 STLS TLS 握手失败: {e}"))?;
            Ok(Box::new(tls) as Box<dyn AsyncReadWrite>)
        })
        .await
    }

    async fn handshake_and_login_with<F, Fut>(
        stream: Box<dyn AsyncReadWrite>,
        cfg: &Pop3Config,
        starttls_upgrade: F,
    ) -> Result<Self, String>
    where
        F: FnOnce(Box<dyn AsyncReadWrite>) -> Fut,
        Fut: Future<Output = Result<Box<dyn AsyncReadWrite>, String>>,
    {
        let mut client = Self {
            reader: BufReader::new(stream),
        };
        client.read_greeting().await?;
        if cfg.security == SecurityMode::StartTls {
            client = client.upgrade_starttls_with(starttls_upgrade).await?;
        }
        client.login(&cfg.username, &cfg.password).await?;
        Ok(client)
    }

    async fn read_greeting(&mut self) -> Result<(), String> {
        let greeting = self.read_status_line().await?;
        if !greeting.starts_with("+OK") {
            return Err(format!("POP3 握手异常: {greeting}"));
        }
        Ok(())
    }

    async fn upgrade_starttls_with<F, Fut>(mut self, upgrade: F) -> Result<Self, String>
    where
        F: FnOnce(Box<dyn AsyncReadWrite>) -> Fut,
        Fut: Future<Output = Result<Box<dyn AsyncReadWrite>, String>>,
    {
        // 发送 STLS 前亦不允许缓冲区残留服务端预发送明文字节。
        if !self.reader.buffer().is_empty() {
            return Err("POP3 STLS 升级失败：检测到服务端在握手前注入了额外明文数据".to_string());
        }
        self.send_cmd("STLS").await?;
        // 安全红线：若 BufReader 仍存有未消费字节，说明服务端在 +OK 后附带了明文注入数据，必须拒绝升级。
        if !self.reader.buffer().is_empty() {
            return Err(
                "POP3 STLS 升级失败：检测到服务端在 TLS 握手前注入了额外明文数据".to_string(),
            );
        }
        let inner = self.reader.into_inner();
        let upgraded = upgrade(inner).await?;
        Ok(Self {
            reader: BufReader::new(upgraded),
        })
    }

    async fn read_status_line(&mut self) -> Result<String, String> {
        self.read_status_line_with_limit(POP3_MAX_STATUS_LINE_BYTES)
            .await
    }

    async fn read_status_line_with_limit(
        &mut self,
        max_line_bytes: usize,
    ) -> Result<String, String> {
        let mut buf = Vec::new();
        let mut limited = (&mut self.reader).take((max_line_bytes + 1) as u64);
        let n = tokio::time::timeout(POP3_IO_TIMEOUT, limited.read_until(b'\n', &mut buf))
            .await
            .map_err(|_| "POP3 读取超时".to_string())?
            .map_err(|e| format!("POP3 读取失败: {e}"))?;
        if n == 0 {
            return Err("POP3 连接已关闭".to_string());
        }
        if buf.len() > max_line_bytes {
            return Err(format!("POP3 状态行超过 {max_line_bytes} 字节上限"));
        }
        Ok(String::from_utf8_lossy(trim_crlf(&buf)).into_owned())
    }

    async fn send_cmd(&mut self, cmd: &str) -> Result<String, String> {
        if cmd.contains(['\r', '\n', '\0']) {
            return Err("POP3 命令包含非法换行或控制字符".to_string());
        }
        let mut wire = format!("{cmd}\r\n");
        let write_res = tokio::time::timeout(
            POP3_IO_TIMEOUT,
            self.reader.get_mut().write_all(wire.as_bytes()),
        )
        .await;
        crate::secrets::zeroize_string(&mut wire);
        write_res
            .map_err(|_| "POP3 发送超时".to_string())?
            .map_err(|e| format!("POP3 发送失败: {e}"))?;
        tokio::time::timeout(POP3_IO_TIMEOUT, self.reader.get_mut().flush())
            .await
            .map_err(|_| "POP3 flush 超时".to_string())?
            .map_err(|e| format!("POP3 flush 失败: {e}"))?;
        let line = self.read_status_line().await?;
        if !line.starts_with("+OK") {
            let safe_cmd = redact_pop3_cmd(cmd);
            return Err(format!("POP3 命令失败 ({safe_cmd}): {line}"));
        }
        Ok(line)
    }

    async fn read_multiline(&mut self) -> Result<Vec<u8>, String> {
        self.read_multiline_with_limits(POP3_MAX_LINE_BYTES, POP3_MAX_MULTILINE_BYTES)
            .await
    }

    async fn read_multiline_with_limits(
        &mut self,
        max_line_bytes: usize,
        max_total_bytes: usize,
    ) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        let mut buf = Vec::new();
        let mut total_read = 0usize;
        loop {
            buf.clear();
            let mut limited = (&mut self.reader).take((max_line_bytes + 1) as u64);
            let n = tokio::time::timeout(POP3_IO_TIMEOUT, limited.read_until(b'\n', &mut buf))
                .await
                .map_err(|_| "POP3 读取多行超时".to_string())?
                .map_err(|e| format!("POP3 读取多行失败: {e}"))?;
            if n == 0 {
                return Err("POP3 连接在多行响应结束前意外关闭".to_string());
            }
            if buf.len() > max_line_bytes {
                return Err(format!("POP3 多行单行长度超过 {max_line_bytes} 字节上限"));
            }
            total_read = total_read
                .checked_add(n)
                .filter(|&sum| sum <= max_total_bytes)
                .ok_or_else(|| format!("POP3 多行响应超过 {max_total_bytes} 字节上限"))?;
            let trimmed = trim_crlf(&buf);
            if trimmed == b"." {
                break;
            }
            let unstuffed = unstuff_pop3_line(trimmed);
            out.extend_from_slice(unstuffed);
            out.extend_from_slice(b"\r\n");
        }
        Ok(out)
    }

    async fn login(&mut self, user: &str, pass: &str) -> Result<(), String> {
        if user.contains(['\r', '\n', '\0']) || pass.contains(['\r', '\n', '\0']) {
            return Err("POP3 用户名或密码包含非法换行或控制字符".to_string());
        }
        self.send_cmd(&format!("USER {user}")).await?;
        let mut pass_cmd = format!("PASS {pass}");
        let pass_res = self.send_cmd(&pass_cmd).await;
        crate::secrets::zeroize_string(&mut pass_cmd);
        pass_res?;
        Ok(())
    }

    pub async fn capa(&mut self) -> Result<Vec<String>, String> {
        self.send_cmd("CAPA").await?;
        let raw = self.read_multiline().await?;
        let text = String::from_utf8_lossy(&raw);
        Ok(text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect())
    }

    pub async fn stat(&mut self) -> Result<Pop3Stat, String> {
        let line = self.send_cmd("STAT").await?;
        parse_stat_line(&line)
    }

    pub async fn uidl(&mut self) -> Result<Vec<Pop3Uidl>, String> {
        self.send_cmd("UIDL").await?;
        let raw = self.read_multiline().await?;
        let text = String::from_utf8_lossy(&raw);
        let mut out = Vec::new();
        for line in text.lines() {
            let mut parts = line.split_whitespace();
            if let (Some(seq_s), Some(uid)) = (parts.next(), parts.next()) {
                if let Ok(seq) = seq_s.parse::<usize>() {
                    out.push(Pop3Uidl {
                        seq,
                        uid: uid.to_string(),
                    });
                }
            }
        }
        Ok(out)
    }

    pub async fn top(&mut self, seq: usize, lines: usize) -> Result<Vec<u8>, String> {
        if seq == 0 {
            return Err("POP3 邮件序号必须大于 0".to_string());
        }
        self.send_cmd(&format!("TOP {seq} {lines}")).await?;
        self.read_multiline().await
    }

    pub async fn retr(&mut self, seq: usize) -> Result<Vec<u8>, String> {
        self.send_cmd(&format!("RETR {seq}")).await?;
        self.read_multiline().await
    }

    pub async fn fetch_pending(
        &mut self,
        pending: &[Pop3Uidl],
    ) -> Result<Vec<Pop3FetchedMessage>, String> {
        let mut out = Vec::with_capacity(pending.len());
        for item in pending {
            let raw = self.retr(item.seq).await?;
            out.push(Pop3FetchedMessage {
                seq: item.seq,
                uid: item.uid.clone(),
                raw,
            });
        }
        Ok(out)
    }

    pub async fn dele(&mut self, seq: usize) -> Result<(), String> {
        self.send_cmd(&format!("DELE {seq}")).await?;
        Ok(())
    }

    pub async fn delete_batch(&mut self, seqs: &[usize]) -> Result<usize, String> {
        let mut deleted = 0usize;
        for &seq in seqs {
            self.dele(seq).await?;
            deleted += 1;
        }
        Ok(deleted)
    }

    pub async fn noop(&mut self) -> Result<(), String> {
        self.send_cmd("NOOP").await?;
        Ok(())
    }

    pub async fn quit(&mut self) -> Result<(), String> {
        self.send_cmd("QUIT").await?;
        Ok(())
    }
}

pub fn parse_stat_line(line: &str) -> Result<Pop3Stat, String> {
    let mut parts = line.split_whitespace();
    let status = parts.next().unwrap_or_default();
    if !status.starts_with("+OK") {
        return Err(format!("无效 STAT 响应: {line}"));
    }
    let count = parts
        .next()
        .and_then(|s| s.parse::<usize>().ok())
        .ok_or_else(|| format!("STAT 缺少邮件数量: {line}"))?;
    let total_bytes = parts
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    Ok(Pop3Stat { count, total_bytes })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    #[test]
    fn parses_pop3_stat() {
        let stat = parse_stat_line("+OK 12 4096").unwrap();
        assert_eq!(stat.count, 12);
        assert_eq!(stat.total_bytes, 4096);
        assert!(parse_stat_line("-ERR invalid").is_err());
    }

    #[test]
    fn pop3_dot_unstuff_strips_single_leading_dot_only() {
        assert_eq!(unstuff_pop3_line(b"..hello"), b".hello");
        assert_eq!(unstuff_pop3_line(b"..."), b"..");
        assert_eq!(unstuff_pop3_line(b"plain"), b"plain");
        assert_eq!(unstuff_pop3_line(b""), b"");
    }

    #[test]
    fn pop3_redacts_pass_command_in_errors() {
        assert_eq!(redact_pop3_cmd("PASS super-secret"), "PASS ***");
        assert_eq!(redact_pop3_cmd("pass\tsecret"), "PASS ***");
        assert_eq!(redact_pop3_cmd("  Pass 123"), "PASS ***");
        assert_eq!(redact_pop3_cmd("USER alice"), "USER alice");
        // Non-ASCII prefix must not panic.
        assert_eq!(redact_pop3_cmd("中文命令"), "中文命令");
    }

    #[tokio::test]
    async fn pop3_multiline_supports_non_utf8_and_errors_on_eof() {
        let (mut server, client_io) = tokio::io::duplex(1024);
        let mut client = Pop3Client {
            reader: BufReader::new(Box::new(client_io)),
        };
        let writer = tokio::spawn(async move {
            server
                .write_all(b"Subject: test\r\n\r\n..dot-line\r\n\xFF\xFE\r\n.\r\n")
                .await
                .unwrap();
        });
        let raw = client.read_multiline().await.unwrap();
        writer.await.unwrap();
        assert_eq!(raw, b"Subject: test\r\n\r\n.dot-line\r\n\xFF\xFE\r\n");

        // Premature EOF without '.' terminator must return Err.
        let (mut server2, client_io2) = tokio::io::duplex(1024);
        let mut client2 = Pop3Client {
            reader: BufReader::new(Box::new(client_io2)),
        };
        server2.write_all(b"partial line\r\n").await.unwrap();
        drop(server2);
        assert!(client2.read_multiline().await.is_err());
    }

    #[tokio::test]
    async fn pop3_send_cmd_redacts_password_on_err() {
        let (mut server, client_io) = tokio::io::duplex(1024);
        let mut client = Pop3Client {
            reader: BufReader::new(Box::new(client_io)),
        };
        let srv = tokio::spawn(async move {
            let mut buf = [0u8; 64];
            let _ = tokio::io::AsyncReadExt::read(&mut server, &mut buf).await;
            server.write_all(b"-ERR auth failed\r\n").await.unwrap();
        });
        let err = client.send_cmd("PASS my-secret-pw").await.unwrap_err();
        srv.await.unwrap();
        assert!(!err.contains("my-secret-pw"), "password leaked: {err}");
        assert!(err.contains("PASS ***"), "{err}");
    }

    #[test]
    fn parse_stat_line_handles_missing_bytes_and_errors() {
        let stat = parse_stat_line("+OK 3").unwrap();
        assert_eq!(stat.count, 3);
        assert_eq!(stat.total_bytes, 0);
        assert!(parse_stat_line("+OK").is_err());
        assert!(parse_stat_line("+OK abc 10").is_err());
    }

    #[tokio::test]
    async fn pop3_stat_uidl_retr_dele_quit_round_trip() {
        let (mut server, client_io) = tokio::io::duplex(2048);
        let mut client = Pop3Client {
            reader: BufReader::new(Box::new(client_io)),
        };
        let srv = tokio::spawn(async move {
            let mut reader = BufReader::new(&mut server);
            let mut line = String::new();

            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "STAT\r\n");
            reader.get_mut().write_all(b"+OK 2 350\r\n").await.unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "UIDL\r\n");
            reader
                .get_mut()
                .write_all(b"+OK\r\n1 uid-one\r\nbad-line\r\n2 uid-two\r\n.\r\n")
                .await
                .unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "RETR 1\r\n");
            reader
                .get_mut()
                .write_all(b"+OK 12 octets\r\nHello\r\n..world\r\n.\r\n")
                .await
                .unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "DELE 1\r\n");
            reader
                .get_mut()
                .write_all(b"+OK deleted\r\n")
                .await
                .unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "QUIT\r\n");
            reader.get_mut().write_all(b"+OK bye\r\n").await.unwrap();
        });

        let stat = client.stat().await.unwrap();
        assert_eq!(
            stat,
            Pop3Stat {
                count: 2,
                total_bytes: 350
            }
        );
        let uidls = client.uidl().await.unwrap();
        assert_eq!(
            uidls,
            vec![
                Pop3Uidl {
                    seq: 1,
                    uid: "uid-one".to_string()
                },
                Pop3Uidl {
                    seq: 2,
                    uid: "uid-two".to_string()
                },
            ]
        );
        let msg = client.retr(1).await.unwrap();
        assert_eq!(msg, b"Hello\r\n.world\r\n");
        client.dele(1).await.unwrap();
        client.quit().await.unwrap();
        srv.await.unwrap();
    }

    #[test]
    fn pop3_config_debug_redacts_password_and_zeroizes_on_wipe() {
        let mut cfg = Pop3Config::new(
            "pop.example.com",
            Pop3Config::default_port(SecurityMode::Tls),
            SecurityMode::Tls,
            "alice",
            "super-secret-password",
        );
        assert_eq!(cfg.port, 995);
        assert_eq!(Pop3Config::default_port(SecurityMode::StartTls), 110);

        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("super-secret-password"), "{dbg}");
        assert!(dbg.contains("***"), "{dbg}");
        assert!(dbg.contains("Tls"), "{dbg}");

        let cloned = cfg.clone();
        assert_eq!(cloned.password, "super-secret-password");
        drop(cloned);

        cfg.zeroize();
        assert!(cfg.password.is_empty());
    }

    #[tokio::test]
    async fn pop3_connect_validates_host_and_port_before_network() {
        let empty_host = Pop3Config::new("", 995, SecurityMode::Tls, "alice", "secret");
        let err = Pop3Client::connect(&empty_host)
            .await
            .err()
            .expect("empty host should fail");
        assert!(err.contains("主机地址"), "{err}");

        let zero_port = Pop3Config::new(
            "pop.example.com",
            0,
            SecurityMode::StartTls,
            "alice",
            "secret",
        );
        let err_port = Pop3Client::connect(&zero_port)
            .await
            .err()
            .expect("port 0 should fail");
        assert!(err_port.contains("端口"), "{err_port}");

        let bad_host = Pop3Config::new(
            "pop\r\n.example.com",
            995,
            SecurityMode::Tls,
            "alice",
            "secret",
        );
        let err_ctrl = Pop3Client::connect(&bad_host)
            .await
            .err()
            .expect("control chars in host should fail");
        assert!(err_ctrl.contains("非法字符"), "{err_ctrl}");
    }

    #[tokio::test]
    async fn pop3_stls_upgrade_succeeds_and_continues_login_on_upgraded_stream() {
        let (mut plain_srv, plain_cli) = tokio::io::duplex(2048);
        let (mut tls_srv, tls_cli) = tokio::io::duplex(2048);

        let srv = tokio::spawn(async move {
            let mut plain_reader = BufReader::new(&mut plain_srv);
            plain_reader
                .get_mut()
                .write_all(b"+OK POP3 server ready\r\n")
                .await
                .unwrap();

            let mut line = String::new();
            plain_reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "STLS\r\n");
            plain_reader
                .get_mut()
                .write_all(b"+OK Begin TLS negotiation\r\n")
                .await
                .unwrap();

            // 升级后的通道上完成 USER / PASS / NOOP / QUIT
            let mut tls_reader = BufReader::new(&mut tls_srv);
            line.clear();
            tls_reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "USER alice\r\n");
            tls_reader
                .get_mut()
                .write_all(b"+OK user accepted\r\n")
                .await
                .unwrap();

            line.clear();
            tls_reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "PASS secret-pw\r\n");
            tls_reader
                .get_mut()
                .write_all(b"+OK logged in\r\n")
                .await
                .unwrap();

            line.clear();
            tls_reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "NOOP\r\n");
            tls_reader.get_mut().write_all(b"+OK\r\n").await.unwrap();

            line.clear();
            tls_reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "QUIT\r\n");
            tls_reader
                .get_mut()
                .write_all(b"+OK bye\r\n")
                .await
                .unwrap();
        });

        let cfg = Pop3Config::new(
            "pop.example.com",
            110,
            SecurityMode::StartTls,
            "alice",
            "secret-pw",
        );
        let upgraded_called = Arc::new(AtomicBool::new(false));
        let flag = upgraded_called.clone();

        let mut client = Pop3Client::handshake_and_login_with(
            Box::new(plain_cli),
            &cfg,
            move |_raw_plain| async move {
                flag.store(true, Ordering::SeqCst);
                Ok(Box::new(tls_cli) as Box<dyn AsyncReadWrite>)
            },
        )
        .await
        .unwrap();

        assert!(upgraded_called.load(Ordering::SeqCst));
        client.noop().await.unwrap();
        client.quit().await.unwrap();
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn pop3_stls_rejects_server_err_and_buffer_injection() {
        // 1. 服务端拒绝 STLS 时绝不调用 TLS 升级闭包，也不会明文发送 USER/PASS。
        let (mut srv1, cli1) = tokio::io::duplex(1024);
        let task1 = tokio::spawn(async move {
            let mut reader = BufReader::new(&mut srv1);
            reader.get_mut().write_all(b"+OK ready\r\n").await.unwrap();
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "STLS\r\n");
            reader
                .get_mut()
                .write_all(b"-ERR STLS not supported\r\n")
                .await
                .unwrap();
        });

        let cfg = Pop3Config::new(
            "pop.example.com",
            110,
            SecurityMode::StartTls,
            "alice",
            "secret-pw",
        );
        let called1 = Arc::new(AtomicBool::new(false));
        let flag1 = called1.clone();
        let err1 =
            Pop3Client::handshake_and_login_with(Box::new(cli1), &cfg, move |raw| async move {
                flag1.store(true, Ordering::SeqCst);
                Ok(raw)
            })
            .await
            .err()
            .expect("STLS -ERR must fail");
        task1.await.unwrap();
        assert!(!called1.load(Ordering::SeqCst));
        assert!(err1.contains("STLS"), "{err1}");

        // 2. 服务端在 +OK Begin TLS 后同包注入额外明文字节时必须拦截，不得升级。
        let (mut srv2, cli2) = tokio::io::duplex(1024);
        let task2 = tokio::spawn(async move {
            let mut reader = BufReader::new(&mut srv2);
            reader.get_mut().write_all(b"+OK ready\r\n").await.unwrap();
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "STLS\r\n");
            reader
                .get_mut()
                .write_all(b"+OK Begin TLS\r\n+OK injected-plaintext\r\n")
                .await
                .unwrap();
        });

        let called2 = Arc::new(AtomicBool::new(false));
        let flag2 = called2.clone();
        let err2 =
            Pop3Client::handshake_and_login_with(Box::new(cli2), &cfg, move |raw| async move {
                flag2.store(true, Ordering::SeqCst);
                Ok(raw)
            })
            .await
            .err()
            .expect("STLS buffer injection must be rejected");
        task2.await.unwrap();
        assert!(!called2.load(Ordering::SeqCst));
        assert!(err2.contains("注入"), "{err2}");

        // 3. 服务端在欢迎语同包提前注入额外明文字节时同样必须拦截。
        let (mut srv3, cli3) = tokio::io::duplex(1024);
        let task3 = tokio::spawn(async move {
            srv3.write_all(b"+OK ready\r\n+OK Begin TLS\r\n")
                .await
                .unwrap();
        });
        let called3 = Arc::new(AtomicBool::new(false));
        let flag3 = called3.clone();
        let err3 =
            Pop3Client::handshake_and_login_with(Box::new(cli3), &cfg, move |raw| async move {
                flag3.store(true, Ordering::SeqCst);
                Ok(raw)
            })
            .await
            .err()
            .expect("greeting buffer injection must be rejected");
        task3.await.unwrap();
        assert!(!called3.load(Ordering::SeqCst));
        assert!(err3.contains("注入"), "{err3}");
    }

    #[tokio::test]
    async fn pop3_capa_top_noop_and_batch_helpers_round_trip() {
        let (mut server, client_io) = tokio::io::duplex(4096);
        let mut client = Pop3Client {
            reader: BufReader::new(Box::new(client_io)),
        };

        let srv = tokio::spawn(async move {
            let mut reader = BufReader::new(&mut server);
            let mut line = String::new();

            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "CAPA\r\n");
            reader
                .get_mut()
                .write_all(b"+OK Capability list follows\r\nTOP\r\nUSER\r\nUIDL\r\nSTLS\r\nEXPIRE 30\r\n.\r\n")
                .await
                .unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "TOP 2 3\r\n");
            reader
                .get_mut()
                .write_all(b"+OK top follows\r\nSubject: Hi\r\n\r\nLine 1\r\n..dot\r\n.\r\n")
                .await
                .unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "NOOP\r\n");
            reader.get_mut().write_all(b"+OK\r\n").await.unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "RETR 2\r\n");
            reader
                .get_mut()
                .write_all(b"+OK\r\nRaw-2\r\n.\r\n")
                .await
                .unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "RETR 3\r\n");
            reader
                .get_mut()
                .write_all(b"+OK\r\nRaw-3\r\n.\r\n")
                .await
                .unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "DELE 1\r\n");
            reader.get_mut().write_all(b"+OK\r\n").await.unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "DELE 2\r\n");
            reader.get_mut().write_all(b"+OK\r\n").await.unwrap();
        });

        let caps = client.capa().await.unwrap();
        assert!(has_capability(&caps, "stls"));
        assert!(has_capability(&caps, "EXPIRE"));
        assert!(has_capability(&caps, "UIDL"));
        assert!(!has_capability(&caps, "APOP"));
        assert!(!has_capability(&caps, ""));

        assert!(client.top(0, 5).await.is_err());
        let top_bytes = client.top(2, 3).await.unwrap();
        assert_eq!(top_bytes, b"Subject: Hi\r\n\r\nLine 1\r\n.dot\r\n");

        client.noop().await.unwrap();

        let pending = vec![
            Pop3Uidl {
                seq: 2,
                uid: "u2".to_string(),
            },
            Pop3Uidl {
                seq: 3,
                uid: "u3".to_string(),
            },
        ];
        let fetched = client.fetch_pending(&pending).await.unwrap();
        assert_eq!(
            fetched,
            vec![
                Pop3FetchedMessage {
                    seq: 2,
                    uid: "u2".to_string(),
                    raw: b"Raw-2\r\n".to_vec(),
                },
                Pop3FetchedMessage {
                    seq: 3,
                    uid: "u3".to_string(),
                    raw: b"Raw-3\r\n".to_vec(),
                },
            ]
        );
        assert_eq!(client.delete_batch(&[1, 2]).await.unwrap(), 2);
        srv.await.unwrap();
    }

    #[test]
    fn pop3_incremental_uidl_selection_and_cursor_pruning() {
        let server_uidls = vec![
            Pop3Uidl {
                seq: 1,
                uid: "uid-a".to_string(),
            },
            Pop3Uidl {
                seq: 2,
                uid: "".to_string(),
            },
            Pop3Uidl {
                seq: 3,
                uid: "uid-b".to_string(),
            },
            Pop3Uidl {
                seq: 4,
                uid: "uid-b".to_string(),
            },
            Pop3Uidl {
                seq: 5,
                uid: "uid-c".to_string(),
            },
        ];
        let seen: HashSet<String> = ["uid-a".to_string(), "uid-deleted-on-server".to_string()]
            .into_iter()
            .collect();

        let pending = select_pending_uidls(&server_uidls, &seen);
        assert_eq!(
            pending,
            vec![
                Pop3Uidl {
                    seq: 3,
                    uid: "uid-b".to_string()
                },
                Pop3Uidl {
                    seq: 5,
                    uid: "uid-c".to_string()
                },
            ]
        );

        let pruned = prune_missing_seen_uids(&server_uidls, &seen);
        assert_eq!(pruned, HashSet::from(["uid-a".to_string()]));
    }

    #[tokio::test]
    async fn pop3_rejects_crlf_injection_and_enforces_line_and_total_limits() {
        let (_server, client_io) = tokio::io::duplex(256);
        let mut client = Pop3Client {
            reader: BufReader::new(Box::new(client_io)),
        };
        assert!(client.send_cmd("USER alice\r\nQUIT").await.is_err());
        assert!(client.send_cmd("USER alice\nQUIT").await.is_err());
        assert!(client.login("alice\r\nQUIT", "pw").await.is_err());
        assert!(client.login("alice", "pw\r\nDELE 1").await.is_err());

        // Single status line exceeding limit must fail without reading unbounded data.
        let (mut srv_line, cli_line) = tokio::io::duplex(256);
        let mut line_client = Pop3Client {
            reader: BufReader::new(Box::new(cli_line)),
        };
        let writer = tokio::spawn(async move {
            let _ = srv_line.write_all(&[b'A'; 128]).await;
        });
        let err = line_client
            .read_status_line_with_limit(64)
            .await
            .unwrap_err();
        writer.await.unwrap();
        assert!(err.contains("64"), "{err}");

        // Multiline single-line limit and total byte limit.
        let (mut srv_ml, cli_ml) = tokio::io::duplex(512);
        let mut ml_client = Pop3Client {
            reader: BufReader::new(Box::new(cli_ml)),
        };
        let writer2 = tokio::spawn(async move {
            let _ = srv_ml
                .write_all(b"line1-1234567890\r\nline2-1234567890\r\n.\r\n")
                .await;
        });
        let err2 = ml_client
            .read_multiline_with_limits(64, 24)
            .await
            .unwrap_err();
        writer2.await.unwrap();
        assert!(err2.contains("24"), "{err2}");
    }
}
