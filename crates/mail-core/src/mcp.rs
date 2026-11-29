//! 审计第 21 项：MCP 本地命名管道服务（Windows 最小闭环）。
//!
//! 架构概览：
//! - 监听：启用设置时在当前用户令牌下创建 Windows 命名管道
//!   `\\.\pipe\<配置路径>`（默认 `\\.\pipe\kitemail-mcp`）。默认安全描述符由
//!   创建进程的用户令牌继承，仅当前用户可连接（最小闭环不额外收紧 ACL）。
//! - 协议：JSON Lines 子集（每连接逐请求-响应，一行一个 JSON 请求）：
//!   请求 `{"id": 1, "method": "list_inbox", "params": {...}}`，
//!   成功响应 `{"id": 1, "ok": true, "result": {...}}`，
//!   失败响应 `{"id": 1, "ok": false, "error": {"code": "...", "message": "..."}}`。
//! - 执行：复用 [`crate::cache::CacheStore`] 的只读连接，调用与
//!   `MailRequest::LoadUnifiedInbox` / `MailRequest::SearchAllFolders` /
//!   `MailRequest::LoadMessageBody` 处理路径完全相同的缓存查询函数
//!   （`list_unified_inbox_for_accounts` / `search_all_folders` /
//!   `get_message_detail_ordered`），不向 UI 事件流注入事件（沿用
//!   `MailWorkerHandle::try_load_cached_message` 绕过 worker 通道的先例）。
//! - 权限：每次请求都从共享状态现场读取启用 / 锁屏 / 能力开关与账号范围，
//!   不缓存权限快照，设置页开关与锁屏即时生效。
//! - 生命周期：禁用、路径变更或应用退出时关闭监听并清理连接。

use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::sync::Mutex;

use serde_json::{json, Value};

use crate::cache::CacheStore;
use crate::config::{self, AppPreferences};
use crate::{MailPage, MessageSort, QuickFilterSet};

/// 默认命名管道路径（与 `config::default_mcp_socket_path` 一致）。
pub const DEFAULT_PIPE_PATH: &str = r"\\.\pipe\kitemail-mcp";

/// 单行请求最大字节数，超限直接断开（防恶意超长行撑爆内存）。
const MAX_LINE_BYTES: u64 = 1024 * 1024;
/// 单次返回的邮件条数上限。
const MAX_LIMIT: usize = 200;
/// 单次返回的默认条数。
const DEFAULT_LIMIT: usize = 50;
/// offset 合理上限，防极端值。
const MAX_OFFSET: usize = 10_000_000;

// ---------------------------------------------------------------------------
// 能力与运行时状态（纯数据，便于单测）
// ---------------------------------------------------------------------------

/// 四个独立能力开关，与设置页一一对应。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct McpCaps {
    pub read: bool,
    pub search: bool,
    pub draft: bool,
    pub flags: bool,
}

impl McpCaps {
    pub fn from_prefs(prefs: &AppPreferences) -> Self {
        Self {
            read: prefs.mcp_allow_read,
            search: prefs.mcp_allow_search,
            draft: prefs.mcp_allow_draft,
            flags: prefs.mcp_allow_modify_flags,
        }
    }
}

/// 每次请求现场读取的运行时状态（启用 / 锁屏）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct McpRuntimeState {
    pub enabled: bool,
    pub locked: bool,
}

// ---------------------------------------------------------------------------
// 请求解析（纯函数）
// ---------------------------------------------------------------------------

/// 协议方法名，最小闭环：读信（列表 / 详情）与搜索已打通；
/// 草稿与标记方法仅解析并明确拒绝（「暂未开放」）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpMethod {
    ListInbox {
        account_id: Option<u32>,
        offset: usize,
        limit: usize,
    },
    SearchMail {
        query: String,
        account_id: Option<u32>,
        offset: usize,
        limit: usize,
    },
    GetMessage {
        message_id: u32,
    },
    CreateDraft,
    SetMessageFlags,
}

/// 错误码（协议内稳定字符串）与中文提示。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpErrorCode {
    BadRequest,
    UnknownMethod,
    NotEnabled,
    AppLocked,
    CapabilityDisabled,
    AccountOutOfScope,
    NotImplemented,
    Internal,
}

impl McpErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BadRequest => "bad_request",
            Self::UnknownMethod => "unknown_method",
            Self::NotEnabled => "not_enabled",
            Self::AppLocked => "app_locked",
            Self::CapabilityDisabled => "capability_disabled",
            Self::AccountOutOfScope => "account_out_of_scope",
            Self::NotImplemented => "not_implemented",
            Self::Internal => "internal_error",
        }
    }
}

/// 一次拒绝：错误码 + 中文说明。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpReject {
    pub code: McpErrorCode,
    pub message: String,
}

