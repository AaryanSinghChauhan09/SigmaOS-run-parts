# Changelog

## Unreleased

### Added

- implement --new-session via setsid re-exec helper (2026-12-19, `99ca093`)
- rustix-based run-parts implementation (tests+clippy+fmt green) (2026-12-11, `4c8c527`)

### Fixed

- fix unused import (2026-12-08, `772b6bd`)

### Changed

- Match real run-parts(8) name rules and option surface (2026-12-09, `20b5a0c`)
- run-parts: Debian fidelity — direct exec + arg passthrough (2026-12-09, `7139cb5`)
- run-parts: lexical script runner with name rules and status (2026-12-08, `ede9fa9`)
