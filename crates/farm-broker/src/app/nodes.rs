//! Node state as the farm sees it: up or down, open, closing or closed, who
//! decided that, and when it changes next.
//!
//! A node's hours come from the schedule file (or "always open" without
//! one); a manual override from the owner beats them until it lapses. The
//! broker turns both into one timeline ([`OpenTimes`]) and reads the state
//! off it: open, closing (the opening ends within `close_margin`: no new
//! devices, running ones continue) or closed (running devices end `grace`
//! after the opening ended). It applies the state as the node's eligibility
//! in Nomad.
//!
//! Nothing here keeps state of its own. The override lives in a Nomad
//! variable (`farm/nodes/<name>`) and the rest follows from the schedule and
//! the clock, so a restarted broker reaches the same answers. A lapsed
//! override is kept until the grace after its end has passed, because that
//! end is when the node closed.

use std::collections::BTreeMap;
use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use serde::Serialize;

use crate::app::duration::add;
use crate::app::nomad::{AllocStub, Node, NodeStub};
use crate::app::schedule::OpenTimes;
use crate::app::template::Template;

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
    /// When the override lapses and the node returns to its schedule.
    pub(crate) until: Option<Timestamp>,
    pub(crate) reason: String,
    /// For a close: when leases still running on the node are ended.
    pub(crate) evict_at: Option<Timestamp>,
    pub(crate) set_at: Timestamp,
    /// For a close that interrupted an owner's opening (still running, or
    /// in the grace after it): when that opening ends. The opening holds
    /// again once the close lapses, and devices keep its grace. An optional
    /// item, so records without it read as before.
    pub(crate) opened_until: Option<Timestamp>,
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
        if let Some(opened_until) = self.opened_until {
            items.insert("opened_until".to_owned(), opened_until.to_string());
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
            opened_until: time("opened_until"),
        })
    }

    /// Whether the override still applies at `now`.
    pub(crate) fn active(&self, now: Timestamp) -> bool {
        self.until.is_none_or(|until| now < until)
    }

    /// Whether a lapsed override is no longer needed: the grace after its
    /// end, and after the end of an opening it interrupted, has passed.
    pub(crate) fn spent(&self, now: Timestamp, grace: Duration) -> bool {
        self.until.is_some_and(|until| {
            let last = self.opened_until.map_or(until, |end| end.max(until));
            now >= add(last, grace)
        })
    }

    /// When the owner's opening this record stands for ends: an opening's
    /// own end, or for a close the end of the opening it interrupted.
    pub(crate) const fn opening_end(&self) -> Option<Timestamp> {
        if self.open {
            self.until
        } else {
            self.opened_until
        }
    }
}

/// The opening that a close made at `now` interrupts: the stored record's
/// opening, if it has not ended yet or is still in the grace after its end.
pub(super) fn interrupted_opening(
    stored: Option<&Override>,
    grace: Duration,
    now: Timestamp,
) -> Option<Timestamp> {
    stored
        .and_then(Override::opening_end)
        .filter(|end| now < add(*end, grace))
}

/// Where a node's hours come from, before any override.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Hours {
    /// No schedule file: always open.
    Unscheduled,
    /// The node's windows in the schedule file.
    Scheduled,
    /// A schedule file that does not list the node: never open.
    Unlisted,
}

/// Timing settings for node state.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Rules {
    /// New devices stop this long before an opening ends.
    pub(crate) close_margin: Duration,
    /// Running devices continue this long after an opening ends.
    pub(crate) grace: Duration,
    /// When this broker started. Devices whose deadline had already
    /// passed by then were never ended by it, so they get `grace` from
    /// this moment instead of ending at once.
    pub(crate) started_at: Timestamp,
}

/// Whether a node takes new devices.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum NodeState {
    /// New devices may start.
    Open,
    /// The opening ends within the close margin: no new devices, running
    /// ones continue.
    Closing,
    /// No new devices; running ones end at `leases_end_at`.
    Closed,
}

/// Who decides whether a node is open right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Control {
    /// No schedule and no override: the node is open.
    Default,
    /// The schedule file.
    Schedule,
    /// The owner opened or closed it for a while.
    Manual,
    /// Someone drained it or marked it ineligible in Nomad directly.
    Nomad,
}

/// A node's state at one moment, from its hours and override alone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Timing {
    pub(crate) state: NodeState,
    pub(crate) control: Control,
    pub(crate) closed_reason: Option<String>,
    /// While open or closing: when the opening ends, if in sight.
    pub(crate) closes_at: Option<Timestamp>,
    /// While closing or closed: when the node next opens, if in sight.
    pub(crate) opens_at: Option<Timestamp>,
    /// When the state changes next, if in sight.
    pub(crate) next_change_at: Option<Timestamp>,
    /// While closed: when devices still running there are ended.
    pub(crate) leases_end_at: Option<Timestamp>,
    /// Whether the broker sets the node's eligibility in Nomad. Without a
    /// schedule or an override it leaves eligibility to whoever set it.
    pub(crate) managed: bool,
}

fn minus(at: Timestamp, duration: Duration) -> Timestamp {
    SignedDuration::try_from(duration)
        .ok()
        .and_then(|duration| at.checked_sub(duration).ok())
        .unwrap_or(Timestamp::MIN)
}