impl McpReject {
    pub fn new(code: McpErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// 一行协议解析结果：请求 id（原样回传）+ 方法。
#[derive(Clone, Debug, PartialEq)]
pub struct ParsedRequest {
    pub id: Value,
    pub method: McpMethod,
}

/// 解析一行 JSON Lines 请求。解析失败返回 [`McpReject`]（id 未知时调用方以
/// `null` 回传）。
pub fn parse_request_line(line: &str) -> Result<ParsedRequest, McpReject> {
    let value: Value = serde_json::from_str(line)
        .map_err(|_| McpReject::new(McpErrorCode::BadRequest, "请求不是合法的 JSON"))?;
    let obj = value
        .as_object()
        .ok_or_else(|| McpReject::new(McpErrorCode::BadRequest, "请求必须是 JSON 对象"))?;
    let id = obj.get("id").cloned().unwrap_or(Value::Null);
    let method_name = obj
        .get("method")
        .and_then(Value::as_str)
        .ok_or_else(|| McpReject::new(McpErrorCode::BadRequest, "缺少 method 字符串字段"))?;
    let params = match obj.get("params") {
        None | Some(Value::Null) => json!({}),
        Some(v @ Value::Object(_)) => v.clone(),
        Some(_) => {
            return Err(McpReject::new(
                McpErrorCode::BadRequest,
                "params 必须是 JSON 对象",
            ))
        }
    };

    let method = match method_name {
        "list_inbox" => McpMethod::ListInbox {
            account_id: parse_optional_account_id(&params)?,
            offset: parse_offset(&params)?,
            limit: parse_limit(&params)?,
        },
        "search_mail" => {
            let query = params
                .get("query")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    McpReject::new(
                        McpErrorCode::BadRequest,
                        "search_mail 需要 query 字符串参数",
                    )
                })?
                .to_string();
            McpMethod::SearchMail {
                query,
                account_id: parse_optional_account_id(&params)?,
                offset: parse_offset(&params)?,
                limit: parse_limit(&params)?,
            }
        }
        "get_message" => {
            let raw = params
                .get("message_id")
                .and_then(Value::as_u64)
                .ok_or_else(|| {
                    McpReject::new(
                        McpErrorCode::BadRequest,
                        "get_message 需要 message_id 数字参数",
                    )
                })?;
            if raw == 0 || raw > u32::MAX as u64 {
                return Err(McpReject::new(
                    McpErrorCode::BadRequest,
                    "message_id 超出有效范围",
                ));
            }
            McpMethod::GetMessage {
                message_id: raw as u32,
            }
        }
        "create_draft" | "edit_draft" => McpMethod::CreateDraft,
        "set_message_flags" => McpMethod::SetMessageFlags,
        _ => {
            return Err(McpReject::new(
                McpErrorCode::UnknownMethod,
                format!("未知方法：{method_name}"),
            ))
        }
    };
    Ok(ParsedRequest { id, method })
}

fn parse_optional_account_id(params: &Value) -> Result<Option<u32>, McpReject> {
    let raw = params.get("account_id");
    if raw.is_none() || raw == Some(&Value::Null) {
        return Ok(None);
    }
    let v = raw
        .and_then(Value::as_u64)
        .ok_or_else(|| McpReject::new(McpErrorCode::BadRequest, "account_id 必须是数字"))?;
    if v == 0 || v > u32::MAX as u64 {
        return Err(McpReject::new(
            McpErrorCode::BadRequest,
            "account_id 超出有效范围",
        ));
    }
    Ok(Some(v as u32))
}

fn parse_offset(params: &Value) -> Result<usize, McpReject> {
    let raw = params.get("offset");
    if raw.is_none() || raw == Some(&Value::Null) {
        return Ok(0);
    }
    let v = raw
        .and_then(Value::as_u64)
        .ok_or_else(|| McpReject::new(McpErrorCode::BadRequest, "offset 必须是数字"))?;
    if v > MAX_OFFSET as u64 {
        return Err(McpReject::new(
            McpErrorCode::BadRequest,
            "offset 超出有效范围",
        ));
    }
    Ok(v as usize)
}

fn parse_limit(params: &Value) -> Result<usize, McpReject> {
    let raw = params.get("limit");
    if raw.is_none() || raw == Some(&Value::Null) {
        return Ok(DEFAULT_LIMIT);
    }
    let v = raw
        .and_then(Value::as_u64)
        .ok_or_else(|| McpReject::new(McpErrorCode::BadRequest, "limit 必须是数字"))?;
    Ok(v.min(MAX_LIMIT as u64) as usize)
}

// ---------------------------------------------------------------------------
// 授权（纯函数）：能力开关 × 账号范围 × 锁屏
// ---------------------------------------------------------------------------

