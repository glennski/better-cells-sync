# Better Cells

A desktop client for [Pydio Cells](https://pydio.com/), rewritten from scratch in Rust. Files appear in the system file
manager and load when they are opened, like in OneDrive or Google Drive.

**Status:** in development. There is no release yet.

| System | Planned version |
|---|---|
| Windows 10 and 11 | 0.1.0 |
| macOS | 0.2.0 |
| Linux | 0.3.0 |

## Installation

Run the setup file. It installs for the current user without administrator rights. The setup file is not code-signed,
so Windows SmartScreen warns about a downloaded file: choose "More info", then "Run anyway".

Running a newer setup file over an installed copy replaces it without further questions. Installed copies also update
themselves once a release is published: the running app downloads the package, checks its signature, waits for running
transfers and restarts.

## First steps

1. Enter the address of your Cells server and sign in with the browser.
2. Choose the workspaces. Each starts in **Stream** mode: all files are visible in Explorer under
   `%USERPROFILE%\Better Cells` and load when they are opened. "Always keep on this device" keeps single files offline.
3. **Mirror** mode keeps a complete copy in a folder you choose. Change the mode under "Workspaces".

Known limits: one account at a time, no drive letter, NTFS volumes only for streaming, unsigned installer.

Uninstalling removes the streaming folder from Windows. Files that were never uploaded are copied to
`Documents\Better Cells Recovery` first. Mirror folders and settings stay.

## Build

Needs Rust (stable, MSVC on Windows), Node.js 24 and the Visual Studio Build Tools.

```sh
cd apps/desktop/ui
npm ci
npm run tauri build
```

The installer is written to `target/release/bundle/nsis/`.

The build signs the update package and therefore needs the private updater key in `TAURI_SIGNING_PRIVATE_KEY` (and
`TAURI_SIGNING_PRIVATE_KEY_PASSWORD`, empty if the key has none). To build without it:

```sh
npm run tauri build -- --config '{"bundle":{"createUpdaterArtifacts":false}}'
```

Development documents: [AGENTS.md](AGENTS.md), [architecture](docs/architecture.md), [protocol](docs/cells-protocol.md),
[plan](docs/plan-0.1.0.md).

## License and origin

GPL-3.0, see [LICENSE](LICENSE). This project started as a fork of
[Pydio Cells Sync](https://github.com/pydio/cells-sync) by Abstrium SAS. It is not affiliated with Pydio.
