mod common;

use assert_cmd::Command;
use predicates::prelude::*;
use std::fs;
use tempfile::TempDir;

/// Writes an executable script from a child process. A file this test process
/// held open for writing could be inherited by a sibling test's fork, and
/// executing it while that child still held it would fail with ETXTBSY.
#[cfg(unix)]
fn write_executable(path: &std::path::Path, script: &str) {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut child = Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success());
}

fn isolated_cmd() -> (Command, TempDir) {
    let tmp = TempDir::new().unwrap();
    let mut cmd = common::command("chat-history");
    cmd.env("CLAUDE_CONFIG_DIR", tmp.path());
    cmd.env_remove("GROK_HOME").env("HOME", tmp.path());
    cmd.env_remove("CODEX_HOME");
    (cmd, tmp)
}

#[cfg(unix)]
#[test]
fn repeat_claude_resume_keeps_local_turns_and_stops_on_copy_failure() {
    let (mut cmd, tmp) = isolated_cmd();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let id = "abcd0000-1111-2222-3333-666666666666";
    let project = root.join("projects/-gone");
    let child = format!("{id}/subagents/agent-a1.jsonl");
    fs::create_dir_all(project.join(id).join("subagents")).unwrap();
    let file = format!("{id}.jsonl");
    let line = claude_record(
        id,
        root.join("gone").to_str().unwrap(),
        "2026-11-01T10:00:00Z",
        "start",
    );
    fs::write(project.join(&file), &line).unwrap();
    fs::write(project.join(&child), "child").unwrap();
    let work = root.join("work");
    fs::create_dir(&work).unwrap();
    let local = root
        .join("projects")
        .join(chat_history::session::encode_path_for_claude(&work));
    write_executable(&root.join("claude"), "#!/bin/sh\necho launch >> launches\n");
    cmd.args(["resume", id])
        .env("PATH", &root)
        .current_dir(&work);
    fs::create_dir_all(local.join(id)).unwrap();
    cmd.assert()
        .failure()
        .stderr(predicate::str::contains("Cannot resume"))
        .stderr(predicate::str::contains("companion path"))
        .stderr(predicate::str::contains("already exists"));
    assert!(!work.join("launches").exists());
    fs::remove_dir(local.join(id)).unwrap();
    let broken = project.join(id).join("broken");
    std::os::unix::fs::symlink(project.join("missing"), &broken).unwrap();
    cmd.assert()
        .failure()
        .stderr(predicate::str::contains("cannot copy companion"));
    assert!(!work.join("launches").exists());
    assert_eq!(fs::read_dir(&local).unwrap().count(), 0);
    fs::remove_file(broken).unwrap();
    let dangling = local.join(&file);
    std::os::unix::fs::symlink(local.join("absent"), &dangling).unwrap();
    cmd.assert().failure();
    assert!(!local.join(id).exists());
    fs::remove_file(dangling).unwrap();
    cmd.assert().success();
    let continued = format!("{line}\n{line}\n");
    fs::write(local.join(&file), &continued).unwrap();
    cmd.assert().success();
    assert_eq!(fs::read_to_string(local.join(file)).unwrap(), continued);
    assert_eq!(fs::read_to_string(local.join(child)).unwrap(), "child");
    assert_eq!(
        fs::read_to_string(work.join("launches")).unwrap(),
        "launch\nlaunch\n"
    );
}

#[test]
fn help_output() {
    let (mut cmd, _tmp) = isolated_cmd();
    cmd.arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("Search Claude Code"));
}

#[test]
fn no_sessions_shows_empty() {
    let (mut cmd, _tmp) = isolated_cmd();
    cmd.assert()
        .success()
        .stdout(predicate::str::contains("No sessions found"));
}

#[test]
fn summarize_empty() {
    let (mut cmd, _tmp) = isolated_cmd();
    cmd.arg("-s")
        .assert()
        .success()
        .stdout(predicate::str::contains("No sessions found"));
}

#[test]
fn search_no_results() {
    let (mut cmd, _tmp) = isolated_cmd();
    cmd.args(["search", "nonexistent_query_xyz"])
        .assert()
        .success();
}

#[test]
fn search_json_empty() {
    let (mut cmd, _tmp) = isolated_cmd();
    cmd.args(["search", "nonexistent", "--json"])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"count\""));
}

#[test]
fn inspect_missing_session() {
    let (mut cmd, _tmp) = isolated_cmd();
    cmd.args(["inspect", "nonexistent-session-id"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("Session not found"));
}

#[test]
fn view_rejects_an_id_with_last() {
    for args in [
        ["view", "deadbeef", "--last"],
        ["view", "--last", "deadbeef"],
    ] {
        let (mut cmd, _tmp) = isolated_cmd();
        cmd.args(args)
            .assert()
            .code(2)
            .stdout("")
            .stderr(predicate::str::contains("--last"));
    }
}

#[test]
fn a_claude_session_copied_by_resume_still_resolves_by_id() {
    let (mut cmd, tmp) = isolated_cmd();
    let id = "abcd0000-1111-2222-3333-666666666666";
    let record = serde_json::json!({
        "type": "user", "sessionId": id, "cwd": "/work/demo",
        "timestamp": "2026-11-01T10:00:00Z", "uuid": "u1",
        "message": {"role": "user", "content": "copied session"}
    })
    .to_string();
    // `resume` from another folder copies the transcript under the same id.
    for dir in ["projects/-work-demo", "projects/-elsewhere"] {
        let dir = tmp.path().join(dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(format!("{id}.jsonl")), &record).unwrap();
    }
    cmd.args(["view", id])
        .env("NO_COLOR", "1")
        .assert()
        .success()
        .stdout(predicate::str::contains("copied session"));
}

#[test]
fn a_claude_session_copied_by_resume_resolves_to_the_current_workspace_copy() {
    let tmp = TempDir::new().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let id = "abcd0000-1111-2222-3333-777777777777";
    // Both copies keep the folder the session was opened in; only the
    // project folder they are stored under tells them apart.
    let record = serde_json::json!({
        "type": "user", "sessionId": id, "cwd": root.join("a"),
        "timestamp": "2026-11-01T10:00:00Z", "uuid": "u1",
        "message": {"role": "user", "content": "copied session"}
    })
    .to_string();
    let slug = |p: &std::path::Path| -> String {
        p.to_string_lossy()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect()
    };
    let mut copies = Vec::new();
    for (name, age) in [("a", 3600), ("b", 0)] {
        let workspace = root.join(name);
        fs::create_dir_all(&workspace).unwrap();
        let dir = tmp.path().join("projects").join(slug(&workspace));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join(format!("{id}.jsonl"));
        let turn = record.replace("copied session", &format!("reply in {name}"));
        fs::write(&file, turn).unwrap();
        // `b`'s copy is the newer one.
        let when = std::time::SystemTime::now() - std::time::Duration::from_secs(age);
        fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(when)
            .unwrap();
        copies.push((workspace, file));
    }
    for (workspace, file) in &copies {
        let view = common::command("chat-history")
            .args(["view", &id[..8], "--around", "0", "--json"])
            .current_dir(workspace)
            .env("CLAUDE_CONFIG_DIR", tmp.path())
            .env("HOME", tmp.path())
            .assert()
            .success();
        let json: serde_json::Value = serde_json::from_slice(&view.get_output().stdout).unwrap();
        let name = workspace.file_name().unwrap().to_str().unwrap();
        assert_eq!(json["messages"][0]["content"], format!("reply in {name}"));
        let warning = String::from_utf8_lossy(&view.get_output().stderr);
        assert!(
            warning.contains("stored in 2") && warning.contains("may differ"),
            "{warning}"
        );
        let chosen = warning
            .lines()
            .find(|line| line.contains("Using "))
            .unwrap();
        assert!(chosen.contains(&slug(workspace)), "{warning}");

        let out = common::command("chat-history")
            .args(["find", id])
            .current_dir(workspace)
            .env("PWD", workspace)
            .env("CLAUDE_CONFIG_DIR", tmp.path())
            .env_remove("GROK_HOME")
            .env("HOME", tmp.path())
            .env_remove("CODEX_HOME")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8(out.stdout).unwrap();
        assert_eq!(
            fs::canonicalize(stdout.trim()).unwrap(),
            fs::canonicalize(file).unwrap(),
            "find from {}",
            workspace.display()
        );
    }
}

#[test]
fn view_missing_session() {
    let (mut cmd, _tmp) = isolated_cmd();
    cmd.args(["view", "nonexistent-session-id"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("Session not found"));
}

#[test]
fn find_missing_session() {
    let (mut cmd, _tmp) = isolated_cmd();
    cmd.args(["find", "nonexistent-session-id"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("Session not found"));
}

#[test]
fn resume_placeholder_id_points_at_ide_ui() {
    let (mut cmd, _tmp) = isolated_cmd();
    cmd.args(["resume", "00000000"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("Session not found"));
}

#[test]
fn install_skill_creates_files() {
    let tmp = TempDir::new().unwrap();
    common::command("chat-history")
        .arg("install-skill")
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env_remove("USERPROFILE")
        .env_remove("CODEX_HOME")
        .assert()
        .success()
        .stdout(predicate::str::contains("installed"));
    for root in [".claude/skills", ".agents/skills"] {
        assert!(tmp.path().join(root).join("history/SKILL.md").exists());
        assert!(
            tmp.path()
                .join(root)
                .join("history/.chat-history-managed")
                .exists()
        );
    }
}

#[test]
fn ensure_skills_runs_on_normal_invocation() {
    let tmp = TempDir::new().unwrap();
    common::command("chat-history")
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env_remove("USERPROFILE")
        .env_remove("CODEX_HOME")
        .assert()
        .success();
    assert!(tmp.path().join(".claude/skills/history/SKILL.md").exists());
    assert!(
        tmp.path()
            .join(".claude/skills/history/.chat-history-managed")
            .exists()
    );
}

#[test]
fn ensure_skills_preserves_user_edits() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join(".claude/skills/chat-history");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("SKILL.md"), "user customized skill").unwrap();
    fs::write(dir.join(".chat-history-managed"), "deadbeefdeadbeef").unwrap();

    common::command("chat-history")
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env_remove("USERPROFILE")
        .env_remove("CODEX_HOME")
        .assert()
        .success();

    assert_eq!(
        fs::read_to_string(dir.join("SKILL.md")).unwrap(),
        "user customized skill"
    );
}

#[test]
fn install_skill_adopts_legacy_without_sidecar() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join(".claude/skills/chat-history");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("SKILL.md"),
        "legacy 0.2.x skill without sidecar: cargo install chat-history",
    )
    .unwrap();

    common::command("chat-history")
        .arg("install-skill")
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env_remove("USERPROFILE")
        .env_remove("CODEX_HOME")
        .assert()
        .success()
        .stdout(predicate::str::contains("refreshed"));

    let content = fs::read_to_string(dir.join("SKILL.md")).unwrap();
    assert_ne!(
        content,
        "legacy 0.2.x skill without sidecar: cargo install chat-history"
    );
    assert!(content.contains("chat-history"));
    assert!(dir.join(".chat-history-managed").exists());
}

