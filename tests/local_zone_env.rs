//! The binary's displayed times follow TZ, and an unreadable TZ is reported
//! once on stderr instead of silently showing UTC.
//!
//! Runs the binary against a sandbox config under the crate's scratch/, so
//! nothing touches the real index, config or transcripts.
#![cfg(unix)]

use std::path::Path;
use std::process::{Command, Output, Stdio};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_claude-conversation-search");

fn sandbox() -> TempDir {
    let scratch = Path::new(env!("CARGO_MANIFEST_DIR")).join("scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    let dir = tempfile::Builder::new()
        .prefix("tz-env-")
        .tempdir_in(&scratch)
        .unwrap();
    let config = dir
        .path()
        .join("config/claude-conversation-search-mcp");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("config.yaml"),
        format!(
            "index:\n  cache_dir: {}\n  claude_dir: {}\n",
            dir.path()
                .join("index")
                .display(),
            dir.path()
                .join("claude")
                .display()
        ),
    )
    .unwrap();
    let projects = dir
        .path()
        .join("claude/projects/p");
    std::fs::create_dir_all(&projects).unwrap();
    for n in 1..=2 {
        std::fs::write(
            projects.join(format!("s{n}.jsonl")),
            format!(
                r#"{{"uuid":"u{n}","sessionId":"s{n}","type":"user","timestamp":"2026-07-01T03:30:00Z","message":{{"role":"user","content":"zebrafish"}}}}"#
            ) + "\n",
        )
        .unwrap();
    }
    dir
}

fn search(dir: &TempDir, tz: &str) -> Output {
    Command::new(BIN)
        .args(["search", "zebrafish"])
        .env(
            "XDG_CONFIG_HOME",
            dir.path()
                .join("config"),
        )
        .env("TZ", tz)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn tz_variable_sets_the_displayed_offset() {
    let dir = sandbox();
    let probe = search(&dir, "Asia/Kolkata");
    if !stdout(&probe).contains("+05:30")
        && !probe
            .stderr
            .is_empty()
    {
        eprintln!("skipped: system tzdata has no Asia/Kolkata");
        return;
    }
    for (tz, stamp) in [
        ("UTC", "2026-07-01 03:30 +00:00"),
        ("Asia/Kolkata", "2026-07-01 09:00 +05:30"),
        ("America/Montreal", "2026-06-30 23:30 -04:00"),
        ("EST5EDT,M3.2.0,M11.1.0", "2026-06-30 23:30 -04:00"),
    ] {
        let out = search(&dir, tz);
        assert!(
            stdout(&out).contains(stamp),
            "TZ={tz}: expected {stamp} in:\n{}",
            stdout(&out)
        );
    }
}

#[test]
fn unreadable_tz_is_reported_once_and_falls_back_to_utc() {
    let dir = sandbox();
    let out = search(&dir, "Not/AZone");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr
            .matches("cannot read the local timezone")
            .count(),
        1,
        "stderr: {stderr}"
    );
    assert!(stderr.contains("Not/AZone"), "stderr: {stderr}");
    assert!(stdout(&out).contains("2026-07-01 03:30 +00:00"));
}
