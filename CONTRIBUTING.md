# Contributing to Velora

Open an issue describing the behavior, device models, OS versions and steps to reproduce. Redact addresses, pairing keys and personal desktop content. Report security issues privately to the maintainer.

Fork the repository and create a branch for one change. The Windows launcher lives in `crates/host-ui`, streaming binaries in `crates/host/src/bin`, and Android code in `android/client/app/src`.

Run the [build steps](README.md) for each affected platform. On Windows run `cargo test --locked -p velora-host-ui`. In the Android project run `sh ./gradlew testDebugUnitTest lintDebug`. For wire changes, test both transports and describe compatibility with older peers.

Before opening a pull request, review the staged diff and run `gitleaks dir . --redact`. Exclude captures, machine settings and signing files. Summarize the change, test results, untested cases and any AI assistance. Include a regression test for fixes where practical.
