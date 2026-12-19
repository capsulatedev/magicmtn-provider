//! The provider as MagicMtn runs it: an installed package, a credential published to the host's
//! broker, and a prepared client, against a fake Capsulate API that runs each exec on this machine.
mod common;

use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
    Json, Router,
};
use common::{credential, dispatch, installed, publish, reason};
use magicmtn_provider_capsulate::guest::PROBE_SCRIPT;
use magicmtn_provider_framework::host::ProcessEnvironment;
use magicmtn_sdk::{
    computer::{ComputerAllocation, Destination, EgressPolicy},
    plugin::{Operation, Value as Reply},
    ProviderSandbox, SandboxState,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::Duration,
};

const KEY: &str = "cap_test_0123456789abcdef";
const TEAM: &str = "8f1c2d3e-4b5a-6789-abcd-ef0123456789";
const SANDBOX: &str = "cee98b1a-b843-40f1-97d2-1bfc96c9c676";

fn image() -> String {
    format!("ghcr.io/example/agent@sha256:{}", "a".repeat(64))
}

/// An image whose template must carry MagicMtn's sandbox agent (for managed coding sessions).
fn managed_image() -> String {
    format!("ghcr.io/example/managed@sha256:{}", "c".repeat(64))
}

#[derive(Default)]
struct Fake {
    capsules: HashMap<String, String>,
    keys: HashMap<String, (Value, Option<String>)>,
    launches: Vec<(String, Value)>,
    destroyed: Vec<String>,
    execs: usize,
    /// Answers the creation probe with this shape instead of running it.
    shape: Option<Value>,
    /// Shapes the next probes see first, as a capsule still ballooning up to its size.
    early: VecDeque<Value>,
    probes: usize,
    /// The user, working directory and prepare flag of each creation probe.
    probe_args: Vec<Vec<String>>,
}
type Shared = Arc<Mutex<Fake>>;

fn authorized(headers: &HeaderMap) -> Result<(), (StatusCode, Json<Value>)> {
    if headers.get("authorization").and_then(|v| v.to_str().ok()) == Some(&format!("Bearer {KEY}"))
    {
        Ok(())
    } else {
        Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({"error":"invalid API key","code":"unauthorized"})),
        ))
    }
}

fn capsule(id: &str, status: &str) -> Value {
    json!({"sessionId": id, "status": status, "teamId": TEAM, "templateId": "ubuntu-22.04-headless",
           "size": "1c2g", "createdAt": "2026-12-17T12:00:00Z", "expiresAt": "2026-12-17T12:30:00Z"})
}

async fn limits(headers: HeaderMap) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    authorized(&headers)?;
    Ok(Json(
        json!({"teamId": TEAM, "tier": "paid", "capsuleTypes": ["linux"], "lifetimeMinutes": 0, "maxPersistent": 0}),
    ))
}

async fn launch(
    State(fake): State<Shared>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), (StatusCode, Json<Value>)> {
    authorized(&headers)?;
    let key = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .ok_or((StatusCode::BAD_REQUEST, Json(json!({"code":"bad_request"}))))?
        .to_owned();
    let mut fake = fake.lock().unwrap();
    fake.launches.push((key.clone(), body.clone()));
    let next = fake.capsules.len() + 1;
    let entry = fake.keys.entry(key).or_insert((body.clone(), None));
    if entry.0 != body {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"code":"idempotency_conflict"})),
        ));
    }
    match entry.1.clone() {
        // A first launch answers 202, as a slow one does: the provider must ask again with the key.
        None => {
            entry.1 = Some(format!("sess-ubuntu-22.04-headless-{next:08x}"));
            Ok((
                StatusCode::ACCEPTED,
                Json(json!({"status":"CREATING","retryAfterSec":1})),
            ))
        }
        Some(id) => {
            fake.capsules
                .entry(id.clone())
                .or_insert_with(|| "ACTIVE".into());
            Ok((StatusCode::CREATED, Json(capsule(&id, "ACTIVE"))))
        }
    }
}

async fn read(
    State(fake): State<Shared>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    authorized(&headers)?;
    let fake = fake.lock().unwrap();
    match fake.capsules.get(&id) {
        Some(status) => Ok(Json(capsule(&id, status))),
        None => Err((StatusCode::NOT_FOUND, Json(json!({"code":"not_found"})))),
    }
}

