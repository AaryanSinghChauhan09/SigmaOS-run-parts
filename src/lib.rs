// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]
//! run-parts — faithful port of Debian run-parts(8) 5.17 (debianutils).
//!
//! Byte-for-byte behavioral parity with the reference C implementation:
//! GNU getopt_long option parsing (permutation, abbreviations, clustering),
//! POSIX ERE filename validation (classical / --lsbsysinit / --regex),
//! scandir+alphasort ordering, stat/access classification, fork/exec of
//! each script with -a arguments, --report pipe multiplexing, --stdin
//! temporary-file multiplexing, --new-session, --umask, --reverse,
//! --exit-on-error, --debug and --verbose diagnostics.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, IsTerminal, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::{AsFd, OwnedFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::OnceLock;

mod ere;

use ere::Ere;
use rustix::event::{PollFd, PollFlags, Timespec};
use rustix::fs::{Dir, Mode, OFlags};
use rustix::io::Errno;

// ---------------------------------------------------------------------------
// Output helpers — all diagnostics go through raw fd writes so EPIPE maps to
// the same death-by-SIGPIPE (141) the C stdio version exhibits.
// ---------------------------------------------------------------------------

fn raw_write_all(fd: std::os::fd::BorrowedFd<'_>, mut buf: &[u8]) {
    while !buf.is_empty() {
        match rustix::io::write(fd, buf) {
            Ok(0) => return,
            Ok(n) => buf = &buf[n..],
            Err(e) => {
                if e == Errno::PIPE {
                    std::process::exit(141);
                }
                return;
            }
        }
    }
}

fn raw_write_once(fd: std::os::fd::BorrowedFd<'_>, buf: &[u8]) {
    match rustix::io::write(fd, buf) {
        Err(e) if e == Errno::PIPE => std::process::exit(141),
        _ => {}
    }
}

thread_local! {
    /// C stdio stdout buffer: block-buffered (8192) on non-TTY, line-buffered
    /// on TTY.  Flushed explicitly before every normal exit; dropped on
    /// signal-style exits (EPIPE→141) exactly like unflushed stdio buffers.
    static OUT_BUF: std::cell::RefCell<Vec<u8>> =
        std::cell::RefCell::new(Vec::with_capacity(8192));
}

static OUT_TTY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

fn stdout_is_tty() -> bool {
    *OUT_TTY.get_or_init(|| io::stdout().is_terminal())
}

fn flush_stdout() {
    OUT_BUF.with(|b| {
        let mut b = b.borrow_mut();
        if b.is_empty() {
            return;
        }
        let data = std::mem::take(&mut *b);
        let so = io::stdout();
        raw_write_all(so.as_fd(), &data);
    });
}

fn out_bytes(msg: &[u8]) {
    OUT_BUF.with(|b| {
        let mut b = b.borrow_mut();
        b.extend_from_slice(msg);
        let so = io::stdout();
        if stdout_is_tty() {
            // Line-buffered: flush through the last newline.
            if let Some(nl) = b.iter().rposition(|&c| c == b'\n') {
                let data: Vec<u8> = b.drain(..=nl).collect();
                raw_write_all(so.as_fd(), &data);
            }
        } else if b.len() >= 8192 {
            let data = std::mem::take(&mut *b);
            raw_write_all(so.as_fd(), &data);
        }
    });
}

/// exit(3)-equivalent: flush stdio stdout, then terminate.
fn xexit(code: i32) -> ! {
    flush_stdout();
    std::process::exit(code);
}

fn err_bytes(msg: &[u8]) {
    let se = io::stderr();
    raw_write_all(se.as_fd(), msg);
}

/// strerror(3) text for an errno value (strips the " (os error N)" suffix
/// that std::io::Error's Display adds).
fn strerror(errno: i32) -> Vec<u8> {
    let s = io::Error::from_raw_os_error(errno).to_string();
    let s = match s.rfind(" (os error") {
        Some(i) => &s[..i],
        None => s.as_str(),
    };
    s.as_bytes().to_vec()
}

fn errno_of(e: &io::Error) -> i32 {
    e.raw_os_error().unwrap_or(0)
}

/// error(3)-style diagnostic: "run-parts: <msg>\n" on stderr.
fn error_msg(msg: &[u8]) {
    let mut m = Vec::with_capacity(msg.len() + 12);
    m.extend_from_slice(b"run-parts: ");
    m.extend_from_slice(msg);
    m.push(b'\n');
    err_bytes(&m);
}

fn exit_err(msg: &[u8]) -> ! {
    error_msg(msg);
    xexit(1);
}

// ---------------------------------------------------------------------------
// Process credentials for access(2) checks (real uid/gid + groups).
// ---------------------------------------------------------------------------

struct Creds {
    uid: u32,
    gid: u32,
    groups: Vec<u32>,
}

fn creds() -> &'static Creds {
    static CREDS: OnceLock<Creds> = OnceLock::new();
    CREDS.get_or_init(|| {
        let mut uid = u32::MAX;
        let mut gid = u32::MAX;
        let mut groups = Vec::new();
        if let Ok(status) = fs::read_to_string("/proc/self/status") {
            for line in status.lines() {
                if let Some(rest) = line.strip_prefix("Uid:") {
                    uid = rest
                        .split_whitespace()
                        .next()
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(u32::MAX);
                } else if let Some(rest) = line.strip_prefix("Gid:") {
                    gid = rest
                        .split_whitespace()
                        .next()
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(u32::MAX);
                } else if let Some(rest) = line.strip_prefix("Groups:") {
                    groups = rest
                        .split_whitespace()
                        .filter_map(|v| v.parse().ok())
                        .collect();
                }
            }
        }
        Creds { uid, gid, groups }
    })
}

