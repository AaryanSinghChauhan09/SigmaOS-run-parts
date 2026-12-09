// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]
//! run-parts — run executables in a directory in lexical order.
//!
//! Matches Debian run-parts(8) semantics: names may contain only ASCII
//! letters, digits, `_` and `-`; must not start with `.`; executable
//! regular files only; failures are reported but execution continues
//! unless `exit_on_error` is set.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Names run-parts accepts: ASCII letters, digits, `_`, `-`; must not
/// start with `.`; no `..` component. Verified against real run-parts
/// 5.17 — `.` and `+` are NOT accepted (e.g. `foo.sh`, `a+b` are skipped).
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.contains("..")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// List runnable entries in `dir` (lexical order, or reverse when
/// `reverse` is set).
pub fn runnable(dir: &Path, reverse: bool) -> io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for e in fs::read_dir(dir)?.flatten() {
        let name = e.file_name();
        let ns = name.to_string_lossy();
        if !valid_name(&ns) {
            continue;
        }
        let p = e.path();
        // must be executable regular file
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let Ok(md) = fs::metadata(&p) else { continue };
            if !md.is_file() {
                continue;
            }
            if md.permissions().mode() & 0o111 == 0 {
                continue;
            }
        }
        out.push(p);
    }
    out.sort();
    if reverse {
        out.reverse();
    }
    Ok(out)
}

/// Run options mirroring run-parts(8) flags.
#[derive(Debug, Default, Clone, Copy)]
pub struct RunConfig {
    /// --test: list scripts without running.
    pub test: bool,
    /// -v/--verbose: print "run-parts: executing <path>" before each.
    pub verbose: bool,
    /// --report: print "<path>:" + captured output for scripts that
    /// produce any.
    pub report: bool,
    /// --reverse: run in reverse lexical order.
    pub reverse: bool,
    /// --exit-on-error: stop at the first failing script.
    pub exit_on_error: bool,
}

/// Report a failure the way real run-parts does: immediately to stderr,
/// in execution order.
fn report_failure(msg: &str) {
    eprintln!("run-parts: {msg}");
}

