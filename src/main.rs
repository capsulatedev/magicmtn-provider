use anyhow::Result;
use magicmtn_provider_capsulate::{capabilities, config, dispatch, setup_spec, CapsulateProvider};
use magicmtn_sdk::plugin::CredentialSpec;
use std::sync::Arc;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    magicmtn_provider_framework::run_credentialed_with_setup(
        config::PROVIDER,
        env!("CARGO_PKG_VERSION"),
        capabilities(),
        CredentialSpec {
            fields: vec![config::CREDENTIAL_FIELD.into()],
        },
        setup_spec(),
        |credential| async move {
            let provider = Arc::new(CapsulateProvider::from_env(&credential)?);
            drop(credential);
            let backend = provider.clone();
            let route = move |operation| dispatch(provider.clone(), operation);
            Ok((backend, route))
        },
    )
    .await
}
