# Spante

License-free 16-track network audio from the Pioneer DJ TORAIZ SP-16 to a
desktop PC/Mac: one multicast flow, static config, no PTP, no discovery, no
Audinate IP anywhere in the chain. Built for low-latency live monitoring,
capture, and per-track metering on Mac and Windows.

Sister project to [sp16dante](https://github.com/hdslave/sp16dante) (private):
that one speaks native Dante for pro gear and Dante Controller; this one speaks
a minimal RTP-based protocol ([spec](docs/protocol-v0.md)) to a purpose-built
desktop receiver. The SP-16 can serve both at once — they share nothing but the
audio.

## Status

| Milestone | State |
|---|---|
| 0. Protocol v0 spec | done — [docs/protocol-v0.md](docs/protocol-v0.md) |
| 1. Container proof (C sender → Rust file receiver, bit-exact gate) | next |
| 2. Mac CLI receiver with live output | after 1 |
| 3. Windows receiver (same codebase: `cpal` + `rubato`) | after 2 |
| 4. UI + per-track meters | after 3 |
| 5. SP-16/DriftOS sender endpoint | with the unit work |

## Layout

- `docs/protocol-v0.md` — the wire protocol (start here).
- `tx/` — C sender (container proof first, unit/DriftOS later).
- `rx/` — Rust receiver (`cpal` output, `rubato` resampling; file sink for
  proofs, live sink for desktop).

## License

MIT OR Apache-2.0 (`LICENSE-MIT`, `LICENSE-APACHE`) — same as the Rust audio
stack it builds on. No GPL, no copyleft, no patent-encumbered protocols.