/// access(path, X_OK) for a stat() result: owner/group/other execute bits
/// against real uid/gid/groups; root needs any exec bit.
fn x_ok(md: &fs::Metadata) -> bool {
    let mode = md.mode();
    let c = creds();
    if c.uid == 0 {
        return mode & 0o111 != 0;
    }
    if c.uid == md.uid() {
        return mode & 0o100 != 0;
    }
    if c.gid == md.gid() || c.groups.contains(&md.gid()) {
        return mode & 0o010 != 0;
    }
    mode & 0o001 != 0
}

/// access(path, R_OK): root always passes; otherwise owner/group/other read.
fn r_ok(md: &fs::Metadata) -> bool {
    let mode = md.mode();
    let c = creds();
    if c.uid == 0 {
        return true;
    }
    if c.uid == md.uid() {
        return mode & 0o400 != 0;
    }
    if c.gid == md.gid() || c.groups.contains(&md.gid()) {
        return mode & 0o040 != 0;
    }
    mode & 0o004 != 0
}

// ---------------------------------------------------------------------------
// GNU getopt_long emulation for optstring "u:ha:vV" and the run-parts table.
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum Got {
    /// No-argument option character ('v', 'd', 'h', 'V').
    Short(u8),
    /// Option with required argument ('u', 'a').
    ShortArg(u8, OsString),
    /// Long flag option by table index (flag already conceptually applied by
    /// getopt; index 11 carries its argument separately).
    Flag(usize),
    /// --regex: flag index 11 plus its argument.
    Regex(OsString),
    /// Non-option operand (permuted order).
    Operand(OsString),
    /// getopt printed an error; caller prints the "Try ..." line and exits.
    OptErr,
}

struct LongOpt {
    name: &'static [u8],
    has_arg: bool,
    /// Flag-option table index for `flag != NULL` entries, else the char val.
    kind: LongKind,
}

enum LongKind {
    Flag(usize),
    Char(u8),
}

// Order is significant: ambiguity listings follow this table order and
// --regex must remain index 11 (the C code hardcodes option_index==11).
const LONG_OPTS: &[LongOpt] = &[
    LongOpt {
        name: b"test",
        has_arg: false,
        kind: LongKind::Flag(0),
    },
    LongOpt {
        name: b"list",
        has_arg: false,
        kind: LongKind::Flag(1),
    },
    LongOpt {
        name: b"verbose",
        has_arg: false,
        kind: LongKind::Char(b'v'),
    },
    LongOpt {
        name: b"debug",
        has_arg: false,
        kind: LongKind::Char(b'd'),
    },
    LongOpt {
        name: b"report",
        has_arg: false,
        kind: LongKind::Flag(4),
    },
    LongOpt {
        name: b"reverse",
        has_arg: false,
        kind: LongKind::Flag(5),
    },
    LongOpt {
        name: b"umask",
        has_arg: true,
        kind: LongKind::Char(b'u'),
    },
    LongOpt {
        name: b"arg",
        has_arg: true,
        kind: LongKind::Char(b'a'),
    },
    LongOpt {
        name: b"help",
        has_arg: false,
        kind: LongKind::Char(b'h'),
    },
    LongOpt {
        name: b"version",
        has_arg: false,
        kind: LongKind::Char(b'V'),
    },
    LongOpt {
        name: b"lsbsysinit",
        has_arg: false,
        kind: LongKind::Flag(10),
    },
    LongOpt {
        name: b"regex",
        has_arg: true,
        kind: LongKind::Flag(11),
    },
    LongOpt {
        name: b"stdin",
        has_arg: false,
        kind: LongKind::Flag(12),
    },
    LongOpt {
        name: b"exit-on-error",
        has_arg: false,
        kind: LongKind::Flag(13),
    },
    LongOpt {
        name: b"new-session",
        has_arg: false,
        kind: LongKind::Flag(14),
    },
];

/// optstring "u:ha:vV" — returns Some(true) when the option requires an arg.
fn short_opt(c: u8) -> Option<bool> {
    match c {
        b'u' | b'a' => Some(true),
        b'h' | b'v' | b'V' => Some(false),
        _ => None,
    }
}

struct Getopt {
    argv0: OsString,
    args: Vec<OsString>,
    i: usize,
    /// Remaining bytes of the current short-option cluster.
    cluster: Vec<u8>,
    /// POSIXLY_CORRECT ordering (no permutation) once a non-option is seen.
    tail_operands: bool,
    permute: bool,
    done: bool,
}

impl Getopt {
    fn new(argv0: OsString, args: &[OsString]) -> Self {
        // glibc getopt: PERMUTE unless POSIXLY_CORRECT is present in the
        // environment (any value, including empty); _POSIX_OPTION_ORDER
        // cannot override it.
        let permute = env::var_os("POSIXLY_CORRECT").is_none();
        Getopt {
            argv0,
            args: args.to_vec(),
            i: 0,
            cluster: Vec::new(),
            tail_operands: false,
            permute,
            done: false,
        }
    }

    fn opt_error(&self, msg: &[u8]) {
        let mut m = Vec::new();
        m.extend_from_slice(self.argv0.as_bytes());
        m.extend_from_slice(b": ");
        m.extend_from_slice(msg);
        m.push(b'\n');
        err_bytes(&m);
    }