async fn destroy(
    State(fake): State<Shared>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<(StatusCode, Json<Value>), (StatusCode, Json<Value>)> {
    authorized(&headers)?;
    let mut fake = fake.lock().unwrap();
    if fake.capsules.remove(&id).is_none() {
        return Err((StatusCode::NOT_FOUND, Json(json!({"code":"not_found"}))));
    }
    fake.destroyed.push(id.clone());
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({"message":"Session destruction completed","sessionId":id})),
    ))
}

/// Runs the requested argv on this machine, as the capsule's guest agent would.
async fn exec(
    State(fake): State<Shared>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    authorized(&headers)?;
    let argv: Vec<String> = serde_json::from_value(body["cmd"].clone()).unwrap();
    let probe = argv.get(2).map(String::as_str) == Some(PROBE_SCRIPT);
    let shape = {
        let mut fake = fake.lock().unwrap();
        if !fake.capsules.contains_key(&id) || body["sessionId"] != id.as_str() {
            return Err((StatusCode::NOT_FOUND, Json(json!({"code":"not_found"}))));
        }
        fake.execs += 1;
        if probe {
            fake.probes += 1;
            fake.probe_args.push(argv[3..].to_vec());
            fake.early.pop_front().or_else(|| fake.shape.clone())
        } else {
            None
        }
    };
    if let Some(shape) = shape {
        return Ok(Json(
            json!({"stdout": format!("{shape}\n"), "stderr": "", "exitCode": 0}),
        ));
    }
    let timeout = body["timeoutSec"].as_u64().unwrap();
    let child = tokio::process::Command::new(&argv[0])
        .args(&argv[1..])
        .kill_on_drop(true)
        .output();
    Ok(Json(
        match tokio::time::timeout(Duration::from_secs(timeout), child).await {
            Ok(Ok(out)) => json!({
                "stdout": String::from_utf8_lossy(&out.stdout), "stderr": String::from_utf8_lossy(&out.stderr),
                "exitCode": out.status.code().unwrap_or(-1), "durationMs": 1,
            }),
            Ok(Err(_)) => json!({"stdout":"","stderr":"not found","exitCode":127}),
            Err(_) => json!({"stdout":"","stderr":"","exitCode":-1,"timedOut":true}),
        },
    ))
}

async fn fake_api() -> (String, Shared) {
    let fake: Shared = Arc::default();
    let app = Router::new()
        .route("/api/v1/limits", get(limits))
        .route("/api/v1/sessions", post(launch))
        .route("/api/v1/sessions/{id}", get(read).delete(destroy))
        .route("/api/v1/sessions/{id}/exec", post(exec))
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}/api/v1"), fake)
}

