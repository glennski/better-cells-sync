# Third-party components

Better Cells is licensed under GPL-3.0 (see [LICENSE](LICENSE)). It includes or builds on the components below.
`Cargo.lock` and `apps/desktop/ui/package-lock.json` name every indirect dependency and its exact version.

## Icons

[Material Symbols](https://github.com/google/material-design-icons) by Google, Apache License 2.0
(<https://www.apache.org/licenses/LICENSE-2.0>). The icons used are embedded in `apps/desktop/ui/src/icons.tsx`.

## Installer

`apps/desktop/src-tauri/nsis/installer.nsi` is the NSIS template of
[tauri-bundler](https://github.com/tauri-apps/tauri) (MIT OR Apache-2.0) with the changes marked in it.

## Rust crates used directly

| Crate | License |
|---|---|
| async-trait | MIT OR Apache-2.0 |
| aws-credential-types | Apache-2.0 |
| aws-sigv4 | Apache-2.0 |
| aws-smithy-runtime-api | Apache-2.0 |
| base64 | MIT OR Apache-2.0 |
| bytes | MIT |
| cloud-filter | MIT |
| file-id | MIT OR Apache-2.0 |
| dirs | MIT OR Apache-2.0 |
| fs4 | MIT OR Apache-2.0 |
| futures | MIT OR Apache-2.0 |
| http | MIT OR Apache-2.0 |
| hyper-rustls | Apache-2.0 OR ISC OR MIT |
| hyper-util | MIT |
| keyring | MIT OR Apache-2.0 |
| md-5 | MIT OR Apache-2.0 |
| notify | CC0-1.0 |
| notify-debouncer-full | MIT OR Apache-2.0 |
| nt-time | Apache-2.0 OR MIT |
| prost | Apache-2.0 |
| protox | MIT OR Apache-2.0 |
| quick-xml | MIT |
| rand | MIT OR Apache-2.0 |
| reqwest | MIT OR Apache-2.0 |
| rusqlite | MIT |
| rustls | Apache-2.0 OR ISC OR MIT |
| rustls-platform-verifier | MIT OR Apache-2.0 |
| serde | MIT OR Apache-2.0 |
| serde_json | MIT OR Apache-2.0 |
| sha2 | MIT OR Apache-2.0 |
| tauri | Apache-2.0 OR MIT |
| tauri-build | Apache-2.0 OR MIT |
| tauri-plugin-autostart | Apache-2.0 OR MIT |
| tauri-plugin-dialog | Apache-2.0 OR MIT |
| tauri-plugin-notification | Apache-2.0 OR MIT |
| tauri-plugin-opener | Apache-2.0 OR MIT |
| tauri-plugin-single-instance | Apache-2.0 OR MIT |
| tauri-plugin-updater | Apache-2.0 OR MIT |
| thiserror | MIT OR Apache-2.0 |
| tokio | MIT |
| tokio-rustls | MIT OR Apache-2.0 |
| tokio-util | MIT |
| tonic | MIT |
| tonic-prost | MIT |
| tonic-prost-build | MIT |
| tower | MIT |
| tower-service | MIT |
| tracing | MIT |
| tracing-appender | MIT |
| tracing-subscriber | MIT |
| trash | MIT |
| ts-rs | MIT |
| unicode-normalization | (MIT OR Apache-2.0) AND Unicode-3.0 |
| url | MIT OR Apache-2.0 |
| uuid | Apache-2.0 OR MIT |
| walkdir | Unlicense OR MIT |
| windows | MIT OR Apache-2.0 |

## JavaScript packages used directly

| Package | License |
|---|---|
| @tauri-apps/api | Apache-2.0 OR MIT |
| @tauri-apps/plugin-dialog | MIT OR Apache-2.0 |
| @tauri-apps/plugin-notification | MIT OR Apache-2.0 |
| intl-messageformat | BSD-3-Clause |
| react | MIT |
| react-dom | MIT |
