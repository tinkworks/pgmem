//! The `pgmem` binary's command line.

use std::process::Command;

#[test]
fn version_prints_the_version_and_starts_nothing() {
    for flag in ["--version", "-V"] {
        let out = Command::new(env!("CARGO_BIN_EXE_pgmem")).arg(flag).output().expect("run pgmem");
        assert!(out.status.success(), "{flag}: {out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), format!("pgmem {}\n", env!("CARGO_PKG_VERSION")));
        assert!(out.stderr.is_empty(), "{flag}");
    }
}
