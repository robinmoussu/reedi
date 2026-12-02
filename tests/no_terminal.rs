//! `reedi` run without a terminal.

use std::process::Stdio;

use reedi::test_git::Git;
use reedi::test_git::isolated_command;

/// The exit code of `reedi` when it fails.
const FAILURE_EXIT_CODE: i32 = 1;

/// `setsid` starts `reedi` in a new session, which has no controlling terminal.
#[test]
fn without_a_terminal_is_an_error() {
    // An unpushed commit, so that `reedi` has something to display.
    let git = Git::with_upstream();
    git.commit_all(b"Topic");
    let output = isolated_command("setsid", git.path())
        .arg("--wait")
        .arg(env!("CARGO_BIN_EXE_reedi"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(FAILURE_EXIT_CODE));
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        "reedi: no terminal available\n"
    );
}
