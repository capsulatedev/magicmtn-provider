//! Capsulate provider for MagicMtn.
//!
//! MagicMtn starts this executable and speaks its provider protocol over stdin and stdout. Each
//! MagicMtn computer is one headless Capsulate capsule: a KVM virtual machine launched through the
//! public API with the team's API key.
//!
//! | MagicMtn operation | Capsulate API |
//! |---|---|
//! | `sandbox_create`, `computer_create` | `POST /sessions` with an `Idempotency-Key` (the MagicMtn sandbox UUID), `lifetimeMinutes` and `egress`, then one check exec |
//! | `sandbox_status` | `GET /sessions/{id}` (404 is missing) |
//! | `sandbox_exec`, `sandbox_exec_bounded` | `POST /sessions/{id}/exec` through a bounded wrapper |
//! | `sandbox_terminate` | `DELETE /sessions/{id}` (404 is success) |
//! | `provider_configure`, account verification | `GET /limits` (the key's team) |
pub mod api;
pub mod config;
pub mod failure;
pub mod guest;

use crate::api::{Capsule, Client, Launch};
use crate::config::{Target, Templates};
use crate::failure::Failure;
use anyhow::Result;
use magicmtn_sdk::computer::{ComputerAllocation, ComputerOffering, EgressPolicy, OperatingSystem};
use magicmtn_sdk::plugin::{Capabilities, CredentialValues, Operation, SandboxOperation, Value};
use magicmtn_sdk::provider_setup::{
    ConfigurationOption, ConfiguredConnection, ProviderSetup, SetupSpec,
};
use magicmtn_sdk::{
    BoxFuture, ExecResult, ProviderSandbox, SandboxBackend, SandboxState, ScpDirection,
};
use serde_json::{json, Map};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// MagicMtn waits 120 s for a create; the provider answers before that, cleaning up what it made.
const CREATE_BUDGET: Duration = Duration::from_secs(105);
/// How long a new computer's memory may take to reach its size (warm pool balloon).
const MEMORY_SETTLE: Duration = Duration::from_secs(15);
/// The size of a sandbox created without a computer allocation.
const DEFAULT_SIZE: &str = "1c2g";
/// A sandbox created without a lifetime ends after an hour, as Modal's do.
const DEFAULT_TTL_SECONDS: u32 = 3600;
/// Capsulate's own limit on `lifetimeMinutes` (30 days).
const MAX_LIFETIME_MINUTES: u64 = 43_200;
/// One exec call stays well inside the API edge's two minute limit for a request.
const MAX_EXEC_MS: u64 = 85_000;
const MAX_OUTPUT_BYTES: usize = 1024 * 1024;
/// What `sandbox_exec` uses, as MagicMtn's E2B provider does.
const EXEC_TIMEOUT_MS: u64 = 30_000;
const EXEC_OUTPUT_BYTES: usize = 16_384;

/// The template behind an image cannot run MagicMtn's commands.
fn not_prepared(what: &str, action: &str) -> anyhow::Error {
    Failure::invalid(
        "capsulate_template_not_prepared",
        format!("the Capsulate template for this image {what}"),
    )
    .action(action)
    .into()
}

const PREPARE_ACTION: &str = "Use a template whose commands run as root (every headless template does) so the provider can create the user and working directory, or save a template that has them";
const AGENT_ACTION: &str = "Install MagicMtn's sandbox runtime at /usr/local/bin/magicmtn-sandbox-agent in a saved template, or set agent to false for this image";

/// The root disk of every capsule size: a capsule's disk is a copy of its template's, whatever its
/// size, and a headless capsule's root file system is about 39 GiB (measured on production,
/// 2026-12-17). The create check allows 10 percent below it.
pub const ROOT_DISK_GIB: u32 = 39;

