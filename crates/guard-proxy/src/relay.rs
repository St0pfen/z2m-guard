//! One proxied session: the Zigbee2MQTT client on one side, the broker on the other.
//!
//! The proxy terminates the downstream CONNECT, re-issues it upstream with the
//! same protocol level and the **client's will**, and then relays packets in both
//! directions. The will matters: if it were dropped, the broker would never
//! publish `offline` for the bridge when Z2M dies, and the availability topic the
//! whole design rests on would go stale.

use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::AsyncWriteExt;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::timeout;
use tracing::{info, warn};

use crate::allow::{allows_filter, allows_topic};
use crate::dedupe::Dedupe;
use crate::packet::{
    body, build_connack, build_connect, build_puback, build_pubcomp, build_pubrec, packet_type,
    parse_connect, parse_publish, parse_pubrel, parse_subscribe_at, publish_payload, read_packet,
    CONNACK, DISCONNECT, PINGREQ, PUBLISH, PUBREL, SUBSCRIBE,
};
use crate::{RelaySettings, Stats};

pub async fn run_session(
    down: TcpStream,
    settings: Arc<RelaySettings>,
    stats: Arc<Stats>,
    dedupe: Arc<Mutex<Dedupe>>,
) {
    let peer = down
        .peer_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|_| "?".into());

    let session_id = stats.sessions.fetch_add(1, Ordering::Relaxed) + 1;
    match session(down, &settings, &stats, &dedupe, session_id).await {
        Ok(()) => info!(peer, "proxy session closed"),
        Err(e) => {
            stats.session_errors.fetch_add(1, Ordering::Relaxed);
            warn!(peer, error = %e, "proxy session ended with an error");
        }
    }
}

async fn session(
    mut down: TcpStream,
    settings: &RelaySettings,
    stats: &Stats,
    dedupe: &Mutex<Dedupe>,
    session_id: u64,
) -> std::io::Result<()> {
    // ---- downstream CONNECT ---------------------------------------------------
    let Some(connect_pkt) = read_or_none(&mut down).await? else {
        return Ok(());
    };
    let Some(connect) = parse_connect(&connect_pkt) else {
        warn!("first packet was not a CONNECT, closing");
        return Ok(());
    };
    let level = connect.protocol_level;

    // ---- will allowlist -------------------------------------------------------
    // A will is a publish the broker makes on the client's behalf, so it is the
    // third publish path and must pass the same fail-closed check — before the
    // upstream broker is contacted at all.
    if let Some(w) = &connect.will {
        if !allows_topic(&settings.allow, &w.topic) {
            stats.denied.fetch_add(1, Ordering::Relaxed);
            warn!(topic = %w.topic, "will outside the allowlist, closing (fail closed)");
            return Ok(());
        }
    }

    // ---- upstream CONNECT -----------------------------------------------------
    let mut up = match timeout(
        Duration::from_secs(10),
        TcpStream::connect(settings.upstream),
    )
    .await
    {
        Ok(Ok(s)) => s,
        other => {
            let why = match other {
                Ok(Err(e)) => e.to_string(),
                _ => "timeout".to_string(),
            };
            warn!(upstream = %settings.upstream, error = %why, "cannot reach upstream broker");
            // Answer instead of dropping the socket: a silent close looks like a
            // broker restart to Z2M and hides the actual cause.
            down.write_all(&build_connack(level, false, 0x03)).await?; // server unavailable
            return Ok(());
        }
    };

    // The id comes from this session's own increment, never a later load of the
    // shared counter, or concurrent sessions could claim the same broker id.
    let upstream_id = format!("{}-{}", settings.client_prefix, session_id);
    up.write_all(&build_connect(
        level,
        &upstream_id,
        connect.will.as_ref(),
        settings.username.as_deref(),
        settings.password.as_deref(),
        connect.keep_alive,
    ))
    .await?;

    let Some(connack) = read_or_none(&mut up).await? else {
        warn!("upstream closed before CONNACK");
        down.write_all(&build_connack(level, false, 0x03)).await?;
        return Ok(());
    };
    if packet_type(&connack) != CONNACK || body(&connack).len() < 2 {
        warn!("upstream's first reply was not a CONNACK");
        return Ok(());
    }
    let code = body(&connack)[1];
    down.write_all(&connack).await?;
    if code != 0 {
        warn!(code, "broker refused the upstream connection");
        return Ok(());
    }
    info!(
        client = %connect.client_id,
        level,
        will = connect.will.as_ref().map(|w| w.topic.as_str()).unwrap_or("-"),
        upstream_id,
        "proxy session established"
    );

    // ---- relay ----------------------------------------------------------------
    let (dr, mut dw) = down.into_split();
    let (ur, mut uw) = up.into_split();
    // QoS 2 publishes the dedupe acknowledged itself: their PUBREL arrives later
    // on the same session and must be completed locally, never forwarded.
    let mut deduped_qos2 = HashSet::new();

    // `read_packet` consumes the socket incrementally and is not cancellation safe,
    // so it must not be polled inside `select!`: when either branch completes, the
    // other direction's half-read packet would be dropped and the stream desynced.
    // Each direction reads whole packets in its own task and hands them over a
    // channel, whose `recv()` is cancellation safe.
    let (mut client_rx, client_reader) = spawn_reader(dr);
    let (mut upstream_rx, upstream_reader) = spawn_reader(ur);

    let outcome = loop {
        tokio::select! {
            r = client_rx.recv() => match r {
                Some(Ok(Some(pkt))) => {
                    let mut client = ClientSide {
                        downstream: &mut dw,
                        deduped_qos2: &mut deduped_qos2,
                    };
                    match forward_client(
                        pkt, level, settings, stats, dedupe, &mut client, &mut uw,
                    ).await {
                        Ok(true) => {}
                        Ok(false) => break Ok(()),
                        Err(e) => break Err(e),
                    }
                }
                Some(Ok(None)) | None => break Ok(()),
                Some(Err(e)) => break Err(e),
            },
            r = upstream_rx.recv() => match r {
                Some(Ok(Some(pkt))) => {
                    let last = packet_type(&pkt) == DISCONNECT;
                    if let Err(e) = dw.write_all(&pkt).await {
                        break Err(e);
                    }
                    if last { break Ok(()); }
                }
                Some(Ok(None)) | None => break Ok(()),
                Some(Err(e)) => break Err(e),
            },
        }
    };

    client_reader.abort();
    upstream_reader.abort();
    let _ = dw.shutdown().await;
    let _ = uw.shutdown().await;
    outcome
}

