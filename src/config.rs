//! Connection settings: the API origin and which Capsulate template each MagicMtn image runs on.
//!
//! MagicMtn names an image (`image:<reference>` or `image:<reference>|<sandbox UUID>`). Capsulate
//! has no OCI import, so the connection maps each image reference to a Capsulate template: a stock
//! template such as `ubuntu-22.04-headless`, or a saved template with more software installed.
//! Commands run as MagicMtn's `sandbox` user in `/workspace`; on a template that lacks them, the
//! provider creates both when the capsule starts. MagicMtn's sandbox agent is needed only for
//! MagicMtn-managed coding sessions, so it is required only when a target asks for it.
use crate::failure::Failure;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

pub const PROVIDER: &str = "capsulate";
pub const CREDENTIAL_FIELD: &str = "CAPSULATE_API_KEY";
pub const DEFAULT_API_URL: &str = "https://api.capsulate.dev/api/v1";
pub const ENV_API_URL: &str = "MAGICMTN_CAPSULATE_API_URL";
pub const ENV_TEMPLATES: &str = "MAGICMTN_CAPSULATE_TEMPLATES";
pub const ENV_TEAM: &str = "MAGICMTN_CAPSULATE_TEAM_ID";
pub const OPTION_TEMPLATES: &str = "templates";
pub const OPTION_API_URL: &str = "api_url";
pub const MAX_TEMPLATES: usize = 64;

/// Where one MagicMtn image runs on Capsulate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Target {
    /// A golden template id or alias (`ubuntu`, `ubuntu-22.04-headless`). With `snapshotId`, the golden
    /// the saved template was made from.
    pub template_id: String,
    /// A saved template (`GET /me/templates`), launched with the template's software already installed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_id: Option<String>,
    /// The user commands run as. Empty runs them as the capsule's own exec user (root on a headless capsule).
    #[serde(default = "default_user")]
    pub user: String,
    /// The working directory of every command.
    #[serde(default = "default_workdir")]
    pub workdir: String,
    /// Create the user and the working directory on a new capsule when the template lacks them
    /// (MagicMtn's `sandbox` user gets uid and gid 10001). Needs the capsule's exec user to be root,
    /// as it is on a headless capsule.
    #[serde(default = "yes")]
    pub prepare: bool,
    /// Require MagicMtn's sandbox agent at `/usr/local/bin/magicmtn-sandbox-agent`, which only
    /// MagicMtn-managed coding sessions use.
    #[serde(default)]
    pub agent: bool,
}

fn default_user() -> String {
    "sandbox".into()
}
fn default_workdir() -> String {
    "/workspace".into()
}
fn yes() -> bool {
    true
}

/// A target as configured: a bare template id, or the full object.
#[derive(Deserialize)]
#[serde(untagged)]
enum TargetSpec {
    Template(String),
    Full(Target),
}

impl Target {
    pub fn golden(template_id: &str) -> Self {
        Self {
            template_id: template_id.into(),
            snapshot_id: None,
            user: default_user(),
            workdir: default_workdir(),
            prepare: true,
            agent: false,
        }
    }

    pub fn validate(&self) -> Result<(), Failure> {
        if !id_like(&self.template_id, 50) {
            return Err(bad_templates("templateId must be a Capsulate template id"));
        }
        if self.snapshot_id.as_deref().is_some_and(|s| !id_like(s, 80)) {
            return Err(bad_templates(
                "snapshotId must be a Capsulate saved template id",
            ));
        }
        if !valid_user(&self.user) {
            return Err(bad_templates("user must be a Linux user name, or empty"));
        }
        if !valid_workdir(&self.workdir) {
            return Err(bad_templates("workdir must be an absolute path"));
        }
        Ok(())
    }
}

/// Image reference to target.
pub type Templates = BTreeMap<String, Target>;

/// Parses the `templates` option or its stored form; both are a JSON object.
pub fn parse_templates(raw: &str) -> Result<Templates, Failure> {
    let specs: BTreeMap<String, TargetSpec> = serde_json::from_str(raw).map_err(|_| {
        bad_templates(
            "templates must be a JSON object mapping image references to Capsulate templates",
        )
    })?;
    if specs.len() > MAX_TEMPLATES {
        return Err(bad_templates("at most 64 templates"));
    }
    let mut templates = Templates::new();
    for (image, spec) in specs {
        if !valid_image(&image) {
            return Err(bad_templates(
                "an image reference in templates is not valid",
            ));
        }
        let target = match spec {
            TargetSpec::Template(id) => Target::golden(&id),
            TargetSpec::Full(target) => target,
        };
        target.validate()?;
        templates.insert(image, target);
    }
    Ok(templates)
}

pub fn store_templates(templates: &Templates) -> String {
    serde_json::to_string(templates).expect("templates serialize")
}

/// The API base URL. Credentials only go to https, or to plain http on a loopback host (tests).
pub fn parse_api_url(raw: &str) -> Result<Url, Failure> {
    let bad = || {
        Failure::invalid(
            "capsulate_bad_api_url",
            "api_url must be an https URL such as https://api.capsulate.dev/api/v1",
        )
    };
    let mut url = Url::parse(raw.trim()).map_err(|_| bad())?;
    let host = url.host_str().ok_or_else(bad)?.to_ascii_lowercase();
    let loopback = host == "localhost"
        || host
            .trim_matches(|c| c == '[' || c == ']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    if !(url.scheme() == "https" || (url.scheme() == "http" && loopback))
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(bad());
    }
    let path = url.path().trim_end_matches('/').to_owned();
    url.set_path(&path);
    Ok(url)
}

