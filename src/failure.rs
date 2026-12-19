//! Failures the provider reports to MagicMtn.
//!
//! A credentialed host (protocol 4) replaces the message of a plain `ProviderError` with
//! "provider operation failed", so every failure goes out as a `ProviderFailure`: a message we
//! wrote, a stable reason and, where it helps, what to do. Nothing here ever carries the API key,
//! a response body or raw error text from a library.
use magicmtn_sdk::plugin::{ErrorCode, ProviderDiagnostics, ProviderError, ProviderFailure};
use std::collections::BTreeMap;

/// One failure, built field by field.
#[derive(Debug, Clone)]
pub struct Failure {
    code: ErrorCode,
    retryable: bool,
    message: String,
    reason: String,
    upstream_status: Option<u16>,
    retry_after_ms: Option<u64>,
    action: Option<String>,
    context: BTreeMap<String, String>,
}

impl Failure {
    pub fn new(code: ErrorCode, reason: &str, message: impl Into<String>) -> Self {
        Self {
            code,
            retryable: false,
            message: message.into(),
            reason: reason.into(),
            upstream_status: None,
            retry_after_ms: None,
            action: None,
            context: BTreeMap::new(),
        }
    }
    pub fn invalid(reason: &str, message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidRequest, reason, message)
    }
    pub fn upstream(reason: &str, message: impl Into<String>) -> Self {
        Self::new(ErrorCode::UpstreamUnavailable, reason, message)
    }
    pub fn unsupported(reason: &str, message: impl Into<String>) -> Self {
        Self::new(ErrorCode::UnsupportedOperation, reason, message)
    }
    pub fn retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }
    pub fn status(mut self, status: u16) -> Self {
        self.upstream_status = (100..=599).contains(&status).then_some(status);
        self
    }
    pub fn retry_after_secs(mut self, seconds: Option<u64>) -> Self {
        self.retry_after_ms = seconds.map(|s| s.min(604_800) * 1000);
        self
    }
    pub fn action(mut self, action: impl Into<String>) -> Self {
        self.action = Some(action.into());
        self
    }
    /// Adds a context entry when both parts are safe labels and text; anything else is dropped.
    pub fn context(mut self, key: &str, value: &str) -> Self {
        if self.context.len() < 16 && label(key) && text(value, 256) {
            self.context.insert(key.into(), value.into());
        }
        self
    }
    pub fn reason(&self) -> &str {
        &self.reason
    }
    pub fn code(&self) -> &ErrorCode {
        &self.code
    }
    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn into_provider_failure(self) -> ProviderFailure {
        let message = if text(&self.message, 2048) {
            self.message
        } else {
            "Capsulate provider operation failed".into()
        };
        let reason = if label(&self.reason) {
            self.reason
        } else {
            "capsulate_error".into()
        };
        ProviderFailure {
            error: ProviderError {
                code: self.code,
                retryable: self.retryable,
                message,
            },
            diagnostics: ProviderDiagnostics {
                reason,
                upstream_status: self.upstream_status,
                retry_after_ms: self.retry_after_ms,
                action: self.action.filter(|a| text(a, 1024)),
                context: self.context,
            },
        }
    }
}

impl From<Failure> for anyhow::Error {
    fn from(failure: Failure) -> Self {
        anyhow::Error::new(failure.into_provider_failure())
    }
}

/// The SDK's label rule for reasons and context keys.
pub fn label(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
}

/// The SDK's text rule for messages, actions and context values.
pub fn text(value: &str, limit: usize) -> bool {
    !value.is_empty() && value.len() <= limit && !value.chars().any(char::is_control)
}

/// The failure inside an error, when it is one of ours.
pub fn as_failure(error: &anyhow::Error) -> Option<&ProviderFailure> {
    error.downcast_ref::<ProviderFailure>()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_failure_passes_the_sdk_validation() {
        let failure = Failure::upstream("capsulate_no_capacity", "No capacity")
            .retryable(true)
            .status(503)
            .retry_after_secs(Some(5))
            .action("Try again shortly")
            .context("operation", "create")
            .context("bad key with spaces", "x")
            .context("code", "line\nbreak")
            .into_provider_failure();
        failure.validate().unwrap();
        assert_eq!(failure.diagnostics.context.len(), 1);
        assert_eq!(failure.diagnostics.retry_after_ms, Some(5000));

        let unsafe_text = Failure::invalid("not a label!", "two\nlines")
            .status(42)
            .into_provider_failure();
        unsafe_text.validate().unwrap();
        assert_eq!(unsafe_text.diagnostics.reason, "capsulate_error");
        assert_eq!(unsafe_text.diagnostics.upstream_status, None);
    }
}