    /// Fetch the next argv element as an option argument (verbatim, even if
    /// it looks like an option). Returns None when absent.
    fn next_argv_arg(&mut self) -> Option<OsString> {
        if self.i >= self.args.len() {
            return None;
        }
        let a = self.args[self.i].clone();
        self.i += 1;
        Some(a)
    }

    fn long_error_missing_arg(&self, canon: &[u8]) {
        let mut m = Vec::new();
        m.extend_from_slice(b"option '--");
        m.extend_from_slice(canon);
        m.extend_from_slice(b"' requires an argument");
        self.opt_error(&m);
    }

    /// Resolve a long option name (bytes before any '='). Returns the table
    /// index, or prints the appropriate getopt diagnostic and returns Err.
    fn resolve_long(&self, elem: &[u8], name: &[u8]) -> Result<usize, ()> {
        // Exact match wins over prefix candidates.
        for (idx, o) in LONG_OPTS.iter().enumerate() {
            if o.name == name {
                return Ok(idx);
            }
        }
        let matches: Vec<usize> = LONG_OPTS
            .iter()
            .enumerate()
            .filter(|(_, o)| o.name.starts_with(name))
            .map(|(i, _)| i)
            .collect();
        match matches.len() {
            0 => {
                let mut m = Vec::new();
                m.extend_from_slice(b"unrecognized option '");
                m.extend_from_slice(elem);
                m.push(b'\'');
                self.opt_error(&m);
                Err(())
            }
            1 => Ok(matches[0]),
            _ => {
                let mut m = Vec::new();
                m.extend_from_slice(b"option '");
                m.extend_from_slice(elem);
                m.extend_from_slice(b"' is ambiguous; possibilities:");
                for i in &matches {
                    m.push(b' ');
                    m.extend_from_slice(b"'--");
                    m.extend_from_slice(LONG_OPTS[*i].name);
                    m.push(b'\'');
                }
                self.opt_error(&m);
                Err(())
            }
        }
    }

    fn next(&mut self) -> Option<Got> {
        loop {
            if self.done {
                return None;
            }
            // Finish a short-option cluster first.
            if !self.cluster.is_empty() {
                let c = self.cluster.remove(0);
                match short_opt(c) {
                    Some(needs_arg) => {
                        if needs_arg {
                            let arg = if !self.cluster.is_empty() {
                                let a = OsString::from_vec(std::mem::take(&mut self.cluster));
                                Some(a)
                            } else {
                                self.next_argv_arg()
                            };
                            match arg {
                                Some(a) => return Some(Got::ShortArg(c, a)),
                                None => {
                                    let mut m = Vec::new();
                                    m.extend_from_slice(b"option requires an argument -- '");
                                    m.push(c);
                                    m.push(b'\'');
                                    self.opt_error(&m);
                                    return Some(Got::OptErr);
                                }
                            }
                        } else {
                            return Some(Got::Short(c));
                        }
                    }
                    None => {
                        let mut m = Vec::new();
                        m.extend_from_slice(b"invalid option -- '");
                        m.push(c);
                        m.push(b'\'');
                        self.opt_error(&m);
                        return Some(Got::OptErr);
                    }
                }
            }
            if self.tail_operands {
                if self.i >= self.args.len() {
                    self.done = true;
                    return None;
                }
                let a = self.args[self.i].clone();
                self.i += 1;
                return Some(Got::Operand(a));
            }
            if self.i >= self.args.len() {
                self.done = true;
                return None;
            }
            let elem = self.args[self.i].clone();
            self.i += 1;
            let bytes = elem.as_bytes();
            if bytes == b"--" {
                self.tail_operands = true;
                continue;
            }
            if bytes.len() < 2 || bytes[0] != b'-' {
                // Non-option operand.
                if !self.permute {
                    self.tail_operands = true;
                }
                return Some(Got::Operand(elem));
            }
            if bytes[1] == b'-' {
                // Long option: "--name" or "--name=value".
                let body = &bytes[2..];
                let eq = body.iter().position(|&b| b == b'=');
                let (name, inline_val) = match eq {
                    Some(p) => (&body[..p], Some(&body[p + 1..])),
                    None => (body, None),
                };
                let idx = match self.resolve_long(bytes, name) {
                    Ok(i) => i,
                    Err(()) => return Some(Got::OptErr),
                };
                let opt = &LONG_OPTS[idx];
                match (&opt.kind, opt.has_arg, inline_val) {
                    (_, false, Some(_)) => {
                        let mut m = Vec::new();
                        m.extend_from_slice(b"option '--");
                        m.extend_from_slice(opt.name);
                        m.extend_from_slice(b"' doesn't allow an argument");
                        self.opt_error(&m);
                        return Some(Got::OptErr);
                    }
                    (LongKind::Char(c), true, val) => {
                        let arg = match val {
                            Some(v) => OsString::from_vec(v.to_vec()),
                            None => match self.next_argv_arg() {
                                Some(a) => a,
                                None => {
                                    self.long_error_missing_arg(opt.name);
                                    return Some(Got::OptErr);
                                }
                            },
                        };
                        return Some(Got::ShortArg(*c, arg));
                    }
                    (LongKind::Char(c), false, None) => return Some(Got::Short(*c)),
                    (LongKind::Flag(f), true, val) => {
                        let arg = match val {
                            Some(v) => OsString::from_vec(v.to_vec()),
                            None => match self.next_argv_arg() {
                                Some(a) => a,
                                None => {
                                    self.long_error_missing_arg(opt.name);
                                    return Some(Got::OptErr);
                                }
                            },
                        };
                        if *f == 11 {
                            return Some(Got::Regex(arg));
                        }
                        return Some(Got::Flag(*f));
                    }
                    (LongKind::Flag(f), false, None) => return Some(Got::Flag(*f)),
                }
            }
            // Short-option cluster: bytes[1..] are option characters.
            self.cluster = bytes[1..].to_vec();
        }
    }
}

