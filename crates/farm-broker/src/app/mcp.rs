//! The MCP server agents talk to: six tools over the broker.
//!
//! Tool descriptions are written for an agent that sees them for the first
//! time and knows nothing about the farm.

use std::time::Duration;

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{Implementation, ServerCapabilities, ServerConfig};
use rmcp::{ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::app::broker::{Broker, BrokerError, LeaseRequest};
use crate::app::lease::{LeaseState, LeaseView, Reason};

const INSTRUCTIONS: &str = "\
Device farm: lease a real or emulated device (Android, and more as the farm grows), \
test your change on it over the network, then give it back.

Workflow:
1. farm_status shows which device types exist and which nodes are up and open.
2. lease_device returns a lease_id immediately; the device is not ready yet.
3. Call get_lease with wait_seconds=60 repeatedly until state is \"ready\" \
(booting takes minutes; waiting in a queue can take longer). Read `message` and `reason` \
to decide whether to keep waiting.
4. Use the addresses in `endpoints` (for Android: `adb connect <address>`).
5. renew_lease before `expires_at` if you need more time.
6. release_device as soon as you are done, so others can use the device.

Devices are disposable: every lease starts from a clean image, and nothing survives \
release. A lease ends by itself when its term runs out.";

/// Parameters of `lease_device`.
#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct LeaseDeviceParams {
    /// Device type, such as `android`. `farm_status` lists the available types.
    pub(crate) device: String,
    /// CPU architecture, such as `x86_64` or `arm64`. Omit unless your test needs one; a variant
    /// with `arch_required` in `farm_status` comes only to requests that name its arch.
    #[serde(default)]
    pub(crate) arch: Option<String>,
    /// true to require a device with a real GPU, false to refuse one. Omit if you do not care.
    #[serde(default)]
    pub(crate) gpu: Option<bool>,
    /// How long you need the device once it is ready, in minutes. Defaults to the farm's
    /// standard term (usually 30). You can renew later.
    #[serde(default)]
    pub(crate) duration_minutes: Option<u32>,
    /// How long you are willing to wait for a free node before the request is given up,
    /// in minutes. Defaults to the farm's standard wait (usually 15).
    #[serde(default)]
    pub(crate) max_wait_minutes: Option<u32>,
    /// A label for whoever holds the lease, such as your task or thread name. Pass the same
    /// label to `list_leases` to find your leases again.
    #[serde(default)]
    pub(crate) holder: Option<String>,
}

/// Parameters of `get_lease`.
#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct GetLeaseParams {
    /// The `lease_id` returned by `lease_device`.
    pub(crate) lease_id: String,
    /// Wait up to this many seconds (at most 60) for the lease to become ready or end
    /// before answering. 0 or omitted answers at once.
    #[serde(default)]
    pub(crate) wait_seconds: Option<u32>,
}

/// Parameters of `renew_lease`.
#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct RenewLeaseParams {
    /// The `lease_id` returned by `lease_device`.
    pub(crate) lease_id: String,
    /// The lease will end this many minutes from now (never earlier than it already
    /// would). Defaults to the farm's standard term. The total time per lease is capped;
    /// see `renewable_until`.
    #[serde(default)]
    pub(crate) minutes: Option<u32>,
}

/// Parameters of `release_device`.
#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct ReleaseDeviceParams {
    /// The `lease_id` returned by `lease_device`.
    pub(crate) lease_id: String,
}

/// Parameters of `list_leases`.
#[derive(Debug, Deserialize, JsonSchema)]
pub(super) struct ListLeasesParams {
    /// Only leases with this holder label (as given to `lease_device`). Omit to list all.
    #[serde(default)]
    pub(crate) holder: Option<String>,
    /// Also list leases that ended in the last few hours. Defaults to false.
    #[serde(default)]
    pub(crate) include_ended: Option<bool>,
}

/// A lease plus what to do next.
#[derive(Debug, Serialize)]
struct LeaseReply {
    #[serde(flatten)]
    lease: LeaseView,
    next_step: String,
}

fn next_step(lease: &LeaseView) -> String {
    match lease.state {
        LeaseState::Queued => match lease.reason {
            Some(Reason::NodeClosed | Reason::NodeDown) => {
                "Waiting for a node. Call get_lease with wait_seconds=60 to keep waiting, \
                 or release_device if you cannot wait until `next_open_at`."
                    .to_owned()
            }
            _ => "Waiting for room. Call get_lease with wait_seconds=60 until state is ready."
                .to_owned(),
        },
        LeaseState::Starting => {
            "The device is booting. Call get_lease with wait_seconds=60 until state is ready."
                .to_owned()
        }
        LeaseState::Ready if lease.reason == Some(Reason::NodeClosed) => {
            "The device's node has closed: finish before ends_at, when the device is stopped \
             (renewing cannot extend past it), and release_device when done."
                .to_owned()
        }
        LeaseState::Ready => {
            "Connect to the endpoints. Renew before expires_at if you need more time, and \
             release_device when done."
                .to_owned()
        }
        LeaseState::Ended => {
            "This lease is over. Call lease_device again if you still need a device.".to_owned()
        }
    }
}

fn reply<T: Serialize>(value: &T) -> Result<String, String> {
    serde_json::to_string_pretty(value).map_err(|error| error.to_string())
}

fn lease_reply(lease: LeaseView) -> Result<String, String> {
    let next_step = next_step(&lease);
    reply(&LeaseReply { lease, next_step })
}

