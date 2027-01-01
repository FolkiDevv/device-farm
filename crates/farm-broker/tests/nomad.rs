//! Integration tests against a real Nomad agent in dev mode.
//!
//! Each test starts its own Nomad (`nomad agent -dev`, plus an extra client
//! where a test needs a node it can kill), runs the broker in-process against
//! it and talks to the broker over MCP like an agent would. Devices are the
//! fake device from `jobs/testing/fake-device.nomad.hcl`.
//!
//! The tests are ignored by default because they need a `nomad` binary
//! (`NOMAD_BIN`, or `nomad` on `PATH`). Run them with:
//!
//! ```sh
//! cargo test -p farm-broker --test nomad -- --ignored --test-threads=1
//! ```

#[cfg(test)]
mod farm {

    mod support {
        use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
        use std::path::{Path, PathBuf};
        use std::process::{Child, Command, Stdio};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::{Duration, Instant};

        use farm_broker::{Config, RunningBroker};
        use rmcp::model::CallToolRequestParams;
        use rmcp::service::RunningService;
        use rmcp::transport::StreamableHttpClientTransport;
        use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
        use rmcp::{RoleClient, ServiceExt as _};
        use serde_json::{Value, json};

        pub(super) const AGENT_TOKEN: &str = "agent-token-for-integration-tests";
        pub(super) const OWNER_TOKEN: &str = "owner-token-for-integration-tests";

        static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

        fn repo_root() -> PathBuf {
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
        }

        /// How many templates ship in jobs/: the broker under test loads them all.
        pub(super) fn shipped_templates() -> usize {
            std::fs::read_dir(repo_root().join("jobs"))
                .unwrap()
                .filter(|entry| {
                    let name = entry.as_ref().unwrap().file_name();
                    name.to_str().unwrap().ends_with(".nomad.hcl")
                })
                .count()
        }

        /// A port free for both TCP and UDP: serf needs both, and some systems
        /// reserve UDP ports that TCP still hands out.
        fn free_port() -> u16 {
            loop {
                let port = TcpListener::bind("127.0.0.1:0")
                    .unwrap()
                    .local_addr()
                    .unwrap()
                    .port();
                if UdpSocket::bind(("127.0.0.1", port)).is_ok() {
                    return port;
                }
            }
        }

        /// A path HCL can hold in a string: forward slashes only.
        fn hcl_path(path: &Path) -> String {
            path.display().to_string().replace('\\', "/")
        }

        fn nomad_bin() -> PathBuf {
            std::env::var_os("NOMAD_BIN").map_or_else(|| PathBuf::from("nomad"), PathBuf::from)
        }

        /// Runs a client-only agent; its output goes to `<config>.log`.
        fn spawn_client(dir: &Scratch, config: &Path) -> Child {
            let log = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(
                    dir.path()
                        .join(config.with_extension("log").file_name().unwrap()),
                )
                .unwrap();
            Command::new(nomad_bin())
                .args(["agent", "-config"])
                .arg(config)
                .stdout(Stdio::from(log))
                .stderr(Stdio::null())
                .spawn()
                .unwrap()
        }

        /// A scratch directory removed on drop.
        pub(super) struct Scratch(PathBuf);

        impl Scratch {
            fn new(name: &str) -> Self {
                let n = NEXT_DIR.fetch_add(1, Ordering::SeqCst);
                let dir = std::env::temp_dir()
                    .join(format!("farm-broker-it-{}-{name}-{n}", std::process::id()));
                if dir.exists() {
                    std::fs::remove_dir_all(&dir).unwrap();
                }
                std::fs::create_dir_all(&dir).unwrap();
                Self(dir)
            }

            pub(crate) fn path(&self) -> &Path {
                &self.0
            }
        }

        impl Drop for Scratch {
            fn drop(&mut self) {
                // Nomad may still hold files for a moment; leftovers are harmless.
                std::fs::remove_dir_all(&self.0).unwrap_or_default();
            }
        }

        /// Options for a test cluster.
        #[derive(Clone, Debug)]
        pub(super) struct ClusterOptions {
            /// Memory the dev agent's client offers, in MiB.
            pub(crate) memory_mb: u64,
            /// Start an extra client of class `lossy` that a test can kill.
            pub(crate) lossy_client: bool,
        }

        impl Default for ClusterOptions {
            fn default() -> Self {
                Self {
                    memory_mb: 4000,
                    lossy_client: false,
                }
            }
        }

        /// A Nomad dev agent, optionally with an extra client.
        pub(super) struct Cluster {
            pub(crate) http: u16,
            agent: Child,
            lossy: Option<Child>,
            lossy_config: Option<PathBuf>,
            dir: Scratch,
        }

        impl Drop for Cluster {
            fn drop(&mut self) {
                self.stop_all_jobs();
                for child in std::iter::once(&mut self.agent).chain(self.lossy.as_mut()) {
                    child.kill().unwrap_or_default();
                    child.wait().map(drop).unwrap_or_default();
                }
            }
        }

        impl Cluster {
            pub(crate) fn address(&self) -> String {
                format!("http://127.0.0.1:{}", self.http)
            }

            pub(crate) fn start(options: &ClusterOptions) -> Self {
                let dir = Scratch::new("nomad");
                let (http, rpc, serf) = (free_port(), free_port(), free_port());
                let agent_config = dir.path().join("agent.hcl");
                std::fs::write(
                    &agent_config,
                    format!(
                        r#"
bind_addr = "127.0.0.1"
ports {{
  http = {http}
  rpc  = {rpc}
  serf = {serf}
}}
server {{
  heartbeat_grace   = "1s"
  min_heartbeat_ttl = "1s"
}}
client {{
  memory_total_mb = {memory}
  # Dev mode gives a cloud's metadata service 1 ms: on a CI runner in AWS the
  # first answer may come in time and a later one not, which ends the agent.
  options = {{
    "fingerprint.denylist" = "env_aws,env_azure,env_digitalocean,env_gce"
  }}
}}
plugin "raw_exec" {{
  config {{
    enabled = true
  }}
}}
"#,
                        memory = options.memory_mb,
                    ),
                )
                .unwrap();
                let agent = Command::new(nomad_bin())
                    .args(["agent", "-dev", "-config"])
                    .arg(&agent_config)
                    .stdout(Stdio::from(
                        std::fs::File::create(dir.path().join("agent.log")).unwrap(),
                    ))
                    .stderr(Stdio::null())
                    .spawn()
                    .expect("cannot run nomad: set NOMAD_BIN or put nomad on PATH");

                let lossy_config = options.lossy_client.then(|| {
                    let data = dir.path().join("lossy-data");
                    std::fs::create_dir_all(&data).unwrap();
                    let config = dir.path().join("lossy.hcl");
                    let (c_http, c_rpc, c_serf) = (free_port(), free_port(), free_port());
                    std::fs::write(
                        &config,
                        format!(
                            r#"
name      = "lossy"
data_dir  = "{data}"
bind_addr = "127.0.0.1"
ports {{
  http = {c_http}
  rpc  = {c_rpc}
  serf = {c_serf}
}}
advertise {{
  http = "127.0.0.1"
  rpc  = "127.0.0.1"
  serf = "127.0.0.1"
}}
client {{
  enabled         = true
  servers         = ["127.0.0.1:{rpc}"]
  node_class      = "lossy"
  memory_total_mb = 2000
  options = {{
    "fingerprint.denylist" = "env_aws,env_azure,env_digitalocean,env_gce"
  }}
}}
plugin "raw_exec" {{
  config {{
    enabled = true
  }}
}}
"#,
                            data = hcl_path(&data),
                        ),
                    )
                    .unwrap();
                    config
                });
                let cluster = Self {
                    http,
                    agent,
                    lossy: lossy_config
                        .as_deref()
                        .map(|config| spawn_client(&dir, config)),
                    lossy_config,
                    dir,
                };
                cluster.wait_for_nodes(1 + usize::from(options.lossy_client));
                cluster
            }

            /// The dev agent's node name (the machine's host name).
            pub(crate) fn dev_node_name(&self) -> String {
                let nodes = self.get("/v1/nodes").expect("Nomad lists its nodes");
                nodes
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|node| node["Name"] != "lossy")
                    .and_then(|node| node["Name"].as_str())
                    .unwrap()
                    .to_owned()
            }

            fn get(&self, path: &str) -> Option<Value> {
                let response = raw_http::blocking_get(&format!("{}{path}", self.address()))?;
                serde_json::from_str(&response).ok()
            }