/// The sizes MagicMtn may pick. The create check refuses a capsule whose shape is smaller than
/// advertised, so a wrong number fails loudly instead of lying.
pub fn computer_offerings() -> Vec<ComputerOffering> {
    [
        ("1c2g", 1, 2048, ROOT_DISK_GIB),
        ("2c4g", 2, 4096, ROOT_DISK_GIB),
        ("4c8g", 4, 8192, ROOT_DISK_GIB),
    ]
    .into_iter()
    .map(|(size, vcpu, ram_mib, disk)| ComputerOffering {
        id: format!("capsulate-{size}"),
        os: OperatingSystem::Linux,
        ram_mib,
        vcpu,
        min_disk_gib: disk,
        max_disk_gib: disk,
    })
    .collect()
}

pub fn capabilities() -> Capabilities {
    let mut capabilities = Capabilities::sandbox(vec![
        SandboxOperation::Create,
        SandboxOperation::Status,
        SandboxOperation::Terminate,
        SandboxOperation::Exec,
        SandboxOperation::ExecBounded,
    ])
    .with_egress();
    capabilities.computer_offerings = computer_offerings();
    capabilities
}

pub fn setup_spec() -> SetupSpec {
    SetupSpec {
        options: [
            (
                config::OPTION_TEMPLATES,
                "JSON object mapping MagicMtn image references to Capsulate templates (a template id, or {\"templateId\", \"snapshotId\", \"user\", \"workdir\", \"prepare\", \"agent\"})",
                None,
            ),
            (
                config::OPTION_API_URL,
                "Capsulate API base URL",
                Some(config::DEFAULT_API_URL),
            ),
        ]
        .into_iter()
        .map(|(key, description, default)| {
            (
                key.to_owned(),
                ConfigurationOption {
                    description: description.into(),
                    default: default.map(str::to_owned),
                },
            )
        })
        .collect(),
    }
}

pub struct CapsulateProvider {
    client: Client,
    key: zeroize::Zeroizing<String>,
    templates: Templates,
    team: Option<String>,
}

impl CapsulateProvider {
    /// Builds the provider from the credential MagicMtn sent and the connection settings it put in
    /// the environment. A first `provider_configure` runs before any settings exist.
    pub fn from_env(credential: &CredentialValues) -> Result<Self> {
        let key = credential.0.get(config::CREDENTIAL_FIELD).ok_or_else(|| {
            Failure::invalid("capsulate_bad_api_key", "CAPSULATE_API_KEY is missing")
        })?;
        let base = config::parse_api_url(
            &std::env::var(config::ENV_API_URL).unwrap_or_else(|_| config::DEFAULT_API_URL.into()),
        )?;
        let templates = match std::env::var(config::ENV_TEMPLATES) {
            Ok(raw) => config::parse_templates(&raw)?,
            Err(_) => Templates::new(),
        };
        let team = std::env::var(config::ENV_TEAM)
            .ok()
            .filter(|t| config::id_like(t, 64));
        Ok(Self {
            client: Client::new(base, key)?,
            key: zeroize::Zeroizing::new(key.clone()),
            templates,
            team,
        })
    }

    pub fn new(
        base: reqwest::Url,
        key: &str,
        templates: Templates,
        team: Option<String>,
    ) -> Result<Self> {
        Ok(Self {
            client: Client::new(base, key)?,
            key: zeroize::Zeroizing::new(key.to_owned()),
            templates,
            team,
        })
    }