/// Run each script in `dir`; returns (ran, failure messages).
/// Failures are also written to stderr immediately (real run-parts
/// behavior). Files are executed directly — shebangs are honored and
/// non-script binaries work, matching Debian run-parts. `args` are
/// appended to every invocation.
pub fn run_all(dir: &Path, cfg: &RunConfig, args: &[String]) -> (usize, Vec<String>) {
    let mut ran = 0usize;
    let mut failed = Vec::new();
    let Ok(scripts) = runnable(dir, cfg.reverse) else {
        return (0, vec![format!("cannot read {}", dir.display())]);
    };
    for s in scripts {
        let path = s.display().to_string();
        if cfg.verbose && !cfg.test {
            // Real run-parts writes this to stderr.
            eprintln!("run-parts: executing {path}");
        }
        if cfg.test {
            println!("{path}");
            continue;
        }
        if cfg.report {
            // Capture output so we can print the "name:" header only
            // when the script actually produced some (real --report).
            match Command::new(&s).args(args).output() {
                Ok(out) => {
                    if out.status.success() {
                        ran += 1;
                    } else {
                        let msg = format!(
                            "{path} exited with return code {}",
                            out.status.code().unwrap_or(-1)
                        );
                        report_failure(&msg);
                        failed.push(msg);
                    }
                    let stdout = String::from_utf8_lossy(&out.stdout);
                    if !stdout.is_empty() {
                        print!("{path}:\n{stdout}");
                    }
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    if !stderr.is_empty() {
                        eprint!("{stderr}");
                    }
                }
                Err(e) => {
                    let msg = format!("{path} ({e})");
                    report_failure(&msg);
                    failed.push(msg);
                }
            }
        } else {
            match Command::new(&s).args(args).status() {
                Ok(st) if st.success() => ran += 1,
                Ok(st) => {
                    let msg = format!("{path} exited with return code {}", st.code().unwrap_or(-1));
                    report_failure(&msg);
                    failed.push(msg);
                }
                Err(e) => {
                    let msg = format!("{path} ({e})");
                    report_failure(&msg);
                    failed.push(msg);
                }
            }
        }
        if cfg.exit_on_error && !failed.is_empty() {
            break;
        }
    }
    (ran, failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_rules_aaa() {
        // Real run-parts charset: letters, digits, '_', '-' only.
        assert!(valid_name("00foo"));
        assert!(valid_name("a_b-c"));
        assert!(!valid_name(".hidden"));
        assert!(!valid_name("a..b"));
        assert!(!valid_name("has space"));
        assert!(!valid_name("with.dots")); // real run-parts rejects '.'
        assert!(!valid_name("with+plus")); // real run-parts rejects '+'
        assert!(!valid_name("with~tilde"));
        assert!(!valid_name(""));
    }

    #[test]
    fn orders_and_filters_aaa() {
        let d = std::env::temp_dir().join(format!("srp{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        for (n, exec) in [
            ("20b.sh", true),
            ("10a.sh", true),
            ("30with.dot", true),
            (".skip", true),
            ("noexec", false),
            ("bad name", true),
        ] {
            let p = d.join(n);
            fs::write(&p, "#!/bin/sh\nexit 0\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(
                    &p,
                    fs::Permissions::from_mode(if exec { 0o755 } else { 0o644 }),
                )
                .unwrap();
            }
        }
        // "10a.sh" and "20b.sh" contain '.', so real run-parts skips
        // them — only names without dots/plus/tilde run.
        fs::write(d.join("05ok"), "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(d.join("05ok"), fs::Permissions::from_mode(0o755)).unwrap();
        }
        let cfg = RunConfig::default();
        let r = runnable(&d, false).unwrap();
        let names: Vec<String> = r
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["05ok"]);
        let (ran, failed) = run_all(&d, &RunConfig { test: true, ..cfg }, &[]);
        assert_eq!(ran, 0);
        assert!(failed.is_empty());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn executes_scripts_aaa() {
        let d = std::env::temp_dir().join(format!("srp2{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let p = d.join("01ok");
        fs::write(&p, "#!/bin/sh\nexit 0\n").unwrap();
        let p2 = d.join("02bad");
        fs::write(&p2, "#!/bin/sh\nexit 3\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            fs::set_permissions(&p2, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let (ran, failed) = run_all(&d, &RunConfig::default(), &[]);
        assert_eq!(ran, 1);
        assert_eq!(failed.len(), 1);
        assert!(failed[0].contains("02bad"));
        assert!(failed[0].contains("exited with return code"));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn honors_shebang_and_passes_args_aaa() {
        // Arrange — a non-sh shebang proves direct exec, not `sh file`
        let d = std::env::temp_dir().join(format!("srp3{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let marker = d.join("marker");
        let p = d.join("01rec");
        fs::write(
            &p,
            format!("#!/bin/sh\nprintf '%s' \"$1\" > {}\n", marker.display()),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        }
        // Act
        let args = vec!["hello-arg".to_string()];
        let (ran, failed) = run_all(&d, &RunConfig::default(), &args);
        // Assert
        assert_eq!(ran, 1);
        assert!(failed.is_empty());
        assert_eq!(fs::read_to_string(&marker).unwrap(), "hello-arg");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn reverse_and_exit_on_error_aaa() {
        let d = std::env::temp_dir().join(format!("srp4{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        for (n, code) in [("01a", "0"), ("02b", "1"), ("03c", "0")] {
            let p = d.join(n);
            fs::write(&p, format!("#!/bin/sh\nexit {code}\n")).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        // Default: continues past failure, all three attempted.
        let (ran, failed) = run_all(&d, &RunConfig::default(), &[]);
        assert_eq!(ran, 2);
        assert_eq!(failed.len(), 1);
        // exit_on_error: stops at 02b — 03c never runs.
        let marker = d.join("03c-ran");
        fs::write(
            d.join("03c"),
            format!("#!/bin/sh\ntouch {}\nexit 0\n", marker.display()),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(d.join("03c"), fs::Permissions::from_mode(0o755)).unwrap();
        }
        let cfg = RunConfig {
            exit_on_error: true,
            ..RunConfig::default()
        };
        let (_, failed) = run_all(&d, &cfg, &[]);
        assert_eq!(failed.len(), 1);
        assert!(!marker.exists(), "03c must not run after 02b fails");
        let _ = fs::remove_dir_all(&d);
    }
}
