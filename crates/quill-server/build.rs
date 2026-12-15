//! Checks every program file of the repository's `programs/` directory at
//! compile time. A file that breaks a rule, for example an account on a
//! `paired_ledgers` ledger with no `offset`, an offset naming an account that is
//! not cash, a typo in a key, or two files claiming one program, fails
//! `cargo build` with the file and the reason, instead of failing the server at
//! startup.
//!
//! It runs the same code the server runs when it starts, `quill_programs`, so
//! the two cannot disagree. It cannot see what needs the database, such as a
//! clash with an account that already exists, and it cannot see a directory
//! that `QUILL_PROGRAMS_DIR` points to elsewhere: the server still checks
//! those when it applies the files.

use std::{path::Path, process::ExitCode};

fn main() -> ExitCode {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../programs");
    // A directory is watched as a whole, so adding, editing or removing a file
    // runs this again. The rules themselves are in `quill_programs`, a build
    // dependency, so a change to them reruns it too.
    println!("cargo::rerun-if-changed={}", dir.display());
    println!("cargo::rerun-if-changed=build.rs");

    if !dir.is_dir() {
        // A source tree without `programs/` (a packaged crate, say) has
        // nothing to check.
        println!(
            "cargo::warning=no programs directory at {}; program files were not checked",
            dir.display()
        );
        return ExitCode::SUCCESS;
    }
    match quill_programs::load_dir(&dir) {
        // Silent on success: cargo repeats a build script's warnings on every build.
        Ok(_) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!(
                "error: a program file in {} is invalid\n\n{e:#}",
                dir.display()
            );
            ExitCode::FAILURE
        }
    }
}
