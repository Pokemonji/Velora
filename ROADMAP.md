# Velora roadmap

All milestones below are proposals unless explicitly identified as current code. There are no promised dates. See the [implementation inventory](README.md#start-here) before choosing a task.

## 1 · Make 1080p60 predictable

Both TCP and UDP currently exhibit FPS drops and stutter. UDP at 1080p is particularly unstable. Investigate Android presentation timing, queue drops, packet loss, late retransmissions and frequent keyframe requests before increasing resolution.

- **Baseline** — Repeat a fixed motion scene for ten minutes at 720p and 1080p on each transport. Publish hardware, network conditions, displayed FPS, p50/p95/p99 frame intervals, stalls, queue drops, repairs, retransmissions and keyframe requests. Separate decode from presentation. Measure input-to-display latency with a repeatable method.
- **Recovery** — Simulate loss, jitter and reordering. Compare deadline-aware reassembly, RTT-aware retransmission, adaptive FEC, congestion control and packet pacing. Reject improvements that trade smoothness for persistent input lag.
- **Adaptation** — Evaluate adaptive bitrate, FPS and resolution, automatic transport selection and zero-copy GPU pipelines. Change one variable per benchmark.
- **Proposed exit test** — On published reference hardware, sustain at least 59 displayed FPS on average with p95 frame intervals below 25 ms and no stalls over 250 ms in three ten-minute 1080p60 runs per transport on a clean network. Publish impaired-network results separately. This target has not been met or measured here.

## 2 · Separate physical input from virtual identity

Current code targets a virtual Xbox 360 controller. The goal is to let a generic Bluetooth gamepad on Android appear as a Nintendo Switch Pro Controller on Windows, regardless of the physical device brand.

1. Normalize input into timestamped device slots. Add custom mappings, dead zones, sensitivity curves, per-game profiles, battery status, multiple controllers, reliable hotplug and local co-op. Verify disconnects release held inputs.
2. Evaluate maintained virtual HID drivers, signing, licensing, OS support and game compatibility. Prototype selectable Xbox 360 and Xbox One-style, DualShock 4, DualSense, Switch Pro, individual and combined Joy-Cons and generic HID identities. Record unsupported capabilities per backend.
3. Explore gyroscope, accelerometer and touchpad forwarding. Test the return path for rumble, advanced haptics, adaptive triggers and force feedback with safe limits. Extend the model to racing wheels, pedals, shifters, flight sticks and HOTAS.
4. Investigate touchscreen layouts, phone-as-controller mode, explicit USB forwarding, keyboard/mouse mapping, raw mouse input, multi-touch and stylus support. Require consent per device.

## 3 · Expand after stability and security review

| Area | Proposed work |
| --- | --- |
| Graphics | Extend H.264 testing to HEVC and AV1. Evaluate NVIDIA NVENC, Intel QSV and AMD AMF, Direct3D 11/12, Vulkan, OpenGL and Metal. Benchmark 30–240 FPS, 1440p, 4K and eventually experimental 8K. Explore HDR10, 10-bit color, 4:4:4 chroma, VSync and VRR-aware presentation, upscaling, ultrawide and custom resolutions, virtual displays, multi-monitor and headless hosting. |
| Audio | Validate Opus and lossless PCM, then explore surround sound, adaptive jitter buffering, application-specific capture, virtual audio devices, opt-in microphone forwarding, voice communication, noise suppression and echo cancellation. |
| Connectivity | Extend Tailscale testing to WireGuard configurations, direct peer-to-peer connections, LAN discovery, IPv6, NAT traversal with STUN/TURN/ICE, optional self-hosted relays, QUIC, multipath, network handoff, automatic reconnect, bandwidth testing and Wake-on-LAN. |
| Security | Review authenticated end-to-end encryption, forward secrecy, session-key rotation, replay protection, QR pairing, trusted devices, revocation, optional MFA, granular guest permissions and view-only sessions. Require signed releases, secure updates and independent audits before broad deployment. Aim for no mandatory cloud account or telemetry. |
| Desktop | Design opt-in clipboard sync, drag-and-drop file transfer, remote printing, individual application streaming, seamless windows, monitor switching, authorized unattended access, privacy screen, remote power management, session recording and remote terminal access. Threat-model each permission first. |
| Platforms | Windows client, Linux and macOS hosts and clients, iOS/iPadOS, Steam Deck, Android TV, Raspberry Pi and browser receivers. Research Android hosting within platform restrictions. |
| Gaming | Steam, Epic and GOG integration, game detection, big-picture navigation, remote launching, per-game streaming profiles, remote local multiplayer, spectator mode, shared controllers, performance overlays, instant replay and experimental VR streaming. |
| Developers | Public protocol specification, modular Rust SDK, plugin API, custom controller drivers, encoder/decoder and transport backends, CLI, management API and self-hosted dashboard. Expand reproducible builds, automated tests, network simulation, public benchmarks, translations and community voting. |

[Propose a focused experiment](https://github.com/Pokemonji/Velora/issues/new/choose) with a success criterion and a rollback plan. Use issue reactions to help prioritize work.