    async fn create_capsule(
        &self,
        template: &str,
        ttl_seconds: u32,
        allocation: Option<&ComputerAllocation>,
        egress: &EgressPolicy,
    ) -> Result<ProviderSandbox> {
        let started = Instant::now();
        // Refuse what cannot be enforced before anything is launched.
        let egress =
            match egress {
                EgressPolicy::Unrestricted => None,
                EgressPolicy::Restricted(destinations) if destinations.is_empty() => {
                    Some(json!({"allow": []}))
                }
                EgressPolicy::Restricted(_) => return Err(Failure::invalid(
                    "capsulate_egress_unsupported",
                    "Capsulate cannot enforce allowlists of exact TLS destinations (host and port)",
                )
                .action("Use an unrestricted policy or a restricted policy with no destinations")
                .into()),
            };
        if ttl_seconds == 0 {
            return Err(
                Failure::invalid("capsulate_bad_ttl", "sandbox TTL must be positive").into(),
            );
        }
        let minutes = u64::from(ttl_seconds).div_ceil(60);
        if minutes > MAX_LIFETIME_MINUTES {
            return Err(Failure::invalid(
                "capsulate_bad_ttl",
                "Capsulate capsules live at most 30 days",
            )
            .into());
        }
        let (size, offering) = match allocation {
            Some(allocation) => {
                let offering = computer_offerings()
                    .into_iter()
                    .find(|o| o.supports(allocation))
                    .ok_or_else(|| {
                        Failure::invalid(
                            "capsulate_bad_allocation",
                            "unsupported Capsulate computer allocation",
                        )
                    })?;
                let size = offering.id.trim_start_matches("capsulate-").to_owned();
                (size, Some(offering))
            }
            None => (DEFAULT_SIZE.to_owned(), None),
        };
        let requested = config::parse_requested(template)?;
        let target = self.templates.get(requested.image).ok_or_else(|| {
            Failure::invalid(
                "capsulate_unmapped_image",
                "this image is not mapped to a Capsulate template",
            )
            .action(
                "Add the image reference to the provider's templates option and configure it again",
            )
        })?;
        let idempotency_key = format!(
            "magicmtn-{}",
            requested.sandbox.unwrap_or_else(uuid::Uuid::new_v4)
        );
        let mut body = json!({
            "templateId": target.template_id,
            "size": size,
            "lifetimeMinutes": minutes,
            "waitFor": "exec",
        });
        if let Some(snapshot) = &target.snapshot_id {
            body["snapshotId"] = json!(snapshot);
        }
        if let Some(egress) = egress {
            body["egress"] = egress;
        }
        let capsule = self.launch(&body, &idempotency_key, started).await?;
        // From here on a capsule exists: any failure removes it, since MagicMtn does not replay a create.
        match self
            .finish_create(&capsule, target, offering.as_ref(), started)
            .await
        {
            Ok(capsule) => Ok(sandbox_record(
                &capsule,
                requested.image,
                requested.sandbox,
                target,
                &size,
            )),
            Err(error) => {
                let _ = self.client.destroy(&capsule.session_id).await;
                Err(error)
            }
        }
    }

    async fn launch(
        &self,
        body: &serde_json::Value,
        key: &str,
        started: Instant,
    ) -> Result<Capsule> {
        let mut dropped = 0;
        loop {
            let left = CREATE_BUDGET.saturating_sub(started.elapsed());
            if left < Duration::from_secs(2) {
                return Err(Failure::upstream(
                    "capsulate_create_timeout",
                    "Capsulate was still creating the capsule when MagicMtn's create time ran out",
                )
                .action("The capsule ends at its lifetime; list the team's capsules in the Capsulate dashboard to remove it sooner")
                .into());
            }
            match self
                .client
                .launch(body, key, left.min(Duration::from_secs(90)))
                .await
            {
                Ok(Launch::Ready(capsule)) => return Ok(capsule),
                Ok(Launch::Creating(wait)) => {
                    dropped = 0;
                    tokio::time::sleep(Duration::from_secs(wait).min(left)).await;
                }
                // The same key gets the same capsule, so a launch the network dropped is safe to send again.
                Err(error) if error.dropped() && dropped < 3 => {
                    dropped += 1;
                    tokio::time::sleep(Duration::from_secs(2 * dropped)).await;
                }
                Err(error) => return Err(error.failure("create").into()),
            }
        }
    }