// ---------------------------------------------------------------------------
// POSIX ERE matching — faithful port of glibc regcomp(REG_EXTENDED)/regexec
// (see ere.rs for the grammar and error taxonomy).
// ---------------------------------------------------------------------------

fn ere_compile(pattern: &[u8]) -> Result<Ere, String> {
    Ere::compile(pattern).map_err(|m| m.to_string())
}

struct Patterns {
    /// RUNPARTS_NORMAL: classical ^[a-zA-Z0-9_-]+$
    classical: Option<Ere>,
    /// RUNPARTS_ERE: user --regex pattern.
    custom: Option<Ere>,
    /// RUNPARTS_LSBSYSINIT trio.
    lsb: Option<(Ere, Ere, Ere)>,
}

const LSB_HIERRE: &str = "^_?([a-z0-9_.]+-)+[a-z0-9]+$";
const LSB_EXCSRE: &str = "^[a-z0-9-].*\\.dpkg-(old|dist|new|tmp)$";
const LSB_TRADRE: &str = "^[a-z0-9][a-z0-9_-]*$";
const CLASSICAL: &str = "^[a-zA-Z0-9_-]+$";

fn compile_builtin(pat: &str) -> Ere {
    Ere::compile(pat.as_bytes()).expect("built-in run-parts pattern must compile")
}

fn regex_compile_pattern(st: &State) -> Patterns {
    let build = |pat: &[u8]| -> Result<Ere, String> { ere_compile(pat) };
    let fail = |msg: &str| -> ! {
        let mut m = b"Unable to build regexp: ".to_vec();
        m.extend_from_slice(msg.as_bytes());
        m.push(b'\n');
        err_bytes(&m);
        xexit(1);
    };
    match st.regex_mode {
        1 => {
            // RUNPARTS_ERE — custom_ere is always set when mode==1.
            let pat = st.custom_ere.clone().unwrap_or_default();
            match build(pat.as_bytes()) {
                Ok(re) => Patterns {
                    classical: None,
                    custom: Some(re),
                    lsb: None,
                },
                Err(m) => fail(&m),
            }
        }
        100 => {
            // RUNPARTS_LSBSYSINIT — constant patterns; compile in C order.
            let h = compile_builtin(LSB_HIERRE);
            let e = compile_builtin(LSB_EXCSRE);
            let t = compile_builtin(LSB_TRADRE);
            Patterns {
                classical: None,
                custom: None,
                lsb: Some((h, e, t)),
            }
        }
        _ => Patterns {
            classical: Some(compile_builtin(CLASSICAL)),
            custom: None,
            lsb: None,
        },
    }
}

// ---------------------------------------------------------------------------
// valid_name() — filename filter with --debug diagnostics.
// ---------------------------------------------------------------------------

fn debug_line(name: &[u8], text: &[u8]) {
    let mut m = Vec::new();
    m.push(b'"');
    m.extend_from_slice(name);
    m.extend_from_slice(b"\": ");
    m.extend_from_slice(text);
    m.push(b'\n');
    err_bytes(&m);
}

fn pass_fail(ok: bool) -> &'static [u8] {
    if ok {
        b"pass"
    } else {
        b"fail"
    }
}

fn valid_name(name: &[u8], st: &State, pats: &Patterns) -> bool {
    match st.regex_mode {
        1 => {
            let re = pats.custom.as_ref().unwrap();
            let retval = re.is_match(name);
            if st.debug_mode {
                let mut t = b"customre ".to_vec();
                t.extend_from_slice(pass_fail(retval));
                debug_line(name, &t);
            }
            retval
        }
        100 => {
            let (hierre, excsre, tradre) = pats.lsb.as_ref().unwrap();
            if hierre.is_match(name) {
                // retval = regexec(excsre): nonzero (no match) means valid.
                let retval = !excsre.is_match(name);
                if st.debug_mode {
                    let mut t = b"hierre pass, excsre ".to_vec();
                    t.extend_from_slice(pass_fail(retval));
                    debug_line(name, &t);
                }
                retval
            } else {
                let retval = tradre.is_match(name);
                if st.debug_mode {
                    let mut t = b"tradre ".to_vec();
                    t.extend_from_slice(pass_fail(retval));
                    debug_line(name, &t);
                }
                retval
            }
        }
        _ => {
            let re = pats.classical.as_ref().unwrap();
            let retval = re.is_match(name);
            if st.debug_mode {
                let mut t = b"classicalre ".to_vec();
                t.extend_from_slice(pass_fail(retval));
                debug_line(name, &t);
            }
            retval
        }
    }
}

// ---------------------------------------------------------------------------
// --umask parsing: sscanf(optarg, "%o", &mask) semantics.
// ---------------------------------------------------------------------------

