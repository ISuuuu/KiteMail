use super::actions::{
    expunge_selected_uid_set, quote_imap_mailbox, supports_imap_move, supports_targeted_expunge,
    uid_set,
};
use super::connect::{connect_imap, imap_timeout, verify_uid_validity};
use super::{TlsStream, IO_TIMEOUT};
use crate::config::AccountConfig;

/// 内部会话操作错误分类：区分可重建恢复的传输层断线、应保持会话并直接返回
/// 的协议拒绝（NO/BAD），以及必须立刻中止的 `UIDVALIDITY` 变更。
pub(super) enum SessionOpError {
    Transport(String),
    Protocol(String),
    UidValidityChanged,
}

impl SessionOpError {
    pub(super) fn into_string(self) -> String {
        match self {
            Self::Transport(m) | Self::Protocol(m) => m,
            Self::UidValidityChanged => "UIDVALIDITY_CHANGED".to_string(),
        }
    }
}

pub(super) fn classify_imap_error(op_name: &str, err: async_imap::error::Error) -> SessionOpError {
    let msg = format!("{op_name}失败: {err}");
    match err {
        async_imap::error::Error::Io(_)
        | async_imap::error::Error::ConnectionLost
        | async_imap::error::Error::Parse(_) => SessionOpError::Transport(msg),
        async_imap::error::Error::Bad(_)
        | async_imap::error::Error::No(_)
        | async_imap::error::Error::Validate(_)
        | async_imap::error::Error::Append
        | _ => SessionOpError::Protocol(msg),
    }
}

pub(super) async fn imap_session_timeout<F, T>(op_name: &str, fut: F) -> Result<T, SessionOpError>
where
    F: std::future::Future<Output = Result<T, async_imap::error::Error>>,
{
    match tokio::time::timeout(IO_TIMEOUT, fut).await {
        Ok(Ok(val)) => Ok(val),
        Ok(Err(e)) => Err(classify_imap_error(op_name, e)),
        Err(_) => Err(SessionOpError::Transport(format!("{op_name}超时"))),
    }
}

/// 持有单条已认证 IMAP 连接的当前 `SELECT` 邮箱与能力缓存。
struct SelectedImapState<T>
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + std::fmt::Debug,
{
    session: async_imap::Session<T>,
    selected_folder: Option<String>,
    selected_uid_validity: Option<u32>,
    caps: Option<(bool, bool)>,
}

