# z2m-guard

Tells a **planned** Zigbee2MQTT restart apart from a **real** Zigbee outage — and
publishes that verdict where your alarm chain can read it.

> Status: M4 — running in production on a Docker-based Home Assistant stack; static
> musl artifacts, SBOM and a multi-arch image ship with every tag.

## The problem

Every `docker compose up -d` recreates the Zigbee2MQTT container. For ~9 seconds
(measured: 8.7 s) every Zigbee entity goes `unavailable`, because all of them share
one availability topic:

```json
"availability": [{ "topic": "zigbee2mqtt/bridge/state",
                   "value_template": "{{ value_json.state }}" }]
```

Any alarm rule, automation or bridge that watches those entities fires — for a
routine container update. Worse, Z2M republishes its whole discovery tree on
startup, which on the reference host produced **179 messages / 4.49M tokens** in a
single weekly run.

## The idea

A small daemon subscribes to `zigbee2mqtt/bridge/state`, correlates the flap with a
pre-restart signal or container events, and publishes:

- `binary_sensor.z2m_guard_suppress` — `on` while the window is attributed
- `sensor.z2m_guard_state` — `idle | suspect | planned | settling | outage_confirmed`
- `sensor.z2m_guard_last_restart` — duration of the last suppressed downtime
- `sensor.z2m_guard_outages` — total unattributed outages that escalated
- Prometheus metrics (`z2m_guard_suppressed_events_total{reason}` …)
- JSON-Lines events on stdout

## How it decides

| Situation | Verdict |
|---|---|
| pre-restart signal, then bridge goes away | **planned**, suppressed |
| container exit code 0 within 30 s of the flap | **planned**, suppressed |
| container exit code ≠ 0 or no attribution | **suspect** → 15 s grace |
| still gone after grace | **outage_confirmed**, suppression OFF, alarm passes |
| bridge back | **settling** for 20 s, then idle |

**Safety property:** suppression is never unbounded. Every suppression is attached
to a deadline, and an outage nobody asked for escalates after 15 s instead of being
swallowed. Proven by property tests over random input sequences.

## Install

You do not need a Rust toolchain to run this. Every tagged release publishes
static musl binaries (`x86_64` and `aarch64`), a CycloneDX SBOM, the licence
texts and a multi-arch image (`linux/amd64` + `linux/arm64`) —
<https://github.com/St0pfen/z2m-guard/releases>. This tree can also be built
from source; both paths end in the same `z2m-guard --config …` process.

### From a release

Binary (here `x86_64`; on arm64 substitute `aarch64`):

```bash
VERSION=0.1.3
BASE="https://github.com/St0pfen/z2m-guard/releases/download/v${VERSION}"
BIN="z2m-guard-${VERSION}-x86_64-unknown-linux-musl"
curl -fsSLO "$BASE/$BIN" && curl -fsSLO "$BASE/$BIN.sha256"
sha256sum -c "$BIN.sha256"            # run in the directory you downloaded into
install -m 0755 "$BIN" /usr/local/bin/z2m-guard
z2m-guard --version                   # z2m-guard 0.1.3
```

Config and secrets are the same as for a source build: `config.toml` from
`config/example.toml`, `Z2M_GUARD_MQTT_PASSWORD` and `Z2M_GUARD_HTTP_TOKEN` in
the environment — `docs/INSTALL.md` (Variant B) walks through systemd and the
broker ACL.

Container image (public, no registry login needed):

```bash
docker pull ghcr.io/st0pfen/z2m-guard:0.1.3
```

Point `image:` in `deploy/docker-compose.snippet.yml` at it instead of
`z2m-guard:local`, or build that tag yourself from this tree:

```bash
docker build -t z2m-guard:local .
```

Pin the full version in production — `:latest` moves, and the image tags are
per release.

### From source

```bash
docker build -t z2m-guard:local .    # source build in-container
```

Or a static musl binary (`Build & release` below). Step-by-step guide for both
paths: **`docs/INSTALL.md`** — compose variant, systemd variant, HA entities,
ACL, monitoring, troubleshooting, and why HACS/the Marketplace cannot install
this.

## Deploy

```bash
# service definition: deploy/docker-compose.snippet.yml
# config:             config/example.toml
# HA package:         deploy/homeassistant/z2m_guard.yaml
# Prometheus:         deploy/prometheus/scrape-snippet.yml
```

Announce a planned restart so it is attributed:

