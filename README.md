<div align="center">
  <img src="src-tauri/icons/icon.png" alt="flyLauncher Logo" width="110" />
  <h1>f l y L a u n c h e r</h1>
  <p><strong>Minimalist, fast Minecraft launcher built with Rust &amp; Tauri v2.</strong></p>

  <p>
    <a href="https://github.com/pavlozuiev/flyLauncher/releases/latest">
      <img src="https://img.shields.io/github/v/release/pavlozuiev/flyLauncher?style=flat-square&color=b91c3c&label=Release" alt="Latest Release" />
    </a>
    <a href="LICENSE">
      <img src="https://img.shields.io/github/license/pavlozuiev/flyLauncher?style=flat-square&color=262626&label=License" alt="GPL-3.0 License" />
    </a>
    <img src="https://img.shields.io/badge/Platform-Windows%20x64-1a1a1a?style=flat-square" alt="Windows x64" />
    <img src="https://img.shields.io/badge/Stack-Rust%20%2B%20Tauri%20v2-1a1a1a?style=flat-square" alt="Rust + Tauri v2" />
  </p>

  <p>
    <a href="https://github.com/pavlozuiev/flyLauncher/releases/latest"><strong>⬇ Download Windows Installer (.exe)</strong></a>
    &nbsp;•&nbsp;
    <a href="#features">Features</a>
    &nbsp;•&nbsp;
    <a href="#screenshots">Screenshots</a>
    &nbsp;•&nbsp;
    <a href="#ai-modpack--quest-builder">AI Modpack Builder</a>
    &nbsp;•&nbsp;
    <a href="#build-from-source">Build from Source</a>
  </p>
</div>

---

## Overview

**flyLauncher** is a lightweight, zero-bloat desktop Minecraft launcher written in **Rust** with a **Tauri v2** native webview UI (0% idle CPU, no Node.js runtime required). It combines clean dark aesthetics with isolated modpack instances, built-in Modrinth & CurseForge browsing, automatic crash diagnostics, one-click LAN tunneling for friends, and a verified AI Modpack & Quest Builder.

<div align="center">
  <img src="docs/screenshots/play.png" alt="flyLauncher Play Tab" width="760" />
</div>

---

## Features

| Category | Capabilities |
|---|---|
| **Accounts** | Official **Microsoft** (Device Code), **Ely.by**, and offline **Guest** mode |
| **Mod Loaders** | Vanilla, OptiFine, Fabric, Quilt, Forge, ForgeOptiFine, and NeoForge |
| **Isolated Profiles** | Clean per-loader and per-modpack instance folders (`instances/<pack>`), one-click **Repair**, **Disable all mods**, and **Delete version** |
| **Mods & Content** | Integrated **Modrinth** and **CurseForge** browser for mods, modpacks (`.mrpack`), resourcepacks, and shaders |
| **AI Modpack Builder** | Generates validated modpacks + native **FTB Quests** from a plain-text prompt in any language |
| **Play with Friends** | Built-in LAN tunnel (Pinggy / bore) with auto LAN port detection — no VPN or router port forwarding needed |
| **Skins** | Online skin catalog + local `.png` upload (including offline resourcepack support) |
| **Diagnostics & Java** | Automatic Java runtime resolution (Java 8 / 17 / 21), custom Java testing, and structured crash analyzer |
| **UI & Themes** | Pure Black, Dark Crimson, and Windows Frosted Glass (Acrylic/Mica) themes + optional falling snow animation |

---

## Screenshots

