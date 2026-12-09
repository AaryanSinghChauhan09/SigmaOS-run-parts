// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]
//! sigmaos-run-parts — run scripts in a directory in lexical order.

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

use sigmaos_run_parts::run_all;

fn usage() -> ! {
    eprintln!(
        "usage: sigmaos-run-parts [options] <directory>\n\
         \x20 options:\n\
         \x20  --test     list scripts without running\n\
         \x20  --verbose  print actions\n\
         \x20  -h         this help\n\
         \x20 anything after <directory> is passed to every script\n\
         \x20 exit status: 0 all ok, 1 a script failed, 2 usage/dir error"
    );
    std::process::exit(2);
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut test = false;
    let mut verbose = false;
    let mut dir: Option<PathBuf> = None;
    let mut script_args: Vec<String> = Vec::new();
    for a in &args {
        match a.as_str() {
            "--test" if dir.is_none() => test = true,
            "--verbose" if dir.is_none() => verbose = true,
            "-h" | "--help" => usage(),
            _ if a.starts_with('-') && dir.is_none() => usage(),
            _ => {
                if dir.is_none() {
                    dir = Some(PathBuf::from(a));
                } else {
                    script_args.push(a.clone());
                }
            }
        }
    }
    let Some(dir) = dir else { usage() };
    if !dir.is_dir() {
        eprintln!("sigmaos-run-parts: {}: not a directory", dir.display());
        return ExitCode::from(2);
    }
    let (ran, failed) = run_all(&dir, test, verbose, &script_args);
    for f in &failed {
        eprintln!("sigmaos-run-parts: {f}");
    }
    if test {
        return ExitCode::SUCCESS;
    }
    if failed.is_empty() {
        ExitCode::SUCCESS
    } else {
        eprintln!("sigmaos-run-parts: {ran} run, {} failed", failed.len());
        ExitCode::FAILURE
    }
}
