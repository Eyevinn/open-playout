# SPIKE-M4: TURN over TCP/TLS through webrtcbin (S0/S1)

Example: `cargo run -p playout-pipeline --example spike_m4 -- --turn 'turn://USER:PASS@127.0.0.1:3479?transport=tcp' --policy relay`
Two `webrtcbin` in one process (sendonly H.264 answerer = monitor, recvonly offerer = client), both with the same TURN server and
`ice-transport-policy`, non-trickle SDP exchange in-process. GStreamer 1.28.7, libnice 0.1.24, coturn 4.18 (`--no-udp`, TCP + TLS
listeners on loopback, `--use-auth-secret`, `--allow-loopback-peers`). Times are loopback, ms.

## Results

| Case | Result |
|---|---|
| `turn://..?transport=tcp`, policy `relay`, REST creds | WORKS. answer has only `relay` candidates; gather ~110 ms; answer applied -> ICE connected 80-100 ms; frames flow (~190 frames / 3 s at 15 fps incl. startup). `get-stats` selected pair relay/relay on both ends. |
| same, policy `all` | works; candidates host+srflx+relay (TCP host/srflx candidates also exist); connected ~225 ms |
| `turns://..?transport=tcp` against coturn TLS port | "works" but ONLY because coturn auto-detects plaintext on its TLS port. A capture proxy shows the first client bytes are `0003 0014 2112a442` = a plaintext STUN Allocate. **No TLS handshake and no ssltcp pseudo-handshake is sent at all**: libnice 0.1.24 `turns:` == plain TURN/TCP (credentials' username in clear, integrity HMAC only). |
| `turns://` against a TLS-only server (python TLS terminator in front of coturn) | FAILS: gathering returns instantly with zero candidates, never connects (20 s). |
| `turn://` to a loopback shim that does real TLS (verifying CA, SNI `localhost`, TLS 1.3) to the TLS-only server | WORKS: gather ~100 ms, connected ~85 ms, frames flow. Same path with a wrong CA: handshake fails in the shim, webrtcbin gets zero relay candidates, never connects (no fallback to plaintext, no host candidates in relay mode). |
| REST username `1797594161:playout`, `:` escaped as `%3A` (password percent-encoded, base64 has `+/=`) | WORKS. |
| same with raw `:` in the userinfo | FAILS silently: `add-turn-server` returns true, zero relay candidates, no connection. Must escape (`%3A`) and percent-encode the credential. |
| wrong password | `add-turn-server` returns true, gathering completes in ~105 ms with ZERO candidates, no error signal; session just never connects (20 s). |
| `transport=udp` against a TCP-only coturn | no relay candidate; gather "completes" only after ~2 s (allocation timeout); never connects. |
| no `transport=` parameter | connected, but gather took ~2 s (UDP attempt first). Always pass `transport=` explicitly. |

Candidate "protocol" in SDP/stats for a relay candidate is `UDP` (the relayed address is UDP at the TURN server); the transport to the TURN
server (TCP/TLS) is not visible in webrtcbin stats (`relay-protocol` is empty). Proof of TCP: coturn log lists only `tcp or tls connected`
sessions (no UDP listener exists) and the capture proxy sees the STUN bytes on the TCP connection.

## Decisions / recommendations
1. **D6: keep the TLS shim. `turns:` passthrough is NOT usable**: libnice sends plaintext on a `turns` connection. Passing `turns://` through would be a silent downgrade to cleartext (and fails against any TLS-only server). The shim must verify the certificate (webpki roots + `WHEP_TURN_CA_FILE`, SNI = host); webrtcbin gets `turn://user:pass@127.0.0.1:<shim port>?transport=tcp`. A failing shim handshake appears to webrtcbin as "no relay candidates", so the monitor must treat it as `ice_gather_timeout`.
2. Server-side TURN URL builder (`IceServer.urls` for webrtcbin): `turn://{pct(user)}:{pct(cred)}@host:port?transport=tcp|udp`, percent-encode everything outside unreserved (`:` -> `%3A`, `+`->`%2B`, `/`->`%2F`, `=`->`%3D`). Always emit `transport=`. Never pass `turns://` to webrtcbin.
3. **Gathering detection**: a failed relay (bad creds, unreachable, wrong CA) produces gathering-complete with 0 candidates quickly (~0.1 s) or after ~2 s, not an error. `create_session` must inspect the local description: relay policy with 0 `typ relay` candidates -> `GatherTimeout` (504) immediately; and `connect_timeout` closes sessions that never connect. Also `add-turn-server` returning true proves nothing about the server.
4. **Timing for `gather_timeout`**: loopback TCP TURN gather ~0.1 s; UDP-timeout failure mode 2 s. The default 4 s is adequate; remote TURN adds RTT x ~3 (TCP connect + 401 challenge + allocate) so keep 4 s (configurable) and the "wait up to 2x if no relay yet" rule from the Risks section.
5. Non-trickle answers carry all candidates; relay-only answer SDP contains only `typ relay` (no host/srflx leaked), as required by D9.

## Method notes
Harness: `scripts/turn-harness.sh` (QA) was used to confirm profiles; since only one instance may run, the numbers above come from a private coturn (same flags) on ports 3479/5350, and a throwaway python TLS terminator/shim stand-in. The rustls shim in `playout-server` is the production equivalent of the python shim; its behaviour (framed byte stream copy) is what was validated.

## Addendum found while building the monitor
- **Loopback host candidates**: libnice offers no 127.0.0.1 candidate and on this machine UDP to the LAN address of the same host does not loop back, so two webrtcbins in one process cannot connect with `policy=all`. Fix: `webrtcbin.property::<glib::Object>("ice-agent").emit_by_name::<bool>("add-local-ip-address", &[&"127.0.0.1"])` gives a 127.0.0.1 UDP host candidate; connect in ~100 ms. The monitor does this for `policy=all` when env `WHEP_ICE_LOOPBACK=1` (test hook, read once at monitor creation).
- **Payload types are not remapped by webrtcbin**: the answer uses the offer's PT (e.g. 102) but the sender keeps whatever PT its payloader writes (96): connected, 0 frames. So the monitor uses one rtph264pay/rtpopuspay per viewer with `pt` = the viewer's offered PT (also gives per-viewer SSRC/seqnum), after pruning the offer to one H.264/Opus PT.
- **Caps intersection**: x264 constrained-baseline gives `profile-level-id=42c016` (+ sprop-parameter-sets) in payloader caps, which does not intersect a browser offer's `42e01f`. Fixed with a CAPS-event rewrite probe on the viewer payloader src pad (capssetter produced "not a real subset" warnings).
- **Teardown order**: set webrtcbin to NULL first (its sink pads flush and unblock the upstream streaming threads), upstream-first deadlocks on the payloader's stream lock.
- **ICE restart**: webrtcbin keeps its local credentials and does not re-announce candidates after a remote-credential change; the restart answer reuses the previous answer's candidates.
- **Relay over TCP TURN, monitor end to end** (QA harness `tcp-static`, both ends relay-only): answer 129 ms, first media 1.06 s, answer has only `typ relay`, selected pair relay (test `relay_only_over_tcp_turn_when_a_turn_server_is_provided`, env `M4_TURN_URL/USER/CRED`).