/// 逐次校验：未启用 → 锁屏 → 能力开关 → 账号范围。每次请求现场调用，
/// 不缓存权限快照。
pub fn authorize(
    state: McpRuntimeState,
    caps: McpCaps,
    method: &McpMethod,
    enabled_account_ids: &[u32],
) -> Result<(), McpReject> {
    if !state.enabled {
        return Err(McpReject::new(McpErrorCode::NotEnabled, "MCP 服务未启用"));
    }
    if state.locked {
        return Err(McpReject::new(
            McpErrorCode::AppLocked,
            "应用已锁定，锁定期间暂停 MCP 数据访问",
        ));
    }
    match method {
        McpMethod::CreateDraft => {
            return Err(McpReject::new(
                McpErrorCode::NotImplemented,
                "草稿能力暂未开放",
            ));
        }
        McpMethod::SetMessageFlags => {
            return Err(McpReject::new(
                McpErrorCode::NotImplemented,
                "标记能力暂未开放",
            ));
        }
        McpMethod::ListInbox { account_id, .. } | McpMethod::SearchMail { account_id, .. } => {
            let need_search = matches!(method, McpMethod::SearchMail { .. });
            let allowed = if need_search { caps.search } else { caps.read };
            if !allowed {
                let label = if need_search { "搜索" } else { "读信" };
                return Err(McpReject::new(
                    McpErrorCode::CapabilityDisabled,
                    format!("{label}能力未在设置中授权"),
                ));
            }
            check_account_scope(*account_id, enabled_account_ids)?;
        }
        McpMethod::GetMessage { message_id } => {
            if !caps.read {
                return Err(McpReject::new(
                    McpErrorCode::CapabilityDisabled,
                    "读信能力未在设置中授权",
                ));
            }
            if *message_id == 0 {
                return Err(McpReject::new(McpErrorCode::BadRequest, "message_id 无效"));
            }
        }
    }
    Ok(())
}