    async fn finish_create(
        &self,
        capsule: &Capsule,
        target: &Target,
        offering: Option<&ComputerOffering>,
        started: Instant,
    ) -> Result<Capsule> {
        if !config::id_like(&capsule.session_id, 128) {
            return Err(Failure::upstream(
                "capsulate_bad_answer",
                "Capsulate answered with an invalid capsule id",
            )
            .into());
        }
        if let (Some(team), Some(owner)) = (&self.team, &capsule.team_id) {
            if team != owner {
                return Err(Failure::invalid(
                    "capsulate_team_changed",
                    "the API key launched the capsule in another Capsulate team than the configured one",
                )
                .into());
            }
        }
        let mut capsule = capsule.clone();
        // waitFor exec answers once commands work; a capsule still starting is asked again.
        while matches!(capsule.status.as_str(), "PENDING" | "PROVISIONING") {
            if started.elapsed() > CREATE_BUDGET {
                return Err(Failure::upstream(
                    "capsulate_create_timeout",
                    "the capsule did not become ready in time",
                )
                .into());
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
            capsule = self
                .client
                .capsule(&capsule.session_id)
                .await
                .map_err(|e| e.failure("create"))?
                .ok_or_else(|| {
                    Failure::upstream("capsulate_capsule_lost", "the new capsule disappeared")
                })?;
        }
        if capsule.status != "ACTIVE" {
            return Err(Failure::upstream(
                "capsulate_capsule_failed",
                "the new capsule did not start",
            )
            .context("status", &capsule.status)
            .into());
        }
        self.check_capsule(&capsule.session_id, target, offering, started)
            .await?;
        Ok(capsule)
    }

    /// Checks the capsule against MagicMtn's sandbox rules and, for a computer, its shape.
    async fn check_capsule(
        &self,
        id: &str,
        target: &Target,
        offering: Option<&ComputerOffering>,
        started: Instant,
    ) -> Result<()> {
        let mut probe = self.probe(id, target).await?;
        if !probe.user {
            return Err(not_prepared("has no such user", PREPARE_ACTION));
        }
        if !probe.workdir {
            return Err(not_prepared(
                "has no writable working directory",
                PREPARE_ACTION,
            ));
        }
        if target.agent && !probe.agent {
            return Err(not_prepared("has no MagicMtn sandbox agent", AGENT_ACTION));
        }
        let Some(offering) = offering else {
            return Ok(());
        };
        let ram_ok =
            |probe: &guest::Probe| probe.mem_kib * 100 >= u64::from(offering.ram_mib) * 1024 * 85;
        let disk_ok = probe.disk_bytes * 10 >= u64::from(offering.min_disk_gib) * (1 << 30) * 9;
        // A capsule taken from the warm pool is ballooned up to its size after it is handed
        // out, so its memory can lag for a few seconds; only memory is given time to settle.
        let settling = Instant::now();
        while probe.vcpu == offering.vcpu
            && disk_ok
            && !ram_ok(&probe)
            && settling.elapsed() < MEMORY_SETTLE
            && started.elapsed() < CREATE_BUDGET
        {
            tokio::time::sleep(Duration::from_secs(1)).await;
            probe = self.probe(id, target).await?;
        }
        if probe.vcpu != offering.vcpu || !ram_ok(&probe) || !disk_ok {
            return Err(Failure::upstream(
                "capsulate_shape_mismatch",
                "the capsule does not match the advertised computer offering",
            )
            .context("offering", &offering.id)
            .context("vcpu", &probe.vcpu.to_string())
            .context("mem_kib", &probe.mem_kib.to_string())
            .context("disk_bytes", &probe.disk_bytes.to_string())
            .into());
        }
        Ok(())
    }

    /// One exec that reads what MagicMtn needs from the guest.
    async fn probe(&self, id: &str, target: &Target) -> Result<guest::Probe> {
        let answer = self
            .client
            .exec(
                id,
                &guest::probe_argv(&target.user, &target.workdir, target.prepare),
                30,
            )
            .await
            .map_err(|e| e.failure("create"))?;
        if answer.exit_code == 127 {
            return Err(not_prepared(
                "has no python3",
                "Use a template with Python 3 on the PATH (every Capsulate Linux template has it)",
            ));
        }
        match (answer.exit_code, guest::last_json_line(&answer.stdout)) {
            (0, Some(probe)) => Ok(probe),
            _ => Err(not_prepared("could not be checked", PREPARE_ACTION)),
        }
    }

    async fn bounded(
        &self,
        sandbox: &ProviderSandbox,
        command: &str,
        args: &[String],
        timeout_ms: u64,
        max_output_bytes: usize,
    ) -> Result<ExecResult> {
        let record = Record::read(sandbox, self.team.as_deref())?;
        if !(1..=MAX_EXEC_MS).contains(&timeout_ms)
            || !(1..=MAX_OUTPUT_BYTES).contains(&max_output_bytes)
        {
            return Err(Failure::invalid(
                "capsulate_bad_exec_limits",
                "invalid exec limits (at most 85 seconds and 1 MiB)",
            )
            .into());
        }
        if command.is_empty()
            || command.len() > 256
            || command.starts_with('-')
            || command.contains('\0')
        {
            return Err(Failure::invalid("capsulate_bad_command", "invalid program").into());
        }
        if args.len() > 32 || args.iter().any(|a| a.len() > 2048 || a.contains('\0')) {
            return Err(Failure::invalid("capsulate_bad_command", "invalid arguments").into());
        }
        let argv = guest::exec_argv(
            command,
            args,
            timeout_ms,
            max_output_bytes,
            &record.user,
            &record.workdir,
        );
        // The wrapper ends the command at its timeout; the API call gets a little more.
        let answer = self
            .client
            .exec(
                sandbox.provider_id.as_str(),
                &argv,
                timeout_ms.div_ceil(1000) + 5,
            )
            .await
            .map_err(|e| {
                if e.status == 404 {
                    Failure::invalid("capsulate_capsule_missing", "the capsule no longer exists")
                } else {
                    e.failure("exec")
                }
            })?;
        let uncertain = |why: &str| -> anyhow::Error {
            Failure::upstream(
                "capsulate_exec_uncertain",
                format!("the command's outcome is unknown: {why}"),
            )
            .action("Inspect the sandbox before running a command that changes state again")
            .into()
        };
        if answer.timed_out {
            return Err(uncertain("the capsule did not answer in time"));
        }
        if answer.exit_code == 127 && guest::last_json_line::<ExecResult>(&answer.stdout).is_none()
        {
            return Err(Failure::invalid(
                "capsulate_template_not_prepared",
                "the capsule has no python3",
            )
            .into());
        }
        let mut result: ExecResult = match (answer.exit_code, guest::last_json_line(&answer.stdout))
        {
            (0, Some(result)) => result,
            _ => return Err(uncertain("the exec wrapper failed")),
        };
        // The wrapper caps each stream; keep the cap even if a capsule answered more.
        for stream in [&mut result.stdout, &mut result.stderr] {
            if stream.len() > max_output_bytes {
                let mut end = max_output_bytes;
                while !stream.is_char_boundary(end) {
                    end -= 1;
                }
                stream.truncate(end);
                result.truncated = true;
            }
        }
        Ok(result)
    }

    async fn verify_key(&self) -> Result<String> {
        let limits = self
            .client
            .limits()
            .await
            .map_err(|e| e.failure("verify"))?;
        if !config::id_like(&limits.team_id, 64) {
            return Err(Failure::upstream(
                "capsulate_bad_answer",
                "Capsulate answered without a team",
            )
            .into());
        }
        Ok(limits.team_id)
    }
}

/// What the provider keeps in a MagicMtn sandbox record, read back and checked on each call.
struct Record {
    user: String,
    workdir: String,
}

impl Record {
    fn read(sandbox: &ProviderSandbox, team: Option<&str>) -> Result<Self> {
        let bad = || -> anyhow::Error {
            Failure::invalid("capsulate_bad_sandbox", "invalid Capsulate sandbox record").into()
        };
        if !config::id_like(&sandbox.provider_id, 128) {
            return Err(bad());
        }
        let metadata = sandbox.metadata.as_ref().ok_or_else(bad)?;
        if metadata["provider"] != config::PROVIDER {
            return Err(bad());
        }
        if let (Some(team), Some(owner)) = (team, metadata["team"].as_str()) {
            if team != owner {
                return Err(Failure::invalid(
                    "capsulate_team_changed",
                    "the sandbox belongs to another Capsulate team",
                )
                .into());
            }
        }
        let user = metadata["user"].as_str().ok_or_else(bad)?.to_owned();
        let workdir = metadata["workdir"].as_str().ok_or_else(bad)?.to_owned();
        if !config::valid_user(&user) || !config::valid_workdir(&workdir) {
            return Err(bad());
        }
        Ok(Self { user, workdir })
    }
}

fn sandbox_record(
    capsule: &Capsule,
    image: &str,
    session: Option<uuid::Uuid>,
    target: &Target,
    size: &str,
) -> ProviderSandbox {
    let mut metadata = Map::new();
    metadata.insert("provider".into(), json!(config::PROVIDER));
    metadata.insert("session".into(), json!(session.map(|s| s.to_string())));
    metadata.insert("image".into(), json!(image));
    metadata.insert("template".into(), json!(target.template_id));
    if let Some(snapshot) = &target.snapshot_id {
        metadata.insert("saved_template".into(), json!(snapshot));
    }
    metadata.insert("size".into(), json!(size));
    metadata.insert("user".into(), json!(target.user));
    metadata.insert("workdir".into(), json!(target.workdir));
    if let Some(team) = &capsule.team_id {
        metadata.insert("team".into(), json!(team));
    }
    if let Some(expires) = &capsule.expires_at {
        metadata.insert("expires_at".into(), json!(expires));
    }
    metadata.insert("isolated".into(), json!(true));
    metadata.insert("runtime".into(), json!("vm"));
    let create_time_ms = capsule
        .created_at
        .as_deref()
        .and_then(|t| {
            time::OffsetDateTime::parse(t, &time::format_description::well_known::Rfc3339).ok()
        })
        .map(|t| (t.unix_timestamp_nanos() / 1_000_000) as i64)
        .or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .map(|d| d.as_millis() as i64)
        });
    ProviderSandbox {
        provider_id: capsule.session_id.clone(),
        status: Some("running".into()),
        create_time_ms,
        metadata: Some(serde_json::Value::Object(metadata)),
    }
}