            fn wait_for_nodes(&self, count: usize) {
                let deadline = Instant::now() + Duration::from_mins(1);
                loop {
                    let ready = self
                        .get("/v1/nodes")
                        .and_then(|nodes| {
                            nodes.as_array().map(|nodes| {
                                nodes
                                    .iter()
                                    .filter(|node| node["Status"] == "ready")
                                    .count()
                            })
                        })
                        .unwrap_or(0);
                    if ready >= count {
                        return;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "Nomad did not come up\n{}",
                        self.log_tails()
                    );
                    std::thread::sleep(Duration::from_millis(250));
                }
            }

            /// The last lines of every agent log, without HTTP request noise.
            fn log_tails(&self) -> String {
                ["agent.log", "lossy.log"]
                    .iter()
                    .filter_map(|name| {
                        let log = std::fs::read_to_string(self.dir.path().join(name)).ok()?;
                        let lines: Vec<&str> = log
                            .lines()
                            .filter(|line| !line.contains("request complete"))
                            .collect();
                        let skip = lines.len().saturating_sub(30);
                        Some(format!("--- {name}\n{}", lines[skip..].join("\n")))
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            }

            /// Kills the extra client the way a switched-off machine disappears.
            pub(crate) fn kill_lossy_client(&mut self) {
                let child = self
                    .lossy
                    .as_mut()
                    .expect("the cluster has no lossy client");
                child.kill().unwrap();
                child.wait().unwrap();
            }

            /// Starts the killed client again, with its old state. It learns
            /// from the servers which of its tasks to stop.
            pub(crate) fn restart_lossy_client(&mut self) {
                let config = self
                    .lossy_config
                    .as_deref()
                    .expect("the cluster has no lossy client");
                self.lossy = Some(spawn_client(&self.dir, config));
                self.wait_for_nodes(2);
            }

            /// Starts a fresh client under the killed one's name, with its own
            /// state and so a new node id, the way a rebuilt machine comes back.
            pub(crate) fn replace_lossy_client(&mut self) {
                let config = self
                    .lossy_config
                    .clone()
                    .expect("the cluster has no lossy client");
                let data = self.dir.path().join("lossy-data-2");
                std::fs::create_dir_all(&data).unwrap();
                let fresh = self.dir.path().join("lossy-fresh.hcl");
                let text = std::fs::read_to_string(&config)
                    .unwrap()
                    .replace("lossy-data", "lossy-data-2");
                std::fs::write(&fresh, text).unwrap();
                self.lossy = Some(spawn_client(&self.dir, &fresh));
                self.lossy_config = Some(fresh);
                self.wait_for_nodes(2);
            }

            /// Stops every job so `raw_exec` processes do not outlive the test.
            fn stop_all_jobs(&self) {
                let Some(jobs) = self.get("/v1/jobs") else {
                    return;
                };
                for job in jobs.as_array().into_iter().flatten() {
                    if let Some(id) = job["ID"].as_str() {
                        let path = format!("/v1/job/{}", id.replace('/', "%2F"));
                        raw_http::blocking_delete(&format!("{}{path}", self.address()));
                    }
                }
                // Killing the agent does not stop its tasks, so give the
                // clients time to stop them first. Allocations on a killed
                // client end up `lost` and do not hold this up.
                let deadline = Instant::now() + Duration::from_secs(20);
                while Instant::now() < deadline {
                    let Some(allocs) = self.get("/v1/allocations") else {
                        return;
                    };
                    let live = allocs.as_array().into_iter().flatten().any(|alloc| {
                        matches!(alloc["ClientStatus"].as_str(), Some("pending" | "running"))
                    });
                    if !live {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        }

        /// Minimal blocking HTTP for setup and teardown, where no runtime is
        /// at hand.
        mod raw_http {
            use std::io::{Read as _, Write as _};
            use std::net::TcpStream;
            use std::time::Duration;

            fn request(method: &str, url: &str) -> Option<String> {
                let rest = url.strip_prefix("http://")?;
                let (host, path) = rest.split_once('/')?;
                let mut stream = TcpStream::connect(host).ok()?;
                stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
                write!(
                stream,
                "{method} /{path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
            )
            .ok()?;
                let mut response = String::new();
                stream.read_to_string(&mut response).ok()?;
                let (head, body) = response.split_once("\r\n\r\n")?;
                if !head.starts_with("HTTP/1.1 200") {
                    return None;
                }
                if head
                    .to_ascii_lowercase()
                    .contains("transfer-encoding: chunked")
                {
                    return Some(dechunk(body));
                }
                Some(body.to_owned())
            }

            fn dechunk(mut body: &str) -> String {
                let mut out = String::new();
                while let Some((size, rest)) = body.split_once("\r\n") {
                    let Ok(size) = usize::from_str_radix(size.trim(), 16) else {
                        break;
                    };
                    let Some((chunk, rest)) = rest.split_at_checked(size) else {
                        break;
                    };
                    if size == 0 {
                        break;
                    }
                    out.push_str(chunk);
                    body = rest.trim_start_matches("\r\n");
                }
                out
            }

            pub(super) fn blocking_get(url: &str) -> Option<String> {
                request("GET", url)
            }

            pub(super) fn blocking_delete(url: &str) -> Option<String> {
                request("DELETE", url)
            }
        }

        /// Broker settings a test may change.
        #[derive(Clone, Debug)]
        pub(super) struct BrokerOptions {
            pub(crate) lease_default: &'static str,
            pub(crate) queue_wait_default: &'static str,
            /// Extra lines for the fake template's variable file.
            pub(crate) fake_vars: String,
            /// A schedule file; `{node}` stands for the dev agent's node name.
            pub(crate) schedule: Option<String>,
        }

        impl Default for BrokerOptions {
            fn default() -> Self {
                Self {
                    lease_default: "30m",
                    queue_wait_default: "15m",
                    fake_vars: String::new(),
                    schedule: None,
                }
            }
        }

        /// The broker under test plus an MCP client logged in as an agent.
        pub(super) struct Farm {
            pub(crate) cluster: Cluster,
            pub(crate) broker: Option<RunningBroker>,
            pub(crate) mcp: RunningService<RoleClient, ()>,
            pub(crate) http: reqwest::Client,
            config: Config,
            /// The environment the configuration was read from.
            env: Vec<(&'static str, String)>,
            templates: Scratch,
        }

        impl Farm {
            pub(crate) async fn start(cluster: ClusterOptions, broker: BrokerOptions) -> Self {
                let cluster = Cluster::start(&cluster);
                let templates = Scratch::new("templates");
                let jobs = templates.path().join("jobs");
                let vars = templates.path().join("vars");
                std::fs::create_dir_all(&jobs).unwrap();
                std::fs::create_dir_all(&vars).unwrap();
                // Every shipped template, so the broker checks them all, plus
                // the fake device the tests lease.
                for entry in std::fs::read_dir(repo_root().join("jobs")).unwrap() {
                    let path = entry.unwrap().path();
                    let name = path.file_name().unwrap().to_str().unwrap().to_owned();
                    if name.ends_with(".nomad.hcl") {
                        std::fs::copy(&path, jobs.join(name)).unwrap();
                    }
                }
                std::fs::copy(
                    repo_root().join("jobs/testing/fake-device.nomad.hcl"),
                    jobs.join("fake-device.nomad.hcl"),
                )
                .unwrap();
                let fake = PathBuf::from(env!("CARGO_BIN_EXE_farm-fake-device"));
                std::fs::write(
                    vars.join("fake-device.vars.hcl"),
                    format!(
                        "command = \"{}\"\nlifetime = \"3m\"\n{}\n",
                        hcl_path(&fake),
                        broker.fake_vars
                    ),
                )
                .unwrap();

                let schedule_file = broker.schedule.as_ref().map(|text| {
                    let path = templates.path().join("schedule.yaml");
                    std::fs::write(&path, text.replace("{node}", &cluster.dev_node_name()))
                        .unwrap();
                    path
                });

                let mut env = vec![
                    ("FARM_LISTEN", "127.0.0.1:0".to_owned()),
                    ("NOMAD_ADDR", cluster.address()),
                    ("FARM_AGENT_TOKEN", AGENT_TOKEN.to_owned()),
                    ("FARM_OWNER_TOKEN", OWNER_TOKEN.to_owned()),
                    ("FARM_TEMPLATES_DIR", jobs.display().to_string()),
                    ("FARM_TEMPLATE_VARS_DIR", vars.display().to_string()),
                    ("FARM_RECONCILE_INTERVAL", "300ms".to_owned()),
                    ("FARM_LEASE_DEFAULT", broker.lease_default.to_owned()),
                    (
                        "FARM_QUEUE_WAIT_DEFAULT",
                        broker.queue_wait_default.to_owned(),
                    ),
                    ("FARM_CLOSE_GRACE", "2s".to_owned()),
                ];
                if let Some(path) = &schedule_file {
                    env.push(("FARM_SCHEDULE_FILE", path.display().to_string()));
                }
                let config = Config::from_lookup(|key| {
                    env.iter()
                        .find(|(name, _)| *name == key)
                        .map(|(_, value)| value.clone())
                })
                .unwrap();
                let running = farm_broker::start(config.clone()).await.unwrap();
                running.ready().await.unwrap();
                let mcp = connect(running.local_addr()).await;
                Self {
                    cluster,
                    broker: Some(running),
                    mcp,
                    http: reqwest::Client::new(),
                    config,
                    env,
                    templates,
                }
            }

            /// Stops the broker and starts a new one with the same
            /// configuration, the way a redeploy does.
            pub(crate) async fn restart_broker(&mut self) {
                if let Some(broker) = self.broker.take() {
                    broker.shutdown().await;
                }
                let running = farm_broker::start(self.config.clone()).await.unwrap();
                running.ready().await.unwrap();
                self.mcp = connect(running.local_addr()).await;
                self.broker = Some(running);
            }

            /// Restarts the broker against `nomad_addr` without waiting for it
            /// to become ready; call [`Farm::reconnect`] once it is.
            pub(crate) async fn restart_broker_at(&mut self, nomad_addr: &str) {
                if let Some(broker) = self.broker.take() {
                    broker.shutdown().await;
                }
                self.config.nomad_addr = nomad_addr.parse().unwrap();
                self.broker = Some(farm_broker::start(self.config.clone()).await.unwrap());
            }

            /// The values file of template `name`.
            pub(crate) fn values_file(&self, name: &str) -> PathBuf {
                self.config
                    .template_vars_dir
                    .as_ref()
                    .unwrap()
                    .join(format!("{name}.vars.hcl"))
            }

            /// Restarts the broker with `schedule` as its schedule file (`{node}`
            /// stands for the dev agent's node name), the way a redeploy with a
            /// new file does.
            pub(crate) async fn restart_broker_with_schedule(&mut self, schedule: &str) {
                let path = self.templates.path().join("schedule.yaml");
                std::fs::write(
                    &path,
                    schedule.replace("{node}", &self.cluster.dev_node_name()),
                )
                .unwrap();
                self.env.retain(|(name, _)| *name != "FARM_SCHEDULE_FILE");
                self.env
                    .push(("FARM_SCHEDULE_FILE", path.display().to_string()));
                let env = self.env.clone();
                self.config = Config::from_lookup(|key| {
                    env.iter()
                        .find(|(name, _)| *name == key)
                        .map(|(_, value)| value.clone())
                })
                .unwrap();
                self.restart_broker().await;
            }

            /// A fresh MCP client for the current broker.
            pub(crate) async fn reconnect(&mut self) {
                self.mcp = connect(self.addr()).await;
            }

            /// A `farm` CLI client with `token`.
            pub(crate) fn farm_cli(&self, token: &str) -> farm_cli::Client {
                farm_cli::Client::new(&format!("http://{}", self.addr()), token).unwrap()
            }

            /// One node as `farm_status` shows it to agents.
            pub(crate) async fn node(&self, name: &str) -> Value {
                let status = self.call("farm_status", json!({})).await;
                status["nodes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|node| node["name"] == name)
                    .unwrap_or_else(|| panic!("no node {name}: {status:#}"))
                    .clone()
            }

            /// Polls `farm_status` until the node satisfies `done`.
            pub(crate) async fn wait_node(
                &self,
                name: &str,
                limit: Duration,
                done: impl Fn(&Value) -> bool,
            ) -> Value {
                let deadline = Instant::now() + limit;
                loop {
                    let node = self.node(name).await;
                    if done(&node) {
                        return node;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "node {name} never got there: {node:#}"
                    );
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }

            /// Dispatches a lease-shaped job from a parameterized job the broker
            /// has no template for, the way leases of a removed template look.
            /// Returns the dispatched job id.
            pub(crate) async fn dispatch_stray(&self) -> String {
                let nomad = self.cluster.address();
                let hcl = std::fs::read_to_string(
                    Path::new(env!("CARGO_MANIFEST_DIR"))
                        .join("../../jobs/testing/fake-device.nomad.hcl"),
                )
                .unwrap()
                .replace("job \"fake-device\"", "job \"retired-device\"");
                let fake = PathBuf::from(env!("CARGO_BIN_EXE_farm-fake-device"));
                let job: Value = self
                    .http
                    .post(format!("{nomad}/v1/jobs/parse"))
                    .json(&json!({
                        "JobHCL": hcl,
                        "Variables": format!("command = \"{}\"\nlifetime = \"3m\"\n", hcl_path(&fake)),
                        "Canonicalize": true,
                    }))
                    .send()
                    .await
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
                let registered = self
                    .http
                    .post(format!("{nomad}/v1/jobs"))
                    .json(&json!({ "Job": job }))
                    .send()
                    .await
                    .unwrap();
                assert!(registered.status().is_success(), "{registered:?}");
                let dispatched: Value = self
                    .http
                    .post(format!("{nomad}/v1/job/retired-device/dispatch"))
                    .json(&json!({ "Meta": {
                        "farm_holder": "stray",
                        "farm_duration": "600",
                        "farm_max_total": "1200",
                        "farm_wait_until": "2100-01-01T00:00:00Z",
                    }}))
                    .send()
                    .await
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
                dispatched["DispatchedJobID"].as_str().unwrap().to_owned()
            }

            /// Whether Nomad has the job marked as stopped.
            pub(crate) async fn job_stopped(&self, id: &str) -> bool {
                let job: Value = self
                    .http
                    .get(format!(
                        "{}/v1/job/{}",
                        self.cluster.address(),
                        id.replace('/', "%2F")
                    ))
                    .send()
                    .await
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
                job["Stop"] == true
            }

            pub(crate) fn addr(&self) -> SocketAddr {
                self.broker.as_ref().unwrap().local_addr()
            }

            /// Calls a tool; returns its JSON reply, or the error text.
            pub(crate) async fn try_call(
                &self,
                tool: &str,
                arguments: Value,
            ) -> Result<Value, String> {
                let Value::Object(arguments) = arguments else {
                    panic!("tool arguments must be an object");
                };
                let result = self
                    .mcp
                    .call_tool(
                        CallToolRequestParams::new(tool.to_owned()).with_arguments(arguments),
                    )
                    .await
                    .unwrap_or_else(|error| panic!("{tool}: {error:?}"));
                let text = result
                    .content
                    .first()
                    .and_then(|content| content.as_text())
                    .map(|text| text.text.clone())
                    .unwrap_or_default();
                if result.is_error == Some(true) {
                    return Err(text);
                }
                Ok(serde_json::from_str(&text).unwrap())
            }

            pub(crate) async fn call(&self, tool: &str, arguments: Value) -> Value {
                self.try_call(tool, arguments)
                    .await
                    .unwrap_or_else(|error| panic!("{tool} failed: {error}"))
            }

            pub(crate) async fn lease(&self, arguments: Value) -> String {
                let lease = self.call("lease_device", arguments).await;
                lease["lease_id"].as_str().unwrap().to_owned()
            }

            /// Polls `get_lease` until `done` holds, failing after `limit`.
            pub(crate) async fn wait_for(
                &self,
                lease_id: &str,
                limit: Duration,
                done: impl Fn(&Value) -> bool,
            ) -> Value {
                let deadline = Instant::now() + limit;
                loop {
                    let lease = self
                        .call(
                            "get_lease",
                            json!({ "lease_id": lease_id, "wait_seconds": 5 }),
                        )
                        .await;
                    if done(&lease) {
                        return lease;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "lease {lease_id} never got there; last seen: {lease:#}"
                    );
                    // `wait_seconds` only holds the call until the lease is
                    // ready or ended: a ready lease answers at once. Without
                    // a pause the loop opens hundreds of connections a
                    // second, enough to run Windows out of local ports.
                    if lease["state"] == "ready" {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                }
            }

            pub(crate) async fn wait_ready(&self, lease_id: &str) -> Value {
                self.wait_for(lease_id, Duration::from_mins(1), |lease| {
                    assert_ne!(lease["state"], "ended", "lease ended early: {lease:#}");
                    lease["state"] == "ready"
                })
                .await
            }

            pub(crate) async fn owner(&self, path: &str, body: Value) -> (u16, Value) {
                self.owner_as(OWNER_TOKEN, path, body).await
            }

            pub(crate) async fn owner_as(
                &self,
                token: &str,
                path: &str,
                body: Value,
            ) -> (u16, Value) {
                let response = self
                    .http
                    .post(format!("http://{}{path}", self.addr()))
                    .bearer_auth(token)
                    .json(&body)
                    .send()
                    .await
                    .unwrap();
                let status = response.status().as_u16();
                (status, response.json().await.unwrap_or(Value::Null))
            }

            pub(crate) async fn node_name(&self) -> String {
                let status = self.call("farm_status", json!({})).await;
                status["nodes"][0]["name"].as_str().unwrap().to_owned()
            }

            pub(crate) async fn stop(mut self) {
                self.mcp.cancel().await.map(drop).unwrap_or_default();
                if let Some(broker) = self.broker.take() {
                    broker.shutdown().await;
                }
            }
        }

        /// An MCP client logged in as an agent.
        async fn connect(addr: SocketAddr) -> RunningService<RoleClient, ()> {
            let transport = StreamableHttpClientTransport::from_config(
                StreamableHttpClientTransportConfig::with_uri(format!("http://{addr}/mcp"))
                    .auth_header(AGENT_TOKEN),
            );
            ().serve(transport).await.unwrap()
        }

        /// Whether the endpoint accepts a TCP connection.
        pub(super) fn answers(endpoint: &Value) -> bool {
            let host = endpoint["host"].as_str().unwrap();
            let port = endpoint["port"].as_u64().unwrap();
            let address = if host.contains(':') {
                format!("[{host}]:{port}")
            } else {
                format!("{host}:{port}")
            };
            address
                .parse()
                .ok()
                .and_then(|addr| TcpStream::connect_timeout(&addr, Duration::from_secs(2)).ok())
                .is_some()
        }
    }

    mod tests {
        use std::time::{Duration, Instant};

        use serde_json::{Value, json};

        use super::support::{
            AGENT_TOKEN, BrokerOptions, ClusterOptions, Farm, OWNER_TOKEN, answers,
            shipped_templates,
        };

        /// The lease secret, the last word of the fake device's hint, goes to
        /// whoever names the lease and never to listings.
        fn assert_secret_only_where_named(named: &Value, listed: &Value) {
            let secret = named["connect"]
                .as_str()
                .unwrap()
                .rsplit(' ')
                .next()
                .unwrap();
            assert_eq!(secret.len(), 36, "{named:#}");
            let listed = listed["connect"].as_str().unwrap();
            assert!(!listed.contains(secret), "{listed}");
            assert!(listed.contains("get_lease"), "{listed}");
        }

        fn assert_shipped_devices_offered(status: &Value) {
            let devices: Vec<&str> = status["device_types"]
                .as_array()
                .unwrap()
                .iter()
                .map(|d| d["device"].as_str().unwrap())
                .collect();
            for device in [
                "fake",
                "android",
                "android-play",
                "android-tv",
                "ios",
                "linux-desktop",
                "macos",
                "windows",
            ] {
                assert!(devices.contains(&device), "{device}: {status:#}");
            }
        }

        #[tokio::test]
        #[ignore = "needs a nomad binary; see the module docs"]
        #[expect(
            clippy::significant_drop_tightening,
            reason = "the farm is consumed by `stop` at the end, never dropped early"
        )]
        async fn lease_cycle_over_mcp() {
            let farm = Farm::start(ClusterOptions::default(), BrokerOptions::default()).await;

            let status = farm.call("farm_status", json!({})).await;
            assert_shipped_devices_offered(&status);
            assert_eq!(status["nodes"][0]["up"], true);
            assert_eq!(status["nodes"][0]["open"], true);

            // Longer than the stored label: list_leases must still find it.
            let holder = format!("it-cycle-{}", "x".repeat(90));

            let unknown = farm
                .try_call("lease_device", json!({ "device": "toaster" }))
                .await
                .unwrap_err();
            assert!(unknown.contains("android"), "{unknown}");

            let lease = farm
                .call(
                    "lease_device",
                    json!({ "device": "fake", "holder": holder, "duration_minutes": 10 }),
                )
                .await;
            let lease_id = lease["lease_id"].as_str().unwrap().to_owned();
            assert!(
                lease["state"] == "queued" || lease["state"] == "starting",
                "lease_device must not wait for boot: {lease:#}"
            );
            assert!(lease["next_step"].as_str().unwrap().contains("get_lease"));

            let ready = farm.wait_ready(&lease_id).await;
            let endpoint = &ready["endpoints"][0];
            assert_eq!(endpoint["name"], "main");
            assert!(
                answers(endpoint),
                "the device must answer once ready: {ready:#}"
            );
            assert!(ready["expires_at"].is_string());
            assert!(ready["connect"].is_null());
            assert!(endpoint["connect"].as_str().unwrap().starts_with("nc "));

            // Waiting only covers queued and starting leases: a ready one
            // answers at once.
            let asked = Instant::now();
            let again = farm
                .call(
                    "get_lease",
                    json!({ "lease_id": lease_id, "wait_seconds": 30 }),
                )
                .await;
            assert_eq!(again["state"], "ready");
            assert!(
                asked.elapsed() < Duration::from_secs(5),
                "{:?}",
                asked.elapsed()
            );

            let renewed = farm
                .call(
                    "renew_lease",
                    json!({ "lease_id": lease_id, "minutes": 20 }),
                )
                .await;
            assert!(
                renewed["expires_at"].as_str() > ready["expires_at"].as_str(),
                "{renewed:#}"
            );

            let mine = farm.call("list_leases", json!({ "holder": holder })).await;
            assert_eq!(mine.as_array().unwrap().len(), 1);
            assert_secret_only_where_named(endpoint, &mine[0]["endpoints"][0]);
            let others = farm
                .call("list_leases", json!({ "holder": "someone-else" }))
                .await;
            assert_eq!(others.as_array().unwrap().len(), 0);

            let released = farm
                .call("release_device", json!({ "lease_id": lease_id }))
                .await;
            assert_eq!(released["state"], "ended");
            assert_eq!(released["reason"], "released");

            let gone = farm
                .try_call(
                    "get_lease",
                    json!({ "lease_id": "fake-device/dispatch-0-00000000" }),
                )
                .await
                .unwrap_err();
            assert!(gone.contains("Unknown lease"), "{gone}");
            let not_a_lease = farm
                .try_call("release_device", json!({ "lease_id": "fake-device" }))
                .await
                .unwrap_err();
            assert!(not_a_lease.contains("Unknown lease"), "{not_a_lease}");
            // Ids that would name other Nomad endpoints never reach Nomad.
            for other_endpoint in [
                format!("{lease_id}/allocations"),
                "fake-device/allocations".to_owned(),
            ] {
                let error = farm
                    .try_call("get_lease", json!({ "lease_id": other_endpoint }))
                    .await
                    .unwrap_err();
                assert!(error.contains("Unknown lease"), "{other_endpoint}: {error}");
            }

            farm.stop().await;
        }

        #[tokio::test]
        #[ignore = "needs a nomad binary; see the module docs"]
        #[expect(
            clippy::significant_drop_tightening,
            reason = "the farm is consumed by `stop` at the end, never dropped early"
        )]
        async fn values_nomad_cannot_parse_stop_the_broker() {
            let mut farm = Farm::start(ClusterOptions::default(), BrokerOptions::default()).await;
            std::fs::write(farm.values_file("fake-device"), "lifetime = \n").unwrap();
            let nomad = farm.cluster.address();
            farm.restart_broker_at(&nomad).await;
            let mut broker = farm.broker.take().unwrap();
            let error = tokio::time::timeout(Duration::from_secs(30), broker.ready())
                .await
                .expect("a broken values file must not be retried forever")
                .unwrap_err()
                .to_string();
            assert!(error.contains("fake-device"), "{error}");
            let stopped = tokio::time::timeout(Duration::from_secs(10), broker.wait())
                .await
                .expect("the server must stop");
            assert_eq!(stopped.unwrap_err().to_string(), error);
            farm.stop().await;
        }

        #[tokio::test]
        #[ignore = "needs a nomad binary; see the module docs"]
        #[expect(
            clippy::significant_drop_tightening,
            reason = "the farm is consumed by `stop` at the end, never dropped early"
        )]
        async fn listens_and_answers_health_before_nomad_does() {
            let mut farm = Farm::start(ClusterOptions::default(), BrokerOptions::default()).await;
            // Nomad goes away: the broker restarts against a port nobody
            // listens on yet.
            let gap = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = gap.local_addr().unwrap().port();
            drop(gap);
            farm.restart_broker_at(&format!("http://127.0.0.1:{port}"))
                .await;
            let base = format!("http://{}", farm.addr());

            // Alive and listening, but not ready: health says so, agents
            // and the owner are told to come back.
            let health = farm
                .http
                .get(format!("{base}/healthz"))
                .send()
                .await
                .unwrap();
            assert_eq!(health.status().as_u16(), 200);
            let health: Value = health.json().await.unwrap();
            assert_eq!(health["state"], "starting", "{health:#}");
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                let health: Value = farm
                    .http
                    .get(format!("{base}/healthz"))
                    .send()
                    .await
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
                if health["nomad_reachable"] == false {
                    break;
                }
                assert!(Instant::now() < deadline, "{health:#}");
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            for (path, token) in [("/mcp", AGENT_TOKEN), ("/api/status", OWNER_TOKEN)] {
                let response = farm
                    .http
                    .post(format!("{base}{path}"))
                    .bearer_auth(token)
                    .json(&json!({}))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(response.status().as_u16(), 503, "{path}");
                assert!(response.headers().contains_key("retry-after"), "{path}");
                let body: Value = response.json().await.unwrap();
                let error = body["error"].as_str().unwrap();
                assert!(
                    error.contains("starting") && error.contains("Nomad is not reachable"),
                    "{path}: {error}"
                );
            }

            // Nomad answers on that port again: the broker registers its
            // templates on its next attempt and serves.
            let nomad = farm.cluster.address();
            let upstream = nomad.trim_start_matches("http://").to_owned();
            let proxy = tokio::net::TcpListener::bind(("127.0.0.1", port))
                .await
                .unwrap();
            let forward = tokio::spawn(async move {
                loop {
                    let Ok((mut client, _)) = proxy.accept().await else {
                        return;
                    };
                    let upstream = upstream.clone();
                    tokio::spawn(async move {
                        if let Ok(mut server) = tokio::net::TcpStream::connect(&upstream).await {
                            // A reset connection is harmless: the broker retries.
                            if let Err(error) =
                                tokio::io::copy_bidirectional(&mut client, &mut server).await
                            {
                                eprintln!("nomad proxy: {error}");
                            }
                        }
                    });
                }
            });
            tokio::time::timeout(
                Duration::from_secs(30),
                farm.broker.as_ref().unwrap().ready(),
            )
            .await
            .expect("the broker never became ready")
            .unwrap();
            let health: Value = farm
                .http
                .get(format!("{base}/healthz"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(health["state"], "ready", "{health:#}");
            farm.reconnect().await;
            let status = farm.call("farm_status", json!({})).await;
            // The fake device and every shipped template, each once.
            assert_eq!(
                status["device_types"].as_array().unwrap().len(),
                shipped_templates() + 1,
                "{status:#}"
            );
            farm.stop().await;
            forward.abort();
        }

        #[tokio::test]
        #[ignore = "needs a nomad binary; see the module docs"]
        #[expect(
            clippy::significant_drop_tightening,
            reason = "the farm is consumed by `stop` at the end, never dropped early"
        )]
        async fn tokens_are_separate() {
            let farm = Farm::start(ClusterOptions::default(), BrokerOptions::default()).await;
            let node = farm.node_name().await;
            let path = format!("/api/nodes/{node}/close");

            let (status, _) = farm.owner_as(AGENT_TOKEN, &path, json!({})).await;
            assert_eq!(status, 403, "the agent token must not control nodes");
            let (status, _) = farm.owner_as("wrong-token", &path, json!({})).await;
            assert_eq!(status, 401);

            let no_token = farm
                .http
                .post(format!("http://{}/mcp", farm.addr()))
                .json(&json!({}))
                .send()
                .await
                .unwrap();
            assert_eq!(no_token.status().as_u16(), 401);

            let health = farm
                .http
                .get(format!("http://{}/healthz", farm.addr()))
                .send()
                .await
                .unwrap();
            assert_eq!(health.status().as_u16(), 200);
            let page = farm
                .http
                .get(format!("http://{}/dashboard", farm.addr()))
                .send()
                .await
                .unwrap();
            assert_eq!(page.status().as_u16(), 200);
            assert!(page.headers().contains_key("content-security-policy"));
            let html = page.text().await.unwrap();
            assert!(html.contains("/api/leases"));
            assert!(!html.contains(OWNER_TOKEN));
            let metrics = format!("http://{}/api/metrics", farm.addr());
            let denied = farm
                .http
                .get(&metrics)
                .bearer_auth(AGENT_TOKEN)
                .send()
                .await
                .unwrap();
            assert_eq!(denied.status().as_u16(), 403);
            let samples: Value = farm
                .http
                .get(metrics)
                .bearer_auth(OWNER_TOKEN)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert!(samples[&node]["uptime"].is_number());
            assert!(samples[&node]["cpu_percent"].is_number());
            farm.stop().await;
        }

        #[tokio::test]
        #[ignore = "needs a nomad binary; see the module docs"]
        #[expect(
            clippy::significant_drop_tightening,
            reason = "the farm is consumed by `stop` at the end, never dropped early"
        )]
        async fn exec_readiness_check() {
            let farm = Farm::start(
                ClusterOptions::default(),
                BrokerOptions {
                    fake_vars: "ready_check = \"exec\"\nboot_delay = \"3s\"".to_owned(),
                    ..BrokerOptions::default()
                },
            )
            .await;
            let lease_id = farm.lease(json!({ "device": "fake" })).await;
            let ready = farm.wait_ready(&lease_id).await;
            assert!(answers(&ready["endpoints"][0]));
            farm.stop().await;
        }