fn earliest(a: Option<Timestamp>, b: Option<Timestamp>) -> Option<Timestamp> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// When devices running on a node must end by its hours (the schedule and
/// the owner's openings, `times`): `grace` after the opening that holds
/// them ends. `None` when that end is not in sight.
fn lease_deadline(
    times: &OpenTimes,
    stored: Option<&Override>,
    grace: Duration,
    now: Timestamp,
) -> Option<Timestamp> {
    if times.is_open(now) {
        return times.closes_after(now).map(|end| add(end, grace));
    }
    // The node closed when its last opening ended or when an owner's
    // opening ended (lapsed, or interrupted by a close and run out since),
    // whichever was later. A close's own end says nothing about when the
    // hours ended.
    let lapsed = stored
        .and_then(Override::opening_end)
        .filter(|end| *end <= now);
    let since = times.closed_since(now).max(lapsed);
    // Closed for longer than the schedule looks back: the deadline is long
    // past.
    Some(since.map_or(Timestamp::MIN, |since| add(since, grace)))
}

/// Works out a node's state at `now` from its hours (`times`, already
/// computed around `now`) and its stored override, active or lapsed.
pub(super) fn timing(
    hours: Hours,
    mut times: OpenTimes,
    stored: Option<&Override>,
    rules: Rules,
    now: Timestamp,
) -> Timing {
    let active = stored.filter(|o| o.active(now));
    // The hours that decide how long running devices may stay: the
    // schedule and the owner's openings. A manual close can end them
    // sooner, never later.
    if let Some(o) = active.filter(|o| o.open) {
        times.set(now, o.until, true);
    }
    // An opening that a close interrupted counts until its end: devices
    // keep its grace, and the node opens again if the close lapses first.
    let interrupted = stored
        .filter(|o| !o.open)
        .and_then(|o| o.opened_until)
        .filter(|end| *end > now);
    if let Some(end) = interrupted {
        times.set(now, Some(end), true);
    }
    let lease_deadline = lease_deadline(&times, stored, rules.grace, now);
    if let Some(o) = active.filter(|o| !o.open) {
        times.set(now, o.until, false);
    }
    let open_now = times.is_open(now);
    let closes_at = times.closes_after(now);
    let opens_at = (!open_now).then(|| times.opens_after(now)).flatten();
    let closing_from = closes_at.map(|at| minus(at, rules.close_margin));
    let state = match closing_from {
        _ if !open_now => NodeState::Closed,
        Some(from) if now >= from => NodeState::Closing,
        _ => NodeState::Open,
    };
    let control = match (active, hours) {
        (Some(_), _) => Control::Manual,
        (None, _) if interrupted.is_some() => Control::Manual,
        (None, Hours::Scheduled | Hours::Unlisted) => Control::Schedule,
        (None, Hours::Unscheduled) => Control::Default,
    };

    let opens_after_closing = || times.opens_after(now);
    let (next_change_at, opens_at) = match state {
        NodeState::Open => (closing_from, None),
        NodeState::Closing => (closes_at, opens_after_closing()),
        NodeState::Closed => (opens_at, opens_at),
    };

    let leases_end_at = match (state, active) {
        // The owner's close ends devices at its own time or when the hours
        // would have, whichever comes first; without its own time (keep
        // leases), when the hours would have.
        (NodeState::Closed, Some(o)) if !o.open => earliest(o.evict_at, lease_deadline),
        (NodeState::Closed, _) => lease_deadline,
        _ => None,
    };
    // A deadline that passed before this broker started was never
    // enforced: the schedule was just turned on, the node was left out of
    // it, or no broker ran then. Devices still running get the grace from
    // the start instead of ending without warning. Each restart can do
    // this only for devices still past their deadline, and a broker that
    // runs for `grace` ends them.
    let leases_end_at = leases_end_at.map(|at| {
        if at < rules.started_at {
            add(rules.started_at, rules.grace)
        } else {
            at
        }
    });

    let closed_reason = match state {
        NodeState::Open => None,
        NodeState::Closing => {
            let owner_until = active
                .filter(|o| o.open)
                .and_then(|o| o.until)
                .or(interrupted);
            let by_owner = owner_until.is_some() && owner_until == closes_at;
            let at = closes_at.map(|at| at.to_string()).unwrap_or_default();
            Some(if by_owner {
                format!("closing: the owner's opening ends at {at}; no new devices start")
            } else {
                format!("closing: its schedule window ends at {at}; no new devices start")
            })
        }
        NodeState::Closed => Some(match (active, hours) {
            (Some(o), _) if o.reason.is_empty() => "closed by the owner".to_owned(),
            (Some(o), _) => format!("closed by the owner: {}", o.reason),
            (None, Hours::Unlisted) => "closed: not in the schedule file".to_owned(),
            (None, _) => "closed by its schedule".to_owned(),
        }),
    };

    Timing {
        state,
        control,
        closed_reason,
        closes_at: closes_at.filter(|_| state != NodeState::Closed),
        opens_at,
        next_change_at,
        leases_end_at,
        managed: hours != Hours::Unscheduled || stored.is_some(),
    }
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
    pub(crate) state: NodeState,
    pub(crate) control: Control,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) closed_reason: Option<String>,
    /// When the node next switches state, if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) next_change_at: Option<Timestamp>,
    /// While open or closing: when the opening ends.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) closes_at: Option<Timestamp>,
    /// While closing or closed: when the node opens again.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) opens_at: Option<Timestamp>,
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
    /// Nomad's full record of the node, to match templates against.
    #[serde(skip)]
    pub(crate) details: Option<Node>,
}