/// Capsulate's lifecycle states, as MagicMtn's three.
pub fn observed_state(status: &str) -> Option<SandboxState> {
    match status {
        "PENDING" | "PROVISIONING" | "ACTIVE" => Some(SandboxState::Running),
        "SUSPENDED" | "ERROR" => Some(SandboxState::Stopped),
        "DESTROYING" | "DESTROYED" => Some(SandboxState::Missing),
        _ => None,
    }
}

impl SandboxBackend for CapsulateProvider {
    fn create<'a>(
        &'a self,
        template: &'a str,
        egress: &'a EgressPolicy,
    ) -> BoxFuture<'a, ProviderSandbox> {
        Box::pin(self.create_capsule(template, DEFAULT_TTL_SECONDS, None, egress))
    }
    fn create_with_ttl<'a>(
        &'a self,
        template: &'a str,
        ttl_seconds: u32,
        egress: &'a EgressPolicy,
    ) -> BoxFuture<'a, ProviderSandbox> {
        Box::pin(self.create_capsule(template, ttl_seconds, None, egress))
    }
    fn create_computer<'a>(
        &'a self,
        template: &'a str,
        ttl_seconds: u32,
        allocation: &'a ComputerAllocation,
        egress: &'a EgressPolicy,
    ) -> BoxFuture<'a, ProviderSandbox> {
        Box::pin(self.create_capsule(template, ttl_seconds, Some(allocation), egress))
    }
    fn status<'a>(&'a self, sandbox: &'a ProviderSandbox) -> BoxFuture<'a, SandboxState> {
        Box::pin(async move {
            Record::read(sandbox, self.team.as_deref())?;
            let Some(capsule) = self
                .client
                .capsule(&sandbox.provider_id)
                .await
                .map_err(|e| e.failure("status"))?
            else {
                return Ok(SandboxState::Missing);
            };
            if capsule.session_id != sandbox.provider_id {
                return Err(Failure::upstream(
                    "capsulate_identity_changed",
                    "Capsulate answered for another capsule",
                )
                .into());
            }
            observed_state(&capsule.status).ok_or_else(|| {
                Failure::upstream(
                    "capsulate_unknown_state",
                    "Capsulate reported an unknown capsule state",
                )
                .context("status", &capsule.status)
                .into()
            })
        })
    }
    fn terminate<'a>(&'a self, sandbox: &'a ProviderSandbox) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            Record::read(sandbox, self.team.as_deref())?;
            let mut attempt = 0;
            loop {
                // Destroying is idempotent, so a dropped answer is asked again.
                match self.client.destroy(&sandbox.provider_id).await {
                    Ok(()) => return Ok(()),
                    Err(error) if error.dropped() && attempt < 2 => {
                        attempt += 1;
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                    Err(error) => return Err(error.failure("terminate").into()),
                }
            }
        })
    }
    fn exec<'a>(
        &'a self,
        sandbox: &'a ProviderSandbox,
        command: &'a str,
        args: &'a [String],
    ) -> BoxFuture<'a, String> {
        Box::pin(async move {
            let result = self
                .bounded(sandbox, command, args, EXEC_TIMEOUT_MS, EXEC_OUTPUT_BYTES)
                .await?;
            if result.timed_out {
                return Err(Failure::invalid(
                    "capsulate_exec_timeout",
                    "the command timed out; it was stopped",
                )
                .into());
            }
            if result.exit_code != Some(0) {
                return Err(Failure::invalid(
                    "capsulate_exec_failed",
                    format!("the command exited with {}", result.exit_code.unwrap_or(-1)),
                )
                .into());
            }
            Ok(result.stdout)
        })
    }
    fn exec_bounded<'a>(
        &'a self,
        sandbox: &'a ProviderSandbox,
        command: &'a str,
        args: &'a [String],
        timeout_ms: u64,
        max_output_bytes: usize,
    ) -> BoxFuture<'a, ExecResult> {
        Box::pin(self.bounded(sandbox, command, args, timeout_ms, max_output_bytes))
    }
    fn ssh<'a>(&'a self, _sandbox: &'a ProviderSandbox) -> BoxFuture<'a, ()> {
        Box::pin(async {
            Err(Failure::unsupported(
                "capsulate_ssh_unsupported",
                "interactive SSH is not offered yet",
            )
            .into())
        })
    }
    fn scp<'a>(
        &'a self,
        _sandbox: &'a ProviderSandbox,
        _local: &'a Path,
        _remote: &'a Path,
        _direction: ScpDirection,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async {
            Err(Failure::unsupported(
                "capsulate_scp_unsupported",
                "file transfer is not offered yet",
            )
            .into())
        })
    }
}