<table>
  <tr>
    <td align="center">
      <img src="docs/screenshots/ai-modpack.png" alt="AI Modpack Builder" width="420" /><br />
      <sub><b>AI Modpack &amp; Quest Builder</b></sub>
    </td>
    <td align="center">
      <img src="docs/screenshots/mods.png" alt="Modrinth & CurseForge Browser" width="420" /><br />
      <sub><b>Modrinth &amp; CurseForge Browser</b></sub>
    </td>
  </tr>
  <tr>
    <td align="center">
      <img src="docs/screenshots/friends.png" alt="Play with Friends LAN Tunnel" width="420" /><br />
      <sub><b>Play with Friends (LAN Tunnel)</b></sub>
    </td>
    <td align="center">
      <img src="docs/screenshots/settings.png" alt="Settings & Themes" width="420" /><br />
      <sub><b>Settings, Themes &amp; Verification</b></sub>
    </td>
  </tr>
</table>

---

## AI Modpack & Quest Builder

Instead of blindly downloading mod lists that crash at startup, flyLauncher separates **AI proposal** from **deterministic Rust verification**:

1. **Structured Brief & Catalog:** Translates your prompt into a structured brief and queries Modrinth across categories with anchor-first platform selection and a major-version family guard.
2. **Deterministic Validators (`V1–V7`):**
   - `V1` Dependency closure & required libraries (kept separate from content mod counts)
   - `V2` Bidirectional Modrinth incompatibility checks
   - `V3` Real JAR metadata inspection (`mods.toml`, `neoforge.mods.toml`, `fabric.mod.json`, `quilt.mod.json`)
   - `V4` Editable `conflict_rules.json` (one-of groups, bad pairs, learned rules)
   - `V5` SHA-1 / SHA-512 hash & file size verification
   - `V6` Loader and mod-to-mod version range solver (Maven & Fabric SemVer)
   - `V7` Bytecode shaded class collision, mixin config collision, and environment mismatch scanner
3. **Optional Live Smoke Testing:**
   - **S1 (Headless Server):** Boots a cached test server (empty baseline first), runs a post-`Done` soak (`list`, `save-all`, `stop`), and attributes runtime errors back to mod IDs.
   - **S2 (Client Deep Check):** Launches the client in an isolated sandbox and auto-joins a test world via `--quickPlaySingleplayer`.
   - **Delta-Debugging Bisect:** Automatically isolates unattributed conflicts and saves version-scoped learned rules.
4. **In-Game Quests:** Scans real items from the verified mod JARs to generate matching **FTB Quests** chapters and a fallback vanilla quest datapack.

---

## Installation

1. Open the [**Releases**](https://github.com/pavlozuiev/flyLauncher/releases/latest) page.
2. Download `flyLauncher_1.0.0_x64-setup.exe`.
3. Run the installer (installs for the current user — no administrator rights required).

> **Note on Windows SmartScreen:** Because indie open-source binaries are not signed with a paid certificate, Windows may show a SmartScreen prompt on first launch. Click **More info → Run anyway**, or build the launcher yourself from source below.

---

## Build from Source

### Prerequisites
- [Rust toolchain](https://rustup.rs/) (MSVC target on Windows)
- [Tauri CLI v2](https://v2.tauri.app/) (`cargo install tauri-cli --version "^2"`)

### Run in Development
```bash
# Standard dev build
cargo tauri dev

# With dev-only Conflict Lab enabled
cargo tauri dev -- -- --debug
```

### Build Windows NSIS Installer
```bash
cargo tauri build
```
The compiled installer will be placed in:
```text
src-tauri/target/release/bundle/nsis/flyLauncher_1.0.0_x64-setup.exe
```

### Run Unit Tests
```bash
cd src-tauri
cargo test ai_modpack::tests -- --nocapture
```

---

## Self-Hosting the AI Proxy

The launcher binary never embeds any upstream AI provider API key. AI requests are sent through a lightweight proxy configured in `src-tauri/src/core/ai_config.rs` using a random per-install token for rate limiting.

A ready-to-deploy **Cloudflare Worker** proxy is included in `proxy/` — see [`proxy/PROXY_DEPLOY.md`](proxy/PROXY_DEPLOY.md) for deployment instructions.

---

## License

Copyright (C) 2026 **pavlozuiev**.

This project is licensed under the **GNU General Public License v3.0** — see the [LICENSE](LICENSE) file for details.