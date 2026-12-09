# Feature scope and roadmap

## Shipped

- **V1:** LibreLink Up source, Nightscout sink, and HTTP API with optional Bearer authentication.
- **V2:** MQTT v5 sink with Last Will, schema `v: 1`, and `_health` and `_stats` topics.
- **V3:** Home Assistant MQTT discovery, per-sink backfill, and a persistent dead-letter queue. See [the real-infrastructure checklist](../V3_VALIDATION.md).
- **V4:** Clock View at `/` and `/clock`, clock state at `/clock/state`, and `/api/v1/status` for runtime status.
- **V5:** MQTT mTLS, JWT-as-password, and Tailscale MagicDNS via the local `tailscaled` HTTP API.

## Deferred

- Nightscout Socket.IO upstream (V6). The stub was removed; see [the extension guide](../EXTENDING.md) for the verified wire contract.
- MQTT `_patients` publishing, TUI, webhook sink, parallel LibreLink Up and Nightscout upstreams, and Nightscout API v1 fallback.