#[test]
fn install_skill_hints_on_user_edited() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join(".claude/skills/chat-history");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("SKILL.md"), "user customized skill").unwrap();
    fs::write(dir.join(".chat-history-managed"), "deadbeefdeadbeef").unwrap();

    common::command("chat-history")
        .arg("install-skill")
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env_remove("USERPROFILE")
        .env_remove("CODEX_HOME")
        .assert()
        .success()
        .stdout(predicate::str::contains("user-edited"))
        .stdout(predicate::str::contains("--force"));

    assert_eq!(
        fs::read_to_string(dir.join("SKILL.md")).unwrap(),
        "user customized skill"
    );
}

#[test]
fn install_skill_force_overwrites_user_edits() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join(".claude/skills/chat-history");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("SKILL.md"), "user customized skill").unwrap();

    common::command("chat-history")
        .args(["install-skill", "--force"])
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env_remove("USERPROFILE")
        .env_remove("CODEX_HOME")
        .assert()
        .success();

    let content = fs::read_to_string(dir.join("SKILL.md")).unwrap();
    assert_ne!(content, "user customized skill");
    assert!(content.contains("chat-history"));
    assert!(dir.join(".chat-history-managed").exists());
}

#[test]
fn skill_targets_honor_userprofile_without_home() {
    let tmp = TempDir::new().unwrap();
    common::command("chat-history")
        .arg("install-skill")
        .env_remove("GROK_HOME")
        .env_remove("HOME")
        .env("USERPROFILE", tmp.path())
        .env_remove("CODEX_HOME")
        .assert()
        .success()
        .stdout(predicate::str::contains("installed"));
    assert!(tmp.path().join(".claude/skills/history/SKILL.md").exists());
}

#[test]
fn list_shows_short_ids_by_default() {
    let tmp = TempDir::new().unwrap();
    setup_fixture(&tmp);
    common::command("chat-history")
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("aaaaaaaa"))
        .stdout(predicate::str::contains("11111111"))
        .stdout(predicate::str::contains("aaaaaaaa-bbbb").not());
}

#[test]
fn summarized_shows_short_ids() {
    let tmp = TempDir::new().unwrap();
    setup_fixture(&tmp);
    common::command("chat-history")
        .arg("-s")
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("aaaaaaaa"))
        .stdout(predicate::str::contains("11111111"));
}

#[test]
fn list_title_is_single_line_without_preamble() {
    let tmp = TempDir::new().unwrap();
    let project_dir = tmp.path().join("projects").join("-Users-test-noisy");
    fs::create_dir_all(&project_dir).unwrap();
    let index = serde_json::json!({
        "entries": [{
            "sessionId": "99999999-8888-7777-6666-555555555555",
            "summary": "",
            "firstPrompt": "<manually_attached_skills>\nThe user has manually attached the following skills to their message.\n</manually_attached_skills>\nfix the flaky\n\ntest suite",
            "created": "2025-04-01T10:00:00Z",
            "modified": "2025-04-01T11:00:00Z",
            "messageCount": 2,
            "gitBranch": "",
            "projectPath": "/Users/test/noisy",
            "fullPath": "",
            "isSidechain": false
        }]
    });
    fs::write(
        project_dir.join("sessions-index.json"),
        serde_json::to_string(&index).unwrap(),
    )
    .unwrap();

    common::command("chat-history")
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("fix the flaky test suite"))
        .stdout(predicate::str::contains("/Users/test/noisy"))
        .stdout(predicate::str::contains("manually_attached_skills").not());
}

#[test]
fn invalid_source_fails_with_usage_error() {
    let (mut cmd, _tmp) = isolated_cmd();
    cmd.args(["--source", "nope"])
        .assert()
        .failure()
        .code(2)
        .stderr(predicate::str::contains("possible values"))
        .stderr(predicate::str::contains("claude"))
        .stderr(predicate::str::contains("cursor-ide"));
}

#[test]
fn invalid_scope_fails_with_usage_error() {
    let (mut cmd, _tmp) = isolated_cmd();
    cmd.args(["search", "q", "--scope", "eror"])
        .assert()
        .failure()
        .code(2)
        .stderr(predicate::str::contains("possible values"));
}

#[test]
fn invalid_date_exits_with_usage_code() {
    let (mut cmd, _tmp) = isolated_cmd();
    cmd.args(["--from", "notadate"])
        .assert()
        .failure()
        .code(2)
        .stderr(predicate::str::contains("Invalid date"));
}

#[test]
fn completions_generate_for_bash() {
    let (mut cmd, _tmp) = isolated_cmd();
    cmd.args(["completions", "bash"])
        .assert()
        .success()
        .stdout(predicate::str::contains("chat-history"));
}

#[test]
fn completions_use_invoked_binary_name() {
    let tmp = TempDir::new().unwrap();
    common::command("ch")
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env_remove("CODEX_HOME")
        .args(["completions", "bash"])
        .assert()
        .success()
        .stdout(predicate::str::contains("complete -F _ch "))
        .stdout(predicate::str::contains("chat-history").not());
}

#[test]
fn missing_session_id_is_usage_error() {
    for subcmd in ["inspect", "view"] {
        let (mut cmd, _tmp) = isolated_cmd();
        cmd.arg(subcmd)
            .assert()
            .failure()
            .code(2)
            .stderr(predicate::str::contains("--last"));
    }
}

#[test]
fn help_shows_examples_and_subcommand_about() {
    common::command("chat-history")
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("EXAMPLES:"))
        .stdout(predicate::str::contains("EXIT CODES:"));
    common::command("chat-history")
        .args(["search", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "BM25 searches transcripts by default",
        ));
}

#[test]
fn local_flag_is_accepted_after_subcommands() {
    let tmp = TempDir::new().unwrap();
    setup_fixture(&tmp);
    common::command("chat-history")
        .args(["search", "nomatchquery", "-L"])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .assert()
        .success()
        .stderr(predicate::str::contains("unexpected argument").not());
}

#[test]
fn empty_codex_home_is_treated_as_unset() {
    let tmp = TempDir::new().unwrap();
    let cwd = TempDir::new().unwrap();
    common::command("chat-history")
        .arg("install-skill")
        .current_dir(cwd.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env_remove("USERPROFILE")
        .env("CODEX_HOME", "")
        .assert()
        .success();
    // Codex reads ~/.agents/skills; an empty CODEX_HOME never makes a
    // cwd-relative skills/ directory.
    assert!(tmp.path().join(".agents/skills/history/SKILL.md").exists());
    assert!(!cwd.path().join("skills").exists());
}

#[test]
fn ambiguous_short_id_lists_candidates_and_fails() {
    let tmp = TempDir::new().unwrap();
    let project_dir = tmp.path().join("projects").join("-Users-test-ambig");
    fs::create_dir_all(&project_dir).unwrap();
    let index = serde_json::json!({
        "entries": [{
            "sessionId": "abcd1234-0000-0000-0000-000000000001",
            "summary": "first candidate",
            "firstPrompt": "one",
            "created": "2025-05-01T10:00:00Z",
            "modified": "2025-05-01T11:00:00Z",
            "messageCount": 2,
            "gitBranch": "",
            "projectPath": "/Users/test/ambig",
            "fullPath": "",
            "isSidechain": false
        }, {
            "sessionId": "abcd1234-0000-0000-0000-000000000002",
            "summary": "second candidate",
            "firstPrompt": "two",
            "created": "2025-05-02T10:00:00Z",
            "modified": "2025-05-02T11:00:00Z",
            "messageCount": 2,
            "gitBranch": "",
            "projectPath": "/Users/test/ambig",
            "fullPath": "",
            "isSidechain": false
        }]
    });
    fs::write(
        project_dir.join("sessions-index.json"),
        serde_json::to_string(&index).unwrap(),
    )
    .unwrap();

    common::command("chat-history")
        .args(["find", "abcd1234"])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .assert()
        .failure()
        .code(2)
        .stderr(predicate::str::contains("ambiguous"))
        .stderr(predicate::str::contains(
            "abcd1234-0000-0000-0000-000000000001",
        ))
        .stderr(predicate::str::contains(
            "abcd1234-0000-0000-0000-000000000002",
        ));

    // A longer, unique prefix still resolves.
    common::command("chat-history")
        .args(["find", "abcd1234-0000-0000-0000-000000000001"])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .assert()
        .success();
}

fn setup_fixture(tmp: &TempDir) {
    let project_dir = tmp.path().join("projects").join("-Users-test-project");
    fs::create_dir_all(&project_dir).unwrap();

    // Write a sessions-index.json
    let index = serde_json::json!({
        "entries": [{
            "sessionId": "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
            "summary": "fixture test session",
            "firstPrompt": "help me fix the build",
            "created": "2025-01-15T10:00:00Z",
            "modified": "2025-01-15T11:00:00Z",
            "messageCount": 4,
            "gitBranch": "feature-tests",
            "projectPath": "/Users/test/project",
            "fullPath": "",
            "isSidechain": false
        }, {
            "sessionId": "11111111-2222-3333-4444-555555555555",
            "summary": "docker deployment pipeline",
            "firstPrompt": "configure docker compose",
            "created": "2025-02-20T08:00:00Z",
            "modified": "2025-02-20T09:00:00Z",
            "messageCount": 8,
            "gitBranch": "main",
            "projectPath": "/Users/test/project",
            "fullPath": "",
            "isSidechain": false
        }]
    });
    fs::write(
        project_dir.join("sessions-index.json"),
        serde_json::to_string(&index).unwrap(),
    )
    .unwrap();
}

// A modern Claude session: JSONL transcript only, no sessions-index.json.
// Summary/branch must come from the ai-title and gitBranch records.
fn setup_claude_jsonl_only_fixture(tmp: &TempDir) {
    let project_dir = tmp.path().join("projects").join("-Users-test-webapp");
    fs::create_dir_all(&project_dir).unwrap();
    let session_id = "dddddddd-eeee-ffff-0000-111111111111";
    let lines = [
        serde_json::json!({"type":"user","cwd":"/Users/test/webapp","gitBranch":"feat-login","message":{"role":"user","content":"wire up login form validation"},"timestamp":"2025-03-01T10:00:00Z","uuid":"u1"}),
        serde_json::json!({"type":"assistant","message":{"role":"assistant","content":"Added validation to the login form."},"timestamp":"2025-03-01T10:01:00Z","uuid":"u2"}),
        serde_json::json!({"type":"ai-title","aiTitle":"Login form validation","sessionId":session_id}),
    ];
    fs::write(
        project_dir.join(format!("{session_id}.jsonl")),
        lines
            .into_iter()
            .map(|v| serde_json::to_string(&v).unwrap())
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
}

#[test]
fn claude_jsonl_only_session_lists_ai_title_and_branch() {
    let tmp = TempDir::new().unwrap();
    setup_claude_jsonl_only_fixture(&tmp);
    common::command("chat-history")
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env("NO_COLOR", "1")
        .assert()
        .success()
        .stdout(predicate::str::contains("Login form validation"))
        .stdout(predicate::str::contains("BRANCH: feat-login"));
}

#[test]
fn list_shows_fixture_sessions() {
    let tmp = TempDir::new().unwrap();
    setup_fixture(&tmp);
    common::command("chat-history")
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("fixture test session"))
        .stdout(predicate::str::contains("docker deployment pipeline"))
        .stdout(predicate::str::contains("2 sessions"));
}

#[test]
fn list_verbose_shows_ids() {
    let tmp = TempDir::new().unwrap();
    setup_fixture(&tmp);
    common::command("chat-history")
        .arg("-v")
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
        ));
}

