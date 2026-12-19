//! The few Capsulate API calls the provider makes (docs/api/openapi.yaml).
use crate::failure::Failure;
use reqwest::{header, Method, StatusCode, Url};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;
use zeroize::Zeroizing;

/// The largest answer read from the API. Exec answers carry the command's output twice at worst
/// (JSON escaping), and the provider caps output at 1 MiB per stream.
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Capsule {
    pub session_id: String,
    pub status: String,
    #[serde(default)]
    pub team_id: Option<String>,
    #[serde(default)]
    pub template_id: Option<String>,
    #[serde(default)]
    pub size: Option<String>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub expires_at: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Limits {
    pub team_id: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecAnswer {
    #[serde(default)]
    pub stdout: String,
    #[serde(default)]
    pub stderr: String,
    pub exit_code: i64,
    #[serde(default)]
    pub timed_out: bool,
}

/// What a launch call answered.
#[derive(Debug)]
pub enum Launch {
    Ready(Capsule),
    /// 202: still being created; ask again with the same key after this many seconds.
    Creating(u64),
}

/// An answer the API refused, or no answer at all.
#[derive(Debug, Clone)]
pub struct ApiError {
    /// 0 when the request got no HTTP answer.
    pub status: u16,
    pub code: Option<String>,
    pub retry_after: Option<u64>,
}

impl ApiError {
    fn network() -> Self {
        Self {
            status: 0,
            code: None,
            retry_after: None,
        }
    }
    /// The network or a gateway lost the answer; the request may or may not have run.
    pub fn dropped(&self) -> bool {
        self.status == 0 || matches!(self.status, 502 | 504 | 520..=524)
    }

    /// The failure to report for this error during `operation`.
    pub fn failure(&self, operation: &str) -> Failure {
        let failure = match (self.status, self.code.as_deref()) {
            (0, _) => Failure::upstream(
                "capsulate_unreachable",
                format!("Capsulate did not answer the {operation} request"),
            ),
            (401, _) => Failure::invalid("capsulate_unauthorized", "Capsulate did not accept the API key")
                .action("Create an API key in the Capsulate dashboard (Settings, API & Keys) and configure the provider again"),
            (402, _) => Failure::invalid(
                "capsulate_insufficient_credits",
                "The Capsulate team has no credits left",
            )
            .action("Add credits to the Capsulate team, then try again"),
            (403, Some("team_on_hold")) => Failure::invalid(
                "capsulate_team_on_hold",
                "The Capsulate team is on hold",
            )
            .action("Contact Capsulate support"),
            (403, _) => Failure::invalid(
                "capsulate_forbidden",
                format!("Capsulate refused the {operation} request for this team or API key"),
            )
            .action("Check the API key's scopes (capsule:create, capsule:read, capsule:exec, capsule:destroy) and the team's limits (GET /limits)"),
            (404, _) => Failure::invalid(
                "capsulate_not_found",
                format!("Capsulate found nothing to {operation}"),
            ),
            (422, _) => Failure::invalid(
                "capsulate_idempotency_conflict",
                "Capsulate already launched a different capsule for this MagicMtn sandbox",
            ),
            (429, _) => Failure::upstream("capsulate_rate_limited", "Capsulate is rate limiting this API key")
                .retryable(true),
            (503, Some("no_capacity")) => Failure::upstream(
                "capsulate_no_capacity",
                "Capsulate has no capacity for this size right now",
            )
            .retryable(true)
            .action("Try again shortly, or choose a smaller computer"),
            (503, _) => Failure::upstream(
                "capsulate_unavailable",
                "Capsulate is unavailable right now",
            )
            .retryable(true),
            (400..=499, _) => Failure::invalid(
                "capsulate_bad_request",
                format!("Capsulate refused the {operation} request"),
            ),
            _ => Failure::upstream(
                "capsulate_server_error",
                format!("Capsulate failed the {operation} request"),
            ),
        };
        let mut failure = failure
            .context("operation", operation)
            .retry_after_secs(self.retry_after);
        if self.status != 0 {
            failure = failure.status(self.status);
        }
        if let Some(code) = &self.code {
            failure = failure.context("code", code);
        }
        failure
    }
}

pub struct Client {
    base: Url,
    http: reqwest::Client,
    key: Zeroizing<String>,
}

impl Client {
    pub fn new(base: Url, key: &str) -> Result<Self, Failure> {
        let key = key.trim();
        if key.is_empty() || key.len() > 512 || key.bytes().any(|b| !b.is_ascii_graphic()) {
            return Err(Failure::invalid(
                "capsulate_bad_api_key",
                "CAPSULATE_API_KEY must be a Capsulate API key",
            ));
        }
        let mut builder = reqwest::Client::builder()
            .user_agent(concat!(
                "magicmtn-provider-capsulate/",
                env!("CARGO_PKG_VERSION")
            ))
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10));
        if base.scheme() == "http" {
            // Plain http is only allowed to a loopback test server; never through a proxy.
            builder = builder.no_proxy();
        }
        let http = builder.build().map_err(|_| {
            Failure::new(
                magicmtn_sdk::plugin::ErrorCode::Internal,
                "capsulate_client",
                "could not start the HTTP client",
            )
        })?;
        Ok(Self {
            base,
            http,
            key: Zeroizing::new(key.to_owned()),
        })
    }

    fn url(&self, segments: &[&str]) -> Url {
        let mut url = self.base.clone();
        {
            let mut path = url.path_segments_mut().expect("base URL has a path");
            path.pop_if_empty();
            for segment in segments {
                path.push(segment);
            }
        }
        url
    }

    async fn call(
        &self,
        method: Method,
        url: Url,
        body: Option<&Value>,
        idempotency_key: Option<&str>,
        timeout: Duration,
    ) -> Result<(StatusCode, Value), ApiError> {
        let mut auth = header::HeaderValue::from_str(&format!("Bearer {}", self.key.as_str()))
            .map_err(|_| ApiError::network())?;
        auth.set_sensitive(true);
        let mut request = self
            .http
            .request(method, url)
            .header(header::AUTHORIZATION, auth)
            .header(header::ACCEPT, "application/json")
            .timeout(timeout);
        if let Some(key) = idempotency_key {
            request = request.header("Idempotency-Key", key);
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        let mut response = request.send().await.map_err(|_| ApiError::network())?;
        let status = response.status();
        let retry_after = response
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok());
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| ApiError::network())? {
            if bytes.len() + chunk.len() > MAX_BODY_BYTES {
                return Err(ApiError {
                    status: status.as_u16(),
                    code: Some("response_too_large".into()),
                    retry_after,
                });
            }
            bytes.extend_from_slice(&chunk);
        }
        let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        if status.is_success() {
            return Ok((status, value));
        }
        let code = value
            .get("code")
            .and_then(Value::as_str)
            .filter(|c| crate::failure::label(c))
            .map(str::to_owned);
        Err(ApiError {
            status: status.as_u16(),
            code,
            retry_after: retry_after.or_else(|| value.get("retryAfterSec").and_then(Value::as_u64)),
        })
    }

    /// `GET /limits`: the team the key belongs to (needs `capsule:read`).
    pub async fn limits(&self) -> Result<Limits, ApiError> {
        let (_, value) = self
            .call(
                Method::GET,
                self.url(&["limits"]),
                None,
                None,
                Duration::from_secs(20),
            )
            .await?;
        serde_json::from_value(value).map_err(|_| bad_answer())
    }

    /// `POST /sessions` with an idempotency key: the same key gets the same capsule.
    pub async fn launch(
        &self,
        body: &Value,
        key: &str,
        timeout: Duration,
    ) -> Result<Launch, ApiError> {
        let (status, value) = self
            .call(
                Method::POST,
                self.url(&["sessions"]),
                Some(body),
                Some(key),
                timeout,
            )
            .await?;
        if status == StatusCode::ACCEPTED
            || value.get("sessionId").is_none() && value["status"] == "CREATING"
        {
            let wait = value
                .get("retryAfterSec")
                .and_then(Value::as_u64)
                .unwrap_or(5);
            return Ok(Launch::Creating(wait.clamp(1, 10)));
        }
        serde_json::from_value(value)
            .map(Launch::Ready)
            .map_err(|_| bad_answer())
    }

    /// `GET /sessions/{id}`; `None` when Capsulate has no such capsule.
    pub async fn capsule(&self, id: &str) -> Result<Option<Capsule>, ApiError> {
        match self
            .call(
                Method::GET,
                self.url(&["sessions", id]),
                None,
                None,
                Duration::from_secs(20),
            )
            .await
        {
            Ok((_, value)) => serde_json::from_value(value)
                .map(Some)
                .map_err(|_| bad_answer()),
            Err(error) if error.status == 404 => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// `DELETE /sessions/{id}`; a capsule that is already gone is a success.
    pub async fn destroy(&self, id: &str) -> Result<(), ApiError> {
        match self
            .call(
                Method::DELETE,
                self.url(&["sessions", id]),
                None,
                None,
                Duration::from_secs(60),
            )
            .await
        {
            Ok(_) => Ok(()),
            Err(error) if matches!(error.status, 404 | 410) => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// `POST /sessions/{id}/exec`. Never repeated: a command may change the capsule.
    pub async fn exec(
        &self,
        id: &str,
        cmd: &[String],
        timeout_sec: u64,
    ) -> Result<ExecAnswer, ApiError> {
        let body = json!({"sessionId": id, "cmd": cmd, "timeoutSec": timeout_sec});
        let (_, value) = self
            .call(
                Method::POST,
                self.url(&["sessions", id, "exec"]),
                Some(&body),
                None,
                Duration::from_secs(timeout_sec + 20),
            )
            .await?;
        serde_json::from_value(value).map_err(|_| bad_answer())
    }
}

fn bad_answer() -> ApiError {
    ApiError {
        status: 200,
        code: Some("unexpected_answer".into()),
        retry_after: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_built_from_escaped_segments() {
        let client = Client::new(
            Url::parse("https://api.capsulate.dev/api/v1").unwrap(),
            "cap_live_x",
        )
        .unwrap();
        assert_eq!(
            client.url(&["sessions", "sess-a/../b", "exec"]).as_str(),
            "https://api.capsulate.dev/api/v1/sessions/sess-a%2F..%2Fb/exec"
        );
        assert!(Client::new(Url::parse("https://a.b").unwrap(), " ").is_err());
        assert!(Client::new(Url::parse("https://a.b").unwrap(), "two words").is_err());
    }

    #[test]
    fn failures_name_the_cause_without_the_body() {
        let no_capacity = ApiError {
            status: 503,
            code: Some("no_capacity".into()),
            retry_after: Some(7),
        }
        .failure("create")
        .into_provider_failure();
        no_capacity.validate().unwrap();
        assert!(no_capacity.error.retryable);
        assert_eq!(no_capacity.diagnostics.reason, "capsulate_no_capacity");
        assert_eq!(no_capacity.diagnostics.retry_after_ms, Some(7000));
        let unreachable = ApiError::network().failure("exec").into_provider_failure();
        assert_eq!(unreachable.diagnostics.upstream_status, None);
        assert!(!unreachable.error.retryable);
        assert!(ApiError::network().dropped());
    }
}
