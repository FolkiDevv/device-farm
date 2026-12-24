# AGENTS.md

A device farm for coding agents. An agent leases a device (Android, Android TV, iOS Simulator,
Windows, Linux desktop, macOS), gets addresses to reach it (`adb`, SSH, VNC), tests its change and
releases it. Nomad schedules device jobs across a few home machines; this repository holds the
product, never a particular deployment.

## Layout

- `crates/farm-broker`: the broker. Leases, deadlines, boot tracking, node schedules, and the
  MCP server embedded in it, served over HTTP.
- `crates/farm-cli`: the `farm` binary for the owner (`farm nodes`, `farm node pause`, `farm node
  open`, `farm node resume`) and the owner API client the broker's integration tests reuse.
- `jobs/`: device templates (`*.nomad.hcl`, format in README.md) and `*.vars.example.hcl`
  files; `jobs/testing/` holds the fake device for tests, kept out of the image.
- `images/`: device images the templates run. The image workflow publishes `linux-desktop`
  next to the broker; `android-emulator` (Android TV, and a phone with Google Play) holds Android
  SDK components that may not be redistributed, so CI only builds it and nodes build their own
  (`images/android-emulator/build.sh`).
- `jobs/macos.nomad.hcl` and `jobs/ios.nomad.hcl` embed the same VM runner (`run.py`), since Nomad's
  parse API reads no files: change both copies; a test in `template.rs` compares them.
- `skills/device-farm`: the skill agents load to lease and use devices (install in README.md).

The broker keeps its modules under `src/app/` with `pub(super)` items: `unreachable_pub` and
clippy's `redundant_pub_crate` both apply, and this layout satisfies both. Integration tests
wrap their helpers in a module for the same reason.

## Language

Every artifact is in English: code, comments, docs, commit messages, PR descriptions, issues and
review comments, whatever language the conversation is in.

## Public repository hygiene

This repository is public; the deployment lives in a separate private repository. Every value
that describes a real installation comes from environment variables or mounted files at runtime,
and code carries no defaults built from real data.

Content that stays out of every file and commit:

- addresses, hostnames and domains;
- node schedules (they reveal when the house is empty or asleep);
- tokens, keys and passwords;
- usernames and paths containing them;
- hardware models and sizes;
- Windows and macOS images and license keys (commit the preparation scripts only).

Examples use fictional values: `192.0.2.0/24` (or `198.51.100.0/24`, `203.0.113.0/24`) and
`example.com`, in files named `*.example.*`. Their real counterparts are gitignored. `gitleaks`
runs on every push with `.gitleaks.toml`, which also flags private and CGNAT IPv4 addresses.

## Design invariants

- Agents reach only the broker's MCP server, never Nomad. The broker starts jobs from predefined
  templates only: Nomad clients on personal machines run raw processes, so submitting an
  arbitrary job would mean arbitrary commands on those machines.
- Two broker tokens: the agent token (lease and read) and the owner token (node control, used by
  `farm`). Owner operations stay off the MCP surface; agents can only read node state.
- The broker has no database. A lease is a running Nomad job plus its metadata.
- `lease_device` returns a lease id at once; readiness and queue reasons come from `get_lease`.
  Tool calls are time-limited, and a device boots in minutes.
- Devices are disposable: each lease starts from a clean image, and a lease lost with its node is
  marked lost, never rescheduled.

## Checks

A change is done when all of these pass; CI runs the same set:

```sh
cargo fmt --all
taplo fmt
cargo lint            # clippy, alias in .cargo/config.toml, warnings are errors
cargo test --workspace --all-targets --all-features --locked
cargo test -p farm-broker --test nomad --locked -- --ignored --test-threads=1  # needs nomad
cargo deny check
gitleaks dir .
```

Lints are strict on purpose (`[workspace.lints]` in `Cargo.toml`). Fix the code; when a lint is
wrong for one spot, put `#[expect(lint, reason = "...")]` on the narrowest item. Workspace lint
levels change only as a deliberate decision agreed with the owner. Panicking macros and
`unwrap`/`expect` are linted outside tests: return errors.
