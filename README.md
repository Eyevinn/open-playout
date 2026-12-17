# open-playout

Playout video server in Rust + GStreamer. Reads a playlist of TAMS references, plays it out as
MPEG-TS over SRT, and provides a WHEP endpoint as confidence monitor.

Design decisions: see ADR 0001 in `Eyevinn/agent-team-open-playout` (`docs/adr/`).

```bash
cargo run -p playout-server -- examples/playlist.json
```
