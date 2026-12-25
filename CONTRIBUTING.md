# Contributing to Velora

Velora welcomes community developers, testers, accessibility reviewers and translators. ChatGPT developed the code under human direction. People submitting changes are responsible for reviewing and testing them.

## Choose a first contribution

- **No hardware required** — Trace one packet path in the [architecture guide](docs/ARCHITECTURE.md), improve a confusing setup step or add a deterministic parser test.
- **Windows and Android available** — Compare TCP and UDP with a repeatable motion scene or follow the [controller hotplug checklist](docs/CONTROLLER_HOTPLUG.md) to check for stuck inputs and duplicate devices.
- **Driver experience** — Propose a virtual controller capability matrix covering signing, support, licensing and fallback behavior.

Check [existing issues](https://github.com/Pokemonji/Velora/issues) and the [roadmap](ROADMAP.md). Discuss protocol, security or driver changes before a large implementation. Follow [private reporting guidance](SECURITY.md) for security concerns.

## Submit a change

1. Fork the project, clone your fork and branch from current main with `git switch -c fix/short-description`.
2. Follow the [build guide](README.md). Keep one purpose per PR. Separate documentation from changes to timing, buffering or network behavior.
3. On Windows run `cargo test --locked -p velora-host-ui` and build both host transports. In `android/client` run `sh gradlew :app:testDebugUnitTest :app:lintDebug :app:assembleDebug` or use `gradlew.bat` on Windows. Record unavailable checks explicitly.
4. Add regression coverage. For wire changes test matching and mismatched versions, disconnects and malformed input. For latency claims include the same scene, hardware, network and settings before and after.
5. Review `git diff --cached` and run `gitleaks dir . --redact`. Remove device names, addresses, key material, media captures and local SDK settings. Check license terms for new dependencies.
6. Push your branch to your fork and open a pull request. Explain the user-visible change, tests, remaining risks and AI assistance. Only submit material you can contribute under the project license.

## Performance report

Include commit, GPU and driver, Android model and OS, display refresh rate, codec, resolution, target FPS, bitrate, transport, test duration and network conditions. Report displayed versus decoded FPS, frame-time percentiles, drops, repairs and keyframe requests when available. Label missing counters as unknown. Never include pairing keys or raw personal logs.
