//! Pure matching of process snapshots to discovered agent targets.

use super::process_snapshot::{ProcessSnapshot, normalize_process_name};
use std::collections::HashMap;

/// One agent's matched running processes with aggregate counters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentProcesses {
    pub target: String,
    pub label: String,
    pub processes: Vec<ProcessSnapshot>,
}

impl AgentProcesses {
    pub fn total_rss_bytes(&self) -> u64 {
        self.processes
            .iter()
            .map(|p| p.rss_bytes)
            .fold(0, u64::saturating_add)
    }

    pub fn total_disk_read_bytes(&self) -> Option<u64> {
        aggregate_optional(self.processes.iter().map(|p| p.disk_read_bytes))
    }

    pub fn total_disk_write_bytes(&self) -> Option<u64> {
        aggregate_optional(self.processes.iter().map(|p| p.disk_write_bytes))
    }
}

fn aggregate_optional<I>(values: I) -> Option<u64>
where
    I: Iterator<Item = Option<u64>>,
{
    let mut sum = 0u64;
    let mut saw_value = false;
    for value in values {
        let value = value?;
        saw_value = true;
        sum = sum.saturating_add(value);
    }
    if saw_value { Some(sum) } else { None }
}

/// Catalog identity and optional executable supplied by the caller.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TargetCandidate {
    pub target: String,
    pub label: String,
    pub binary_path: Option<String>,
}

/// First target wins for each executable name. Both the OS pre-filter and
/// final attribution use this index, preserving the caller's catalog order.
pub struct TargetMatcher {
    index: HashMap<String, usize>,
    agents: Vec<AgentProcesses>,
}

impl TargetMatcher {
    pub fn new(targets: impl IntoIterator<Item = TargetCandidate>) -> Self {
        let mut index = HashMap::new();
        let mut agents = Vec::new();
        for TargetCandidate {
            target,
            label,
            binary_path,
        } in targets
        {
            let mut register = |key: String| {
                if !key.is_empty() {
                    index.entry(key).or_insert(agents.len());
                }
            };
            let id = normalize_process_name(&target);
            let aliases: &[&str] = match id.as_str() {
                "claude-code" => &["claude"],
                "kimi-code" => &["kimi"],
                "grok" => &["xai-grok-pager"],
                "command-code" => &["cmdc"],
                "kilo-code" => &["kilo"],
                _ => &[],
            };
            register(id);
            for alias in aliases {
                register((*alias).to_owned());
            }
            if let Some(binary) = binary_path {
                let key = normalize_process_name(&binary);
                if let Some((stem, _)) = key.rsplit_once('.') {
                    register(stem.to_owned());
                }
                register(key);
            }
            agents.push(AgentProcesses {
                target,
                label,
                processes: Vec::new(),
            });
        }
        Self { index, agents }
    }
    pub fn matches(&self, name: &str) -> bool {
        self.index.contains_key(&normalize_process_name(name))
    }

    pub fn group(mut self, snapshots: Vec<ProcessSnapshot>) -> Vec<AgentProcesses> {
        for process in snapshots {
            if let Some(&index) = self.index.get(&normalize_process_name(&process.name)) {
                self.agents[index].processes.push(process);
            }
        }
        for agent in &mut self.agents {
            agent.processes.sort_by_key(|p| p.pid);
        }
        self.agents
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_target_alias_and_binary_stem_first_claim_wins() {
        let matcher = TargetMatcher::new([
            TargetCandidate {
                target: "command-code".into(),
                label: "Command".into(),
                binary_path: Some(r"C:\bin\Sample.cmd".into()),
            },
            TargetCandidate {
                target: "sample".into(),
                label: "Sample".into(),
                binary_path: None,
            },
        ]);
        for name in ["COMMAND-CODE.EXE", "/bin/cmdc", "sample", "Sample.cmd"] {
            assert!(matcher.matches(name));
        }
        assert!(!matcher.matches("sample-other"));
        let agents = matcher.group(
            [("Sample.exe", Some(5)), ("cmdc", None)]
                .into_iter()
                .enumerate()
                .map(|(i, (name, write))| ProcessSnapshot {
                    pid: 11 - i as i64,
                    name: name.into(),
                    rss_bytes: 5,
                    disk_read_bytes: Some(2),
                    disk_write_bytes: write,
                })
                .collect(),
        );
        assert_eq!(agents[0].processes[0].pid, 10);
        assert_eq!(agents[0].total_rss_bytes(), 10);
        assert_eq!(agents[0].total_disk_read_bytes(), Some(4));
        assert_eq!(agents[0].total_disk_write_bytes(), None);
        assert!(agents[1].processes.is_empty());
    }
}
