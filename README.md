# flyLauncher (Rust + Tauri v2) — Stage 1

Zero-Node.js Tauri v2 skeleton with pure black UI, 3-way authentication (`Microsoft` / `Ely.by` / `Guest`), full-width tabs (`Play` | `Mods` | `Friends`), and `Settings` (RAM, Game Folder, Java Path `Auto`/`Custom` + `Test Java`, CurseForge API Key).

100% compatible with your existing `%APPDATA%\.mylauncher\launcher_config.json` and `auth_session.json`.

## Run in Development
```cmd
cd flyLauncher-rs\src-tauri
cargo run
```

## Build Optimized Release `.exe`
```cmd
cd flyLauncher-rs\src-tauri
cargo build --release
```
Output binary: `src-tauri\target\release\flylauncher.exe`