#[test]
fn list_summarize_groups_by_day() {
    let tmp = TempDir::new().unwrap();
    setup_fixture(&tmp);
    common::command("chat-history")
        .arg("-s")
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("2 sessions across 2 days"));
}

#[test]
fn search_finds_session_by_title() {
    let tmp = TempDir::new().unwrap();
    setup_fixture(&tmp);
    common::command("chat-history")
        .args(["search", "docker"])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("docker deployment pipeline"))
        .stdout(predicate::str::contains("DIR:"));
}

#[test]
fn search_json_format() {
    let tmp = TempDir::new().unwrap();
    setup_fixture(&tmp);
    let output = common::command("chat-history")
        .args(["search", "docker", "--json"])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .output()
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["query"], "docker");
    assert_eq!(json["count"].as_u64().unwrap(), 1);
    let results = json["results"].as_array().unwrap();
    assert_eq!(results.len(), 1);
    let first = &results[0];
    assert_eq!(first["session_id"], "11111111-2222-3333-4444-555555555555");
    assert!(
        first.get("score").is_some(),
        "result should include a score field"
    );
    assert!(
        first.get("summary").is_some(),
        "result should include a summary field"
    );
}

#[test]
fn filter_by_source_flag() {
    let tmp = TempDir::new().unwrap();
    setup_fixture(&tmp);
    // All fixture sessions are claude source
    common::command("chat-history")
        .args(["--source", "cursor-agent"])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("No sessions found"));
}

#[test]
fn source_cursor_and_alias_list_agent_transcripts() {
    let tmp = TempDir::new().unwrap();
    setup_cursor_fixture(&tmp);
    for src in ["cursor", "cursor-agent"] {
        common::command("chat-history")
            .args(["--source", src])
            .env_remove("GROK_HOME")
            .env("HOME", tmp.path())
            .env("CLAUDE_CONFIG_DIR", tmp.path())
            .env("NO_COLOR", "1")
            .assert()
            .success()
            .stdout(predicate::str::contains("refactor the database module"));
    }
}

#[test]
fn filter_by_branch_flag() {
    let tmp = TempDir::new().unwrap();
    setup_fixture(&tmp);
    common::command("chat-history")
        .args(["--branch", "feature-tests"])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("fixture test session"))
        .stdout(predicate::str::contains("1 sessions"));
}

#[test]
fn keyword_filter_global() {
    let tmp = TempDir::new().unwrap();
    setup_fixture(&tmp);
    common::command("chat-history")
        .args(["-k", "docker"])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("docker deployment pipeline"))
        .stdout(predicate::str::contains("1 sessions"));
}

#[test]
fn keyword_filter_with_search() {
    let tmp = TempDir::new().unwrap();
    setup_transcript_fixture(&tmp);
    common::command("chat-history")
        .args(["-k", "webpack", "search", "docker"])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("No results").not())
        .stdout(predicate::str::contains("webpack and docker config"));
}

#[test]
fn date_filter() {
    let tmp = TempDir::new().unwrap();
    setup_fixture(&tmp);
    common::command("chat-history")
        .args(["--from", "2025-02-01"])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("docker deployment pipeline"))
        .stdout(predicate::str::contains("1 sessions"));
}

fn setup_transcript_fixture(tmp: &TempDir) {
    let project_dir = tmp.path().join("projects").join("-Users-test-project");
    fs::create_dir_all(&project_dir).unwrap();

    let session_id = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    let jsonl_path = project_dir.join(format!("{session_id}.jsonl"));

    let messages = [
        serde_json::json!({"type":"user","cwd":"/Users/test/project","message":{"role":"user","content":"help me configure webpack for production builds"},"timestamp":"2025-01-15T10:00:00Z","uuid":"u1"}),
        serde_json::json!({"type":"assistant","message":{"role":"assistant","content":"I'll help you configure webpack for production. Here's the optimized configuration with code splitting and tree shaking enabled for better performance."},"timestamp":"2025-01-15T10:01:00Z","uuid":"u2"}),
        serde_json::json!({"type":"user","message":{"role":"user","content":"now add the docker deployment configuration"},"timestamp":"2025-01-15T10:02:00Z","uuid":"u3"}),
        serde_json::json!({"type":"assistant","message":{"role":"assistant","content":"Here's the Dockerfile and docker-compose.yml for deploying the application. I've included multi-stage builds to optimize the image size."},"timestamp":"2025-01-15T10:03:00Z","uuid":"u4"}),
    ];

    let jsonl: String = messages
        .iter()
        .map(|m| serde_json::to_string(m).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&jsonl_path, &jsonl).unwrap();

    let index = serde_json::json!({
        "entries": [{
            "sessionId": session_id,
            "summary": "webpack and docker config",
            "firstPrompt": "help me configure webpack",
            "created": "2025-01-15T10:00:00Z",
            "modified": "2025-01-15T10:03:00Z",
            "messageCount": 4,
            "gitBranch": "main",
            "projectPath": "/Users/test/project",
            "fullPath": jsonl_path.to_string_lossy(),
            "isSidechain": false
        }]
    });
    fs::write(
        project_dir.join("sessions-index.json"),
        serde_json::to_string(&index).unwrap(),
    )
    .unwrap();
}

#[test]
fn export_without_output_prints_markdown_and_writes_no_file() {
    let tmp = TempDir::new().unwrap();
    setup_transcript_fixture(&tmp);
    let cwd = tmp.path().join("cwd");
    fs::create_dir(&cwd).unwrap();
    common::command("chat-history")
        .args(["export", "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"])
        .current_dir(&cwd)
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env_remove("CODEX_HOME")
        .assert()
        .success()
        .stdout(predicate::str::contains("## You"))
        .stdout(predicate::str::contains("webpack"))
        .stdout(predicate::str::contains("Exported to").not());
    assert_eq!(fs::read_dir(&cwd).unwrap().count(), 0);
}

#[test]
fn export_write_failure_exits_nonzero() {
    let tmp = TempDir::new().unwrap();
    setup_transcript_fixture(&tmp);
    common::command("chat-history")
        .args([
            "export",
            "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
            "-o",
            "/nonexistent-dir-for-test/out.md",
        ])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env_remove("CODEX_HOME")
        .assert()
        .failure()
        .stderr(predicate::str::contains("Error writing"));
}

#[test]
fn inspect_last_respects_source_filter() {
    let tmp = TempDir::new().unwrap();
    setup_transcript_fixture(&tmp); // claude, modified 2025-01-15
    setup_codex_fixture(&tmp); // codex, modified 2026-06-10 (newest overall)
    common::command("chat-history")
        .args(["inspect", "--last", "--source", "claude"])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env_remove("CODEX_HOME")
        .env("NO_COLOR", "1")
        .assert()
        .success()
        .stdout(predicate::str::contains("webpack and docker config"))
        .stdout(predicate::str::contains("migrate the auth service").not());
}