        #[tokio::test]
        #[ignore = "needs a nomad binary; see the module docs"]
        #[expect(
            clippy::significant_drop_tightening,
            reason = "the farm is consumed by `stop` at the end, never dropped early"
        )]
        async fn queue_when_full() {
            // Room for one 200 MiB device.
            let farm = Farm::start(
                ClusterOptions {
                    memory_mb: 300,
                    ..ClusterOptions::default()
                },
                BrokerOptions {
                    queue_wait_default: "3s",
                    ..BrokerOptions::default()
                },
            )
            .await;

            let first = farm
                .lease(json!({ "device": "fake", "holder": "first" }))
                .await;
            farm.wait_ready(&first).await;

            let second = farm
                .lease(json!({ "device": "fake", "holder": "second", "max_wait_minutes": 5 }))
                .await;
            let queued = farm
                .wait_for(&second, Duration::from_secs(30), |lease| {
                    lease["reason"] == "no_capacity"
                })
                .await;
            assert_eq!(queued["state"], "queued");
            assert!(
                queued["message"].as_str().unwrap().contains("memory"),
                "{queued:#}"
            );

            // A third lease with the short default wait gives up by itself.
            let third = farm
                .lease(json!({ "device": "fake", "holder": "third" }))
                .await;
            let gave_up = farm
                .wait_for(&third, Duration::from_secs(30), |lease| {
                    lease["state"] == "ended"
                })
                .await;
            assert_eq!(gave_up["reason"], "queue_timeout", "{gave_up:#}");

            // Releasing the first lease makes room for the second.
            farm.call("release_device", json!({ "lease_id": first }))
                .await;
            let ready = farm.wait_ready(&second).await;
            assert!(answers(&ready["endpoints"][0]));

            // `farm_status` reports the last reconcile pass; give it one more.
            tokio::time::sleep(Duration::from_secs(1)).await;
            let status = farm.call("farm_status", json!({})).await;
            assert_eq!(status["leases"]["ready"], 1, "{status:#}");
            farm.stop().await;
        }

        #[tokio::test]
        #[ignore = "needs a nomad binary; see the module docs"]
        #[expect(
            clippy::significant_drop_tightening,
            reason = "the farm is consumed by `stop` at the end, never dropped early"
        )]
        async fn lease_expires() {
            let farm = Farm::start(
                ClusterOptions::default(),
                BrokerOptions {
                    lease_default: "3s",
                    ..BrokerOptions::default()
                },
            )
            .await;
            let lease_id = farm.lease(json!({ "device": "fake" })).await;
            let ready = farm.wait_ready(&lease_id).await;
            let endpoint = ready["endpoints"][0].clone();

            let ended = farm
                .wait_for(&lease_id, Duration::from_secs(30), |lease| {
                    lease["state"] == "ended"
                })
                .await;
            assert_eq!(ended["reason"], "expired", "{ended:#}");

            let renew = farm
                .try_call("renew_lease", json!({ "lease_id": lease_id }))
                .await
                .unwrap_err();
            assert!(renew.contains("ended"), "{renew}");

            // The device itself is gone shortly after.
            let deadline = Instant::now() + Duration::from_secs(20);
            while answers(&endpoint) {
                assert!(Instant::now() < deadline, "the device kept running");
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            farm.stop().await;
        }

        #[tokio::test]
        #[ignore = "needs a nomad binary; see the module docs"]
        #[expect(
            clippy::significant_drop_tightening,
            reason = "the farm is consumed by `stop` at the end, never dropped early"
        )]
        async fn lost_node_ends_lease() {
            let mut farm = Farm::start(
                ClusterOptions {
                    lossy_client: true,
                    ..ClusterOptions::default()
                },
                BrokerOptions {
                    fake_vars: "node_class = \"lossy\"".to_owned(),
                    ..BrokerOptions::default()
                },
            )
            .await;
            let lease_id = farm.lease(json!({ "device": "fake" })).await;
            let ready = farm.wait_ready(&lease_id).await;
            assert_eq!(ready["node"], "lossy");

            farm.cluster.kill_lossy_client();
            let lost = farm
                .wait_for(&lease_id, Duration::from_mins(1), |lease| {
                    lease["state"] == "ended"
                })
                .await;
            assert_eq!(lost["reason"], "lost", "{lost:#}");
            assert!(lost["message"].as_str().unwrap().contains("lossy"));

            // The lease stays lost: nothing is moved to another node.
            tokio::time::sleep(Duration::from_secs(2)).await;
            let later = farm
                .call("get_lease", json!({ "lease_id": lease_id }))
                .await;
            assert_eq!(later["reason"], "lost");

            // A new lease for that node waits, saying the node is down.
            let next = farm.lease(json!({ "device": "fake" })).await;
            let waiting = farm
                .wait_for(&next, Duration::from_secs(30), |lease| {
                    lease["reason"] == "node_down"
                })
                .await;
            assert!(
                waiting["message"].as_str().unwrap().contains("lossy"),
                "{waiting:#}"
            );
            // It stays so: Nomad keeps the down node's driver record, and a
            // stale one never turns this into "no matching node".
            tokio::time::sleep(Duration::from_secs(10)).await;
            let still = farm.call("get_lease", json!({ "lease_id": next })).await;
            assert_eq!(still["reason"], "node_down", "{still:#}");

            let status = farm.call("farm_status", json!({})).await;
            let lossy = status["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|node| node["name"] == "lossy")
                .unwrap();
            assert_eq!(lossy["up"], false, "{status:#}");

            // The node comes back: the lease stays lost and its device, left
            // running on the node, is stopped.
            farm.cluster.restart_lossy_client();
            let endpoint = ready["endpoints"][0].clone();
            let deadline = Instant::now() + Duration::from_mins(1);
            while answers(&endpoint) {
                assert!(
                    Instant::now() < deadline,
                    "the device outlived its lease after the node came back"
                );
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            let after = farm
                .call("get_lease", json!({ "lease_id": lease_id }))
                .await;
            assert_eq!(after["reason"], "lost", "{after:#}");
            farm.stop().await;
        }

        #[tokio::test]
        #[ignore = "needs a nomad binary; see the module docs"]
        #[expect(
            clippy::significant_drop_tightening,
            reason = "the farm is consumed by `stop` at the end, never dropped early"
        )]
        async fn closed_node_holds_leases_until_opened() {
            let farm = Farm::start(ClusterOptions::default(), BrokerOptions::default()).await;
            let node = farm.node_name().await;

            // A running lease on a node the owner closes ends after the grace.
            let running = farm.lease(json!({ "device": "fake" })).await;
            farm.wait_ready(&running).await;

            let (status, body) = farm
                .owner(
                    &format!("/api/nodes/{node}/close"),
                    json!({ "for": "1h", "reason": "maintenance" }),
                )
                .await;
            assert_eq!(status, 200, "{body:#}");
            let closed = &body["nodes"][0];
            assert_eq!(closed["open"], false);
            assert_eq!(closed["control"], "manual");
            assert!(closed["next_change_at"].is_string());

            let ended = farm
                .wait_for(&running, Duration::from_secs(30), |lease| {
                    lease["state"] == "ended"
                })
                .await;
            assert_eq!(ended["reason"], "node_closed", "{ended:#}");

            // New leases wait and say why and until when.
            let waiting = farm.lease(json!({ "device": "fake" })).await;
            let queued = farm
                .wait_for(&waiting, Duration::from_secs(30), |lease| {
                    lease["reason"] == "node_closed"
                })
                .await;
            assert!(queued["next_open_at"].is_string(), "{queued:#}");
            assert!(queued["message"].as_str().unwrap().contains("maintenance"));

            let agent_view = farm.call("farm_status", json!({})).await;
            assert!(
                agent_view["nodes"][0]["closed_reason"]
                    .as_str()
                    .unwrap()
                    .contains("maintenance")
            );

            let (status, body) = farm
                .owner(&format!("/api/nodes/{node}/open"), json!({}))
                .await;
            assert_eq!(status, 200, "{body:#}");
            farm.wait_ready(&waiting).await;
            farm.stop().await;
        }

        #[tokio::test]
        #[ignore = "needs a nomad binary; see the module docs"]
        #[expect(
            clippy::significant_drop_tightening,
            reason = "the farm is consumed by `stop` at the end, never dropped early"
        )]
        async fn leases_of_unknown_templates_are_stopped() {
            let farm = Farm::start(ClusterOptions::default(), BrokerOptions::default()).await;
            let stray = farm.dispatch_stray().await;
            let deadline = Instant::now() + Duration::from_secs(30);
            while !farm.job_stopped(&stray).await {
                assert!(Instant::now() < deadline, "the broker left {stray} running");
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            let leases = farm
                .call("list_leases", json!({ "include_ended": true }))
                .await;
            assert_eq!(leases.as_array().unwrap().len(), 0, "{leases:#}");
            farm.stop().await;
        }

        #[tokio::test]
        #[ignore = "needs a nomad binary; see the module docs"]
        #[expect(
            clippy::significant_drop_tightening,
            reason = "the farm is consumed by `stop` at the end, never dropped early"
        )]
        async fn rebuilt_node_is_listed_once() {
            let mut farm = Farm::start(
                ClusterOptions {
                    lossy_client: true,
                    ..ClusterOptions::default()
                },
                BrokerOptions::default(),
            )
            .await;
            farm.cluster.kill_lossy_client();
            farm.cluster.replace_lossy_client();

            // Wait until Nomad lists the old entry as down next to the new one,
            // and the broker has seen that.
            let deadline = Instant::now() + Duration::from_mins(1);
            loop {
                let nodes: Value = farm
                    .http
                    .get(format!("{}/v1/nodes", farm.cluster.address()))
                    .send()
                    .await
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
                let statuses: Vec<&str> = nodes
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|node| node["Name"] == "lossy")
                    .map(|node| node["Status"].as_str().unwrap())
                    .collect();
                if statuses.contains(&"down") && statuses.contains(&"ready") {
                    break;
                }
                assert!(Instant::now() < deadline, "{statuses:?}");
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;

            let status = farm.call("farm_status", json!({})).await;
            let lossy: Vec<&Value> = status["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|node| node["name"] == "lossy")
                .collect();
            assert_eq!(lossy.len(), 1, "{status:#}");
            assert_eq!(lossy[0]["up"], true, "{status:#}");
            farm.stop().await;
        }
    }

    /// Node schedules: windows a few seconds long, built around the current
    /// time, so every transition happens within the test.
    mod schedule {
        use std::time::Duration;

        use farm_cli::{ClientError, OpenUntil, Pause};
        use jiff::tz::TimeZone;
        use jiff::{SignedDuration, Timestamp};
        use serde_json::{Value, json};

        use super::support::{AGENT_TOKEN, BrokerOptions, ClusterOptions, Farm, OWNER_TOKEN};

        const DAY: SignedDuration = SignedDuration::from_hours(24);

        fn secs(n: i64) -> SignedDuration {
            SignedDuration::from_secs(n)
        }

        /// `now + offset`, cut to a whole second as the schedule file has it.
        fn from_now(offset: SignedDuration) -> Timestamp {
            let at = Timestamp::now() + offset;
            Timestamp::from_second(at.as_second()).unwrap()
        }

        fn ts(value: &Value) -> Timestamp {
            value
                .as_str()
                .unwrap_or_else(|| panic!("not a time: {value}"))
                .parse()
                .unwrap()
        }

        /// A schedule with one daily window for the dev node, in UTC.
        fn schedule(margin: &str, grace: &str, from: Timestamp, to: Timestamp) -> String {
            let clock = |at: Timestamp| {
                at.to_zoned_datetime(TimeZone::UTC)
                    .strftime("%H:%M:%S")
                    .to_string()
            };
            format!(
                "timezone: UTC\nclose_margin: {margin}\ngrace: {grace}\nnodes:\n  \"{{node}}\":\n    windows:\n      - {{ days: mon-sun, from: \"{}\", to: \"{}\" }}\n",
                clock(from),
                clock(to),
            )
        }

        async fn start_farm(schedule: String) -> (Farm, String) {
            let farm = Farm::start(
                ClusterOptions::default(),
                BrokerOptions {
                    schedule: Some(schedule),
                    ..BrokerOptions::default()
                },
            )
            .await;
            let node = farm.cluster.dev_node_name();
            (farm, node)
        }

        async fn sleep_until(at: Timestamp) {
            let left = at.duration_since(Timestamp::now());
            if let Ok(left) = Duration::try_from(left) {
                tokio::time::sleep(left).await;
            }
        }

        #[tokio::test]
        #[ignore = "needs a nomad binary; see the module docs"]
        async fn window_opens_closes_early_and_ends_leases_after_grace() {
            let start = from_now(secs(30));
            let end = start + secs(50);
            let (farm, node) = start_farm(schedule("20s", "10s", start, end)).await;

            // Before the window: closed by the schedule, opening at its start.
            let before = farm.node(&node).await;
            assert!(Timestamp::now() < start, "the farm took too long to start");
            assert_eq!(before["state"], "closed", "{before:#}");
            assert_eq!(before["control"], "schedule");
            assert_eq!(ts(&before["opens_at"]), start);
            assert_eq!(ts(&before["next_change_at"]), start);

            // A lease waits and names the opening.
            let first = farm
                .lease(json!({ "device": "fake", "holder": "first" }))
                .await;
            let queued = farm
                .wait_for(&first, Duration::from_secs(20), |lease| {
                    lease["reason"] == "node_closed"
                })
                .await;
            assert_eq!(queued["state"], "queued");
            assert_eq!(ts(&queued["next_open_at"]), start, "{queued:#}");

            // The window opens: the node takes the lease.
            farm.wait_ready(&first).await;
            assert!(Timestamp::now() >= start);
            let open = farm.node(&node).await;
            assert_eq!(open["state"], "open", "{open:#}");
            assert_eq!(ts(&open["closes_at"]), end);
            assert_eq!(ts(&open["next_change_at"]), end - secs(20));

            // Less than the margin left: no new leases, running ones go on.
            let closing = farm
                .wait_node(&node, Duration::from_mins(1), |node| {
                    node["state"] == "closing"
                })
                .await;
            assert!(Timestamp::now() >= end - secs(20));
            assert_eq!(ts(&closing["next_change_at"]), end, "{closing:#}");
            assert_eq!(ts(&closing["opens_at"]), start + DAY);
            let second = farm
                .lease(json!({ "device": "fake", "holder": "second" }))
                .await;
            let waiting = farm
                .wait_for(&second, Duration::from_secs(10), |lease| {
                    lease["reason"] == "node_closed"
                })
                .await;
            assert_eq!(waiting["state"], "queued", "{waiting:#}");
            assert_eq!(ts(&waiting["next_open_at"]), start + DAY);
            let running = farm.call("get_lease", json!({ "lease_id": first })).await;
            assert_eq!(running["state"], "ready", "{running:#}");
            assert!(running["reason"].is_null(), "{running:#}");

            // The window ends: the lease learns why and until when it runs.
            let ending = farm
                .wait_for(&first, Duration::from_mins(1), |lease| {
                    lease["reason"] == "node_closed"
                })
                .await;
            assert_eq!(ending["state"], "ready", "{ending:#}");
            assert_eq!(ts(&ending["ends_at"]), end + secs(10));
            assert_eq!(ts(&ending["next_open_at"]), start + DAY);
            let message = ending["message"].as_str().unwrap();
            assert!(message.contains("closed by its schedule"), "{message}");

            // After the grace the broker stops it.
            let ended = farm
                .wait_for(&first, Duration::from_secs(30), |lease| {
                    lease["state"] == "ended"
                })
                .await;
            assert!(Timestamp::now() >= end + secs(9), "ended before the grace");
            assert_eq!(ended["reason"], "node_closed", "{ended:#}");
            assert_eq!(ts(&ended["next_open_at"]), start + DAY);
            let message = ended["message"].as_str().unwrap();
            assert!(
                message.contains("closed by its schedule") && message.contains("reopens"),
                "{message}"
            );
            farm.stop().await;
        }

        #[tokio::test]
        #[ignore = "needs a nomad binary; see the module docs"]
        async fn manual_open_beats_a_closed_schedule_and_lapses() {
            // The window is hours away: the schedule keeps the node closed.
            let window = from_now(SignedDuration::from_hours(6));
            let (farm, node) = start_farm(schedule(
                "5s",
                "5s",
                window,
                window + SignedDuration::from_hours(1),
            ))
            .await;
            assert_eq!(farm.node(&node).await["state"], "closed");

            // The agent token cannot run the owner's commands.
            let agent = farm.farm_cli(AGENT_TOKEN);
            let refused = [
                agent.open(&node, &OpenUntil::For("1m".to_owned())).await,
                agent
                    .pause(
                        &node,
                        &Pause {
                            for_: Some("1m".to_owned()),
                            ..Pause::default()
                        },
                    )
                    .await,
                agent.resume(&node).await,
                agent.status().await,
            ];
            for result in refused {
                assert!(
                    matches!(result, Err(ClientError::Forbidden(_))),
                    "{result:?}"
                );
            }
            assert_eq!(farm.node(&node).await["state"], "closed");

            // With a schedule, opening needs an end.
            let (status, body) = farm
                .owner(&format!("/api/nodes/{node}/open"), json!({}))
                .await;
            assert_eq!(status, 400, "{body:#}");

            let owner = farm.farm_cli(OWNER_TOKEN);
            let until = from_now(secs(25));
            let reply = owner.open(&node, &OpenUntil::Until(until)).await.unwrap();
            let opened = reply["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|n| n["name"] == node)
                .unwrap()
                .clone();
            assert_eq!(opened["state"], "open", "{opened:#}");
            assert_eq!(opened["control"], "manual");
            assert_eq!(ts(&opened["closes_at"]), until);

            let lease = farm.lease(json!({ "device": "fake" })).await;
            farm.wait_ready(&lease).await;
            let closing = farm
                .wait_node(&node, Duration::from_secs(30), |n| n["state"] == "closing")
                .await;
            assert_eq!(closing["control"], "manual", "{closing:#}");

            // The opening lapses: back to the schedule, and the lease ends
            // after the grace counted from the opening's end.
            let ended = farm
                .wait_for(&lease, Duration::from_secs(40), |l| l["state"] == "ended")
                .await;
            assert!(
                Timestamp::now() >= until + secs(4),
                "ended before the grace"
            );
            assert_eq!(ended["reason"], "node_closed", "{ended:#}");
            let back = farm.node(&node).await;
            assert_eq!(back["state"], "closed", "{back:#}");
            assert_eq!(back["control"], "schedule");
            assert_eq!(ts(&back["opens_at"]), window);

            // Resuming the schedule early ends the opening now: the lease on
            // the node gets the grace from that moment.
            owner
                .open(&node, &OpenUntil::For("10m".to_owned()))
                .await
                .unwrap();
            let lease = farm.lease(json!({ "device": "fake" })).await;
            farm.wait_ready(&lease).await;
            let resumed_at = Timestamp::now();
            let reply = owner.resume(&node).await.unwrap();
            let resumed = reply["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|n| n["name"] == node)
                .unwrap()
                .clone();
            assert_eq!(resumed["state"], "closed", "{resumed:#}");
            assert_eq!(resumed["control"], "schedule");
            let closing = farm.call("get_lease", json!({ "lease_id": lease })).await;
            assert_eq!(closing["state"], "ready", "{closing:#}");
            assert_eq!(closing["reason"], "node_closed");
            assert!(
                ts(&closing["ends_at"]) >= resumed_at + secs(4),
                "{closing:#}"
            );
            let ended = farm
                .wait_for(&lease, Duration::from_secs(30), |l| l["state"] == "ended")
                .await;
            assert_eq!(ended["reason"], "node_closed", "{ended:#}");
            farm.stop().await;
        }

        #[tokio::test]
        #[ignore = "needs a nomad binary; see the module docs"]
        async fn a_pause_over_an_opening_keeps_its_grace() {
            // The window is hours away; the owner opens the node and a
            // device starts there.
            let window = from_now(SignedDuration::from_hours(6));
            let (farm, node) = start_farm(schedule(
                "5s",
                "5s",
                window,
                window + SignedDuration::from_hours(1),
            ))
            .await;
            let owner = farm.farm_cli(OWNER_TOKEN);
            let until = from_now(secs(40));
            owner.open(&node, &OpenUntil::Until(until)).await.unwrap();
            let lease = farm.lease(json!({ "device": "fake" })).await;
            farm.wait_ready(&lease).await;

            // A short pause that keeps leases: the device keeps the
            // opening's grace instead of the long-past window's.
            owner
                .pause(
                    &node,
                    &Pause {
                        for_: Some("5s".to_owned()),
                        keep_leases: true,
                        ..Pause::default()
                    },
                )
                .await
                .unwrap();
            let paused = farm.node(&node).await;
            assert_eq!(paused["state"], "closed", "{paused:#}");
            assert_eq!(ts(&paused["leases_end_at"]), until + secs(5), "{paused:#}");
            tokio::time::sleep(Duration::from_secs(2)).await;
            let kept = farm.call("get_lease", json!({ "lease_id": lease })).await;
            assert_eq!(kept["state"], "ready", "{kept:#}");

            // The pause lapses: the opening holds again until its end.
            let reopened = farm
                .wait_node(&node, Duration::from_secs(20), |n| n["state"] == "open")
                .await;
            assert_eq!(reopened["control"], "manual", "{reopened:#}");
            assert_eq!(ts(&reopened["closes_at"]), until, "{reopened:#}");

            // Resuming ends the opening now: the grace counts from here.
            let resumed_at = Timestamp::now();
            owner.resume(&node).await.unwrap();
            let ended = farm
                .wait_for(&lease, Duration::from_secs(30), |l| l["state"] == "ended")
                .await;
            assert!(
                Timestamp::now() >= resumed_at + secs(4),
                "ended before the grace"
            );
            assert_eq!(ended["reason"], "node_closed", "{ended:#}");
            farm.stop().await;
        }

        #[tokio::test]
        #[ignore = "needs a nomad binary; see the module docs"]
        async fn pause_beats_an_open_window_and_lapses() {
            let hour = SignedDuration::from_hours(1);
            let (farm, node) =
                start_farm(schedule("5s", "5s", from_now(-hour), from_now(hour))).await;
            let running = farm.lease(json!({ "device": "fake" })).await;
            farm.wait_ready(&running).await;

            let owner = farm.farm_cli(OWNER_TOKEN);
            let until = from_now(secs(15));
            owner
                .pause(
                    &node,
                    &Pause {
                        until: Some(until),
                        reason: Some("maintenance".to_owned()),
                        grace: Some("2s".to_owned()),
                        ..Pause::default()
                    },
                )
                .await
                .unwrap();
            let paused = farm.node(&node).await;
            assert_eq!(paused["state"], "closed", "{paused:#}");
            assert_eq!(paused["control"], "manual");
            assert_eq!(ts(&paused["opens_at"]), until);

            let ended = farm
                .wait_for(&running, Duration::from_secs(20), |l| l["state"] == "ended")
                .await;
            assert_eq!(ended["reason"], "node_closed", "{ended:#}");
            assert!(ended["message"].as_str().unwrap().contains("maintenance"));

            // A new lease waits for the pause to end, then starts.
            let waiting = farm.lease(json!({ "device": "fake" })).await;
            let queued = farm
                .wait_for(&waiting, Duration::from_secs(10), |l| {
                    l["reason"] == "node_closed"
                })
                .await;
            assert_eq!(ts(&queued["next_open_at"]), until, "{queued:#}");
            farm.wait_ready(&waiting).await;
            assert!(Timestamp::now() >= until);
            let back = farm.node(&node).await;
            assert_eq!(back["control"], "schedule", "{back:#}");
            assert_eq!(back["state"], "open");
            farm.stop().await;
        }

        #[tokio::test]
        #[ignore = "needs a nomad binary; see the module docs"]
        async fn restarts_keep_leases_overrides_and_deadlines() {
            let end = from_now(secs(45));
            let (mut farm, node) =
                start_farm(schedule("5s", "20s", from_now(-secs(120)), end)).await;
            let first = farm.lease(json!({ "device": "fake" })).await;
            let ready = farm.wait_ready(&first).await;

            // Mid-window: the lease and its term survive a restart.
            farm.restart_broker().await;
            let after = farm.call("get_lease", json!({ "lease_id": first })).await;
            assert_eq!(after["state"], "ready", "{after:#}");
            assert_eq!(after["expires_at"], ready["expires_at"]);
            assert_eq!(farm.node(&node).await["control"], "schedule");

            // Mid-grace: the deadline stays where the window's end put it.
            farm.wait_for(&first, Duration::from_mins(1), |l| {
                l["reason"] == "node_closed"
            })
            .await;
            sleep_until(end + secs(5)).await;
            farm.restart_broker().await;
            let after = farm.call("get_lease", json!({ "lease_id": first })).await;
            assert_eq!(
                after["state"], "ready",
                "a restart must not cut the grace: {after:#}"
            );
            assert_eq!(ts(&after["ends_at"]), end + secs(20));
            farm.wait_for(&first, Duration::from_secs(40), |l| l["state"] == "ended")
                .await;
            assert!(Timestamp::now() >= end + secs(19), "ended before the grace");

            // A manual opening survives a restart, and so does the grace
            // after it lapses.
            let until = from_now(secs(25));
            farm.farm_cli(OWNER_TOKEN)
                .open(&node, &OpenUntil::Until(until))
                .await
                .unwrap();
            let second = farm.lease(json!({ "device": "fake" })).await;
            farm.wait_ready(&second).await;
            farm.restart_broker().await;
            let opened = farm.node(&node).await;
            assert_eq!(opened["control"], "manual", "{opened:#}");
            assert_eq!(ts(&opened["closes_at"]), until);

            sleep_until(until + secs(5)).await;
            farm.restart_broker().await;
            let after = farm.call("get_lease", json!({ "lease_id": second })).await;
            assert_eq!(
                after["state"], "ready",
                "a restart must not cut the grace: {after:#}"
            );
            assert_eq!(ts(&after["ends_at"]), until + secs(20));
            let ended = farm
                .wait_for(&second, Duration::from_secs(40), |l| l["state"] == "ended")
                .await;
            assert!(
                Timestamp::now() >= until + secs(19),
                "ended before the grace"
            );
            assert_eq!(ended["reason"], "node_closed");
            farm.stop().await;
        }

        #[tokio::test]
        #[ignore = "needs a nomad binary; see the module docs"]
        #[expect(
            clippy::significant_drop_tightening,
            reason = "the farm is consumed by `stop` at the end, never dropped early"
        )]
        async fn turning_the_schedule_on_gives_running_leases_the_grace() {
            // A farm without a schedule, with a device running.
            let mut farm = Farm::start(ClusterOptions::default(), BrokerOptions::default()).await;
            let node = farm.node_name().await;
            let lease = farm.lease(json!({ "device": "fake" })).await;
            farm.wait_ready(&lease).await;

            // The new schedule file misspells the node: the real node is left
            // out, so it is closed, and the name in the file matches nothing.
            let restarted = Timestamp::now();
            farm.restart_broker_with_schedule(&format!(
                "timezone: UTC\nclose_margin: 0s\ngrace: 20s\nnodes:\n  {node}-typo:\n    windows:\n      - {{ days: mon-sun, from: \"00:00\", to: \"24:00\" }}\n",
            ))
            .await;
            let after = farm.call("get_lease", json!({ "lease_id": lease })).await;
            assert_eq!(after["state"], "ready", "not stopped at once: {after:#}");
            assert_eq!(after["reason"], "node_closed", "{after:#}");
            let ends_at = ts(&after["ends_at"]);
            assert!(
                ends_at >= restarted + secs(20) && ends_at <= Timestamp::now() + secs(20),
                "the grace counts from the broker's start: {after:#}"
            );

            let status = farm.call("farm_status", json!({})).await;
            let warnings = status["warnings"].to_string();
            assert!(
                warnings.contains(&format!("{node}-typo")) && warnings.contains("does not know"),
                "{status:#}"
            );
            assert!(
                warnings.contains(&format!("node \\\"{node}\\\" is not in the schedule file")),
                "{status:#}"
            );
            let table = farm_cli::render_nodes(
                &farm.farm_cli(OWNER_TOKEN).status().await.unwrap(),
                None,
                Timestamp::now(),
                &TimeZone::UTC,
            );
            assert!(
                table.contains("warning: the schedule file names node"),
                "{table}"
            );

            let ended = farm
                .wait_for(&lease, Duration::from_mins(1), |l| l["state"] == "ended")
                .await;
            assert!(
                Timestamp::now() >= restarted + secs(19),
                "ended before the grace"
            );
            assert_eq!(ended["reason"], "node_closed", "{ended:#}");
            farm.stop().await;
        }
    }
}
