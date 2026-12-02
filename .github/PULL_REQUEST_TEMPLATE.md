## Summary

Describe what this pull request changes and why.

## Checklist

- [ ] `cargo test --all-targets` passes
- [ ] `cargo clippy --all-targets -- -D warnings` passes
- [ ] `cargo run -- --self-check` passes
- [ ] If `installer/` was touched: `cargo test --manifest-path installer/Cargo.toml` and `cargo clippy --manifest-path installer/Cargo.toml --all-targets -- -D warnings` pass
- [ ] Win32 API calls remain isolated inside `src/win/` (or `installer/src/`)
- [ ] File writes use `settings::write_atomic` and no cookies, login tickets, or private user data are logged
- [ ] UI text / localization updates include all 26 locales in `assets/locales/translations.json` (if applicable)