#[test]
fn inspect_counts_usage_once_per_api_message() {
    let tmp = TempDir::new().unwrap();
    let project_dir = tmp.path().join("projects").join("-Users-test-project");
    fs::create_dir_all(&project_dir).unwrap();
    let session_id = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    // One API response stored as two JSONL records (one per content block),
    // both carrying the same message id and identical usage.
    let usage = serde_json::json!({"input_tokens": 500, "output_tokens": 200, "cache_creation_input_tokens": 100, "cache_read_input_tokens": 50});
    let lines = [
        serde_json::json!({"type":"user","cwd":"/Users/test/project","message":{"role":"user","content":"please fix the flaky test"},"timestamp":"2025-01-15T10:00:00Z","uuid":"u1"}),
        serde_json::json!({"type":"assistant","message":{"id":"msg_01","role":"assistant","usage":usage,"content":[{"type":"text","text":"Looking at the test now."}]},"timestamp":"2025-01-15T10:01:00Z","uuid":"u2"}),
        serde_json::json!({"type":"assistant","message":{"id":"msg_01","role":"assistant","usage":usage,"content":[{"type":"tool_use","id":"t1","name":"Read","input":{"file_path":"/x"}}]},"timestamp":"2025-01-15T10:01:01Z","uuid":"u3"}),
    ];
    fs::write(
        project_dir.join(format!("{session_id}.jsonl")),
        lines
            .into_iter()
            .map(|v| serde_json::to_string(&v).unwrap())
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();

    common::command("chat-history")
        .args(["inspect", session_id])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env_remove("CODEX_HOME")
        .env("NO_COLOR", "1")
        .assert()
        .success()
        .stdout(predicate::str::contains("tokens: 850"));
}

#[test]
fn search_uuid_case_insensitive_finds_session() {
    let tmp = TempDir::new().unwrap();
    setup_transcript_fixture(&tmp);
    common::command("chat-history")
        .args(["search", "AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE"])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env_remove("CODEX_HOME")
        .env("NO_COLOR", "1")
        .assert()
        .success()
        .stdout(predicate::str::contains("No results").not())
        .stdout(predicate::str::contains("webpack and docker config"));
}

#[test]
fn search_uuid_miss_prints_fallthrough_notice() {
    let tmp = TempDir::new().unwrap();
    setup_transcript_fixture(&tmp);
    common::command("chat-history")
        .args(["search", "99999999-9999-9999-9999-999999999999"])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env_remove("CODEX_HOME")
        .env("NO_COLOR", "1")
        .assert()
        .success()
        .stderr(predicate::str::contains("searching transcripts"));
}

#[test]
fn search_uuid_mentioned_in_content_falls_back_to_content_search() {
    let tmp = TempDir::new().unwrap();
    let project_dir = tmp.path().join("projects").join("-Users-test-project");
    fs::create_dir_all(&project_dir).unwrap();
    let session_id = "dddddddd-eeee-ffff-0000-111111111111";
    let lines = [
        serde_json::json!({"type":"user","cwd":"/Users/test/project","message":{"role":"user","content":"the request 550e8400-e29b-41d4-a716-446655440000 keeps failing in production"},"timestamp":"2025-03-01T10:00:00Z","uuid":"u1"}),
        serde_json::json!({"type":"assistant","message":{"role":"assistant","content":"That request id points to a timeout in the payment service."},"timestamp":"2025-03-01T10:01:00Z","uuid":"u2"}),
    ];
    fs::write(
        project_dir.join(format!("{session_id}.jsonl")),
        lines
            .into_iter()
            .map(|v| serde_json::to_string(&v).unwrap())
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();

    common::command("chat-history")
        .args(["search", "550e8400-e29b-41d4-a716-446655440000"])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env_remove("CODEX_HOME")
        .env("NO_COLOR", "1")
        .assert()
        .success()
        .stdout(predicate::str::contains("No results").not());
}

#[test]
fn inspect_accepts_uppercase_session_id() {
    let tmp = TempDir::new().unwrap();
    setup_transcript_fixture(&tmp);
    common::command("chat-history")
        .args(["inspect", "AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE"])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env_remove("CODEX_HOME")
        .env("NO_COLOR", "1")
        .assert()
        .success()
        .stdout(predicate::str::contains("webpack and docker config"));
}

#[test]
fn view_last_respects_source_filter() {
    let tmp = TempDir::new().unwrap();
    setup_transcript_fixture(&tmp); // claude, modified 2025-01-15
    setup_codex_fixture(&tmp); // codex, modified 2026-06-10 (newest overall)
    common::command("chat-history")
        .args(["view", "--last", "--source", "claude", "--plain"])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env_remove("CODEX_HOME")
        .env("NO_COLOR", "1")
        .assert()
        .success()
        .stdout(predicate::str::contains("webpack"))
        .stdout(predicate::str::contains("migrate the auth service").not());
}

#[test]
fn index_entry_garbage_created_falls_back_to_mtime() {
    let tmp = TempDir::new().unwrap();
    let project_dir = tmp.path().join("projects").join("-Users-test-project");
    fs::create_dir_all(&project_dir).unwrap();
    let session_id = "cccccccc-dddd-eeee-ffff-000000000000";
    let jsonl_path = project_dir.join(format!("{session_id}.jsonl"));
    fs::write(
        &jsonl_path,
        serde_json::to_string(&serde_json::json!({"type":"user","message":{"role":"user","content":"hello"},"timestamp":"2025-01-15T10:00:00Z","uuid":"u1"})).unwrap(),
    )
    .unwrap();
    let index = serde_json::json!({
        "entries": [{
            "sessionId": session_id,
            "summary": "session with garbage created",
            "firstPrompt": "hello",
            "created": "garbage-not-a-date",
            "modified": "2025-01-15T11:00:00Z",
            "messageCount": 1,
            "gitBranch": "main",
            "projectPath": "/Users/test/project",
            "fullPath": jsonl_path.to_string_lossy(),
            "isSidechain": false
        }]
    });
    fs::write(
        project_dir.join("sessions-index.json"),
        serde_json::to_string(&index).unwrap(),
    )
    .unwrap();

    // The file's mtime (today) is the fallback date, so a wide date filter
    // must still include the session instead of silently dropping it.
    common::command("chat-history")
        .args(["--from", "2020-01-01"])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env_remove("CODEX_HOME")
        .env("NO_COLOR", "1")
        .assert()
        .success()
        .stdout(predicate::str::contains("session with garbage created"));
}

#[test]
fn index_entry_missing_created_still_listed() {
    let tmp = TempDir::new().unwrap();
    let project_dir = tmp.path().join("projects").join("-Users-test-project");
    fs::create_dir_all(&project_dir).unwrap();
    let session_id = "bbbbbbbb-cccc-dddd-eeee-ffffffffffff";
    let jsonl_path = project_dir.join(format!("{session_id}.jsonl"));
    fs::write(
        &jsonl_path,
        serde_json::to_string(&serde_json::json!({"type":"user","message":{"role":"user","content":"hello"},"timestamp":"2025-01-15T10:00:00Z","uuid":"u1"})).unwrap(),
    )
    .unwrap();
    let index = serde_json::json!({
        "entries": [{
            "sessionId": session_id,
            "summary": "session without created field",
            "firstPrompt": "hello",
            "modified": "2025-01-15T11:00:00Z",
            "messageCount": 1,
            "gitBranch": "main",
            "projectPath": "/Users/test/project",
            "fullPath": jsonl_path.to_string_lossy(),
            "isSidechain": false
        }]
    });
    fs::write(
        project_dir.join("sessions-index.json"),
        serde_json::to_string(&index).unwrap(),
    )
    .unwrap();

    common::command("chat-history")
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env_remove("CODEX_HOME")
        .env("NO_COLOR", "1")
        .assert()
        .success()
        .stdout(predicate::str::contains("session without created field"));
}

// A transcript large enough (>64KB of output) to overflow an OS pipe buffer,
// so a downstream reader exiting early reliably triggers EPIPE on write.
fn setup_large_transcript_fixture(tmp: &TempDir) -> &'static str {
    let project_dir = tmp.path().join("projects").join("-Users-test-project");
    fs::create_dir_all(&project_dir).unwrap();

    let session_id = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    let jsonl_path = project_dir.join(format!("{session_id}.jsonl"));

    let filler = "lorem ipsum dolor sit amet consectetur adipiscing elit ".repeat(5);
    let mut lines = Vec::new();
    for i in 0..400 {
        let (etype, role) = if i % 2 == 0 {
            ("user", "user")
        } else {
            ("assistant", "assistant")
        };
        lines.push(
            serde_json::to_string(&serde_json::json!({
                "type": etype,
                "message": {"role": role, "content": format!("message {i}: {filler}")},
                "timestamp": format!("2025-01-15T10:{:02}:00Z", i % 60),
                "uuid": format!("u{i}")
            }))
            .unwrap(),
        );
    }
    fs::write(&jsonl_path, lines.join("\n")).unwrap();
    session_id
}

#[test]
#[cfg(unix)]
fn piped_output_closed_early_does_not_panic() {
    let tmp = TempDir::new().unwrap();
    let session_id = setup_large_transcript_fixture(&tmp);
    let bin = assert_cmd::cargo::cargo_bin("chat-history");
    let out = common::isolated("sh")
        .arg("-c")
        .arg(format!(
            "'{}' view {session_id} --plain | head -n 1",
            bin.display()
        ))
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env_remove("CODEX_HOME")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("panicked"),
        "binary panicked on closed pipe: {stderr}"
    );
}

fn setup_rich_transcript_fixture(tmp: &TempDir) {
    let project_dir = tmp.path().join("projects").join("-Users-test-project");
    fs::create_dir_all(&project_dir).unwrap();

    let session_id = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    let jsonl_path = project_dir.join(format!("{session_id}.jsonl"));

    let messages = [
        serde_json::json!({
            "type": "user",
            "cwd": "/Users/test/project",
            "message": {"role": "user", "content": "help me fix the authentication error in the login endpoint"},
            "timestamp": "2025-01-15T10:00:00Z",
            "uuid": "u1"
        }),
        serde_json::json!({
            "type": "assistant",
            "message": {
                "role": "assistant",
                "model": "claude-sonnet-4-20250514",
                "usage": {"input_tokens": 500, "output_tokens": 200, "cache_creation_input_tokens": 100, "cache_read_input_tokens": 50},
                "content": [
                    {"type": "text", "text": "I'll read the auth handler to understand the issue."},
                    {"type": "tool_use", "id": "t1", "name": "Read", "input": {"file_path": "/src/auth/handler.rs"}},
                    {"type": "tool_result", "tool_use_id": "t1", "content": "Error: file not found /src/auth/handler.rs"},
                    {"type": "text", "text": "Let me check the correct path."},
                    {"type": "tool_use", "id": "t2", "name": "Read", "input": {"file_path": "/src/handlers/auth.rs"}},
                    {"type": "tool_result", "tool_use_id": "t2", "content": "pub fn login(req: Request) -> Response { ... }"},
                    {"type": "text", "text": "I found the bug. I decided to use JWT tokens instead of session cookies because they work better with the stateless API. I've successfully fixed the authentication handler."},
                    {"type": "tool_use", "id": "t3", "name": "Edit", "input": {"file_path": "/src/handlers/auth.rs", "new_string": "fixed code"}},
                    {"type": "tool_result", "tool_use_id": "t3", "content": "Successfully edited file"}
                ]
            },
            "timestamp": "2025-01-15T10:05:00Z",
            "uuid": "u2"
        }),
        serde_json::json!({
            "type": "user",
            "message": {"role": "user", "content": "can you also add rate limiting to prevent brute force attacks?"},
            "timestamp": "2025-01-15T10:06:00Z",
            "uuid": "u3"
        }),
        serde_json::json!({
            "type": "assistant",
            "message": {
                "role": "assistant",
                "usage": {"input_tokens": 300, "output_tokens": 400, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0},
                "content": [
                    {"type": "text", "text": "I'll implement rate limiting for the login endpoint. I opted for a sliding window approach instead of fixed windows for smoother request handling."},
                    {"type": "tool_use", "id": "t4", "name": "Edit", "input": {"file_path": "/src/middleware/rate_limit.rs", "new_string": "rate limiter code"}},
                    {"type": "tool_result", "tool_use_id": "t4", "content": "Successfully created file"},
                    {"type": "text", "text": "Done. I've successfully added rate limiting middleware that blocks IPs after 5 failed attempts in a 15-minute window."}
                ]
            },
            "timestamp": "2025-01-15T10:10:00Z",
            "uuid": "u4"
        }),
    ];

    let jsonl: String = messages
        .iter()
        .map(|m| serde_json::to_string(m).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&jsonl_path, &jsonl).unwrap();

    let index = serde_json::json!({
        "entries": [{
            "sessionId": session_id,
            "summary": "fix auth and add rate limiting",
            "firstPrompt": "help me fix the authentication error",
            "created": "2025-01-15T10:00:00Z",
            "modified": "2025-01-15T10:10:00Z",
            "messageCount": 4,
            "gitBranch": "fix-auth",
            "projectPath": "/Users/test/project",
            "fullPath": jsonl_path.to_string_lossy(),
            "isSidechain": false
        }]
    });
    fs::write(
        project_dir.join("sessions-index.json"),
        serde_json::to_string(&index).unwrap(),
    )
    .unwrap();
}

