//! Live check against Capsulate itself, through MagicMtn's host, as MagicMtn would run it.
//!
//!     CAPSULATE_API_KEY=... cargo test --test live -- --ignored --nocapture
//!
//! Launches two small Linux capsules for a minute or two (a few credits) and removes them. Optional:
//! CAPSULATE_LIVE_API_URL (default production), CAPSULATE_LIVE_TEMPLATE (default ubuntu-22.04-headless).
//! The image maps to the stock template with the defaults a new user gets: commands run as MagicMtn's
//! `sandbox` user in `/workspace`, both created when the capsule starts, and no agent is required.
//! Prints one line per step and never prints the key.
mod common;

use common::{dispatch, installed, publish, reason};
use magicmtn_provider_framework::host::ProcessEnvironment;
use magicmtn_sdk::{
    computer::{ComputerAllocation, EgressPolicy},
    plugin::{Operation, Value as Reply},
    ExecResult, ProviderSandbox, SandboxState,
};
use serde_json::json;
use std::{collections::BTreeMap, time::Instant};

const IMAGE: &str = "capsulate-live/check:1";

/// Prints one exec's answer.
async fn report(
    script: &str,
    answer: impl std::future::Future<Output = anyhow::Result<Reply>>,
) -> Option<ExecResult> {
    let t = Instant::now();
    match answer.await {
        Ok(Reply::Exec(result)) => {
            println!(
                "  exec {script:?}: exit {:?}, timed out {}, {} ms, stdout {:?}, stderr {:?}",
                result.exit_code,
                result.timed_out,
                t.elapsed().as_millis(),
                result.stdout.trim_end(),
                result.stderr.trim_end()
            );
            Some(result)
        }
        other => {
            println!(
                "  exec {script:?}: FAILED {}",
                other.err().map(|e| reason(&e)).unwrap_or_default()
            );
            None
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "launches real capsules: needs CAPSULATE_API_KEY"]
async fn live_capsule_through_the_provider() {
    let key = std::env::var("CAPSULATE_API_KEY").expect("CAPSULATE_API_KEY");
    let api = std::env::var("CAPSULATE_LIVE_API_URL")
        .unwrap_or_else(|_| "https://api.capsulate.dev/api/v1".into());
    let template =
        std::env::var("CAPSULATE_LIVE_TEMPLATE").unwrap_or_else(|_| "ubuntu-22.04-headless".into());
    let root = tempfile::tempdir().unwrap();
    let (registry, installed) = installed(root.path()).await;
    let pin = installed.pin();
    let options: BTreeMap<String, String> = [
        (
            "templates".to_owned(),
            json!({ IMAGE: template }).to_string(),
        ),
        ("api_url".to_owned(), api),
    ]
    .into();
    let t = Instant::now();
    let connection = registry
        .configure_credential(
            &pin,
            &ProcessEnvironment::default(),
            &common::credential(&key),
            &options,
        )
        .await
        .expect("configure");
    println!(
        "configure: team {} ({} ms)",
        connection.account,
        t.elapsed().as_millis()
    );
    let binding = publish(&registry, &key, &connection.account);
    let configuration = connection.configuration.clone();
    let call = |operation| dispatch(&registry, &binding, &pin, "live", &configuration, operation);
    let bounded =
        |sandbox: &ProviderSandbox, script: &str, timeout_ms| Operation::SandboxExecBounded {
            sandbox: sandbox.clone(),
            command: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            timeout_ms,
            max_output_bytes: 4096,
        };
    macro_rules! exec {
        ($sandbox:expr, $script:expr, $timeout:expr $(,)?) => {
            report($script, call(bounded(&$sandbox, $script, $timeout))).await
        };
    }
    let mut failures = Vec::new();
    let mut check = |ok: bool, what: &str| {
        println!("  {} {what}", if ok { "ok" } else { "FAIL" });
        if !ok {
            failures.push(what.to_owned());
        }
    };

    // 1. An offline sandbox, the way MagicMtn's server creates one.
    let t = Instant::now();
    let created = call(Operation::SandboxCreate {
        egress: EgressPolicy::Restricted(vec![]),
        template: format!("image:{IMAGE}|{}", uuid::Uuid::new_v4()),
        ttl_seconds: Some(600),
    })
    .await;
    let sandbox = match created {
        Ok(Reply::Sandbox(sandbox)) => sandbox,
        other => panic!(
            "create failed: {}",
            other.err().map(|e| reason(&e)).unwrap_or_default()
        ),
    };
    println!(
        "create (offline): {} in {} ms",
        sandbox.provider_id,
        t.elapsed().as_millis()
    );
    let status = call(Operation::SandboxStatus {
        sandbox: sandbox.clone(),
    })
    .await;
    check(
        matches!(status, Ok(Reply::SandboxStatus(SandboxState::Running))),
        "status is running",
    );
    let hello = exec!(sandbox, "echo hello; id -un; id -u; pwd; uname -sr", 10_000);
    check(
        hello.as_ref().is_some_and(|r| {
            r.exit_code == Some(0) && r.stdout.starts_with("hello\nsandbox\n10001\n/workspace\n")
        }),
        "exec answers as the sandbox user in /workspace",
    );
    let writable = exec!(sandbox, "touch probe && ls", 10_000);
    check(
        writable
            .as_ref()
            .is_some_and(|r| r.exit_code == Some(0) && r.stdout.trim() == "probe"),
        "/workspace is writable",
    );
    let offline = exec!(sandbox,
        "python3 -c 'import urllib.request; urllib.request.urlopen(\"https://example.com\", timeout=5)'",
        15_000,
    );
    check(
        offline.as_ref().is_some_and(|r| r.exit_code != Some(0)),
        "no internet with restricted egress",
    );
    let slow = exec!(sandbox, "sleep 30 & sleep 30", 1500);
    check(
        slow.as_ref()
            .is_some_and(|r| r.timed_out && r.exit_code.is_none()),
        "timeout is reported",
    );
    let reaped = exec!(sandbox, "sleep 1; pgrep -x sleep || echo none", 10_000);
    check(
        reaped.as_ref().is_some_and(|r| r.stdout.trim() == "none"),
        "a timed out command is killed with its group",
    );
    let capped: Option<ExecResult> =
        exec!(sandbox, "head -c 100000 /dev/zero | tr '\\0' x", 10_000);
    check(
        capped
            .as_ref()
            .is_some_and(|r| r.truncated && r.stdout.len() == 4096),
        "output is capped",
    );
    let _ = exec!(
        sandbox,
        "nproc; grep MemTotal /proc/meminfo; df -B1 --output=size / | tail -n 1",
        10_000,
    );
    let t = Instant::now();
    let gone = call(Operation::SandboxTerminate {
        sandbox: sandbox.clone(),
    })
    .await;
    println!("terminate: {} ms", t.elapsed().as_millis());
    check(matches!(gone, Ok(Reply::Done)), "terminate");
    let after = call(Operation::SandboxStatus {
        sandbox: sandbox.clone(),
    })
    .await;
    check(
        matches!(after, Ok(Reply::SandboxStatus(SandboxState::Missing))),
        "status is missing after terminate",
    );

    // 2. A computer of the smallest offering with the internet: checks the advertised shape.
    let t = Instant::now();
    let computer = call(Operation::ComputerCreate {
        egress: EgressPolicy::Unrestricted,
        template: format!("image:{IMAGE}|{}", uuid::Uuid::new_v4()),
        ttl_seconds: 600,
        allocation: ComputerAllocation {
            offering_id: "capsulate-1c2g".into(),
            disk_gib: magicmtn_provider_capsulate::ROOT_DISK_GIB,
        },
    })
    .await;
    match computer {
        Ok(Reply::Sandbox(computer)) => {
            println!(
                "create (computer 1c2g): {} in {} ms",
                computer.provider_id,
                t.elapsed().as_millis()
            );
            let online = exec!(computer,
                "python3 -c 'import urllib.request; print(urllib.request.urlopen(\"https://example.com\", timeout=10).status)'",
                20_000,
            );
            check(
                online.as_ref().is_some_and(|r| r.stdout.trim() == "200"),
                "internet with unrestricted egress",
            );
            let gone = call(Operation::SandboxTerminate { sandbox: computer }).await;
            check(matches!(gone, Ok(Reply::Done)), "terminate the computer");
        }
        Ok(_) => check(false, "computer create answered something else"),
        Err(error) => {
            let failure = error.downcast_ref::<magicmtn_sdk::plugin::ProviderFailure>();
            println!(
                "create (computer 1c2g): {} {:?}",
                reason(&error),
                failure.map(|f| &f.diagnostics.context)
            );
            check(false, "computer of the advertised shape");
        }
    }
    registry.shutdown().await;
    assert!(failures.is_empty(), "failed: {failures:?}");
}
