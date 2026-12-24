# How a frame reaches the phone

The Windows launcher and streaming executables are separate processes. Start with these paths when tracing the paired application. Other binaries in the workspace include probes and experiments.

| Stage | Code to inspect | Boundary |
| --- | --- | --- |
| Configure and pair | `crates/host-ui/src/main.rs` and `secure_pairing.rs` | Validate peer, probe receiver capabilities and launch a sibling executable |
| Capture and encode | `crates/host/src/bin/network_managed.rs`, `network_udp.rs` and `src/encoder/` under the host crate | Convert Windows frames and submit them to Media Foundation for H.264 encoding |
| Deliver | `video_wire.rs`, `video_wire_udp.rs` and `tailnet_socket.rs` in the host source | TCP delivery or UDP fragments with repair and resend logic |
| Reassemble and display | `HybridVideoAssembler.kt`, `HybridDecodePipeline.kt` and `StreamActivity.kt` | Assemble access units, queue decoding and present output on Android |
| Play sound | `audio_wire.rs` and `StreamAudioReceiver.kt` | Follow audio timing separately from video |
| Return input | `StreamingGamepad.kt`, `RemoteDesktopInput.kt` and the host controller wire modules | Forward input toward Windows, optionally backed by a virtual Xbox 360 device |

Kotlin files live under `android/client/app/src/main/java/com/example/velora/`. The Android receiver listens first. Windows initiates the connection to the phone. With the default base port 47990, the capability probe targets 47992. Consult the specific transport before changing firewall rules.

## Trust boundaries

Android's `SecurePairing.kt` selects a VPN address. The launcher checks the peer using Tailscale status, uses a challenge response and stores remembered keys with Windows DPAPI. Android includes encrypted key handling. These controls do not establish that every media or input packet has application-level encryption or authentication. Review the child process and secondary sockets independently. Do not assume standalone diagnostic binaries inherit launcher checks.

## Finding a stall

1. Repeat one scene with the same host, receiver, refresh rate and bitrate. Start with TCP and then change only the transport.
2. Compare capture and encoder throughput with received, assembled, decoded and displayed frames. Record queue drops, expired frames, repairs, resend requests and keyframe requests where available.
3. If decode stays steady while presentation stalls, examine output scheduling and display cadence. If access units expire first, compare arrival jitter with repair deadlines.
4. Use monotonic intervals on each device. Cross-device timestamps require clock alignment. Mark unavailable measurements as unknown. Avoid logging frame contents or credentials.