impl NodeView {
    /// Combines Nomad's view of a node, its full record, its timing and the
    /// allocations placed on it.
    pub(crate) fn from_parts(
        stub: &NodeStub,
        details: Option<Node>,
        timing: Timing,
        allocs: &[AllocStub],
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

        // Nomad-side closes the broker does not manage win over its timing.
        let nomad_closed = if stub.drain {
            Some("draining in Nomad")
        } else if !timing.managed && stub.scheduling_eligibility == "ineligible" {
            Some("marked ineligible in Nomad")
        } else {
            None
        };
        let timing = match nomad_closed {
            Some(reason) => Timing {
                state: NodeState::Closed,
                control: Control::Nomad,
                closed_reason: Some(reason.to_owned()),
                closes_at: None,
                opens_at: None,
                next_change_at: None,
                leases_end_at: None,
                managed: timing.managed,
            },
            None => timing,
        };

        Self {
            name: stub.name.clone(),
            status: stub.status.clone(),
            up: stub.status == "ready",
            open: timing.state == NodeState::Open,
            state: timing.state,
            control: timing.control,
            closed_reason: timing.closed_reason,
            next_change_at: timing.next_change_at,
            closes_at: timing.closes_at,
            opens_at: timing.opens_at,
            leases_end_at: timing.leases_end_at,
            memory_total_mb: capacity,
            memory_free_mb: capacity.saturating_sub(used),
            devices: live.len(),
            public_host: details
                .as_ref()
                .and_then(|node| node.meta.as_ref())
                .and_then(|meta| meta.get("farm_address"))
                .filter(|host| !host.is_empty())
                .cloned(),
            details,
        }
    }

    /// Whether the node could start this template's device right now: up,
    /// open, able to run it, with its memory free. A node without a full
    /// record from Nomad cannot be judged and does not count.
    pub(crate) fn starts_now(&self, template: &Template) -> bool {
        let free = self.memory_free_mb;
        self.up
            && self.open
            && free >= template.memory_mb
            && self
                .details
                .as_ref()
                .is_some_and(|details| template.placement.allows(details, true))
    }

    /// When the node is expected to accept new devices again, if closed.
    pub(crate) const fn next_open_at(&self) -> Option<Timestamp> {
        if self.open { None } else { self.opens_at }
    }

    /// One line for messages, such as `node-a (closed by the owner: maintenance, reopens at …)`.
    pub(crate) fn describe_closed(&self) -> String {
        let reason = self.closed_reason.as_deref().unwrap_or("closed");
        self.next_open_at().map_or_else(
            || format!("{} ({reason})", self.name),
            |at| format!("{} ({reason}, reopens at {at})", self.name),
        )
    }
}

/// What `resume` does with a node's stored override.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Resume {
    /// Nothing stored, or nothing to change.
    Keep,
    /// Store this override instead.
    Replace(Override),
    /// Drop the stored override.
    Delete,
}

/// Returns a node to its schedule at `now`. Ending an owner's opening early
/// is like its time running out now, so it is kept with `until = now`:
/// leases get the grace from that moment, as after any opening. An opening
/// that already lapsed is kept as it is, for the grace after its end. A
/// close that interrupted an opening ends that opening the same way (now,
/// or when it ran out if that was earlier). Any other close is dropped: the
/// schedule's deadline for leases is never earlier than a close's (see
/// [`timing`]).
pub(super) fn resume(stored: Option<&Override>, now: Timestamp) -> Resume {
    match stored {
        None => Resume::Keep,
        Some(o) if o.open && o.active(now) => Resume::Replace(Override {
            until: Some(now),
            ..o.clone()
        }),
        Some(o) if o.open => Resume::Keep,
        Some(o) => o.opened_until.map_or(Resume::Delete, |end| {
            Resume::Replace(Override {
                open: true,
                until: Some(end.min(now)),
                reason: String::new(),
                evict_at: None,
                set_at: now,
                opened_until: None,
            })
        }),
    }
}

/// What the broker must change in Nomad for a node.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct NodeFix {
    /// Set the node's eligibility to this.
    pub(crate) eligible: Option<bool>,
    /// Delete the stored override: it lapsed and its grace has passed.
    pub(crate) delete_override: bool,
}

