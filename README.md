# Better Cells

A desktop client for [Pydio Cells](https://pydio.com/), rewritten from scratch in Rust. Files appear in the system file
manager and load when they are opened, like in OneDrive or Google Drive.

**Status:** in development. There is no release yet.

| System | Planned version |
|---|---|
| Windows 10 and 11 | 0.1.0 |
| macOS | 0.2.0 |
| Linux | 0.3.0 |

## Build

Needs Rust (stable, MSVC on Windows), Node.js 24 and the Visual Studio Build Tools.

```sh
cd apps/desktop/ui
npm ci
npm run tauri build
```

The installer is written to `target/release/bundle/nsis/`.

Development documents: [AGENTS.md](AGENTS.md), [architecture](docs/architecture.md), [protocol](docs/cells-protocol.md),
[plan](docs/plan-0.1.0.md).

## License and origin

GPL-3.0, see [LICENSE](LICENSE). This project started as a fork of
[Pydio Cells Sync](https://github.com/pydio/cells-sync) by Abstrium SAS. It is not affiliated with Pydio.
