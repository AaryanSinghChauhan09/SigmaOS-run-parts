# SigmaOS-run-parts

> `run-parts` — execute scripts in a directory in lexical order with LSB status conventions

Runs every executable in a directory in sorted order, propagating LSB
exit-status semantics (`/etc/cron.*`, init.d-style hook dirs) — the same
contract Debian's `run-parts(8)` provides.

## Details

- **Kind:** binary + library (`SigmaOS-run-parts`)
- **Language:** Rust
- **Maturity:** Implemented — `cargo test`
- **License:** GPL-3.0-or-later

## Build & Test

```sh
cargo build --release
cargo test
cargo clippy -- -D warnings
cargo fmt --check
```

## Usage

```sh
sigmaos-run-parts [--test] [--verbose] <directory>
sigmaos-run-parts --help
```

- executes entries in lexical order; skips dotfiles and names failing the
  `run-parts` naming rules
- `--test` prints what would run without executing
- `--verbose` logs each invocation
- stops on first failure unless configured otherwise (LSB `0`=ok semantics)

## What's next

Runtime integration — see `COMPONENT.toml`.

## See Also

- [SigmaOS-cron](https://github.com/AaryanSinghChauhan09/SigmaOS-cron) —
  `/etc/cron.*` is the canonical run-parts consumer
- [SigmaOS-init-systemd](https://github.com/AaryanSinghChauhan09/SigmaOS-init-systemd)