fn minutes(minutes: u32) -> Duration {
    Duration::from_mins(u64::from(minutes))
}

fn error(error: BrokerError) -> String {
    match error {
        // Nomad errors carry its address and raw responses: log them for the
        // owner, tell the agent only that the farm is unavailable.
        BrokerError::Nomad(nomad) => {
            tracing::warn!(error = %nomad, "tool call failed on a Nomad error");
            "The farm cannot reach its scheduler right now; try again in a minute.".to_owned()
        }
        other => other.to_string(),
    }
}

/// The MCP service: one instance per session, all sharing the broker.
#[derive(Clone, Debug)]
pub(super) struct FarmMcp {
    broker: Broker,
    lease_default: Duration,
    tool_router: ToolRouter<Self>,
}

#[tool_router(router = tool_router)]
impl FarmMcp {
    pub(crate) fn new(broker: Broker, lease_default: Duration) -> Self {
        Self {
            broker,
            lease_default,
            tool_router: Self::tool_router(),
        }
    }

    #[tool(
        name = "lease_device",
        description = "Request a device to test on. Returns at once with a lease_id and \
        state \"queued\" or \"starting\"; the device is NOT ready yet. Then call get_lease \
        with wait_seconds=60 until state is \"ready\" and use its endpoints. The lease term \
        (duration_minutes) starts when the device is ready. Always release_device when done."
    )]
    async fn lease_device(
        &self,
        Parameters(params): Parameters<LeaseDeviceParams>,
    ) -> Result<String, String> {
        let request = LeaseRequest {
            device: params.device,
            arch: params.arch,
            gpu: params.gpu,
            duration: params.duration_minutes.map(minutes),
            max_wait: params.max_wait_minutes.map(minutes),
            holder: params.holder,
        };
        self.broker
            .lease(request)
            .await
            .map_err(error)
            .and_then(lease_reply)
    }

    #[tool(
        name = "get_lease",
        description = "Show a lease: state (queued, starting, ready, ended), why it waits or \
        ended (reason, message), and once ready the endpoints to connect to. With \
        wait_seconds (up to 60) the call waits until the lease is ready or ended, so you can \
        poll in a loop without sleeping yourself. A lease that is already ready answers at \
        once: wait_seconds does not wait for it to end, so do not loop on it then."
    )]
    async fn get_lease(
        &self,
        Parameters(params): Parameters<GetLeaseParams>,
    ) -> Result<String, String> {
        let wait = Duration::from_secs(u64::from(params.wait_seconds.unwrap_or(0)));
        let result = if wait.is_zero() {
            self.broker.get(&params.lease_id).await
        } else {
            self.broker.wait(&params.lease_id, wait).await
        };
        result.map_err(error).and_then(lease_reply)
    }

    #[tool(
        name = "renew_lease",
        description = "Extend a ready lease so it ends `minutes` from now. Renew before \
        expires_at; an expired lease cannot be renewed. Each lease has a total cap \
        (renewable_until); past that, release it and lease a new device."
    )]
    async fn renew_lease(
        &self,
        Parameters(params): Parameters<RenewLeaseParams>,
    ) -> Result<String, String> {
        let extend = params.minutes.map_or(self.lease_default, minutes);
        self.broker
            .renew(&params.lease_id, extend)
            .await
            .map_err(error)
            .and_then(lease_reply)
    }

    #[tool(
        name = "release_device",
        description = "Give a device back as soon as you are done with it. The device is \
        stopped and wiped; its endpoints stop working. Also cancels a lease that is still \
        waiting or booting. Releasing an ended lease is harmless."
    )]
    async fn release_device(
        &self,
        Parameters(params): Parameters<ReleaseDeviceParams>,
    ) -> Result<String, String> {
        self.broker
            .release(&params.lease_id, Reason::Released)
            .await
            .map_err(error)
            .and_then(lease_reply)
    }

    #[tool(
        name = "list_leases",
        description = "List current leases, newest first. Pass the holder label you gave \
        lease_device to see only yours. Use it to find a lease_id you lost track of; \
        release leases you no longer need. Passwords in endpoint hints are left out here; \
        get_lease shows them.",
        annotations(read_only_hint = true)
    )]
    fn list_leases(
        &self,
        Parameters(params): Parameters<ListLeasesParams>,
    ) -> Result<String, String> {
        let leases = self.broker.list(
            params.holder.as_deref(),
            params.include_ended.unwrap_or(false),
        );
        reply(&leases)
    }

    #[tool(
        name = "farm_status",
        description = "Show the farm: the device types you can lease, and each node: whether \
        it is up; its state (open: takes new devices; closing: its opening ends soon, no new \
        devices; closed: no new devices, running ones end at leases_end_at); what decides it \
        (schedule, manual, default or nomad); when it next changes (next_change_at, opens_at, \
        closes_at); free memory and running devices; and warnings about the schedule file. \
        Nodes open on a schedule, so use it to pick a device type or to judge how long a \
        queued lease may wait.",
        annotations(read_only_hint = true)
    )]
    fn farm_status(&self) -> Result<String, String> {
        reply(&self.broker.status())
    }
}

#[tool_handler(router = self.tool_router)]
#[expect(
    clippy::unused_async_trait_impl,
    reason = "rmcp's tool_handler macro generates an async list_tools that does not await"
)]
impl ServerHandler for FarmMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(
                Implementation::new("device-farm", env!("CARGO_PKG_VERSION"))
                    .with_title("Device farm"),
            )
            .with_instructions(INSTRUCTIONS)
    }
}
