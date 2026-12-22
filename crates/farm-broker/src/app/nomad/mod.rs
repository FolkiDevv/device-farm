//! A thin client for the parts of the Nomad HTTP API the broker uses.
//!
//! Only the fields the broker reads are modelled; everything else in Nomad's
//! responses is ignored. Job specifications pass through as raw JSON: the
//! broker gets them from Nomad's own HCL parser and hands them back unchanged.

mod exec;

use std::collections::BTreeMap;
use std::time::Duration;

use reqwest::{Method, StatusCode, Url};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

/// Errors from talking to Nomad.
#[derive(Debug, thiserror::Error)]
pub(super) enum NomadError {
    #[error("Nomad request {method} {path} failed: {status}: {body}")]
    Status {
        method: Method,
        path: String,
        status: StatusCode,
        body: String,
    },
    #[error("Nomad is unreachable: {0}")]
    Transport(#[from] reqwest::Error),
    #[error("unexpected Nomad response to {path}: {source}")]
    Decode {
        path: String,
        source: serde_json::Error,
    },
    #[error("check-and-set conflict on variable {0}")]
    Conflict(String),
    #[error("exec in allocation {alloc}: {message}")]
    Exec { alloc: String, message: String },
}

impl NomadError {
    /// Whether retrying later may help: Nomad unreachable or failing, as
    /// opposed to rejecting the request itself.
    pub(crate) fn is_retryable(&self) -> bool {
        match self {
            Self::Transport(_) => true,
            Self::Status { status, .. } => status.is_server_error(),
            Self::Decode { .. } | Self::Conflict(_) | Self::Exec { .. } => false,
        }
    }