#[test]
fn deep_search_with_transcript() {
    let tmp = TempDir::new().unwrap();
    setup_transcript_fixture(&tmp);
    common::command("chat-history")
        .args(["search", "webpack production"])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("No results").not())
        .stdout(predicate::str::contains("webpack and docker config"));
}

#[test]
fn inspect_session_with_transcript() {
    let tmp = TempDir::new().unwrap();
    setup_transcript_fixture(&tmp);
    common::command("chat-history")
        .args(["inspect", "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("webpack and docker config"));
}

#[test]
fn inspect_last_session() {
    let tmp = TempDir::new().unwrap();
    setup_transcript_fixture(&tmp);
    common::command("chat-history")
        .args(["inspect", "--last"])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("webpack and docker config"));
}

#[test]
fn view_session_with_transcript() {
    let tmp = TempDir::new().unwrap();
    setup_transcript_fixture(&tmp);
    common::command("chat-history")
        .args(["view", "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("webpack"));
}

#[test]
fn view_plain_output() {
    let tmp = TempDir::new().unwrap();
    setup_transcript_fixture(&tmp);
    let output = common::command("chat-history")
        .args(["view", "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee", "--plain"])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    // Plain output should not have ANSI codes
    assert!(!stdout.contains("\x1b["));
    assert!(stdout.contains("You:") || stdout.contains("Claude:"));
}

#[test]
fn view_with_tools_flag() {
    let tmp = TempDir::new().unwrap();
    setup_rich_transcript_fixture(&tmp);
    let output = common::command("chat-history")
        .args(["view", "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee", "--tools"])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("tools:"), "should display tool names");
    assert!(stdout.contains("Read"), "should show Read tool");
    assert!(stdout.contains("Edit"), "should show Edit tool");
}

#[test]
fn view_last_session() {
    let tmp = TempDir::new().unwrap();
    setup_transcript_fixture(&tmp);
    let output = common::command("chat-history")
        .args(["view", "--last"])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains("webpack"),
        "view --last should show transcript content"
    );
    assert!(
        stdout.contains("docker"),
        "view --last should show all messages"
    );
}

#[test]
fn export_creates_file() {
    let tmp = TempDir::new().unwrap();
    setup_transcript_fixture(&tmp);
    let out_file = tmp.path().join("export.md");
    common::command("chat-history")
        .args([
            "export",
            "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
            "-o",
            out_file.to_str().unwrap(),
        ])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("Exported to"));
    assert!(out_file.exists());
    let content = fs::read_to_string(&out_file).unwrap();
    assert!(content.contains("webpack"));
    assert!(content.contains("## You"));
    assert!(content.contains("## Assistant"));
}

