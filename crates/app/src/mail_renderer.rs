//! 邮件正文 Blitz 渲染（实验）的回退原因码、Toast 文案与结构化日志字段。
//!
//! 首期只服务主窗口单封 HTML 邮件：Blitz 无法渲染时切到现有 GPUI 简化正文，
//! 用固定的原因码同时决定 Toast 文案与运行日志 detail，保证提示与日志一一对应。
//! 本节只提供稳定 API，阅读器 / 主窗口的调用点在步骤 4 接线。

/// Blitz 正文回退 Toast 的操作键（同键合并，重复推送不会堆叠）。
pub(crate) const FALLBACK_TOAST_KEY: &str = "mail-renderer-fallback";

/// 日志字段里原引擎的固定取值。
const RENDERER_BLITZ: &str = "blitz";
/// 日志字段里回退后实际引擎的固定取值。
const RENDERER_GPUI: &str = "gpui";

/// 从 Blitz 切到 GPUI 简化正文的原因码。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BlitzFallbackReason {
    /// 超出 Blitz 的输入大小或像素预算。
    ResourceLimit,
    /// 渲染失败。
    RenderError,
}

impl BlitzFallbackReason {
    /// 日志固定原因码。
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::ResourceLimit => "resource_limit",
            Self::RenderError => "render_error",
        }
    }

    /// 固定 Toast 文案模板。
    pub(crate) fn toast_message(self) -> String {
        match self {
            Self::ResourceLimit => "这封邮件超出 Blitz 的渲染大小上限，已用简化阅读显示。",
            Self::RenderError => "Blitz 渲染这封邮件失败，已用简化阅读显示。",
        }
        .to_string()
    }
}

/// 一次回退的完整诊断：原因码与可确定的耗时（毫秒）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BlitzFallback {
    pub(crate) reason: BlitzFallbackReason,
    pub(crate) elapsed_ms: u64,
}

impl BlitzFallback {
    pub(crate) fn new(reason: BlitzFallbackReason, elapsed_ms: u64) -> Self {
        Self { reason, elapsed_ms }
    }

    /// 固定日志 detail：`from=blitz to=gpui reason=… elapsed_ms=…`。
    pub(crate) fn log_detail(&self) -> String {
        format!(
            "from={RENDERER_BLITZ} to={RENDERER_GPUI} reason={} elapsed_ms={}",
            self.reason.code(),
            self.elapsed_ms
        )
    }
}

/// 回退提示的正文标识：邮件标识 + 正文版本。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MailBodyKey {
    message_key: String,
    body_version: u64,
}

impl MailBodyKey {
    pub(crate) fn new(message_key: impl Into<String>, body_version: u64) -> Self {
        Self {
            message_key: message_key.into(),
            body_version,
        }
    }
}

/// 同一次打开中同一份正文只提示一次，避免重绘或晚到的结果重复弹 Toast。
#[derive(Default, Debug)]
pub(crate) struct FallbackNoticeDedup {
    notified: Option<MailBodyKey>,
}

impl FallbackNoticeDedup {
    /// 放行首条提示并记住该正文；同一份正文后续调用返回 false。
    pub(crate) fn allow(&mut self, key: &MailBodyKey) -> bool {
        if self.notified.as_ref() == Some(key) {
            return false;
        }
        self.notified = Some(key.clone());
        true
    }
}

/// 后台渲染结果是否已被更新的请求取代；为 true 时必须丢弃结果，不更新正文也不弹 Toast。
pub(crate) fn should_discard_result(current_request_id: u64, result_request_id: u64) -> bool {
    result_request_id != current_request_id
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toast_messages_follow_plan_table() {
        assert_eq!(
            BlitzFallbackReason::ResourceLimit.toast_message(),
            "这封邮件超出 Blitz 的渲染大小上限，已用简化阅读显示。"
        );
        assert_eq!(
            BlitzFallbackReason::RenderError.toast_message(),
            "Blitz 渲染这封邮件失败，已用简化阅读显示。"
        );
    }

    #[test]
    fn reason_codes_match_plan() {
        assert_eq!(BlitzFallbackReason::ResourceLimit.code(), "resource_limit");
        assert_eq!(BlitzFallbackReason::RenderError.code(), "render_error");
    }

    #[test]
    fn log_detail_uses_fixed_fields() {
        assert_eq!(
            BlitzFallback::new(BlitzFallbackReason::ResourceLimit, 800).log_detail(),
            "from=blitz to=gpui reason=resource_limit elapsed_ms=800"
        );
        assert_eq!(
            BlitzFallback::new(BlitzFallbackReason::RenderError, 3).log_detail(),
            "from=blitz to=gpui reason=render_error elapsed_ms=3"
        );
    }

    #[test]
    fn dedup_allows_same_body_only_once() {
        let mut dedup = FallbackNoticeDedup::default();
        let key = MailBodyKey::new("acct-1:uid-42", 7);

        assert!(dedup.allow(&key), "首次回退需要提示");
        assert!(!dedup.allow(&key), "同一份正文不应重复提示");

        assert!(
            dedup.allow(&MailBodyKey::new("acct-1:uid-42", 8)),
            "正文版本变化后重新提示"
        );
        assert!(
            dedup.allow(&MailBodyKey::new("acct-1:uid-43", 8)),
            "切换到另一封邮件后重新提示"
        );
    }

    #[test]
    fn stale_result_is_discarded() {
        assert!(should_discard_result(7, 6), "旧请求的结果必须丢弃");
        assert!(should_discard_result(7, 8), "非当前请求的结果也必须丢弃");
        assert!(!should_discard_result(7, 7), "当前请求的结果可以更新正文");
    }
}
