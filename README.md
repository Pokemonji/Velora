# Velora

Velora streams a Windows desktop to an Android device over Tailscale. The Windows host captures and encodes video, while the Android receiver decodes the stream and returns input. Treat this snapshot as experimental. Only pair devices you control.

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

The launcher protects saved pairing keys with Windows DPAPI. Use **Forget pairing** to remove a saved host key. The renamed Android package installs separately from older builds. Pair again after switching.

## Development credits

This edition is based on the supplied Project Rust source. OpenAI Codex assisted with the Velora rename, public source selection, documentation and secret scanning. Earlier AI involvement is undocumented.

See the [roadmap](ROADMAP.md) and [contribution guide](CONTRIBUTING.md).