impl ProviderSetup for CapsulateProvider {
    fn configure<'a>(
        &'a self,
        options: &'a BTreeMap<String, String>,
    ) -> BoxFuture<'a, ConfiguredConnection> {
        Box::pin(async move {
            setup_spec().validate_options(options)?;
            let raw = options.get(config::OPTION_TEMPLATES).ok_or_else(|| {
                Failure::invalid(
                    "capsulate_bad_templates",
                    "the templates option is required",
                )
            })?;
            let templates = config::parse_templates(raw)?;
            if templates.is_empty() {
                return Err(
                    Failure::invalid("capsulate_bad_templates", "map at least one image").into(),
                );
            }
            let url = options
                .get(config::OPTION_API_URL)
                .map(|u| config::parse_api_url(u))
                .transpose()?;
            // The check uses the API the connection will use.
            let team = match &url {
                Some(url) => {
                    CapsulateProvider::new(url.clone(), &self.key, Templates::new(), None)?
                        .verify_key()
                        .await?
                }
                None => self.verify_key().await?,
            };
            let mut configuration = BTreeMap::new();
            configuration.insert(
                config::ENV_TEMPLATES.to_owned(),
                config::store_templates(&templates),
            );
            configuration.insert(config::ENV_TEAM.to_owned(), team.clone());
            if let Some(url) = url {
                configuration.insert(config::ENV_API_URL.to_owned(), url.to_string());
            }
            let connection = ConfiguredConnection {
                account: team,
                configuration,
            };
            connection.validate()?;
            Ok(connection)
        })
    }
    fn verify(&self) -> BoxFuture<'_, String> {
        Box::pin(self.verify_key())
    }
}

