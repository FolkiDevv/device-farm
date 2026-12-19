//! Which nodes a template can run on, judged from the job itself.
//!
//! A closed node is ineligible in Nomad, so Nomad never evaluates it, and a
//! queued lease's placement failure cannot say which closed node would take
//! it. The broker answers that itself from the template's datacenters, node
//! pool, task drivers and constraints, so a waiting lease names the next
//! opening of a node that can actually run it.
//!
//! The check errs towards "can run": an operator or target the broker does
//! not evaluate (such as `regexp`, `version` or `distinct_hosts`) counts as
//! satisfied. Nomad still makes the real placement.

use serde::Deserialize;

use crate::app::nomad::Node;

/// A Nomad constraint as the parsed job carries it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct Constraint {
    #[serde(rename = "LTarget")]
    l_target: String,
    #[serde(rename = "RTarget")]
    r_target: String,
    operand: String,
}

/// Where a template's job may be placed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Placement {
    /// Datacenter patterns (`*` globs); empty means any.
    pub(crate) datacenters: Vec<String>,
    /// Node pool; empty means `default`, `all` means any.
    pub(crate) node_pool: String,
    /// Drivers the tasks use.
    pub(crate) drivers: Vec<String>,
    /// Constraints of the job, the group and the tasks.
    pub(crate) constraints: Vec<Constraint>,
}

/// A target resolved against a node.
enum Target {
    Value(String),
    Unset,
    /// A target the broker does not resolve.
    Unknown,
}

fn resolve(target: &str, node: &Node) -> Target {
    let Some(inner) = target
        .trim()
        .strip_prefix("${")
        .and_then(|rest| rest.strip_suffix('}'))
    else {
        return Target::Value(target.to_owned());
    };
    let found = |value: Option<&String>| value.cloned().map_or(Target::Unset, Target::Value);
    match inner {
        "node.unique.id" => Target::Value(node.id.clone()),
        "node.unique.name" => Target::Value(node.name.clone()),
        "node.datacenter" => Target::Value(node.datacenter.clone()),
        "node.class" => Target::Value(node.class.clone()),
        "node.pool" => Target::Value(pool_name(&node.pool).to_owned()),
        other => match other.split_once('.') {
            Some(("attr", key)) => found(node.attributes.get(key)),
            Some(("meta", key)) => found(node.meta.as_ref().and_then(|meta| meta.get(key))),
            _ => Target::Unknown,
        },
    }
}

const fn pool_name(pool: &str) -> &str {
    if pool.is_empty() { "default" } else { pool }
}

fn compare(left: &str, right: &str) -> std::cmp::Ordering {
    match (left.trim().parse::<f64>(), right.trim().parse::<f64>()) {
        (Ok(l), Ok(r)) => l.total_cmp(&r),
        _ => left.cmp(right),
    }
}

fn set(value: &str) -> Vec<&str> {
    value
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .collect()
}

impl Constraint {
    fn allows(&self, node: &Node) -> bool {
        let left = resolve(&self.l_target, node);
        let right = resolve(&self.r_target, node);
        let (left, right) = match (left, right) {
            (Target::Unknown, _) | (_, Target::Unknown) => return true,
            (Target::Value(l), Target::Value(r)) => (Some(l), Some(r)),
            (Target::Value(l), Target::Unset) => (Some(l), None),
            (Target::Unset, Target::Value(r)) => (None, Some(r)),
            (Target::Unset, Target::Unset) => (None, None),
        };
        let both = left.as_deref().zip(right.as_deref());
        match self.operand.as_str() {
            "" | "=" | "==" | "is" => both.is_some_and(|(l, r)| l == r),
            "!=" | "not" => left != right,
            "<" => both.is_some_and(|(l, r)| compare(l, r).is_lt()),
            "<=" => both.is_some_and(|(l, r)| compare(l, r).is_le()),
            ">" => both.is_some_and(|(l, r)| compare(l, r).is_gt()),
            ">=" => both.is_some_and(|(l, r)| compare(l, r).is_ge()),
            "is_set" => left.is_some(),
            "is_not_set" => left.is_none(),
            "set_contains" | "set_contains_all" => both.is_some_and(|(l, r)| {
                let have = set(l);
                set(r).iter().all(|item| have.contains(item))
            }),
            "set_contains_any" => both.is_some_and(|(l, r)| {
                let have = set(l);
                set(r).iter().any(|item| have.contains(item))
            }),
            _ => true,
        }
    }
}

