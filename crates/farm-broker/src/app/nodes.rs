//! Node state as the farm sees it: up or down, open or closed, and why.
//!
//! "Closed" means the broker does not start new devices there. The broker
//! closes a node by marking it ineligible in Nomad; the reason and the time
//! the node reopens live in a Nomad variable (`farm/nodes/<name>`), so they
//! survive a broker restart without a database of its own.
//!
//! Today a node is closed only by a manual override from the owner. Step 4
//! adds per-node schedules; they plug in where [`NodeView::from_parts`] falls
//! back to "open by default".

use std::collections::BTreeMap;

use jiff::Timestamp;
use serde::Serialize;

use crate::app::nomad::{AllocStub, NodeStub};

/// Variable path prefix for node overrides.
const OVERRIDE_PREFIX: &str = "farm/nodes/";

/// The variable path holding a node's override. Variable paths allow only
/// letters, digits, `-`, `_` and `~`, so other bytes of the node name are
/// written as `~` and two hex digits.
pub(super) fn override_path(node: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut path = String::from(OVERRIDE_PREFIX);
    for byte in node.bytes() {
        if byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_' {
            path.push(char::from(byte));
        } else {
            path.push('~');
            path.push(char::from(HEX[usize::from(byte >> 4)]));
            path.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    path
}

/// A manual open or close of a node, with an optional end.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Override {
    pub(crate) open: bool,
    /// When the override lapses and the node returns to its default.
    pub(crate) until: Option<Timestamp>,
    pub(crate) reason: String,
    /// For a close: when leases still running on the node are ended.
    pub(crate) evict_at: Option<Timestamp>,
    pub(crate) set_at: Timestamp,
}

impl Override {
    pub(crate) fn to_items(&self) -> BTreeMap<String, String> {
        let mut items = BTreeMap::new();
        items.insert(
            "mode".to_owned(),
            if self.open { "open" } else { "closed" }.to_owned(),
        );
        items.insert("reason".to_owned(), self.reason.clone());
        items.insert("set_at".to_owned(), self.set_at.to_string());
        if let Some(until) = self.until {
            items.insert("until".to_owned(), until.to_string());
        }
        if let Some(evict_at) = self.evict_at {
            items.insert("evict_at".to_owned(), evict_at.to_string());
        }
        items
    }

    pub(crate) fn from_items(items: &BTreeMap<String, String>) -> Option<Self> {
        let time = |key: &str| items.get(key).and_then(|value| value.parse().ok());
        let open = match items.get("mode").map(String::as_str) {
            Some("open") => true,
            Some("closed") => false,
            _ => return None,
        };
        Some(Self {
            open,
            until: time("until"),
            reason: items.get("reason").cloned().unwrap_or_default(),
            evict_at: time("evict_at"),
            set_at: time("set_at").unwrap_or(Timestamp::UNIX_EPOCH),
        })
    }

    /// Whether the override still applies at `now`.
    pub(crate) fn active(&self, now: Timestamp) -> bool {
        self.until.is_none_or(|until| now < until)
    }
}

/// Who decides whether a node is open right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Control {
    /// No override: the node is open.
    Default,
    /// The owner opened or closed it for a while.
    Manual,
    /// Someone marked it ineligible or draining in Nomad directly.
    Nomad,
}

/// A node's state for agents and the owner.
#[derive(Clone, Debug, Serialize)]
pub(super) struct NodeView {
    pub(crate) name: String,
    /// Nomad status: `ready`, `down`, `disconnected` or `initializing`.
    pub(crate) status: String,
    /// Whether the node is connected and running devices.
    pub(crate) up: bool,
    /// Whether new devices may start on the node.
    pub(crate) open: bool,
    pub(crate) control: Control,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) closed_reason: Option<String>,
    /// When the node next switches between open and closed, if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) next_change_at: Option<Timestamp>,
    /// When leases still running on a closed node are ended.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) leases_end_at: Option<Timestamp>,
    pub(crate) memory_total_mb: u64,
    pub(crate) memory_free_mb: u64,
    /// Devices running or starting on the node.
    pub(crate) devices: usize,
    /// Host to hand out in endpoints instead of the allocation's address
    /// (node meta `farm_address`), for nodes behind NAT or with several
    /// interfaces.
    #[serde(skip)]
    pub(crate) public_host: Option<String>,
}