fn set_umask(optarg: &OsStr) {
    let bytes = optarg.as_bytes();
    let mut i = 0;
    // sscanf %o skips leading whitespace.
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    let mut neg = false;
    if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
        neg = bytes[i] == b'-';
        i += 1;
    }
    let mut val: u64 = 0;
    let mut ndigits = 0;
    while i < bytes.len() && (b'0'..=b'7').contains(&bytes[i]) {
        if val > (u64::MAX - 7) / 8 {
            val = u64::MAX;
        } else {
            val = val * 8 + (bytes[i] - b'0') as u64;
        }
        ndigits += 1;
        i += 1;
    }
    // Traailing characters are ignored by sscanf.
    if ndigits == 0 {
        exit_err(b"bad umask value");
    }
    // strtoul saturates at ULONG_MAX; the unsigned int cast truncates.
    let v = if neg { val.wrapping_neg() } else { val };
    let mask = if val == u64::MAX { u32::MAX } else { v as u32 };
    if mask > 0o7777 {
        exit_err(b"bad umask value");
    }
    rustix::process::umask(Mode::from(mask));
}

// ---------------------------------------------------------------------------
// --stdin: copy stdin into an unnamed temporary file (O_TMPFILE semantics).
// ---------------------------------------------------------------------------

fn open_tmpfile_rw() -> Option<File> {
    let tmpdir = env::var_os("TMPDIR").unwrap_or_else(|| OsString::from("/tmp"));
    match rustix::fs::open(
        Path::new(&tmpdir),
        OFlags::RDWR | OFlags::TMPFILE | OFlags::EXCL,
        Mode::from(0o600),
    ) {
        Ok(fd) => Some(File::from(fd)),
        Err(_) => None,
    }
}

/// copy_stdin(): drain stdin into the temp file. On failure prints the
/// doubled-prefix diagnostics and exits(1) via the caller contract.
fn copy_stdin(st: &mut State) {
    let mut file = match open_tmpfile_rw() {
        Some(f) => f,
        None => {
            // fd == -1 path: first read decides which diagnostic fires.
            let mut buf = [0u8; 4096];
            match io::stdin().read(&mut buf) {
                Err(_) => {
                    error_msg(b"run-parts: failed to read from stdin\n");
                }
                Ok(0) => {}
                Ok(_) => {
                    error_msg(b"run-parts: failed to write to temporary file\n");
                }
            }
            error_msg(b"run-parts: failed to copy content of stdin\n");
            xexit(1);
        }
    };
    let mut buf = [0u8; 4096];
    loop {
        match io::stdin().read(&mut buf) {
            Err(_) => {
                error_msg(b"run-parts: failed to read from stdin\n");
                error_msg(b"run-parts: failed to copy content of stdin\n");
                xexit(1);
            }
            Ok(0) => break,
            Ok(n) => {
                if file.write_all(&buf[..n]).is_err() {
                    error_msg(b"run-parts: failed to write to temporary file\n");
                    error_msg(b"run-parts: failed to copy content of stdin\n");
                    xexit(1);
                }
            }
        }
    }
    st.stdin_file = Some(file);
}

// ---------------------------------------------------------------------------
// run_part(): fork/exec one script, with --report pipe multiplexing.
// ---------------------------------------------------------------------------

#[derive(Default)]
struct State {
    test_mode: bool,
    list_mode: bool,
    verbose_mode: bool,
    debug_mode: bool,
    report_mode: bool,
    reverse_mode: bool,
    exit_on_error_mode: bool,
    new_session_mode: bool,
    stdin_mode: bool,
    regex_mode: i32,
    exitstatus: i32,
    /// -a/--arg values (C `args` array after the NULL placeholder).
    user_args: Vec<OsString>,
    custom_ere: Option<OsString>,
    stdin_file: Option<File>,
}

fn prog_bytes(p: &OsStr) -> Vec<u8> {
    p.as_bytes().to_vec()
}

/// "run-parts: <prog> exited with return code <n>" / signal variant.
fn note_exit_status(st: &mut State, prog: &[u8], status: ExitStatus) {
    if let Some(code) = status.code() {
        if code != 0 {
            let mut m = b"run-parts: ".to_vec();
            m.extend_from_slice(prog);
            m.extend_from_slice(b" exited with return code ");
            m.extend_from_slice(code.to_string().as_bytes());
            m.push(b'\n');
            err_bytes(&m);
            st.exitstatus = code;
        }
    } else if let Some(sig) = status.signal() {
        let mut m = b"run-parts: ".to_vec();
        m.extend_from_slice(prog);
        m.extend_from_slice(b" exited because of uncaught signal ");
        m.extend_from_slice(sig.to_string().as_bytes());
        m.push(b'\n');
        err_bytes(&m);
        st.exitstatus = 1;
    }
}

fn waitpid_err(e: &io::Error) -> ! {
    let mut m = b"waitpid: ".to_vec();
    m.extend_from_slice(&strerror(errno_of(e)));
    error_msg(&m);
    xexit(1);
}

/// Child-side stdin wiring: dup of the temp file rewound to offset 0.
fn child_stdin(st: &State) -> Option<Stdio> {
    if !st.stdin_mode {
        return None;
    }
    let f = st.stdin_file.as_ref()?;
    match f.try_clone() {
        Ok(mut c) => match c.seek(SeekFrom::Start(0)) {
            Ok(_) => Some(Stdio::from(c)),
            Err(_) => None,
        },
        Err(_) => None,
    }
}