type ReaderPair = (
    mpsc::Receiver<std::io::Result<Option<Vec<u8>>>>,
    tokio::task::JoinHandle<()>,
);

/// Reads whole packets off one half of a session in a task of its own and sends
/// each result down the channel, ending after EOF or the first error.
fn spawn_reader(mut r: OwnedReadHalf) -> ReaderPair {
    let (tx, rx) = mpsc::channel(16);
    let handle = tokio::spawn(async move {
        loop {
            let result = read_packet(&mut r).await;
            let done = !matches!(result, Ok(Some(_)));
            if tx.send(result).await.is_err() || done {
                break;
            }
        }
    });
    (rx, handle)
}

async fn read_or_none(s: &mut TcpStream) -> std::io::Result<Option<Vec<u8>>> {
    match timeout(Duration::from_secs(10), read_packet(s)).await {
        Ok(r) => r,
        Err(_) => {
            warn!("handshake timed out");
            Ok(None)
        }
    }
}

/// The downstream side plus the QoS 2 packet ids the dedupe acknowledged itself.
struct ClientSide<'a> {
    downstream: &'a mut OwnedWriteHalf,
    deduped_qos2: &'a mut HashSet<u16>,
}

/// Relays one client → broker packet. Returns `false` when the session must end.
async fn forward_client(
    pkt: Vec<u8>,
    level: u8,
    settings: &RelaySettings,
    stats: &Stats,
    dedupe: &Mutex<Dedupe>,
    client: &mut ClientSide<'_>,
    upstream: &mut OwnedWriteHalf,
) -> std::io::Result<bool> {
    match packet_type(&pkt) {
        PUBLISH => {
            let Some(info) = parse_publish(&pkt) else {
                warn!("malformed PUBLISH, closing");
                return Ok(false);
            };
            if !allows_topic(&settings.allow, &info.topic) {
                stats.denied.fetch_add(1, Ordering::Relaxed);
                warn!(topic = %info.topic, "publish outside the allowlist, closing (fail closed)");
                return Ok(false);
            }

            let payload = publish_payload(&pkt, &info);
            let forward = {
                // A poisoned lock only means another session panicked while holding
                // it; the window is still usable, so recover instead of failing.
                let mut d = dedupe.lock().unwrap_or_else(|e| e.into_inner());
                d.should_forward(&info.topic, payload, info.retain, Instant::now())
            };
            if !forward {
                stats.deduped.fetch_add(1, Ordering::Relaxed);
                // The publish must still be acknowledged, or Z2M retransmits exactly
                // the storm the dedupe just removed. QoS 1 ends with PUBACK; QoS 2
                // needs PUBREC, and the client's later PUBREL is answered with
                // PUBCOMP in the PUBREL branch below.
                if let Some(id) = info.packet_id {
                    if info.qos == 2 {
                        client.deduped_qos2.insert(id);
                        client
                            .downstream
                            .write_all(&build_pubrec(level, id))
                            .await?;
                    } else {
                        // Acknowledge to the *client*, never upstream: the broker
                        // has not seen this packet and its state knows nothing of it.
                        client
                            .downstream
                            .write_all(&build_puback(level, id))
                            .await?;
                    }
                }
                return Ok(true);
            }
            if info.qos == 2 {
                if let Some(id) = info.packet_id {
                    // Forwarded normally; its PUBREL belongs to the broker now.
                    client.deduped_qos2.remove(&id);
                }
            }
            upstream.write_all(&pkt).await?;
        }
        PUBREL => {
            if let Some(id) = parse_pubrel(&pkt) {
                if client.deduped_qos2.remove(&id) {
                    // Complete the acknowledged QoS 2 exchange to the client only:
                    // the broker never saw the publish this PUBREL belongs to.
                    client
                        .downstream
                        .write_all(&build_pubcomp(level, id))
                        .await?;
                    return Ok(true);
                }
            }
            upstream.write_all(&pkt).await?;
        }
        SUBSCRIBE => {
            let Some((_, filters)) = parse_subscribe_at(&pkt, level) else {
                warn!("malformed SUBSCRIBE, closing");
                return Ok(false);
            };
            if let Some(f) = filters.iter().find(|f| !allows_filter(&settings.allow, f)) {
                stats.denied.fetch_add(1, Ordering::Relaxed);
                warn!(filter = %f, "subscription outside the allowlist, closing (fail closed)");
                return Ok(false);
            }
            upstream.write_all(&pkt).await?;
        }
        PINGREQ | DISCONNECT => {
            upstream.write_all(&pkt).await?;
            if packet_type(&pkt) == DISCONNECT {
                return Ok(false);
            }
        }
        _ => upstream.write_all(&pkt).await?,
    }
    Ok(true)
}
