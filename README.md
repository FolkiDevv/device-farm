# device-farm

A device farm for coding agents: agents lease Android, Android TV, Windows, Linux desktop and
macOS devices through an MCP server, test their changes on them and hand them back. Devices run
as Nomad jobs on a few machines, each open to the farm on its own schedule.

Status: the broker and its MCP server work against Nomad, with an Android emulator template and
a fake device for tests. Node schedules and the `farm` CLI are not written yet.

## How it works

The broker (`crates/farm-broker`) sits between agents and Nomad. Agents talk to its MCP server;
only the broker talks to Nomad.

- **A lease is a Nomad job.** Each device type is a parameterized Nomad job, a *template*. A
  lease dispatches the template; the dispatched job is the lease, and its id is the lease id.
  The broker keeps no database: what Nomad cannot hold in the job (readiness time, renewals, the
  reason a lease ended) lives in Nomad Variables under `farm/leases/`. A broker restart loses
  nothing.
- **Leases are queued by Nomad.** When no node has room, the dispatched job waits in Nomad's
  queue and the broker reports why: `no_capacity`, `node_closed` (with the time the node opens),
  `node_down` or `no_matching_node`. A lease gives up when its wait time runs out.
- **A lease is ready when the device answers.** The template names the check: a TCP connect to
  a port, or a command run inside the task (for Android, `getprop sys.boot_completed`). Until
  then the lease is `starting`; a device that does not answer within the template's boot
  timeout ends the lease.
- **Leases are short.** The term starts when the device is ready. Agents may renew, up to a cap
  on the total. The broker stops the job when the term runs out.
- **Devices are disposable.** Device jobs never restart and never move. A device whose node goes
  away ends its lease as `lost`, and the broker stops the job so that it does not come back.
- **Nodes can be closed.** The owner closes a node for a time or until a moment, with a reason;
  the broker marks it ineligible in Nomad, lets running leases finish a grace period, and
  reopens it when the time is up. Agents see closed nodes and their reasons in `farm_status`.

## Running the broker

The image is `ghcr.io/<owner>/device-farm` (see `.github/workflows/image.yml`); it carries the
binary and the templates in `jobs/`. Configuration comes from the environment only. A variable
ending in `_FILE` instead of a value reads the value from that file, for tokens mounted as
secrets.

| Variable                  | Default                    | Meaning                                                                              |
| ------------------------- | -------------------------- | ------------------------------------------------------------------------------------ |
| `NOMAD_ADDR`              | required                   | Nomad HTTP API, such as `https://192.0.2.10:4646`. With TLS, the broker trusts the system roots; point `SSL_CERT_FILE` at the Nomad CA when it is private. |
| `NOMAD_TOKEN`             | none                       | Nomad ACL token (see below). Or `NOMAD_TOKEN_FILE`.                                  |
| `NOMAD_NAMESPACE`         | `default`                  | Namespace for templates, leases and variables. One broker per namespace: a broker stops leases of templates it has not loaded. |
| `FARM_AGENT_TOKEN`        | required                   | Bearer token for agents: MCP only. At least 24 characters. Or `FARM_AGENT_TOKEN_FILE`. |
| `FARM_OWNER_TOKEN`        | required                   | Bearer token for the owner: MCP and `/api`. Must differ from the agent token. Or `_FILE`. |
| `FARM_TEMPLATES_DIR`      | `/usr/share/farm-broker/jobs` in the image | Directory with `*.nomad.hcl` templates.                              |
| `FARM_TEMPLATE_VARS_DIR`  | none                       | Directory with `<template>.vars.hcl` files (see templates).                          |
| `FARM_LISTEN`             | `0.0.0.0:8080`             | Listen address.                                                                      |
| `FARM_ALLOWED_HOSTS`      | any                        | Comma-separated `Host` values the MCP endpoint accepts, such as `farm.example.com`. Set it when the broker is reachable from a browser. |
| `FARM_LEASE_DEFAULT`      | `30m`                      | Lease term when the agent names none.                                                |
| `FARM_LEASE_MAX`          | `1h`                       | Longest term one request or renewal may ask for.                                     |
| `FARM_LEASE_MAX_TOTAL`    | `2h`                       | Cap on a lease's whole life from readiness, renewals included.                       |
| `FARM_QUEUE_WAIT_DEFAULT` | `15m`                      | How long a lease waits for a node when the agent names no limit.                     |
| `FARM_QUEUE_WAIT_MAX`     | `2h`                       | Longest wait an agent may ask for.                                                   |
| `FARM_CLOSE_GRACE`        | `10m`                      | How long running leases continue on a node the owner closes.                         |
| `FARM_RECONCILE_INTERVAL` | `2s`                       | How often the broker reads the cluster state.                                        |
| `FARM_LOG`                | `info`                     | Log filter (`tracing` syntax). `FARM_LOG_FORMAT=json` for JSON logs.                 |

