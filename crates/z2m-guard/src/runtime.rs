//! The wiring: MQTT in, state machine, MQTT/HA/metrics out.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use guard_core::{Event, FlapDetector, Guard, Input, Output, Reason};
use guard_ha::{Discovery, HaMeta};
use rumqttc::{AsyncClient, Event as MqttEvent, Packet, QoS};
use serde_json::json;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::interval;
use tracing::{debug, error, info, warn};

use crate::config::Config;
use crate::http::Command;
use crate::metrics::Metrics;

const NAMESPACE: &str = guard_ha::NAMESPACE;

/// How long to wait for a SUBACK before re-issuing the bridge-state subscribe.
const SUBACK_TIMEOUT: Duration = Duration::from_secs(5);

pub async fn run(
    cfg: Config,
    metrics: Arc<Metrics>,
    mut rx: mpsc::Receiver<Command>,
    mut listeners: JoinSet<Result<()>>,
) -> Result<()> {
    let mqtt_cfg = cfg.mqtt_config();
    let meta = cfg.ha_meta();
    let start = Instant::now();
    let mut guard = Guard::new(cfg.timings());
    let mut flap = FlapDetector::new(cfg.guard.flap_window_ms, cfg.guard.flap_threshold);
    // Kept outside the connection loop: a reconnect re-delivers the retained
    // bridge state and must not look like a transition.
    let mut last_bridge_online: Option<bool> = None;
    let mut attempt: u32 = 0;

    info!(
        broker = %mqtt_cfg.url,
        base_topic = %mqtt_cfg.base_topic,
        discovery = cfg.homeassistant.discovery,
        "starting"
    );

    // The ticker is created once, outside the connection loop, and the reconnect
    // pause serves ticks and intents as well. Windows must expire on wall-clock
    // time, not on broker availability: with the ticker inside the connection
    // loop a refused connection tore that loop down and `Guard::expire()` never
    // ran, leaving a suppression open for the whole outage.
    let mut ticker = interval(Duration::from_millis(cfg.guard.tick_ms.max(100)));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        match guard_mqtt::connect(&mqtt_cfg) {
            Ok((client, mut eventloop)) => {
                if let Err(e) = guard_mqtt::subscribe_bridge_state(&client, &mqtt_cfg).await {
                    warn!(error = %e, "subscribe failed");
                }
                let mut connected_once = false;
                // Readiness tracks the SUBACK, not just the socket: a broker can
                // accept CONNECT and refuse the SUBSCRIBE with return code 0x80.
                let mut subscribed = false;
                let mut resubscribe_attempt: u32 = 0;
                let mut resubscribe_at: Option<Instant> = None;

                loop {
                    tokio::select! {
                        event = eventloop.poll() => {
                            match event {
                                Ok(MqttEvent::Incoming(Packet::ConnAck(_))) => {
                                    attempt = 0;
                                    connected_once = true;
                                    metrics.set_mqtt_connected(true);
                                    info!("mqtt connected");
                                    // If the SUBACK never arrives, the ticker retries
                                    // the subscribe instead of waiting forever.
                                    resubscribe_attempt = 0;
                                    resubscribe_at = Some(Instant::now() + SUBACK_TIMEOUT);
                                    publish_connected(
                                        &client, &cfg, &meta, &guard, &metrics, &start,
                                    )
                                    .await;
                                }
                                Ok(MqttEvent::Incoming(Packet::SubAck(ack))) => {
                                    if guard_mqtt::suback_accepted(&ack) {
                                        subscribed = true;
                                        resubscribe_at = None;
                                        metrics.set_bridge_state_subscribed(true);
                                        info!(topic = %mqtt_cfg.bridge_state_topic(), "bridge state subscribed");
                                    } else {
                                        subscribed = false;
                                        metrics.set_bridge_state_subscribed(false);
                                        error!(
                                            topic = %mqtt_cfg.bridge_state_topic(),
                                            return_codes = ?ack.return_codes,
                                            "bridge state subscription refused"
                                        );
                                        resubscribe_at = Some(Instant::now() + guard_mqtt::backoff(0));
                                    }
                                }
                                Ok(MqttEvent::Incoming(Packet::Publish(publish))) => {
                                    if publish.topic == mqtt_cfg.bridge_state_topic() {
                                        metrics.record_bridge_message();
                                        if let Some(online) = guard_mqtt::parse_bridge_state(&publish.payload) {
                                            let now = now_ms(&start);
                                            metrics.set_bridge_online(online, now);
                                            let input = if online { Input::BridgeOnline } else { Input::BridgeOffline };
                                            // Attributed restarts are already reported as
                                            // restart_suppressed; counting them as flaps too
                                            // would double-report every deployment.
                                            if observe_bridge_state(
                                                &mut last_bridge_online,
                                                online,
                                                now,
                                                &mut flap,
                                                guard.is_attributed(),
                                            ) {
                                                metrics.record_flap();
                                                log_event(json!({"kind": "flap", "ts_ms": now}));
                                            }
                                            let out = guard.step(input, now);
                                            publish_outputs(Some(&client), &mut guard, &metrics, out, now).await;
                                        } else {
                                            warn!(payload = %String::from_utf8_lossy(&publish.payload), "unparsable bridge state");
                                        }
                                    }
                                }
                                Ok(_) => {}
                                Err(e) => {
                                    warn!(error = %e, connected_once, "mqtt connection ended");
                                    metrics.set_mqtt_connected(false);
                                    metrics.set_bridge_state_subscribed(false);
                                    break;
                                }
                            }
                        }
                        cmd = rx.recv() => {
                            if handle_command(
                                cmd,
                                Some(&client),
                                &mut guard,
                                &metrics,
                                &start,
                                &cfg.guard.container_name,
                            )
                            .await
                                == Flow::Stop
                            {
                                return Ok(());
                            }
                        }
                        _ = ticker.tick() => {
                            // Retry a subscription the broker has not accepted yet
                            // (refused SUBACK or no SUBACK at all).
                            if metrics.mqtt_connected()
                                && !subscribed
                                && resubscribe_at.is_some_and(|at| Instant::now() >= at)
                            {
                                match guard_mqtt::subscribe_bridge_state(&client, &mqtt_cfg).await {
                                    Ok(()) => {
                                        resubscribe_attempt = resubscribe_attempt.saturating_add(1);
                                        resubscribe_at = Some(
                                            Instant::now()
                                                + guard_mqtt::backoff(resubscribe_attempt),
                                        );
                                    }
                                    Err(e) => warn!(error = %e, "resubscribe failed"),
                                }
                            }
                            handle_tick(Some(&client), &mut guard, &metrics, &start).await;
                        }
                        res = next_listener_exit(&mut listeners) => return res,
                    }
                }
            }
            Err(e) => {
                // No client at all: `/readyz` must not stay `200` from a previous
                // connection while the daemon cannot subscribe to anything.
                metrics.set_mqtt_connected(false);
                metrics.set_bridge_state_subscribed(false);
                warn!(error = %e, attempt, "cannot build mqtt client");
            }
        }

        // Reconnect pause. There is no client to publish through, but ticks and
        // intents keep driving the state machine (metrics and the JSON-lines log
        // still move); `publish_connected` republishes the state to the broker
        // once the next connection is up, so nothing is lost.
        let deadline = Instant::now() + guard_mqtt::backoff(attempt);
        attempt = attempt.saturating_add(1);
        loop {
            tokio::select! {
                cmd = rx.recv() => {
                    if handle_command(
                        cmd,
                        None,
                        &mut guard,
                        &metrics,
                        &start,
                        &cfg.guard.container_name,
                    )
                    .await
                        == Flow::Stop
                    {
                        return Ok(());
                    }
                }
                _ = ticker.tick() => {
                    handle_tick(None, &mut guard, &metrics, &start).await;
                }
                _ = tokio::time::sleep_until(deadline.into()) => break,
                res = next_listener_exit(&mut listeners) => return res,
            }
        }
    }
}