```bash
Z2M_GUARD_HTTP_TOKEN=… ./deploy/restart-z2m.sh 180
```

That posts an intent, then runs `docker compose up -d --force-recreate` for Z2M.

## Measured on the reference host

- planned recreate → `suppressed_events_total{reason="prior_signal"} = 1`,
  `outage_confirmed_total = 0`, downtime 8727 ms
- unexplained `docker stop` → `outage_confirmed_total = 1` after 15.5 s,
  suppression released, alarm passes

## Limitations

- Docker attribution needs either the pre-restart script (recommended, no
  privileges) or events piped on stdin (`--features stdin-events`). Reading the
  Docker socket directly is deliberately not implemented in v0.1: it is
  root-equivalent host access.
- The MQTT connection is **plain TCP**. `mqtts://` is rejected, and since 0.1.2
  the binary links no TLS stack at all — the one it used to carry was an EOL
  `rustls-webpki` branch with open advisories (see `SECURITY.md`). Keep the broker
  on a private network as the reference stack does.
- The guard observes; it does not restart anything.
- Discovery republish storms turned out **not** to come from Zigbee2MQTT: a measured Z2M
  restart published a single discovery message, while the 106 retained `homeassistant/#`
  configs are delivered to every consumer that subscribes (Home Assistant on restart).
  Proxy mode (M5) is therefore shipped as a tool — `--features proxy` /
  `--build-arg FEATURES=proxy` plus `[proxy] enabled = true` — and is **not** enabled in
  production, because it cannot reduce that traffic. Numbers in `docs/PROXY.md`.
- Runs under a dedicated Mosquitto user with a least-privilege ACL
  (`deploy/mosquitto/acl.example`); it does not use the shared service credential.

## Build & release

```bash
cargo build --release
./deploy/build-release.sh             # static musl binary + SHA256SUMS + CycloneDX SBOM
docker buildx build --platform linux/amd64,linux/arm64 -t z2m-guard:0.1.3 .
```

Full checklist: `docs/RELEASE.md`. Internals and the decisions behind them:
`docs/ARCHITECTURE.md`. Security model: `SECURITY.md`.

## Status / roadmap

- [x] M0 — workspace, licences, CI
- [x] M1 — core state machine (pure, 20 tests incl. 3 properties)
- [x] M2 — MQTT + Home Assistant discovery
- [x] M3 — attribution (pre-restart signal, docker events parser) + deployment
- [x] M4 — static musl artifacts, SBOM, multi-arch image, docs, release pipeline
- [x] M5 — optional proxy mode (implemented, measured, not enabled in production — see Limitations)

## Contributing

Issues use templates (bug reports ask for version, Z2M version and MQTT protocol —
those three answer most questions). Pull requests are expected to state what they
actually ran: `cargo fmt --check`, `clippy -D warnings`, `cargo test --workspace
--all-features`, and for I/O changes a run against a real broker.

Rules that are not negotiable: the guard writes only to `z2m_guard/#` and its own
discovery configs, never to `zigbee2mqtt/#`; it never gets the Docker socket; and
every suppression window stays deadline-bound.

## Licence

Dual-licensed under **MIT OR Apache-2.0**, at your option — the Rust ecosystem
default. Pick MIT if you want the shortest possible terms, Apache-2.0 if you want
the explicit patent grant. Both are GPLv3-compatible, so the tool can be bundled
into a GPL distribution.

- `LICENSE-MIT`, `LICENSE-APACHE` — the full texts
- `THIRD-PARTY.md` — every one of the 143 linked crates with its SPDX identifier;
  all permissive, no copyleft. Generated by `scripts/license-notices.py`
- release artifacts ship `THIRD-PARTY-LICENSES.txt` (verbatim texts) so the
  attribution terms travel with the binary

Contributions are accepted under the same dual licence (Apache-2.0 §5); no CLA.

## Wiki

The wiki is generated from `wiki/` (`Home.md`, `_Sidebar.md`, `_Footer.md`); the
installation page is built from `docs/INSTALL.md` at publish time, so it cannot
drift from the reviewed file:

```bash
./scripts/publish-wiki.sh
```

## CI

Two workflows live in `.github/workflows/`: `ci.yml` (fmt, clippy `-D warnings`,
tests, `cargo audit`, an MSRV build on 1.85, and a job that builds the image and
actually starts it) and `release.yml` (tag push → musl binaries for amd64/arm64,
CycloneDX SBOM, licence notices, multi-arch image pushed to GHCR, release with
every asset attached).
