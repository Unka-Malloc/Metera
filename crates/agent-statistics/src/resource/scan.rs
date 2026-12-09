//! Schema-v1 resource report. Discovery is a caller capability, not an OS probe.

use super::{
    ProcessSnapshot, TargetCandidate, TargetMatcher, filtered_process_snapshots,
    host_total_memory_bytes,
};
use anyhow::{Result, anyhow, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::{SystemTime, UNIX_EPOCH};

pub const RESOURCE_USAGE_SCHEMA_VERSION: u64 = 1;

/// Scan the provided targets, or the installed statistics host's catalog.
/// Use [`scan_with_discovery`] for a catalog with discovered binary paths.
pub fn scan(params: &Value) -> Result<Value> {
    scan_with_discovery(params, || {
        let candidates = crate::contract::supported_agents()
            .into_iter()
            .map(|a| json!({"target":a.id,"label":a.label}))
            .collect::<Vec<_>>();
        Ok(json!({"candidates":candidates}))
    })
}

/// Explicit targets (including an empty list) replace discovery. The client
/// is identified solely by its caller-supplied PID and is not itself a target.
pub fn scan_with_discovery(
    params: &Value,
    discover: impl FnOnce() -> Result<Value>,
) -> Result<Value> {
    let client_pid = params
        .get("clientPid")
        .or_else(|| params.get("client-pid"))
        .map(|v| {
            let pid = v
                .as_i64()
                .or_else(|| v.as_str()?.trim().parse().ok())
                .ok_or_else(|| anyhow!("invalid client pid"))?;
            ensure!(pid > 1 && u32::try_from(pid).is_ok(), "invalid client pid");
            Ok(pid)
        })
        .transpose()?;
    let injected = params
        .get("processes")
        .or_else(|| params.get("processSnapshotJson"))
        .map(|v| decode::<Vec<ProcessSnapshot>>(v, "invalid resource process snapshots"))
        .transpose()?;
    let catalog = match params.get("targets").or_else(|| params.get("targetsJson")) {
        Some(v) => decode::<Vec<Value>>(v, "invalid resource target list")?,
        None => discover()
            .map_err(|_| anyhow!("resource_target_discovery_failed"))?
            .get_mut("candidates")
            .and_then(Value::as_array_mut)
            .map(std::mem::take)
            .unwrap_or_default(),
    };
    let matcher = TargetMatcher::new(catalog.iter().filter_map(|v| {
        let target = v["target"].as_str()?;
        Some(TargetCandidate {
            target: target.to_owned(),
            label: v["label"].as_str().unwrap_or(target).to_owned(),
            binary_path: v["binaryPath"].as_str().map(str::to_owned),
        })
    }));
    let snapshots = injected.unwrap_or_else(|| {
        if catalog.is_empty() && client_pid.is_none() {
            Vec::new()
        } else {
            filtered_process_snapshots(|pid, name| Some(pid) == client_pid || matcher.matches(name))
        }
    });
    let client = client_pid
        .and_then(|pid| snapshots.iter().find(|p| p.pid == pid))
        .map(|p| json!(p));
    let mut total_rss = 0u64;
    let mut running_count = 0;
    let agents: Vec<_> = matcher
        .group(snapshots)
        .into_iter()
        .map(|a| {
            let rss = a.total_rss_bytes();
            total_rss = total_rss.saturating_add(rss);
            let running = !a.processes.is_empty();
            running_count += usize::from(running);
            json!({"target":a.target,"label":a.label,"running":running,"processes":a.processes,
               "totalRssBytes":rss,"totalDiskReadBytes":a.total_disk_read_bytes(),
               "totalDiskWriteBytes":a.total_disk_write_bytes()})
        })
        .collect();
    // Preserve the schema-v1 Unix seconds + fractional nanoseconds representation.
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    Ok(json!({
        "ok":true, "schemaVersion":RESOURCE_USAGE_SCHEMA_VERSION,
        "generatedAt":format!("{}.{:09}Z",stamp.as_secs(),stamp.subsec_nanos()),
        "host":{"totalMemoryBytes":host_total_memory_bytes()}, "client":client,
        "agents":agents, "summary":{"agentCount":agents.len(),"runningAgentCount":running_count,"totalRssBytes":total_rss}
    }))
}

fn decode<T: for<'de> Deserialize<'de>>(v: &Value, error: &'static str) -> Result<T> {
    match v.as_str() {
        Some(s) => serde_json::from_str(s),
        None => T::deserialize(v),
    }
    .map_err(|_| anyhow!(error))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_empty_lists_skip_discovery_client_is_independent() {
        for (key, list, pid_key, pid) in [
            ("targets", json!([]), "client-pid", json!("20")),
            ("targetsJson", json!([]), "clientPid", json!(20)),
            ("targetsJson", json!("[]"), "clientPid", json!("20")),
        ] {
            let process = json!({"pid":20,"name":"client","rssBytes":500,"diskReadBytes":900});
            let mut params = json!({"processes":[process]});
            params[key] = list;
            params[pid_key] = pid;
            let report = scan_with_discovery(&params, || panic!("unexpected discovery")).unwrap();
            assert_eq!(report["client"], process);
            assert_eq!(report["agents"], json!([]));
            assert_eq!(
                report["summary"],
                json!({"agentCount":0,"runningAgentCount":0,"totalRssBytes":0})
            );
        }
    }

    #[test]
    fn discovery_groups_running_and_idle_targets_with_optional_io() {
        let params = json!({"clientPid":40,"processSnapshotJson":r#"[{"pid":30,"name":"worker","rssBytes":7},{"pid":20,"name":"cmdc","rssBytes":4,"diskReadBytes":10},{"pid":10,"name":"unmatched","rssBytes":8}]"#});
        let report = scan_with_discovery(&params, || {
            Ok(json!({"candidates":[
                {"target":"command-code","binaryPath":"/bin/worker","label":"Command"},
                {"target":"idle"}
            ]}))
        })
        .unwrap();
        assert_eq!(report["schemaVersion"], 1);
        assert_eq!(report["ok"], true);
        assert!(report["generatedAt"].is_string());
        assert!(report["host"].get("totalMemoryBytes").is_some());
        assert_eq!(report["client"], Value::Null);
        assert_eq!(
            report["summary"],
            json!({"agentCount":2,"runningAgentCount":1,"totalRssBytes":11})
        );
        assert_eq!(
            report["agents"][0],
            json!({"target":"command-code","label":"Command","running":true,
            "processes":[{"pid":20,"name":"cmdc","rssBytes":4,"diskReadBytes":10},{"pid":30,"name":"worker","rssBytes":7}],
            "totalRssBytes":11,"totalDiskReadBytes":null,"totalDiskWriteBytes":null})
        );
        assert_eq!(
            report["agents"][1],
            json!({"target":"idle","label":"idle","running":false,"processes":[],
            "totalRssBytes":0,"totalDiskReadBytes":null,"totalDiskWriteBytes":null})
        );
    }

    #[test]
    fn rejects_invalid_client_pid_or_injected_lists_before_live_scan() {
        for pid in [
            json!(null),
            json!(0),
            json!(1),
            json!(-1),
            json!("no"),
            json!(4294967296_i64),
        ] {
            assert_eq!(
                scan(&json!({"clientPid":pid,"targets":[],"processes":[]}))
                    .unwrap_err()
                    .to_string(),
                "invalid client pid"
            );
        }
        assert!(scan(&json!({"targetsJson":"null","processes":[]})).is_err());
        assert!(scan(&json!({"targets":[],"processes":[{}]})).is_err());
    }
}