impl<T> SelectedImapState<T>
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + std::fmt::Debug + Send,
{
    fn new(session: async_imap::Session<T>) -> Self {
        Self {
            session,
            selected_folder: None,
            selected_uid_validity: None,
            caps: None,
        }
    }

    async fn ensure_selected(
        &mut self,
        folder_path: &str,
        expected_uid_validity: Option<u32>,
    ) -> Result<(), SessionOpError> {
        if self.selected_folder.as_deref() == Some(folder_path) {
            if let Some(expected) = expected_uid_validity.filter(|&v| v != 0) {
                let remote = self.selected_uid_validity.unwrap_or(1);
                if remote != expected {
                    return Err(SessionOpError::UidValidityChanged);
                }
            }
            return Ok(());
        }
        // 切换邮箱前先清空旧选中状态，避免中途失败留下脏缓存。
        self.selected_folder = None;
        self.selected_uid_validity = None;
        let mailbox = imap_session_timeout(
            &format!("打开文件夹 {folder_path}"),
            self.session.select(folder_path),
        )
        .await?;
        let remote_validity = mailbox.uid_validity.unwrap_or(1);
        self.selected_folder = Some(folder_path.to_string());
        self.selected_uid_validity = Some(remote_validity);
        verify_uid_validity(&mailbox, expected_uid_validity)
            .map_err(|_| SessionOpError::UidValidityChanged)?;
        Ok(())
    }

    async fn ensure_capabilities(&mut self) -> Result<(bool, bool), SessionOpError> {
        if let Some(cached) = self.caps {
            return Ok(cached);
        }
        let caps = imap_session_timeout("读取 IMAP 能力", self.session.capabilities()).await?;
        let has_move = supports_imap_move(caps.iter().filter_map(|cap| match cap {
            async_imap::types::Capability::Atom(atom) => Some(atom.as_str()),
            _ => None,
        }));
        let has_targeted_expunge =
            supports_targeted_expunge(caps.iter().filter_map(|cap| match cap {
                async_imap::types::Capability::Atom(atom) => Some(atom.as_str()),
                _ => None,
            }));
        let pair = (has_move, has_targeted_expunge);
        self.caps = Some(pair);
        Ok(pair)
    }

    async fn store_flag_on_selected(
        &mut self,
        uid_set: &str,
        flag: &str,
        add: bool,
    ) -> Result<(), SessionOpError> {
        let op = if add {
            "+FLAGS.SILENT"
        } else {
            "-FLAGS.SILENT"
        };
        let cmd = format!("UID STORE {uid_set} {op} ({flag})");
        imap_session_timeout(
            &format!("同步邮件标记 {flag}"),
            self.session.run_command_and_check_ok(cmd),
        )
        .await
    }

    /// 执行移动第一阶段：支持 `MOVE` 时直接完成并返回 `Ok(true)`；否则仅执行 `UID COPY` 并返回
    /// `Ok(false)`，交由上层在独立可重连阶段完成 `STORE \Deleted` + `UID EXPUNGE`。
    async fn copy_or_move_uids_on_selected(
        &mut self,
        uid_set: &str,
        dest_folder: &str,
    ) -> Result<bool, SessionOpError> {
        if dest_folder.trim().is_empty() {
            return Err(SessionOpError::Protocol(
                "目标文件夹路径不能为空".to_string(),
            ));
        }
        let (has_move, has_targeted_expunge) = self.ensure_capabilities().await?;
        if has_move {
            imap_session_timeout(
                &format!("移动邮件到 {dest_folder}"),
                self.session.uid_mv(uid_set, dest_folder),
            )
            .await?;
            Ok(true)
        } else {
            if !has_targeted_expunge {
                return Err(SessionOpError::Protocol(
                    "服务器不支持 MOVE 或 UIDPLUS，无法安全移动邮件".to_string(),
                ));
            }
            let quoted_dest = quote_imap_mailbox(dest_folder).map_err(SessionOpError::Protocol)?;
            imap_session_timeout(
                &format!("复制邮件到 {dest_folder}"),
                self.session.uid_copy(uid_set, &quoted_dest),
            )
            .await?;
            Ok(false)
        }
    }

    async fn delete_uids_on_selected(&mut self, uid_set: &str) -> Result<(), SessionOpError> {
        let (_, has_targeted_expunge) = self.ensure_capabilities().await?;
        if !has_targeted_expunge {
            return Err(SessionOpError::Protocol(
                "服务器不支持按 UID 清除单封邮件，操作已取消".to_string(),
            ));
        }
        expunge_selected_uid_set(&mut self.session, uid_set).await
    }
}

pub(crate) type BoxedImapSessionFuture<'a, S> = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<async_imap::Session<S>, String>> + Send + 'a>,
>;

pub(crate) trait ImapSessionConnector {
    type Stream: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + std::fmt::Debug + Send;

    fn connect(&mut self) -> BoxedImapSessionFuture<'_, Self::Stream>;
}

struct AccountImapConnector {
    account: AccountConfig,
    password: String,
}

impl ImapSessionConnector for AccountImapConnector {
    type Stream = TlsStream;

    fn connect(&mut self) -> BoxedImapSessionFuture<'_, Self::Stream> {
        Box::pin(connect_imap(&self.account, &self.password))
    }
}

/// 支持断线单次安全重建、维持/切换当前 `SELECT` 邮箱的通用可复用会话内核。
pub(crate) struct ManagedImapSession<C: ImapSessionConnector> {
    connector: C,
    inner: Option<SelectedImapState<C::Stream>>,
}

impl<C: ImapSessionConnector> ManagedImapSession<C> {
    pub(crate) fn new(connector: C) -> Self {
        Self {
            connector,
            inner: None,
        }
    }

    pub(crate) fn is_connected(&self) -> bool {
        self.inner.is_some()
    }

    #[cfg(test)]
    pub(crate) fn selected_folder(&self) -> Option<&str> {
        self.inner
            .as_ref()
            .and_then(|s| s.selected_folder.as_deref())
    }

    #[cfg(test)]
    pub(crate) fn selected_uid_validity(&self) -> Option<u32> {
        self.inner.as_ref().and_then(|s| s.selected_uid_validity)
    }

    async fn ensure_connected(&mut self) -> Result<&mut SelectedImapState<C::Stream>, String> {
        if self.inner.is_none() {
            let session = self.connector.connect().await?;
            self.inner = Some(SelectedImapState::new(session));
        }
        Ok(self.inner.as_mut().expect("session just initialized"))
    }

