# License review for v0.1.0-alpha.1

The [MIT license](../LICENSE) covers original Velora contributions. Dependencies, tools, drivers and third-party assets keep their own terms. This review covers declared metadata, not legal clearance or a complete binary notice bundle.

## Rust

For each of the 297 registry entries in Cargo.lock we downloaded the corresponding crate archive, verified its SHA-256 against the lockfile and read the packaged Cargo.toml license field. The [inventory](rust-licenses.tsv) includes optional and platform-specific crates. Repeat the check whenever the lockfile changes.

- eframe, ctrlc, socket2, serde_json and the Windows bindings offer MIT or Apache-2.0. windows-capture, wasapi and vigem-client declare MIT.
- rusty-opus declares BSD-3-Clause. ring declares Apache-2.0 AND ISC. Preserve all required notices and review bundled native sources.
- epaint_default_fonts includes OFL-1.1 and Ubuntu-font-1.0 obligations. Preserve font licenses and respect reserved names. Unicode data and unicode-ident carry Unicode-3.0 terms.
- r-efi offers MIT or Apache-2.0 alternatives to LGPL. No mandatory GPL-family license appeared in this inventory. Review legacy slash expressions and actual license files before shipping.

## Android and external components

The version catalog and build scripts reference AndroidX and Compose, Kotlin and Gradle (generally Apache-2.0), Android test libraries and JUnit 4 (EPL-1.0). The Gradle wrapper remains under its upstream terms, see [Gradle's license](https://github.com/gradle/gradle/blob/v9.6.0/LICENSE). The full Android graph could not be resolved locally. Before binary distribution, inspect debug and release runtime classpaths, packaged assets, native libraries and all applicable LICENSE and NOTICE files. Keep test dependencies separate.

Do not bundle ViGEmBus, Tailscale, vendor SDKs or platform codecs under Velora's license. Check driver redistribution, platform agreements and codec patent requirements separately. Generate notices from the actual linked artifacts and verify them against the final package.
