// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]
//! sigmaos-run-parts — faithful port of Debian run-parts(8) 5.17.

use std::env;
use std::ffi::OsString;
use std::process::ExitCode;

fn main() -> ExitCode {
    let mut argv = env::args_os();
    let argv0 = argv.next().unwrap_or_else(|| OsString::from("run-parts"));
    let args: Vec<OsString> = argv.collect();
    // run() exits the process for all error/help paths; the return value is
    // only the accumulated exitstatus.
    ExitCode::from(sigmaos_run_parts::run(&argv0, &args) as u8)
}
