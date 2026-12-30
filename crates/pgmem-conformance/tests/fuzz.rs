//! `--fuzz` end to end: what a broken pgmem would look like fails the run, and pgmem doesn't.

use std::process::Command;

/// Runs `--fuzz` with these arguments: whether it passed, and what it printed.
fn fuzz(args: &str) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_pgmem-conformance")).arg("--fuzz").args(args.split(' ')).output().expect("run");
    (out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr))
}

#[test]
fn a_panic_fails_the_run() {
    let (passed, out) = fuzz("broken --case 0");
    assert!(!passed && out.contains("FAILED broken --seed 1 --case 0: panicked at"), "{out}");
}

#[test]
fn a_stack_overflow_fails_its_case_and_the_cases_after_it_run() {
    let (passed, out) = fuzz("broken --case 1");
    assert!(!passed && out.contains("--case 1: ended the process"), "{out}");
    let (passed, out) = fuzz("broken --case 3");
    assert!(passed && out.contains(" 0 failed"), "{out}");
}

/// Reads the memory from /proc.
#[test]
#[cfg(target_os = "linux")]
fn too_much_memory_fails_the_run() {
    let (passed, out) = fuzz("broken --case 2");
    assert!(!passed && out.contains("--case 2: took more than"), "{out}");
}

#[test]
fn pgmem_survives_the_seed_files_and_some_mutated_input() {
    let (passed, out) = fuzz("--cases 100");
    assert!(passed && out.contains(" 0 failed"), "{out}");
}
