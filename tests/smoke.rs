//! One pass through listing, search, view and find on a made-up Claude session.
//! It uses nothing Unix-specific, so CI also runs it on Windows, where the
//! rest of the suite does not compile yet.

mod common;

use std::fs;
use tempfile::TempDir;

const ID: &str = "abcd0000-1111-4222-8333-444444444444";

/// A command whose home, config and cache all live under `home`. Windows
/// finds the home directory through `USERPROFILE`; everywhere else it is `HOME`.
fn cmd(home: &std::path::Path) -> assert_cmd::Command {
    let mut cmd = common::command("chat-history");
    cmd.env_remove("HOME").env_remove("USERPROFILE");
    cmd.env(if cfg!(windows) { "USERPROFILE" } else { "HOME" }, home)
        .env("APPDATA", home.join("AppData"))
        .env("CHAT_HISTORY_NO_AUTO_INSTALL", "1")
        .current_dir(home);
    cmd
}

fn record(role: &str, n: u32, cwd: &str, text: &str) -> String {
    serde_json::json!({
        "type": role, "sessionId": ID, "cwd": cwd,
        "timestamp": format!("2026-11-01T10:00:0{n}Z"), "uuid": format!("u-{n}"),
        "message": {"role": role, "content": text}
    })
    .to_string()
        + "\n"
}

fn stdout(cmd: &mut assert_cmd::Command) -> String {
    let out = cmd.assert().success().get_output().stdout.clone();
    String::from_utf8(out).unwrap()
}

#[test]
fn lists_searches_and_views_a_session() {
    let tmp = TempDir::new().unwrap();
    // Not canonicalized: on Windows that yields a `\\?\` path no user would have.
    let home = tmp.path().to_path_buf();
    let work = home.join("work");
    let project = home.join(".claude").join("projects").join("-smoke-work");
    fs::create_dir_all(&work).unwrap();
    fs::create_dir_all(&project).unwrap();
    let cwd = work.to_str().unwrap();
    let transcript = project.join(format!("{ID}.jsonl"));
    fs::write(
        &transcript,
        record("user", 1, cwd, "how do I prune a kumquat tree")
            + &record("assistant", 2, cwd, "Cut the crossing branches in spring."),
    )
    .unwrap();

    let listing = stdout(cmd(&home).arg("-v"));
    assert!(listing.contains(ID), "listing: {listing}");
    assert!(listing.contains("kumquat"), "listing: {listing}");

    // The first search builds the index on disk; the second finds the
    // session already in it. The trace says which happened.
    for already_indexed in [0, 1] {
        let out = cmd(&home)
            .args(["search", "kumquat", "--json"])
            .env("CHAT_HISTORY_TRACE", "1")
            .assert()
            .success()
            .get_output()
            .clone();
        let trace = String::from_utf8(out.stderr).unwrap();
        assert!(trace.contains("chat-history cache=disk"), "trace: {trace}");
        assert!(
            trace.contains(&format!(" corpus=1 existing={already_indexed} ")),
            "trace: {trace}"
        );
        let found: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let hits = found["results"].as_array().unwrap();
        assert_eq!(hits.len(), 1, "{found}");
        assert_eq!(hits[0]["session_id"], ID);
        assert_eq!(hits[0]["source"], "claude");
    }
    assert!(home.join(".chat-history").join("cache").is_dir());

    let view = stdout(cmd(&home).args(["view", &ID[..8], "--plain"]));
    assert!(
        view.contains("how do I prune a kumquat tree"),
        "view: {view}"
    );
    assert!(view.contains("Cut the crossing branches"), "view: {view}");

    let path = stdout(cmd(&home).args(["find", ID]));
    assert_eq!(
        fs::canonicalize(path.trim()).unwrap(),
        fs::canonicalize(&transcript).unwrap()
    );
}