#[tokio::test(flavor = "multi_thread")]
async fn magicmtn_runs_a_capsule_from_create_to_terminate() {
    let python = std::process::Command::new("python3")
        .arg("--version")
        .output();
    if !python.is_ok_and(|o| o.status.success()) {
        eprintln!("python3 missing: skipped");
        return;
    }
    let (api, fake) = fake_api().await;
    let root = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let workdir = workspace
        .path()
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let (registry, installed) = installed(root.path()).await;

    // Discovery: no credential, no network.
    let manifest = &installed.manifest;
    assert_eq!(
        manifest.credential.as_ref().unwrap().fields,
        ["CAPSULATE_API_KEY"]
    );
    assert!(manifest.capabilities.supports_creation());
    assert!(manifest
        .capabilities
        .setup
        .as_ref()
        .unwrap()
        .options
        .contains_key("templates"));
    let pin = installed.pin();

    // Setup: the operator maps an image to a template; configuration checks the key's team.
    let templates =
        json!({image(): {"templateId": "ubuntu-22.04-headless", "user": "", "workdir": workdir}});
    let options: BTreeMap<String, String> = [
        ("templates".into(), templates.to_string()),
        ("api_url".into(), api.clone()),
    ]
    .into();
    // The host reports a failed setup without detail; verification carries the provider's reason.
    assert!(registry
        .configure_credential(
            &pin,
            &ProcessEnvironment::default(),
            &credential("cap_wrong_key"),
            &options
        )
        .await
        .is_err());
    let connection = registry
        .configure_credential(
            &pin,
            &ProcessEnvironment::default(),
            &credential(KEY),
            &options,
        )
        .await
        .unwrap();
    assert_eq!(connection.account, TEAM);
    assert_eq!(connection.configuration["MAGICMTN_CAPSULATE_TEAM_ID"], TEAM);
    assert_eq!(connection.configuration["MAGICMTN_CAPSULATE_API_URL"], api);
    let environment = ProcessEnvironment {
        values: connection.configuration.clone(),
    };
    let account = registry
        .verify_credential(&pin, &environment, &credential(KEY))
        .await
        .unwrap();
    assert_eq!(account, TEAM);
    let refused = registry
        .verify_credential(&pin, &environment, &credential("cap_wrong_key"))
        .await
        .unwrap_err();
    assert_eq!(reason(&refused), "capsulate_unauthorized");

    // The broker publishes the credential; workloads go through a prepared client.
    let binding = publish(&registry, KEY, &account);
    let configuration = connection.configuration.clone();
    let call = |operation| {
        dispatch(
            &registry,
            &binding,
            &pin,
            "sandbox:test",
            &configuration,
            operation,
        )
    };

    // Create: an offline sandbox, launched once with the sandbox's UUID as the idempotency key.
    let Reply::Sandbox(sandbox) = call(Operation::SandboxCreate {
        egress: EgressPolicy::Restricted(vec![]),
        template: format!("image:{}|{SANDBOX}", image()),
        ttl_seconds: Some(1800),
    })
    .await
    .unwrap() else {
        panic!("expected a sandbox")
    };
    {
        let fake = fake.lock().unwrap();
        assert_eq!(
            fake.launches.len(),
            2,
            "a 202 is asked again with the same key"
        );
        for (key, body) in &fake.launches {
            assert_eq!(key, &format!("magicmtn-{SANDBOX}"));
            assert_eq!(
                body,
                &json!({"templateId":"ubuntu-22.04-headless","size":"1c2g","lifetimeMinutes":30,"waitFor":"exec","egress":{"allow":[]}})
            );
        }
    }
    assert_eq!(sandbox.status.as_deref(), Some("running"));
    let metadata = sandbox.metadata.as_ref().unwrap();
    assert_eq!(metadata["provider"], "capsulate");
    assert_eq!(metadata["session"], SANDBOX);
    assert_eq!(metadata["team"], TEAM);
    assert_eq!(sandbox.create_time_ms, Some(1_797_508_800_000));
    assert_eq!(
        fake.lock().unwrap().probe_args,
        [vec!["".to_owned(), workdir.clone(), "1".to_owned()]],
        "the stock template is prepared at start and needs no agent"
    );

    assert!(matches!(
        call(Operation::SandboxStatus {
            sandbox: sandbox.clone()
        })
        .await
        .unwrap(),
        Reply::SandboxStatus(SandboxState::Running)
    ));

    // Bounded exec: output, exit code, working directory, timeout and output cap.
    let bounded = |command: &str, args: &[&str], timeout_ms, max_output_bytes| {
        Operation::SandboxExecBounded {
            sandbox: sandbox.clone(),
            command: command.into(),
            args: args.iter().map(|a| a.to_string()).collect(),
            timeout_ms,
            max_output_bytes,
        }
    };
    let Reply::Exec(ok) = call(bounded(
        "/bin/sh",
        &["-c", "echo hello; pwd; echo oops >&2; exit 4"],
        5000,
        1024,
    ))
    .await
    .unwrap() else {
        panic!("expected an exec result")
    };
    assert_eq!(ok.stdout, format!("hello\n{workdir}\n"));
    assert_eq!(ok.stderr, "oops\n");
    assert_eq!(ok.exit_code, Some(4));
    assert!(!ok.timed_out && !ok.truncated);
    let Reply::Exec(slow) = call(bounded("/bin/sleep", &["20"], 300, 1024))
        .await
        .unwrap()
    else {
        panic!("expected an exec result")
    };
    assert!(slow.timed_out && slow.exit_code.is_none());
    let Reply::Exec(long) = call(bounded(
        "/bin/sh",
        &["-c", "yes | head -c 100000"],
        5000,
        10,
    ))
    .await
    .unwrap() else {
        panic!("expected an exec result")
    };
    assert!(long.truncated && long.stdout.len() == 10);
    let Reply::Text(text) = call(Operation::SandboxExec {
        sandbox: sandbox.clone(),
        command: "echo".into(),
        args: vec!["hi".into()],
    })
    .await
    .unwrap() else {
        panic!("expected text")
    };
    assert_eq!(text, "hi\n");
    let failed = call(Operation::SandboxExec {
        sandbox: sandbox.clone(),
        command: "false".into(),
        args: vec![],
    })
    .await
    .unwrap_err();
    assert_eq!(reason(&failed), "capsulate_exec_failed");

    // Refusals happen before anything is launched.
    let launches = fake.lock().unwrap().launches.len();
    let allowlist = call(Operation::SandboxCreate {
        egress: EgressPolicy::Restricted(vec![Destination::new("pypi.org", 443).unwrap()]),
        template: format!("image:{}", image()),
        ttl_seconds: Some(60),
    })
    .await
    .unwrap_err();
    assert_eq!(reason(&allowlist), "capsulate_egress_unsupported");
    let unmapped = call(Operation::SandboxCreate {
        egress: EgressPolicy::Unrestricted,
        template: "image:docker.io/library/alpine:3".into(),
        ttl_seconds: Some(60),
    })
    .await
    .unwrap_err();
    assert_eq!(reason(&unmapped), "capsulate_unmapped_image");
    assert_eq!(fake.lock().unwrap().launches.len(), launches);

    // Terminate is idempotent; the capsule is then missing.
    assert!(matches!(
        call(Operation::SandboxTerminate {
            sandbox: sandbox.clone()
        })
        .await
        .unwrap(),
        Reply::Done
    ));
    assert!(matches!(
        call(Operation::SandboxTerminate {
            sandbox: sandbox.clone()
        })
        .await
        .unwrap(),
        Reply::Done
    ));
    assert!(matches!(
        call(Operation::SandboxStatus {
            sandbox: sandbox.clone()
        })
        .await
        .unwrap(),
        Reply::SandboxStatus(SandboxState::Missing)
    ));
    let gone = call(bounded("/bin/true", &[], 1000, 10)).await.unwrap_err();
    assert_eq!(reason(&gone), "capsulate_capsule_missing");

    // What the manifest does not advertise never reaches the provider.
    assert!(call(Operation::SandboxSsh {
        sandbox: sandbox.clone()
    })
    .await
    .is_err());

    // A record from another provider is refused.
    let foreign = ProviderSandbox {
        metadata: Some(json!({"provider":"e2b"})),
        ..sandbox.clone()
    };
    assert_eq!(
        reason(
            &call(Operation::SandboxStatus { sandbox: foreign })
                .await
                .unwrap_err()
        ),
        "capsulate_bad_sandbox"
    );
    registry.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_computer_must_have_the_advertised_shape() {
    let (api, fake) = fake_api().await;
    let root = tempfile::tempdir().unwrap();
    let (registry, installed) = installed(root.path()).await;
    let pin = installed.pin();
    let mut configuration = BTreeMap::new();
    configuration.insert("MAGICMTN_CAPSULATE_API_URL".to_owned(), api);
    configuration.insert("MAGICMTN_CAPSULATE_TEAM_ID".to_owned(), TEAM.to_owned());
    configuration.insert(
        "MAGICMTN_CAPSULATE_TEMPLATES".to_owned(),
        json!({
            image(): {"templateId": "ubuntu-22.04-headless", "snapshotId": "snap-0a1b2c"},
            managed_image(): {"templateId": "ubuntu-22.04-headless", "snapshotId": "snap-0a1b2d", "agent": true},
        })
        .to_string(),
    );
    let binding = publish(&registry, KEY, TEAM);
    let call = |operation| {
        dispatch(
            &registry,
            &binding,
            &pin,
            "computer:test",
            &configuration,
            operation,
        )
    };
    // A capsule with the sandbox user and /workspace, no agent, on 2 vCPU, 4 GiB and the root disk
    // a headless capsule has (41 852 571 648 bytes, about 39 GiB).
    let shape = |agent: bool, mem_kib: u64| json!({"user":true,"workdir":true,"agent":agent,"vcpu":2,"mem_kib":mem_kib,"disk_bytes":41_852_571_648u64,"prepared":["user","workdir"]});
    fake.lock().unwrap().shape = Some(shape(false, 4_020_000));
    let create_image = |image: String, offering: &str, disk_gib| Operation::ComputerCreate {
        egress: EgressPolicy::Unrestricted,
        template: format!("image:{image}|{}", uuid::Uuid::new_v4()),
        ttl_seconds: 600,
        allocation: ComputerAllocation {
            offering_id: offering.into(),
            disk_gib,
        },
    };
    let create = |offering: &str, disk_gib| create_image(image(), offering, disk_gib);
    let Reply::Sandbox(computer) = call(create("capsulate-2c4g", 39)).await.unwrap() else {
        panic!("expected a sandbox")
    };
    let metadata = computer.metadata.unwrap();
    assert_eq!(metadata["size"], "2c4g");
    assert_eq!(metadata["saved_template"], "snap-0a1b2c");
    assert_eq!(metadata["user"], "sandbox");
    assert_eq!(metadata["workdir"], "/workspace");
    {
        let fake = fake.lock().unwrap();
        let (_, body) = fake.launches.last().unwrap();
        assert_eq!(body["snapshotId"], "snap-0a1b2c");
        assert_eq!(body["lifetimeMinutes"], 10);
        assert!(
            body.get("egress").is_none(),
            "unrestricted is the default network"
        );
        assert_eq!(
            fake.probe_args.last().unwrap(),
            &["sandbox", "/workspace", "1"],
            "MagicMtn's sandbox user and /workspace, created when missing"
        );
    }

    // A capsule fresh from the warm pool reaches its memory a few seconds later; that is waited for.
    {
        let mut fake = fake.lock().unwrap();
        fake.probes = 0;
        fake.early = [1_280_284, 3_100_000]
            .into_iter()
            .map(|mem_kib| shape(false, mem_kib))
            .collect();
    }
    let Reply::Sandbox(_) = call(create("capsulate-2c4g", 39)).await.unwrap() else {
        panic!("expected a sandbox")
    };
    assert_eq!(
        fake.lock().unwrap().probes,
        3,
        "probed until the memory settled"
    );

    // A capsule smaller than the offering is removed, never handed out.
    let mismatch = call(create("capsulate-4c8g", 39)).await.unwrap_err();
    assert_eq!(reason(&mismatch), "capsulate_shape_mismatch");
    // An image mapped with agent: true needs MagicMtn's sandbox agent; without it the capsule is removed.
    let unprepared = call(create_image(managed_image(), "capsulate-2c4g", 39))
        .await
        .unwrap_err();
    assert_eq!(reason(&unprepared), "capsulate_template_not_prepared");
    fake.lock().unwrap().shape = Some(shape(true, 4_020_000));
    let Reply::Sandbox(_) = call(create_image(managed_image(), "capsulate-2c4g", 39))
        .await
        .unwrap()
    else {
        panic!("expected a sandbox")
    };
    {
        let fake = fake.lock().unwrap();
        assert_eq!(fake.destroyed.len(), 2);
        assert_eq!(fake.capsules.len(), 3, "only the good computers are left");
    }
    // A disk size the manifest does not offer is refused by the host itself.
    assert!(call(create("capsulate-2c4g", 40)).await.is_err());
    assert!(call(create("capsulate-2c4g", 20)).await.is_err());
    registry.shutdown().await;
}

#[tokio::test]
#[ignore = "requires an archive built by ./package.sh"]
async fn the_packaged_archive_installs() {
    // package.sh names the archive after Rust's own OS and arch names (linux, macos; x86_64, aarch64).
    let archive = format!(
        "dist/capsulate-{}-{}-{}.tar.gz",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    let root = tempfile::tempdir().unwrap();
    let installed = magicmtn_provider_framework::host::Registry::new(root.path().into())
        .unwrap()
        .install(&std::fs::read(archive).unwrap())
        .await
        .unwrap();
    assert_eq!(installed.package.protocol_version, 4);
    assert_eq!(
        installed.manifest.provider_version,
        env!("CARGO_PKG_VERSION")
    );
    assert!(installed.manifest.capabilities.supports_creation());
}