    /// Whether Nomad answered 404 for the requested object.
    pub(crate) fn is_not_found(&self) -> bool {
        matches!(self, Self::Status { status, .. } if *status == StatusCode::NOT_FOUND)
    }
}

/// Connection settings for Nomad.
#[derive(Clone, Debug)]
pub(super) struct NomadConfig {
    /// Base address, such as `http://192.0.2.10:4646`.
    pub(crate) address: Url,
    /// ACL token, sent as `X-Nomad-Token`.
    pub(crate) token: Option<String>,
    /// Namespace for jobs and variables.
    pub(crate) namespace: String,
}

/// A Nomad API client bound to one namespace.
#[derive(Clone, Debug)]
pub(super) struct Nomad {
    http: reqwest::Client,
    config: NomadConfig,
}

impl Nomad {
    pub(crate) fn new(config: NomadConfig) -> Result<Self, NomadError> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(30))
            .build()?;
        Ok(Self { http, config })
    }

    /// Builds `<address>/v1/<segments...>`, percent-encoding each segment so
    /// job ids with slashes stay one segment.
    fn url(&self, segments: &[&str]) -> Url {
        let mut url = self.config.address.clone();
        if let Ok(mut path) = url.path_segments_mut() {
            path.pop_if_empty().push("v1");
            for segment in segments {
                path.push(segment);
            }
        }
        url
    }

    /// Builds a variable URL. Variable paths keep their slashes: Nomad
    /// routes `/v1/var/<path>` on the whole remaining path.
    fn var_url(&self, path: &str) -> Url {
        let mut segments = vec!["var"];
        segments.extend(path.split('/'));
        self.url(&segments)
    }

    fn request(&self, method: Method, url: Url) -> reqwest::RequestBuilder {
        let mut builder = self
            .http
            .request(method, url)
            .query(&[("namespace", self.config.namespace.as_str())]);
        if let Some(token) = &self.config.token {
            builder = builder.header("X-Nomad-Token", token);
        }
        builder
    }

    async fn send<T: DeserializeOwned>(
        &self,
        method: Method,
        url: Url,
        query: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Result<T, NomadError> {
        let path = url.path().to_owned();
        let mut builder = self.request(method.clone(), url).query(query);
        if let Some(body) = body {
            builder = builder.json(body);
        }
        let response = builder.send().await?;
        let status = response.status();
        let bytes = response.bytes().await?;
        if !status.is_success() {
            if status == StatusCode::CONFLICT && path.contains("/v1/var/") {
                return Err(NomadError::Conflict(path));
            }
            return Err(NomadError::Status {
                method,
                path,
                status,
                body: String::from_utf8_lossy(&bytes).trim().to_owned(),
            });
        }
        // Some endpoints answer with an empty body; treat that as JSON null.
        let bytes: &[u8] = if bytes.is_empty() { b"null" } else { &bytes };
        serde_json::from_slice(bytes).map_err(|source| NomadError::Decode { path, source })
    }

    async fn get<T: DeserializeOwned>(
        &self,
        segments: &[&str],
        query: &[(&str, &str)],
    ) -> Result<T, NomadError> {
        self.send(Method::GET, self.url(segments), query, None)
            .await
    }

    /// Parses an HCL job specification with Nomad's own parser.
    pub(crate) async fn parse_job(&self, hcl: &str, variables: &str) -> Result<Value, NomadError> {
        let body = json!({
            "JobHCL": hcl,
            "Variables": variables,
            "Canonicalize": true,
        });
        self.send(Method::POST, self.url(&["jobs", "parse"]), &[], Some(&body))
            .await
    }

    /// Registers (creates or updates) a job.
    pub(crate) async fn register_job(&self, job: &Value) -> Result<(), NomadError> {
        let body = json!({ "Job": job });
        self.send::<Value>(Method::POST, self.url(&["jobs"]), &[], Some(&body))
            .await
            .map(|_response| ())
    }

    /// Dispatches a parameterized job with the given metadata.
    pub(crate) async fn dispatch(
        &self,
        job_id: &str,
        meta: &BTreeMap<String, String>,
    ) -> Result<DispatchResponse, NomadError> {
        let body = json!({ "Meta": meta });
        self.send(
            Method::POST,
            self.url(&["job", job_id, "dispatch"]),
            &[],
            Some(&body),
        )
        .await
    }

    /// Lists jobs whose id starts with `prefix`, with their metadata.
    pub(crate) async fn jobs(&self, prefix: &str) -> Result<Vec<JobStub>, NomadError> {
        self.get(&["jobs"], &[("prefix", prefix), ("meta", "true")])
            .await
    }

    /// Reads one job, `None` when it does not exist (never did, or was
    /// garbage-collected).
    pub(crate) async fn job(&self, job_id: &str) -> Result<Option<JobStub>, NomadError> {
        match self.get(&["job", job_id], &[]).await {
            Ok(job) => Ok(Some(job)),
            Err(error) if error.is_not_found() => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Stops a job; its allocations are shut down. The job stays visible as
    /// dead until Nomad garbage-collects it.
    pub(crate) async fn stop_job(&self, job_id: &str) -> Result<(), NomadError> {
        match self
            .send::<Value>(Method::DELETE, self.url(&["job", job_id]), &[], None)
            .await
        {
            Ok(_) => Ok(()),
            Err(error) if error.is_not_found() => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// Evaluations of one job, newest first.
    pub(crate) async fn job_evaluations(
        &self,
        job_id: &str,
    ) -> Result<Vec<Evaluation>, NomadError> {
        let mut evals: Vec<Evaluation> = self.get(&["job", job_id, "evaluations"], &[]).await?;
        evals.sort_by_key(|eval| std::cmp::Reverse(eval.create_index));
        Ok(evals)
    }

    /// Allocations of one job, with allocated resources (the per-job
    /// endpoint leaves those out).
    pub(crate) async fn job_allocations(&self, job_id: &str) -> Result<Vec<AllocStub>, NomadError> {
        let quoted = serde_json::to_string(job_id).unwrap_or_default();
        let filter = format!("JobID == {quoted}");
        self.get(
            &["allocations"],
            &[("resources", "true"), ("filter", &filter)],
        )
        .await
    }

    /// Every allocation in the namespace, with allocated resources.
    pub(crate) async fn allocations(&self) -> Result<Vec<AllocStub>, NomadError> {
        self.get(&["allocations"], &[("resources", "true")]).await
    }

    /// Every client node, with resources.
    pub(crate) async fn nodes(&self) -> Result<Vec<NodeStub>, NomadError> {
        self.get(&["nodes"], &[("resources", "true")]).await
    }

    /// One node in full (its metadata is not in the listing).
    pub(crate) async fn node(&self, node_id: &str) -> Result<Node, NomadError> {
        self.get(&["node", node_id], &[]).await
    }

    pub(crate) async fn stats(&self, id: &str) -> Result<Value, NomadError> {
        self.get(&["client", "stats"], &[("node_id", id)]).await
    }

    /// Marks a node eligible or ineligible for new placements. Running
    /// allocations are not touched.
    pub(crate) async fn set_eligibility(
        &self,
        node_id: &str,
        eligible: bool,
    ) -> Result<(), NomadError> {
        let body = json!({
            "Eligibility": if eligible { "eligible" } else { "ineligible" },
        });
        self.send::<Value>(
            Method::POST,
            self.url(&["node", node_id, "eligibility"]),
            &[],
            Some(&body),
        )
        .await
        .map(|_response| ())
    }

    /// Lists variables under a path prefix (metadata only).
    pub(crate) async fn variables(&self, prefix: &str) -> Result<Vec<VariableStub>, NomadError> {
        self.get(&["vars"], &[("prefix", prefix)]).await
    }

    /// Reads one variable, `None` when absent.
    pub(crate) async fn variable(&self, path: &str) -> Result<Option<Variable>, NomadError> {
        match self.send(Method::GET, self.var_url(path), &[], None).await {
            Ok(var) => Ok(Some(var)),
            Err(error) if error.is_not_found() => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Writes a variable with check-and-set: `cas` is the modify index the
    /// write expects (0 when the variable must not exist yet).
    pub(crate) async fn put_variable(
        &self,
        path: &str,
        items: &BTreeMap<String, String>,
        cas: u64,
    ) -> Result<(), NomadError> {
        let body = json!({ "Items": items });
        let cas = cas.to_string();
        self.send::<Value>(
            Method::PUT,
            self.var_url(path),
            &[("cas", &cas)],
            Some(&body),
        )
        .await
        .map(|_response| ())
    }

    /// Deletes a variable; absent variables are fine.
    pub(crate) async fn delete_variable(&self, path: &str) -> Result<(), NomadError> {
        match self
            .send::<Value>(Method::DELETE, self.var_url(path), &[], None)
            .await
        {
            Ok(_) => Ok(()),
            Err(error) if error.is_not_found() => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// Runs a command in a task of a running allocation and collects its
    /// output.
    pub(crate) async fn exec(
        &self,
        alloc_id: &str,
        task: &str,
        command: &[String],
        timeout: Duration,
    ) -> Result<ExecOutput, NomadError> {
        let mut url = self.url(&["client", "allocation", alloc_id, "exec"]);
        let command_json = serde_json::to_string(command).map_err(|source| NomadError::Decode {
            path: url.path().to_owned(),
            source,
        })?;
        url.query_pairs_mut()
            .append_pair("namespace", &self.config.namespace)
            .append_pair("task", task)
            .append_pair("tty", "false")
            .append_pair("command", &command_json);
        exec::run(url, self.config.token.as_deref(), alloc_id, timeout).await
    }
}

// ---- API objects -------------------------------------------------------------
//
// The subset of Nomad API objects the broker reads.

/// Output of a finished command.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct ExecOutput {
    pub(crate) exit_code: i64,
    pub(crate) stdout: String,
}

/// A job as listed by `/v1/jobs?meta=true` or read by `/v1/job/:id`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct JobStub {
    #[serde(rename = "ID")]
    pub(crate) id: String,
    #[serde(rename = "ParentID")]
    pub(crate) parent_id: String,
    /// `pending`, `running` or `dead`.
    pub(crate) status: String,
    /// Set once the job was stopped.
    pub(crate) stop: bool,
    pub(crate) meta: Option<BTreeMap<String, String>>,
    /// Submission time, nanoseconds since the Unix epoch.
    pub(crate) submit_time: i64,
}

impl JobStub {
    pub(crate) fn meta(&self, key: &str) -> Option<&str> {
        self.meta.as_ref()?.get(key).map(String::as_str)
    }
}

/// Response of a dispatch request.
#[derive(Clone, Debug, Deserialize)]
pub(super) struct DispatchResponse {
    #[serde(rename = "DispatchedJobID")]
    pub(crate) dispatched_job_id: String,
}

/// An allocation as listed by Nomad.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct AllocStub {
    #[serde(rename = "ID")]
    pub(crate) id: String,
    #[serde(rename = "JobID")]
    pub(crate) job_id: String,
    #[serde(rename = "NodeID")]
    pub(crate) node_id: String,
    pub(crate) node_name: String,
    /// `run`, `stop` or `evict`.
    pub(crate) desired_status: String,
    /// `pending`, `running`, `complete`, `failed`, `lost` or `unknown`.
    pub(crate) client_status: String,
    pub(crate) client_description: String,
    pub(crate) task_states: Option<BTreeMap<String, TaskState>>,
    pub(crate) allocated_resources: Option<AllocatedResources>,
    /// Nanoseconds since the Unix epoch.
    pub(crate) create_time: i64,
    /// Nanoseconds since the Unix epoch.
    pub(crate) modify_time: i64,
}

impl AllocStub {
    /// Whether the allocation has reached a final client state.
    pub(crate) fn is_terminal(&self) -> bool {
        matches!(self.client_status.as_str(), "complete" | "failed" | "lost")
    }

    /// Memory reserved by all tasks of the allocation, in MiB.
    pub(crate) fn memory_mb(&self) -> u64 {
        self.allocated_resources.as_ref().map_or(0, |resources| {
            resources
                .tasks
                .values()
                .map(|task| task.memory.memory_mb)
                .sum()
        })
    }

    /// Ports allocated to the group network.
    pub(crate) fn ports(&self) -> &[AllocatedPort] {
        self.allocated_resources
            .as_ref()
            .and_then(|resources| resources.shared.ports.as_deref())
            .unwrap_or_default()
    }

    /// The most informative failure message among the task events.
    pub(crate) fn failure_message(&self) -> Option<String> {
        let states = self.task_states.as_ref()?;
        states.iter().find_map(|(task, state)| {
            let event = state
                .events
                .iter()
                .rev()
                .find(|event| !event.display_message.is_empty())?;
            Some(format!("task {task}: {}", event.display_message))
        })
    }
}

/// Resources allocated to an allocation.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct AllocatedResources {
    pub(crate) tasks: BTreeMap<String, AllocatedTask>,
    pub(crate) shared: AllocatedShared,
}

/// Resources of one task.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct AllocatedTask {
    pub(crate) memory: Memory,
}

/// Group-level allocated resources.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct AllocatedShared {
    /// Null in allocations of groups without a network.
    pub(crate) ports: Option<Vec<AllocatedPort>>,
}

/// A port allocated on the host.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct AllocatedPort {
    pub(crate) label: String,
    pub(crate) value: u16,
    #[serde(rename = "HostIP")]
    pub(crate) host_ip: String,
}

/// A memory amount.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct Memory {
    #[serde(rename = "MemoryMB")]
    pub(crate) memory_mb: u64,
}

