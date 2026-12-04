<div align="center">

<img src="assets/muttstrap_logo_t.png" alt="Muttstrap" width="360" />

# Muttstrap

Native Roblox bootstrapper, FastFlag engine, and system toolkit for Windows 10/11 — written in Rust with [Slint](https://slint.dev).

[![CI](https://img.shields.io/github/actions/workflow/status/4anti/Muttstrap/ci.yml?style=flat-square&label=CI&color=2b3137)](https://github.com/4anti/Muttstrap/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/License-MIT-2b3137?style=flat-square)](LICENSE)
[![Platform](https://img.shields.io/badge/Platform-Windows%2010%2F11%20x64-2b3137?style=flat-square)](https://github.com/4anti/Muttstrap/releases/latest)
[![Discord](https://img.shields.io/badge/Discord-Community-5865F2?style=flat-square)](https://discord.gg/CvYeehRCRE)

[Download](#download) · [Interface](#interface) · [Features](#features) · [Security](#security) · [Build](#building-from-source) · [Contributing](CONTRIBUTING.md)

<br />

<img src=".github/showcase/hero-showcase.png" alt="Muttstrap FastFlag Editor and Launch Splash" width="96%" />

</div>

---

## Download

Available on [**GitHub Releases**](https://github.com/4anti/Muttstrap/releases/latest). No VC++ Redistributable required (`+crt-static`).

| Package | Size | Purpose |
|---|---|---|
| **`MuttstrapSetup.exe`** *(recommended)* | `< 1 MB` | Lightweight signed web installer. Fetches `Muttstrap.exe` over HTTPS, verifies SHA-256 + Ed25519, and launches setup. |
| **`Muttstrap.exe`** *(standalone)* | `~60 MB` | Single portable/self-installing executable with built-in first-run wizard, protocol handler, and one-click auto-updater. |

## Interface

<table>
  <tr>
    <td width="50%" align="center" valign="top">
      <img src=".github/showcase/cutout-presets.png" alt="Flag Presets and Auto-Profiles" width="100%" />
      <br />
      <sub><strong>Flag Presets &amp; PlaceId Auto-Profiles</strong> — 56 built-in packs, merge inspector, and per-game auto-apply.</sub>
    </td>
    <td width="50%" align="center" valign="top">
      <img src=".github/showcase/cutout-optimizer.png" alt="Reversible Windows Optimizer" width="100%" />
      <br />
      <sub><strong>Reversible Windows Optimizer</strong> — Snapshot-backed system, GPU, power, ping, and cleanup controls.</sub>
    </td>
  </tr>
</table>

<div align="center">

<img src=".github/showcase/cutout-console.png" alt="Live FastFlag Engine Console" width="92%" />
<br />
<sub><strong>Hybrid Engine Console</strong> — Layer-1 JSON sync, Layer-2 live memory injection, offset discovery, Health Check, and Crash Analyzer.</sub>

<br /><br />

<img src=".github/showcase/cutout-macros.png" alt="Game Macro Profiles" width="92%" />
<br />
<sub><strong>Game Macro Profiles</strong> — Foreground-scoped presets with hotkey bindings, import/export, and custom card artwork.</sub>

</div>

## Features

| Category | Highlights |
|---|---|
| **Bootstrapper** | Isolated Roblox installs · Version pinning & channel switching · Background updates · Protocol handler (`roblox://`) |
| **FastFlags** | Live memory engine · Auto-offsets & clean default revert · JSON Flag Editor · Conflict checker · `ClientAppSettings.json` sync |
| **Presets & Games** | 56 public game presets (19 games) · Custom presets & merge tool · Per-game auto-profiles (`PlaceId`) · GlobalBasicSettings editor |
| **Accounts & Launch** | Encrypted multi-account switcher · Cross-Device Login · Multi-instance launching · Auto window tiler · Config migration importer |
| **Servers & Play** | Server browser · Lowest-ping finder · Recent servers · Discord Rich Presence (with Join) · Server region toasts |
| **Customization** | Custom font picker · Emoji packs · Classic sounds & avatar mods · Visual themes & backdrops · Custom splash designer |
| **Tweaks & Utilities** | Hardware-aware **System Advisor** (one-click Fix All + Undo) · Macro profiles · Reversible Windows optimizer · Avatar Shop browser · Tray controls · Playtime tracker |
| **Diagnostics & UI** | Health Check · Crash Analyzer · Scrubbed runtime Console · Optional FFM companion conflict guard · 26 languages (with RTL & localized tooltips) |

## Security

Release workflows (`.github/workflows/release.yml`) generate SHA-256 digests and Ed25519 signatures for both `Muttstrap.exe` and `MuttstrapSetup.exe`:

- **HTTPS-only delivery:** Both the web installer and self-updater refuse plain HTTP URLs and cross-scheme redirects.
- **Cryptographic verification:** Downloaded binaries are hashed in-stream and checked with `ed25519_dalek::VerifyingKey::verify_strict` over `muttstrap-update-v1:{tag}:{sha256}` before touching disk. Any mismatch deletes `.part` immediately.
- **Credential & log hygiene:** Account tokens use Windows DPAPI (`CryptProtectData`); runtime logs scrub `.ROBLOSECURITY`, launch tickets, private server codes, and local Windows usernames (`src/scrubber.rs`).

Report vulnerabilities privately via [SECURITY.md](SECURITY.md).

## Building from Source

Requires Windows 10/11 (x64), stable Rust (MSVC), and the Windows SDK (`rc.exe` is picked up automatically by `build.rs`).

```powershell
git clone https://github.com/4anti/Muttstrap.git
cd Muttstrap

cargo run                            # Debug window (skips HKCU protocol takeover unless MUTTSTRAP_DEV_REGISTER=1)
cargo test --all-targets             # Unit & headless Slint UI tests (never launches Roblox)
cargo clippy --all-targets -- -D warnings
cargo run -- --self-check            # Offline self-check suite
cargo build --release                # -> target/release/muttstrap.exe
```

<details>
<summary>Lightweight Web Installer (<code>MuttstrapSetup.exe</code>) &amp; Fork Overrides</summary>

```powershell
cargo test --manifest-path installer/Cargo.toml --all-targets
cargo clippy --manifest-path installer/Cargo.toml --all-targets -- -D warnings
cargo build --release --manifest-path installer/Cargo.toml
```

Compile-time environment variables for forks:
- `MUTTSTRAP_RELEASE_API_URL` — Custom GitHub Releases API endpoint for both binaries
- `MUTTSTRAP_ED25519_PUBKEY_HEX` — 64-char hex Ed25519 public key matching `MUTTSTRAP_SIGNING_KEY`
- `MUTTSTRAP_LINK_GITHUB` / `MUTTSTRAP_LINK_DISCORD` — Custom header and About page links

</details>

## Contributing

Contributions are welcome. Review [CONTRIBUTING.md](CONTRIBUTING.md) for architecture rules (`src/win/` Win32 isolation, atomic writes, 26-locale parity, zero cookie logging) and run the full test, clippy, and `--self-check` suite before opening a PR.

## Credits & License

- Released under the [**MIT License**](LICENSE).
- Attribution for [**Masterstrap**](THIRD_PARTY_NOTICES.md#masterstrap-mit-license), [**Bloxstrap**](https://github.com/bloxstraplabs/bloxstrap), [**ExploitStrap**](https://github.com/ExploitStrap/ExploitStrap), and [**robloxmanager**](THIRD_PARTY_NOTICES.md#robloxmanager-mit-license) is documented in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
- UI built with [**Slint**](https://slint.dev) under the Slint Royalty-free License (attribution preserved in **About -> Credits**; see [Slint terms](https://slint.dev/terms-and-conditions)).