/// Routes one workload operation to the provider; the framework answers describe and shutdown,
/// and refuses what the manifest does not advertise.
pub fn dispatch(
    provider: Arc<CapsulateProvider>,
    operation: Operation,
) -> BoxFuture<'static, Value> {
    Box::pin(async move {
        match operation {
            Operation::ComputerCreate {
                egress,
                template,
                ttl_seconds,
                allocation,
            } => provider
                .create_computer(&template, ttl_seconds, &allocation, &egress)
                .await
                .map(Value::Sandbox),
            Operation::SandboxCreate {
                egress,
                template,
                ttl_seconds,
            } => match ttl_seconds {
                Some(seconds) => provider.create_with_ttl(&template, seconds, &egress).await,
                None => SandboxBackend::create(provider.as_ref(), &template, &egress).await,
            }
            .map(Value::Sandbox),
            Operation::SandboxStatus { sandbox } => {
                provider.status(&sandbox).await.map(Value::SandboxStatus)
            }
            Operation::SandboxTerminate { sandbox } => {
                provider.terminate(&sandbox).await.map(|()| Value::Done)
            }
            Operation::SandboxExec {
                sandbox,
                command,
                args,
            } => provider
                .exec(&sandbox, &command, &args)
                .await
                .map(Value::Text),
            Operation::SandboxExecBounded {
                sandbox,
                command,
                args,
                timeout_ms,
                max_output_bytes,
            } => provider
                .exec_bounded(&sandbox, &command, &args, timeout_ms, max_output_bytes)
                .await
                .map(Value::Exec),
            _ => Err(
                Failure::unsupported("capsulate_unsupported", "operation is not supported").into(),
            ),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_manifest_offers_creation_with_egress_and_valid_offerings() {
        let capabilities = capabilities();
        assert!(capabilities.supports_creation());
        for offering in &capabilities.computer_offerings {
            assert!(
                offering.id.starts_with("capsulate-")
                    && offering.min_disk_gib == offering.max_disk_gib
            );
        }
        setup_spec().validate_options(&Default::default()).unwrap();
        assert!(!capabilities
            .sandbox_operations
            .contains(&SandboxOperation::Ssh));
    }

    #[test]
    fn states_map_to_magicmtn_observations() {
        assert_eq!(observed_state("ACTIVE"), Some(SandboxState::Running));
        assert_eq!(observed_state("SUSPENDED"), Some(SandboxState::Stopped));
        assert_eq!(observed_state("DESTROYED"), Some(SandboxState::Missing));
        assert_eq!(observed_state("SOMETHING"), None);
    }
}
