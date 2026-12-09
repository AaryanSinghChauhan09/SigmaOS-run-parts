// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]
//! sigmaos-run-parts — run scripts in a directory in lexical order.
//!
//! Option-compatible subset of Debian run-parts(8):
//!   --test  -v/--verbose  --report  --reverse  --exit-on-error
//!   -a/--arg ARG  --list
//! Anything after <directory> is also passed to every script
//! (SigmaOS extension; real run-parts uses only -a/--arg).

use std::env;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use sigmaos_run_parts::{run_all, valid_name, RunConfig};

fn usage() -> ! {
    eprintln!(
        "usage: sigmaos-run-parts [options] <directory> [args...]\n\
         \x20 options:\n\
         \x20  --test           list scripts without running\n\
         \x20  -v, --verbose    print \"run-parts: executing <path>\" lines\n\
         \x20  --report         print \"<path>:\" + output for scripts that produce any\n\
         \x20  --reverse        run in reverse lexical order\n\
         \x20  --exit-on-error  stop at the first failing script\n\
         \x20  -a, --arg=ARG    pass ARG to every script (repeatable)\n\
         \x20  --list           list all valid filenames (incl. non-executable)\n\
         \x20  -h, --help       this help\n\
         \x20 trailing args after <directory> are passed to every script\n\
         \x20 exit status: 0 all ok, 1 a script failed, 2 usage/dir error"
    );
    std::process::exit(2);
}

/// --list: all valid filenames regardless of exec bit.
fn list_valid(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| valid_name(n))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut cfg = RunConfig::default();
    let mut list = false;
    let mut dir: Option<PathBuf> = None;
    let mut script_args: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--test" if dir.is_none() => cfg.test = true,
            "-v" | "--verbose" if dir.is_none() => cfg.verbose = true,
            "--report" if dir.is_none() => cfg.report = true,
            "--reverse" if dir.is_none() => cfg.reverse = true,
            "--exit-on-error" if dir.is_none() => cfg.exit_on_error = true,
            "--list" if dir.is_none() => list = true,
            "-h" | "--help" => usage(),
            "-a" | "--arg" if dir.is_none() => {
                i += 1;
                match args.get(i) {
                    Some(v) => script_args.push(v.clone()),
                    None => usage(),
                }
            }
            _ if a.starts_with("--arg=") && dir.is_none() => {
                script_args.push(a["--arg=".len()..].to_string());
            }
            _ if a.starts_with('-') && dir.is_none() => usage(),
            _ => {
                if dir.is_none() {
                    dir = Some(PathBuf::from(a));
                } else {
                    script_args.push(a.to_string());
                }
            }
        }
        i += 1;
    }
    let Some(dir) = dir else { usage() };
    if !dir.is_dir() {
        eprintln!("sigmaos-run-parts: {}: not a directory", dir.display());
        return ExitCode::from(2);
    }
    if list {
        if cfg.test {
            eprintln!("sigmaos-run-parts: --list cannot be used with --test");
            return ExitCode::from(2);
        }
        for n in list_valid(&dir) {
            println!("{}", dir.join(&n).display());
        }
        return ExitCode::SUCCESS;
    }
    // Failures were already reported to stderr by run_all in execution
    // order (matching real run-parts); the exit code carries the result.
    let (_ran, failed) = run_all(&dir, &cfg, &script_args);
    if cfg.test {
        return ExitCode::SUCCESS;
    }
    // Real run-parts prints no summary — exit code alone reports failure.
    if failed.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
