# Contributing to Muttstrap

Thank you for helping improve Muttstrap (https://github.com/4anti/Muttstrap)! This guide covers project structure, local verification, architectural rules, and the release workflow.

## Prerequisites & Local Commands

You need **Windows 10/11 (x64)** and **stable Rust** via [rustup](https://rustup.rs) (MSVC toolchain; `rc.exe` from the Windows SDK is detected automatically if installed).

```powershell
cargo run                                  # Debug UI build (skips HKCU protocol registration unless MUTTSTRAP_DEV_REGISTER=1)
cargo test --all-targets                   # Main crate unit + Slint UI wiring tests (offline, never launches Roblox)
cargo clippy --all-targets -- -D warnings  # Strict lints across app + tests
cargo run -- --self-check                  # Deterministic offline integration self-check
cargo build --release                      # Single standalone binary -> target/release/muttstrap.exe
```

If you change the lightweight web installer under `installer/`:

```powershell
cargo test --manifest-path installer/Cargo.toml --all-targets
cargo clippy --manifest-path installer/Cargo.toml --all-targets -- -D warnings
cargo build --release --manifest-path installer/Cargo.toml
```

The first Slint compilation takes a couple of minutes; incremental builds afterward are fast.

## Repository Layout

| Path | Responsibility | Notes |
|---|---|---|
| `ui/app.slint` | Main window shell, title bar, navigation rail, page switcher, footer | Slint |
| `ui/theme.slint` | Color palette, typography, card/row sizing tokens | Easy fork rebranding |
| `ui/pages/*.slint` | Individual feature pages (Home, Shop, Flag Presets, Mods, FastFlags, Settings, About, ...) | Slint |
| `ui/controls.slint`, `ui/settings_controls.slint`, `ui/chrome.slint` | Shared controls, rows, switches, title/search/tray chrome | Slint |
| `ui/prefs.slint` | UI-bound globals (`Prefs`, `GbsPrefs`, `IntegrationPrefs`) | Persisted on Save / AutoSave |
| `ui/i18n.slint` | `Tr` localization global populated across 26 languages | Do not add partial translations |
| `ui/icons.slint` | Generated vector icon components | Do not hand-edit |
| `src/main.rs` | Startup dispatch, Save/Launch jobs, background autosave, window wiring | Rust |
| `src/settings.rs`, `src/prefs.rs` | Atomic `settings.json` persistence (`%APPDATA%\Muttstrap\`) & `Prefs` synchronization | Preserves unknown keys |
| `src/install.rs`, `src/roblox.rs`, `src/version_profiles.rs`, `src/bg_update.rs` | Roblox CDN downloads, MD5 verification, atomic profile isolation, and launch pipeline | Blocking calls run off UI thread |
| `src/fastflags.rs`, `src/flag_editor.rs`, `src/flag_defaults.rs` | Layer-1 `ClientAppSettings.json` writer, user flag editor, and untouched shipped-default capture | Never passes private cookies |
| `src/live_flags.rs`, `src/offset_discovery.rs`, `src/offset_loader.rs` | Standalone Layer-2 live memory FastFlag engine and multi-source offset loader | Safe process/memory guards |
| `src/presets.rs`, `src/preset_editor.rs`, `src/preset_merge.rs`, `src/auto_presets.rs`, `src/game_profiles.rs` | 56 bundled presets, custom presets, merge conflict resolver, and per-PlaceId auto-profiles | `assets/presets/` |
| `src/ffm_bridge.rs` | Optional read-only coexistence & preset bridge with FFM | Never mutates external FFM files |
| `src/global_settings.rs` | Safe in-place edits to Roblox `GlobalBasicSettings_13.xml` | Refuses malformed XML |
| `src/accounts.rs`, `src/importer.rs`, `src/privacy.rs` | DPAPI multi-account storage, Cross-Device Login, bootstrapper config migration, privacy cleanup | Never logs secrets/cookies |
| `src/integrations.rs`, `src/discord_rpc.rs`, `src/datacenters.rs`, `src/activity.rs`, `src/server_browser.rs`, `src/lowest_ping.rs` | Activity tracking, Discord Rich Presence, IPinfo-gated region toasts, server discovery | Telemetry-free |
| `src/mods.rs`, `src/appearance.rs`, `src/splash.rs`, `src/macro_engine.rs`, `src/optimizer.rs` | Mods overlay, themes/shortcuts, splash customizer, macros, reversible Windows tweaks | Non-destructive overlays |
| `src/log.rs`, `src/scrubber.rs`, `src/crash_analyzer.rs`, `src/health_check.rs` | Runtime console log, secret/path scrubber, diagnostics | Scrubs paths/tickets/cookies |
| `src/updater.rs`, `src/first_run.rs`, `src/links.rs` | Signed auto-updater (`--update`), single-EXE install wizard, `roblox://` URI handling | HTTPS + SHA-256 + Ed25519 |
| `src/win/` | **All Windows Win32 / COM / Registry / Memory API FFI** | Keep OS calls isolated here |
| `installer/` | Standalone minimal `< 1 MB` WinHTTP + Ed25519 web installer (`MuttstrapSetup.exe`) | Downloads & verifies `Muttstrap.exe` |
| `assets/` | Icons, logos, game thumbnails, bundled classic sounds, allowlist, presets, 26 locales | Embedded or loaded cleanly |

## Common Contributions

### Adding a Saved Toggle
1. Add `in-out property <bool> my-thing: false;` in `ui/prefs.slint`.
2. Bind `Toggle { checked <=> Prefs.my-thing; }` in the target `ui/pages/*.slint`.
3. Wire load and store in `src/prefs.rs` (`s.get_bool("myThing", false)` / `b("myThing", false, p.get_my_thing())`).
4. Add unit coverage where the setting takes effect.

### Adding a Translated UI String
1. Add the key with genuine translations to all 26 locales in `assets/locales/translations.json` (`all_26_locales_cover_all_tr_keys_non_empty` verifies key parity across every locale).
2. Add the property to `Tr` in `ui/i18n.slint` and wire its setter in `src/i18n.rs` or `src/i18n_pages.rs`.
3. Bind `Tr.<key>` in Slint. Keep internal identifiers/combo option values stored in English.

### Adding a FastFlag Preset or Toggle
- Built-in toggles live in `TOGGLES` (`src/fastflags.rs`). Channel defaults live in `CHANNEL_PIN`.
- Curated presets stay free of sender-rate overrides and FPS overrides (`STRIPPED_FLAGS` in `src/presets.rs`).

## Engineering & Security Rules

- **Keep Win32 isolated:** All Windows FFI belongs inside `src/win/` (or `installer/src/`), never scattered across feature modules.
- **Use atomic file writes:** Always write config/state files through `settings::write_atomic` (temp + flush + atomic swap) so crashes never corrupt user files.
- **Protect user privacy:** Never log, display, or transmit `.ROBLOSECURITY` cookies, `roblox-player:` auth tickets, private server codes, or un-scrubbed personal paths. Route diagnostics through `crate::log` / `crate::scrubber`.
- **No automated gameplay/network cheats:** Pull requests introducing network desync, freeze/lag switches, or gameplay automation exploits will be rejected.
- **Minimal dependencies:** Avoid adding crates when the existing dependency tree or standard library already solves the task cleanly.
- **Zero broken tests/clippy:** Every PR must pass `cargo test --all-targets`, `cargo clippy --all-targets -- -D warnings`, and `cargo run -- --self-check`.

## Rebranding & Licensing

- Colors, fonts, and metrics live in `ui/theme.slint`; logos and icons live in `assets/`.
- Retain `LICENSE` (MIT) and [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) in redistributions and forks.
- Keep Slint's `AboutSlint` credit visible in `ui/pages/about.slint` (or equivalent attribution per [Slint's license terms](https://slint.dev/terms-and-conditions)).
- Override update/link endpoints cleanly in forks via `MUTTSTRAP_RELEASE_API_URL`, `MUTTSTRAP_ED25519_PUBKEY_HEX`, `MUTTSTRAP_LINK_GITHUB`, and `MUTTSTRAP_LINK_DISCORD`.

## Cutting a Release (Maintainers)

1. Update `version` in both `Cargo.toml` and `installer/Cargo.toml` to the new `X.Y.Z`.
2. Add a `## vX.Y.Z` section to `CHANGELOG.md` summarizing changes.
3. Verify locally (`cargo test`, `clippy`, `--self-check`, release builds of both `Muttstrap.exe` and `MuttstrapSetup.exe`).
4. Push `main` and a matching `vX.Y.Z` tag. `.github/workflows/release.yml` runs all checks, builds both binaries, generates `.sha256`, signs both artifacts with `MUTTSTRAP_SIGNING_KEY`, and publishes the GitHub Release using the matching `CHANGELOG.md` section as release notes.
