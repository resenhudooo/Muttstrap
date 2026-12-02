# Security Policy

## Reporting a Vulnerability

If you discover a security vulnerability in Muttstrap (for example in release verification, protocol handling, credential storage, or memory/file handling), please **do not** open a public GitHub issue with exploit details.

Instead, report it privately via [GitHub Security Advisories](https://github.com/4anti/Muttstrap/security/advisories/new) or contact the maintainers directly in [Discord](https://discord.gg/CvYeehRCRE).

Please include:
- A description of the issue and affected Muttstrap version.
- Steps to reproduce cleanly (without real Roblox cookies, auth tickets, or personal paths).
- Any suggested fix or mitigation, if available.

## Security Model

- **Signed releases & auto-updates:** Both `MuttstrapSetup.exe` and `Muttstrap.exe` verify downloaded release binaries over HTTPS using SHA-256 and strict Ed25519 signature verification (`muttstrap-update-v1:{tag}:{sha256}`) against the public verifying key embedded at compile time.
- **Credential & privacy protections:** Account cookies stored in `accounts.dat` are protected with Windows DPAPI (`CryptProtectData` with application entropy) and never written to logs. Crash logs and diagnostics scrub personal paths, usernames, auth tickets, private server codes, and session cookies (`src/scrubber.rs`).
- **No external runtime DLL dependencies:** Release builds link the MSVC C runtime statically and ship only from official tagged GitHub Actions workflows.
