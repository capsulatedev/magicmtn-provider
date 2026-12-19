//! The host side of the tests: what MagicMtn's server does with a provider package.
#![allow(dead_code)]
use magicmtn_provider_framework::host::{
    CredentialRef, Installed, Package, Pin, PreparedCredential, Registry,
};
use magicmtn_sdk::plugin::{
    CredentialValues, Operation, ProviderFailure, Value as Reply, DIAGNOSTIC_PROTOCOL_VERSION,
};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, sync::Arc, time::Duration};

pub fn package() -> Vec<u8> {
    let exe = std::fs::read(env!("CARGO_BIN_EXE_magicmtn-provider-capsulate")).unwrap();
    let package = Package {
        runtime: None,
        name: "capsulate".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        protocol_version: DIAGNOSTIC_PROTOCOL_VERSION,
        os: std::env::consts::OS.into(),
        arch: std::env::consts::ARCH.into(),
        sha256: format!("{:x}", Sha256::digest(&exe)),
    };
    let gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut archive = tar::Builder::new(gzip);
    for (name, bytes) in [
        ("package.json", serde_json::to_vec(&package).unwrap()),
        ("provider", exe),
        ("LICENSE", b"test fixture".to_vec()),
    ] {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        archive
            .append_data(&mut header, name, bytes.as_slice())
            .unwrap();
    }
    archive.into_inner().unwrap().finish().unwrap()
}

pub fn credential(key: &str) -> CredentialValues {
    CredentialValues([("CAPSULATE_API_KEY".to_owned(), key.to_owned())].into())
}

pub fn reason(error: &anyhow::Error) -> String {
    error
        .downcast_ref::<ProviderFailure>()
        .map(|f| f.diagnostics.reason.clone())
        .unwrap_or_else(|| format!("not a provider failure: {error}"))
}

/// One operation as MagicMtn's server dispatches it: admit the published credential, reuse the
/// scope's provider process or start one (a failure ends the process; nothing is replayed), call.
pub async fn dispatch(
    registry: &Registry,
    binding: &CredentialRef,
    pin: &Pin,
    scope: &str,
    configuration: &BTreeMap<String, String>,
    operation: Operation,
) -> anyhow::Result<Reply> {
    let client = registry
        .prepared_client(
            registry.admit_credential(binding, pin)?,
            scope,
            configuration,
        )
        .await?;
    client.call(operation, Duration::from_secs(120)).await
}

pub async fn installed(root: &std::path::Path) -> (Registry, Installed) {
    let registry = Registry::new(root.into()).unwrap();
    let installed = registry.install(&package()).await.unwrap();
    (registry, installed)
}

/// Publishes a credential as the broker does and returns the binding that admits it.
pub fn publish(registry: &Registry, key: &str, account: &str) -> CredentialRef {
    let binding = CredentialRef {
        organization: "org".into(),
        connection: "capsulate".into(),
        provider: "capsulate".into(),
        reference: "default".into(),
    };
    let update = registry.begin_credential_update(binding.clone()).unwrap();
    registry
        .publish_credential(
            update,
            PreparedCredential {
                version: "1".into(),
                account: account.into(),
                values: Arc::new(credential(key)),
                expires_at: None,
            },
        )
        .unwrap();
    binding
}