#[test]
fn find_session_prints_path() {
    let tmp = TempDir::new().unwrap();
    setup_transcript_fixture(&tmp);
    common::command("chat-history")
        .args(["find", "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .assert()
        .success()
        .stdout(predicate::str::contains(".jsonl"));
}

#[test]
fn search_by_uuid() {
    let tmp = TempDir::new().unwrap();
    setup_transcript_fixture(&tmp);
    common::command("chat-history")
        .args(["search", "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("webpack"));
}

#[test]
fn no_color_env_disables_colors() {
    let tmp = TempDir::new().unwrap();
    setup_fixture(&tmp);
    let output = common::command("chat-history")
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(!stdout.contains("\x1b["));
}

// --- Tests using the rich transcript fixture (tool_use, errors, metadata) ---

#[test]
fn inspect_shows_tools_and_files() {
    let tmp = TempDir::new().unwrap();
    setup_rich_transcript_fixture(&tmp);
    let output = common::command("chat-history")
        .args(["inspect", "--last"])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains("fix auth and add rate limiting"),
        "inspect should show the session summary"
    );
    assert!(
        stdout.contains("messages:"),
        "inspect should show message count"
    );
    assert!(stdout.contains("duration:"), "inspect should show duration");
    assert!(
        stdout.contains("Tools Used"),
        "inspect should list tools used"
    );
    assert!(stdout.contains("Read"), "inspect should show Read tool");
    assert!(stdout.contains("Edit"), "inspect should show Edit tool");
    assert!(
        stdout.contains("Files Touched"),
        "inspect should list files"
    );
    assert!(
        stdout.contains("auth.rs"),
        "inspect should show touched files"
    );
}

#[test]
fn inspect_shows_accomplishments_and_decisions() {
    let tmp = TempDir::new().unwrap();
    setup_rich_transcript_fixture(&tmp);
    let output = common::command("chat-history")
        .args(["inspect", "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains("Accomplishments"),
        "inspect should extract accomplishments from assistant messages"
    );
    assert!(
        stdout.contains("Errors Encountered"),
        "inspect should extract error patterns"
    );
}

#[test]
fn inspect_shows_model_and_tokens() {
    let tmp = TempDir::new().unwrap();
    setup_rich_transcript_fixture(&tmp);
    let output = common::command("chat-history")
        .args(["inspect", "--last"])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains("claude-sonnet-4"),
        "inspect should show the model name"
    );
    assert!(
        stdout.contains("tokens:"),
        "inspect should show token count"
    );
}

#[test]
fn deep_search_json_combined() {
    let tmp = TempDir::new().unwrap();
    setup_rich_transcript_fixture(&tmp);
    let output = common::command("chat-history")
        .args(["search", "authentication error", "--json"])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .output()
        .unwrap();
    assert!(output.status.success());
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["query"], "authentication error");
    let results = json["results"].as_array().unwrap();
    assert!(
        !results.is_empty(),
        "deep --json should find transcript matches"
    );
    let first = &results[0];
    assert_eq!(first["session_id"], "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee");
    assert!(
        !first["snippet"].as_str().unwrap().is_empty(),
        "snippet should have content"
    );
    assert!(
        first.get("tools").is_some(),
        "result should include tools array"
    );
    assert!(
        first.get("files").is_some(),
        "result should include files array"
    );
}

#[test]
fn deep_search_finds_tool_output_content() {
    let tmp = TempDir::new().unwrap();
    setup_rich_transcript_fixture(&tmp);
    common::command("chat-history")
        .args(["search", "rate limiting brute force"])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("No results").not())
        .stdout(predicate::str::contains("sliding window approach"));
}

#[test]
fn export_preserves_all_messages() {
    let tmp = TempDir::new().unwrap();
    setup_rich_transcript_fixture(&tmp);
    let out_file = tmp.path().join("export.md");
    common::command("chat-history")
        .args([
            "export",
            "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
            "-o",
            out_file.to_str().unwrap(),
        ])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .assert()
        .success();
    let content = fs::read_to_string(&out_file).unwrap();
    assert!(
        content.contains("# fix auth and add rate limiting"),
        "export should start with summary heading"
    );
    assert!(
        content.contains("**Source:** claude"),
        "export should include source metadata"
    );
    assert!(
        content.contains("**Branch:** fix-auth"),
        "export should include branch metadata"
    );
    let you_count = content.matches("## You").count();
    let assistant_count = content.matches("## Assistant").count();
    assert_eq!(you_count, 2, "should export both user messages");
    assert_eq!(assistant_count, 2, "should export both assistant messages");
    let you_pos = content.find("## You").unwrap();
    let assistant_pos = content.find("## Assistant").unwrap();
    assert!(
        you_pos < assistant_pos,
        "user message should come before assistant message"
    );
}

#[test]
fn malformed_jsonl_handled_gracefully() {
    let tmp = TempDir::new().unwrap();
    let project_dir = tmp.path().join("projects").join("-Users-test-project");
    fs::create_dir_all(&project_dir).unwrap();

    let session_id = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    let jsonl_path = project_dir.join(format!("{session_id}.jsonl"));
    fs::write(
        &jsonl_path,
        "not valid json\n{broken\n\n{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"hello\"},\"timestamp\":\"2025-01-15T10:00:00Z\",\"uuid\":\"u1\"}\n",
    ).unwrap();

    let index = serde_json::json!({
        "entries": [{
            "sessionId": session_id,
            "summary": "session with corrupt lines",
            "firstPrompt": "hello",
            "created": "2025-01-15T10:00:00Z",
            "modified": "2025-01-15T10:00:00Z",
            "messageCount": 1,
            "gitBranch": "main",
            "projectPath": "/Users/test/project",
            "fullPath": jsonl_path.to_string_lossy(),
            "isSidechain": false
        }]
    });
    fs::write(
        project_dir.join("sessions-index.json"),
        serde_json::to_string(&index).unwrap(),
    )
    .unwrap();

    common::command("chat-history")
        .args(["view", session_id])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env("NO_COLOR", "1")
        .assert()
        .success()
        .stdout(predicate::str::contains("hello"));
}

fn setup_cursor_fixture(tmp: &TempDir) {
    let project_dir = tmp
        .path()
        .join(".cursor")
        .join("projects")
        .join("Users-test-myapp");
    let transcripts_dir = project_dir.join("agent-transcripts");
    fs::create_dir_all(&transcripts_dir).unwrap();

    let session_id = "cccccccc-dddd-eeee-ffff-000000000000";
    let txt_content = "Session Title\nuser: refactor the database module to use connection pooling\nassistant: I'll refactor the database module to use connection pooling with r2d2. This will improve performance under concurrent load.\nuser: also add retry logic for transient failures\nassistant: Done. I've added exponential backoff retry logic for transient database errors like connection timeouts.\n";
    fs::write(
        transcripts_dir.join(format!("{session_id}.txt")),
        txt_content,
    )
    .unwrap();
}

fn setup_cursor_subagent_fixture(tmp: &TempDir) {
    let transcripts_dir = tmp
        .path()
        .join(".cursor")
        .join("projects")
        .join("Users-test-myapp")
        .join("agent-transcripts");
    let parent_id = "cccccccc-dddd-eeee-ffff-000000000000";
    let subagent_id = "eeeeeeee-ffff-0000-1111-222222222222";
    let subagents_dir = transcripts_dir.join(parent_id).join("subagents");
    fs::create_dir_all(&subagents_dir).unwrap();
    let jsonl = [
        serde_json::json!({
            "role": "user",
            "message": {"content": [{"type": "text", "text": "audit parser edge cases"}]}
        }),
        serde_json::json!({
            "role": "assistant",
            "message": {"content": [{"type": "text", "text": "I found a parser edge case in subagent analysis."}]}
        }),
    ];
    fs::write(
        subagents_dir.join(format!("{subagent_id}.jsonl")),
        jsonl
            .into_iter()
            .map(|v| serde_json::to_string(&v).unwrap())
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
}

fn setup_codex_fixture(tmp: &TempDir) {
    let day_dir = tmp
        .path()
        .join(".codex")
        .join("sessions")
        .join("2026")
        .join("06")
        .join("10");
    fs::create_dir_all(&day_dir).unwrap();

    let session_id = "019e0000-aaaa-bbbb-cccc-000000000001";
    let rollout = [
        r#"{"timestamp":"2026-06-10T10:00:00.000Z","type":"session_meta","payload":{"id":"019e0000-aaaa-bbbb-cccc-000000000001","timestamp":"2026-06-10T10:00:00.000Z","cwd":"/Users/test/codexproj","originator":"codex-tui","cli_version":"0.136.0","git":{"commit_hash":"abc123","branch":"codex-branch"}}}"#,
        r#"{"timestamp":"2026-06-10T10:00:01.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>\n<cwd>/Users/test/codexproj</cwd>\n</environment_context>"}]}}"#,
        r#"{"timestamp":"2026-06-10T10:00:02.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"migrate the auth service to async handlers"}]}}"#,
        r#"{"timestamp":"2026-06-10T10:00:05.000Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"I migrated the auth service endpoints to async handlers with tokio."}]}}"#,
    ]
    .join("\n");
    fs::write(
        day_dir.join(format!("rollout-2026-06-10T10-00-00-{session_id}.jsonl")),
        rollout,
    )
    .unwrap();

    // Sub-agent rollout that must be skipped in listings
    let subagent = [
        r#"{"timestamp":"2026-06-10T11:00:00.000Z","type":"session_meta","payload":{"id":"019e0000-aaaa-bbbb-cccc-000000000002","timestamp":"2026-06-10T11:00:00.000Z","cwd":"/Users/test/codexproj","source":{"subagent":{"parent_thread_id":"019e0000-aaaa-bbbb-cccc-000000000001","depth":1}}}}"#,
        r#"{"timestamp":"2026-06-10T11:00:01.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"subagent task prompt"}]}}"#,
    ]
    .join("\n");
    fs::write(
        day_dir.join("rollout-2026-06-10T11-00-00-019e0000-aaaa-bbbb-cccc-000000000002.jsonl"),
        subagent,
    )
    .unwrap();
}

#[test]
fn codex_sessions_listed() {
    let tmp = TempDir::new().unwrap();
    setup_codex_fixture(&tmp);
    let output = common::command("chat-history")
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("CODEX_HOME")
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(output.status.success());
    assert!(
        stdout.contains("1 sessions"),
        "should list exactly one codex session (subagent skipped): {stdout}"
    );
    assert!(
        stdout.contains("migrate the auth service"),
        "should show codex session's first prompt, not env context: {stdout}"
    );
}

#[test]
fn codex_source_filter() {
    let tmp = TempDir::new().unwrap();
    setup_codex_fixture(&tmp);
    setup_cursor_fixture(&tmp);
    let output = common::command("chat-history")
        .args(["--source", "codex"])
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("CODEX_HOME")
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(output.status.success());
    assert!(
        stdout.contains("migrate the auth service"),
        "codex session should be listed: {stdout}"
    );
    assert!(
        !stdout.contains("refactor the database module"),
        "cursor session should be filtered out: {stdout}"
    );
}

#[test]
fn codex_session_view() {
    let tmp = TempDir::new().unwrap();
    setup_codex_fixture(&tmp);
    let output = common::command("chat-history")
        .args(["view", "--last", "--plain"])
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("CODEX_HOME")
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(output.status.success());
    assert!(
        stdout.contains("async handlers with tokio"),
        "should display codex assistant message: {stdout}"
    );
    assert!(
        !stdout.contains("<environment_context>"),
        "env context noise should not appear in transcript: {stdout}"
    );
}

#[test]
fn codex_session_deep_search() {
    let tmp = TempDir::new().unwrap();
    setup_codex_fixture(&tmp);
    common::command("chat-history")
        .args(["search", "async handlers"])
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("CODEX_HOME")
        .assert()
        .success()
        .stdout(predicate::str::contains("No results").not())
        .stdout(predicate::str::contains("migrate the auth service"));
}

#[test]
fn codex_home_env_override() {
    let tmp = TempDir::new().unwrap();
    setup_codex_fixture(&tmp);
    let codex_home = tmp.path().join(".codex");
    let other_home = TempDir::new().unwrap();
    let output = common::command("chat-history")
        .env_remove("GROK_HOME")
        .env("HOME", other_home.path())
        .env("CLAUDE_CONFIG_DIR", other_home.path())
        .env("CODEX_HOME", &codex_home)
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(output.status.success());
    assert!(
        stdout.contains("migrate the auth service"),
        "CODEX_HOME should override the default ~/.codex location: {stdout}"
    );
}

#[test]
fn cursor_sessions_listed() {
    let tmp = TempDir::new().unwrap();
    setup_cursor_fixture(&tmp);
    let output = common::command("chat-history")
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(output.status.success());
    assert!(
        stdout.contains("1 sessions"),
        "should discover cursor session from .txt file"
    );
    assert!(
        stdout.contains("refactor the database module"),
        "should show cursor session's first prompt"
    );
    assert!(
        stdout.contains("cursor"),
        "should show agent tag for cursor sessions"
    );
    assert!(
        stdout.contains("Users-test-myapp"),
        "should show the cursor workspace directory slug"
    );
}

fn setup_cursor_duplicate_id_fixture(tmp: &TempDir) {
    let session_id = "bbbbbbbb-cccc-dddd-eeee-ffffffffffff";
    for (slug, prompt) in [
        ("tmp-scratch", "old copy from tmp workspace"),
        ("Users-test-myapp", "continued copy in myapp"),
    ] {
        let dir = tmp
            .path()
            .join(".cursor")
            .join("projects")
            .join(slug)
            .join("agent-transcripts")
            .join(session_id);
        fs::create_dir_all(&dir).unwrap();
        let line = serde_json::json!({
            "role": "user",
            "message": {"content": [{"type": "text", "text": prompt}]}
        });
        fs::write(
            dir.join(format!("{session_id}.jsonl")),
            serde_json::to_string(&line).unwrap(),
        )
        .unwrap();
    }
}

#[test]
fn duplicate_cursor_session_id_lists_copies_and_resolves() {
    let tmp = TempDir::new().unwrap();
    setup_cursor_duplicate_id_fixture(&tmp);

    let list = common::command("chat-history")
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8(list.stdout).unwrap();
    assert!(list.status.success());
    assert!(
        stdout.contains("COPIES: 2"),
        "duplicate ids should be labeled: {stdout}"
    );

    common::command("chat-history")
        .args(["find", "bbbbbbbb"])
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env("NO_COLOR", "1")
        .assert()
        .success()
        .stderr(predicate::str::contains("stored in 2"))
        .stdout(predicate::str::contains(
            "bbbbbbbb-cccc-dddd-eeee-ffffffffffff",
        ));
}

#[test]
fn cursor_session_view() {
    let tmp = TempDir::new().unwrap();
    setup_cursor_fixture(&tmp);
    let output = common::command("chat-history")
        .args(["view", "--last", "--plain"])
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(output.status.success());
    assert!(
        stdout.contains("connection pooling"),
        "should display cursor transcript content"
    );
    assert!(
        stdout.contains("retry logic"),
        "should display all messages from cursor transcript"
    );
}

#[test]
fn cursor_session_deep_search() {
    let tmp = TempDir::new().unwrap();
    setup_cursor_fixture(&tmp);
    common::command("chat-history")
        .args(["search", "connection pooling"])
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .assert()
        .success()
        .stdout(predicate::str::contains("No results").not())
        .stdout(predicate::str::contains("r2d2"));
}

#[test]
fn cursor_subagent_sessions_hidden_by_default() {
    let tmp = TempDir::new().unwrap();
    setup_cursor_subagent_fixture(&tmp);

    common::command("chat-history")
        .args(["--source", "cursor-agent"])
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env("NO_COLOR", "1")
        .assert()
        .success()
        .stdout(predicate::str::contains("audit parser edge cases").not());

    common::command("chat-history")
        .args(["search", "subagent analysis", "--source", "cursor-agent"])
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env("NO_COLOR", "1")
        .assert()
        .success()
        .stdout(predicate::str::contains("No results"))
        .stdout(predicate::str::contains("parser edge case").not());
}

#[test]
fn cursor_subagent_sessions_listed_and_searchable_with_flag() {
    let tmp = TempDir::new().unwrap();
    setup_cursor_subagent_fixture(&tmp);

    common::command("chat-history")
        .args(["--source", "cursor-agent", "--sidechains"])
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env("NO_COLOR", "1")
        .assert()
        .success()
        .stdout(predicate::str::contains("audit parser edge cases"))
        .stdout(predicate::str::contains("[subagent]"));

    common::command("chat-history")
        .args([
            "search",
            "subagent analysis",
            "--source",
            "cursor-agent",
            "--sidechains",
        ])
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env("NO_COLOR", "1")
        .assert()
        .success()
        .stdout(predicate::str::contains("subagent analysis"));
}

#[test]
fn timeframe_excludes_empty_timestamp_messages() {
    let tmp = TempDir::new().unwrap();
    // Claude session with timestamps + Cursor session without timestamps
    setup_transcript_fixture(&tmp);
    setup_cursor_fixture(&tmp);

    // Without timeframe: deep search should find Cursor results
    let output = common::command("chat-history")
        .args(["search", "database"])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains("database"),
        "without timeframe, cursor results should appear: {stdout}"
    );

    // With timeframe: empty-timestamp Cursor messages should be excluded
    let output = common::command("chat-history")
        .args(["search", "database", "--timeframe", "today"])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        !stdout.contains("connection pooling"),
        "with timeframe, empty-timestamp cursor messages should be excluded: {stdout}"
    );
}