/// Feeds a parsed bridge state to the flap detector only when the value changed.
///
/// The broker re-delivers the retained `bridge/state` message after every
/// reconnect; counting each delivery as a toggle turned those re-deliveries
/// into false flaps. The initial state is remembered but is not a toggle, and
/// attributed transitions are tracked without being counted.
fn observe_bridge_state(
    last: &mut Option<bool>,
    online: bool,
    now_ms: u64,
    flap: &mut FlapDetector,
    attributed: bool,
) -> bool {
    let previous = *last;
    *last = Some(online);
    match previous {
        Some(prev) if prev != online && !attributed => flap.observe(now_ms),
        _ => false,
    }
}

/// Waits for the first listener task to stop. Any completion is fatal: a
/// listener that can no longer accept is a dead control surface, so it must
/// terminate the daemon instead of being reduced to a log line.
async fn next_listener_exit(listeners: &mut JoinSet<Result<()>>) -> Result<()> {
    match listeners.join_next().await {
        Some(Ok(Err(e))) => Err(e),
        Some(Ok(Ok(()))) => anyhow::bail!("listener stopped unexpectedly"),
        Some(Err(e)) => Err(anyhow::anyhow!("listener task failed: {e}")),
        // No listeners attached (e.g. unit tests): never fire.
        None => std::future::pending().await,
    }
}

