//! Minimal async POP3 client (RFC 1939) over TCP / TLS (`async_native_tls`).
//!
//! # 模块接线状态与边界说明
//! - **当前状态**：预留 / 未接入主流程（`worker` 与账号向导 UI 当前仅使用 IMAP 与 Microsoft Graph）。
//! - **保留原因**：维持既有公共 API 与异步协议解析/脱敏测试可用，供后续 POP3 账号接入使用。
//! - **使用前提与限制**：
//!   - 仅支持标准 `USER`/`PASS` 明文认证（TCP 或隐式 TLS），暂不支持 StartTLS、APOP 或 OAuth2；
//!   - 调用方应通过 [`crate::secrets`] 管理口令，切勿将 [`Pop3Config`] 含密字段落盘；
//!   - 命令错误消息会自动对 `PASS` 口令脱敏（见 `redact_pop3_cmd`）。

use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

const POP3_CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const POP3_IO_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pop3Config {
    pub host: String,
    pub port: u16,
    pub tls: bool,
    pub username: String,
    pub password: String,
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

trait AsyncReadWrite: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncReadWrite for T {}

pub struct Pop3Client {
    reader: BufReader<Box<dyn AsyncReadWrite>>,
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

impl Pop3Client {
    pub async fn connect(cfg: &Pop3Config) -> Result<Self, String> {
        let addr = format!("{}:{}", cfg.host, cfg.port);
        let tcp = tokio::time::timeout(POP3_CONNECT_TIMEOUT, TcpStream::connect(&addr))
            .await
            .map_err(|_| format!("POP3 连接超时 ({addr})"))?
            .map_err(|e| format!("POP3 连接失败 ({addr}): {e}"))?;
        let stream: Box<dyn AsyncReadWrite> = if cfg.tls {
            let connector = async_native_tls::TlsConnector::new();
            let tls = tokio::time::timeout(POP3_CONNECT_TIMEOUT, connector.connect(&cfg.host, tcp))
                .await
                .map_err(|_| "POP3 TLS 握手超时".to_string())?
                .map_err(|e| format!("POP3 TLS 握手失败: {e}"))?;
            Box::new(tls)
        } else {
            Box::new(tcp)
        };
        let mut client = Self {
            reader: BufReader::new(stream),
        };
        let greeting = client.read_status_line().await?;
        if !greeting.starts_with("+OK") {
            return Err(format!("POP3 握手异常: {greeting}"));
        }
        client.login(&cfg.username, &cfg.password).await?;
        Ok(client)
    }

    async fn read_status_line(&mut self) -> Result<String, String> {
        let mut buf = Vec::new();
        let n = tokio::time::timeout(POP3_IO_TIMEOUT, self.reader.read_until(b'\n', &mut buf))
            .await
            .map_err(|_| "POP3 读取超时".to_string())?
            .map_err(|e| format!("POP3 读取失败: {e}"))?;
        if n == 0 {
            return Err("POP3 连接已关闭".to_string());
        }
        Ok(String::from_utf8_lossy(trim_crlf(&buf)).into_owned())
    }

    async fn send_cmd(&mut self, cmd: &str) -> Result<String, String> {
        let wire = format!("{cmd}\r\n");
        tokio::time::timeout(
            POP3_IO_TIMEOUT,
            self.reader.get_mut().write_all(wire.as_bytes()),
        )
        .await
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
        let mut out = Vec::new();
        let mut buf = Vec::new();
        loop {
            buf.clear();
            let n = tokio::time::timeout(POP3_IO_TIMEOUT, self.reader.read_until(b'\n', &mut buf))
                .await
                .map_err(|_| "POP3 读取多行超时".to_string())?
                .map_err(|e| format!("POP3 读取多行失败: {e}"))?;
            if n == 0 {
                return Err("POP3 连接在多行响应结束前意外关闭".to_string());
            }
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
        self.send_cmd(&format!("USER {user}")).await?;
        self.send_cmd(&format!("PASS {pass}")).await?;
        Ok(())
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

    pub async fn retr(&mut self, seq: usize) -> Result<Vec<u8>, String> {
        self.send_cmd(&format!("RETR {seq}")).await?;
        self.read_multiline().await
    }

    pub async fn dele(&mut self, seq: usize) -> Result<(), String> {
        self.send_cmd(&format!("DELE {seq}")).await?;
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
}
