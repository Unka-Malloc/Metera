use agent_statistics::metrics_endpoint::MetricsEndpoint;
use agent_statistics::probe::{
    ProbeCollector, ProbeTarget, SnapshotFileProbe, exposition_renderer,
};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{SystemTime, UNIX_EPOCH};

const SNAPSHOT: &str = r#"{
  "schemaVersion": 1,
  "reading": {
    "observedAt": "2026-12-25T12:00:00Z",
    "tokens": [
      {"kind": "input", "value": "120"},
      {"kind": "total", "value": "168", "model": "model-a", "scope": "scope-a"}
    ],
    "balances": [{
      "metric": "balance.example/credit.remaining",
      "value": "4.25",
      "unit": "USD",
      "scope": "account:example"
    }],
    "process": {
      "cpuSecondsTotal": "12.5",
      "residentMemoryBytes": 4096,
      "threads": 3,
      "diskReadBytesTotal": 512,
      "diskWriteBytesTotal": 1024
    }
  }
}"#;

#[test]
fn readonly_snapshot_probe_metrics_endpoint_exports_counters_without_mutating_the_snapshot() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "metera-readonly-probe-metrics-{nonce}-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&root).expect("test root");
    let snapshot_path = root.join("a4aa-probe.json");
    std::fs::write(&snapshot_path, SNAPSHOT).expect("snapshot fixture");
    let before = std::fs::read(&snapshot_path).expect("snapshot bytes");

    let probes = ProbeCollector::new([ProbeTarget::new(
        "a4aa",
        "agent-1",
        SnapshotFileProbe::new(snapshot_path.clone()),
    )
    .expect("probe target")])
    .expect("probe collector");
    let endpoint = MetricsEndpoint::loopback(0, exposition_renderer(probes))
        .expect("loopback metrics endpoint");

    let mut stream = TcpStream::connect(endpoint.local_addr()).expect("connect");
    stream
        .write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .expect("write request");
    let mut response = String::new();
    stream.read_to_string(&mut response).expect("read response");

    assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
    for expected in [
        "metera_probe_up{component=\"a4aa\",instance=\"agent-1\"} 1",
        "metera_upstream_tokens_total{component=\"a4aa\",instance=\"agent-1\",kind=\"input\"} 120",
        "metera_upstream_tokens_total{component=\"a4aa\",instance=\"agent-1\",kind=\"total\",model=\"model-a\",scope=\"scope-a\"} 168",
        "metera_upstream_balance_remaining{component=\"a4aa\",instance=\"agent-1\",metric=\"balance.example/credit.remaining\",scope=\"account:example\",unit=\"USD\"} 4.25",
        "metera_upstream_process_cpu_seconds_total{component=\"a4aa\",instance=\"agent-1\"} 12.5",
        "metera_upstream_process_resident_memory_bytes{component=\"a4aa\",instance=\"agent-1\"} 4096",
        "metera_upstream_process_threads{component=\"a4aa\",instance=\"agent-1\"} 3",
        "metera_upstream_process_disk_read_bytes_total{component=\"a4aa\",instance=\"agent-1\"} 512",
        "metera_upstream_process_disk_write_bytes_total{component=\"a4aa\",instance=\"agent-1\"} 1024",
    ] {
        assert!(
            response.contains(expected),
            "missing {expected} in:\n{response}"
        );
    }
    assert_eq!(
        std::fs::read(&snapshot_path).expect("snapshot bytes after"),
        before,
        "the scrape left the exposed upstream snapshot byte-for-byte unchanged"
    );

    endpoint.close();
    let _ = std::fs::remove_dir_all(root);
}
