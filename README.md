# device-farm

A device farm for coding agents: agents lease Android, Android TV, iOS Simulator, Windows, Linux
desktop and macOS devices through an MCP server, test their changes on them and hand them back. Devices run
as Nomad jobs on a few machines, each open to the farm on its own schedule.

Status: the broker and its MCP server work against Nomad, with templates for Android (in a
container, as a process on a Windows node with a GPU, or arm64 on a macOS node), an Android
phone with Google Play, Android TV, Linux desktop, Windows, macOS and iOS Simulator devices (see
[Device types](#device-types)) and a fake device for tests. Nodes
open and close on a weekly schedule, and the owner overrides it with the `farm` CLI.

## How it works

The broker (`crates/farm-broker`) sits between agents and Nomad. Agents talk to its MCP server;
only the broker talks to Nomad.

- **A lease is a Nomad job.** Each device type is a parameterized Nomad job, a *template*. A
  lease dispatches the template; the dispatched job is the lease, and its id is the lease id.
  The broker keeps no database: what Nomad cannot hold in the job (readiness time, renewals, the
  reason a lease ended) lives in Nomad Variables under `farm/leases/`. A broker restart loses
  nothing.
- **Several templates may offer one device type**, such as Android in a container and Android
  on a node with a GPU. A request matches them by architecture and GPU; the broker takes the
  most preferred one that an open node can start at once (up, able to run it, with its memory
  free), else the most preferred one that some node can run at all (closed, full or down: it
  queues there), else the most preferred one. Among equals, templates without a GPU come
  first, so a request that does not ask for a GPU takes a GPU node only when the others are
  full, closed or down. A template may serve only requests that name its architecture
  (`farm_arch_required`), such as arm64 Android, which runs apps built for x86_64 only not at
  all: a request without `arch` never gets it.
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
- **Nodes open on a schedule.** Each node has weekly windows ([Node schedules](#node-schedules));
  outside them the broker marks it ineligible in Nomad, so no device starts there, and stops
  leases still running once a grace period has passed. The owner overrides the schedule for a
  while with `farm node pause` and `farm node open`. Agents see each node's state, what decides
  it and when it changes in `farm_status`.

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
| `FARM_SCHEDULE_FILE`      | none                       | Node schedule file ([Node schedules](#node-schedules)). Without it every node is open. |
| `FARM_CLOSE_GRACE`        | `10m`                      | How long running leases continue on a node the owner closes.                         |
| `FARM_RECONCILE_INTERVAL` | `2s`                       | How often the broker reads the cluster state.                                        |
| `FARM_LOG`                | `info`                     | Log filter (`tracing` syntax). `FARM_LOG_FORMAT=json` for JSON logs.                 |

Durations take forms such as `90s`, `30m`, `1h 30m` or ISO 8601 (`PT2H`).

The image carries the system time zone database (`tzdata`) for schedules; rebuilding the image
picks up its updates.

The broker reads its templates and their values first: a file it cannot read stops it at once.
Then it listens, and registers the templates in Nomad in the background, retrying every 5 s
while Nomad is unreachable; a template Nomad rejects stops it.

Its Nomad token needs, in the broker's namespace: `list-jobs`, `read-job`, `parse-job`,
`submit-job`, `dispatch-job`, `alloc-exec` (exec readiness checks; `alloc-node-exec` for
`raw_exec` tasks), and read, write, list and destroy on variables under `farm/*`; plus `node`
write, to open and close nodes. With a schedule the broker owns every node's eligibility: it
flips it back on its next pass when someone changes it in Nomad by hand, so pause nodes with
`farm` instead. Draining a node in Nomad still wins until the drain ends.

`GET /healthz` needs no token and tells whether the process is alive, so a watchdog does not
restart a broker that only waits for Nomad:

| Broker                                     | `/healthz`                                                                 | `/mcp` and `/api`                                                                      |
| ------------------------------------------ | -------------------------------------------------------------------------- | -------------------------------------------------------------------------------------- |
| starting (registering templates in Nomad) | 200, `"state": "starting"`; `nomad_reachable` is `false` once an attempt failed | 503 with `Retry-After: 5`: the broker is starting, and whether Nomad is reachable yet |
| ready                                      | 200, `"state": "ready"`; 503 when the reconcile loop has stalled          | served                                                                                 |
| failed to start (the process is exiting)   | 503, `"state": "failed"`                                                   | 503                                                                                    |

Once the broker is ready, whether it reaches Nomad is `nomad_reachable` in `farm_status`.

### Node addresses

Endpoints carry the address Nomad reports for the allocation. A node reached under another
address (NAT, several interfaces) sets it in its client configuration as node meta
`farm_address = "device-host.example.com"`; leases on that node then hand out that host.

### Network

The broker's tokens guard only the broker. Most device ports (adb, the phone's VNC) answer
anyone who reaches them, without credentials, and the rest ask only for a lease secret that every
agent can read (see [Access](#access)). So the nodes' dynamic ports must be reachable only from
the agents' network: a firewall, a VPN or a private interface, with `farm_address` on that
network. The broker serves plain HTTP; put it behind a TLS-terminating proxy or on such a
network, since bearer tokens travel with every request.

## Node schedules

Nodes are personal machines that the farm may use only at certain hours. `FARM_SCHEDULE_FILE`
names a YAML file with those hours; the broker reads it at startup and refuses to start, naming
the file, node and window, when it is invalid. Changing the schedule means editing the file and
restarting the broker. `schedule.example.yaml` is a complete example; the real file belongs with
the deployment (`schedule.yaml` is gitignored).

```yaml
timezone: Europe/Berlin # IANA name; window times are wall-clock times there
close_margin: 15m       # new leases stop this long before a window ends
grace: 10m              # running leases continue this long after it ends
nodes:
  node-a:
    windows:
      - { days: mon-sun, from: "00:00", to: "24:00" } # round the clock
  node-b:
    windows:
      - { days: mon-thu, from: "20:30", to: "07:30" } # through midnight
      - { days: "fri-sun", from: "00:00", to: "24:00" }
  node-c:
    windows: [] # never open by schedule
```

- All four top-level keys are required; unknown keys are errors.
- `days` takes `mon` … `sun` (or full names), ranges (`mon-fri`, and `fri-mon` wraps past
  Sunday) and comma-separated lists (`mon,wed-fri`). A window belongs to the day it starts on.
- `from` and `to` are `HH:MM` or `HH:MM:SS`. When `to` is not after `from`, the window runs
  through midnight into the next day. `to: "24:00"` is the end of the day, so `00:00`–`24:00`
  is a whole day; equal `from` and `to` are rejected.
- Windows that touch or overlap join into one opening: `mon-sun 00:00-24:00` never closes, and
  a night window ending at `07:30` followed by a day window starting at `07:30` has no gap.
- Every opening, after joining, must last longer than `close_margin`; otherwise the node would
  only ever be `closing` there and never take a lease, so the file is rejected. Lengths are
  wall-clock lengths: on a daylight saving change one occurrence may be an hour shorter.
- Daylight saving changes follow the usual rule: a time skipped by a gap moves forward by the
  gap's length (`02:30` becomes `03:30` on the spring change), and a time that occurs twice
  means its first occurrence.
- **Every node the farm should use must be listed.** A node that Nomad knows but the file
  leaves out stays closed, with the reason "not in the schedule file". A client that joins the
  cluster unannounced is someone's machine and gets no devices until the owner lists it. Names
  in the file that Nomad does not know (often a typo, which leaves the real node out) and nodes
  the file leaves out are logged once and listed under `warnings` in `farm_status` and at the
  end of `farm nodes`.

Without a schedule file every node is open, as before schedules existed; only manual closes
and Nomad-side drains close a node.

Turning a schedule on (or restarting the broker with a new file) never stops running devices
without warning. A device whose deadline had already passed when the broker started (its node
is closed by the new schedule, has `windows: []`, is left out of the file, or was closed by its
schedule while no broker ran) gets `grace` from the broker's start: agents see `node_closed`
and `ends_at` and can wrap up. Restarts cannot stretch this without end: only devices still
past their deadline get it, a broker that stays up for `grace` stops them, and a device never
outlives its own lease term (`renewable_until`). A restart before the deadline keeps it.

### What happens at the edges of a window

The broker checks every node on each reconcile pass (`FARM_RECONCILE_INTERVAL`, 2 s by
default), so switches happen within seconds of the boundary. A node is in one of three states:

| State     | When                                                           | New leases | Running leases                      |
| --------- | -------------------------------------------------------------- | ---------- | ----------------------------------- |
| `open`    | inside a window, more than `close_margin` before its end        | start      | run                                 |
| `closing` | inside a window, less than `close_margin` before its end        | wait       | run                                 |
| `closed`  | outside every window                                           | wait       | end `grace` after the window ended  |

- **The window opens**: the node becomes eligible and leases waiting for it start.
- **`close_margin` before the end**: the node becomes ineligible; leases on it keep running.
- **The window ends**: leases on the node show `reason: node_closed`, `ends_at` (the end of
  the grace) and `next_open_at`, and their message says the node is closed by its schedule.
- **`grace` after the end**: the broker stops them; they end as `node_closed`, again with the
  next opening.

A lease waiting in the queue names the nearest opening of a node that can run its device
(`next_open_at`), judged from the template's datacenters, node pool, drivers and constraints.

### Manual overrides

The owner overrides a node's schedule for a limited time with the `farm` CLI (or the owner API
below). A manual command always beats the schedule; when it runs out, the node follows its
schedule again.

- `farm node pause` closes the node now: no new leases, and running ones end after the grace
  (`FARM_CLOSE_GRACE` unless the command gives `--grace`). A pause only ever shortens leases:
  they still end no later than the hours would end them (the end of the window, or of an
  owner's opening the pause interrupts, plus `grace`), so `--keep-leases` means "do not stop
  them before the hours would", and a longer `--grace` than that is cut to it. A pause over an
  opening (or in the grace after one) interrupts it: when the pause lapses first, the opening
  holds again until its end. When a pause lapses, leases go back to the hours' deadline.
- `farm node open` opens it outside the schedule until a time. If the schedule is closed then,
  the node closes as at the end of a window: `close_margin` before, `grace` after, counted from
  the end of the opening. An opening that runs into a window joins it.
- `farm node resume` drops a command early. Ending an opening this way counts as its end: leases
  on a node the schedule keeps closed get the grace from that moment. An opening that already
  ran out is left as it is, so its leases keep the grace from its end. Resuming a pause that
  interrupted an opening ends that opening the same way. Dropping any other pause gives leases
  the schedule's deadline, which is never earlier than the pause's.

A command lives in a Nomad variable under `farm/nodes/`, and everything else follows from the
schedule and the clock. A broker restart at any moment therefore loses no command and stops no
lease early: after a restart mid-window, leases keep running; after a restart during a grace,
the deadline is still the window's end (or the command's end) plus the grace.

## MCP server

`POST /mcp`, streamable HTTP, with `Authorization: Bearer <agent token>`. Tools:

| Tool             | What it does                                                                                    |
| ---------------- | ----------------------------------------------------------------------------------------------- |
| `farm_status`    | Device types on offer, nodes and lease counts (see below).                                      |
| `lease_device`   | Starts a lease for a device type and returns its lease id at once, without waiting for boot.    |
| `get_lease`      | A lease's state, why it waits, and endpoints once ready. Can wait for a change, up to 60 s.      |
| `renew_lease`    | Extends a ready lease, within the cap on its total life.                                        |
| `release_device` | Ends a lease and stops its device.                                                              |
| `list_leases`    | Leases, newest first, optionally of one holder and including ended ones.                        |

`get_lease` with `wait_seconds` holds the call while the lease is `queued` or `starting` and
answers as soon as it is `ready` or `ended`, or when the wait runs out. On a lease that is already
`ready` it answers at once: it does not wait for the lease to end, or for a `node_closed`
reason to appear. A client watching a ready lease should pause between calls; `expires_at`, or
`ends_at` once its node closes, says when it ends.

Each node in `farm_status` has `up` (connected to Nomad), `state` (`open`, `closing` or
`closed`; `open` is true only for `open`), `control` (what decides it: `schedule`, `manual`,
`default` without a schedule, or `nomad` for a drain or a hand-set eligibility), `closed_reason`,
`next_change_at` (the next state change), `closes_at` and `opens_at`, `leases_end_at` while
closed, free memory and running devices.

Agents pass a `holder` label (such as their task name) when leasing, to find their leases
later. A lease's `state` is `queued`, `starting`, `ready` or `ended`; its `reason` says why:

| State      | Reasons                                                                                                   |
| ---------- | --------------------------------------------------------------------------------------------------------- |
| `queued`   | `scheduling`, `no_capacity`, `node_closed` (with `next_open_at`), `node_down`, `no_matching_node`          |
| `starting` | `booting`                                                                                                 |
| `ready`    | none, or `node_closed` when its node has closed: it ends at `ends_at`; `next_open_at` says when the node reopens |
| `ended`    | `released`, `expired`, `queue_timeout`, `boot_timeout`, `boot_failed`, `lost`, `exited`, `node_closed` (with `next_open_at`), `stopped_by_owner`, `stopped` |

### Agent skill

`skills/device-farm` is a skill that walks an agent through a lease, from `farm_status` to
release, and through connecting to each device type; its description makes agents load it when a
change must run on a device. Install it per user by copying the folder into each agent's
skills directory: Claude Code reads `~/.claude/skills`, Codex `~/.codex/skills`, and Antigravity
under T3 Code `~/.gemini/config/skills`.

```sh
for d in ~/.claude/skills ~/.codex/skills ~/.gemini/config/skills; do
  [ -d "$d" ] && rm -rf "$d/device-farm" && cp -R skills/device-farm "$d/"
done
```

Agents get the `farm` MCP server separately, from their client's MCP settings.

## Dashboard

Open `/dashboard` on the central broker over HTTPS and enter the owner token.
The page keeps the token in memory until disconnect or reload. It polls
`/api/status`, `/api/metrics`, `/api/leases` and `/healthz` every five seconds.
If a reverse proxy restricts paths, allow those routes on the owner-facing origin.
Open [the standalone mockup](crates/farm-broker/src/app/dashboard.example.html)
as a local file for a simulated farm without credentials.

The broker queries Nomad's `/v1/client/stats` through the existing server connection
with `node:read`. Samples are collected on demand outside the scheduling loop.
CPU is the average across logical processors. RAM in use is host total minus available,
while RAM for new jobs accounts for Nomad reservations and allocations. Disk usage is
for the filesystem holding the allocation directory. GPU and VRAM appear only when
Nomad already reports the corresponding device statistics. Missing readings show
as dashes. The lease chart counts active leases per node, with a separate group for
unassigned requests. Select a node to open its lease details.

Use **Open**, **Pause** or **Resume** on a node card to apply a manual override
through the owner API. Allow the corresponding POST routes on the owner proxy.
Pause defaults to keeping existing lease deadlines. Choose the broker grace period
or specify minutes to stop running leases sooner. End times use the browser's
local time. The standalone demo simulates overrides without contacting the broker
or stopping devices.

## Owner API

Under `/api`, with `Authorization: Bearer <owner token>`; the agent token gets 403. The `farm`
CLI uses it.

| Request                          | Body                                                       | Effect                                                         |
| -------------------------------- | ---------------------------------------------------------- | -------------------------------------------------------------- |
| `GET /api/status`                |                                                            | Same as `farm_status`.                                         |
| `GET /api/metrics`               |                                                            | Host samples keyed by node name. Unreachable nodes are omitted. |
| `GET /api/leases`                | query `holder`, `include_ended`                            | Same as `list_leases`.                                         |
| `POST /api/leases/release`       | `{"lease_id": "..."}`                                      | Ends any lease (`stopped_by_owner`).                           |
| `POST /api/nodes/{name}/close`   | `{"for": "2h"}` or `{"until": "<RFC 3339>"}`, `reason`, `grace`, `keep_leases` | Closes a node: no new leases; running ones end after the grace, unless `keep_leases`, and never later than the schedule ends them. Without `for`/`until` the node stays closed until opened or resumed. |
| `POST /api/nodes/{name}/open`    | `{"for": "1h"}` or `{"until": "..."}`                      | Opens a node until then. Without a schedule file the time may be left out: the node opens for good. |
| `POST /api/nodes/{name}/resume`  |                                                            | Drops the node's override: it follows its schedule again.      |

Each reply is the farm status after the change.

## The `farm` CLI

`farm` is the owner's tool; agents never get it or the owner token. Install it from a checkout
with a Rust toolchain (`rust-toolchain.toml` pins the version):

```sh
cargo install --locked --path crates/farm-cli
```

It reads the broker's address from `FARM_URL` and the owner token from `FARM_OWNER_TOKEN` (or a
file named by `FARM_OWNER_TOKEN_FILE`). It trusts the system's certificate authorities; for a
broker whose certificate comes from a private CA, `FARM_CA_FILE` names a PEM file with that CA,
trusted in addition. It honours `HTTPS_PROXY` and `NO_PROXY`:

```sh
export FARM_URL=https://farm.example.com
export FARM_OWNER_TOKEN_FILE=~/.config/farm/owner.token
export FARM_CA_FILE=~/.config/farm/ca.pem   # only for a private CA

farm nodes                                  # every node: up, state, who decides, next change
farm nodes --json                           # the broker's status as JSON
farm node pause node-b --for 2h             # close now for two hours
farm node pause node-b --until 18:00 --reason "need the whole machine" --grace 5m
farm node open node-c --until 23:00         # open outside the schedule until 23:00
farm node open node-c --for 3h
farm node resume node-c                     # back to the schedule now
```

Times are local to the machine running `farm`: `23:00` is the next time the clock shows it,
`2026-05-01 23:00` a local date and time, or RFC 3339 with an offset. Durations are `30m`, `2h`,
`1h 30m`. `pause` and `open` need `--for` or `--until`. `farm nodes` prints a table:

```text
NODE    UP   STATE    BY        NEXT CHANGE                         DEVICES  NOTE
node-a  yes  open     schedule  -                                   2
node-b  yes  closing  schedule  Thu 2026-05-07 07:30 (in 12m)       1        closing: its schedule window ends at …
node-c  no   closed   manual    Thu 2026-05-07 23:00 (in 15h 42m)   0        closed by the owner: need the whole machine
```

A 401 means the token is wrong; a 403 means it is a valid token but not the owner's.

## Device templates

A template is a Nomad job file in `FARM_TEMPLATES_DIR`, named `<name>.nomad.hcl`; it is a plain
Nomad job that the broker registers and dispatches. Values that depend on the installation
(image tags, node classes, sizes) are HCL2 variables; the broker reads them from
`<FARM_TEMPLATE_VARS_DIR>/<name>.vars.hcl`. A template without such a file uses its defaults
(the broker logs it). A values directory that is set but missing, a values file the broker
cannot read (permissions, not UTF-8) and one Nomad cannot parse all stop the broker at start:
falling back to the defaults would start devices from a different image or profile. The user
the broker runs as needs search (`x`) permission on the directory and read permission on its
files. Commit only `<name>.vars.example.hcl` with fictional values. `jobs/android.nomad.hcl`
is the reference template; `jobs/testing/fake-device.nomad.hcl` is the fake device the tests
use.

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
| `farm_arch_required`  | no                | `true`: only requests that name `farm_arch` get this template, never those without `arch`. Default `false`. `farm_status` shows it as `arch_required`. |
| `farm_gpu`            | no                | `true` when the device gets a real GPU. Default `false`.                                       |
| `farm_preference`     | no                | Integer; templates matching a request are tried highest first (see [How it works](#how-it-works)). Default 0. |
| `farm_description`    | no                | One line shown to agents.                                                                      |
| `farm_endpoints`      | yes               | Comma-separated port labels of the group `network` handed to agents, such as `adb,vnc`.        |
| `farm_hint_<label>`   | no                | How to connect to that endpoint; `{host}`, `{port}`, `{address}` (`host:port`) and `{alloc_id}` are filled in. The allocation id is a random UUID Nomad makes for each lease, which the task sees as `NOMAD_ALLOC_ID`: a template can use it as the lease secret, a password for the device. Listings (`list_leases`, `GET /api/leases`) show a placeholder in its place. |
| `farm_ready`          | yes               | `tcp` or `exec`: how the broker decides the device has booted.                                 |
| `farm_ready_port`     | for `tcp`         | Port label that must accept a TCP connection.                                                  |
| `farm_ready_task`     | for `exec`        | Task to run the check command in.                                                              |
| `farm_ready_command`  | for `exec`        | Command as a JSON array, written with `jsonencode([...])`. It must exit 0.                     |
| `farm_ready_output`   | no, for `exec`    | Exact output (trimmed) the command must print, such as `1`.                                    |
| `farm_boot_timeout`   | no                | Longest time from placement to readiness, image pull included. Default `10m`.                  |

The broker refuses to start when a template breaks these rules, and names the file and the
rule. Nomad packs devices on nodes by their `resources`, so a template's `memory` and `cpu` are
the farm's capacity model: measure them on a real node.

## Device types

The templates in `jobs/` ship in the broker image. Each runs a Docker container on a Linux
x86_64 node, except `android-windows`, a process on a Windows node, and `android-macos`, `macos`
and `ios`, processes on a macOS node with Apple silicon; the address in a lease's endpoints is the
node's (or its `farm_address`).

| Device          | Template                  | Image                                                  | Endpoints                       |
| --------------- | ------------------------- | ------------------------------------------------------ | ------------------------------- |
| `android`       | `android.nomad.hcl`       | [`budtmo/docker-android`](https://github.com/budtmo/docker-android) | `adb`, `vnc` (unless `vnc = false`) |
| `android-play`  | `android-play.nomad.hcl`  | built on each node from `images/android-emulator`, never published | `adb`, `vnc` (unless `vnc = false`) |
| `android-tv`    | `android-tv.nomad.hcl`    | built on each node from `images/android-emulator`, never published | `adb`, `vnc` (unless `vnc = false`) |
| `linux-desktop` | `linux-desktop.nomad.hcl` | built from `images/linux-desktop`                      | `ssh`, `vnc`                    |
| `windows`       | `windows.nomad.hcl`       | built on each node from `images/windows`, never published | `ssh`, `rdp`                 |
| `android` (GPU) | `android-windows.nomad.hcl` | the Android SDK on a Windows node, never pulled      | `adb`                           |
| `android` (arm64) | `android-macos.nomad.hcl` | the Android SDK on a macOS node, never pulled        | `adb`                           |
| `macos`         | `macos.nomad.hcl`         | a reference VM built on each node from Apple's restore image, never published | `ssh` |
| `ios`           | `ios.nomad.hcl`           | a second reference VM: the `macos` one with Xcode and a simulator, never published | `ssh` |

`vnc` is always noVNC: open `http://<address>/?autoconnect=true` in a browser; the Google
Play, Android TV and Linux desktop screens ask for a user and the lease secret. The image workflow publishes the
Linux desktop image with the broker, as `ghcr.io/<owner>/device-farm-linux-desktop`, tagged like
the broker; pin the tag or digest in the template's `image` variable. The Google Play
and Android TV images are never published: each node builds its own (see
[Android TV](#android-tv)).

### Android

An Android 14 phone emulator (`Samsung Galaxy S10` profile by default). Agents run
`adb connect <address>`. Variables: `image`, `device_profile`, `vnc`, `emulator_args` (passed
as the image's `EMULATOR_ADDITIONAL_ARGS`, such as `-cores 4`; a larger guest, `-memory`, needs
`memory` raised by as much), `memory`, `cpu`,
`boot_timeout`, `node_class`. With `vnc = false` the lease has no `vnc` endpoint and the
emulator runs without a window.

### Android with a GPU (Windows node)

`android-windows.nomad.hcl` offers `android` with `gpu: true`: an Android 14 phone emulator
that renders with the node's own GPU (`-gpu host`), which an emulator in a container on a VM
cannot. It runs as a plain process (`raw_exec`) from the Android SDK installed on a Windows
x86_64 node, under the Windows Hypervisor Platform. Agents run `adb connect <address>`; there is
no screen endpoint (`adb exec-out screencap -p` takes a screenshot). Agents that ask for a GPU
get only this template; agents that do not ask get it when the container nodes cannot start an
Android device at once.

The guest has no network: the emulator's user-mode network runs on the node itself, where the
guest's host alias is the node's loopback (its adb server and every local service) and any other
address is the node's LAN and VPN, so the template turns it off (`restrict=on` for Wi-Fi and the
radio). Apps that need the internet are tested on the container `android`. adb does not use the
guest network.

Each lease gets its own AVD, adb key and data in the task directory, boots cold with wiped
data, and leaves nothing behind: Nomad deletes the directory with the allocation, and stopping
the task stops the emulator and its children. The emulator listens on 127.0.0.1 only;
after boot, the task relays the `adb` port on the node's `network_interface` to it. The
emulator serves one adb client at a time, so the template keeps every other adb server off it:
its ports are outside the range a local adb server scans (5555-5585), and it registers on a
port of the lease's own that only hangs up (an emulator registers with the adb server on
`ANDROID_ADB_SERVER_PORT`, 5037 by default, and starts one there when none answers, which then
holds the device). Once an agent's adb server connects, a second agent cannot; `adb disconnect`
frees the device. The system image has `ro.adb.secure=0`: any adb key connects.

The node needs:

- the Nomad client running in the signed-in user's session, such as a scheduled task at logon
  that runs `nomad agent` under `conhost.exe --headless` (no console window): a service runs in
  session 0, without the GPU;
- `raw_exec` enabled (`plugin "raw_exec" { config { enabled = true } }`), and nothing else the
  node user would not run by hand: a Nomad token that may submit jobs runs any command there;
- node meta `farm_gpu = "true"` and `farm_android_sdk`, the SDK root holding `emulator`,
  `platform-tools` and the system image the template names (`system_image`); a dedicated SDK keeps
  the node user's own updates and emulators apart. Install it with `sdkmanager --sdk_root=<root>
  emulator platform-tools "system-images;android-34;google_apis;x86_64"`, licenses accepted;
- the Windows Hypervisor Platform (`emulator -accel-check` says WHPX is usable);
- `network_interface` on the agents' network: the relay listens on that interface's address
  only. Whatever reaches that address reaches the device, so let only agents in, with the VPN's
  access rules or the node's firewall (dynamic ports, 20000-32000 by default);
- the broker's Nomad token with `alloc-node-exec`: the readiness check is an exec into a
  `raw_exec` task (it reads `local\ready`, which the task writes once the device has booted and
  the relay listens).

Variables: `system_image`, `android_version`, `guest_memory`, `guest_cpus`, `screen`
(`WIDTHxHEIGHT@DENSITY`), `emulator_args`, `memory`, `cpu`, `disk`, `boot_timeout`,
`preference`. Nomad does not cap a `raw_exec` task's memory on Windows, so `memory` is only what
Nomad packs by: measure it on the node.

Measured on a node with a discrete GPU (emulator 37.3, Android 14 `google_apis` image,
4 GB guest: the emulator raises a smaller `guest_memory` to that): the guest's renderer is the
host GPU (`dumpsys SurfaceFlinger`: `Android Emulator OpenGL ES Translator (<the GPU>)`) and
the GPU driver lists the emulator among its processes, with the Nomad client started at
logon. Two leases at once were ready about 2 minutes after the request; one emulator peaked at
4.9 GB working set and 5.9 GB committed under `monkey`, so `memory` is 5120; its task directory
took 4.1 GB. Through the relay, `adb pull` moved 38 MB in under a second.

### Android TV

Android 14 TV in the same emulator, 1080p, from the newest Android TV system image Google
publishes for x86 hosts (`system-images;android-34;android-tv;x86`; newer TV images exist only
for arm64). The image of `budtmo/docker-android` holds only the phone system image and knows no
TV profiles, so `images/android-emulator` is an image of its own: the emulator, platform-tools and the
TV system image (or the Google Play one, see [below](#android-with-google-play)), each pinned by
SHA-256, with a TigerVNC X server and noVNC for the screen.

The image is built on each node and never published. The emulator, platform-tools and the
system image come under the
[Android Software Development Kit License Agreement](https://developer.android.com/studio/terms),
which does not allow redistributing them. Building the image downloads them from Google, and
accepting that license is the node operator's act:

```sh
# On the node, in a checkout of this repository, after reading the license:
ACCEPT_ANDROID_SDK_LICENSE=yes images/android-emulator/build.sh tv   # localhost/device-farm-android-tv:local
```

The build downloads about 1.5 GB and needs about 15 GB of free disk; the image takes 10.2 GB.
The template's default `image` is that local tag. Nomad's Docker driver uses an image it finds
on the node without pulling it, as long as the tag is not `latest` and `force_pull` is off; the
`localhost/` name makes a node without the image fail the lease at once instead of pulling an
image of that name from Docker Hub. Nomad must not garbage-collect it either (see
[Node requirements](#node-requirements)). To update, rebuild under the same tag (running leases
keep the old image) or under a new one set in `android-tv.vars.hcl`. CI builds the image to
check it, and never pushes or caches it.

The TV system image is a release build that requires adb authorization, and the emulator
authorizes only the adb server running next to it. So the `adb` endpoint is that server, not
the device's adb port, and `adb connect` does not apply:

```sh
export ADB_SERVER_SOCKET=tcp:<address>   # or adb -H <host> -P <port> ...
adb devices                              # emulator-5554, the TV
adb install app.apk
```

That server serves everyone who reaches the address. `adb kill-server`, or an adb client of
another server version (platform-tools 37 matches), stops it; the image starts it again within
a second, and the device still trusts it, but adb commands running at that moment fail. The
readiness check reaches the server over TCP, so it never starts a server of its own, which would
listen on the container's loopback interface only and leave the published port dead. The screen
asks for the user `android` and the lease secret.

Variables: `image`, `vnc`, `emulator_args` (such as `-memory 1536`; a larger guest needs
`memory` raised by as much), `memory`, `cpu`, `boot_timeout`, `node_class`.

### Android with Google Play

`android-play` is an Android 17 phone (720x1600) from Google's `google_apis_playstore` system image:
the Play Store, Play services, Chrome 145 and the internet. The `android` images have no Play Store
and Chrome 113. It exists for what needs Play or a current browser, above all web apps: Chrome
installs one as a real app, a WebAPK, only through Play, and falls back to a shortcut without it.

The image comes from the same Dockerfile as Android TV's, under the same license and rules:

```sh
ACCEPT_ANDROID_SDK_LICENSE=yes images/android-emulator/build.sh play   # localhost/device-farm-android-play:local
```

The system image is a release build: no root, and an adb that trusts only the key in the
container. A relay in the container (`adb-relay.py`) authorizes with that key, so agents use a plain
`adb connect <address>`. Android TV's way, sharing the container's adb server, would end
`adb reverse` in the container; here it ends on the agent's machine, which is how the phone reaches a
web app under test at `http://localhost:<port>`. That is enough for a WebAPK: Google's service builds
one for a localhost address too.

**Google account.** Play refuses to install a WebAPK on a device without an account (logcat:
`WebAPK service unknown_account`). The operator signs one in once, and every lease starts with it:

```sh
LISTEN=<address>:<port> images/android-emulator/sign-in.sh start   # prints the address of the screen
# sign in there, in the Play Store; let it update Chrome and turn its automatic updates off
images/android-emulator/sign-in.sh save                            # puts the device into the image
```

Use an account made for the farm: whoever holds a lease controls it. The image then holds the
account's credentials, one more reason never to push it. Run it again to replace the account, and
after each `build.sh play`.

Variables: as for Android TV, with `memory = 6144`.

### Linux desktop

Debian 13 with XFCE on a 1920x1080 TigerVNC display. The agent logs in over SSH and VNC as
`farm`, with the lease secret the `ssh` and `vnc` hints give (see [Access](#access)); after the
first login an agent may add its key to `~/.ssh/authorized_keys`. Without `sshpass`, a script
can pass the password with `SSH_ASKPASS` and `SSH_ASKPASS_REQUIRE=force`. `farm` has
passwordless sudo, and SSH sessions get `DISPLAY=:0`, so a program started over SSH shows up in
VNC; `xdotool` and `scrot` are installed.

Limits: memory (`memory`), processes and threads (`pids`, 2048 by default; Firefox with five
tabs peaked at about 520) and disk (`disk`, 8192 MiB by default). Docker cannot cap a container's
disk on overlay2 over ext4 (`storage_opt` needs XFS with project quotas), so the image watches
its own file system and stops, ending the lease with reason `exited`, once it holds `disk` MiB
more than at start. It looks every 20 seconds, so a fast writer gets past the limit by what it
writes in that time, and root in the container can get around it: it guards against accidents,
not against a holder. Home and `/tmp` are not tmpfs on purpose: on tmpfs a browser's profile and
cache (about 110 MB) count against the memory limit, and Firefox was killed at 1024 MiB.

Variables: `image`, `memory`, `cpu`, `pids`, `disk`, `screen`, `boot_timeout`, `node_class`.

### Windows

A Windows 11 VM. Both endpoints sign in as `farm` with the lease secret the hints give:

- `ssh`: OpenSSH; the shell is Windows PowerShell. `ssh farm@<host> -p <port>`, or `scp`.
- `rdp`: Remote Desktop, the same desktop the console shows (`farm` is signed in there), for
  GUI tests and screenshots.

Windows is unactivated (Windows 11 Pro from Microsoft's download, no product key), runs in UTC,
has no lock screen, no Windows Update, no OneDrive, no sleep, keeps Defender on, and reaches
the Internet through the node. Each lease starts from the same Windows and loses its changes
when it ends. Every lease has the same computer name, SSH host key and Remote Desktop
certificate, so clients should not pin them.

Variables: `windows_version` (shown to agents), `guest_memory`, `guest_cpus`, `memory`, `cpu`,
`disk`, `boot_timeout` (keep it over 4 minutes, how long the container waits for SSH),
`preference`. The image is not one: each node names its own (below). A saved VM resumes with
the memory and vCPUs it was saved with, which `images/windows/capture.nomad.hcl` sets (4 GiB,
2 vCPUs): `guest_memory` and `guest_cpus` apply only to an image built with `--no-snapshot`.

#### How it runs

The device is a Docker container with QEMU and KVM. The image, `localhost/farm-windows:<date>`,
holds the installed Windows disk (qcow2, never written) and, by default, a saved copy of that
Windows running: its memory and the disk changes of its first boot.
`images/windows/runtime/farm-windows` starts each lease on a qcow2 overlay in the container's
writable layer, so the overlay is deleted with the container when the lease ends. With the
saved VM, QEMU loads the memory and resumes Windows where it was saved, instead of booting it;
a new VM generation ID makes Windows reseed its random number generator, so leases do not
share it. QEMU's user-mode network forwards the container's ports 22 and 3389 into the VM. Once
SSH answers, the container signs in with a key that only the image holds, sets the clock and
then the lease secret as the password of `farm`, and reports ready. The container drops all
Linux capabilities, and QEMU runs in its seccomp sandbox.

The overlay is all a lease writes to the node's disk, and Docker cannot cap it there (overlay2
needs XFS with project quotas), so the container caps it: every 2 seconds it checks the
overlay's size on disk, and once that passes `disk` MiB (20480 by default) it stops the VM and
logs why. The lease ends with reason `exited`, and the overlay goes with the container. The
guest cannot reach into the container to stop the check, but a fast writer gets past the limit
by what it writes in 2 seconds. An idle lease's overlay grows by about 0.6 GB in its first five
minutes (see Measured), so 20 GiB leaves room for installing tools.

Why a container and not Nomad's `qemu` driver: the container needs nothing on the node beyond
what the Android templates already use (`/dev/kvm`, no capabilities, no Docker volumes), the
guest's network is the container's, and the image pins QEMU and the UEFI firmware to the ones
Windows was installed with. The `qemu` driver would need QEMU installed on every node, plugin
settings (`image_paths`, `args_allowlist`) with an agent restart, and runs QEMU in the node's
own network namespace. A cold boot takes as long either way: the same QEMU boots the same disk.
Resuming a saved VM needs the QEMU and the saved state to match exactly, which one image keeps
together.

#### On the node

- 4.5 GiB of memory per lease (the template's `memory`): a VM with 4 GiB takes about 4.1 GiB
  with QEMU.
- Disk: about 16 GB for the image, and per lease what the lease writes, up to `disk` MiB.
  The build needs 80 GB free while it runs.
- The image, built on that node: it is never pushed to a registry, since it holds a Windows
  installation. The node names it in its metadata, as `build.sh` prints at the end:

  ```sh
  nomad node meta apply -node-id <node> farm_windows_image=localhost/farm-windows:<date> \
    farm_windows_cpu='<CPU model>'
  ```

  The template runs only on nodes with `farm_windows_image`, and only while the node's CPU
  model (`attr.cpu.modelname`) is `farm_windows_cpu`, the one the saved VM was captured on: a
  saved VM resumes only on that CPU. Until a node qualifies, leases wait as `no_matching_node`.
  After a CPU change, rebuild on the node and apply the new metadata. A microcode or kernel
  update can change the CPU features KVM offers under the same model: if leases then fail to
  start (`boot_failed` or `boot_timeout`, the task log names the failed state load), rebuild
  the image. Metadata applied this way
  survives agent restarts; the client configuration's `meta` block works as well.

#### Building the image

`images/windows/build.sh` runs on the node as root with a Nomad token that can submit and read
jobs in the namespace (no agent or node rights):

```sh
sudo NOMAD_TOKEN=<token> images/windows/build.sh --namespace default
```

1. It runs `images/windows/install.nomad.hcl` as a Nomad job (so the install's memory counts
   against the node): [dockur/windows](https://github.com/dockur/windows) downloads Windows 11
   from Microsoft and installs it unattended, with a random password nobody sees; at the first
   sign-in `oem/setup.ps1` installs the pinned Win32-OpenSSH release, the image's key, Remote
   Desktop, the update and power settings, reports `ok` or why it failed on the VM's serial
   port, and shuts Windows down either way. The job publishes no port: `build.sh` prints how to
   watch the screen through the job's VNC socket, which only root on the node can open.
2. It compacts the disk while the install job still runs (so Nomad cannot collect its files),
   then stops the job and builds `localhost/farm-windows:<date>` from `images/windows/runtime/`.
3. It runs `images/windows/capture.nomad.hcl`: the image boots once, Windows settles for three
   minutes, and QEMU saves it; the saved VM becomes the image's top layer. `--no-snapshot`
   skips this step, and leases then boot Windows.
4. It tags the image `:current` too and prints the node metadata to apply, with the dated tag.

The jobs wait in Nomad's queue while leases fill the node. A build that fails or is
interrupted stops and purges its jobs and says which step failed; `build.sh` refuses to start
while an earlier build's job still runs. Rebuild after a node is recreated or its CPU changes,
after changing `images/windows/`, or to pick up a newer Windows or dockur release (pinned in
`build.sh`). `--resume` continues from a finished install when building the image failed (the
compacted disk stays in the build's work directory); after a failed saved-VM step, rebuild or
keep the image as it is (it cold-boots). `--tag` names the image other than by date.

#### Measured

On a nested-KVM farm node, with the template's values (4 GiB, 2 vCPUs):

|                                 | Saved VM (default)                     | Cold boot (`--no-snapshot`)                        |
| ------------------------------- | -------------------------------------- | -------------------------------------------------- |
| `lease_device` to `ready`       | 14–25 s                                | 50 s; about 105 s on the first lease after a build |
| QEMU start to `ready`           | 13–24 s (memory loaded after 4–7 s)    | 49–55 s; 106 s on the first                        |
| Memory of a running lease       | 3.7–4.0 GiB                            | 4.1 GiB                                            |
| Overlay right after `ready`     | 45–270 MB                              | 120–360 MB                                         |
| Overlay after five idle minutes | 0.6 GB                                 | 1.4 GB                                             |
| Image                           | 16.2 GB: disk 11.6 GB, saved VM 3.9 GB | about 12 GB                                        |

The first cold boot after a build reads the whole disk from storage; later ones find it in the
node's page cache. A lease's overlay grows with what it writes, Windows' own background work
included. The build took 47 minutes: 37 for the install (4 of them downloading the ISO),
8 for the saved VM.

### Android on Apple silicon (macOS node)

`android-macos.nomad.hcl` offers `android` for `arch: "arm64"` only (`farm_arch_required`): an
Android 14 phone emulator running the arm64 system image natively under Hypervisor.framework on a
macOS node with Apple silicon, rendering with the node's GPU (`-gpu host`). An app with native
code for x86_64 alone does not run there, so a request that names no architecture keeps the x86_64
emulators, and an agent that wants arm64 asks for it. It works like
[Android with a GPU](#android-with-a-gpu-windows-node): a plain process (`raw_exec`) from an SDK on
the node, its own AVD and adb key in the task directory, a cold boot with wiped data, no guest
network (`restrict=on`), the emulator on 127.0.0.1 with every other adb server kept off it, and
after boot a relay of the `adb` port on the node's `network_interface`. Agents run
`adb connect <address>`; `adb exec-out screencap -p` takes a screenshot. The task is a Python
script (`/usr/bin/python3`, the Command Line Tools' Python 3.9, standard library only), the
counterpart of the Windows template's PowerShell, and keeps the node from idle sleep while it runs
(`caffeinate -i`).

The node needs the [macOS node](#macos-nodes) setup, and node meta `farm_android_sdk`, the SDK root
holding `emulator`, `platform-tools` and the system image the template names (`system_image`):
`sdkmanager --sdk_root=<root> emulator platform-tools "system-images;android-34;google_apis;arm64-v8a"`.

Variables: `system_image`, `android_version`, `guest_memory`, `guest_cpus`, `screen`,
`emulator_args`, `memory`, `cpu`, `disk`, `boot_timeout`, `preference`. Nomad does not cap a
`raw_exec` task's memory on macOS, so `memory` is only what Nomad packs by: measure it on the node.

On macOS the emulator hands the guest's Wi-Fi to `netsimd` (the `WiFiPacketStream` feature),
whose network ignores `restrict=on`: with it, the guest reached the node's loopback, its LAN and
other hosts of its VPN. The template turns the feature off (`-feature -WiFiPacketStream`), so
Wi-Fi falls back to the emulator's own user-mode network, where `restrict=on` holds; every
connect from the guest then fails with `Network is unreachable`.

Measured on a node with Apple silicon (emulator 37.3, Android 14 `google_apis` arm64-v8a): the emulator
raises the guest to 4096 MB whatever `guest_memory` asks for less; the guest's renderer is the host
GPU (`dumpsys SurfaceFlinger`: `Android Emulator OpenGL ES Translator (<the GPU>), OpenGL ES 3.0
(4.1 Metal)`). Ready 18-28 s after the request. The node's anonymous, wired and compressed memory
fell by 5.9 GiB when the emulator stopped after `monkey` (the guest's 4 GiB plus about 1.6 GiB of
GPU memory), so `memory` is 6144. Releasing the lease ended the emulator and its helpers
(`crashpad_handler`, `netsimd`) within a second.

adb servers daemonize and so leave the task's process tree, which Nomad ends with the task on
macOS (Windows keeps them in the task's job object). The template's own server for the boot check
runs in the foreground (`adb nodaemon server`); the one a booted emulator sometimes starts on the
register port is killed when the task exits. A task that is killed outright leaves it running, so
have whatever restarts the client end `adb` processes that carry a `NOMAD_ALLOC_ID` in their
environment.

### macOS

A macOS VM (arm64) from a reference VM the node builds itself, run by
[Lume](https://github.com/trycua/cua/tree/main/libs/lume) on Apple's Virtualization framework.
The agent signs in over SSH as `farm`, an administrator with passwordless sudo, with the lease
secret the `ssh` hint gives; the shell is zsh. `farm` is also signed in on the VM's screen
(autologin), so GUI apps have a session to run in, and
[Cua Driver](https://github.com/trycua/cua/tree/main/libs/cua-driver) lets the agent see and use them
over the same SSH connection: screenshots, the elements of a window, clicks, typing.

Each lease clones the reference VM: Lume copies its directory, which APFS turns into a clone that
takes no space until the lease writes, gives the clone the reference VM's machine identifier and boots
it cold. macOS keeps per machine that `farm`'s Setup Assistant is finished, so on a machine of its own
each clone would open it again; software tied to one machine sees the same one in every lease. Once SSH answers, the task signs
in with a key only the node holds, waits for `farm`'s sign-in on the screen (the lease is not ready
without it), sets the lease secret
as `farm`'s password (and autologin's, so a reboot inside the lease signs `farm` in again) and
relays the `ssh` port, on the node's `network_interface`, to the VM. Before that, the guest tries a
port the task listens on at the node, through vmnet's gateway and the node's agent-facing address: when it gets through, the node's packet filter is missing,
and the task stops the VM and fails the lease. Before the lease is ready, `gui-check.sh` in the VM
opens an ordinary app on the screen and waits until it has kept the focus for 3 seconds and Cua Driver
has taken a screenshot that shows the app's window and pressed its button; when that does not happen, or
Setup Assistant is open, the lease fails with the reason in the task's log. When the lease ends, the task stops the VM and
deletes the clone; a task that dies first leaves it, and the next lease deletes every `lease-*`
clone before it clones. A lease starts only after the node's previous `macos` task has exited (a
lock file in the VM storage): Nomad places the next one as soon as the last one is told to stop. A clone grows with what the lease writes, and Lume cannot cap it, so the
task does not start below `min_free_disk` MiB plus 10 GiB free on the volume of the VM storage
(`min_free_disk` is 50 GiB by default) and stops the VM when free space falls below `min_free_disk`; the lease ends with reason `exited`. Each lease gets SSH host keys of its own,
made at boot, so clients should not pin them.

One VM per node: the group holds a static port, `vm_slot` (`vm_slot_port`, 19999 by default, outside
the dynamic range; nothing listens on it), which only one allocation on a node can have, so a
second lease, of `macos` or [`ios`](#ios-simulator), queues. Apple's license allows two macOS VMs on a Mac besides the host; memory is usually
the tighter limit.

The guest reaches the Internet through the Virtualization framework's NAT (vmnet's shared network,
by default 192.168.64/24). That network also reaches the node's own ports, the node's LAN and its
VPN, which the template cannot prevent: close it with the node's packet filter (Internet only; DHCP
and DNS from vmnet's gateway), as in the example under [macOS nodes](#macos-nodes).

#### Building the reference VM

`images/macos/build.sh` runs on the node as the user the Nomad client runs as, without sudo, while
no `macos` lease runs:

```sh
images/macos/build.sh --lume <lume> --storage <VM directory> --key <private key> \
  [--ipsw latest] [--preset tahoe]
```

1. `lume create --ipsw latest` downloads the newest macOS this Mac can run as a guest from Apple
   (about 20 GB, deleted afterwards; `--ipsw <file>` takes one downloaded before) and installs it;
   `lume setup --unattended <preset>` then patches the disk to skip Setup Assistant and leave a
   user `lume` with SSH on. The preset names a macOS release (`tahoe`, 26, by default; `sequoia`,
   15): the script stops before installing when the IPSW holds another major version. Lume's own SSH check at the end of the setup cannot reach the VM (see "macOS
   nodes", local network): the script goes on when only that check failed. A VM already installed
   by an earlier run that failed is reused.
2. As `lume`, over OpenSSH, the script adds `farm` (administrator, passwordless sudo, autologin)
   with the node's key (`--key`; made when missing), then reboots.
3. As `farm`, it disables `lume` (its password is public; macOS will not delete it, and Lume's
   record of it has no password to change): no login, not an administrator, no SSH, hidden.
4. It installs Cua Driver from its GitHub release (pinned by SHA-256, its signature and developer
   team checked), with telemetry off and a LaunchAgent that starts it at `farm`'s sign-in.
5. It opens the VM's screen in a window on the node for the two steps by hand, once per reference VM.
   It waits up to an hour for each, and a rerun passes at once what is done already.

   First, Setup Assistant, which greets `farm` at the first sign-in: until someone finishes it, it
   starts at every sign-in, in every lease too, and takes the focus back from every app. Apple supports skipping it only with a configuration
   profile, which macOS takes from a device management (MDM) server or from a person at the screen,
   and its questions are the owner's to answer. Leave the Apple Account out: every lease gets a copy
   of this VM.

   Second, Cua Driver's permissions, which macOS also takes only from an MDM server or a person at the
   screen: turn on Accessibility and Screen Recording for it in System Settings, and allow it to
   capture the screen without the system's window picker when macOS asks. Close the notification about
   the driver's background activity, or every lease shows it. System Settings wants `farm`'s password;
   the script prints it for this step, and every lease replaces it.
6. The script turns off sleep, the screen saver, automatic updates and Spotlight
   indexing, sets UTC and installs the Command Line Tools (`git`, `clang`, `python3`; `--no-clt`
   skips them).
7. It adds `gui-check.sh` and its app (compiled on the node), shuts the VM down, boots a throwaway
   clone as a lease would and runs the check there. When an app cannot keep the focus or the driver
   cannot see and use it, the build fails and the earlier reference VM stays.
8. It replaces the VM named `--name` (`macos-base`) with the new one. Running leases keep their
   clones.

The node names the VM, its storage and the key in its metadata (`farm_lume`, `farm_lume_storage`,
`farm_macos_base`, `farm_macos_key`); until all four are set, leases wait as `no_matching_node`. Rebuild for a newer macOS, after changing `images/macos/`, or when the VM's
software is too old. Rebuild it first, then roll out the template: a reference VM from before
`gui-check.sh` fails every lease, and one from before Cua Driver gives leases without the driver that
the hint promises.

#### Refreshing the consent to screen capture

macOS lets the driver capture the screen for about 30 days after the consent in step 5, and counts
again from a capture. Captures in leases do not count, because leases are clones, so the node
keeps the consent of the reference VM alive itself:

```sh
images/macos/refresh.sh --lume <lume> --storage <VM directory> --key <private key>
```

It boots a copy of the reference VM, runs the readiness check, which captures the screen, shuts the
copy down and swaps it with the reference VM in one step; on any failure the reference VM stays as it
was. Run it every two weeks from a LaunchAgent of the node's user (the VM needs that user's session).
It took about 40 s on a node. It takes the node's VM lock, waiting up to two hours (`--wait`) for a
lease to end, and a lease placed meanwhile waits for it. An exit code other than 0 means that the VM
was not refreshed: have the schedule report it, and run the script again.

Once the consent has lapsed, the script fails, and every lease shows macOS's prompt on its
screen. Captures and clicks still work then, so leases become ready, with a warning in the task's
log. Only the owner can renew the consent: build the VM again.

Variables: `macos_version` (shown to agents), `guest_memory`, `guest_cpus`, `min_free_disk`,
`memory`, `cpu`, `boot_timeout`, `vm_slot_port`, `preference`.

Measured on a node: the task is ready 22-23 s after its start (the clone boots cold, SSH answers,
the password is set, the GUI check passes). The check of Cua Driver adds under a second of that, as it
runs while the app holds the focus; a driver that does not work fails the lease after a minute, well
within `boot_timeout`. The Virtualization framework's process holds the whole guest memory from boot
(a 6.0 GiB footprint with `guest_memory` 6144), hence `memory` 6656. The reference VM takes 27 GB;
a clone shares its blocks until the lease writes; release deletes the clone in a few seconds.

macOS gives its permissions to Cua Driver, not to the SSH session: `screencapture` fails over SSH,
AppleScript to other apps waits for a consent dialog that nobody answers, and `~/Documents` and
`~/Desktop` cannot be read.

### iOS Simulator

An iPhone simulator, booted, inside a macOS VM like the ones [macOS](#macos) leases: for web pages
in Safari, web apps installed to the home screen (PWA), and apps built for the simulator. The agent
signs in to the VM over SSH as `farm` with the lease secret and drives the simulator, named `farm`,
with `xcrun simctl` and [agent-device](https://github.com/callstack/agent-device), which prints the
screen's accessibility tree, taps, types and takes screenshots.

The simulator runs in a VM because a simulated app is a plain process of the Mac: on the node it
would have the node user's files and network. The VM also makes the device disposable. Everything
under [macOS](#macos) about clones, the VM lock, disk, the network and the `vm_slot` port holds here
too: both templates embed the same script, and `vm_slot_port` must be the same in both. After the
password is set, the task boots the simulator over SSH, and the lease is ready once iOS is up.

A page under development is reached through the lease's own SSH connection. The VM cannot connect
to the agent's machine (its network is the Internet only), but `ssh -R 8080:127.0.0.1:8080` puts the
agent's dev server on the VM's `localhost:8080`, which is the simulator's localhost as well.
Browsers count `http://localhost` as a secure context, so service workers need no certificate there,
and closing that connection takes the server away, as an offline test needs.

What a simulator is not: a real device's speed, memory limits and camera. Web Push does not work: in
a test the web app got the permission, but `pushManager.subscribe()` was still pending after a
minute. Apple's developer forum has
[a report](https://developer.apple.com/forums/thread/796868) that a simulator in a macOS VM gets no
push token.

As with `macos`, a clone keeps the reference VM's machine identifier. The iOS runtime is
signed for the machine that downloaded it: in a clone with an identifier of its own, macOS mounted it
anew a minute and a half after the start, which shut the simulator down.

#### Building the reference VM with Xcode

`images/ios/build.sh` runs on the node as the user the Nomad client runs as, without sudo, while no
`macos` or `ios` lease runs (`farm node pause` keeps new ones away). It needs the `macos` reference
VM and an Xcode archive, which Apple gives only to a signed-in Apple Account (a free one will do):
download it from <https://developer.apple.com/download/all/>. The archive stays packed; Xcode is
installed in the VM only. The build took 18 to 25 minutes, most of it the download of the iOS runtime;
a Mac that falls asleep cuts it short, and one on battery does when its lid closes, `caffeinate` or
not: keep it on the charger with the lid open.

```sh
caffeinate -i images/ios/build.sh --lume <lume> --storage <VM directory> --key <private key> \
  --xcode <Xcode.xip> [--device "iPhone 17"]
```

1. It clones the `macos` reference VM (`--from`) and grows the clone's disk to 110 GB (`--disk`; the
   file takes only what is written).
2. It copies the archive into the VM, expands it (`xip` refuses a broken signature), accepts the
   Xcode license in the operator's name and downloads the iOS runtime that Xcode names.
3. It installs Node.js (pinned by SHA-256) and agent-device (pinned version).
4. It replaces Xcode's simulators with one, `farm`, boots it once, so that leases skip iOS's
   first-boot work, and builds agent-device's test runner.
5. It shuts the VM down and replaces the VM named `--name` (`ios-base`) with it. A run that failed is
   picked up by the next one with the same archive.

The Xcode must run on the reference VM's macOS (Apple's
[table](https://developer.apple.com/support/xcode/)) and be version 26 or newer. The node names the
VM in its metadata as `farm_ios_base`, next to the `macos` template's `farm_lume`,
`farm_lume_storage` and `farm_macos_key`; until then, leases wait as `no_matching_node`. Rebuild for
a newer iOS and after rebuilding the `macos` reference VM.

Variables: `ios_version` and `simulator` (shown to agents; `build.sh` prints them at the end),
`guest_memory`, `guest_cpus`, `min_free_disk`, `memory`, `cpu`, `boot_timeout`, `vm_slot_port`,
`preference`. `guest_memory` is 8192 MiB, as macOS and the simulator share it; the VM's process then
takes 8.2 GB, and `memory` is the guest's plus 512. With a web app open the guest had 60% of its
memory free. A lease was ready 33 s after its start.

### macOS nodes

`android-macos`, `macos` and `ios` run on a Mac with Apple silicon as plain processes, so the node needs:

- the Nomad client in the signed-in user's session, a LaunchAgent: the Virtualization framework and
  the GPU work for a user, not for a LaunchDaemon. When the Mac sleeps, the client misses its
  heartbeats and its leases end as `lost`. The tasks keep it from idle sleep while they run, not from
  sleep that the Mac's user or its lid starts.
- `raw_exec` enabled, and nothing else the node user would not run by hand: a Nomad token that may
  submit jobs runs any command there.
- `/usr/bin/python3`: the Command Line Tools (`xcode-select --install`).
- `network_interface` on the agents' network (with a VPN, often a `utun` whose number changes:
  find it at each start), `preferred_address_family = "ipv4"`, and `farm_address`. macOS
  accepts packets for any of its addresses on any interface, so a host on the LAN can route the VPN
  address to the node: filter the dynamic ports to the VPN's sources with pf.
- The broker's Nomad token with `alloc-node-exec` (readiness is an exec into a `raw_exec` task).
- `nomad` allowed in System Settings, Privacy & Security, Local Network: the `macos` and `ios` tasks' SSH and
  relay reach the VM's address, which macOS counts as the local network. Lume itself never gets
  that permission (its app declares no local network use, so macOS drops its connections without
  asking): the templates and both `build.sh` reach the VM with OpenSSH and Python, never `lume ssh`.
- DHCP on vmnet's network: macOS's `bootpd`, which launchd starts when a request reaches UDP 67.
  A program that binds UDP 67 itself keeps launchd's socket from binding (security software may,
  with `SO_REUSEPORT`), and then no VM gets an address and `build.sh` fails at Lume's unattended
  setup ("VM IP address not available"). A DHCP server that binds next to it with `SO_REUSEPORT`,
  answers on vmnet's bridges and writes `/var/db/dhcpd_leases` in `bootpd`'s format (Lume reads a
  VM's address there) works instead.
- DNS for the VMs: vmnet's proxy on the gateway (mDNSResponder). It may answer on the gateway's
  IPv6 link-local address only (when another program holds port 53 on the loopback, its IPv4
  socket can be missing), which guests learn from vmnet's router adverts: a packet filter that
  closes the guests' IPv6 has to let DNS to that address through. Guests resolve through the node's
  own resolver, filters included.
- pf on macOS keeps no state unless a rule asks for it: a filter that drops what guests send to the
  node's addresses also drops the replies to the node's own connections to them (SSH, the relay)
  unless the node's outgoing packets on vmnet's bridges keep state.
- A packet filter that keeps guests to the Internet, such as this pf anchor (the addresses are
  examples: the agents' network, vmnet's network and its gateway; the ports are Nomad's dynamic
  ports). Load it at boot from a LaunchDaemon (`pfctl -a com.apple/<name> -f <file>`, then
  `pfctl -E`): the `com.apple/*` anchors are evaluated by macOS's own `/etc/pf.conf`.

  ```pf
  vpn         = "192.0.2.0/24"
  lease_ports = "20000:32000"
  guests      = "198.51.100.0/24"
  vmnet_gw    = "198.51.100.1"
  vmnet_ifs   = "{ bridge100, bridge101, bridge102 }"
  private     = "{ 0/8, 10/8, 100.64/10, 127/8, 169.254/16, 172.16/12, 192.168/16, 224/4, 240/4 }"

  # Lease ports only from the agents' network.
  block drop in quick proto { tcp, udp } from ! $vpn to $vpn port $lease_ports
  # The node's own connections to guests (SSH, relays) and their replies.
  pass out quick on $vmnet_ifs keep state
  # DHCP and DNS from vmnet's gateway, DNS also on its IPv6 link-local address.
  pass in quick on $vmnet_ifs proto udp from any port 68 to any port 67
  pass in quick proto { tcp, udp } from $guests to $vmnet_gw port 53
  pass in quick on $vmnet_ifs inet6 proto { tcp, udp } from fe80::/10 to fe80::/10 port 53
  # Nothing else to the node, its LAN or the VPN; no other IPv6.
  block drop in quick from $guests to { $guests, $private, $vpn }
  block drop in quick on $vmnet_ifs inet6 proto { tcp, udp }
  ```

- `max_kill_timeout` of at least 3m in the client: `macos` and `ios` take up to `kill_timeout` 3m to stop
  its VM and delete the clone, and the client caps every task's timeout at 30s by default.
- A client that dies leaves its executors, with the emulators and VMs below them, running. Have
  whatever starts the client end those processes (and delete leftover `lease-*` clones) before
  each start and after it exits.

### Access

Agents holding the farm's agent token trust each other. The broker has no lease owners:
`get_lease` shows any lease, its secret included, to whoever names its id, and `list_leases`
lists the ids (without secrets). A lease secret keeps out whoever reaches a device's ports
without the token. Each lease has its own (its allocation id), so a leaked secret opens one
device until its lease ends. On the node, the allocation id is no secret: Nomad tokens that
read jobs in the namespace, root, members of the `docker` group and whoever reads the Nomad
client's logs and data directory see it, so keep other local users off device nodes or count
them among those who can open the devices.

| Endpoint                       | Credentials                  |
| ------------------------------ | ---------------------------- |
| `android`: `adb`, `vnc`        | none                         |
| `android` (GPU): `adb`         | none                         |
| `android-play`: `adb`          | none                         |
| `android-play`: `vnc`          | user `android`, lease secret |
| `android-tv`: `adb`            | none                         |
| `android-tv`: `vnc`            | user `android`, lease secret |
| `linux-desktop`: `ssh`, `vnc`  | user `farm`, lease secret    |
| `windows`: `ssh`, `rdp`        | user `farm`, lease secret    |
| `android` (arm64): `adb`       | none                         |
| `macos`: `ssh`                 | user `farm`, lease secret    |
| `ios`: `ssh`                   | user `farm`, lease secret    |

VNC uses VeNCrypt Plain: PAM checks the whole secret, where classic VNC authentication would
use its first 8 characters. Plain sends the secret unencrypted, as the noVNC page and adb travel
too, so the agents' network should be encrypted, such as a VPN. The secret is not in the
environment of the desktop session or the emulator. Windows holds it only as the password of
`farm`; SSH and Remote Desktop encrypt it on the way.

### Node requirements

- Linux nodes: Nomad's Docker driver; the templates need no privileged containers, volumes or extra
  capabilities. Windows nodes, for `android-windows`: see [Android with a GPU](#android-with-a-gpu-windows-node).
  macOS nodes, for `android-macos`, `macos` and `ios`: see [macOS nodes](#macos-nodes).
- `android` (in a container), `android-play`, `android-tv` and `windows`: `/dev/kvm` on the node,
  which the Docker driver passes to the container as a device. In a VM that means nested virtualization.
- Disk for the images, which the node must keep between leases: Docker image garbage collection
  off in the Nomad client (`plugin "docker" { config { gc { image = false } } }`). With it on,
  Nomad deletes an image a few minutes after its last lease; `android-play`, `android-tv` and
  `windows` cannot be pulled back. Sizes are below and under [Windows](#windows).
- The `android-play`, `android-tv` and `windows` images, built on the node (see
  [Android with Google Play](#android-with-google-play), [Android TV](#android-tv) and
  [Windows](#windows)).
- Containers' outbound network closed by the operator. Devices run on Docker's bridge network
  and can connect to whatever the node reaches: the node itself (Nomad's API, SSH, other
  services), its local network, and other devices' ports. A template cannot prevent that, and a
  Linux desktop has root in its container. Block, for the containers' network (Docker's
  `DOCKER-USER` chain, or the bridge interface): connections to the node's own addresses, to
  private ranges other than what devices need, and between containers; leave the Internet open
  if agents need it.

### Measurements

Measured through the broker on a Linux VM node with nested KVM and no GPU, with the images
already on the node. An emulator's memory is mostly anonymous: the guest's RAM (2 GB in `android`
and `android-tv`), which Android fills soon after boot, plus the emulator's own buffers for software
rendering (a 3 GB guest and larger buffers in `android-play`). The rest of the container's usage is
page cache, which the kernel reclaims under the limit, but an emulator that keeps less than a few
hundred MB of cache thrashes and is killed.
So `memory` should be the anonymous peak under load plus about 400 MB.

| Device, mode                | Suggested `memory` | Measured                                                  | Ready after start | Stop on release |
| --------------------------- | ------------------ | --------------------------------------------------------- | ----------------- | --------------- |
| `android`, screen           | 4096               | about 3.4 GB container peak                               | about 3 min       | 2.6 s           |
| `android`, no screen        | 4096               | 3.2 GB anonymous before boot ends; 3290 MB is not enough   | -                 | 2.6 s           |
| `android-tv`, screen        | 4096               | 3.1 GB anonymous idle, 3.5 GB under `monkey`; 3584 MB is not enough | 44-66 s | 3.9 s      |
| `android-tv`, no screen     | 4096               | 2.9 GB anonymous idle, 3.4 GB under longer `monkey` runs; 3584 MB leaves 0.13 GB of cache | 44-66 s | 3.7 s |
| `android-play`, screen      | 6144               | 4.9 GB anonymous idle, 5.2 GB under `monkey` with Chrome and YouTube | 62 s | 3.4 s       |
| `linux-desktop`, idle       | 1024               | 0.13 GB anonymous, 0.3 GB with cache                      | 2 s               | 0.9 s           |
| `linux-desktop`, Firefox    | 1024               | 0.65 GB anonymous with five tabs, inside a 1024 MB limit; about 520 tasks | -   | -               |

On `android-tv` the screen costs about 0.2 GB, too little to change `memory`: the emulator
renders the same frames without a window. Ready times grow when other emulators boot on the
node at the same time (44 s alone, 66 s next to a booting phone). An `android-play` image
saved by `sign-in.sh` has its first boot behind it: 35 s instead of 62 s. A smaller guest saves
about as much as it gives up: `emulator_args = "-memory 1536"` on `android-tv` without a screen took about 0.5 GB off while idle, and with the screen a 2750 MiB
lease booted in about 3 minutes and served adb and VNC (not measured under load). Each figure is per device;
Nomad places a device only where its whole `memory` is free. "Ready after start" counts from
the task's start on the node; a lease that waits for room or pulls the image takes longer.

Images, unpacked and as pulled (gzip): `budtmo/docker-android` 8.0 GB; `linux-desktop` 0.8 GB
and 0.3 GB; `android-tv`, built on the node, 10.2 GB (the system image alone is 8.6 GB);
`android-play`, 4.3 GB, and about 1.3 GB more once `sign-in.sh` saved a device in it. The
`android` template sets `image_pull_timeout` to 30 minutes: Docker's default of 5 minutes is
shorter than the first pull of an 8 GB image on a typical connection, and that lease would
fail.

## Development

A change is done when the checks in [AGENTS.md](AGENTS.md#checks) pass. The integration tests
run the broker against a real Nomad agent in dev mode with the fake device; they are ignored by
default and need a `nomad` binary (`NOMAD_BIN`, or `nomad` on `PATH`):

```sh
cargo test -p farm-broker --test nomad -- --ignored --test-threads=1
```

CI runs them with the Nomad version pinned in `.github/workflows/ci.yml`.

The schedule tests write windows a few seconds long around the current time (`HH:MM:SS` in UTC),
so every transition, the manual overrides and broker restarts mid-window and mid-grace run in
a few minutes. Everything about time in the broker is a pure function of a given moment
(`schedule.rs`, `nodes.rs`), so unit tests cover the edge cases (midnight, daylight saving,
margins, grace, overrides) with fixed clocks.

## License

[PolyForm Noncommercial License 1.0.0](LICENSE.md).
