# Capsulate provider for MagicMtn

Run [MagicMtn](https://github.com/useMagicMtn/magicmtn) computers on [Capsulate](https://capsulate.dev). Each
computer is a Capsulate capsule: a KVM virtual machine with its own kernel, not a container, started in about two
seconds from a warm pool and reached only through the Capsulate API with your team's API key.

```sh
magic provider install capsulate
```

Use MagicMtn CLI 1.6.0 or later and a server with computer egress support on Apple Silicon macOS or x86-64 or ARM64
Linux. The package is a single executable and needs no other software. Each
[release](https://github.com/capsulatedev/magicmtn-provider/releases) also carries the packages, to install one from
disk with `magic provider install --file ./capsulate-<version>-<platform>.tar.gz`.

## What it supports

| MagicMtn | Capsulate provider |
|---|---|
| Sandboxing: create, computer create, status, exec, bounded exec, terminate | Yes, on headless Linux |
| Egress: unrestricted | Yes: Capsulate's default network (the internet, without private ranges, cloud metadata or outbound SMTP) |
| Egress: restricted with no destinations | Yes: no internet access, enforced on the host before the computer is handed out |
| Egress: restricted to specific HTTPS destinations, such as package registries | Refused before anything starts (Capsulate allowlists name hosts, not ports) |
| Images | Each image reference maps to a Capsulate template (below); no OCI image import |
| Interactive SSH, file copy, inference, web search | Not offered |

Computer offerings:

| Offering | vCPU | RAM | Disk |
|---|---|---|---|
| `capsulate-1c2g` | 1 | 2 GiB | 39 GiB |
| `capsulate-2c4g` | 2 | 4 GiB | 39 GiB |
| `capsulate-4c8g` | 4 | 8 GiB | 39 GiB |

A new computer is checked against its offering before it is handed out; one that does not match is removed and the
create fails.

### On the Free plan

A new Capsulate team starts on Free: one computer at a time, each ending by minute 60 even when MagicMtn gives it a
longer lifetime, and only the `capsulate-1c2g` offering (the larger two are refused). A Free computer with internet
access also has a capped upload rate and a few more ports closed (mining pools, IRC, Tor, Telnet). Buy any credit pack
or plan in the dashboard to lift these limits, or write to hello@capsulate.dev if you need more than Free before you
buy.

## Get a Capsulate API key

You'll need a Capsulate team and an API key with the scopes `capsule:create`, `capsule:read`, `capsule:exec` and
`capsule:destroy` (dashboard, Settings, API & Keys). Sign up at [capsulate.dev](https://capsulate.dev): Linux needs
no invite and no card. Save the key in a private file named `credentials.json` outside your project.

```json
{"CAPSULATE_API_KEY":"YOUR_CAPSULATE_API_KEY"}
```

## Configure

Start the standalone server in one terminal.

```sh
magic server start
```

Capsulate has no OCI image import, so you map each image reference MagicMtn uses to a Capsulate template. The stock
`ubuntu-22.04-headless` template works as it is: commands run as MagicMtn's `sandbox` user (uid 10001) in
`/workspace`, and the provider creates both when a computer starts. It has Python 3, which the provider needs.

In a second terminal, open the directory containing `credentials.json`. Replace the image reference with the pinned
image digest you pass to `magic computer new`.

```sh
image='registry.example.com/agent@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef'

magic provider configure capsulate --local --secret-file ./credentials.json \
  --option "templates={\"$image\":\"ubuntu-22.04-headless\"}"
magic provider verify capsulate --local
```

Configuring and verifying creates nothing that costs money: both read the key's team (`GET /limits`), which becomes
the connection's account. To rotate the key, update the file and configure again for the same team.

To run on a template with more software, launch an `ubuntu-22.04-headless` capsule, install what you need, save it as
a template (dashboard: save as template; API: `POST /sessions/{sessionId}/snapshot`) and map the image to its id:

```sh
template='{"templateId":"ubuntu-22.04-headless","snapshotId":"snap-0123456789abcdef"}'
magic provider configure capsulate --local --secret-file ./credentials.json \
  --option "templates={\"$image\":$template}"
```

A template value is either a template id or an object with these fields:

| Field | Default | Meaning |
|---|---|---|
| `templateId` | required | The Capsulate template, or with `snapshotId` the template the saved one came from |
| `snapshotId` | none | A saved template (`snap-...`) |
| `user` | `sandbox` | The user commands run as; empty runs them as the capsule's own user (root on a headless capsule) |
| `workdir` | `/workspace` | The working directory of every command |
| `prepare` | `true` | Create the user and the working directory when the template lacks them |
| `agent` | `false` | Require MagicMtn's sandbox runtime at `/usr/local/bin/magicmtn-sandbox-agent`, which only MagicMtn-managed coding sessions use |

Variables for every command go in the template's `/etc/environment`.

## Run a command

**Capsulate bills running capsules by the minute.** The first command creates a computer with no internet access.
Keep its ID so you can terminate it even if the command inside the computer fails.

```sh
id=$(magic computer new --local --provider capsulate --image "$image" --vcpu 1 --ram 2 --restricted)
echo "$id"
magic computer exec --local "$id" -- /bin/pwd
magic computer terminate --local "$id" --yes
```

The exec prints a JSON result with `"stdout":"/workspace\n"` and `"exit_code":0`. Use `--unrestricted` for internet
access when your workspace permits it. Every computer also ends on its own at the lifetime MagicMtn gives it, rounded
up to a whole minute.

MagicMtn's default computer has 1 GiB of RAM, which no Capsulate size offers, so always pass `--ram 2`, `--ram 4` or
`--ram 8` with the matching `--vcpu` (a Free team runs `--vcpu 1 --ram 2`). When the provider refuses a create (an
unmapped image, a list of destinations), the CLI reports that the sandbox operation failed and the server's terminal
shows the provider's reason.

## How it works

| MagicMtn operation | Capsulate API |
|---|---|
| create, computer create | `POST /sessions` with an `Idempotency-Key` from the MagicMtn sandbox id, `lifetimeMinutes` and `egress`; then one check command that creates a missing user and working directory and, for a computer, reads its vCPU, memory and disk (memory gets up to 15 seconds to reach its size, because a capsule from the warm pool is grown after it is handed out) |
| status | `GET /sessions/{id}`: ACTIVE is running, SUSPENDED or ERROR is stopped, gone or DESTROYED is missing |
| exec, bounded exec | `POST /sessions/{id}/exec` through a small Python wrapper: the command runs in the working directory as the template's user, is killed with its process group at the timeout, and its output is capped |
| terminate | `DELETE /sessions/{id}` (an absent capsule is a success) |

Failures come back as MagicMtn structured failures with a stable reason (`capsulate_no_capacity`,
`capsulate_unauthorized`, `capsulate_egress_unsupported`, ...) and, where it helps, what to do. They never carry the
API key or a response body.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for development, testing and packaging, and the [changelog](CHANGELOG.md) for
releases. This provider is licensed under [Apache 2.0](LICENSE).
