//! Owner-only, on-demand telemetry. Never wait for samples in a scheduling pass.
use std::time::Duration;

use futures_util::{StreamExt as _, stream};
use serde_json::{Value, json};

use super::nodes::NodeView;
use super::nomad::Nomad;

const TIMEOUT: Duration = Duration::from_secs(2);

pub(super) async fn collect(nomad: &Nomad, nodes: Vec<NodeView>) -> Value {
    let mut samples = json!({});
    let hosts = async {
        let requests = nodes.into_iter().filter(|n| n.up).map(|node| async move {
            let id = &node.details.as_ref()?.id;
            if id.is_empty() {
                return None;
            }

            let stats = tokio::time::timeout(TIMEOUT, nomad.stats(id))
                .await
                .ok()?
                .ok()?;
            Some((node.name, host(&stats)))
        });
        let mut pending = stream::iter(requests).buffer_unordered(8);
        while let Some(result) = pending.next().await {
            if let Some((name, sample)) = result {
                samples[name] = sample;
            }
        }
    };
    if tokio::time::timeout(Duration::from_secs(4), hosts)
        .await
        .is_err()
    {
        tracing::debug!("returning partial node metrics after timeout");
    }
    samples
}

fn host(stats: &Value) -> Value {
    let mut count = 0_u32;
    let mut sum = 0.0;
    for core in stats["CPU"].as_array().into_iter().flatten() {
        if let Some(load) = core["TotalPercent"]
            .as_f64()
            .or_else(|| core["Total"].as_f64())
        {
            sum += load;
            count += 1;
        }
    }
    json!({
        "cpu_percent": (count > 0).then(|| sum / f64::from(count)),
        "cores": count,
        "ram_available": stats["Memory"]["Available"].as_u64(),
        "ram_total": stats["Memory"]["Total"].as_u64(),
        "disk_available": stats["AllocDirStats"]["Available"].as_u64(),
        "disk_total": stats["AllocDirStats"]["Size"].as_u64(),
        "uptime": stats["Uptime"].as_u64(),
        "gpus": gpus(stats),
    })
}

// Only forward measurements, never device identifiers or arbitrary plugin metadata.
fn gpus(stats: &Value) -> Vec<Value> {
    let mut result = Vec::new();
    for group in stats["DeviceStats"].as_array().into_iter().flatten() {
        let Some(instances) = group["InstanceStats"].as_object() else {
            continue;
        };
        for device in instances.values() {
            let attrs = &device["Stats"]["Attributes"];
            let utilization = &attrs["GPU utilization"];
            let memory = &attrs["Memory state"];
            let load = utilization["IntNumeratorVal"]
                .as_u64()
                .filter(|_| utilization["Unit"] == "%");
            let used = memory["IntNumeratorVal"]
                .as_u64()
                .filter(|_| memory["Unit"] == "MiB");
            if load.is_some() || used.is_some() {
                result.push(json!({"percent":load,"used_mib":used,
                    "total_mib":used.and_then(|_| memory["IntDenominatorVal"].as_u64())}));
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_missing_samples_distinct_from_zero() {
        let stats = json!({"CPU":[{"Total":0},{"Total":40}],"AllocDirStats":{"Available":0},"Uptime":50,
        "DeviceStats":[{"InstanceStats":{"id":{"Stats":{"Attributes":{
            "GPU utilization":{"Unit":"%","IntNumeratorVal":0},
            "Memory state":{"Unit":"MiB","IntNumeratorVal":10,"IntDenominatorVal":50}
        }}}}}]});
        let sample = host(&stats);
        assert_eq!(sample["cpu_percent"], 20.0);
        assert_eq!(sample["disk_available"], 0);
        assert_eq!(
            sample["gpus"],
            json!([{"percent":0,"used_mib":10,"total_mib":50}])
        );
        assert!(sample["ram_total"].is_null());
        assert!(host(&Value::Null)["cpu_percent"].is_null());
    }
}
