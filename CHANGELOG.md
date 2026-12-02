# Changelog

Each `## vX.Y.Z` section becomes the notes of that GitHub release (and the "What's new" box in the
in-app update dialog).

## v1.0.0

First open-source release.

- **Bootstrapper & Isolation:** Version profiles, channel switching, optional background Roblox updates, atomic Park-and-Rename build isolation, and `roblox:` / `roblox-player:` protocol handling.
- **FastFlags & Live Memory Engine:** Standalone in-memory FastFlag engine with multi-source offset loading, untouched shipped-default capture/revert, FastFlag Editor, 56 curated preset packs across 19 games, per-game `PlaceId` auto-profiles, GlobalBasicSettings XML editor, and optional FFM Companion coexistence.
- **Account & Multi-Instance Tools:** DPAPI-encrypted multi-account switcher with Cross-Device Login, Multi Roblox launch management with automatic window tiling, and bootstrapper config importer.
- **Mods & Appearance:** Custom font picker, checksum-pinned emoji sets, bundled classic sounds & old avatar background, visual theme presets, custom splash screen designer, and About video player.
- **Play & Diagnostics:** Server browser, lowest-ping city finder, recent servers, Discord Rich Presence with join buttons, server region toasts, macros, reversible Windows optimizer, Shop browser, Health Check, Crash Analyzer, and scrubbed runtime Console across 26 UI languages.
- **Signed Distribution:** Signed auto-updater (`SHA-256` + strict `Ed25519`), lightweight `< 1 MB` web installer (`MuttstrapSetup.exe`), static MSVC runtime linking, and MIT license.
