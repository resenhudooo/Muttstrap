# Changelog

Each `## vX.Y.Z` section becomes the notes of that GitHub release (and the "What's new" box in the
in-app update dialog).

## v2.0.1

- **Fixed "Can't check" on the update pill:** GitHub's API allows only 60 requests per hour per internet connection and then refuses. The update check and MuttstrapSetup now fall back to github.com's release page, which has no such limit. Downloads are still verified with SHA-256 and the Ed25519 signature. The health check no longer spends that API budget.

## v2.0.0

Pure local Self-Dumper overhaul — removed all external FastFlag/offset API dependencies in favor of automatic local memory extraction from your installed Roblox client.

- **Pure Local Self-Dumper (Zero External Offset APIs):** Removed all third-party remote offset endpoints, HTTP `.hpp` fetchers, and remote fallback chains (`src/offset_loader.rs`, `src/known_flags.rs`). Live FastFlag injection, flag catalog resolution, and `.hpp`/`.json`/`.txt` exports now run strictly from local in-process discovery, rolling build-pinned disk caches (`offsets_cache*.json`), the bundled offline allowlist, and optional read-only local FFM cache reuse.
- **Automatic Startup Update -> Hidden Clean Self-Dump Pipeline:** Right after startup (once onboarding is complete), Muttstrap checks the active profile's tracked Roblox channel, installs or updates Roblox first when closed and outdated, and automatically runs a hidden temporary clean Roblox session (`spawn_hidden_gui` + `HiddenWindowKeeper`) guarded by `ClientSettingsBackup` and `CleanDumpGuard` to extract build-exact offsets and untouched shipped defaults without disturbing your `ClientAppSettings.json`. When Roblox is already running, it inspects the live process read-only without interrupting your game.
- **Multi-Probe Consensus & Snapshot Extraction:** Expanded `DEFAULT_PROBES` in `src/offset_discovery.rs` from 4 to 8 built-in probes, added `best_layout_vote` multi-probe structural consensus, descriptor buffer caching across type/vtable passes, contiguous region memory snapshots in `read_all_values`, and unified real-time progress reporting across the title status bar, Flag Editor, and Console (`DISCOVER OFFSETS`).

## v1.1.0

Major stability, Windows 10 compatibility, FastFlag engine, Preset workflow, and hardware-aware **System Advisor** update.

- **New Console-Style System Advisor (`System Advisor` tab):** Native Win32/DXGI scanner inspects CPU cores, GPU model/VRAM (including hybrid dual-GPU detection), RAM, primary display Hz/DPI, AC/battery status, Windows 10/11 build, HAGS, Game Mode, Power Plan, and disk space. Evaluates user goals (`Max FPS`, `Balanced`, `Visual Clarity`, `Battery / Laptop`) and needs (`Disable Telemetry`, `Low Input Lag`, `Low-RAM Mode`, `Network / Ping`, `Keep Visual Clarity`), filters to misaligned items by default, applies all selected fixes with one click (**Fix All**), and backs every apply with an atomic snapshot for one-click **Undo Last Apply**.
- **FastFlag Engine, Prefix Normalization & Troubleshooter Importer:**
  - Case-insensitive prefix normalization across all 15 Roblox FastFlag prefixes (`FFlag`, `DFFlag`, `SFFlag`, `FInt`, `DFInt`, `SFInt`, `FFloat`, `DFFloat`, `SFFloat`, `FString`, `DFString`, `SFString`, `FLog`, `DFLog`, `SFLog`), catalog/offset canonical lookup for unprefixed names (e.g. `DebugSkyGray` -> `FFlagDebugSkyGray`), and value-type inference — with canonical prefixed injection and optional compact UI / prefix-less export toggles.
  - Added renderer boot-conflict guard warning and auto-overriding unsafe OpenGL/Direct3D11 disable locks back to safe D3D11 to prevent blank white viewports on launch.
  - Guaranteed lockstep `fastflags.json` / active version profile syncing and clean `{}` disk clears on **Delete all**, plus a dedicated **Vanilla / No Flags at All** launch toggle.
  - Upgraded FastFlag Editor with **Import file** (`.json`/`.txt`), safe syntax auto-fixer (BOM, `//`/`/* */` comments, missing/trailing commas, missing `:`, quotes, prefixes) with fix log, clickable line-jump diagnostics, red type/value mismatch hints, inline diff preview, **Delete all**, **Save as preset**, synced **Live FastFlag Injection** toggle on the FastFlag tab, and fixed badge/edit-icon overlap.
- **FFM Conflict Detection & Coexistence:** Added an explicit **Primary FastFlag Injector (`Muttstrap` vs `FFM`)** switch and background conflict popup notifying users to edit in FFM when FFM is primary or offering **Close FFM now** when Muttstrap is primary.
- **Presets Overhaul (`Auto-execute`, Search & Context Menu):** Renamed `Auto-run` to `Auto-execute` across UI & all 26 locales, flushed dirty Preset Editor drafts on bottom `Save` / `Save and Launch` (clearing `UNSAVED` cleanly), added **Delete all flags** in Preset Editor, enabled FastFlag-name search with match hints across bundled and custom presets, added **Remove from My presets** (preserves config and disables Auto-execute, with `Show hidden` restore) vs **Delete completely**, and added a 5-action right-click context menu on preset cards.
- **Startup, Windows 10 Compatibility & Centering:** Fixed O(1) FastFlag canonical lookup eliminating startup CPU freezes, closed locked running `Muttstrap.exe` instances cleanly during updates/installs to prevent `Access is denied`, added Slint `renderer-software` (`SLINT_BACKEND=winit-software`) fallback + `PerMonitorV2` & Win10/11 application manifests, forced WinHTTP TLS 1.2+ in `MuttstrapSetup.exe` with DPI scaling and SmartScreen diagnostics, updated OS copy to Windows 10 / 11, and fixed main window primary-monitor centering.
- **API Reliability & 26-Language Tooltips:** Logged detailed updater check failures to Console with `15s -> 60s -> 5m` automatic retries, stopped duplicate immediate retries on Home `HTTP 429` with `5s -> 15s -> 30s` live countdown backoff + 180s periodic refresh, and localized all `?` help tooltips and new UI strings across all 26 supported languages.

## v1.0.0

First open-source release.

- **Bootstrapper & Isolation:** Version profiles, channel switching, optional background Roblox updates, atomic Park-and-Rename build isolation, and `roblox:` / `roblox-player:` protocol handling.
- **FastFlags & Live Memory Engine:** Standalone in-memory FastFlag engine with multi-source offset loading, untouched shipped-default capture/revert, FastFlag Editor, 56 curated preset packs across 19 games, per-game `PlaceId` auto-profiles, GlobalBasicSettings XML editor, and optional FFM Companion coexistence.
- **Account & Multi-Instance Tools:** DPAPI-encrypted multi-account switcher with Cross-Device Login, Multi Roblox launch management with automatic window tiling, and bootstrapper config importer.
- **Mods & Appearance:** Custom font picker, checksum-pinned emoji sets, bundled classic sounds & old avatar background, visual theme presets, custom splash screen designer, and About video player.
- **Play & Diagnostics:** Server browser, lowest-ping city finder, recent servers, Discord Rich Presence with join buttons, server region toasts, macros, reversible Windows optimizer, Shop browser, Health Check, Crash Analyzer, and scrubbed runtime Console across 26 UI languages.
- **Signed Distribution:** Signed auto-updater (`SHA-256` + strict `Ed25519`), lightweight `< 1 MB` web installer (`MuttstrapSetup.exe`), static MSVC runtime linking, and MIT license.
