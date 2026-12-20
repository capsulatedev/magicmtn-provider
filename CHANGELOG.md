# Changelog

## 0.1.1

- A command that closes its output and error streams and keeps running is now stopped with its process group at its
  timeout and reported as timed out. Before, the exec wrapper stopped watching the clock once both streams closed: the
  command kept running, and the exec either ended a few seconds past its timeout with an unknown outcome or, when the
  command finished in that margin, reported success. Reported by the MagicMtn maintainer.

## 0.1.0

First release, on the MagicMtn provider SDK 0.1.0 (credentialed protocol 4).

- Sandboxing on Capsulate: create, computer create, status, exec, bounded exec and terminate. Each MagicMtn computer is
  a Capsulate capsule, a KVM virtual machine with its own kernel.
- Images map to Capsulate templates. A stock template such as `ubuntu-22.04-headless` works as it is: commands run as
  the `sandbox` user (uid 10001) in `/workspace`, both created when the computer starts.
- Egress: unrestricted, or restricted with no destinations (offline). Lists of exact destinations are refused before
  anything starts.
- Computer offerings `capsulate-1c2g`, `capsulate-2c4g` and `capsulate-4c8g`, each with a 39 GiB disk.
- Packages for x86-64 and ARM64 Linux and Apple Silicon macOS.
- Licensed under Apache 2.0.
