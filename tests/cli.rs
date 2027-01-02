#![cfg(unix)]

use rusqlite::Connection;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::process::Command;
use std::{env, fs};

struct TestDirectory(PathBuf);

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// Cross-compiled test binaries run under an emulator configured through
// `CARGO_TARGET_<TRIPLE>_RUNNER`. Cargo only applies it to the test binary,
// so spawn the mcfly binary through the same runner when one is set.
//
// The returned command has a cleared environment, except for `PATH` and
// `QEMU_*` variables (such as `QEMU_LD_PREFIX`) that the runner needs.
fn mcfly_command() -> Command {
    let bin = env!("CARGO_BIN_EXE_mcfly");
    // `vars_os` rather than `vars`: the latter panics on any non-UTF-8 entry,
    // such as an inherited `PWD` like the one this test exercises.
    let runner = env::vars_os().find_map(|(key, value)| {
        let key = key.to_str()?;
        let value = value.into_string().ok()?;
        (key.starts_with("CARGO_TARGET_") && key.ends_with("_RUNNER") && !value.trim().is_empty())
            .then_some(value)
    });
    let mut command = match runner {
        Some(runner) => {
            let mut parts = runner.split_whitespace();
            let mut command = Command::new(parts.next().unwrap());
            command.args(parts).arg(bin);
            command
        }
        None => Command::new(bin),
    };
    command.env_clear();
    for (key, value) in env::vars_os() {
        if key == "PATH" || key.to_string_lossy().starts_with("QEMU_") {
            command.env(key, value);
        }
    }
    command
}

#[test]
fn init_bash_with_empty_home() {
    let output = mcfly_command()
        .env("HOME", "")
        .args(["init", "bash"])
        .output()
        .unwrap();

    // The OS may still provide a home directory (e.g. via passwd on Linux).
    match output.status.code() {
        Some(0) => {
            assert_eq!(output.stdout, include_bytes!("../mcfly.bash"));
            assert!(output.stderr.is_empty());
        }
        Some(1) => {
            assert!(output.stdout.is_empty());
            assert_eq!(
                output.stderr,
                b"McFly error: Could not determine your home directory.\n"
            );
        }
        _ => panic!(
            "Unexpected init exit status {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ),
    }
}

#[test]
fn add_records_history_with_non_utf8_pwd() {
    let command = "echo hello";
    let root = env::temp_dir().join(format!("mcfly-add-{:016x}", rand::random::<u64>()));
    fs::create_dir(&root).unwrap();
    let root = TestDirectory(root);

    // Run from a real directory whose name is invalid UTF-8, so `PWD` matches
    // the working directory. Shells (including script-based cross runners)
    // reset `PWD` when it does not refer to the current directory.
    //
    // Some filesystems (e.g. APFS on macOS) reject such names with EILSEQ.
    // There, fall back to running from `root` with `PWD` pointing at the
    // nonexistent path; mcfly reads `PWD` without checking it exists.
    let pwd = root.0.join(OsStr::from_bytes(b"working-dir-\xff"));
    let cwd = match fs::create_dir(&pwd) {
        Ok(()) => pwd.clone(),
        Err(err) => {
            eprintln!(
                "cannot create non-UTF-8 directory ({err}); running from {root:?}",
                root = root.0
            );
            root.0.clone()
        }
    };
    let data_dir = root.0.join(".mcfly");
    fs::create_dir(&data_dir).unwrap();
    let history = root.0.join("bash_history");
    fs::write(&history, "").unwrap();

    let output = mcfly_command()
        .current_dir(&cwd)
        .env("HOME", &root.0)
        .env("PWD", pwd)
        .env("HISTFILE", &history)
        .env("MCFLY_HISTORY", &history)
        .env("MCFLY_SESSION_ID", "test")
        .args(["add", "--exit", "0", command])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let db = Connection::open(data_dir.join("history.db")).unwrap();
    let recorded_dir: String = db
        .query_row(
            "SELECT dir FROM commands WHERE cmd = ?1",
            [command],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        recorded_dir,
        root.0.join("working-dir-\u{fffd}").to_string_lossy()
    );
}

#[test]
fn move_only_updates_the_renamed_directory() {
    let root = env::temp_dir().join(format!("mcfly-move-{:016x}", rand::random::<u64>()));
    fs::create_dir(&root).unwrap();
    let root = TestDirectory(root);
    let data_dir = root.0.join(".mcfly");
    fs::create_dir(&data_dir).unwrap();
    let history = root.0.join("bash_history");
    fs::write(&history, "").unwrap();

    let run = |args: &[&str]| {
        let output = mcfly_command()
            .current_dir(&root.0)
            .env("HOME", &root.0)
            .env("PWD", &root.0)
            .env("HISTFILE", &history)
            .env("MCFLY_HISTORY", &history)
            .env("MCFLY_SESSION_ID", "test")
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };

    // The paths don't need to exist: `mcfly move` only updates the database.
    let cases = [
        ("/w/a_b%é", "/w/new"),
        ("/w/a_b%é/sub/dir", "/w/new/sub/dir"),
        // `_` and `%` are not wildcards.
        ("/w/axb%é/sub", "/w/axb%é/sub"),
        ("/w/a_bcdé/sub", "/w/a_bcdé/sub"),
        // Paths are case-sensitive.
        ("/w/A_b%é/sub", "/w/A_b%é/sub"),
        // A shared name prefix is not a parent directory.
        ("/w/a_b%éc/sub", "/w/a_b%éc/sub"),
    ];
    for (index, (dir, _)) in cases.iter().enumerate() {
        let command = format!("echo {index}");
        run(&["add", "--exit", "0", "-d", dir, "-o", dir, &command]);
    }

    run(&["move", "/w/a_b%é", "/w/new"]);

    let db = Connection::open(data_dir.join("history.db")).unwrap();
    for (index, (dir, expected)) in cases.iter().enumerate() {
        let recorded: (String, String) = db
            .query_row(
                "SELECT dir, old_dir FROM commands WHERE cmd = ?1",
                [format!("echo {index}")],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            recorded,
            (expected.to_string(), expected.to_string()),
            "for {dir}"
        );
    }
}
