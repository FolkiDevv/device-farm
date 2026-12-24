//! Device templates: parameterized Nomad jobs that describe one kind of
//! device on one kind of node.
//!
//! A template is an ordinary Nomad job file (`*.nomad.hcl`). The broker reads
//! the farm-specific parts from the job's `meta` block (`farm_*` keys) and
//! checks the rules that keep a device disposable: a batch job, one group of
//! one allocation, no restarts and no rescheduling. The README describes the
//! format for template authors.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;

use crate::app::duration::parse_duration;
use crate::app::nomad::{Nomad, NomadError};
use crate::app::placement::Placement;

/// Dispatch metadata the broker sets on every lease. Templates must accept
/// these keys in `parameterized.meta_required` or `meta_optional`.
pub(super) const META_HOLDER: &str = "farm_holder";
/// Lease term in seconds, counted from the moment the device is ready.
pub(super) const META_DURATION: &str = "farm_duration";
/// Cap on the lease term including renewals, in seconds from readiness.
pub(super) const META_MAX_TOTAL: &str = "farm_max_total";
/// RFC 3339 time after which a lease still waiting for a node is given up.
pub(super) const META_WAIT_UNTIL: &str = "farm_wait_until";

/// Every dispatch key the broker sets.
pub(super) const LEASE_META_KEYS: [&str; 4] =
    [META_HOLDER, META_DURATION, META_MAX_TOTAL, META_WAIT_UNTIL];

const DEFAULT_BOOT_TIMEOUT: Duration = Duration::from_mins(10);

/// How the broker decides that a device has finished booting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ReadyCheck {
    /// The port with this label accepts a TCP connection.
    Tcp { port: String },
    /// A command run inside a task (through Nomad's exec API) exits with
    /// status 0 and, when `output` is set, prints exactly that (trimmed).
    Exec {
        task: String,
        command: Vec<String>,
        output: Option<String>,
    },
}

/// An address the lease hands out, named after a port label.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct EndpointSpec {
    /// Port label in the group network, such as `adb`.
    pub(crate) label: String,
    /// How to connect, with `{host}`, `{port}` and `{address}` placeholders.
    pub(crate) hint: Option<String>,
}

/// A validated device template.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Template {
    /// Nomad job id of the parameterized job.
    pub(crate) id: String,
    /// Device type agents ask for, such as `android`.
    pub(crate) device: String,
    /// CPU architecture of the device, when it matters.
    pub(crate) arch: Option<String>,
    /// Offered only to requests that name `arch`, never to those that name
    /// none.
    pub(crate) arch_required: bool,
    /// Whether the device gets a real GPU.
    pub(crate) gpu: bool,
    /// Higher wins among templates matching the same request.
    pub(crate) preference: i64,
    /// One line for agents.
    pub(crate) description: String,
    pub(crate) endpoints: Vec<EndpointSpec>,
    pub(crate) ready: ReadyCheck,
    /// How long the device may take from placement to readiness.
    pub(crate) boot_timeout: Duration,
    /// Memory the device reserves, in MiB (sum over tasks).
    pub(crate) memory_mb: u64,
    /// Which nodes the job can run on.
    pub(crate) placement: Placement,
}

