# AGENTS — SigmaOS component

SigmaOS component. Automated agents must:
- Maintain `#![forbid(unsafe_code)]`.
- Keep code/docs SigmaOS-native.
- Run `cargo test`, `cargo clippy -- -D warnings`, `cargo fmt` before committing.
- Keep `COMPONENT.toml`, `README.md`, `tools-sigmaos.sh` up to date.

## Rules
- Single `main` branch; GPL-3.0-or-later; no hardcoded secrets.
- No stubs — real working code only.