impl NodeView {
    /// Combines Nomad's view of a node, its metadata, the broker's override
    /// and the allocations placed on it.
    pub(crate) fn from_parts(
        stub: &NodeStub,
        meta: Option<&BTreeMap<String, String>>,
        override_: Option<&Override>,
        allocs: &[AllocStub],
        now: Timestamp,
    ) -> Self {
        let live: Vec<&AllocStub> = allocs
            .iter()
            .filter(|alloc| alloc.node_id == stub.id)
            .filter(|alloc| alloc.desired_status == "run" && !alloc.is_terminal())
            .collect();
        let used: u64 = live.iter().map(|alloc| alloc.memory_mb()).sum();
        let total = stub
            .node_resources
            .as_ref()
            .map_or(0, |resources| resources.memory.memory_mb);
        let reserved = stub
            .reserved_resources
            .as_ref()
            .map_or(0, |resources| resources.memory.memory_mb);
        let capacity = total.saturating_sub(reserved);

        let active = override_.filter(|o| o.active(now));
        let (open, control, closed_reason, next_change_at, leases_end_at) = match active {
            Some(o) if o.open => (true, Control::Manual, None, o.until, None),
            Some(o) => (
                false,
                Control::Manual,
                Some(if o.reason.is_empty() {
                    "closed by the owner".to_owned()
                } else {
                    format!("closed by the owner: {}", o.reason)
                }),
                o.until,
                o.evict_at,
            ),
            None if stub.drain => (
                false,
                Control::Nomad,
                Some("draining in Nomad".to_owned()),
                None,
                None,
            ),
            None if stub.scheduling_eligibility == "ineligible" => (
                false,
                Control::Nomad,
                Some("marked ineligible in Nomad".to_owned()),
                None,
                None,
            ),
            None => (true, Control::Default, None, None, None),
        };

        Self {
            name: stub.name.clone(),
            status: stub.status.clone(),
            up: stub.status == "ready",
            open,
            control,
            closed_reason,
            next_change_at,
            leases_end_at,
            memory_total_mb: capacity,
            memory_free_mb: capacity.saturating_sub(used),
            devices: live.len(),
            public_host: meta
                .and_then(|meta| meta.get("farm_address"))
                .filter(|host| !host.is_empty())
                .cloned(),
        }
    }

    /// When the node is expected to accept new devices again, if closed.
    pub(crate) const fn next_open_at(&self) -> Option<Timestamp> {
        if self.open { None } else { self.next_change_at }
    }

    /// One line for messages, such as `node-a (closed by the owner: maintenance, until …)`.
    pub(crate) fn describe_closed(&self) -> String {
        let reason = self.closed_reason.as_deref().unwrap_or("closed");
        self.next_open_at().map_or_else(
            || format!("{} ({reason})", self.name),
            |at| format!("{} ({reason}, reopens at {at})", self.name),
        )
    }
}

/// What the broker should do about a node's Nomad eligibility, given its
/// override.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EligibilityFix {
    /// Set eligibility to this value.
    Set(bool),
    /// The override lapsed: reopen the node and delete the override.
    Expire,
    /// Nothing to change.
    Keep,
}