fn check_account_scope(account_id: Option<u32>, enabled: &[u32]) -> Result<(), McpReject> {
    if let Some(id) = account_id {
        if !enabled.contains(&id) {
            return Err(McpReject::new(
                McpErrorCode::AccountOutOfScope,
                format!("账号 {id} 不在已启用账号范围内"),
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 管道路径归一化与启动错误分类（纯函数）
// ---------------------------------------------------------------------------

/// 归一化用户输入的管道路径：空白取默认；缺 `\\.\pipe\` 前缀时自动补上。
pub fn normalize_pipe_path(input: &str) -> String {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return DEFAULT_PIPE_PATH.to_string();
    }
    if trimmed.to_ascii_lowercase().starts_with(r"\\.\pipe\") {
        let name = &trimmed[r"\\.\pipe\".len()..];
        if name.trim().is_empty() {
            return DEFAULT_PIPE_PATH.to_string();
        }
        return trimmed.to_string();
    }
    let name = trimmed.trim_matches(['\\', '/']).replace('/', "\\");
    if name.is_empty() {
        DEFAULT_PIPE_PATH.to_string()
    } else {
        format!(r"\\.\pipe\{name}")
    }
}

/// 把 CreateNamedPipe 的 Win32 错误码分类为中文启动错误。
pub fn pipe_start_error_message(error_code: u32, path: &str) -> String {
    const ERROR_ACCESS_DENIED: u32 = 5;
    const ERROR_INVALID_PARAMETER: u32 = 87;
    match error_code {
        ERROR_ACCESS_DENIED => format!(
            "MCP 命名管道启动失败：路径 {path} 已被占用或权限不足。请更换 MCP 管道路径后重试"
        ),
        ERROR_INVALID_PARAMETER => format!(
            "MCP 命名管道启动失败：路径 {path} 格式无效。路径需以 \\\\.\\pipe\\ 开头且不含非法字符"
        ),
        code => format!("MCP 命名管道启动失败（Win32 错误码 {code}）：{path}"),
    }
}

// ---------------------------------------------------------------------------
// 运行时共享状态
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct McpStatus {
    pub listening: bool,
    pub active_connections: u32,
    pub last_error: Option<String>,
    pub path: String,
}

struct SharedInner {
    enabled: bool,
    locked: bool,
    caps: McpCaps,
    path: String,
    data_dir: PathBuf,
    listening: bool,
    active_connections: u32,
    last_error: Option<String>,
}

type SharedArc = std::sync::Arc<Mutex<SharedInner>>;
type StopArc = std::sync::Arc<std::sync::atomic::AtomicBool>;

fn lock_shared(shared: &SharedArc) -> std::sync::MutexGuard<'_, SharedInner> {
    shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// MCP 服务句柄：由 UI（HylkiApp）持有，负责生命周期与状态回显。
pub struct McpServerHandle {
    shared: SharedArc,
    stop: StopArc,
}

impl McpServerHandle {
    /// 启动命名管道监听。同步创建首个管道实例以即时分类启动错误
    /// （路径占用 / 格式无效），随后在后台线程循环 accept。
    pub fn start(
        data_dir: PathBuf,
        pipe_path: String,
        caps: McpCaps,
        locked: bool,
    ) -> Result<std::sync::Arc<Self>, String> {
        #[cfg(windows)]
        let first = win_pipe::PipeInstance::create(&pipe_path)
            .map_err(|code| pipe_start_error_message(code, &pipe_path))?;
        #[cfg(not(windows))]
        let _ = pipe_path;

        let handle = std::sync::Arc::new(Self {
            shared: std::sync::Arc::new(Mutex::new(SharedInner {
                enabled: true,
                locked,
                caps,
                path: pipe_path.clone(),
                data_dir,
                listening: true,
                active_connections: 0,
                last_error: None,
            })),
            stop: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        });

        #[cfg(windows)]
        {
            let shared = std::sync::Arc::clone(&handle.shared);
            let stop = std::sync::Arc::clone(&handle.stop);
            std::thread::Builder::new()
                .name("kitemail-mcp-server".to_string())
                .spawn(move || accept_loop(shared, stop, first))
                .map_err(|e| format!("启动 MCP 监听线程失败: {e}"))?;
        }
        Ok(handle)
    }

    /// 设置页状态回显：监听中 / 已停止 + 活动连接数 + 最近一次启动错误。
    pub fn status(&self) -> McpStatus {
        let inner = lock_shared(&self.shared);
        McpStatus {
            listening: inner.listening,
            active_connections: inner.active_connections,
            last_error: inner.last_error.clone(),
            path: inner.path.clone(),
        }
    }

    /// 能力开关变更：不重启监听，下一次请求即时生效。
    pub fn set_caps(&self, caps: McpCaps) {
        lock_shared(&self.shared).caps = caps;
    }

    /// 锁屏状态变更：下一次请求即时拒绝 / 放行。
    pub fn set_locked(&self, locked: bool) {
        lock_shared(&self.shared).locked = locked;
    }

    /// 停止监听并清理连接（幂等；Drop 时同样调用）。通过置停止位并向管道
    /// 发起一次本地空连接唤醒阻塞中的 accept。
    pub fn shutdown(&self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let path = {
            let mut inner = lock_shared(&self.shared);
            inner.listening = false;
            inner.enabled = false;
            inner.path.clone()
        };
        if !path.is_empty() {
            #[cfg(windows)]
            {
                let _ = win_pipe::wake_pending_accept(&path);
            }
            #[cfg(not(windows))]
            {
                let _ = std::fs::File::open(&path);
            }
        }
    }
}

impl Drop for McpServerHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// ---------------------------------------------------------------------------
// accept 循环与连接处理（后台线程）
// ---------------------------------------------------------------------------

fn accept_loop(shared: SharedArc, stop: StopArc, first: win_pipe::PipeInstance) {
    let mut pending: Option<win_pipe::PipeInstance> = Some(first);
    loop {
        if stop.load(std::sync::atomic::Ordering::SeqCst) {
            break;
        }
        let Some(pipe) = pending.take() else {
            break;
        };
        // 等待客户端连接；停止时由本地空连接唤醒。
        if pipe.connect().is_err() {
            // 连接失败（客户端已消失等）：关闭当前实例并重建后重试。
            pipe.disconnect();
            if !recreate_next(&shared, &stop, &mut pending) {
                break;
            }
            continue;
        }
        if stop.load(std::sync::atomic::Ordering::SeqCst) {
            pipe.disconnect();
            break;
        }
        if lock_shared(&shared).active_connections < MAX_ACTIVE_CONNECTIONS {
            lock_shared(&shared).active_connections += 1;
            let conn_shared = std::sync::Arc::clone(&shared);
            if std::thread::Builder::new()
                .name("kitemail-mcp-conn".to_string())
                .spawn(move || serve_connection(pipe, conn_shared))
                .is_err()
            {
                lock_shared(&shared).active_connections -= 1;
            }
        } else {
            pipe.disconnect();
        }
        // 为下一轮 accept 创建新管道实例；失败时记录启动错误并停止监听。
        if stop.load(std::sync::atomic::Ordering::SeqCst) {
            break;
        }
        if !recreate_next(&shared, &stop, &mut pending) {
            break;
        }
    }
    lock_shared(&shared).listening = false;
}

/// 为下一轮 accept 创建新管道实例；失败时记录启动错误。返回 `false`
/// 表示应退出循环。
fn recreate_next(
    shared: &SharedArc,
    stop: &StopArc,
    pending: &mut Option<win_pipe::PipeInstance>,
) -> bool {
    if stop.load(std::sync::atomic::Ordering::SeqCst) {
        return false;
    }
    let path = lock_shared(shared).path.clone();
    match win_pipe::PipeInstance::create(&path) {
        Ok(instance) => {
            *pending = Some(instance);
            true
        }
        Err(code) => {
            let mut inner = lock_shared(shared);
            inner.listening = false;
            inner.last_error = Some(pipe_start_error_message(code, &path));
            false
        }
    }
}

const MAX_ACTIVE_CONNECTIONS: u32 = 16;

/// 单连接生命周期：活跃连接计数守卫 + 逐行请求-响应。
struct ConnGuard {
    shared: SharedArc,
}

impl ConnGuard {
    fn new(shared: &SharedArc) -> Self {
        Self {
            shared: std::sync::Arc::clone(shared),
        }
    }
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        let mut inner = lock_shared(&self.shared);
        inner.active_connections = inner.active_connections.saturating_sub(1);
    }
}

fn serve_connection(pipe: win_pipe::PipeInstance, shared: SharedArc) {
    let _guard = ConnGuard::new(&shared);
    let mut reader = BufReader::new(&pipe.server);
    loop {
        let mut buf = Vec::new();
        let mut taken = reader.by_ref().take(MAX_LINE_BYTES);
        let n = match taken.read_until(b'\n', &mut buf) {
            Ok(n) => n,
            Err(_) => break,
        };
        if n == 0 {
            break;
        }
        let line = String::from_utf8_lossy(&buf);
        let line = line.trim_end_matches(['\n', '\r']);
        if line.trim().is_empty() {
            continue;
        }
        let oversized = n as u64 >= MAX_LINE_BYTES && !buf.ends_with(b"\n");
        let response = handle_line(line, &shared);
        if writeln_response(&pipe.server, &response).is_err() {
            break;
        }
        if oversized {
            break;
        }
    }
    pipe.disconnect();
}

fn writeln_response(mut file: &std::fs::File, body: &str) -> std::io::Result<()> {
    use std::io::Write;
    writeln!(file, "{body}")
}

/// 一行请求的完整处理：解析 → 现场授权 → 执行 → 组装响应。
fn handle_line(line: &str, shared: &SharedArc) -> String {
    let (id, method) = match parse_request_line(line) {
        Ok(parsed) => (parsed.id, parsed.method),
        Err(reject) => return error_response(Value::Null, &reject),
    };
    let (state, caps, data_dir) = {
        let inner = lock_shared(shared);
        (
            McpRuntimeState {
                enabled: inner.enabled,
                locked: inner.locked,
            },
            inner.caps,
            inner.data_dir.clone(),
        )
    };
    // 账号范围每次请求现场读取：账号增删 / 启停即时生效。
    let enabled_account_ids: Vec<u32> = config::load_accounts_in(&data_dir)
        .unwrap_or_default()
        .into_iter()
        .filter(|acc| acc.enabled)
        .map(|acc| acc.id)
        .collect();
    if let Err(reject) = authorize(state, caps, &method, &enabled_account_ids) {
        return error_response(id, &reject);
    }
    match execute(&method, &data_dir, &enabled_account_ids) {
        Ok(result) => json!({"id": id, "ok": true, "result": result}).to_string(),
        Err(message) => error_response(id, &McpReject::new(McpErrorCode::Internal, message)),
    }
}

fn error_response(id: Value, reject: &McpReject) -> String {
    json!({
        "id": id,
        "ok": false,
        "error": {"code": reject.code.as_str(), "message": reject.message},
    })
    .to_string()
}

// ---------------------------------------------------------------------------
// 执行：复用 MailRequest 处理路径所用的同一批缓存查询
// ---------------------------------------------------------------------------

fn open_store(data_dir: &std::path::Path) -> Result<CacheStore, String> {
    CacheStore::open_for_data_dir_read_only(data_dir)
        .map_err(|e| format!("打开本地邮件缓存失败：{e}"))
}

fn page_to_json(page: MailPage) -> Value {
    json!({
        "total": page.total,
        "offset": page.offset,
        "items": page.items,
    })
}

fn execute(
    method: &McpMethod,
    data_dir: &std::path::Path,
    enabled_account_ids: &[u32],
) -> Result<Value, String> {
    let store = open_store(data_dir)?;
    match method {
        McpMethod::ListInbox {
            account_id,
            offset,
            limit,
        } => {
            let unified: Vec<u32> = config::load_accounts_in(data_dir)
                .unwrap_or_default()
                .into_iter()
                .filter(|acc| acc.enabled && acc.in_unified)
                .map(|acc| acc.id)
                .collect();
            let ids = match account_id {
                Some(id) => vec![*id],
                None => unified,
            };
            let page = store.list_unified_inbox_for_accounts(
                &ids,
                "",
                QuickFilterSet::default(),
                MessageSort::default(),
                *offset,
                *limit,
            )?;
            Ok(page_to_json(page))
        }
        McpMethod::SearchMail {
            query,
            account_id,
            offset,
            limit,
        } => {
            let ids = match account_id {
                Some(id) => vec![*id],
                None => enabled_account_ids.to_vec(),
            };
            let page = store.search_all_folders(
                &ids,
                query,
                QuickFilterSet::default(),
                MessageSort::default(),
                *offset,
                *limit,
            )?;
            Ok(page_to_json(page))
        }
        McpMethod::GetMessage { message_id } => {
            // newest_first 与阅读器默认线程排序一致。
            match store.get_message_detail_ordered(*message_id, true)? {
                Some((detail, _uid, body_loaded)) => {
                    if !enabled_account_ids.contains(&detail.account_id) {
                        return Err(format!(
                            "邮件所属账号 {} 不在已启用账号范围内",
                            detail.account_id
                        ));
                    }
                    Ok(json!({"message": detail, "body_loaded": body_loaded}))
                }
                None => Err("未找到该邮件".to_string()),
            }
        }
        // 授权阶段已拒绝，此处仅作穷尽匹配兜底。
        McpMethod::CreateDraft | McpMethod::SetMessageFlags => Err("该能力暂未开放".to_string()),
    }
}

// ---------------------------------------------------------------------------
// Windows 命名管道 FFI（windows-sys，不引入额外依赖特性之外的 crate）
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod win_pipe {
    use std::fs::File;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, RawHandle};
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_PIPE_CONNECTED, GENERIC_READ, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, PIPE_ACCESS_DUPLEX,
    };
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
        PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
    };

    const BUFFER_BYTES: u32 = 64 * 1024;

    /// 一个管道服务实例（一次 accept 的服务端句柄）。
    pub(super) struct PipeInstance {
        pub(super) server: File,
    }

    impl PipeInstance {
        /// 以当前用户令牌的默认安全描述符创建实例（仅当前用户可连接）。
        pub(super) fn create(path: &str) -> Result<Self, u32> {
            let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
            let handle = unsafe {
                CreateNamedPipeW(
                    wide.as_ptr(),
                    PIPE_ACCESS_DUPLEX,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                    PIPE_UNLIMITED_INSTANCES,
                    BUFFER_BYTES,
                    BUFFER_BYTES,
                    0,
                    std::ptr::null(),
                )
            };
            if handle == INVALID_HANDLE_VALUE {
                return Err(unsafe { GetLastError() });
            }
            Ok(Self {
                server: unsafe { File::from_raw_handle(handle as RawHandle) },
            })
        }

        /// 阻塞等待客户端连接。`ERROR_PIPE_CONNECTED` 视为已连接竞态成功。
        pub(super) fn connect(&self) -> Result<(), u32> {
            let ok = unsafe {
                ConnectNamedPipe(self.server.as_raw_handle() as HANDLE, std::ptr::null_mut())
            };
            if ok != 0 {
                return Ok(());
            }
            let err = unsafe { GetLastError() };
            if err == ERROR_PIPE_CONNECTED {
                return Ok(());
            }
            Err(err)
        }

        /// 结束当前实例上的客户端会话。
        pub(super) fn disconnect(&self) {
            unsafe { DisconnectNamedPipe(self.server.as_raw_handle() as HANDLE) };
        }
    }

    // 句柄生命周期由 `File` 的 Drop 统一关闭，不重复实现 Drop。

    /// 本地空连接：用于唤醒阻塞中的 accept 以完成停止。
    pub(super) fn wake_pending_accept(path: &str) -> Result<(), u32> {
        let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(unsafe { GetLastError() });
        }
        unsafe { CloseHandle(handle) };
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// 单元测试：协议解析 × 能力开关 × 账号范围 × 锁屏 × 路径归一化与错误分类
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(read: bool, search: bool) -> McpCaps {
        McpCaps {
            read,
            search,
            draft: false,
            flags: false,
        }
    }

    fn list(account_id: Option<u32>) -> McpMethod {
        McpMethod::ListInbox {
            account_id,
            offset: 0,
            limit: DEFAULT_LIMIT,
        }
    }

    const UNLOCKED: McpRuntimeState = McpRuntimeState {
        enabled: true,
        locked: false,
    };

    #[test]
    fn parse_list_inbox_with_defaults() {
        let parsed =
            parse_request_line(r#"{"id": 7, "method": "list_inbox"}"#).expect("解析应成功");
        assert_eq!(parsed.id, json!(7));
        assert_eq!(
            parsed.method,
            McpMethod::ListInbox {
                account_id: None,
                offset: 0,
                limit: DEFAULT_LIMIT,
            }
        );
    }

    #[test]
    fn parse_list_inbox_full_params_and_limit_clamp() {
        let parsed = parse_request_line(
            r#"{"id": "a", "method": "list_inbox", "params": {"account_id": 2, "offset": 10, "limit": 5000}}"#,
        )
        .expect("解析应成功");
        assert_eq!(parsed.id, json!("a"));
        assert_eq!(
            parsed.method,
            McpMethod::ListInbox {
                account_id: Some(2),
                offset: 10,
                limit: MAX_LIMIT,
            }
        );
    }

    #[test]
    fn parse_invalid_json_is_bad_request() {
        let err = parse_request_line("{not json").expect_err("应拒绝非法 JSON");
        assert_eq!(err.code, McpErrorCode::BadRequest);
    }

    #[test]
    fn parse_non_object_is_bad_request() {
        let err = parse_request_line("[1, 2]").expect_err("应拒绝非对象请求");
        assert_eq!(err.code, McpErrorCode::BadRequest);
    }

    #[test]
    fn parse_unknown_method() {
        let err =
            parse_request_line(r#"{"id": 1, "method": "send_email"}"#).expect_err("应拒绝未知方法");
        assert_eq!(err.code, McpErrorCode::UnknownMethod);
    }

    #[test]
    fn parse_search_requires_query() {
        let err = parse_request_line(r#"{"id": 1, "method": "search_mail"}"#)
            .expect_err("search_mail 应要求 query");
        assert_eq!(err.code, McpErrorCode::BadRequest);
    }

    #[test]
    fn parse_get_message_requires_message_id() {
        let err = parse_request_line(r#"{"id": 1, "method": "get_message"}"#)
            .expect_err("get_message 应要求 message_id");
        assert_eq!(err.code, McpErrorCode::BadRequest);
        let parsed = parse_request_line(
            r#"{"id": null, "method": "get_message", "params": {"message_id": 42}}"#,
        )
        .expect("合法 message_id 应解析");
        assert_eq!(parsed.method, McpMethod::GetMessage { message_id: 42 });
    }

    #[test]
    fn parse_params_must_be_object() {
        let err = parse_request_line(r#"{"id": 1, "method": "list_inbox", "params": [1]}"#)
            .expect_err("params 数组应拒绝");
        assert_eq!(err.code, McpErrorCode::BadRequest);
    }

    #[test]
    fn authorize_rejects_when_not_enabled() {
        let state = McpRuntimeState {
            enabled: false,
            locked: false,
        };
        let err = authorize(state, caps(true, true), &list(None), &[1]).expect_err("未启用应拒绝");
        assert_eq!(err.code, McpErrorCode::NotEnabled);
    }

    #[test]
    fn authorize_locked_rejects_even_with_caps_on() {
        let state = McpRuntimeState {
            enabled: true,
            locked: true,
        };
        for method in [
            McpMethod::ListInbox {
                account_id: None,
                offset: 0,
                limit: 10,
            },
            McpMethod::SearchMail {
                query: "x".into(),
                account_id: None,
                offset: 0,
                limit: 10,
            },
            McpMethod::GetMessage { message_id: 3 },
        ] {
            let err =
                authorize(state, caps(true, true), &method, &[1]).expect_err("锁屏期间应拒绝");
            assert_eq!(err.code, McpErrorCode::AppLocked);
        }
    }

    #[test]
    fn authorize_capability_disabled_read_and_search() {
        let err = authorize(UNLOCKED, caps(false, true), &list(None), &[1])
            .expect_err("读信未授权应拒绝");
        assert_eq!(err.code, McpErrorCode::CapabilityDisabled);
        let search = McpMethod::SearchMail {
            query: "hello".into(),
            account_id: None,
            offset: 0,
            limit: 10,
        };
        let err =
            authorize(UNLOCKED, caps(true, false), &search, &[1]).expect_err("搜索未授权应拒绝");
        assert_eq!(err.code, McpErrorCode::CapabilityDisabled);
        // 各自开启后放行。
        authorize(UNLOCKED, caps(true, true), &list(None), &[1]).expect("读信授权应放行");
        authorize(UNLOCKED, caps(true, true), &search, &[1]).expect("搜索授权应放行");
    }

    #[test]
    fn authorize_account_scope() {
        // 缺省：全部启用账号放行。
        authorize(UNLOCKED, caps(true, true), &list(None), &[1, 2]).expect("缺省范围应放行");
        // 指定启用账号：放行。
        authorize(UNLOCKED, caps(true, true), &list(Some(2)), &[1, 2]).expect("启用账号应放行");
        // 指定未启用 / 不存在账号：拒绝。
        let err = authorize(UNLOCKED, caps(true, true), &list(Some(9)), &[1, 2])
            .expect_err("范围外账号应拒绝");
        assert_eq!(err.code, McpErrorCode::AccountOutOfScope);
    }

    #[test]
    fn authorize_draft_and_flags_not_implemented() {
        let open_caps = McpCaps {
            read: true,
            search: true,
            draft: true,
            flags: true,
        };
        let err =
            authorize(UNLOCKED, open_caps, &McpMethod::CreateDraft, &[1]).expect_err("草稿应拒绝");
        assert_eq!(err.code, McpErrorCode::NotImplemented);
        let err = authorize(UNLOCKED, open_caps, &McpMethod::SetMessageFlags, &[1])
            .expect_err("标记应拒绝");
        assert_eq!(err.code, McpErrorCode::NotImplemented);
    }

    #[test]
    fn normalize_pipe_path_variants() {
        assert_eq!(normalize_pipe_path(""), DEFAULT_PIPE_PATH);
        assert_eq!(normalize_pipe_path("   "), DEFAULT_PIPE_PATH);
        assert_eq!(
            normalize_pipe_path(r"\\.\pipe\kitemail-mcp"),
            r"\\.\pipe\kitemail-mcp"
        );
        assert_eq!(
            normalize_pipe_path("kitemail-mcp"),
            r"\\.\pipe\kitemail-mcp"
        );
        assert_eq!(normalize_pipe_path(r"\\.\pipe\"), DEFAULT_PIPE_PATH);
        assert_eq!(normalize_pipe_path(r"\\.\PIPE\custom"), r"\\.\PIPE\custom");
    }

    #[test]
    fn pipe_error_classification() {
        let msg = pipe_start_error_message(5, r"\\.\pipe\kitemail-mcp");
        assert!(msg.contains("占用") && msg.contains("权限不足"));
        let msg = pipe_start_error_message(87, "bad-path");
        assert!(msg.contains("格式无效"));
        let msg = pipe_start_error_message(9999, r"\\.\pipe\kitemail-mcp");
        assert!(msg.contains("9999"));
    }

    #[test]
    fn response_error_shape_matches_protocol() {
        let reject = McpReject::new(McpErrorCode::AppLocked, "应用已锁定");
        let body = error_response(json!(3), &reject);
        let v: Value = serde_json::from_str(&body).expect("错误响应应为 JSON");
        assert_eq!(v["id"], json!(3));
        assert_eq!(v["ok"], json!(false));
        assert_eq!(v["error"]["code"], json!("app_locked"));
    }

    /// 管道回环冒烟：启动服务 → 客户端连接 → 依次发送非法 JSON、读信列表、
    /// 搜索、暂未开放的草稿请求 → 校验响应 → 停止服务。
    #[cfg(windows)]
    #[test]
    fn pipe_loopback_smoke_list_inbox_and_error_paths() {
        use std::io::{BufRead, BufReader, Write};

        let dir = std::env::temp_dir().join(format!("kitemail-mcp-smoke-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("创建临时数据目录");
        // 初始化空缓存库，保证请求处理路径的只读连接可用。
        {
            let store = crate::cache::CacheStore::open_for_data_dir(&dir).expect("初始化缓存");
            drop(store);
        }
        let path = format!(r"\\.\pipe\kitemail-mcp-smoke-{}", std::process::id());
        let srv = McpServerHandle::start(
            dir.clone(),
            path.clone(),
            McpCaps {
                read: true,
                search: true,
                draft: false,
                flags: false,
            },
            false,
        )
        .expect("启动监听");
        assert!(srv.status().listening);

        let client = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .expect("连接命名管道");
        let mut reader = BufReader::new(&client);

        let send_and_read = |mut client: &std::fs::File,
                             reader: &mut BufReader<&std::fs::File>,
                             line: &str|
         -> Value {
            writeln!(client, "{line}").expect("写入请求");
            let mut response = String::new();
            reader.read_line(&mut response).expect("读取响应");
            serde_json::from_str(response.trim()).expect("响应应为 JSON")
        };

        // 1) 非法 JSON → bad_request（id 未知回传 null）。
        let bad = send_and_read(&client, &mut reader, "{not json");
        assert_eq!(bad["id"], Value::Null);
        assert_eq!(bad["ok"], json!(false));
        assert_eq!(bad["error"]["code"], json!("bad_request"));

        // 2) 读信列表（最小闭环能力一）→ 空收件箱成功响应。
        let list = send_and_read(
            &client,
            &mut reader,
            r#"{"id":2,"method":"list_inbox","params":{"limit":10}}"#,
        );
        assert_eq!(list["id"], json!(2));
        assert_eq!(list["ok"], json!(true), "list_inbox 应成功：{list}");
        assert_eq!(list["result"]["items"], json!([]));
        assert_eq!(list["result"]["total"], json!(0));

        // 3) 搜索（最小闭环能力二）→ 空结果成功响应。
        let search = send_and_read(
            &client,
            &mut reader,
            r#"{"id":3,"method":"search_mail","params":{"query":"hello"}}"#,
        );
        assert_eq!(search["id"], json!(3));
        assert_eq!(search["ok"], json!(true), "search_mail 应成功：{search}");
        assert_eq!(search["result"]["items"], json!([]));

        // 4) 暂未开放的草稿能力 → not_implemented。
        let draft = send_and_read(&client, &mut reader, r#"{"id":4,"method":"create_draft"}"#);
        assert_eq!(draft["ok"], json!(false));
        assert_eq!(draft["error"]["code"], json!("not_implemented"));

        drop(client);
        srv.shutdown();
        assert!(!srv.status().listening);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