/// Why a template was rejected.
#[derive(Debug, thiserror::Error)]
pub(super) enum TemplateError {
    #[error("template {file}: {message}")]
    Invalid { file: String, message: String },
    #[error("template {file}: {source}")]
    Nomad { file: String, source: NomadError },
    #[error("template {file}: {source}")]
    Io {
        file: String,
        source: std::io::Error,
    },
    #[error(
        "cannot read template values {file}: {source} (a missing values file means the \
         template's defaults; one that cannot be read stops the broker)"
    )]
    Values {
        file: String,
        source: std::io::Error,
    },
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct JobSpec {
    #[serde(rename = "ID")]
    id: String,
    #[serde(rename = "Type")]
    kind: String,
    parameterized_job: Option<ParameterizedSpec>,
    meta: Option<BTreeMap<String, String>>,
    task_groups: Vec<GroupSpec>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct ParameterizedSpec {
    payload: String,
    meta_required: Option<Vec<String>>,
    meta_optional: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct GroupSpec {
    count: Option<u64>,
    restart_policy: Option<RestartSpec>,
    reschedule_policy: Option<RescheduleSpec>,
    networks: Option<Vec<NetworkSpec>>,
    tasks: Vec<TaskSpec>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct RestartSpec {
    attempts: u64,
    mode: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct RescheduleSpec {
    attempts: u64,
    unlimited: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct NetworkSpec {
    dynamic_ports: Option<Vec<PortSpec>>,
    reserved_ports: Option<Vec<PortSpec>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct PortSpec {
    label: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct TaskSpec {
    name: String,
    resources: Option<ResourcesSpec>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
struct ResourcesSpec {
    #[serde(rename = "MemoryMB")]
    memory_mb: u64,
}

/// The template's farm metadata, with empty values treated as absent.
struct Meta(BTreeMap<String, String>);

impl Meta {
    fn get(&self, key: &str) -> Option<&str> {
        self.0
            .get(key)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
    }

    fn require(&self, key: &str) -> Result<&str, String> {
        self.get(key)
            .ok_or_else(|| format!("meta.{key} is required"))
    }
}

/// Checks the job-level rules: a parameterized batch job that accepts the
/// lease metadata and nothing else it requires.
fn check_job(spec: &JobSpec) -> Result<(), String> {
    if !is_name(&spec.id) {
        return Err(format!(
            "job id {:?} must be lowercase letters, digits and dashes",
            spec.id
        ));
    }
    if spec.kind != "batch" {
        return Err(format!("job type must be \"batch\", not {:?}", spec.kind));
    }
    let parameterized = spec
        .parameterized_job
        .as_ref()
        .ok_or("the job needs a `parameterized` block")?;
    if parameterized.payload == "required" {
        return Err("parameterized.payload must not be \"required\"".to_owned());
    }
    let accepted: BTreeSet<&str> = parameterized
        .meta_required
        .iter()
        .chain(parameterized.meta_optional.iter())
        .flatten()
        .map(String::as_str)
        .collect();
    let missing: Vec<&str> = LEASE_META_KEYS
        .iter()
        .copied()
        .filter(|key| !accepted.contains(key))
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "parameterized.meta_required must list {}",
            missing.join(", ")
        ));
    }
    let required_unknown: Vec<&String> = parameterized
        .meta_required
        .iter()
        .flatten()
        .filter(|key| !LEASE_META_KEYS.contains(&key.as_str()))
        .collect();
    if !required_unknown.is_empty() {
        return Err(format!(
            "the broker cannot provide required dispatch meta {required_unknown:?}"
        ));
    }
    Ok(())
}

/// Checks the group rules that keep a device disposable and returns the
/// group.
fn check_group(spec: &JobSpec) -> Result<&GroupSpec, String> {
    let [group] = spec.task_groups.as_slice() else {
        return Err("a template has exactly one task group".to_owned());
    };
    if group.count.unwrap_or(1) != 1 {
        return Err("the task group count must be 1".to_owned());
    }
    if group
        .restart_policy
        .as_ref()
        .is_none_or(|r| r.attempts != 0 || r.mode != "fail")
    {
        // In `delay` mode Nomad restarts the task after the interval even
        // with zero attempts.
        return Err(
            "the group needs `restart { attempts = 0, mode = \"fail\" }`: devices never restart"
                .to_owned(),
        );
    }
    if group
        .reschedule_policy
        .as_ref()
        .is_none_or(|r| r.attempts != 0 || r.unlimited)
    {
        return Err(
            "the group needs `reschedule { attempts = 0, unlimited = false }`: devices never move"
                .to_owned(),
        );
    }
    Ok(group)
}

fn read_endpoints(meta: &Meta, ports: &BTreeSet<&str>) -> Result<Vec<EndpointSpec>, String> {
    let mut endpoints = Vec::new();
    for label in meta
        .require("farm_endpoints")?
        .split(',')
        .map(str::trim)
        .filter(|label| !label.is_empty())
    {
        if !ports.contains(label) {
            return Err(format!(
                "endpoint {label:?} is not a port label of the group network"
            ));
        }
        endpoints.push(EndpointSpec {
            label: label.to_owned(),
            hint: meta.get(&format!("farm_hint_{label}")).map(str::to_owned),
        });
    }
    if endpoints.is_empty() {
        return Err("meta.farm_endpoints lists no ports".to_owned());
    }
    Ok(endpoints)
}

fn read_ready(
    meta: &Meta,
    ports: &BTreeSet<&str>,
    tasks: &BTreeSet<&str>,
) -> Result<ReadyCheck, String> {
    match meta.require("farm_ready")? {
        "tcp" => {
            let port = meta.require("farm_ready_port")?;
            if !ports.contains(port) {
                return Err(format!("farm_ready_port {port:?} is not a port label"));
            }
            Ok(ReadyCheck::Tcp {
                port: port.to_owned(),
            })
        }
        "exec" => {
            let task = meta.require("farm_ready_task")?;
            if !tasks.contains(task) {
                return Err(format!(
                    "farm_ready_task {task:?} is not a task of the group"
                ));
            }
            let command: Vec<String> = serde_json::from_str(meta.require("farm_ready_command")?)
                .map_err(|error| {
                    format!("farm_ready_command must be a JSON array of strings: {error}")
                })?;
            if command.is_empty() {
                return Err("farm_ready_command is empty".to_owned());
            }
            Ok(ReadyCheck::Exec {
                task: task.to_owned(),
                command,
                output: meta.get("farm_ready_output").map(str::to_owned),
            })
        }
        other => Err(format!(
            "farm_ready must be \"tcp\" or \"exec\", not {other:?}"
        )),
    }
}

impl Template {
    /// Reads and validates a template from a job Nomad has parsed.
    pub(crate) fn from_job(job: &Value) -> Result<Self, String> {
        let spec: JobSpec = serde_json::from_value(job.clone())
            .map_err(|error| format!("unexpected job structure: {error}"))?;
        check_job(&spec)?;
        let group = check_group(&spec)?;
        let meta = Meta(spec.meta.clone().unwrap_or_default());
        let get = |key: &str| meta.get(key);

        let ports: BTreeSet<&str> = group
            .networks
            .iter()
            .flatten()
            .flat_map(|network| {
                network
                    .dynamic_ports
                    .iter()
                    .flatten()
                    .chain(network.reserved_ports.iter().flatten())
            })
            .map(|port| port.label.as_str())
            .collect();
        let tasks: BTreeSet<&str> = group.tasks.iter().map(|task| task.name.as_str()).collect();

        let device = meta.require("farm_device")?;
        if !is_name(device) {
            return Err(format!(
                "meta.farm_device {device:?} must be lowercase letters, digits and dashes"
            ));
        }
        let endpoints = read_endpoints(&meta, &ports)?;
        let ready = read_ready(&meta, &ports, &tasks)?;

        let boot_timeout = match get("farm_boot_timeout") {
            Some(raw) => {
                parse_duration(raw).map_err(|error| format!("farm_boot_timeout: {error}"))?
            }
            None => DEFAULT_BOOT_TIMEOUT,
        };
        let gpu = match get("farm_gpu") {
            None | Some("false") => false,
            Some("true") => true,
            Some(other) => return Err(format!("farm_gpu must be true or false, not {other:?}")),
        };
        let arch = get("farm_arch").map(normalize_arch);
        let arch_required = match get("farm_arch_required") {
            None | Some("false") => false,
            Some("true") if arch.is_some() => true,
            Some("true") => return Err("farm_arch_required needs farm_arch".to_owned()),
            Some(other) => {
                return Err(format!(
                    "farm_arch_required must be true or false, not {other:?}"
                ));
            }
        };
        let preference = match get("farm_preference") {
            None => 0,
            Some(raw) => raw
                .parse()
                .map_err(|error| format!("farm_preference {raw:?}: {error}"))?,
        };
        let memory_mb = group
            .tasks
            .iter()
            .filter_map(|task| task.resources.as_ref())
            .map(|resources| resources.memory_mb)
            .sum();

        Ok(Self {
            id: spec.id.clone(),
            device: device.to_owned(),
            arch,
            arch_required,
            gpu,
            preference,
            description: get("farm_description").unwrap_or(device).to_owned(),
            endpoints,
            ready,
            boot_timeout,
            memory_mb,
            placement: Placement::from_job(job),
        })
    }

    /// Whether the template serves a request for `device`, optionally pinned
    /// to an architecture and to GPU devices. A template with
    /// `arch_required` serves only requests that name its architecture.
    pub(crate) fn matches(&self, device: &str, arch: Option<&str>, gpu: Option<bool>) -> bool {
        self.device == device
            && arch.map_or(!self.arch_required, |arch| {
                self.arch.as_deref() == Some(arch)
            })
            && gpu.is_none_or(|gpu| self.gpu == gpu)
    }
}

fn is_name(value: &str) -> bool {
    !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// An arch as templates and requests are compared: lowercase, with
/// the other common names of the two architectures mapped to theirs.
pub(super) fn normalize_arch(arch: &str) -> String {
    match arch.trim().to_lowercase().as_str() {
        "aarch64" => "arm64".to_owned(),
        "amd64" | "x64" => "x86_64".to_owned(),
        other => other.to_owned(),
    }
}

/// Orders the templates that match a request, best first: preference, then
/// GPU-less templates first unless a GPU was asked for, so GPU nodes stay
/// free for the requests that need them.
pub(super) fn candidates<'a>(
    templates: &'a [Template],
    device: &str,
    arch: Option<&str>,
    gpu: Option<bool>,
) -> Vec<&'a Template> {
    let mut found: Vec<&Template> = templates
        .iter()
        .filter(|template| template.matches(device, arch, gpu))
        .collect();
    found.sort_by_key(|template| (std::cmp::Reverse(template.preference), template.gpu));
    found
}

/// Picks the template to dispatch among `candidates` (best first): the best
/// one that `starts_now` says some node can start at once; else the best one
/// that `runs_somewhere` says some node, closed, full or down, can run at
/// all, which then waits in the queue; else the best one. So a request that
/// names no GPU goes to a GPU node only when the other nodes are full, closed
/// or down.
pub(super) fn choose<'a>(
    candidates: &[&'a Template],
    starts_now: impl Fn(&Template) -> bool,
    runs_somewhere: impl Fn(&Template) -> bool,
) -> Option<&'a Template> {
    let first = |test: &dyn Fn(&Template) -> bool| candidates.iter().copied().find(|t| test(t));
    first(&starts_now)
        .or_else(|| first(&runs_somewhere))
        .or_else(|| candidates.first().copied())
}

/// Template files found in a directory: `<dir>/*.nomad.hcl`, sorted.
fn template_files(dir: &Path) -> Result<Vec<PathBuf>, TemplateError> {
    let io = |source| TemplateError::Io {
        file: dir.display().to_string(),
        source,
    };
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(io)? {
        let path = entry.map_err(io)?.path();
        let is_template = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(".nomad.hcl"));
        if is_template && path.is_file() {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

/// The variable values for template `stem`: `vars_dir/<stem>.vars.hcl`, or
/// nothing when that file does not exist (the template's defaults apply).
/// Any other failure is an error: silently falling back to the defaults
/// would start devices with a different image or profile than configured.
fn read_values(vars_dir: &Path, stem: &str) -> Result<String, TemplateError> {
    let path = vars_dir.join(format!("{stem}.vars.hcl"));
    match std::fs::read_to_string(&path) {
        Ok(values) => Ok(values),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            tracing::info!(
                template = %stem,
                file = %path.display(),
                "no values file; the template's defaults apply"
            );
            Ok(String::new())
        }
        Err(source) => Err(TemplateError::Values {
            file: path.display().to_string(),
            source,
        }),
    }
}

/// Checks that the values directory is a directory the broker can reach.
fn check_values_dir(vars_dir: &Path) -> Result<(), TemplateError> {
    let error = |source| TemplateError::Values {
        file: vars_dir.display().to_string(),
        source,
    };
    let metadata = std::fs::metadata(vars_dir).map_err(error)?;
    if metadata.is_dir() {
        Ok(())
    } else {
        Err(error(std::io::Error::new(
            std::io::ErrorKind::NotADirectory,
            "not a directory",
        )))
    }
}

/// A template file and its variable values, read from disk.
#[derive(Clone, Debug)]
pub(super) struct Source {
    file: String,
    hcl: String,
    values: String,
}

/// Reads every template in `dir` with its values from
/// `vars_dir/<name>.vars.hcl` (when present). Disk errors are final, so this
/// runs before the broker serves anything.
pub(super) fn read_sources(
    dir: &Path,
    vars_dir: Option<&Path>,
) -> Result<Vec<Source>, TemplateError> {
    if let Some(vars_dir) = vars_dir {
        check_values_dir(vars_dir)?;
    }
    let mut sources = Vec::new();
    for path in template_files(dir)? {
        let file = path.display().to_string();
        let hcl = std::fs::read_to_string(&path).map_err(|source| TemplateError::Io {
            file: file.clone(),
            source,
        })?;
        let stem = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".nomad.hcl"))
            .unwrap_or_default();
        let values = match vars_dir {
            Some(vars_dir) => read_values(vars_dir, stem)?,
            None => String::new(),
        };
        sources.push(Source { file, hcl, values });
    }
    if sources.is_empty() {
        return Err(TemplateError::Invalid {
            file: dir.display().to_string(),
            message: "no *.nomad.hcl templates found".to_owned(),
        });
    }
    Ok(sources)
}

/// Has Nomad parse every template with its values, validates it and
/// registers it. Fails on the first bad template: a broker with a broken
/// template should not start half-configured.
pub(super) async fn register(
    nomad: &Nomad,
    sources: &[Source],
) -> Result<Vec<Template>, TemplateError> {
    let mut templates: Vec<Template> = Vec::new();
    for Source { file, hcl, values } in sources {
        let nomad_error = |source| TemplateError::Nomad {
            file: file.clone(),
            source,
        };
        let job = nomad.parse_job(hcl, values).await.map_err(nomad_error)?;
        let template = Template::from_job(&job).map_err(|message| TemplateError::Invalid {
            file: file.clone(),
            message,
        })?;
        if templates.iter().any(|known| known.id == template.id) {
            return Err(TemplateError::Invalid {
                file: file.clone(),
                message: format!("job id {:?} is used by another template", template.id),
            });
        }
        nomad.register_job(&job).await.map_err(nomad_error)?;
        tracing::info!(template = %template.id, device = %template.device, "registered template");
        templates.push(template);
    }
    Ok(templates)
}

#[cfg(test)]
pub(super) mod tests {
    use serde_json::json;

    use super::*;

    /// A parsed job as Nomad returns it, trimmed to what templates use.
    pub(in crate::app) fn job() -> Value {
        json!({
            "ID": "android-docker",
            "Type": "batch",
            "ParameterizedJob": {
                "Payload": "forbidden",
                "MetaRequired": ["farm_holder", "farm_duration", "farm_max_total", "farm_wait_until"],
                "MetaOptional": null
            },
            "Meta": {
                "farm_device": "android",
                "farm_arch": "x86_64",
                "farm_endpoints": "adb, vnc",
                "farm_hint_adb": "adb connect {address}",
                "farm_ready": "exec",
                "farm_ready_task": "emulator",
                "farm_ready_command": "[\"adb\",\"shell\",\"getprop\",\"sys.boot_completed\"]",
                "farm_ready_output": "1",
                "farm_boot_timeout": "15m"
            },
            "TaskGroups": [{
                "Name": "device",
                "Count": 1,
                "RestartPolicy": { "Attempts": 0, "Mode": "fail" },
                "ReschedulePolicy": { "Attempts": 0, "Unlimited": false },
                "Networks": [{
                    "DynamicPorts": [{ "Label": "adb" }, { "Label": "vnc" }],
                    "ReservedPorts": null
                }],
                "Tasks": [{ "Name": "emulator", "Resources": { "MemoryMB": 4096 } }]
            }]
        })
    }

    /// Sets the value at a JSON pointer, adding the last key if missing.
    fn with(mut job: Value, pointer: &str, value: Value) -> Value {
        let (parent, key) = pointer.rsplit_once('/').unwrap();
        match job.pointer_mut(parent).unwrap() {
            Value::Object(map) => {
                map.insert(key.to_owned(), value);
            }
            Value::Array(items) => items[key.parse::<usize>().unwrap()] = value,
            other => panic!("cannot set {pointer} in {other}"),
        }
        job
    }

    /// The VM runner embedded in a template that ships in `jobs/`.
    fn vm_runner(template: &str) -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../jobs")
            .join(template);
        let hcl = std::fs::read_to_string(path).unwrap();
        let (_, rest) = hcl.split_once("<<-EOT\n").unwrap();
        let (script, _) = rest.split_once("\n        EOT\n").unwrap();
        script.to_owned()
    }

    #[test]
    fn macos_and_ios_share_one_vm_runner() {
        // Nomad's parse API reads no files, so each template embeds the script.
        // A fix to one copy (the check that guests cannot reach the node, say)
        // belongs in both.
        let macos = vm_runner("macos.nomad.hcl");
        assert!(macos.contains("async def main():"));
        assert!(
            macos == vm_runner("ios.nomad.hcl"),
            "run.py differs between jobs/macos.nomad.hcl and jobs/ios.nomad.hcl"
        );
    }

    #[test]
    fn reads_a_valid_template() {
        let template = Template::from_job(&job()).unwrap();
        assert_eq!(template.id, "android-docker");
        assert_eq!(template.device, "android");
        assert_eq!(template.arch.as_deref(), Some("x86_64"));
        assert!(!template.gpu);
        assert_eq!(template.memory_mb, 4096);
        assert_eq!(template.boot_timeout, Duration::from_mins(15));
        assert_eq!(
            template.endpoints,
            vec![
                EndpointSpec {
                    label: "adb".to_owned(),
                    hint: Some("adb connect {address}".to_owned())
                },
                EndpointSpec {
                    label: "vnc".to_owned(),
                    hint: None
                },
            ]
        );
        assert_eq!(
            template.ready,
            ReadyCheck::Exec {
                task: "emulator".to_owned(),
                command: vec![
                    "adb".to_owned(),
                    "shell".to_owned(),
                    "getprop".to_owned(),
                    "sys.boot_completed".to_owned()
                ],
                output: Some("1".to_owned()),
            }
        );
    }

    #[test]
    fn reads_a_tcp_check() {
        let job = with(job(), "/Meta/farm_ready", json!("tcp"));
        let job = with(job, "/Meta/farm_ready_port", json!("vnc"));
        let template = Template::from_job(&job).unwrap();
        assert_eq!(
            template.ready,
            ReadyCheck::Tcp {
                port: "vnc".to_owned()
            }
        );
    }

    #[test]
    fn rejects_rules_that_keep_devices_disposable() {
        let cases = [
            ("/Type", json!("service"), "batch"),
            ("/ParameterizedJob", json!(null), "parameterized"),
            ("/TaskGroups/0/Count", json!(2), "count"),
            ("/TaskGroups/0/RestartPolicy/Attempts", json!(2), "restart"),
            (
                "/TaskGroups/0/RestartPolicy/Mode",
                json!("delay"),
                "restart",
            ),
            (
                "/TaskGroups/0/ReschedulePolicy/Unlimited",
                json!(true),
                "reschedule",
            ),
            (
                "/ParameterizedJob/MetaRequired",
                json!(["farm_holder"]),
                "farm_duration",
            ),
            ("/Meta/farm_endpoints", json!("adb, console"), "console"),
            ("/Meta/farm_ready_task", json!("sidecar"), "sidecar"),
            ("/Meta/farm_ready_command", json!("adb shell"), "JSON array"),
            ("/Meta/farm_ready", json!("ping"), "tcp"),
            ("/Meta/farm_device", json!("Android TV"), "lowercase"),
            ("/Meta/farm_gpu", json!("yes"), "farm_gpu"),
            (
                "/Meta/farm_arch_required",
                json!("yes"),
                "farm_arch_required",
            ),
        ];
        for (pointer, value, needle) in cases {
            let error = Template::from_job(&with(job(), pointer, value)).unwrap_err();
            assert!(error.contains(needle), "{pointer}: {error}");
        }
    }

    #[test]
    fn rejects_required_meta_the_broker_cannot_fill() {
        let job = with(
            job(),
            "/ParameterizedJob/MetaRequired",
            json!([
                "farm_holder",
                "farm_duration",
                "farm_max_total",
                "farm_wait_until",
                "owner"
            ]),
        );
        assert!(Template::from_job(&job).unwrap_err().contains("owner"));
    }

    #[test]
    fn orders_candidates() {
        let base = Template::from_job(&job()).unwrap();
        let gpu = Template {
            id: "android-gpu".to_owned(),
            gpu: true,
            ..base.clone()
        };
        let preferred = Template {
            id: "android-preferred".to_owned(),
            preference: 5,
            ..base.clone()
        };
        let other = Template {
            id: "linux".to_owned(),
            device: "linux".to_owned(),
            ..base.clone()
        };
        let all = [gpu, base, preferred, other];
        let ids = |found: Vec<&Template>| found.iter().map(|t| t.id.clone()).collect::<Vec<_>>();
        assert_eq!(
            ids(candidates(&all, "android", None, None)),
            ["android-preferred", "android-docker", "android-gpu"]
        );
        assert_eq!(
            ids(candidates(&all, "android", None, Some(true))),
            ["android-gpu"]
        );
        assert_eq!(
            ids(candidates(&all, "android", Some("arm64"), None)),
            Vec::<String>::new()
        );
    }

    #[test]
    fn request_arches_are_normalized() {
        assert_eq!(normalize_arch(" ARM64 "), "arm64");
        assert_eq!(normalize_arch("aarch64"), "arm64");
        assert_eq!(normalize_arch("AMD64"), "x86_64");
        assert_eq!(normalize_arch("x86_64"), "x86_64");
        assert_eq!(normalize_arch("riscv64"), "riscv64");
        let template =
            Template::from_job(&with(job(), "/Meta/farm_arch", json!("AArch64"))).unwrap();
        assert_eq!(template.arch.as_deref(), Some("arm64"));
    }

    #[test]
    fn a_template_that_requires_its_arch_serves_only_requests_naming_it() {
        let base = Template::from_job(&job()).unwrap();
        let arm = Template::from_job(&with(
            with(job(), "/Meta/farm_arch", json!("arm64")),
            "/Meta/farm_arch_required",
            json!("true"),
        ))
        .unwrap();
        assert!(arm.arch_required);
        let arm = Template {
            id: "android-arm".to_owned(),
            preference: 5,
            ..arm
        };
        let all = [base, arm];
        let ids = |found: Vec<&Template>| found.iter().map(|t| t.id.clone()).collect::<Vec<_>>();
        assert_eq!(
            ids(candidates(&all, "android", None, None)),
            ["android-docker"],
            "a request without arch never gets it, preference or not"
        );
        assert_eq!(
            ids(candidates(&all, "android", Some("arm64"), None)),
            ["android-arm"]
        );
        assert_eq!(
            ids(candidates(&all, "android", Some("x86_64"), None)),
            ["android-docker"]
        );

        let unpinned = with(job(), "/Meta/farm_arch_required", json!("true"));
        let unpinned = unpinned
            .pointer("/Meta")
            .and_then(Value::as_object)
            .map(|meta| {
                let mut meta = meta.clone();
                meta.remove("farm_arch");
                with(unpinned.clone(), "/Meta", Value::Object(meta))
            })
            .unwrap();
        assert!(
            Template::from_job(&unpinned)
                .unwrap_err()
                .contains("needs farm_arch")
        );
        let blank = with(
            with(job(), "/Meta/farm_arch", json!(" ")),
            "/Meta/farm_arch_required",
            json!("true"),
        );
        assert!(
            Template::from_job(&blank)
                .unwrap_err()
                .contains("needs farm_arch"),
            "a blank farm_arch counts as none"
        );
    }

    #[test]
    fn chooses_the_best_template_that_starts_now() {
        let base = Template::from_job(&job()).unwrap();
        let gpu = Template {
            id: "android-gpu".to_owned(),
            gpu: true,
            ..base.clone()
        };
        let found = [&base, &gpu];
        let id = |chosen: Option<&Template>| chosen.map(|t| t.id.clone());
        assert_eq!(
            id(choose(&found, |_| true, |_| true)),
            Some("android-docker".to_owned())
        );
        assert_eq!(
            id(choose(&found, |t| t.gpu, |_| true)),
            Some("android-gpu".to_owned()),
            "the GPU node takes the request when the others cannot"
        );
        assert_eq!(
            id(choose(&found, |_| false, |_| true)),
            Some("android-docker".to_owned()),
            "nowhere to start: the best one queues"
        );
        assert_eq!(
            id(choose(&found, |_| false, |t| t.gpu)),
            Some("android-gpu".to_owned()),
            "it queues where some node can run it at all"
        );
        assert_eq!(
            id(choose(&found, |_| false, |_| false)),
            Some("android-docker".to_owned()),
            "no node can run any: the best one"
        );
        assert_eq!(id(choose(&[], |_| true, |_| true)), None);
    }

    #[test]
    fn values_files_are_read_or_refused() {
        let dir = std::env::temp_dir().join(format!("farm-values-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("good.vars.hcl"), "image = \"pinned\"\n").unwrap();
        // A path that exists but cannot be read as a file: a directory
        // stands in for a file without read permission on every platform.
        std::fs::create_dir_all(dir.join("locked.vars.hcl")).unwrap();
        std::fs::write(dir.join("binary.vars.hcl"), [0xff, 0xfe, 0x00]).unwrap();

        check_values_dir(&dir).unwrap();
        assert_eq!(read_values(&dir, "good").unwrap(), "image = \"pinned\"\n");
        assert_eq!(
            read_values(&dir, "absent").unwrap(),
            "",
            "no file: defaults"
        );
        for stem in ["locked", "binary"] {
            let error = read_values(&dir, stem).unwrap_err().to_string();
            assert!(
                error.contains(&format!("{stem}.vars.hcl")) && error.contains("stops the broker"),
                "{error}"
            );
        }

        let missing = check_values_dir(&dir.join("nowhere"))
            .unwrap_err()
            .to_string();
        assert!(missing.contains("nowhere"), "{missing}");
        let file = check_values_dir(&dir.join("good.vars.hcl"))
            .unwrap_err()
            .to_string();
        assert!(file.contains("not a directory"), "{file}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