pub(super) fn eligibility_fix(
    stub: &NodeStub,
    override_: Option<&Override>,
    now: Timestamp,
) -> EligibilityFix {
    let eligible = stub.scheduling_eligibility == "eligible";
    match override_ {
        Some(o) if !o.active(now) => EligibilityFix::Expire,
        Some(o) if o.open != eligible => EligibilityFix::Set(o.open),
        _ => EligibilityFix::Keep,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::nomad::{AllocatedResources, AllocatedTask, Memory, NodeResources};

    fn now() -> Timestamp {
        "2026-01-01T10:00:00Z".parse().unwrap()
    }

    fn stub() -> NodeStub {
        NodeStub {
            id: "n1".to_owned(),
            name: "node-a".to_owned(),
            status: "ready".to_owned(),
            scheduling_eligibility: "eligible".to_owned(),
            node_resources: Some(NodeResources {
                memory: Memory { memory_mb: 8000 },
            }),
            reserved_resources: Some(NodeResources {
                memory: Memory { memory_mb: 1000 },
            }),
            ..NodeStub::default()
        }
    }

    fn alloc(status: &str, memory: u64) -> AllocStub {
        let mut tasks = BTreeMap::new();
        tasks.insert(
            "t".to_owned(),
            AllocatedTask {
                memory: Memory { memory_mb: memory },
            },
        );
        AllocStub {
            node_id: "n1".to_owned(),
            desired_status: "run".to_owned(),
            client_status: status.to_owned(),
            allocated_resources: Some(AllocatedResources {
                tasks,
                ..AllocatedResources::default()
            }),
            ..AllocStub::default()
        }
    }

    fn closed(until: Option<&str>) -> Override {
        Override {
            open: false,
            until: until.map(|u| u.parse().unwrap()),
            reason: "maintenance".to_owned(),
            evict_at: None,
            set_at: now(),
        }
    }

    #[test]
    fn open_node_counts_free_memory() {
        let allocs = [
            alloc("running", 2000),
            alloc("complete", 3000),
            alloc("pending", 500),
        ];
        let view = NodeView::from_parts(&stub(), None, None, &allocs, now());
        assert!(view.up && view.open);
        assert_eq!(view.control, Control::Default);
        assert_eq!(view.memory_total_mb, 7000);
        assert_eq!(view.memory_free_mb, 4500);
        assert_eq!(view.devices, 2);
    }

    #[test]
    fn manual_close_until_a_time() {
        let o = closed(Some("2026-01-01T12:00:00Z"));
        let view = NodeView::from_parts(&stub(), None, Some(&o), &[], now());
        assert!(!view.open);
        assert_eq!(view.control, Control::Manual);
        assert_eq!(view.next_open_at(), o.until);
        assert!(view.describe_closed().contains("maintenance"));
    }

    #[test]
    fn lapsed_override_is_ignored_and_expired() {
        let o = closed(Some("2026-01-01T09:00:00Z"));
        let view = NodeView::from_parts(&stub(), None, Some(&o), &[], now());
        assert!(view.open);
        assert_eq!(
            eligibility_fix(&stub(), Some(&o), now()),
            EligibilityFix::Expire
        );
    }

    #[test]
    fn override_drives_eligibility() {
        let o = closed(None);
        assert_eq!(
            eligibility_fix(&stub(), Some(&o), now()),
            EligibilityFix::Set(false)
        );
        let ineligible = NodeStub {
            scheduling_eligibility: "ineligible".to_owned(),
            ..stub()
        };
        assert_eq!(
            eligibility_fix(&ineligible, Some(&o), now()),
            EligibilityFix::Keep
        );
        assert_eq!(
            eligibility_fix(&ineligible, None, now()),
            EligibilityFix::Keep
        );
    }

    #[test]
    fn nomad_side_ineligibility_is_reported() {
        let ineligible = NodeStub {
            scheduling_eligibility: "ineligible".to_owned(),
            ..stub()
        };
        let view = NodeView::from_parts(&ineligible, None, None, &[], now());
        assert!(!view.open);
        assert_eq!(view.control, Control::Nomad);
    }

    #[test]
    fn override_round_trips_through_variable_items() {
        let o = Override {
            evict_at: Some("2026-01-01T10:10:00Z".parse().unwrap()),
            ..closed(Some("2026-01-01T12:00:00Z"))
        };
        assert_eq!(Override::from_items(&o.to_items()), Some(o));
    }

    #[test]
    fn override_paths_stay_valid() {
        assert_eq!(override_path("node-a_1"), "farm/nodes/node-a_1");
        assert_eq!(
            override_path("node.example.com"),
            "farm/nodes/node~2eexample~2ecom"
        );
    }

    #[test]
    fn down_node_is_not_up() {
        let down = NodeStub {
            status: "down".to_owned(),
            ..stub()
        };
        assert!(!NodeView::from_parts(&down, None, None, &[], now()).up);
    }

    #[test]
    fn public_host_comes_from_meta() {
        let mut meta = BTreeMap::new();
        meta.insert("farm_address".to_owned(), "192.0.2.10".to_owned());
        let view = NodeView::from_parts(&stub(), Some(&meta), None, &[], now());
        assert_eq!(view.public_host.as_deref(), Some("192.0.2.10"));
    }
}