/// Emulate the fork+exec failure path: the C child prints
/// "failed to exec" and exits(1); the parent then reports return code 1.
fn exec_fail(st: &mut State, prog: &[u8], errno: i32, report: bool) {
    let mut msg = b"run-parts: failed to exec ".to_vec();
    msg.extend_from_slice(prog);
    msg.extend_from_slice(b": ");
    msg.extend_from_slice(&strerror(errno));
    msg.push(b'\n');
    if report {
        // In report mode the child's stderr was the perr pipe: the parent
        // prints the "prog:" header on stderr before the first byte.
        let mut h = prog.to_vec();
        h.extend_from_slice(b":\n");
        err_bytes(&h);
    }
    err_bytes(&msg);
    let mut m = b"run-parts: ".to_vec();
    m.extend_from_slice(prog);
    m.extend_from_slice(b" exited with return code 1\n");
    err_bytes(&m);
    st.exitstatus = 1;
}

fn fork_fail(errno: i32) -> ! {
    let mut m = b"failed to fork: ".to_vec();
    m.extend_from_slice(&strerror(errno));
    error_msg(&m);
    xexit(1);
}

fn pipe_err(e: Errno) -> ! {
    let mut m = b"pipe: ".to_vec();
    m.extend_from_slice(&strerror(e.raw_os_error()));
    error_msg(&m);
    xexit(1);
}

fn run_part(prog: &OsStr, st: &mut State) {
    let prog_b = prog_bytes(prog);
    let mut out_r: Option<OwnedFd> = None;
    let mut err_r: Option<OwnedFd> = None;

    // --new-session: spawn a re-exec helper that calls setsid(2) then
    // execv(2)s the script. Command::pre_exec would need unsafe, which the
    // crate forbids; the helper is the same process image so the child pid
    // the parent waits on is unchanged.
    let mut cmd = if st.new_session_mode {
        let mut c = Command::new(setsid_helper_path());
        c.arg(SETSID_TAG).arg(prog).args(&st.user_args);
        c
    } else {
        let mut c = Command::new(prog);
        c.args(&st.user_args);
        c
    };
    if let Some(stdin) = child_stdin(st) {
        cmd.stdin(stdin);
    }
    if st.report_mode {
        // pipe(pout) || pipe(perr): the error pipe is only created when the
        // output pipe succeeds.
        match rustix::pipe::pipe() {
            Ok((r, w)) => {
                out_r = Some(r);
                cmd.stdout(Stdio::from(w));
            }
            Err(e) => pipe_err(e),
        }
        match rustix::pipe::pipe() {
            Ok((r, w)) => {
                err_r = Some(r);
                cmd.stderr(Stdio::from(w));
            }
            Err(e) => pipe_err(e),
        }
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let errno = errno_of(&e);
            if errno == 11 {
                // EAGAIN: fork(2) failure.
                fork_fail(errno);
            }
            exec_fail(st, &prog_b, errno, st.report_mode);
            return;
        }
    };
    // Dropping the Command closes the parent's copies of the pipe write
    // ends — the child holds its own, matching close(pout[1])/close(perr[1]).
    drop(cmd);

    let status = if st.report_mode {
        report_wait(&mut child, &prog_b, out_r.unwrap(), err_r.unwrap())
    } else {
        match child.wait() {
            Ok(s) => s,
            Err(e) => waitpid_err(&e),
        }
    };
    note_exit_status(st, &prog_b, status);
}

/// Multiplex child stdout/stderr through the report pipes, mirroring the
/// C pselect() loop: single shared printflag, first-byte headers, zero
/// timeout drain after child exit.
fn report_wait(child: &mut Child, prog: &[u8], out_r: OwnedFd, err_r: OwnedFd) -> ExitStatus {
    let mut outs = Some(out_r);
    let mut errs = Some(err_r);
    let mut buf = [0u8; 4096];
    let mut waited = false;
    let mut saved: Option<ExitStatus> = None;
    let mut printflag = false;
    let zero = Timespec::default();

    loop {
        if outs.is_none() && errs.is_none() {
            break;
        }
        if !waited {
            match child.try_wait() {
                Ok(Some(s)) => {
                    saved = Some(s);
                    waited = true;
                }
                Ok(None) => {}
                Err(e) => waitpid_err(&e),
            }
        }
        // Poll whichever read ends remain open.
        let (mut ready_out, mut ready_err) = (false, false);
        {
            let mut kinds: Vec<bool> = Vec::with_capacity(2);
            let mut slots: Vec<PollFd<'_>> = Vec::with_capacity(2);
            if let Some(f) = outs.as_ref() {
                kinds.push(true);
                slots.push(PollFd::new(f, PollFlags::IN));
            }
            if let Some(f) = errs.as_ref() {
                kinds.push(false);
                slots.push(PollFd::new(f, PollFlags::IN));
            }
            let timeout = if waited { Some(&zero) } else { None };
            match rustix::event::poll(&mut slots, timeout) {
                Err(e) if e == Errno::INTR => continue,
                Err(e) => {
                    let mut m = b"select: ".to_vec();
                    m.extend_from_slice(&strerror(e.raw_os_error()));
                    error_msg(&m);
                    xexit(1);
                }
                Ok(_) => {
                    for (k, p) in kinds.iter().zip(slots.iter()) {
                        if p.revents()
                            .intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR)
                        {
                            if *k {
                                ready_out = true;
                            } else {
                                ready_err = true;
                            }
                        }
                    }
                }
            }
        }
        if !ready_out && !ready_err {
            if waited {
                outs = None;
                errs = None;
            }
            continue;
        }
        for want_out in [true, false] {
            let ready = if want_out { ready_out } else { ready_err };
            if !ready {
                continue;
            }
            let fd = if want_out {
                outs.as_ref().unwrap().as_fd()
            } else {
                errs.as_ref().unwrap().as_fd()
            };
            match rustix::io::read(fd, &mut buf) {
                Ok(0) => {
                    if want_out {
                        outs = None;
                    } else {
                        errs = None;
                    }
                }
                Ok(n) => {
                    if !printflag {
                        let mut h = prog.to_vec();
                        h.extend_from_slice(b":\n");
                        if want_out {
                            out_bytes(&h);
                        } else {
                            err_bytes(&h);
                        }
                        printflag = true;
                    }
                    if want_out {
                        out_bytes(&buf[..n]);
                    } else {
                        let se = io::stderr();
                        raw_write_once(se.as_fd(), &buf[..n]);
                    }
                }
                Err(e) => {
                    if want_out {
                        outs = None;
                        let mut m = b"failed to read from stdout pipe: ".to_vec();
                        m.extend_from_slice(&strerror(e.raw_os_error()));
                        error_msg(&m);
                    } else {
                        errs = None;
                        let mut m = b"failed to read from error pipe: ".to_vec();
                        m.extend_from_slice(&strerror(e.raw_os_error()));
                        error_msg(&m);
                    }
                }
            }
        }
    }

    if !waited {
        match child.wait() {
            Ok(s) => saved = Some(s),
            Err(e) => waitpid_err(&e),
        }
    }
    saved.unwrap()
}