#[test]
fn local_flag_works_with_search() {
    let tmp = TempDir::new().unwrap();
    // Real paths: -L compares the recorded workspace with the current folder.
    let root = fs::canonicalize(tmp.path()).unwrap();
    let alpha_dir = root.join("alpha");
    fs::create_dir_all(alpha_dir.join("src")).unwrap();

    // `alpha-old` shares a prefix with `alpha` and must stay out of -L.
    let projects = [
        (
            "aaaa1111-2222-3333-4444-555555555555",
            alpha_dir.clone(),
            "deploy the authentication service to production",
        ),
        (
            "cccc1111-2222-3333-4444-555555555555",
            alpha_dir.join("src"),
            "deploy the billing worker from a subfolder",
        ),
        (
            "bbbb1111-2222-3333-4444-555555555555",
            root.join("alpha-old"),
            "deploy the notification service to staging",
        ),
    ];
    for (i, (id, project, text)) in projects.iter().enumerate() {
        let dir = tmp.path().join("projects").join(format!("p{i}"));
        fs::create_dir_all(&dir).unwrap();
        let jsonl = dir.join(format!("{id}.jsonl"));
        let msg = serde_json::json!({"type":"user","cwd":project,"message":{"role":"user","content":text},"timestamp":"2025-01-15T10:00:00Z","uuid":format!("u{i}")});
        fs::write(&jsonl, serde_json::to_string(&msg).unwrap()).unwrap();
        let index = serde_json::json!({
            "entries": [{
                "sessionId": id,
                "summary": text,
                "firstPrompt": text,
                "created": "2025-01-15T10:00:00Z",
                "modified": "2025-01-15T10:00:00Z",
                "messageCount": 1,
                "gitBranch": "main",
                "projectPath": project,
                "fullPath": jsonl.to_string_lossy(),
                "isSidechain": false
            }]
        });
        fs::write(
            dir.join("sessions-index.json"),
            serde_json::to_string(&index).unwrap(),
        )
        .unwrap();
    }

    // Without -L: every project appears
    let output = common::command("chat-history")
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains("3 sessions"),
        "without -L every session should appear: {stdout}"
    );

    // With -L from alpha: alpha and its subfolder, not alpha-old
    for args in [&["-L", "search", "deploy"][..], &["-L"][..]] {
        let output = common::command("chat-history")
            .args(args)
            .current_dir(&alpha_dir)
            .env("PWD", &alpha_dir)
            .env("CLAUDE_CONFIG_DIR", tmp.path())
            .env_remove("GROK_HOME")
            .env("HOME", tmp.path())
            .env("NO_COLOR", "1")
            .output()
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "command failed. stderr: {stderr}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(
            stdout.contains("authentication") && stdout.contains("billing"),
            "{args:?} from alpha should find alpha and alpha/src: {stdout}"
        );
        assert!(
            !stdout.contains("notification"),
            "{args:?} from alpha should not find alpha-old: {stdout}"
        );
    }
}

#[test]
fn mixed_sources_both_listed() {
    let tmp = TempDir::new().unwrap();
    setup_fixture(&tmp);
    setup_cursor_fixture(&tmp);
    let output = common::command("chat-history")
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains("claude"),
        "should show Claude sessions with claude tag"
    );
    assert!(
        stdout.contains("cursor"),
        "should show Cursor sessions with agent tag"
    );
    assert!(
        stdout.contains("3 sessions"),
        "should list all sessions from both sources"
    );
}

// ---------------------------------------------------------------------------
// Regression: is_noise no longer drops valid short messages (Bug #6)
// Before the fix, `is_noise` had `if text.len() < 10 { return true; }` which
// silently discarded messages like "fix ci" or "git rebase" from the search
// pipeline.  These tests prove short messages are now indexed and findable.
// ---------------------------------------------------------------------------

fn setup_short_message_fixture(tmp: &TempDir) {
    let project_dir = tmp.path().join("projects").join("-Users-test-project");
    fs::create_dir_all(&project_dir).unwrap();

    let session_id = "11111111-2222-3333-4444-555555555555";
    let jsonl_path = project_dir.join(format!("{session_id}.jsonl"));

    let messages = [
        serde_json::json!({"type":"user","cwd":"/Users/test/project","message":{"role":"user","content":"fix ci"},"timestamp":"2025-06-01T10:00:00Z","uuid":"u1"}),
        serde_json::json!({"type":"assistant","message":{"role":"assistant","content":"I'll fix the CI pipeline. The issue was a missing environment variable in the GitHub Actions workflow configuration file."},"timestamp":"2025-06-01T10:01:00Z","uuid":"u2"}),
        serde_json::json!({"type":"user","message":{"role":"user","content":"ok"},"timestamp":"2025-06-01T10:02:00Z","uuid":"u3"}),
        serde_json::json!({"type":"assistant","message":{"role":"assistant","content":"Great, the CI pipeline is now passing. All tests are green and the deployment completed successfully."},"timestamp":"2025-06-01T10:03:00Z","uuid":"u4"}),
        serde_json::json!({"type":"user","message":{"role":"user","content":"git rebase"},"timestamp":"2025-06-01T10:04:00Z","uuid":"u5"}),
        serde_json::json!({"type":"assistant","message":{"role":"assistant","content":"I'll rebase the current branch onto main to incorporate the latest changes and resolve any conflicts."},"timestamp":"2025-06-01T10:05:00Z","uuid":"u6"}),
        serde_json::json!({"type":"user","message":{"role":"user","content":"run tests"},"timestamp":"2025-06-01T10:06:00Z","uuid":"u7"}),
        serde_json::json!({"type":"assistant","message":{"role":"assistant","content":"Running the full test suite now. All 47 unit tests and 12 integration tests passed with no failures."},"timestamp":"2025-06-01T10:07:00Z","uuid":"u8"}),
    ];

    let jsonl: String = messages
        .iter()
        .map(|m| serde_json::to_string(m).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&jsonl_path, &jsonl).unwrap();
}

#[test]
fn short_message_fix_ci_is_searchable() {
    let tmp = TempDir::new().unwrap();
    setup_short_message_fixture(&tmp);
    let output = common::command("chat-history")
        .args(["search", "fix ci"])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains("CI pipeline") || stdout.contains("fix ci") || stdout.contains("fix"),
        "Short message 'fix ci' should be searchable after is_noise fix.\nGot: {stdout}"
    );
    assert!(
        !stdout.contains("No results"),
        "'fix ci' search must return results, not empty.\nGot: {stdout}"
    );
}

#[test]
fn short_message_git_rebase_is_searchable() {
    let tmp = TempDir::new().unwrap();
    setup_short_message_fixture(&tmp);
    let output = common::command("chat-history")
        .args(["search", "git rebase"])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains("rebase") || stdout.contains("git"),
        "Short message 'git rebase' should be searchable.\nGot: {stdout}"
    );
    assert!(
        !stdout.contains("No results"),
        "'git rebase' search must return results.\nGot: {stdout}"
    );
}

#[test]
fn short_message_run_tests_is_searchable() {
    let tmp = TempDir::new().unwrap();
    setup_short_message_fixture(&tmp);
    let output = common::command("chat-history")
        .args(["search", "run tests"])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains("results for") && !stdout.contains("No results"),
        "Short message 'run tests' should be searchable.\nGot: {stdout}"
    );
}

#[test]
fn short_noise_ok_does_not_pollute_unrelated_search() {
    let tmp = TempDir::new().unwrap();
    setup_short_message_fixture(&tmp);
    let output = common::command("chat-history")
        .args(["search", "webpack kubernetes", "--json"])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let data: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let count = data["count"].as_u64().unwrap_or(0);
    assert_eq!(
        count, 0,
        "Unrelated query 'webpack kubernetes' should return 0 results from short-message fixture, got {count}"
    );
}

#[test]
fn empty_and_whitespace_messages_still_filtered() {
    let tmp = TempDir::new().unwrap();
    let project_dir = tmp.path().join("projects").join("-Users-test-project");
    fs::create_dir_all(&project_dir).unwrap();

    let session_id = "22222222-3333-4444-5555-666666666666";
    let jsonl_path = project_dir.join(format!("{session_id}.jsonl"));

    let messages = [
        serde_json::json!({"type":"user","cwd":"/tmp","message":{"role":"user","content":""},"timestamp":"2025-06-01T10:00:00Z","uuid":"u1"}),
        serde_json::json!({"type":"user","message":{"role":"user","content":"   "},"timestamp":"2025-06-01T10:01:00Z","uuid":"u2"}),
        serde_json::json!({"type":"assistant","message":{"role":"assistant","content":"Hello! I'm Claude, ready to help you with anything you need today."},"timestamp":"2025-06-01T10:02:00Z","uuid":"u3"}),
    ];

    let jsonl: String = messages
        .iter()
        .map(|m| serde_json::to_string(m).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&jsonl_path, &jsonl).unwrap();

    let output = common::command("chat-history")
        .args(["search", "hello claude help", "--json"])
        .env("CLAUDE_CONFIG_DIR", tmp.path())
        .env_remove("GROK_HOME")
        .env("HOME", tmp.path())
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let data: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let count = data["count"].as_u64().unwrap_or(0);
    assert_eq!(
        count, 0,
        "Empty strings and noise patterns should still be filtered, got {count} results"
    );
}

