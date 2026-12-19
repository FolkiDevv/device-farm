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
        }

        impl Default for BrokerOptions {
            fn default() -> Self {
                Self {
                    lease_default: "30m",
                    queue_wait_default: "15m",
                    fake_vars: String::new(),
                }
            }
        }

        /// The broker under test plus an MCP client logged in as an agent.
        pub(super) struct Farm {
            pub(crate) cluster: Cluster,
            pub(crate) broker: Option<RunningBroker>,
            pub(crate) mcp: RunningService<RoleClient, ()>,
            pub(crate) http: reqwest::Client,
            _templates: Scratch,
        }

        impl Farm {
            pub(crate) async fn start(cluster: ClusterOptions, broker: BrokerOptions) -> Self {
                let cluster = Cluster::start(&cluster);
                let templates = Scratch::new("templates");
                let jobs = templates.path().join("jobs");
                let vars = templates.path().join("vars");
                std::fs::create_dir_all(&jobs).unwrap();
                std::fs::create_dir_all(&vars).unwrap();
                for (from, to) in [
                    ("jobs/android.nomad.hcl", "android.nomad.hcl"),
                    (
                        "jobs/testing/fake-device.nomad.hcl",
                        "fake-device.nomad.hcl",
                    ),
                ] {
                    std::fs::copy(repo_root().join(from), jobs.join(to)).unwrap();
                }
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

                let env = [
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
                let config = Config::from_lookup(|key| {
                    env.iter()
                        .find(|(name, _)| *name == key)
                        .map(|(_, value)| value.clone())
                })
                .unwrap();
                let running = farm_broker::start(config).await.unwrap();
                let addr = running.local_addr();

                let transport = StreamableHttpClientTransport::from_config(
                    StreamableHttpClientTransportConfig::with_uri(format!("http://{addr}/mcp"))
                        .auth_header(AGENT_TOKEN),
                );
                let mcp = ().serve(transport).await.unwrap();
                Self {
                    cluster,
                    broker: Some(running),
                    mcp,
                    http: reqwest::Client::new(),
                    _templates: templates,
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
                    .unwrap();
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
        use std::time::Duration;

        use serde_json::json;

        use super::support::{AGENT_TOKEN, BrokerOptions, ClusterOptions, Farm, answers};

        #[tokio::test]
        #[ignore = "needs a nomad binary; see the module docs"]
        #[expect(
            clippy::significant_drop_tightening,
            reason = "the farm is consumed by `stop` at the end, never dropped early"
        )]
        async fn lease_cycle_over_mcp() {
            let farm = Farm::start(ClusterOptions::default(), BrokerOptions::default()).await;

            let status = farm.call("farm_status", json!({})).await;
            let devices: Vec<&str> = status["device_types"]
                .as_array()
                .unwrap()
                .iter()
                .map(|d| d["device"].as_str().unwrap())
                .collect();
            assert!(
                devices.contains(&"fake") && devices.contains(&"android"),
                "{status:#}"
            );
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
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            while answers(&endpoint) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the device kept running"
                );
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
            let deadline = std::time::Instant::now() + Duration::from_mins(1);
            while answers(&endpoint) {
                assert!(
                    std::time::Instant::now() < deadline,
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
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            while !farm.job_stopped(&stray).await {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the broker left {stray} running"
                );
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
            let deadline = std::time::Instant::now() + Duration::from_mins(1);
            loop {
                let nodes: serde_json::Value = farm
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
                assert!(std::time::Instant::now() < deadline, "{statuses:?}");
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;

            let status = farm.call("farm_status", json!({})).await;
            let lossy: Vec<&serde_json::Value> = status["nodes"]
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
}