Durations take forms such as `90s`, `30m`, `1h 30m` or ISO 8601 (`PT2H`).

The broker registers every template at start and retries while Nomad is unreachable. Its Nomad
token needs, in the broker's namespace: `list-jobs`, `read-job`, `parse-job`, `submit-job`,
`dispatch-job`, `alloc-exec` (exec readiness checks; `alloc-node-exec` for `raw_exec` tasks),
and read, write, list and destroy on variables under `farm/*`; plus `node` write, to open and
close nodes.

`GET /healthz` answers 200 while the reconcile loop runs, 503 when it has stalled. Whether the
broker reaches Nomad is `nomad_reachable` in `farm_status`.

### Node addresses

Endpoints carry the address Nomad reports for the allocation. A node reached under another
address (NAT, several interfaces) sets it in its client configuration as node meta
`farm_address = "device-host.example.com"`; leases on that node then hand out that host.

### Network

The broker's tokens guard only the broker. Device ports (adb, VNC and the like) answer anyone
who reaches them, without credentials, so the nodes' dynamic ports must be reachable only from
the agents' network: a firewall, a VPN or a private interface, with `farm_address` on that
network. The broker serves plain HTTP; put it behind a TLS-terminating proxy or on such a
network, since bearer tokens travel with every request.

## MCP server

`POST /mcp`, streamable HTTP, with `Authorization: Bearer <agent token>`. Tools:

| Tool             | What it does                                                                                    |
| ---------------- | ----------------------------------------------------------------------------------------------- |
| `farm_status`    | Device types on offer, nodes (up, open or closed and why, until when), lease counts.           |
| `lease_device`   | Starts a lease for a device type and returns its lease id at once, without waiting for boot.    |
| `get_lease`      | A lease's state, why it waits, and endpoints once ready. Can wait for a change, up to 60 s.      |
| `renew_lease`    | Extends a ready lease, within the cap on its total life.                                        |
| `release_device` | Ends a lease and stops its device.                                                              |
| `list_leases`    | Leases, newest first, optionally of one holder and including ended ones.                        |

Agents pass a `holder` label (such as their task name) when leasing, to find their leases
later. A lease's `state` is `queued`, `starting`, `ready` or `ended`; its `reason` says why:

| State      | Reasons                                                                                                   |
| ---------- | --------------------------------------------------------------------------------------------------------- |
| `queued`   | `scheduling`, `no_capacity`, `node_closed` (with `next_open_at`), `node_down`, `no_matching_node`          |
| `starting` | `booting`                                                                                                 |
| `ended`    | `released`, `expired`, `queue_timeout`, `boot_timeout`, `boot_failed`, `lost`, `exited`, `node_closed`, `stopped_by_owner`, `stopped` |

## Owner API

Under `/api`, with `Authorization: Bearer <owner token>`; the agent token gets 403.

