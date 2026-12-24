# Velora

**Experimental open-source remote computing and gaming from a Windows PC to an Android device.** The host is written in Rust and the receiver in Kotlin.

**Developed by ChatGPT under human direction.** The project creator set the requirements, tested builds, provided feedback and made development decisions. OpenAI Codex also assisted with documentation and publication.

[Alpha release](https://github.com/Pokemonji/Velora/releases/tag/v0.1.0-alpha.1) · [Architecture](docs/ARCHITECTURE.md) · [Roadmap](ROADMAP.md) · [Contribute](CONTRIBUTING.md) · [Security](SECURITY.md)

## Start here

This is a source alpha for developers and testers. Both transports can stutter and lose frames. **1080p over UDP is highly unstable.** Start with TCP at 720p on devices you own. Stable 1080p60 is the next goal. Pairing and session security need independent validation.

| Area | Present in source | What still needs testing |
| --- | --- | --- |
| Video | Windows capture, Direct3D 11 conversion and hardware H.264 encoder selection | GPU and driver compatibility |
| Receiver | Android MediaCodec decoding and surface presentation | Hardware acceleration on each device, frame pacing and latency |
| Transport | TCP and experimental UDP video, FEC repair and retransmission logic | Loss recovery, queue pressure and keyframe frequency |
| Audio and input | Audio capture and playback, gamepad forwarding and ViGEm Xbox 360 emulation | Sync, reconnects and driver compatibility |
| Connectivity | Tailscale IPv4 checks and key-based pairing | Authentication coverage across channels and reconnects |

These are implementation observations. No end-to-end build or device combination is certified for this release. The paired application requires Tailscale, including when both devices share Wi-Fi. Direct LAN support and selectable virtual controller identities are proposals.

## Build the Windows host

Install stable Rust with the MSVC toolchain, Visual Studio C++ Build Tools and the Windows SDK. From the repository root in PowerShell, run

```powershell
cargo build --locked --release -p host --bin network_managed --bin network_udp
cargo build --locked --release -p velora-host-ui
.\target\release\velora-host-ui.exe
```

Keep both network executables beside the launcher. The launcher selects one based on the transport setting. Virtual gamepad support uses ViGEmBus.

## Build the Android receiver

Open `android/client` in Android Studio with Android SDK 37 and JDK 25 available. Connect an Android device running API 24 or later with USB debugging enabled. From that directory run `sh ./gradlew :app:installDebug` or `.\gradlew.bat :app:installDebug` on Windows.

## Pair and stream

1. Connect both devices to the same private Tailscale network. Make sure the Windows Tailscale CLI can see the phone.
2. Open the Android streaming screen and tap **Pair with Windows**. Transfer the key privately to the host launcher.
3. Enter the phone's Tailscale IPv4 address in the launcher. Match the video port on both devices (default 47990).
4. Tap **Start receiving** on Android, then start the Windows stream. If the capability check fails, check the receiver and tailnet rules for TCP port 47992 (video port plus two). Avoid public port forwarding.

The launcher protects saved pairing keys with Windows DPAPI. Use **Forget pairing** to remove a saved host key. Pair again after switching Android installations.

## Troubleshooting

- **No connection** — Check that the phone sees exactly one eligible VPN address, the host sees the peer in Tailscale and both sides use the same port. Start the receiver first.
- **Video freezes** — Return to TCP at 720p. Record whether audio and input continue. Compare the same scene on both transports before changing bitrate.
- **No gamepad** — Confirm Android recognizes the physical controller, then check for the virtual Xbox 360 device on Windows. Review driver provenance before installing any kernel driver.

## Help build Velora

Developers, testers and translators are welcome. Start by documenting a reproducible stutter case, testing controller hotplug or reviewing the pairing flow. [Open an issue](https://github.com/Pokemonji/Velora/issues/new/choose) or send a focused pull request. Report security problems privately.

Original Velora code uses the [MIT license](LICENSE). See [dependency and licensing notes](docs/LICENSES.md) before redistribution.
