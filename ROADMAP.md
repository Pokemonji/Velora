# Velora roadmap

These are proposed milestones. Dates depend on testing with real devices.

1. **Reproducible builds** — Build both Windows transports and the Android debug APK in CI from a clean checkout. Document tested GPU drivers and Android versions.
2. **Pairing and recovery** — Test invalid keys, forgotten peers and interrupted Tailscale connections. Confirm that a rejected peer cannot send input.
3. **Streaming quality** — Compare TCP and UDP at 720p and 1080p. Record frame latency, dropped frames and audio drift under controlled packet loss.
4. **Release readiness** — Verify controller hotplug, publish compatibility notes and review dependency licenses before distributing binaries.