// ---------------------------------------------------------------------------
// run_parts(): scandir + alphasort + per-component dispatch.
// ---------------------------------------------------------------------------

fn run_parts(dir: &OsStr, st: &mut State, pats: &Patterns) {
    let dir_b = dir.as_bytes();

    // scandir(2) == opendir + readdir; rustix::fs::Dir wraps getdents so the
    // iteration order (including "." and "..") matches the C library exactly.
    let dfd = match rustix::fs::open(
        Path::new(dir),
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Err(e) => {
            let mut m = b"failed to open directory ".to_vec();
            m.extend_from_slice(dir_b);
            m.extend_from_slice(b": ");
            m.extend_from_slice(&strerror(e.raw_os_error()));
            exit_err(&m);
        }
        Ok(f) => f,
    };
    let mut dirp = match Dir::new(dfd) {
        Ok(d) => d,
        Err(e) => {
            let mut m = b"failed to open directory ".to_vec();
            m.extend_from_slice(dir_b);
            m.extend_from_slice(b": ");
            m.extend_from_slice(&strerror(e.raw_os_error()));
            exit_err(&m);
        }
    };
    let mut names: Vec<Vec<u8>> = Vec::new();
    while let Some(Ok(ent)) = dirp.read() {
        names.push(ent.file_name().to_bytes().to_vec());
    }

    // valid_name filter runs during scandir (readdir order → --debug order).
    let mut valid: Vec<Vec<u8>> = Vec::new();
    for n in &names {
        if valid_name(n, st, pats) {
            valid.push(n.clone());
        }
    }
    // alphasort: strcoll in the C locale == unsigned byte order.
    valid.sort();

    if st.stdin_mode {
        copy_stdin(st);
    }

    let order: Vec<usize> = if st.reverse_mode {
        (0..valid.len()).rev().collect()
    } else {
        (0..valid.len()).collect()
    };

    for idx in order {
        let name = &valid[idx];
        let mut filename = dir_b.to_vec();
        filename.push(b'/');
        filename.extend_from_slice(name);

        let path = Path::new(OsStr::from_bytes(&filename));
        let md = match fs::metadata(path) {
            Ok(m) => m,
            Err(e) => {
                let mut m = b"failed to stat component ".to_vec();
                m.extend_from_slice(&filename);
                m.extend_from_slice(b": ");
                m.extend_from_slice(&strerror(errno_of(&e)));
                error_msg(&m);
                if st.exit_on_error_mode {
                    xexit(1);
                }
                continue;
            }
        };
        let ft = md.file_type();
        if ft.is_file() {
            if x_ok(&md) {
                if st.test_mode {
                    let mut m = filename.clone();
                    m.push(b'\n');
                    out_bytes(&m);
                } else if st.list_mode {
                    if r_ok(&md) {
                        let mut m = filename.clone();
                        m.push(b'\n');
                        out_bytes(&m);
                    }
                } else {
                    if st.verbose_mode {
                        let mut m = b"run-parts: executing ".to_vec();
                        m.extend_from_slice(&filename);
                        for a in &st.user_args {
                            m.push(b' ');
                            m.extend_from_slice(a.as_bytes());
                        }
                        m.push(b'\n');
                        err_bytes(&m);
                    }
                    let prog = OsStr::from_bytes(&filename).to_os_string();
                    run_part(&prog, st);
                    if st.exitstatus != 0 && st.exit_on_error_mode {
                        return;
                    }
                }
            } else if r_ok(&md) && st.list_mode {
                let mut m = filename.clone();
                m.push(b'\n');
                out_bytes(&m);
            }
            // S_ISLNK branch is unreachable: stat(2) follows symlinks.
        } else if !ft.is_dir() && !st.list_mode {
            // The C format string itself contains "run-parts: " plus a
            // trailing \n — error() adds its own prefix and newline,
            // producing the doubled prefix and blank line.
            let mut m = b"run-parts: component ".to_vec();
            m.extend_from_slice(&filename);
            m.extend_from_slice(b" is not an executable plain file\n");
            error_msg(&m);
            st.exitstatus = 1;
        }
    }
}