/// Matches `value` against a pattern where `*` stands for any text.
fn glob(pattern: &str, value: &str) -> bool {
    let Some((first, rest)) = pattern.split_once('*') else {
        return pattern == value;
    };
    let Some(mut remaining) = value.strip_prefix(first) else {
        return false;
    };
    let mut parts: Vec<&str> = rest.split('*').collect();
    let last = parts.pop().unwrap_or_default();
    for part in parts {
        match remaining.find(part) {
            Some(at) => remaining = remaining.get(at + part.len()..).unwrap_or_default(),
            None => return false,
        }
    }
    remaining.ends_with(last)
}

impl Placement {
    /// Whether the job could be placed on `node` if it were open and had
    /// room. A node that is not `up` keeps the driver health it last
    /// reported, which says nothing about when it returns, so only a
    /// driver's presence counts there.
    pub(crate) fn allows(&self, node: &Node, up: bool) -> bool {
        let datacenter = self.datacenters.is_empty()
            || self
                .datacenters
                .iter()
                .any(|pattern| glob(pattern, &node.datacenter));
        let pool = match pool_name(&self.node_pool) {
            "all" => true,
            pool => pool == pool_name(&node.pool),
        };
        let drivers = self.drivers.iter().all(|driver| {
            node.drivers
                .get(driver)
                .is_some_and(|info| info.detected && (info.healthy || !up))
        });
        datacenter
            && pool
            && drivers
            && self
                .constraints
                .iter()
                .all(|constraint| constraint.allows(node))
    }

    /// Reads the placement rules from a job Nomad has parsed.
    pub(crate) fn from_job(job: &serde_json::Value) -> Self {
        #[derive(Default, Deserialize)]
        #[serde(rename_all = "PascalCase", default)]
        struct Job {
            datacenters: Vec<String>,
            node_pool: String,
            constraints: Option<Vec<Constraint>>,
            task_groups: Vec<Group>,
        }
        #[derive(Default, Deserialize)]
        #[serde(rename_all = "PascalCase", default)]
        struct Group {
            constraints: Option<Vec<Constraint>>,
            tasks: Vec<Task>,
        }
        #[derive(Default, Deserialize)]
        #[serde(rename_all = "PascalCase", default)]
        struct Task {
            driver: String,
            constraints: Option<Vec<Constraint>>,
        }

        let job: Job = serde_json::from_value(job.clone()).unwrap_or_default();
        let mut constraints: Vec<Constraint> = job.constraints.unwrap_or_default();
        let mut drivers = Vec::new();
        for group in job.task_groups {
            constraints.extend(group.constraints.unwrap_or_default());
            for task in group.tasks {
                constraints.extend(task.constraints.unwrap_or_default());
                if !task.driver.is_empty() && !drivers.contains(&task.driver) {
                    drivers.push(task.driver);
                }
            }
        }
        Self {
            datacenters: job.datacenters,
            node_pool: job.node_pool,
            drivers,
            constraints,
        }
    }
}