pub fn is_loopback(url: &Url) -> bool {
    url.scheme() == "http"
}

/// What MagicMtn asks for: an image reference and, usually, the UUID of its sandbox record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Requested<'a> {
    pub image: &'a str,
    pub sandbox: Option<Uuid>,
}

pub fn parse_requested(template: &str) -> Result<Requested<'_>, Failure> {
    let spec = template.strip_prefix("image:").ok_or_else(|| {
        Failure::invalid(
            "capsulate_bad_template",
            "Capsulate runs images: expected image:<reference> or image:<reference>|<sandbox UUID>",
        )
    })?;
    let (image, sandbox) = match spec.rsplit_once('|') {
        Some((image, id)) => {
            let id = Uuid::parse_str(id)
                .ok()
                .filter(|id| !id.is_nil())
                .ok_or_else(|| {
                    Failure::invalid("capsulate_bad_template", "invalid sandbox UUID")
                })?;
            (image, Some(id))
        }
        None => (spec, None),
    };
    if !valid_image(image) {
        return Err(Failure::invalid(
            "capsulate_bad_template",
            "invalid image reference",
        ));
    }
    Ok(Requested { image, sandbox })
}

pub fn valid_image(image: &str) -> bool {
    !image.is_empty()
        && image.len() <= 512
        && image
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/_.:@-".contains(&b))
}

/// A Capsulate id: a template, a saved template or a capsule.
pub fn id_like(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

pub fn valid_user(user: &str) -> bool {
    user.is_empty()
        || (user.len() <= 32
            && (user.as_bytes()[0].is_ascii_lowercase() || user.as_bytes()[0] == b'_')
            && user
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(&b)))
}

pub fn valid_workdir(path: &str) -> bool {
    path.starts_with('/')
        && path.len() <= 256
        && !path.chars().any(char::is_control)
        && !path.split('/').any(|part| part == "..")
}

fn bad_templates(message: &str) -> Failure {
    Failure::invalid("capsulate_bad_templates", message).action(
        "Set templates to a JSON object such as {\"<image reference>\": \"ubuntu-22.04-headless\"} or {\"<image reference>\": {\"templateId\": \"ubuntu-22.04-headless\", \"snapshotId\": \"snap-...\"}}",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templates_take_a_bare_id_or_a_full_target() {
        let image = format!("ghcr.io/usemagicmtn/canonical@sha256:{}", "a".repeat(64));
        let raw = format!(
            r#"{{"{image}":{{"templateId":"ubuntu-22.04-headless","snapshotId":"snap-0a1b","user":"","workdir":"/root","prepare":false,"agent":true}},"example.com/app:1":"ubuntu"}}"#
        );
        let templates = parse_templates(&raw).unwrap();
        // A bare id runs the stock template as MagicMtn's sandbox user, prepared at start, no agent.
        let stock = &templates["example.com/app:1"];
        assert_eq!(stock, &Target::golden("ubuntu"));
        assert_eq!(
            (stock.user.as_str(), stock.workdir.as_str()),
            ("sandbox", "/workspace")
        );
        assert!(stock.prepare && !stock.agent);
        let full = &templates[&image];
        assert_eq!(full.snapshot_id.as_deref(), Some("snap-0a1b"));
        assert_eq!(full.user, "");
        assert!(!full.prepare && full.agent);
        assert_eq!(
            parse_templates(&store_templates(&templates)).unwrap(),
            templates
        );
    }

    #[test]
    fn templates_refuse_what_cannot_be_launched() {
        for raw in [
            "[]",
            r#"{"a b":"ubuntu"}"#,
            r#"{"img":"bad id"}"#,
            r#"{"img":{"templateId":"ubuntu","user":"Root"}}"#,
            r#"{"img":{"templateId":"ubuntu","workdir":"relative"}}"#,
            r#"{"img":{"templateId":"ubuntu","workdir":"/a/../etc"}}"#,
            r#"{"img":{"templateId":"ubuntu","extra":1}}"#,
            r#"{"img":{"templateId":"ubuntu","snapshotId":"-x"}}"#,
        ] {
            assert!(parse_templates(raw).is_err(), "{raw}");
        }
    }

    #[test]
    fn requested_images_carry_an_optional_sandbox_uuid() {
        let id = "cee98b1a-b843-40f1-97d2-1bfc96c9c676";
        let with = format!("image:example.com/a@sha256:{}|{id}", "b".repeat(64));
        let parsed = parse_requested(&with).unwrap();
        assert_eq!(parsed.sandbox.unwrap().to_string(), id);
        assert!(parsed.image.ends_with(&"b".repeat(64)));
        assert_eq!(parse_requested("image:canonical").unwrap().sandbox, None);
        for bad in [
            "canonical",
            "image:",
            "image:a|not-a-uuid",
            "image:a|00000000-0000-0000-0000-000000000000",
            "image:a b",
        ] {
            assert!(parse_requested(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn credentials_never_go_over_plain_http_to_another_host() {
        assert_eq!(
            parse_api_url("https://api.capsulate.dev/api/v1/")
                .unwrap()
                .as_str(),
            "https://api.capsulate.dev/api/v1"
        );
        assert!(parse_api_url("http://127.0.0.1:8080/api/v1").is_ok());
        assert!(parse_api_url("http://localhost:1/api/v1").is_ok());
        for bad in [
            "http://api.capsulate.dev/api/v1",
            "https://user:pw@api.capsulate.dev",
            "https://api.capsulate.dev/api/v1?x=1",
            "ftp://api.capsulate.dev",
            "not a url",
        ] {
            assert!(parse_api_url(bad).is_err(), "{bad}");
        }
    }
}
