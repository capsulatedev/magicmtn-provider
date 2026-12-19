# Contributing to the Capsulate provider

This repository is published from Capsulate's main repository, where the provider is developed and tested with the
Capsulate API it calls. Issues and pull requests here are welcome: a maintainer applies an accepted change there and
it comes back here with the next sync, credited to you.

## Set up a checkout

Use Rust 1.85 or later with rustfmt and Clippy (CI uses 1.97.0), and Python 3 on the PATH: the tests run the Python
wrapper the provider sends into each capsule. Cargo downloads
[magicmtn-sdk](https://crates.io/crates/magicmtn-sdk) and
[magicmtn-provider-framework](https://crates.io/crates/magicmtn-provider-framework) from crates.io.

```sh
cargo build --locked
```

## Change the provider

- `src/main.rs` declares the credential (`CAPSULATE_API_KEY`) and starts the framework. Discovery works without a
  credential or network access.
- `src/lib.rs` implements `SandboxBackend` and `ProviderSetup`: request checks, the create flow, the computer
  offerings and the failure for each refusal. Setup and verification read the key's team with `GET /limits`; the team
  id is the connection's account, and every saved sandbox is checked against it again.
- `src/config.rs` parses the `templates` and `api_url` options. Credentials go only to https, or to plain http on a
  loopback host for the tests.
- `src/api.rs` is the Capsulate API client: launch with an idempotency key (a 202 is asked again with the same key),
  read, destroy and exec. Errors name the cause and never carry a response body.
- `src/guest.rs` holds the two Python scripts that run inside a capsule: the creation probe (creates a missing user
  and working directory, reports the sandbox rules and the capsule's shape) and the exec wrapper (working directory,
  user, process group killed at the timeout, output capped).
- `src/failure.rs` builds MagicMtn structured failures with stable reasons. Keep the API key, command text and raw
  upstream answers out of them.

A request uses `image:<reference>|<sandbox UUID>`; the UUID is the launch's idempotency key, so a create that the
network dropped is safe to send again. Creation removes any capsule that fails its checks, since MagicMtn does not
replay a create. Exec caps one call at 85 seconds and 1 MiB per stream; `sandbox_exec` uses 30 seconds and 16 KiB.
If a call times out, inspect the sandbox before running a command that changes state again.

## Run checks

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

| Test | What it proves |
|---|---|
| unit tests (`src/`) | option parsing, URL rules, failure validation, the exec wrapper's timeout, kill and output cap, the creation probe |
| `tests/conformance.rs` | the provider as MagicMtn runs it: the package installs into MagicMtn's host `Registry`, setup and verification go through the credential broker, and every operation goes through a prepared client, against a stand-in Capsulate API that runs each exec on this machine |
| `tests/live.rs` (ignored) | the same path against Capsulate itself |

Add coverage for new request mappings, refused inputs and failure paths.

## Live check

Launches two small Linux capsules for a minute or two (a few credits) and removes them. Use a development team's key:

```sh
CAPSULATE_API_KEY=... cargo test --locked --test live -- --ignored --nocapture
```

Optional: `CAPSULATE_LIVE_API_URL` (default production) and `CAPSULATE_LIVE_TEMPLATE` (default
`ubuntu-22.04-headless`). It prints each step and never prints the key. Without Rust installed, run it in a container:
`docker run --rm -e CAPSULATE_API_KEY -v "$PWD":/src -w /src rust:1 cargo test --locked --test live -- --ignored --nocapture`.
Then follow the [README walkthrough](README.md#run-a-command) with the MagicMtn CLI.

## Update dependencies

To upgrade the MagicMtn crates, adjust the version requirements in `Cargo.toml` as needed and run
`cargo update -p magicmtn-sdk -p magicmtn-provider-framework`. Review the changes to `Cargo.lock` and run the checks
above.

## Build and test a package

```sh
./package.sh
cargo test --locked --test conformance the_packaged_archive_installs -- --ignored
```

`package.sh` builds the release executable and writes `dist/capsulate-<version>-<os>-<arch>.tar.gz` with
`package.json` (protocol 4), `provider` and `LICENSE`, the layout `magic provider install --file` takes. The host test
installs it in a temporary directory and checks discovery. Build on Apple Silicon macOS, x86-64 Linux or ARM64 Linux.

## Release

Set the new version in `Cargo.toml`, add its section to `CHANGELOG.md`, and tag the commit on `main` as `v<version>`.
The release workflow tests and packages the provider on all three platforms, attests the packages and publishes them
with their SHA-256 sums as a GitHub release. Keep previously published versions.