// ---------------------------------------------------------------------------
// Cursor IDE (state.vscdb) source
// ---------------------------------------------------------------------------

/// Minimal `state.vscdb` with one sidebar chat: a header plus one user bubble.
/// Returns the directory to pass as `CURSOR_USER_DIR`.
fn setup_cursor_ide_fixture(tmp: &TempDir) -> std::path::PathBuf {
    let user = tmp.path().join("cursor-user");
    let dir = user.join("globalStorage");
    fs::create_dir_all(&dir).unwrap();
    let conn = rusqlite::Connection::open(dir.join("state.vscdb")).unwrap();
    conn.execute_batch(
        "CREATE TABLE composerHeaders (
            composerId TEXT PRIMARY KEY, workspaceId TEXT, createdAt INTEGER,
            lastUpdatedAt INTEGER, isArchived INTEGER, isSubagent INTEGER,
            recency INTEGER, checkpointAt INTEGER, value TEXT);
         CREATE TABLE cursorDiskKV (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB);",
    )
    .unwrap();
    let id = "abcd1234-0000-4000-8000-000000000001";
    let header = serde_json::json!({
        "name": "Explain the cache layer",
        "unifiedMode": "agent",
        "workspaceIdentifier": {"uri": {"fsPath": "/home/alice/src/myapp", "path": "/home/alice/src/myapp"}}
    });
    conn.execute(
        "INSERT INTO composerHeaders (composerId, createdAt, lastUpdatedAt, isSubagent, value)
         VALUES (?1, 1782941109570, 1782941109570, 0, ?2)",
        rusqlite::params![id, header.to_string()],
    )
    .unwrap();
    let bubble = serde_json::json!({
        "type": 1,
        "text": "why does the cache layer miss on warm keys",
        "bubbleId": "b1",
        "createdAt": "2026-07-01T10:00:00.000Z"
    });
    conn.execute(
        "INSERT INTO cursorDiskKV (key, value) VALUES (?1, ?2)",
        rusqlite::params![format!("bubbleId:{id}:b1"), bubble.to_string()],
    )
    .unwrap();
    user
}

fn cursor_ide_cmd(tmp: &TempDir, user: &std::path::Path) -> Command {
    let mut cmd = common::command("chat-history");
    cmd.env("CLAUDE_CONFIG_DIR", tmp.path());
    cmd.env_remove("GROK_HOME").env("HOME", tmp.path());
    cmd.env_remove("CODEX_HOME");
    cmd.env("CURSOR_USER_DIR", user);
    cmd.env("NO_COLOR", "1");
    cmd
}

#[test]
fn cursor_ide_source_lists_chat_with_usable_id() {
    let tmp = TempDir::new().unwrap();
    let user = setup_cursor_ide_fixture(&tmp);
    cursor_ide_cmd(&tmp, &user)
        .args(["--source", "cursor-ide"])
        .assert()
        .success()
        .stdout(predicate::str::contains("cursor-ide"))
        .stdout(predicate::str::contains("Explain the cache layer"))
        .stdout(predicate::str::contains("abcd1234"))
        .stdout(predicate::str::contains("/home/alice/src/myapp"));
    // The listed prefix resolves like any other id.
    cursor_ide_cmd(&tmp, &user)
        .args(["view", "abcd1234", "--plain"])
        .assert()
        .success()
        .stdout(predicate::str::contains("warm keys"));
    cursor_ide_cmd(&tmp, &user)
        .args(["find", "abcd1234"])
        .assert()
        .success()
        .stdout(predicate::str::contains("state.vscdb"));
}

#[test]
fn cursor_ide_resume_prints_sidebar_hint_instead_of_launching() {
    let tmp = TempDir::new().unwrap();
    let user = setup_cursor_ide_fixture(&tmp);
    cursor_ide_cmd(&tmp, &user)
        .args(["resume", "abcd1234"])
        .assert()
        .failure()
        .stdout(predicate::str::contains("Cursor IDE UI"))
        .stdout(predicate::str::contains("/home/alice/src/myapp"))
        .stdout(predicate::str::contains("Explain the cache layer"))
        .stdout(predicate::str::contains(
            "abcd1234-0000-4000-8000-000000000001",
        ));
}

#[test]
fn cursor_ide_search_json_reports_source_and_also_ide() {
    let tmp = TempDir::new().unwrap();
    let user = setup_cursor_ide_fixture(&tmp);
    let out = cursor_ide_cmd(&tmp, &user)
        .args(["search", "cache", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let json: serde_json::Value = serde_json::from_slice(&out).unwrap();
    let first = &json["results"][0];
    assert_eq!(first["source"], "cursor-ide");
    assert_eq!(first["also_ide"], false);
    assert_eq!(first["session_id"], "abcd1234-0000-4000-8000-000000000001");
}

// ---------------------------------------------------------------------------
// Cursor Agent transcripts: resume only through the CLI's own chat store
// ---------------------------------------------------------------------------

fn setup_cursor_agent_jsonl(tmp: &TempDir, slug: &str, id: &str) {
    let dir = tmp
        .path()
        .join(".cursor")
        .join("projects")
        .join(slug)
        .join("agent-transcripts")
        .join(id);
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join(format!("{id}.jsonl")),
        r#"{"role":"user","message":{"content":[{"type":"text","text":"probe question about caching"}]}}"#,
    )
    .unwrap();
}

#[test]
fn cursor_transcript_without_cli_store_prints_sidebar_hint() {
    let (mut cmd, tmp) = isolated_cmd();
    let id = "dddd1111-2222-4333-8444-555555555555";
    setup_cursor_agent_jsonl(&tmp, "Users-test-myapp", id);
    cmd.env("NO_COLOR", "1")
        .args(["resume", "dddd1111"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("chat store"))
        .stdout(predicate::str::contains("Cursor IDE UI"))
        .stdout(predicate::str::contains(id));
}

#[cfg(unix)]
#[test]
fn cursor_transcript_with_cli_store_resumes_in_its_workspace() {
    let (mut cmd, tmp) = isolated_cmd();
    let id = "dddd2222-2222-4333-8444-555555555555";
    setup_cursor_agent_jsonl(&tmp, "Users-test-myapp", id);
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws).unwrap();
    let store = tmp
        .path()
        .join(".cursor")
        .join("chats")
        .join("0123abcd")
        .join(id);
    fs::create_dir_all(&store).unwrap();
    let conn = rusqlite::Connection::open(store.join("store.db")).unwrap();
    conn.execute_batch("CREATE TABLE blobs (id TEXT PRIMARY KEY, data BLOB);")
        .unwrap();
    drop(conn);
    fs::write(
        store.join("meta.json"),
        format!(
            r#"{{"schemaVersion":1,"cwd":{:?},"updatedAtMs":1}}"#,
            ws.to_str().unwrap()
        ),
    )
    .unwrap();
    // A shim `agent` that only echoes how it was invoked.
    let bin = tmp.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    write_executable(
        &bin.join("agent"),
        "#!/bin/sh\necho \"SHIM agent $*\"\necho \"SHIM cwd $(pwd -P)\"\n",
    );
    cmd.env("NO_COLOR", "1")
        .env("PATH", &bin)
        .args(["resume", "dddd2222"])
        .assert()
        .success()
        .stdout(predicate::str::contains(format!(
            "SHIM agent --resume {id} --workspace {}",
            ws.display()
        )))
        .stdout(predicate::str::contains(format!(
            "SHIM cwd {}",
            ws.canonicalize().unwrap().display()
        )));
}

fn claude_record(id: &str, cwd: &str, timestamp: &str, text: &str) -> String {
    serde_json::json!({
        "type": "user", "sessionId": id, "cwd": cwd, "timestamp": timestamp,
        "uuid": format!("u-{timestamp}"),
        "message": {"role": "user", "content": text}
    })
    .to_string()
        + "\n"
}

#[test]
fn a_directory_named_like_a_transcript_does_not_hang_listing() {
    let (mut cmd, tmp) = isolated_cmd();
    let project = tmp.path().join("projects/-work-demo");
    let id = "abcd0000-1111-2222-3333-444444444444";
    fs::create_dir_all(project.join(id).join("subagents/agent-x.jsonl")).unwrap();
    fs::create_dir_all(project.join("ffff0000-1111-2222-3333-444444444444.jsonl")).unwrap();
    fs::write(
        project.join(format!("{id}.jsonl")),
        claude_record(id, "/work/demo", "2026-11-01T10:00:00Z", "list my sessions"),
    )
    .unwrap();
    cmd.args(["--sidechains", "-v"])
        .env("NO_COLOR", "1")
        .timeout(std::time::Duration::from_secs(20))
        .assert()
        .success()
        .stdout(predicate::str::contains(id));
}

#[test]
fn a_claude_session_lists_on_the_local_day_it_started() {
    let tmp = TempDir::new().unwrap();
    let project = tmp.path().join("projects/-work-demo");
    fs::create_dir_all(&project).unwrap();
    let id = "abcd0000-1111-2222-3333-555555555555";
    // 19:10 UTC on Oct 31 is 00:40 on Nov 1 in India. The file itself was
    // written today, which is neither day.
    fs::write(
        project.join(format!("{id}.jsonl")),
        claude_record(id, "/work/demo", "2026-10-31T19:10:00Z", "late night start"),
    )
    .unwrap();
    let list = |tz: &str, day: &str| {
        let output = common::command("chat-history")
            .args(["--from", day, "--to", day, "-v"])
            .env("CLAUDE_CONFIG_DIR", tmp.path())
            .env_remove("GROK_HOME")
            .env("HOME", tmp.path())
            .env_remove("CODEX_HOME")
            .env("TZ", tz)
            .env("NO_COLOR", "1")
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap().contains(id)
    };
    assert!(list("Asia/Kolkata", "2026-11-01"));
    assert!(!list("Asia/Kolkata", "2026-10-31"));
    assert!(list("UTC", "2026-10-31"));
    assert!(!list("UTC", "2026-11-01"));
}