pub(super) fn node_fix(
    stub: &NodeStub,
    timing: &Timing,
    stored: Option<&Override>,
    grace: Duration,
    now: Timestamp,
) -> NodeFix {
    let eligible = stub.scheduling_eligibility == "eligible";
    let wanted = timing.state == NodeState::Open;
    // A draining node is Nomad's business until the drain ends.
    let manage = timing.managed && !stub.drain;
    NodeFix {
        eligible: (manage && wanted != eligible).then_some(wanted),
        delete_override: stored.is_some_and(|o| !o.active(now) && o.spent(now, grace)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::nomad::{AllocatedResources, AllocatedTask, Memory, NodeResources};
    use crate::app::schedule::Schedule;

    fn at(raw: &str) -> Timestamp {
        format!("2026-01-07T{raw}:00Z").parse().unwrap()
    }

    fn mins(n: i64) -> SignedDuration {
        SignedDuration::from_mins(n)
    }

    /// node-a opens on weekdays from 10:00 to 12:00 UTC; 2026-01-07 is a
    /// Wednesday. Margin 15 minutes, grace 10.
    fn schedule() -> Schedule {
        Schedule::parse(
            "timezone: UTC\nclose_margin: 15m\ngrace: 10m\nnodes:\n  node-a:\n    windows:\n      - { days: mon-fri, from: \"10:00\", to: \"12:00\" }\n",
        )
        .unwrap()
    }

    /// The broker started at 08:00 that day.
    fn rules() -> Rules {
        Rules {
            close_margin: Duration::from_mins(15),
            grace: Duration::from_mins(10),
            started_at: at("08:00"),
        }
    }

    fn scheduled(now: Timestamp, stored: Option<&Override>) -> Timing {
        let times = schedule().open_times("node-a", now).unwrap();
        timing(Hours::Scheduled, times, stored, rules(), now)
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

    fn manual(open: bool, until: Option<Timestamp>, set_at: Timestamp) -> Override {
        Override {
            open,
            until,
            reason: if open {
                String::new()
            } else {
                "maintenance".to_owned()
            },
            evict_at: (!open).then(|| set_at + mins(10)),
            set_at,
            opened_until: None,
        }
    }

    fn unscheduled(now: Timestamp, stored: Option<&Override>) -> Timing {
        timing(
            Hours::Unscheduled,
            OpenTimes::always(now),
            stored,
            Rules::default(),
            now,
        )
    }

    #[test]
    fn window_opens() {
        let before = scheduled(at("09:59"), None);
        assert_eq!(before.state, NodeState::Closed);
        assert_eq!(before.control, Control::Schedule);
        assert_eq!(before.next_change_at, Some(at("10:00")));
        assert_eq!(before.opens_at, Some(at("10:00")));
        assert_eq!(
            before.closed_reason.as_deref(),
            Some("closed by its schedule")
        );

        let open = scheduled(at("10:00"), None);
        assert_eq!(open.state, NodeState::Open);
        assert_eq!(open.closes_at, Some(at("12:00")));
        assert_eq!(open.next_change_at, Some(at("11:45")), "closing starts");
        assert_eq!(open.closed_reason, None);
        assert_eq!(open.leases_end_at, None);
    }

    #[test]
    fn close_margin_boundary() {
        assert_eq!(
            scheduled(at("11:45") - SignedDuration::from_secs(1), None).state,
            NodeState::Open
        );
        let closing = scheduled(at("11:45"), None);
        assert_eq!(closing.state, NodeState::Closing, "15 minutes left");
        assert_eq!(closing.next_change_at, Some(at("12:00")));
        assert_eq!(closing.closes_at, Some(at("12:00")));
        assert_eq!(
            closing.opens_at,
            Some("2026-01-08T10:00:00Z".parse().unwrap()),
            "the next window, for queued leases"
        );
        assert_eq!(closing.leases_end_at, None, "running leases continue");
        assert!(
            closing
                .closed_reason
                .unwrap()
                .contains("schedule window ends")
        );
    }

    #[test]
    fn grace_after_the_window() {
        let closed = scheduled(at("12:00"), None);
        assert_eq!(closed.state, NodeState::Closed);
        assert_eq!(closed.leases_end_at, Some(at("12:10")));
        // A restarted broker computes the same deadline later on.
        assert_eq!(
            scheduled(at("12:07"), None).leases_end_at,
            Some(at("12:10"))
        );
        assert_eq!(
            scheduled(at("18:00"), None).leases_end_at,
            Some(at("12:10"))
        );
    }

    #[test]
    fn zero_margin_and_grace() {
        let times = schedule().open_times("node-a", at("11:59")).unwrap();
        let open = timing(Hours::Scheduled, times, None, Rules::default(), at("11:59"));
        assert_eq!(open.state, NodeState::Open);
        assert_eq!(open.next_change_at, Some(at("12:00")));
        let times = schedule().open_times("node-a", at("12:00")).unwrap();
        let closed = timing(Hours::Scheduled, times, None, Rules::default(), at("12:00"));
        assert_eq!(closed.leases_end_at, Some(at("12:00")));
    }

    #[test]
    fn manual_pause_beats_the_window_and_lapses() {
        let pause = manual(false, Some(at("11:00")), at("10:30"));
        let paused = scheduled(at("10:30"), Some(&pause));
        assert_eq!(paused.state, NodeState::Closed);
        assert_eq!(paused.control, Control::Manual);
        assert_eq!(paused.opens_at, Some(at("11:00")));
        assert_eq!(paused.next_change_at, Some(at("11:00")));
        assert_eq!(paused.leases_end_at, Some(at("10:40")));
        assert!(paused.closed_reason.unwrap().contains("maintenance"));

        let back = scheduled(at("11:00"), Some(&pause));
        assert_eq!(back.state, NodeState::Open);
        assert_eq!(back.control, Control::Schedule);
    }

    fn pause(set_at: Timestamp, until: Timestamp, evict_at: Option<Timestamp>) -> Override {
        Override {
            open: false,
            until: Some(until),
            reason: String::new(),
            evict_at,
            set_at,
            opened_until: None,
        }
    }

    #[test]
    fn a_pause_never_lets_leases_outlive_the_schedule() {
        // The window ended at 12:00: leases end at 12:10 whatever the pause
        // set after it says.
        for evict_at in [Some(at("12:15")), Some(at("14:05")), None] {
            let late = pause(at("12:05"), at("13:05"), evict_at);
            assert_eq!(
                scheduled(at("12:06"), Some(&late)).leases_end_at,
                Some(at("12:10")),
                "evict_at {evict_at:?}"
            );
        }
        // Keeping leases inside the window keeps them to the window's end
        // plus the grace, not forever.
        let keep = pause(at("11:00"), at("13:00"), None);
        assert_eq!(
            scheduled(at("11:00"), Some(&keep)).leases_end_at,
            Some(at("12:10"))
        );
        assert_eq!(
            scheduled(at("12:30"), Some(&keep)).leases_end_at,
            Some(at("12:10"))
        );
        // A shorter grace than the schedule's still wins.
        let short = pause(at("11:00"), at("13:00"), Some(at("11:05")));
        assert_eq!(
            scheduled(at("11:00"), Some(&short)).leases_end_at,
            Some(at("11:05"))
        );
    }

    #[test]
    fn a_lapsed_pause_does_not_move_the_deadline() {
        let short = pause(at("11:58"), at("12:03"), Some(at("12:08")));
        assert_eq!(
            scheduled(at("12:00"), Some(&short)).leases_end_at,
            Some(at("12:08"))
        );
        // Lapsed at 12:03: the schedule's deadline again, not 12:03 + grace.
        assert_eq!(
            scheduled(at("12:04"), Some(&short)).leases_end_at,
            Some(at("12:10"))
        );
    }

    #[test]
    fn manual_open_beats_the_schedule_and_lapses_with_grace() {
        let open = manual(true, Some(at("14:00")), at("12:30"));
        let opened = scheduled(at("12:30"), Some(&open));
        assert_eq!(opened.state, NodeState::Open);
        assert_eq!(opened.control, Control::Manual);
        assert_eq!(opened.closes_at, Some(at("14:00")));
        assert_eq!(opened.next_change_at, Some(at("13:45")));

        let closing = scheduled(at("13:50"), Some(&open));
        assert_eq!(closing.state, NodeState::Closing);
        assert!(closing.closed_reason.unwrap().contains("owner's opening"));

        // Lapsed: back to the schedule, which is closed. Leases get the
        // grace from the end of the opening, not from the window's end.
        let lapsed = scheduled(at("14:05"), Some(&open));
        assert_eq!(lapsed.state, NodeState::Closed);
        assert_eq!(lapsed.control, Control::Schedule);
        assert_eq!(lapsed.leases_end_at, Some(at("14:10")));
    }

    /// An owner's command, as the broker stores it.
    #[derive(Clone, Copy, Debug)]
    enum Command {
        /// `farm node open --until <time>`.
        Open(&'static str),
        /// `farm node pause --until <time>`, with `--grace <minutes>` or,
        /// for `None`, `--keep-leases`.
        Pause(&'static str, Option<i64>),
        /// `farm node resume`.
        Resume,
    }

    /// The node's record after `command` at `now`, as the broker writes it.
    fn command(stored: Option<Override>, command: Command, now: Timestamp) -> Option<Override> {
        match command {
            Command::Open(until) => Some(Override {
                open: true,
                until: Some(at(until)),
                reason: String::new(),
                evict_at: None,
                set_at: now,
                opened_until: None,
            }),
            Command::Pause(until, grace) => Some(Override {
                open: false,
                until: Some(at(until)),
                reason: String::new(),
                evict_at: grace.map(|grace| now + mins(grace)),
                set_at: now,
                opened_until: interrupted_opening(stored.as_ref(), rules().grace, now),
            }),
            Command::Resume => match resume(stored.as_ref(), now) {
                Resume::Keep => stored,
                Resume::Replace(o) => Some(o),
                Resume::Delete => None,
            },
        }
    }

    /// One row: commands at given times, then the state and the lease
    /// deadline expected at given times.
    struct Pair {
        name: &'static str,
        commands: &'static [(&'static str, Command)],
        checks: &'static [(&'static str, NodeState, Option<&'static str>)],
    }

    const fn pair(
        name: &'static str,
        commands: &'static [(&'static str, Command)],
        checks: &'static [(&'static str, NodeState, Option<&'static str>)],
    ) -> Pair {
        Pair {
            name,
            commands,
            checks,
        }
    }

    /// Every pair of owner commands (open then pause, pause then open, open
    /// then resume, pause then resume), each inside the 10:00-12:00 window,
    /// outside it, and in a grace after an opening ended. The schedule's
    /// grace is 10 minutes; pauses use 5 so the two can be told apart.
    const PAIRS: &[Pair] = {
        use Command::{Open, Pause, Resume};
        use NodeState::{Closed, Closing, Open as Opened};
        &[
            // Open, then pause.
            pair(
                "open then pause, inside the window",
                &[("10:30", Open("14:00")), ("11:00", Pause("11:30", Some(5)))],
                &[
                    ("11:01", Closed, Some("11:05")),
                    ("11:31", Opened, None),
                    ("13:50", Closing, None),
                    ("14:05", Closed, Some("14:10")),
                ],
            ),
            pair(
                "open then pause keeping leases, inside the window",
                &[("10:30", Open("14:00")), ("11:00", Pause("11:30", None))],
                &[("11:01", Closed, Some("14:10"))],
            ),
            pair(
                "open then pause, outside the window",
                &[("12:30", Open("14:00")), ("13:00", Pause("13:30", Some(5)))],
                &[
                    ("13:01", Closed, Some("13:05")),
                    ("13:31", Opened, None),
                    ("14:05", Closed, Some("14:10")),
                ],
            ),
            pair(
                "open then pause keeping leases, outside the window",
                &[("12:30", Open("14:00")), ("13:00", Pause("13:30", None))],
                &[
                    ("13:01", Closed, Some("14:10")),
                    ("14:05", Closed, Some("14:10")),
                ],
            ),
            pair(
                "open then pause with a grace longer than the opening's",
                &[
                    ("12:30", Open("14:00")),
                    ("13:55", Pause("15:00", Some(30))),
                ],
                &[("13:56", Closed, Some("14:10"))],
            ),
            pair(
                "open then pause, in the opening's grace",
                &[("12:30", Open("14:00")), ("14:03", Pause("14:30", Some(5)))],
                &[
                    ("14:04", Closed, Some("14:08")),
                    ("14:31", Closed, Some("14:10")),
                ],
            ),
            pair(
                "open then pause keeping leases, in the opening's grace",
                &[("12:30", Open("14:00")), ("14:03", Pause("14:30", None))],
                &[("14:04", Closed, Some("14:10"))],
            ),
            pair(
                "open, pause, pause again",
                &[
                    ("12:30", Open("14:00")),
                    ("13:00", Pause("13:30", None)),
                    ("13:10", Pause("15:00", None)),
                ],
                &[
                    ("13:11", Closed, Some("14:10")),
                    ("14:30", Closed, Some("14:10")),
                ],
            ),
            // Pause, then open.
            pair(
                "pause then open, inside the window",
                &[("10:30", Pause("11:30", Some(5))), ("10:32", Open("14:00"))],
                &[("10:33", Opened, None), ("14:05", Closed, Some("14:10"))],
            ),
            pair(
                "pause then open, outside the window",
                &[("12:30", Pause("15:00", Some(5))), ("13:00", Open("14:00"))],
                &[("13:01", Opened, None), ("14:05", Closed, Some("14:10"))],
            ),
            pair(
                "pause then open, in the window's grace",
                &[("12:03", Pause("13:00", None)), ("12:05", Open("13:00"))],
                &[("12:06", Opened, None), ("13:05", Closed, Some("13:10"))],
            ),
            // Open, then resume.
            pair(
                "open then resume, inside the window",
                &[("10:30", Open("14:00")), ("11:00", Resume)],
                &[("11:01", Opened, None), ("12:05", Closed, Some("12:10"))],
            ),
            pair(
                "open then resume, outside the window",
                &[("12:30", Open("14:00")), ("13:00", Resume)],
                &[("13:01", Closed, Some("13:10"))],
            ),
            pair(
                "open then resume, in the opening's grace",
                &[("12:30", Open("14:00")), ("14:03", Resume)],
                &[("14:04", Closed, Some("14:10"))],
            ),
            // Pause, then resume.
            pair(
                "pause then resume, inside the window",
                &[("10:30", Pause("11:30", Some(5))), ("10:32", Resume)],
                &[("10:33", Opened, None)],
            ),
            pair(
                "pause then resume, outside the window",
                &[("12:30", Pause("15:00", Some(5))), ("12:40", Resume)],
                &[("12:41", Closed, Some("12:10"))],
            ),
            pair(
                "pause then resume, in the window's grace",
                &[("12:03", Pause("13:00", None)), ("12:05", Resume)],
                &[("12:06", Closed, Some("12:10"))],
            ),
            pair(
                "pause over an opening then resume, outside the window",
                &[
                    ("12:30", Open("14:00")),
                    ("13:00", Pause("15:00", None)),
                    ("13:20", Resume),
                ],
                &[("13:21", Closed, Some("13:30"))],
            ),
            pair(
                "pause over an opening then resume, in the opening's grace",
                &[
                    ("12:30", Open("14:00")),
                    ("14:03", Pause("15:00", None)),
                    ("14:05", Resume),
                ],
                &[("14:06", Closed, Some("14:10"))],
            ),
        ]
    };

    #[test]
    fn command_pairs_keep_leases_to_the_right_deadline() {
        for Pair {
            name,
            commands,
            checks,
        } in PAIRS
        {
            let mut stored = None;
            for (when, step) in *commands {
                stored = command(stored, *step, at(when));
            }
            for (when, state, leases_end_at) in *checks {
                let timing = scheduled(at(when), stored.as_ref());
                assert_eq!(timing.state, *state, "{name}, at {when}: {timing:?}");
                assert_eq!(
                    timing.leases_end_at,
                    leases_end_at.map(at),
                    "{name}, at {when}: {timing:?}"
                );
            }
        }
    }

    #[test]
    fn a_close_keeps_the_record_until_the_opening_it_interrupted_is_spent() {
        let pause = command(
            command(None, Command::Open("14:00"), at("12:30")),
            Command::Pause("13:30", None),
            at("13:00"),
        )
        .unwrap();
        assert_eq!(pause.opened_until, Some(at("14:00")));
        assert_eq!(Override::from_items(&pause.to_items()), Some(pause.clone()));
        let grace = rules().grace;
        assert!(!pause.spent(at("13:45"), grace), "the opening still holds");
        assert!(!pause.spent(at("14:09"), grace));
        assert!(pause.spent(at("14:10"), grace));
        // A record written without the item reads as before.
        let mut old = pause.to_items();
        old.remove("opened_until");
        assert_eq!(Override::from_items(&old).unwrap().opened_until, None);
    }

    #[test]
    fn resume_keeps_the_grace_of_an_opening() {
        // Window 10:00-12:00, opened until 14:00: leases end at 14:10.
        let open = manual(true, Some(at("14:00")), at("12:30"));
        let stored = |resume: Resume| match resume {
            Resume::Keep => Some(open.clone()),
            Resume::Replace(o) => Some(o),
            Resume::Delete => None,
        };

        // Resumed during the opening: it ends now, leases get the grace.
        let early = stored(resume(Some(&open), at("13:00")));
        assert_eq!(early.as_ref().and_then(|o| o.until), Some(at("13:00")));
        assert_eq!(
            scheduled(at("13:01"), early.as_ref()).leases_end_at,
            Some(at("13:10"))
        );

        // Resumed after it lapsed, during its grace: nothing changes.
        assert_eq!(resume(Some(&open), at("14:03")), Resume::Keep);
        let late = stored(resume(Some(&open), at("14:03")));
        assert_eq!(
            scheduled(at("14:03"), late.as_ref()).leases_end_at,
            Some(at("14:10"))
        );

        // A pause is dropped; nothing stored stays nothing.
        let pause = manual(false, Some(at("11:00")), at("10:30"));
        assert_eq!(resume(Some(&pause), at("10:40")), Resume::Delete);
        assert_eq!(resume(None, at("10:40")), Resume::Keep);
    }

    #[test]
    fn manual_open_joins_the_next_window() {
        let open = manual(true, Some(at("10:00")), at("09:00"));
        let opened = scheduled(at("09:00"), Some(&open));
        assert_eq!(opened.state, NodeState::Open);
        assert_eq!(opened.closes_at, Some(at("12:00")));
    }

    #[test]
    fn lapsed_override_is_kept_through_its_grace() {
        let open = manual(true, Some(at("14:00")), at("12:30"));
        let lapsed_timing = scheduled(at("14:05"), Some(&open));
        let fix = node_fix(
            &stub(),
            &lapsed_timing,
            Some(&open),
            Duration::from_mins(10),
            at("14:05"),
        );
        assert_eq!(fix.eligible, Some(false));
        assert!(!fix.delete_override);
        let fix = node_fix(
            &stub(),
            &lapsed_timing,
            Some(&open),
            Duration::from_mins(10),
            at("14:10"),
        );
        assert!(fix.delete_override);
    }

    #[test]
    fn deadlines_that_passed_before_the_start_count_from_it() {
        let started = |started_at: Timestamp| Rules {
            started_at,
            ..rules()
        };
        let closed = |now: Timestamp, rules: Rules| {
            let times = schedule().open_times("node-a", now).unwrap();
            timing(Hours::Scheduled, times, None, rules, now).leases_end_at
        };
        // The window ended at 12:00, so leases end at 12:10. A broker that
        // starts at 13:00 (the schedule just turned on) gives the devices it
        // finds the grace from its start instead of stopping them at once.
        assert_eq!(closed(at("13:00"), started(at("13:00"))), Some(at("13:10")));
        assert_eq!(closed(at("13:20"), started(at("13:00"))), Some(at("13:10")));
        // A restart before the deadline keeps it: restarts mid-grace do not
        // extend it.
        assert_eq!(closed(at("12:05"), started(at("12:05"))), Some(at("12:10")));
        // A node listed with no windows, or left out: from the start too.
        let now = at("09:00");
        for hours in [Hours::Scheduled, Hours::Unlisted] {
            let never = timing(hours, OpenTimes::never(now), None, rules(), now);
            assert_eq!(never.leases_end_at, Some(at("08:10")), "{hours:?}");
        }
        // A pause whose own deadline passed before the start, too.
        let pause = pause(at("07:00"), at("13:00"), Some(at("07:10")));
        assert_eq!(
            scheduled(at("08:00"), Some(&pause)).leases_end_at,
            Some(at("08:10"))
        );
    }

    #[test]
    fn unlisted_nodes_are_closed() {
        let now = at("10:30");
        let closed = timing(Hours::Unlisted, OpenTimes::never(now), None, rules(), now);
        assert_eq!(closed.state, NodeState::Closed);
        assert_eq!(closed.control, Control::Schedule);
        assert_eq!(closed.opens_at, None);
        assert_eq!(
            closed.leases_end_at,
            Some(at("08:10")),
            "devices found there at start get the grace from the start"
        );
        assert!(
            closed
                .closed_reason
                .unwrap()
                .contains("not in the schedule")
        );
        assert!(closed.managed);
    }

    #[test]
    fn without_a_schedule_nodes_are_open_and_left_alone() {
        let open = unscheduled(at("03:00"), None);
        assert_eq!(open.state, NodeState::Open);
        assert_eq!(open.control, Control::Default);
        assert_eq!(open.next_change_at, None);
        assert!(!open.managed);

        let ineligible = NodeStub {
            scheduling_eligibility: "ineligible".to_owned(),
            ..stub()
        };
        let view = NodeView::from_parts(&ineligible, None, open.clone(), &[]);
        assert!(!view.open);
        assert_eq!(view.control, Control::Nomad);
        assert_eq!(
            node_fix(&ineligible, &open, None, Duration::ZERO, at("03:00")).eligible,
            None
        );
    }

    #[test]
    fn manual_close_without_a_schedule() {
        let close = manual(false, Some(at("12:00")), at("10:00"));
        let closed = unscheduled(at("10:00"), Some(&close));
        assert_eq!(closed.state, NodeState::Closed);
        assert_eq!(closed.opens_at, Some(at("12:00")));
        assert!(closed.managed);
        assert_eq!(
            node_fix(&stub(), &closed, Some(&close), Duration::ZERO, at("10:00")).eligible,
            Some(false)
        );
        let lapsed = unscheduled(at("12:00"), Some(&close));
        assert_eq!(lapsed.state, NodeState::Open);
        let ineligible = NodeStub {
            scheduling_eligibility: "ineligible".to_owned(),
            ..stub()
        };
        let fix = node_fix(
            &ineligible,
            &lapsed,
            Some(&close),
            Duration::ZERO,
            at("12:00"),
        );
        assert_eq!(fix.eligible, Some(true));
        assert!(fix.delete_override);
    }

    #[test]
    fn draining_wins_and_is_left_to_nomad() {
        let draining = NodeStub {
            drain: true,
            scheduling_eligibility: "ineligible".to_owned(),
            ..stub()
        };
        let timing = scheduled(at("10:30"), None);
        assert_eq!(
            node_fix(&draining, &timing, None, Duration::ZERO, at("10:30")).eligible,
            None
        );
        let view = NodeView::from_parts(&draining, None, timing, &[]);
        assert_eq!(view.control, Control::Nomad);
        assert!(!view.open);
    }

    #[test]
    fn open_node_counts_free_memory() {
        let allocs = [
            alloc("running", 2000),
            alloc("complete", 3000),
            alloc("pending", 500),
        ];
        let view = NodeView::from_parts(&stub(), None, unscheduled(at("10:00"), None), &allocs);
        assert!(view.up && view.open);
        assert_eq!(view.memory_total_mb, 7000);
        assert_eq!(view.memory_free_mb, 4500);
        assert_eq!(view.devices, 2);
    }

    #[test]
    fn starts_now_needs_an_open_node_with_room() {
        let template = Template::from_job(&crate::app::template::tests::job()).unwrap();
        let details = || Some(Node::default());
        let open = |allocs: &[AllocStub]| {
            NodeView::from_parts(&stub(), details(), unscheduled(at("10:00"), None), allocs)
        };
        // 7000 MB for jobs; the template takes 4096.
        assert!(open(&[alloc("running", 2900)]).starts_now(&template));
        assert!(
            !open(&[alloc("running", 3000)]).starts_now(&template),
            "full"
        );
        let closed = NodeView::from_parts(&stub(), details(), scheduled(at("12:30"), None), &[]);
        assert!(!closed.starts_now(&template), "closed");
        let unknown = NodeView::from_parts(&stub(), None, unscheduled(at("10:00"), None), &[]);
        assert!(!unknown.starts_now(&template), "no record to match against");
        let down = NodeView::from_parts(
            &NodeStub {
                status: "down".to_owned(),
                ..stub()
            },
            details(),
            unscheduled(at("10:00"), None),
            &[],
        );
        assert!(!down.starts_now(&template), "down");
    }

    #[test]
    fn closed_view_describes_itself() {
        let view = NodeView::from_parts(&stub(), None, scheduled(at("12:30"), None), &[]);
        assert_eq!(
            view.next_open_at(),
            Some("2026-01-08T10:00:00Z".parse().unwrap())
        );
        let line = view.describe_closed();
        assert!(
            line.contains("closed by its schedule") && line.contains("reopens at"),
            "{line}"
        );
    }

    #[test]
    fn override_round_trips_through_variable_items() {
        let o = manual(false, Some(at("12:00")), at("10:00"));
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
        assert!(!NodeView::from_parts(&down, None, unscheduled(at("10:00"), None), &[]).up);
    }

    #[test]
    fn public_host_comes_from_meta() {
        let mut meta = BTreeMap::new();
        meta.insert("farm_address".to_owned(), "192.0.2.10".to_owned());
        let node = Node {
            meta: Some(meta),
            ..Node::default()
        };
        let view = NodeView::from_parts(&stub(), Some(node), unscheduled(at("10:00"), None), &[]);
        assert_eq!(view.public_host.as_deref(), Some("192.0.2.10"));
    }
}