| Request                          | Body                                                       | Effect                                                         |
| -------------------------------- | ---------------------------------------------------------- | -------------------------------------------------------------- |
| `GET /api/status`                |                                                            | Same as `farm_status`.                                         |
| `GET /api/leases`                | query `holder`, `include_ended`                            | Same as `list_leases`.                                         |
| `POST /api/leases/release`       | `{"lease_id": "..."}`                                      | Ends any lease (`stopped_by_owner`).                           |
| `POST /api/nodes/{name}/close`   | `{"for": "2h"}` or `{"until": "<RFC 3339>"}`, `reason`, `grace`, `keep_leases` | Closes a node: no new leases; running ones end after the grace, unless `keep_leases`. Without `for`/`until` the node stays closed until opened. |
| `POST /api/nodes/{name}/open`    | optional `{"for": "1h"}` or `{"until": "..."}`             | Opens a node; with a time, the opening ends then.              |

The state of a closed or opened node lives in Nomad Variables under `farm/nodes/`, so it
survives broker restarts. A node's eligibility in Nomad follows it.

## Device templates

A template is a Nomad job file in `FARM_TEMPLATES_DIR`, named `<name>.nomad.hcl`; it is a plain
Nomad job that the broker registers and dispatches. Values that depend on the installation
(image tags, node classes, sizes) are HCL2 variables; the broker reads them from
`<FARM_TEMPLATE_VARS_DIR>/<name>.vars.hcl` when that file exists. Commit only
`<name>.vars.example.hcl` with fictional values. `jobs/android.nomad.hcl` is the reference
template; `jobs/testing/fake-device.nomad.hcl` is the fake device the tests use.

The job must be:

- `type = "batch"`, with one `group` of `count = 1`;
- `parameterized`, with `payload` other than `"required"`, accepting the dispatch meta keys
  the broker sets (`farm_holder`, `farm_duration`, `farm_max_total`, `farm_wait_until`) in
  `meta_required` or `meta_optional`, and requiring no other keys;
- never restarted or moved: `restart { attempts = 0, mode = "fail" }` and
  `reschedule { attempts = 0, unlimited = false }` on the group.

The farm-specific parts are keys in the job's `meta` block:

| Key                   | Required          | Meaning                                                                                        |
| --------------------- | ----------------- | ---------------------------------------------------------------------------------------------- |
| `farm_device`         | yes               | Device type agents ask for: lowercase letters, digits, `-`. Several templates may offer one type. |
| `farm_arch`           | no                | Device architecture, such as `x86_64` or `arm64`; agents may ask for it.                       |
| `farm_gpu`            | no                | `true` when the device gets a real GPU. Default `false`.                                       |
| `farm_preference`     | no                | Integer; among templates matching a request the highest is used. Default 0.                    |
| `farm_description`    | no                | One line shown to agents.                                                                      |
| `farm_endpoints`      | yes               | Comma-separated port labels of the group `network` handed to agents, such as `adb,vnc`.        |
| `farm_hint_<label>`   | no                | How to connect to that endpoint; `{host}`, `{port}` and `{address}` (`host:port`) are filled in. |
| `farm_ready`          | yes               | `tcp` or `exec`: how the broker decides the device has booted.                                 |
| `farm_ready_port`     | for `tcp`         | Port label that must accept a TCP connection.                                                  |
| `farm_ready_task`     | for `exec`        | Task to run the check command in.                                                              |
| `farm_ready_command`  | for `exec`        | Command as a JSON array, written with `jsonencode([...])`. It must exit 0.                     |
| `farm_ready_output`   | no, for `exec`    | Exact output (trimmed) the command must print, such as `1`.                                    |
| `farm_boot_timeout`   | no                | Longest time from placement to readiness, image pull included. Default `10m`.                  |

The broker refuses to start when a template breaks these rules, and names the file and the
rule. Nomad packs devices on nodes by their `resources`, so a template's `memory` and `cpu` are
the farm's capacity model: measure them on a real node.

## Development

A change is done when the checks in [AGENTS.md](AGENTS.md#checks) pass. The integration tests
run the broker against a real Nomad agent in dev mode with the fake device; they are ignored by
default and need a `nomad` binary (`NOMAD_BIN`, or `nomad` on `PATH`):

```sh
cargo test -p farm-broker --test nomad -- --ignored --test-threads=1
```

CI runs them with the Nomad version pinned in `.github/workflows/ci.yml`.

## License

[PolyForm Noncommercial License 1.0.0](LICENSE.md).