    async fn execute_with_reconnect<P, F, R>(&mut self, params: &P, mut op: F) -> Result<R, String>
    where
        P: Sync + ?Sized,
        F: for<'a> FnMut(
            &'a mut SelectedImapState<C::Stream>,
            &'a P,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<R, SessionOpError>> + Send + 'a>,
        >,
    {
        let state = self.ensure_connected().await?;
        match op(state, params).await {
            Ok(val) => Ok(val),
            Err(SessionOpError::Transport(_)) => {
                // 传输层断线或超时：丢弃失效连接并安全重建一次，重选邮箱后重试。
                self.inner = None;
                let state = self.ensure_connected().await?;
                match op(state, params).await {
                    Ok(val) => Ok(val),
                    Err(SessionOpError::Transport(retry_err)) => {
                        self.inner = None;
                        Err(retry_err)
                    }
                    Err(other) => Err(other.into_string()),
                }
            }
            Err(other) => Err(other.into_string()),
        }
    }

    pub(crate) async fn set_flag(
        &mut self,
        folder_path: &str,
        uid: u32,
        flag: &str,
        add: bool,
        expected_uid_validity: Option<u32>,
    ) -> Result<(), String> {
        let uid_str = uid.to_string();
        let params = (
            folder_path,
            uid_str.as_str(),
            flag,
            add,
            expected_uid_validity,
        );
        self.execute_with_reconnect(
            &params,
            |state, &(folder, uid_s, fl, add_flag, validity)| {
                Box::pin(async move {
                    state.ensure_selected(folder, validity).await?;
                    state.store_flag_on_selected(uid_s, fl, add_flag).await
                })
            },
        )
        .await
    }

    pub(crate) async fn set_flags_batch(
        &mut self,
        folder_path: &str,
        uids: &[u32],
        flag: &str,
        add: bool,
        expected_uid_validity: Option<u32>,
    ) -> Result<(), String> {
        let valid_uids: Vec<u32> = uids.iter().copied().filter(|&u| u > 0).collect();
        if valid_uids.is_empty() {
            return Ok(());
        }
        for chunk in valid_uids.chunks(500) {
            let set = uid_set(chunk);
            let params = (folder_path, set.as_str(), flag, add, expected_uid_validity);
            self.execute_with_reconnect(
                &params,
                |state, &(folder, set_ref, fl, add_flag, validity)| {
                    Box::pin(async move {
                        state.ensure_selected(folder, validity).await?;
                        state.store_flag_on_selected(set_ref, fl, add_flag).await
                    })
                },
            )
            .await?;
        }
        Ok(())
    }

    async fn move_uids(
        &mut self,
        src_folder: &str,
        uid_set: &str,
        dest_folder: &str,
        expected_uid_validity: Option<u32>,
    ) -> Result<(), String> {
        let params = (src_folder, uid_set, dest_folder, expected_uid_validity);
        let moved_directly = self
            .execute_with_reconnect(&params, |state, &(src, set_ref, dest, validity)| {
                Box::pin(async move {
                    state.ensure_selected(src, validity).await?;
                    state.copy_or_move_uids_on_selected(set_ref, dest).await
                })
            })
            .await?;
        if !moved_directly {
            // `UID COPY` 已完成，后续 `STORE \Deleted` / `UID EXPUNGE` 断线重连时不得重复 `UID COPY`。
            let expunge_params = (src_folder, uid_set, expected_uid_validity);
            self.execute_with_reconnect(&expunge_params, |state, &(src, set_ref, validity)| {
                Box::pin(async move {
                    state.ensure_selected(src, validity).await?;
                    state.delete_uids_on_selected(set_ref).await
                })
            })
            .await?;
        }
        Ok(())
    }

    pub(crate) async fn move_message(
        &mut self,
        src_folder: &str,
        uid: u32,
        dest_folder: &str,
        expected_uid_validity: Option<u32>,
    ) -> Result<(), String> {
        if dest_folder.trim().is_empty() {
            return Err("目标文件夹路径不能为空".to_string());
        }
        let uid_str = uid.to_string();
        self.move_uids(
            src_folder,
            uid_str.as_str(),
            dest_folder,
            expected_uid_validity,
        )
        .await
    }

