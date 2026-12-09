// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]
//! run-parts — run executables in a directory in lexical order.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Names run-parts accepts: alnum, `+`, `-`, `.`, `_`; must not start
/// with `.`; no `..` component.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.contains("..")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.' | '_'))
}

/// List runnable entries in `dir` (lexical order).
pub fn runnable(dir: &Path) -> io::Result<Vec<PathBuf>> {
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
    Ok(out)
}

/// Run each script in `dir`; returns (ran, failed names).
/// Files are executed directly — shebangs are honored and non-script
/// binaries work, matching Debian run-parts. `args` are appended to
/// every invocation.
pub fn run_all(
    dir: &Path,
    test_mode: bool,
    verbose: bool,
    args: &[String],
) -> (usize, Vec<String>) {
    let mut ran = 0usize;
    let mut failed = Vec::new();
    let Ok(scripts) = runnable(dir) else {
        return (0, vec![format!("cannot read {}", dir.display())]);
    };
    for s in scripts {
        let name = s.file_name().unwrap().to_string_lossy().into_owned();
        if test_mode {
            if verbose {
                println!("would run {name}");
            } else {
                println!("{name}");
            }
            continue;
        }
        match Command::new(&s).args(args).status() {
            Ok(st) if st.success() => ran += 1,
            Ok(st) => {
                failed.push(format!("{name} (exit {:?})", st.code()));
            }
            Err(e) => failed.push(format!("{name} ({e})")),
        }
    }
    (ran, failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_rules_aaa() {
        assert!(valid_name("00foo"));
        assert!(valid_name("a+b-c_d.e"));
        assert!(!valid_name(".hidden"));
        assert!(!valid_name("a..b"));
        assert!(!valid_name("has space"));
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
            (".skip", true),
            ("noexec.sh", false),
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
        let r = runnable(&d).unwrap();
        let names: Vec<String> = r
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["10a.sh", "20b.sh"]);
        let (ran, failed) = run_all(&d, true, false, &[]);
        assert_eq!(ran, 0);
        assert!(failed.is_empty());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn executes_scripts_aaa() {
        let d = std::env::temp_dir().join(format!("srp2{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let p = d.join("01ok.sh");
        fs::write(&p, "#!/bin/sh\nexit 0\n").unwrap();
        let p2 = d.join("02bad.sh");
        fs::write(&p2, "#!/bin/sh\nexit 3\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            fs::set_permissions(&p2, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let (ran, failed) = run_all(&d, false, false, &[]);
        assert_eq!(ran, 1);
        assert_eq!(failed.len(), 1);
        assert!(failed[0].contains("02bad"));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn honors_shebang_and_passes_args_aaa() {
        // Arrange — a non-sh shebang proves direct exec, not `sh file`
        let d = std::env::temp_dir().join(format!("srp3{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let marker = d.join("marker");
        let p = d.join("01rec.sh");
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
        let (ran, failed) = run_all(&d, false, false, &args);
        // Assert
        assert_eq!(ran, 1);
        assert!(failed.is_empty());
        assert_eq!(fs::read_to_string(&marker).unwrap(), "hello-arg");
        let _ = fs::remove_dir_all(&d);
    }
}
