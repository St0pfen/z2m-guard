//! Configuration: TOML file + environment overrides.
//!
//! No secrets in the file. Passwords and tokens are read from the environment
//! variables named in the config, so a config file can be committed or shared.

use std::path::Path;

use anyhow::{bail, Context, Result};
use serde::Deserialize;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Config {
    pub mqtt: MqttSection,
    pub guard: GuardSection,
    pub homeassistant: HaSection,
    pub http: HttpSection,
    pub proxy: ProxySection,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct MqttSection {
    pub url: String,
    pub client_id: String,
    pub username: String,
    /// Name of the environment variable holding the password.
    pub password_env: String,
    pub base_topic: String,
}

impl Default for MqttSection {
    fn default() -> Self {
        Self {
            url: "mqtt://127.0.0.1:1883".to_string(),
            client_id: "z2m-guard".to_string(),
            username: "z2mguard".to_string(),
            password_env: "Z2M_GUARD_MQTT_PASSWORD".to_string(),
            base_topic: "zigbee2mqtt".to_string(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct GuardSection {
    pub grace_ms: u64,
    pub settle_ms: u64,
    pub attribution_window_ms: u64,
    pub prior_window_ms: u64,
    pub tick_ms: u64,
    /// Sliding window for the flap detector.
    pub flap_window_ms: u64,
    /// Availability toggles inside the window that count as a flap.
    pub flap_threshold: u32,
    /// Docker container whose exit events may explain a bridge outage.
    pub container_name: String,
}

impl Default for GuardSection {
    fn default() -> Self {
        Self {
            grace_ms: 15_000,
            settle_ms: 20_000,
            attribution_window_ms: 30_000,
            prior_window_ms: 120_000,
            tick_ms: 1_000,
            flap_window_ms: 60_000,
            flap_threshold: 3,
            container_name: "zigbee2mqtt".to_string(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct HaSection {
    pub discovery_prefix: String,
    pub device_name: String,
    /// Publish HA discovery on connect. Set to false for observe-only runs.
    pub discovery: bool,
}

impl Default for HaSection {
    fn default() -> Self {
        Self {
            discovery_prefix: "homeassistant".to_string(),
            device_name: "Z2M Guard".to_string(),
            discovery: true,
        }
    }
}

/// Optional MQTT proxy mode (M5). Off by default, and feature-gated at build time.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ProxySection {
    /// When true the guard also listens for a single MQTT client (Z2M) and relays
    /// it to the broker, deduplicating discovery republishes.
    pub enabled: bool,
    /// Downstream listen address. Point Z2M's broker URL at this instead of the broker.
    pub listen: String,
    /// Broker to forward to. `None` = `mqtt.url`.
    pub upstream: Option<String>,
    /// Window inside which an identical retained payload is dropped.
    pub dedupe_window_ms: u64,
    /// Topic filters the downstream client may publish to and subscribe from.
    pub allow: Vec<String>,
    /// Prefix for the proxy's upstream client id.
    pub client_prefix: String,
}

impl Default for ProxySection {
    fn default() -> Self {
        Self {
            enabled: false,
            listen: "0.0.0.0:1884".to_string(),
            upstream: None,
            dedupe_window_ms: 60_000,
            allow: vec!["zigbee2mqtt/#".to_string()],
            client_prefix: "z2m-guard-proxy".to_string(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct HttpSection {
    pub bind: String,
    /// Name of the environment variable holding the restart-intent token.
    pub token_env: String,
}

impl Default for HttpSection {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1:8089".to_string(),
            token_env: "Z2M_GUARD_HTTP_TOKEN".to_string(),
        }
    }
}

impl Config {
    /// Loads the file (if it exists) and applies `Z2M_GUARD_*` overrides.
    pub fn load(path: Option<&Path>) -> Result<Self> {
        let mut cfg = match path {
            Some(p) if p.exists() => {
                let raw = std::fs::read_to_string(p)
                    .with_context(|| format!("reading config {}", p.display()))?;
                toml::from_str(&raw).with_context(|| format!("parsing config {}", p.display()))?
            }
            Some(p) => bail!("config file not found: {}", p.display()),
            None => Config::default(),
        };

        if let Ok(v) = std::env::var("Z2M_GUARD_MQTT_URL") {
            cfg.mqtt.url = v;
        }
        if let Ok(v) = std::env::var("Z2M_GUARD_BASE_TOPIC") {
            cfg.mqtt.base_topic = v;
        }
        if let Ok(v) = std::env::var("Z2M_GUARD_MQTT_USERNAME") {
            cfg.mqtt.username = v;
        }
        if let Ok(v) = std::env::var("Z2M_GUARD_BIND") {
            cfg.http.bind = v;
        }
        if let Ok(v) = std::env::var("Z2M_GUARD_DISCOVERY") {
            cfg.homeassistant.discovery = v == "1" || v.eq_ignore_ascii_case("true");
        }
        Ok(cfg)
    }

    /// Rejects configurations that parse fine but cannot work.
    ///
    /// Everything here used to fail at a distance: an empty `mqtt.url` surfaced as
    /// a rumqttc parse error, a mistyped `proxy.allow` filter as a proxy that
    /// closed every Z2M session. A named startup error is cheaper than that.
    pub fn validate(&self, mqtt_password: Option<&str>) -> Result<()> {
        if self.mqtt.url.trim().is_empty() {
            bail!("mqtt.url must not be empty");
        }
        if self.mqtt.client_id.trim().is_empty() {
            bail!("mqtt.client_id must not be empty");
        }
        validate_topic_root(&self.mqtt.base_topic)?;
        if self.guard.container_name.trim().is_empty() {
            bail!("guard.container_name must not be empty");
        }

        // `guard_mqtt::connect` only sends credentials when both username and
        // password are present. Without this check a missing password silently
        // drops authentication and the broker's ACL rejects every operation.
        if !self.mqtt.username.trim().is_empty() && mqtt_password.unwrap_or("").is_empty() {
            bail!(
                "mqtt.username is set but password environment variable {} is missing or empty; \
                 refusing to connect without credentials",
                self.mqtt.password_env
            );
        }

        if self.proxy.enabled {
            if self.proxy.allow.is_empty() {
                bail!(
                    "proxy.enabled = true but proxy.allow is empty: the proxy would \
                     close every publish and subscription"
                );
            }
            for filter in &self.proxy.allow {
                if !guard_proxy::allow::is_valid_filter(filter) {
                    bail!(
                        "proxy.allow: {filter:?} is not a valid MQTT topic filter \
                         (`#` must be the last level, `+` must be a whole level)"
                    );
                }
            }
        }
        Ok(())
    }

    pub fn timings(&self) -> guard_core::Timings {
        guard_core::Timings {
            grace_ms: self.guard.grace_ms,
            settle_ms: self.guard.settle_ms,
            attribution_window_ms: self.guard.attribution_window_ms,
            prior_window_ms: self.guard.prior_window_ms,
        }
    }

    pub fn mqtt_password(&self) -> Option<String> {
        std::env::var(&self.mqtt.password_env).ok()
    }

    pub fn http_token(&self) -> Option<String> {
        std::env::var(&self.http.token_env).ok()
    }

    pub fn ha_meta(&self) -> guard_ha::HaMeta {
        guard_ha::HaMeta {
            discovery_prefix: self.homeassistant.discovery_prefix.clone(),
            device_name: self.homeassistant.device_name.clone(),
            ..guard_ha::HaMeta::default()
        }
    }

    pub fn mqtt_config(&self) -> guard_mqtt::MqttConfig {
        guard_mqtt::MqttConfig {
            url: self.mqtt.url.clone(),
            client_id: self.mqtt.client_id.clone(),
            username: Some(self.mqtt.username.clone()),
            password: self.mqtt_password(),
            base_topic: self.mqtt.base_topic.clone(),
            // Availability is a retained last-will: the broker flips it to
            // "offline" whenever the guard's connection drops, no cooperation
            // from the dying process required.
            last_will: Some((
                format!("{}/availability", guard_ha::NAMESPACE),
                "offline".to_string(),
            )),
        }
    }
}

/// A topic *root* carries no wildcards and no empty levels: the guard builds
/// `{root}/#` from it, so `zigbee2mqtt/#` here would produce `zigbee2mqtt/#/#`.
fn validate_topic_root(root: &str) -> Result<()> {
    if root.trim().is_empty() {
        bail!("mqtt.base_topic must not be empty");
    }
    if root.starts_with('/') || root.ends_with('/') {
        bail!("mqtt.base_topic {root:?} must not start or end with '/'");
    }
    if root.split('/').any(|level| level.is_empty()) {
        bail!("mqtt.base_topic {root:?} must not contain an empty level");
    }
    if root.contains(['#', '+']) {
        bail!("mqtt.base_topic {root:?} must not contain MQTT wildcards");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_sane() {
        let cfg = Config::default();
        assert_eq!(cfg.mqtt.base_topic, "zigbee2mqtt");
        assert_eq!(cfg.guard.container_name, "zigbee2mqtt");
        assert_eq!(cfg.http.bind, "127.0.0.1:8089");
        assert!(cfg.homeassistant.discovery);
        assert_eq!(cfg.timings().grace_ms, 15_000);
    }

    #[test]
    fn empty_container_name_is_rejected() {
        let mut cfg = Config::default();
        cfg.guard.container_name = "   ".to_string();
        let err = cfg
            .validate(Some("secret"))
            .expect_err("empty container name must fail");
        assert!(err.to_string().contains("guard.container_name"), "{err}");
    }

    #[test]
    fn container_name_is_parsed_from_toml() {
        let dir = std::env::temp_dir().join("z2m-guard-config-container-test");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let p = dir.join("container.toml");
        std::fs::write(&p, "[guard]\ncontainer_name = \"zigbee2mqtt-staging\"\n")
            .expect("write test config");
        let cfg = Config::load(Some(&p)).expect("config loads");
        assert_eq!(cfg.guard.container_name, "zigbee2mqtt-staging");
    }

    #[test]
    fn missing_config_file_is_an_error() {
        let err = Config::load(Some(Path::new("/nonexistent/z2m-guard.toml")));
        assert!(err.is_err());
    }

    #[test]
    fn parses_partial_toml_with_defaults() {
        let dir = std::env::temp_dir().join("z2m-guard-config-test");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let p = dir.join("partial.toml");
        std::fs::write(
            &p,
            "[mqtt]\nbase_topic = \"zigbee\"\n\n[guard]\ngrace_ms = 5000\n",
        )
        .expect("write test config");
        let cfg = Config::load(Some(&p)).expect("config loads");
        assert_eq!(cfg.mqtt.base_topic, "zigbee");
        assert_eq!(cfg.guard.grace_ms, 5_000);
        assert_eq!(cfg.guard.settle_ms, 20_000, "unset keys keep defaults");
        assert_eq!(cfg.http.bind, "127.0.0.1:8089");
    }

    #[test]
    fn defaults_pass_validation() {
        Config::default()
            .validate(Some("secret"))
            .expect("defaults are valid");
    }

    #[test]
    fn empty_mqtt_url_is_rejected() {
        let mut cfg = Config::default();
        cfg.mqtt.url = String::new();
        let err = cfg
            .validate(Some("secret"))
            .expect_err("empty url must fail");
        assert!(err.to_string().contains("mqtt.url"), "{err}");
    }

    #[test]
    fn username_with_missing_or_empty_password_is_rejected() {
        let cfg = Config::default();
        assert!(!cfg.mqtt.username.is_empty());
        for password in [None, Some("")] {
            let err = cfg
                .validate(password)
                .expect_err("non-empty username requires a password");
            let msg = err.to_string();
            assert!(msg.contains(&cfg.mqtt.password_env), "{msg}");
            assert!(msg.contains("password"), "{msg}");
        }
    }

    #[test]
    fn empty_username_allows_anonymous_connection() {
        let mut cfg = Config::default();
        cfg.mqtt.username = String::new();
        cfg.validate(None)
            .expect("anonymous connection is allowed without a password");
    }

    #[test]
    fn base_topic_with_wildcard_or_bad_shape_is_rejected() {
        for bad in [
            "",
            "zigbee2mqtt/#",
            "zigbee/+/state",
            "/zigbee2mqtt",
            "zigbee2mqtt/",
            "zigbee//2mqtt",
        ] {
            let mut cfg = Config::default();
            cfg.mqtt.base_topic = bad.to_string();
            assert!(
                cfg.validate(Some("secret")).is_err(),
                "{bad:?} must be rejected"
            );
        }
        let mut nested = Config::default();
        nested.mqtt.base_topic = "zigbee2mqtt/living-room".to_string();
        nested
            .validate(Some("secret"))
            .expect("nested topic roots are fine");
    }

    #[test]
    fn proxy_allow_is_checked_only_when_proxy_is_enabled() {
        let mut cfg = Config::default();
        cfg.proxy.allow = vec!["zigbee2mqtt#".to_string()];
        cfg.validate(Some("secret"))
            .expect("inert proxy config must not block startup");

        cfg.proxy.enabled = true;
        let err = cfg
            .validate(Some("secret"))
            .expect_err("bad filter must fail once enabled");
        assert!(err.to_string().contains("proxy.allow"), "{err}");

        cfg.proxy.allow = Vec::new();
        let err = cfg
            .validate(Some("secret"))
            .expect_err("empty allowlist must fail");
        assert!(err.to_string().contains("proxy.allow"), "{err}");

        cfg.proxy.allow = vec!["zigbee2mqtt/#".to_string()];
        cfg.validate(Some("secret"))
            .expect("default filter is valid");
    }
}