/// State of one task in an allocation.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct TaskState {
    /// `pending`, `running` or `dead`.
    pub(crate) state: String,
    pub(crate) failed: bool,
    pub(crate) events: Vec<TaskEvent>,
}

/// One event in a task's history.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct TaskEvent {
    #[serde(rename = "Type")]
    pub(crate) kind: String,
    pub(crate) display_message: String,
}

/// An evaluation: one scheduler pass over a job.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct Evaluation {
    /// `blocked`, `pending`, `complete`, `failed` or `canceled`.
    pub(crate) status: String,
    pub(crate) create_index: u64,
    /// Why groups could not be placed, keyed by task group.
    #[serde(rename = "FailedTGAllocs")]
    pub(crate) failed_tg_allocs: Option<BTreeMap<String, PlacementFailure>>,
}

/// The scheduler's account of a failed placement (Nomad's `AllocMetric`).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct PlacementFailure {
    /// Ready and eligible nodes the scheduler looked at.
    pub(crate) nodes_evaluated: u64,
    /// Nodes rejected by constraints.
    pub(crate) nodes_filtered: u64,
    /// Nodes that matched but lacked resources.
    pub(crate) nodes_exhausted: u64,
    /// Which resource ran out, with node counts.
    pub(crate) dimension_exhausted: Option<BTreeMap<String, u64>>,
}

