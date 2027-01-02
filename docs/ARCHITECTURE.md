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

## Locating uneven frame delivery on Android

Start with negotiated UDP video in `StreamActivity.kt`. This path connects
`HybridUdpReception` to `HybridAsyncRenderer` through `HybridDecodeQueue`.
The synchronous decoder in the activity has a different output path.

| Observation | Clock and meaning |
| --- | --- |
| Assembly | In `HybridDecodePipeline.kt`, the receiver samples `System.nanoTime()` just before `assembler.poll(now)`. On success that sample becomes `arrivalNanos`. It excludes time spent waiting for fragments. |
| Codec input | In `HybridAsyncRenderer.pump`, sample phone monotonic nanoseconds just before `queueInputBuffer`. Subtract arrival to estimate queue and input wait. The picture PTS is in microseconds on the media timeline. Use it to match frames within a codec token. |
| Codec output | Sample the same phone clock on entry to `onOutputBufferAvailable`. Input to output includes callback scheduling. A timed `releaseOutputBuffer` specifies a requested presentation time. |
| Render | Use the nanoseconds supplied to `setOnFrameRenderedListener` for surface render intervals. Callback delivery can be batched. A render event cannot establish physical panel scanout time. |

### Proposed opt-in trace for issue #5

Reuse the existing listener and match by codec token and PTS. Keep a fixed
ring of 120 records with six 64-bit values (token, PTS and four times) and
two 32-bit values (queue depth and outcome). That's 6,720 bytes of payload
using primitive arrays, plus array headers and counters. Budget two additional
clock reads per picture and constant-time writes. Measure overhead by repeating
the same motion scene with tracing off and on. Keep the trace off by default.

After warm-up, run 60 seconds with the same stream settings and refresh rate.
Compare median and p95 gaps between consecutive outputs and between consecutive
renders for matched frames within each uninterrupted codec epoch. Report queue
depth at input, invalidated outputs, pacing drops and unmatched samples separately.
If the listener is unavailable, mark render cadence unknown. Never infer a drop
from a missing callback alone. Share aggregate results only.

If arrival gaps are regular but queue wait rises, inspect input availability.
If output gaps are regular but render gaps spike, inspect pacing and surface
scheduling. Check for a reset or loss recovery before attributing a gap to
the decoder.
