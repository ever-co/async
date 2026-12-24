//! `everasync`, `ever-async` and `async` are one program under three names.

use std::process::Command;

fn stdout(program: &str, args: &[&str]) -> String {
    let output = Command::new(program).args(args).output().unwrap();
    assert!(output.status.success(), "{program} {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn every_name_runs_the_same_program_and_help_shows_the_name_typed() {
    let version = stdout(env!("CARGO_BIN_EXE_everasync"), &["--version"]);
    for (name, program) in [
        ("everasync", env!("CARGO_BIN_EXE_everasync")),
        ("ever-async", env!("CARGO_BIN_EXE_ever-async")),
        ("async", env!("CARGO_BIN_EXE_async")),
    ] {
        assert_eq!(stdout(program, &["--version"]), version);
        let help = stdout(program, &["serve", "--help"]);
        // `async.exe serve` on Windows, `async serve` elsewhere.
        let usage = format!("Usage: {name}{} serve", std::env::consts::EXE_SUFFIX);
        assert!(help.contains(&usage), "{name}: {help}");
    }
}