// ---------------------------------------------------------------------------
// version() / usage() / main()
// ---------------------------------------------------------------------------

fn version() -> ! {
    out_bytes(
        concat!(
            "Debian run-parts program, version 5.17\n",
            "Copyright (C) 1994 Ian Jackson, Copyright (C) 1996 Jeff Noxon.\n",
            "Copyright (C) 1996,1997,1998,1999 Guy Maor\n",
            "Copyright (C) 2002-2020 Clint Adams\n",
            "This is free software; see the GNU General Public License version 2\n",
            "or later for copying conditions.  There is NO warranty.\n",
        )
        .as_bytes(),
    );
    xexit(0);
}

fn usage() -> ! {
    out_bytes(
        concat!(
            "Usage: run-parts [OPTION]... DIRECTORY\n",
            "      --test          print script names which would run, but don't run them.\n",
            "      --list          print names of all valid files (can not be used with\n",
            "                      --test)\n",
            "  -v, --verbose       print script names before running them.\n",
            "  -d, --debug         print script names while checking them.\n",
            "      --report        print script names if they produce output.\n",
            "      --reverse       reverse execution order of scripts.\n",
            "      --exit-on-error exit as soon as a script returns with a non-zero exit\n",
            "                      code.\n",
            "      --stdin         multiplex stdin to scripts being run, using temporary file\n",
            "      --lsbsysinit    validate filenames based on LSB sysinit specs.\n",
            "      --new-session   run each script in a separate process session\n",
            "      --regex=PATTERN validate filenames based on POSIX ERE pattern PATTERN.\n",
            "  -u, --umask=UMASK   sets umask to UMASK (octal), default is 022.\n",
            "  -a, --arg=ARGUMENT  pass ARGUMENT to scripts, use once for each argument.\n",
            "  -V, --version       output version information and exit.\n",
            "  -h, --help          display this help and exit.\n",
        )
        .as_bytes(),
    );
    xexit(0);
}

fn try_help() -> ! {
    err_bytes(b"Try `run-parts --help' for more information.\n");
    xexit(1);
}

// ---------------------------------------------------------------------------
// --new-session helper: setsid(2) then execv(2), emulating the C child's
// restore_signals()+setsid()+execv() path without unsafe pre_exec hooks.
// ---------------------------------------------------------------------------

/// Hidden argv tag marking a helper invocation; never advertised.
const SETSID_TAG: &str = "--_run-parts-setsid-v1";

fn setsid_helper_path() -> OsString {
    env::current_exe()
        .map(|p| p.into_os_string())
        .unwrap_or_else(|_| OsString::from("/proc/self/exe"))
}

/// Helper entry point: `run-parts <SETSID_TAG> <prog> [args...]`.
/// setsid() failure is ignored exactly like the C child; execv(2) failure
/// produces the same diagnostic the C child emits before exit(1).
fn setsid_helper(rest: &[OsString]) -> i32 {
    let _ = rustix::process::setsid();
    let prog = &rest[0];
    let mut cmd = Command::new(prog);
    cmd.args(&rest[1..]);
    let e = cmd.exec();
    let mut m = b"run-parts: failed to exec ".to_vec();
    m.extend_from_slice(prog.as_os_str().as_bytes());
    m.extend_from_slice(b": ");
    m.extend_from_slice(&strerror(errno_of(&e)));
    m.push(b'\n');
    err_bytes(&m);
    flush_stdout();
    1
}

/// Entry point mirroring main(): returns the process exit status.
pub fn run(argv0: &OsStr, args: &[OsString]) -> i32 {
    // Internal helper path — checked before getopt so the tag can never be
    // mistaken for a user option.
    if args.first().map(|a| a.as_os_str().as_bytes()) == Some(SETSID_TAG.as_bytes())
        && args.len() >= 2
    {
        return setsid_helper(&args[1..]);
    }

    // umask(022) happens before option processing.
    rustix::process::umask(Mode::from(0o22));

    let mut st = State::default();
    let mut operands: Vec<OsString> = Vec::new();
    let mut g = Getopt::new(argv0.to_os_string(), args);

    while let Some(ev) = g.next() {
        match ev {
            Got::Short(c) => match c {
                b'h' => usage(),
                b'V' => version(),
                b'v' => st.verbose_mode = true,
                b'd' => st.debug_mode = true,
                _ => unreachable!(),
            },
            Got::ShortArg(c, arg) => match c {
                b'u' => set_umask(&arg),
                b'a' => st.user_args.push(arg),
                _ => unreachable!(),
            },
            Got::Flag(idx) => match idx {
                0 => st.test_mode = true,
                1 => st.list_mode = true,
                4 => st.report_mode = true,
                5 => st.reverse_mode = true,
                10 => st.regex_mode = 100,
                12 => st.stdin_mode = true,
                13 => st.exit_on_error_mode = true,
                14 => st.new_session_mode = true,
                _ => unreachable!(),
            },
            Got::Regex(arg) => {
                st.regex_mode = 1;
                st.custom_ere = Some(arg);
            }
            Got::Operand(a) => operands.push(a),
            Got::OptErr => try_help(),
        }
    }

    // We require exactly one argument: the directory name.
    if operands.len() != 1 {
        error_msg(b"missing operand");
        try_help();
    }
    if st.list_mode && st.test_mode {
        error_msg(b"--list and --test can not be used together");
        try_help();
    }

    let pats = regex_compile_pattern(&st);
    run_parts(&operands[0], &mut st, &pats);
    flush_stdout();
    st.exitstatus
}