/// Whether the runtime should keep going.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flow {
    Continue,
    Stop,
}

/// One intent from the HTTP layer.
///
/// `client` is `None` while the daemon is reconnecting: the state machine is
/// authoritative and advances regardless, only the publishes are skipped.
async fn handle_command(
    cmd: Option<Command>,
    client: Option<&AsyncClient>,
    guard: &mut Guard,
    metrics: &Metrics,
    start: &Instant,
    container_name: &str,
) -> Flow {
    match cmd {
        Some(Command::PriorSignal { reason, window_ms }) => {
            info!(reason = %reason, window_ms, "prior signal accepted");
            let now = now_ms(start);
            let out = guard.step(
                Input::PriorSignal {
                    reason: Reason::PriorSignal,
                    window_ms,
                },
                now,
            );
            publish_outputs(client, guard, metrics, out, now).await;
        }
        Some(Command::ContainerDie { name, exit_code }) => {
            if name != container_name {
                debug!(
                    container = %name,
                    expected = container_name,
                    exit_code,
                    "ignoring die event from unrelated container"
                );
                return Flow::Continue;
            }
            info!(container = %name, exit_code, "container die event");
            let now = now_ms(start);
            let out = guard.step(Input::ContainerDie { exit_code }, now);
            publish_outputs(client, guard, metrics, out, now).await;
        }
        Some(Command::Shutdown) => {
            // Availability is the MQTT last-will: once this process closes the
            // socket the broker publishes "offline" itself. No flush dance needed.
            info!("shutdown requested");
            return Flow::Stop;
        }
        None => {}
    }
    Flow::Continue
}

/// One clock step: the only thing that makes a window/deadline expire.
async fn handle_tick(
    client: Option<&AsyncClient>,
    guard: &mut Guard,
    metrics: &Metrics,
    start: &Instant,
) {
    let now = now_ms(start);
    let out = guard.step(Input::Tick, now);
    publish_outputs(client, guard, metrics, out, now).await;
}