/// A client node as listed by `/v1/nodes?resources=true`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct NodeStub {
    #[serde(rename = "ID")]
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) node_pool: String,
    /// `initializing`, `ready`, `down` or `disconnected`.
    pub(crate) status: String,
    /// `eligible` or `ineligible`.
    pub(crate) scheduling_eligibility: String,
    pub(crate) drain: bool,
    pub(crate) node_resources: Option<NodeResources>,
    pub(crate) reserved_resources: Option<NodeResources>,
}

/// Total or reserved resources of a node.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct NodeResources {
    pub(crate) memory: Memory,
}

/// A client node in full.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct Node {
    #[serde(rename = "ID")]
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) datacenter: String,
    #[serde(rename = "NodeClass")]
    pub(crate) class: String,
    #[serde(rename = "NodePool")]
    pub(crate) pool: String,
    #[serde(deserialize_with = "null_as_default")]
    pub(crate) attributes: BTreeMap<String, String>,
    pub(crate) meta: Option<BTreeMap<String, String>>,
    #[serde(deserialize_with = "null_as_default")]
    pub(crate) drivers: BTreeMap<String, DriverInfo>,
}

/// Reads `null` as the type's default, as Nomad writes empty maps.
fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// Whether a node can run a task driver.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct DriverInfo {
    pub(crate) detected: bool,
    pub(crate) healthy: bool,
}

/// Variable metadata from a listing.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct VariableStub {
    pub(crate) path: String,
    pub(crate) modify_index: u64,
}

/// A variable with its items.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub(super) struct Variable {
    pub(crate) items: BTreeMap<String, String>,
    pub(crate) modify_index: u64,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::AllocStub;

    #[test]
    fn reads_allocations_without_ports() {
        // A group without a network: Nomad sends null, not an empty list.
        let alloc: AllocStub = serde_json::from_value(json!({
            "ID": "alloc-1",
            "AllocatedResources": { "Shared": { "DiskMB": 300, "Networks": null, "Ports": null } },
        }))
        .unwrap();
        assert!(alloc.ports().is_empty());
    }
}
