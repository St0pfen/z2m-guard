//! Golden-file tests: the discovery payloads are a public contract. HA parses
//! them, users debug them, and a silent field rename breaks somebody's
//! dashboard.
//!
//! `sw_version` appears in `device` and `origin`; its value is the package
//! version, which changes on every release. The contract is the *shape* plus
//! "the version is the running one", so both sides are normalised to a
//! placeholder before the comparison and the real value is asserted separately.

use guard_ha::{all, HaMeta};
use serde_json::Value;

const VERSION_KEYS: [&str; 2] = ["device", "origin"];

fn normalize(mut payload: Value) -> Value {
    for section in VERSION_KEYS {
        if let Some(obj) = payload.get_mut(section).and_then(Value::as_object_mut) {
            if obj.contains_key("sw_version") {
                obj.insert("sw_version".into(), Value::String("<version>".into()));
            }
        }
    }
    payload
}

fn golden(name: &str) -> Value {
    let path = format!("{}/tests/golden/{name}.json", env!("CARGO_MANIFEST_DIR"));
    let raw = std::fs::read_to_string(&path).expect("golden file exists");
    serde_json::from_str(&raw).expect("golden file is valid json")
}

fn assert_matches_golden(name: &str, payload: &str) -> Value {
    let parsed: Value = serde_json::from_str(payload).expect("payload is valid json");
    for section in VERSION_KEYS {
        assert_eq!(
            parsed[section]["sw_version"].as_str(),
            Some(env!("CARGO_PKG_VERSION")),
            "{section}.sw_version must be the running package version"
        );
    }
    assert_eq!(normalize(parsed.clone()), normalize(golden(name)));
    parsed
}

#[test]
fn topics_are_stable() {
    let topics: Vec<String> = all(&HaMeta::default())
        .into_iter()
        .map(|d| d.topic)
        .collect();
    assert_eq!(
        topics,
        vec![
            "homeassistant/binary_sensor/z2m_guard/suppress/config",
            "homeassistant/sensor/z2m_guard/state/config",
            "homeassistant/sensor/z2m_guard/last_restart/config",
            "homeassistant/sensor/z2m_guard/outage/config",
        ]
    );
}

#[test]
fn suppress_payload_matches_golden() {
    let all = all(&HaMeta::default());
    assert_matches_golden("suppress", &all[0].payload);
}

#[test]
fn state_payload_matches_golden() {
    let all = all(&HaMeta::default());
    assert_matches_golden("state", &all[1].payload);
}

#[test]
fn last_restart_payload_matches_golden() {
    let all = all(&HaMeta::default());
    assert_matches_golden("last_restart", &all[2].payload);
}

#[test]
fn outage_payload_matches_golden() {
    let all = all(&HaMeta::default());
    assert_matches_golden("outage", &all[3].payload);
}

#[test]
fn all_entities_are_diagnostic() {
    for d in all(&HaMeta::default()) {
        let payload: Value = serde_json::from_str(&d.payload).expect("payload is valid json");
        assert_eq!(
            payload.get("entity_category").and_then(|v| v.as_str()),
            Some("diagnostic"),
            "entity must be filed as diagnostic: {}",
            d.topic
        );
    }
}

#[test]
fn payloads_never_touch_foreign_topics() {
    for d in all(&HaMeta::default()) {
        assert!(
            !d.payload.contains("zigbee2mqtt/"),
            "guard must not publish into the Z2M namespace: {}",
            d.topic
        );
        assert!(!d.payload.is_empty());
    }
}