fn now_ms(start: &Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

async fn publish_connected(
    client: &AsyncClient,
    cfg: &Config,
    meta: &HaMeta,
    guard: &Guard,
    metrics: &Metrics,
    start: &Instant,
) {
    // Availability first: HA ignores entities whose availability topic is dead.
    publish_retained(client, &format!("{NAMESPACE}/availability"), "online").await;

    if cfg.homeassistant.discovery {
        for d in guard_ha::all(meta) {
            publish_discovery(client, &d).await;
        }
    }

    publish_retained(
        client,
        &format!("{NAMESPACE}/state"),
        guard.state().as_str(),
    )
    .await;
    publish_retained(
        client,
        &format!("{NAMESPACE}/suppress"),
        if guard.suppression() { "ON" } else { "OFF" },
    )
    .await;
    // The counter lives in memory only; resync HA after every reconnect.
    publish_retained(
        client,
        &format!("{NAMESPACE}/outage_total"),
        &metrics.outage_confirmed().to_string(),
    )
    .await;

    let now = now_ms(start);
    log_event(json!({"kind": "connected", "ts_ms": now, "state": guard.state().as_str()}));
}

async fn publish_discovery(client: &AsyncClient, d: &Discovery) {
    if let Err(e) = client
        .publish(&d.topic, QoS::AtLeastOnce, true, d.payload.as_str())
        .await
    {
        warn!(error = %e, topic = %d.topic, "discovery publish failed");
    }
}

async fn publish_retained(client: &AsyncClient, topic: &str, payload: &str) {
    if let Err(e) = client.publish(topic, QoS::AtLeastOnce, true, payload).await {
        warn!(error = %e, topic, "publish failed");
    }
}

async fn publish_outputs(
    client: Option<&AsyncClient>,
    guard: &mut Guard,
    metrics: &Metrics,
    outputs: Vec<Output>,
    now: u64,
) {
    for out in outputs {
        match out {
            Output::Suppression(on) => {
                metrics.set_window_active(on);
                if let Some(client) = client {
                    publish_retained(
                        client,
                        &format!("{NAMESPACE}/suppress"),
                        if on { "ON" } else { "OFF" },
                    )
                    .await;
                }
                log_event(json!({"kind": "suppression", "ts_ms": now, "on": on}));
            }
            Output::StateChanged(state) => {
                if let Some(client) = client {
                    publish_retained(client, &format!("{NAMESPACE}/state"), state.as_str()).await;
                }
                log_event(json!({"kind": "state", "ts_ms": now, "state": state.as_str()}));
            }
            Output::Event(Event::RestartSuppressed {
                reason,
                downtime_ms,
            }) => {
                metrics.record_suppressed(reason);
                let payload = json!({
                    "downtime_ms": downtime_ms,
                    "reason": reason.as_str(),
                    "ts_ms": now,
                })
                .to_string();
                if let Some(client) = client {
                    publish_retained(client, &format!("{NAMESPACE}/last_restart"), &payload).await;
                }
                log_event(json!({
                    "kind": "restart_suppressed",
                    "ts_ms": now,
                    "reason": reason.as_str(),
                    "downtime_ms": downtime_ms,
                }));
            }
            Output::Event(Event::OutageConfirmed { offline_ms }) => {
                metrics.record_outage_confirmed();
                if let Some(client) = client {
                    publish_retained(
                        client,
                        &format!("{NAMESPACE}/outage_total"),
                        &metrics.outage_confirmed().to_string(),
                    )
                    .await;
                }
                log_event(json!({
                    "kind": "outage_confirmed",
                    "ts_ms": now,
                    "offline_ms": offline_ms,
                }));
            }
        }
    }
    // Keep the gauge honest even if no Suppression output was emitted.
    metrics.set_window_active(guard.suppression());
}

/// JSON-Lines event contract: one object per line on stdout.
fn log_event(event: serde_json::Value) {
    println!("{event}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use guard_core::{State, Timings};
    use tokio::task::JoinSet;

    /// Nothing listens on port 1, so every connection attempt is refused — the
    /// exact condition that used to freeze the ticker.
    fn unreachable_broker_cfg() -> Config {
        let mut cfg = Config::default();
        cfg.mqtt.url = "mqtt://127.0.0.1:1".to_string();
        cfg.guard.tick_ms = 50;
        cfg.guard.prior_window_ms = 200;
        cfg.guard.settle_ms = 200;
        cfg.homeassistant.discovery = false;
        cfg
    }

    async fn wait_until(mut check: impl FnMut() -> bool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if check() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        check()
    }

    #[test]
    fn repeated_retained_bridge_state_is_not_a_flap() {
        let mut last = None;
        let mut flap = FlapDetector::new(60_000, 3);
        // Clean session + retained payload: the broker re-delivers the same
        // `online` after every reconnect, yet the bridge never changed state.
        for i in 0..5 {
            assert!(!observe_bridge_state(
                &mut last,
                true,
                i * 5_000,
                &mut flap,
                false
            ));
        }
        assert_eq!(
            flap.toggles_in_window(25_000),
            0,
            "no state change, no toggle"
        );
    }

    #[test]
    fn real_bridge_transitions_still_count() {
        let mut last = None;
        let mut flap = FlapDetector::new(60_000, 3);
        // Initial state is not a toggle; each change is.
        assert!(!observe_bridge_state(&mut last, true, 0, &mut flap, false));
        assert!(!observe_bridge_state(
            &mut last, false, 1_000, &mut flap, false
        ));
        assert!(!observe_bridge_state(
            &mut last, true, 2_000, &mut flap, false
        ));
        assert!(observe_bridge_state(
            &mut last, false, 3_000, &mut flap, false
        ));
    }

    #[test]
    fn attributed_transitions_update_state_without_counting() {
        let mut last = None;
        let mut flap = FlapDetector::new(60_000, 3);
        assert!(!observe_bridge_state(&mut last, true, 0, &mut flap, false));
        // A planned restart is not a flap, but its state must still be tracked.
        assert!(!observe_bridge_state(
            &mut last, false, 1_000, &mut flap, true
        ));
        assert!(!observe_bridge_state(
            &mut last, false, 2_000, &mut flap, false
        ));
        assert_eq!(flap.toggles_in_window(2_000), 0);
        assert!(!observe_bridge_state(
            &mut last, true, 3_000, &mut flap, false
        ));
        assert_eq!(flap.toggles_in_window(3_000), 1);
    }

    #[test]
    fn flap_thresholds_come_from_config() {
        let cfg = Config::default();
        assert_eq!(cfg.guard.flap_window_ms, 60_000);
        assert_eq!(cfg.guard.flap_threshold, 3);
    }

    #[tokio::test]
    async fn die_from_another_container_does_not_attribute_the_outage() {
        let metrics = Arc::new(Metrics::new());
        let start = Instant::now();
        let mut guard = Guard::new(Timings::default());

        let flow = handle_command(
            Some(Command::ContainerDie {
                name: "nightly-backup".to_string(),
                exit_code: 0,
            }),
            None,
            &mut guard,
            &metrics,
            &start,
            "zigbee2mqtt",
        )
        .await;
        assert_eq!(flow, Flow::Continue);

        let out = guard.step(Input::BridgeOffline, 100);
        assert_eq!(guard.state(), State::Suspect);
        assert!(!guard.is_attributed());
        assert!(out
            .iter()
            .all(|o| !matches!(o, Output::Event(Event::RestartSuppressed { .. }))));

        let mut guard = Guard::new(Timings::default());
        handle_command(
            Some(Command::ContainerDie {
                name: "zigbee2mqtt".to_string(),
                exit_code: 0,
            }),
            None,
            &mut guard,
            &metrics,
            &start,
            "zigbee2mqtt",
        )
        .await;
        let out = guard.step(Input::BridgeOffline, 100);
        assert_eq!(guard.state(), State::Planned);
        assert_eq!(guard.attribution(), Some(Reason::ComposeRecreate));
        assert!(out
            .iter()
            .any(|o| matches!(o, Output::StateChanged(State::Planned))));
    }

    #[tokio::test]
    async fn readiness_stays_false_while_the_broker_is_unreachable() {
        let metrics = Arc::new(Metrics::new());
        let (tx, rx) = mpsc::channel(8);
        let task = tokio::spawn(run(
            unreachable_broker_cfg(),
            Arc::clone(&metrics),
            rx,
            JoinSet::new(),
        ));

        // Several connection attempts and ticks happen within this window; none of
        // them may flip the readiness gauge, otherwise a container reports healthy
        // while no bridge state is being observed.
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(!metrics.mqtt_connected(), "readiness lied about the broker");

        tx.send(Command::Shutdown).await.expect("send shutdown");
        task.await
            .expect("runtime task panicked")
            .expect("runtime returned an error");
    }

    /// Minimal MQTT 3.1.1 broker: answers every CONNECT with CONNACK and every
    /// SUBSCRIBE with a SUBACK carrying `return_code` (`0x01` granted QoS 1,
    /// `0x80` refused), so a refused subscription is exercised end to end.
    mod fake_broker {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::{TcpListener, TcpStream};

        async fn read_packet(stream: &mut TcpStream) -> Option<(u8, Vec<u8>)> {
            let mut header = [0u8; 1];
            stream.read_exact(&mut header).await.ok()?;
            let mut remaining = 0usize;
            let mut multiplier = 1usize;
            loop {
                let mut byte = [0u8; 1];
                stream.read_exact(&mut byte).await.ok()?;
                remaining += usize::from(byte[0] & 0x7f) * multiplier;
                if byte[0] & 0x80 == 0 {
                    break;
                }
                multiplier *= 128;
            }
            let mut body = vec![0u8; remaining];
            stream.read_exact(&mut body).await.ok()?;
            Some((header[0], body))
        }

        pub async fn spawn(return_code: u8) -> (u16, tokio::task::JoinHandle<()>) {
            let listener = TcpListener::bind(("127.0.0.1", 0))
                .await
                .expect("bind fake broker");
            let port = listener.local_addr().expect("local addr").port();
            let handle = tokio::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        return;
                    };
                    tokio::spawn(async move {
                        while let Some((header, body)) = read_packet(&mut stream).await {
                            match header >> 4 {
                                // CONNECT -> CONNACK (session present = 0, accepted)
                                1 => {
                                    let _ = stream.write_all(&[0x20, 0x02, 0x00, 0x00]).await;
                                }
                                // SUBSCRIBE -> SUBACK for the requested packet id
                                8 if body.len() >= 2 => {
                                    let reply = [0x90, 0x03, body[0], body[1], return_code];
                                    let _ = stream.write_all(&reply).await;
                                }
                                // PINGREQ -> PINGRESP
                                12 => {
                                    let _ = stream.write_all(&[0xd0, 0x00]).await;
                                }
                                _ => {}
                            }
                        }
                    });
                }
            });
            (port, handle)
        }
    }

    fn fake_broker_cfg(port: u16) -> Config {
        let mut cfg = Config::default();
        cfg.mqtt.url = format!("mqtt://127.0.0.1:{port}");
        cfg.guard.tick_ms = 50;
        cfg.homeassistant.discovery = false;
        cfg
    }

    #[tokio::test]
    async fn readiness_stays_false_when_the_bridge_state_subscription_is_refused() {
        let (port, broker) = fake_broker::spawn(0x80).await;
        let metrics = Arc::new(Metrics::new());
        let (tx, rx) = mpsc::channel(8);
        let task = tokio::spawn(run(
            fake_broker_cfg(port),
            Arc::clone(&metrics),
            rx,
            JoinSet::new(),
        ));

        assert!(
            wait_until(|| metrics.mqtt_connected(), Duration::from_secs(5)).await,
            "the guard never completed CONNECT against the fake broker"
        );
        // Give a few ticks a chance to (wrongly) promote the refused SUBACK.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !metrics.bridge_state_subscribed(),
            "a refused SUBSCRIBE must not count as an accepted subscription"
        );

        tx.send(Command::Shutdown).await.expect("send shutdown");
        task.await
            .expect("runtime task panicked")
            .expect("runtime returned an error");
        broker.abort();
    }

    #[tokio::test]
    async fn readiness_follows_an_accepted_bridge_state_subscription() {
        let (port, broker) = fake_broker::spawn(0x01).await;
        let metrics = Arc::new(Metrics::new());
        let (tx, rx) = mpsc::channel(8);
        let task = tokio::spawn(run(
            fake_broker_cfg(port),
            Arc::clone(&metrics),
            rx,
            JoinSet::new(),
        ));

        assert!(
            wait_until(|| metrics.bridge_state_subscribed(), Duration::from_secs(5)).await,
            "an accepted SUBACK never marked the bridge state subscribed"
        );

        tx.send(Command::Shutdown).await.expect("send shutdown");
        task.await
            .expect("runtime task panicked")
            .expect("runtime returned an error");
        broker.abort();
    }

    #[tokio::test]
    async fn suppression_expires_while_the_broker_is_unreachable() {
        let metrics = Arc::new(Metrics::new());
        let (tx, rx) = mpsc::channel(8);
        let task = tokio::spawn(run(
            unreachable_broker_cfg(),
            Arc::clone(&metrics),
            rx,
            JoinSet::new(),
        ));

        tx.send(Command::PriorSignal {
            reason: "test".into(),
            window_ms: 200,
        })
        .await
        .expect("send prior signal");

        assert!(
            wait_until(|| metrics.window_active(), Duration::from_secs(3)).await,
            "the intent never opened a window"
        );
        // The regression this test exists for: 200 ms window, 50 ms tick, no
        // broker. The window must close anyway.
        assert!(
            wait_until(|| !metrics.window_active(), Duration::from_secs(3)).await,
            "suppression stayed open while the broker was unreachable"
        );

        tx.send(Command::Shutdown).await.expect("send shutdown");
        task.await
            .expect("runtime task panicked")
            .expect("runtime returned an error");
    }

    #[tokio::test]
    async fn listener_error_is_fatal() {
        let metrics = Arc::new(Metrics::new());
        let (_tx, rx) = mpsc::channel(8);
        let mut listeners = JoinSet::new();
        listeners.spawn(async {
            Err(anyhow::anyhow!(
                "http server stopped: simulated accept error"
            ))
        });

        let err = run(unreachable_broker_cfg(), metrics, rx, listeners)
            .await
            .expect_err("a dead listener must terminate the daemon");
        assert!(
            err.to_string().contains("http server stopped"),
            "the listener error must be propagated, got: {err:#}"
        );
    }

    #[tokio::test]
    async fn listener_exit_without_error_is_fatal() {
        let metrics = Arc::new(Metrics::new());
        let (_tx, rx) = mpsc::channel(8);
        let mut listeners = JoinSet::new();
        listeners.spawn(async { Ok(()) });

        let err = run(unreachable_broker_cfg(), metrics, rx, listeners)
            .await
            .expect_err("a listener that stopped must terminate the daemon");
        assert!(
            err.to_string().contains("listener stopped"),
            "unexpected listener exit must be reported, got: {err:#}"
        );
    }
}