    pub(crate) async fn move_messages_batch(
        &mut self,
        src_folder: &str,
        uids: &[u32],
        dest_folder: &str,
        expected_uid_validity: Option<u32>,
    ) -> Result<(), String> {
        if dest_folder.trim().is_empty() {
            return Err("目标文件夹路径不能为空".to_string());
        }
        let valid_uids: Vec<u32> = uids.iter().copied().filter(|&u| u > 0).collect();
        if valid_uids.is_empty() {
            return Ok(());
        }
        for chunk in valid_uids.chunks(200) {
            let set = uid_set(chunk);
            self.move_uids(src_folder, set.as_str(), dest_folder, expected_uid_validity)
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn delete_message(
        &mut self,
        folder_path: &str,
        uid: u32,
        expected_uid_validity: Option<u32>,
    ) -> Result<(), String> {
        let uid_str = uid.to_string();
        let params = (folder_path, uid_str.as_str(), expected_uid_validity);
        self.execute_with_reconnect(&params, |state, &(folder, uid_s, validity)| {
            Box::pin(async move {
                state.ensure_selected(folder, validity).await?;
                state.delete_uids_on_selected(uid_s).await
            })
        })
        .await
    }

    pub(crate) async fn close(mut self) {
        if let Some(mut state) = self.inner.take() {
            let _ = imap_timeout("IMAP 登出", state.session.logout()).await;
        }
    }
}

/// 短生命周期可复用 IMAP 会话：在批量操作期间复用同一 TCP+TLS+LOGIN 连接，
/// 维持或按需切换当前 `SELECT` 邮箱并缓存服务器能力，遇断线安全重建，
/// 遇 `UIDVALIDITY` 异常立即报错中止。
pub struct ReusableImapSession {
    account: AccountConfig,
    password: String,
    managed: ManagedImapSession<AccountImapConnector>,
}

impl ReusableImapSession {
    /// 创建一个惰性连接的短生命周期可复用会话（首次操作时建立连接）。
    pub fn new(account: AccountConfig, password: String) -> Self {
        let connector = AccountImapConnector {
            account: account.clone(),
            password: password.clone(),
        };
        Self {
            account,
            password,
            managed: ManagedImapSession::new(connector),
        }
    }

    /// 校验当前会话凭据与连接目标是否仍与最新账号配置一致。
    pub fn matches_credentials(&self, account: &AccountConfig, password: &str) -> bool {
        self.account.id == account.id
            && self.account.imap_host == account.imap_host
            && self.account.imap_port == account.imap_port
            && self.account.imap_security == account.imap_security
            && self.account.imap_username == account.imap_username
            && self.account.email == account.email
            && self.password == password
    }

    /// 在 `folder_path` 上为单个 `uid` 增删标记（复用连接与已选邮箱）。
    pub async fn set_flag(
        &mut self,
        folder_path: &str,
        uid: u32,
        flag: &str,
        add: bool,
        expected_uid_validity: Option<u32>,
    ) -> Result<(), String> {
        self.managed
            .set_flag(folder_path, uid, flag, add, expected_uid_validity)
            .await
    }

    /// 在 `folder_path` 上批量增删一组 `uids` 的标记。
    pub async fn set_flags_batch(
        &mut self,
        folder_path: &str,
        uids: &[u32],
        flag: &str,
        add: bool,
        expected_uid_validity: Option<u32>,
    ) -> Result<(), String> {
        self.managed
            .set_flags_batch(folder_path, uids, flag, add, expected_uid_validity)
            .await
    }

    /// 将 `src_folder` 内的 `uid` 移到 `dest_folder`（复用连接、已选邮箱与能力缓存）。
    pub async fn move_message(
        &mut self,
        src_folder: &str,
        uid: u32,
        dest_folder: &str,
        expected_uid_validity: Option<u32>,
    ) -> Result<(), String> {
        self.managed
            .move_message(src_folder, uid, dest_folder, expected_uid_validity)
            .await
    }

    /// 将 `src_folder` 内的批量 `uids` 移到 `dest_folder`。
    pub async fn move_messages_batch(
        &mut self,
        src_folder: &str,
        uids: &[u32],
        dest_folder: &str,
        expected_uid_validity: Option<u32>,
    ) -> Result<(), String> {
        self.managed
            .move_messages_batch(src_folder, uids, dest_folder, expected_uid_validity)
            .await
    }

    /// 在无废纸篓时对 `folder_path` 中的 `uid` 执行安全定向清除（`\Deleted` + `UID EXPUNGE`）。
    pub async fn delete_message(
        &mut self,
        folder_path: &str,
        uid: u32,
        expected_uid_validity: Option<u32>,
    ) -> Result<(), String> {
        self.managed
            .delete_message(folder_path, uid, expected_uid_validity)
            .await
    }

    /// 底层 IMAP 连接当前是否仍处于活动状态。
    pub fn is_connected(&self) -> bool {
        self.managed.is_connected()
    }

    /// 显式登出并关闭底层会话。
    pub async fn close(self) {
        self.managed.close().await;
    }
}