/// Attributes for tests.
#[cfg(test)]
pub(super) fn attributes(pairs: &[(&str, &str)]) -> std::collections::BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;

    use super::*;
    use crate::app::nomad::DriverInfo;

    fn node() -> Node {
        let mut drivers = BTreeMap::new();
        drivers.insert(
            "docker".to_owned(),
            DriverInfo {
                detected: true,
                healthy: true,
            },
        );
        drivers.insert(
            "raw_exec".to_owned(),
            DriverInfo {
                detected: true,
                healthy: false,
            },
        );
        Node {
            id: "n1".to_owned(),
            name: "node-a".to_owned(),
            datacenter: "dc1".to_owned(),
            class: "big".to_owned(),
            pool: String::new(),
            attributes: attributes(&[
                ("kernel.name", "linux"),
                ("cpu.arch", "amd64"),
                ("cpu.numcores", "8"),
                ("tags", "kvm, gpu"),
            ]),
            meta: Some(attributes(&[("farm_address", "192.0.2.10")])),
            drivers,
        }
    }

    fn placement(job: &serde_json::Value) -> Placement {
        Placement::from_job(job)
    }

    fn constraint(l: &str, op: &str, r: &str) -> serde_json::Value {
        json!({ "LTarget": l, "RTarget": r, "Operand": op })
    }

    fn with_constraints(constraints: &[serde_json::Value]) -> serde_json::Value {
        json!({
            "Datacenters": ["*"],
            "TaskGroups": [{
                "Constraints": constraints,
                "Tasks": [{ "Driver": "docker" }],
            }],
        })
    }

    #[test]
    fn reads_rules_from_all_levels() {
        let job = json!({
            "Datacenters": ["dc*"],
            "NodePool": "all",
            "Constraints": [constraint("${attr.kernel.name}", "=", "linux")],
            "TaskGroups": [{
                "Constraints": [constraint("${node.class}", "=", "big")],
                "Tasks": [
                    { "Driver": "docker", "Constraints": [constraint("${attr.cpu.arch}", "=", "amd64")] },
                    { "Driver": "docker" },
                ],
            }],
        });
        let placement = placement(&job);
        assert_eq!(placement.constraints.len(), 3);
        assert_eq!(placement.drivers, ["docker"]);
        assert!(placement.allows(&node(), true));
    }

    #[test]
    fn equality_and_missing_attributes() {
        let ok = with_constraints(&[constraint("${node.class}", "=", "big")]);
        assert!(placement(&ok).allows(&node(), true));
        let other = with_constraints(&[constraint("${node.class}", "=", "small")]);
        assert!(!placement(&other).allows(&node(), true));
        let missing = with_constraints(&[constraint("${attr.nope}", "=", "x")]);
        assert!(!placement(&missing).allows(&node(), true));
        let not_missing = with_constraints(&[constraint("${attr.nope}", "!=", "x")]);
        assert!(placement(&not_missing).allows(&node(), true));
        let meta = with_constraints(&[constraint("${meta.farm_address}", "is_set", "")]);
        assert!(placement(&meta).allows(&node(), true));
        let unset = with_constraints(&[constraint("${meta.gpu}", "is_not_set", "")]);
        assert!(placement(&unset).allows(&node(), true));
    }

    #[test]
    fn ordering_and_sets() {
        let more = with_constraints(&[constraint("${attr.cpu.numcores}", ">=", "16")]);
        assert!(!placement(&more).allows(&node(), true), "8 < 16 as numbers");
        let fewer = with_constraints(&[constraint("${attr.cpu.numcores}", "<", "16")]);
        assert!(placement(&fewer).allows(&node(), true));
        let all = with_constraints(&[constraint("${attr.tags}", "set_contains", "gpu,kvm")]);
        assert!(placement(&all).allows(&node(), true));
        let any = with_constraints(&[constraint("${attr.tags}", "set_contains_any", "tpu,gpu")]);
        assert!(placement(&any).allows(&node(), true));
        let none = with_constraints(&[constraint("${attr.tags}", "set_contains", "tpu")]);
        assert!(!placement(&none).allows(&node(), true));
    }

    #[test]
    fn unknown_rules_allow() {
        let regexp = with_constraints(&[constraint("${attr.kernel.name}", "regexp", "^win")]);
        assert!(placement(&regexp).allows(&node(), true));
        let target = with_constraints(&[constraint("${node.region}", "=", "x")]);
        assert!(placement(&target).allows(&node(), true));
    }

    #[test]
    fn drivers_datacenters_and_pools() {
        let raw = json!({ "TaskGroups": [{ "Tasks": [{ "Driver": "raw_exec" }] }] });
        assert!(!placement(&raw).allows(&node(), true), "unhealthy driver");
        assert!(
            placement(&raw).allows(&node(), false),
            "a down node's driver health is stale"
        );
        let qemu = json!({ "TaskGroups": [{ "Tasks": [{ "Driver": "qemu" }] }] });
        assert!(!placement(&qemu).allows(&node(), true), "missing driver");
        let dc = json!({ "Datacenters": ["home-*"], "TaskGroups": [] });
        assert!(!placement(&dc).allows(&node(), true));
        let pool = json!({ "NodePool": "gpu", "TaskGroups": [] });
        assert!(!placement(&pool).allows(&node(), true));
        let default_pool = json!({ "NodePool": "default", "TaskGroups": [] });
        assert!(placement(&default_pool).allows(&node(), true));
    }

    #[test]
    fn globs() {
        assert!(glob("*", "dc1"));
        assert!(glob("dc*", "dc1"));
        assert!(glob("*1", "dc1"));
        assert!(glob("d*c*1", "dc1"));
        assert!(glob("dc1", "dc1"));
        assert!(!glob("dc2", "dc1"));
        assert!(!glob("x*", "dc1"));
        assert!(!glob("*x", "dc1"));
    }
}
