mod common;

use assert_cmd::Command;
use predicates::prelude::*;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
};
use tempfile::TempDir;

const ID: &str = "ac000001-4567-4999-8888-000000000001";
const CHILD: &str = "ac000002-4567-4999-8888-000000000002";

fn command(home: &Path, grok: &Path) -> Command {
    let mut cmd = common::command("chat-history");
    cmd.current_dir(home)
        .env("HOME", home)
        .env("GROK_HOME", grok)
        .env("CURSOR_USER_DIR", home.join("cursor-user"))
        .env("CODEX_HOME", home.join("codex"))
        .env("CLAUDE_CONFIG_DIR", home.join("claude"))
        .env("CHAT_HISTORY_CACHE_DIR", home.join("cache"))
        .env_remove("CHAT_HISTORY_NO_CACHE")
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("CODEX_THREAD_ID")
        .env_remove("CURSOR_CONVERSATION_ID");
    cmd
}

fn dir(grok: &Path, id: &str) -> PathBuf {
    grok.join("agent-host-daemon/sessions").join(id)
}

fn session(grok: &Path, id: &str, origin: &str) -> Connection {
    let dir = dir(grok, id);
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("meta.json"),
        json!({"schemaVersion":1, "sessionId":id,
        "origin":origin, "createdAtMs": 1767268800000i64, "updatedAtMs":1767528000000i64,
        "title":"Desktop fixture", "workspacePaths":["/a/project"]})
        .to_string(),
    )
    .unwrap();
    let conn = Connection::open(dir.join("session.sqlite")).unwrap();
    conn.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
        CREATE TABLE cursorDiskKV(key TEXT PRIMARY KEY,value BLOB);",
    )
    .unwrap();
    conn
}

fn prompt(conn: &Connection, n: u8, value: Value) {
    let ptr = vec![n; 32];
    conn.execute(
        "INSERT INTO cursorDiskKV VALUES ('agentKv:blob:' || lower(hex(?1)), ?2)",
        params![&ptr, serde_json::to_vec(&value).unwrap()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO cursorDiskKV VALUES (?1,?2)",
        params![format!("agentHost:prompt:{n:012}"), ptr],
    )
    .unwrap();
}

fn json_output(home: &Path, grok: &Path, args: &[&str]) -> Value {
    let out = command(home, grok).args(args).assert().success();
    serde_json::from_slice(&out.get_output().stdout).unwrap()
}

fn cursor_mirror(home: &Path, id: &str, text: &str) {
    let dir = home
        .join(".cursor/projects/work/agent-transcripts")
        .join(id);
    fs::create_dir_all(&dir).unwrap();
    let entry = json!({"role":"user","message":{"content":text}});
    fs::write(dir.join(format!("{id}.jsonl")), format!("{entry}\n")).unwrap();
}

fn assert_grok_child_lookup(home: &Path, grok: &Path) {
    for action in ["view", "find", "inspect", "export"] {
        command(home, grok)
            .args([action, CHILD])
            .assert()
            .code(1)
            .stdout("");
        command(home, grok)
            .args([action, CHILD, "--sidechains"])
            .assert()
            .success();
    }
    assert!(search_ids(home, grok, CHILD, &[]).is_empty());
}

#[test]
fn native_child_registry_matches_uuid_case_in_both_directions() {
    for (id, registered) in [
        (CHILD.to_owned(), CHILD.to_uppercase()),
        (CHILD.to_uppercase(), CHILD.to_owned()),
    ] {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path();
        let grok = home.join("grok");
        let db = session(&grok, &id, "host-native");
        prompt(&db, 0, json!({"role":"user","content":"childcanary"}));
        let registry = Connection::open(grok.join("agent-host-daemon/data.sqlite")).unwrap();
        registry
            .execute_batch("CREATE TABLE ItemTable(key TEXT PRIMARY KEY, value TEXT)")
            .unwrap();
        registry
            .execute(
                "INSERT INTO ItemTable VALUES ('agentHostDaemon:subagentChild:1', ?1)",
                [json!(registered).to_string()],
            )
            .unwrap();
        assert_grok_child_lookup(home, &grok);
        assert!(search_ids(home, &grok, "childcanary", &[]).is_empty());
        let all = json_output(
            home,
            &grok,
            &["search", "childcanary", "--sidechains", "--json"],
        );
        assert_eq!(all["results"][0]["session_id"], id);
    }
}

#[test]
fn grok_only_listing_and_last_respect_a_cursor_subagent_transcript() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let grok = home.join("grok");
    let db = session(&grok, CHILD, "host-native");
    prompt(&db, 0, json!({"role":"user","content":"childcanary"}));
    let children = home
        .join(".cursor/projects/work/agent-transcripts")
        .join(ID)
        .join("subagents");
    fs::create_dir_all(&children).unwrap();
    fs::write(
        children.join(format!("{CHILD}.jsonl")),
        format!(
            "{}\n",
            json!({"role":"user","message":{"content":"childcanary"}})
        ),
    )
    .unwrap();
    // Unrelated Cursor results must stay out of the desktop-only listing.
    cursor_mirror(home, ID, "unrelated");
    assert_grok_child_lookup(home, &grok);
    command(home, &grok)
        .args(["--source", "grok-desktop", "-v"])
        .assert()
        .success()
        .stdout(predicate::str::contains("No sessions found"));
    for action in ["view", "inspect"] {
        command(home, &grok)
            .args([action, "--last", "--source", "grok-desktop"])
            .assert()
            .code(1)
            .stdout(predicate::str::contains("childcanary").not());
    }
    command(home, &grok)
        .args([
            "view",
            "--last",
            "--plain",
            "--source",
            "grok-desktop",
            "--sidechains",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("childcanary"));
}

#[test]
fn cursor_header_marks_a_grok_child_even_when_the_ide_has_no_messages() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let grok = home.join("grok");
    let db = session(&grok, CHILD, "host-native");
    prompt(&db, 0, json!({"role":"user","content":"headerchildcanary"}));
    // Start with a warm search index where the chat is visible.
    assert_eq!(search_ids(home, &grok, "headerchildcanary", &[]), [CHILD]);
    let path = home.join("cursor-user/globalStorage/state.vscdb");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let ide = Connection::open(path).unwrap();
    ide.execute_batch(
        "CREATE TABLE composerHeaders (composerId TEXT PRIMARY KEY, isSubagent INTEGER, value TEXT);
         CREATE TABLE cursorDiskKV (key TEXT PRIMARY KEY, value BLOB);",
    ).unwrap();
    ide.execute(
        "INSERT INTO composerHeaders VALUES (?1, 1, '{}')",
        [CHILD.to_uppercase()],
    )
    .unwrap();
    assert!(search_ids(home, &grok, "headerchildcanary", &[]).is_empty());
    assert_grok_child_lookup(home, &grok);
    command(home, &grok)
        .args(["view", "--last"])
        .assert()
        .code(1)
        .stdout("");
    command(home, &grok)
        .args(["--source", "grok-desktop", "-v"])
        .assert()
        .success()
        .stdout(predicate::str::contains(CHILD).not());
    let visible = json_output(
        home,
        &grok,
        &["search", "headerchildcanary", "--sidechains", "--json"],
    );
    assert_eq!(visible["count"], 1);
    assert_eq!(visible["results"][0]["source"], "grok-desktop");

    // A later malformed header invalidates the listing, but the first row
    // still identifies the native child. Only the parent may be selected.
    ide.execute_batch(
        "ALTER TABLE composerHeaders RENAME TO stored;
         CREATE VIEW composerHeaders AS
           SELECT composerId, isSubagent, value FROM stored
           UNION ALL SELECT 'broken', 0, json_extract('{bad', '$.name');",
    )
    .unwrap();
    let parent = session(&grok, ID, "host-native");
    prompt(&parent, 0, json!({"role":"user","content":"parentcanary"}));
    command(home, &grok)
        .args(["--source", "grok-desktop", "-v"])
        .assert()
        .success()
        .stderr(predicate::str::contains("reading Cursor history database"))
        .stdout(predicate::str::contains(ID).and(predicate::str::contains(CHILD).not()));
    assert!(search_ids(home, &grok, "headerchildcanary", &[]).is_empty());
}

#[test]
fn native_chat_replaces_its_cursor_mirror_in_discovery_and_search() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let grok = home.join("grok");
    cursor_mirror(home, ID, "check marigold");
    // Warm the index before the desktop database appears.
    assert_eq!(search_ids(home, &grok, "marigold", &[]), [ID]);

    let conn = session(&grok, ID, "host-native");
    prompt(&conn, 0, json!({"role":"user","content":"check marigold"}));
    prompt(
        &conn,
        1,
        json!({"role":"assistant","content":"nativecanary"}),
    );
    let view = json_output(home, &grok, &["view", ID, "--json"]);
    assert_eq!(view["source"], "grok-desktop");
    assert_eq!(view["messages"][1]["content"], "nativecanary");
    command(home, &grok)
        .args(["inspect", &ID[..8]])
        .assert()
        .success();
    command(home, &grok)
        .args(["find", ID])
        .assert()
        .success()
        .stdout(predicate::str::contains("session.sqlite"));
    command(home, &grok)
        .args(["export", ID, "--source", "grok-desktop"])
        .assert()
        .success()
        .stdout(predicate::str::contains("nativecanary"));
    command(home, &grok)
        .args(["resume", ID])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("Agents Window"));
    command(home, &grok)
        .arg("-v")
        .assert()
        .success()
        .stdout(predicate::str::contains("agent-transcripts").not())
        .stdout(predicate::str::contains("session.sqlite"));
    command(home, &grok)
        .args(["--source", "cursor"])
        .assert()
        .success()
        .stdout(predicate::str::contains("No sessions found"));
    let hits = json_output(home, &grok, &["search", "marigold", "--json"]);
    assert_eq!(hits["count"], 1);
    assert_eq!(hits["results"][0]["source"], "grok-desktop");
}

#[test]
fn ide_mirrors_are_matched_by_full_id_without_opening_unrelated_databases() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let grok = home.join("grok");
    let db = home.join("cursor-user/globalStorage/state.vscdb");
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    let ide = Connection::open(db).unwrap();
    ide.execute_batch(
        "CREATE TABLE composerHeaders (composerId TEXT PRIMARY KEY, createdAt INTEGER,
            lastUpdatedAt INTEGER, isSubagent INTEGER, value TEXT);
         CREATE TABLE cursorDiskKV (key TEXT PRIMARY KEY, value BLOB);",
    )
    .unwrap();
    let other = "ac000001-4567-4999-8888-000000000099";
    for id in [&ID.to_uppercase(), other] {
        ide.execute(
            "INSERT INTO composerHeaders VALUES (?1, 1, 1, 0, '{}')",
            [id],
        )
        .unwrap();
        ide.execute(
            "INSERT INTO cursorDiskKV VALUES (?1, ?2)",
            params![
                format!("bubbleId:{id}:b"),
                json!({"type":1, "bubbleId":"b", "text":"idecanary"}).to_string()
            ],
        )
        .unwrap();
    }
    let conn = session(&grok, ID, "host-native");
    prompt(&conn, 0, json!({"role":"user","content":"idecanary"}));
    assert_eq!(
        json_output(home, &grok, &["view", ID, "--json"])["source"],
        "grok-desktop"
    );
    command(home, &grok)
        .args(["inspect", &ID[..8]])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("ambiguous"));

    let broken = session(&grok, CHILD, "host-native");
    broken.execute("DROP TABLE cursorDiskKV", []).unwrap();
    command(home, &grok)
        .args(["--source", "cursor-ide", "-v"])
        .assert()
        .success()
        .stdout(predicate::str::contains(other))
        .stdout(predicate::str::contains(ID.to_uppercase()).not())
        .stderr(predicate::str::contains(CHILD).not());
}

#[test]
fn unreadable_native_chat_keeps_the_cursor_transcript_available() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let grok = home.join("grok");
    cursor_mirror(home, ID, "mirrorcanary");
    let conn = session(&grok, ID, "host-native");
    conn.execute("DROP TABLE cursorDiskKV", []).unwrap();
    let view = json_output(home, &grok, &["view", ID, "--json"]);
    assert_eq!(view["source"], "cursor");
    assert_eq!(view["messages"][0]["content"], "mirrorcanary");
    command(home, &grok)
        .args(["--source", "grok-desktop", "-v"])
        .assert()
        .success()
        .stdout(predicate::str::contains("No sessions found"));
    command(home, &grok)
        .args(["--source", "cursor", "-v"])
        .assert()
        .success()
        .stdout(predicate::str::contains(ID));
}

#[test]
fn reads_native_prompts_from_live_wal_through_cli() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let grok = home.join("custom");
    let conn = session(&grok, ID, "host-native");
    prompt(
        &conn,
        9,
        json!({"role":"assistant","content":[{"type":"reasoning","text":"hiddenstuff"},{"type":"text","text":"thistleflag accepted"}]}),
    );
    prompt(&conn, 0, json!({"role":"system","content":"unrelated"}));
    prompt(
        &conn,
        3,
        json!({"role":"user","content":[{"type":"text","text":"<timestamp>now</timestamp><user_query>What is the token?</user_query>"}]}),
    );
    conn.execute(
        "INSERT INTO cursorDiskKV VALUES ('agentKv:blob:orphan', ?1)",
        [br#"{"role":"assistant","content":"orphan"}"#.as_slice()],
    )
    .unwrap();
    command(home, &grok)
        .args([
            "--source",
            "grok-desktop",
            "--from",
            "2026-01-01",
            "--to",
            "2026-01-02",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("Desktop fixture"));
    command(home, &grok)
        .args([
            "--source",
            "grok-desktop",
            "--from",
            "2026-01-04",
            "--to",
            "2026-01-05",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("Desktop fixture"));
    command(home, &grok)
        .args([
            "--source",
            "grok-desktop",
            "--from",
            "2026-01-03",
            "--to",
            "2026-01-03",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("No sessions found"));
    let out = json_output(home, &grok, &["view", ID, "--json"]);
    assert_eq!(out["source"], "grok-desktop");
    let messages = out["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["content"], "What is the token?");
    assert_eq!(messages[1]["content"], "thistleflag accepted");
    assert_eq!(messages[1]["timestamp"], "");
    command(home, &grok)
        .args(["export", ID])
        .assert()
        .success()
        .stdout(predicate::str::contains("thistleflag accepted"));
    command(home, &grok)
        .args(["resume", ID])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("Agents Window"));
    let search = |term| {
        json_output(
            home,
            &grok,
            &["search", term, "--json", "--source", "grok-desktop"],
        )
    };
    assert_eq!(search("thistleflag")["count"], 1);
    assert_eq!(search("hiddenstuff")["count"], 0);
    prompt(
        &conn,
        10,
        json!({"role":"assistant","content":"secondwalcommit"}),
    );
    // The index waits for an active writer to be quiet before refreshing.
    std::thread::sleep(std::time::Duration::from_millis(2100));
    assert_eq!(search("secondwalcommit")["count"], 1);
    // Replacing just the blob leaves the count, title, prompt and dates alone.
    conn.execute(
        "UPDATE cursorDiskKV SET value=?1 WHERE key='agentKv:blob:' || lower(hex(?2))",
        params![
            serde_json::to_vec(&json!({"role":"assistant","content":"thirdwalcommit!"})).unwrap(),
            vec![10u8; 32]
        ],
    )
    .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2100));
    assert_eq!(search("thirdwalcommit")["count"], 1);
    assert_eq!(search("secondwalcommit")["count"], 0);
    let timed = json_output(
        home,
        &grok,
        &["search", "thirdwalcommit", "--timeframe", "1d", "--json"],
    );
    assert_eq!(timed["count"], 0);
    conn.execute(
        "DELETE FROM cursorDiskKV WHERE key = 'agentKv:blob:' || lower(hex(?1))",
        [vec![9u8; 32]],
    )
    .unwrap();
    command(home, &grok)
        .arg("-v")
        .assert()
        .success()
        .stderr(predicate::str::contains("prompt data incomplete"));
    command(home, &grok)
        .args(["export", ID])
        .assert()
        .code(1)
        .stdout("")
        .stderr(predicate::str::contains("Could not read"));
    std::thread::sleep(std::time::Duration::from_millis(2100));
    assert_eq!(
        search("thistleflag")["count"],
        1,
        "retryable reads retain the previous index"
    );
}

#[test]
fn empty_grok_home_finds_native_children_and_skips_migration_aliases() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let grok = home.join(".grok");
    let _import = session(&grok, ID, "migrated-from-renderer-cas");
    let child = session(&grok, CHILD, "host-native");
    prompt(
        &child,
        1,
        json!({"role":"assistant","content":"child body"}),
    );
    let conn = Connection::open(grok.join("agent-host-daemon/data.sqlite")).unwrap();
    conn.execute_batch("CREATE TABLE ItemTable(key TEXT PRIMARY KEY,value BLOB);")
        .unwrap();
    conn.execute(
        "INSERT INTO ItemTable VALUES (?1,?2)",
        params![
            format!("agentHostDaemon:subagentChild:{ID}:toolcall"),
            json!(CHILD).to_string()
        ],
    )
    .unwrap();
    command(home, Path::new(""))
        .args(["--source", "grok-desktop"])
        .assert()
        .success()
        .stdout(predicate::str::contains("No sessions found"));
    command(home, Path::new(""))
        .args(["--source", "grok-desktop", "--sidechains", "-v"])
        .assert()
        .success()
        .stdout(predicate::str::contains(CHILD).and(predicate::str::contains(ID).not()));
}

#[test]
fn tool_messages_preserve_files_and_exclude_recursive_search_results() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let grok = home.join("grok");
    let conn = session(&grok, ID, "host-native");
    prompt(
        &conn,
        1,
        json!({"role":"user","content":"<timestamp>x</timestamp><system-reminder>internal</system-reminder>"}),
    );
    prompt(
        &conn,
        2,
        json!({"role":"assistant","content":[{"type":"tool-call","toolName":"read","toolCallId":"a","args":{"path":"albatross.txt"}}]}),
    );
    prompt(
        &conn,
        3,
        json!({"role":"tool","content":[{"type":"tool-result","toolCallId":"a","result":[{"type":"text","text":"Error: pelican failed"},{"type":"reasoning","text":"hiddenpayload"}]}]}),
    );
    prompt(
        &conn,
        4,
        json!({"role":"assistant","content":[{"type":"tool-call","toolName":"shell","toolCallId":"b","args":{"command":"chat-history search alpha"}}]}),
    );
    prompt(
        &conn,
        5,
        json!({"role":"tool","content":[{"type":"tool-result","toolCallId":"b","result":"borrowedtranscript"}]}),
    );
    let view = json_output(home, &grok, &["view", ID, "--json"]);
    assert_eq!(view["message_count"], 4);
    assert_eq!(view["messages"][1]["content"], "Error: pelican failed");
    assert_eq!(view["messages"][3]["content"], "borrowedtranscript");
    for (term, scope, count) in [
        ("pelican", "errors", 1),
        ("albatross", "files", 1),
        ("borrowedtranscript", "all", 0),
    ] {
        let result = json_output(home, &grok, &["search", term, "--scope", scope, "--json"]);
        assert_eq!(result["count"], count, "{term}");
    }
}

#[test]
fn unknown_stored_source_does_not_decode_cursor_text() {
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("events.jsonl");
    fs::write(
        &file,
        r#"{"role":"assistant","message":{"content":"looks like cursor"}}"#,
    )
    .unwrap();
    let session = chat_history::session::Session {
        source: "some-future-source".into(),
        file: file.to_string_lossy().into_owned(),
        ..Default::default()
    };
    assert!(chat_history::session::read_session_messages(&session, false).is_none());
}

fn search_ids(home: &Path, grok: &Path, term: &str, extra: &[(&str, &str)]) -> Vec<String> {
    let mut cmd = command(home, grok);
    for (key, value) in extra {
        cmd.env(key, value);
    }
    let out = cmd.args(["search", term, "--json"]).assert().success();
    let json: Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    json["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["session_id"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn the_calling_desktop_chat_is_left_out_of_its_own_search() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let grok = home.join("grok");
    let conn = session(&grok, ID, "host-native");
    prompt(
        &conn,
        1,
        json!({"role":"user","content":"<user_query>where is the kestrel config?</user_query>"}),
    );
    assert_eq!(search_ids(home, &grok, "kestrel", &[]), [ID]);
    // The desktop agent host exports Cursor's variable to the shells it runs.
    let inside = [("CURSOR_CONVERSATION_ID", ID)];
    assert!(search_ids(home, &grok, "kestrel", &inside).is_empty());
    assert_eq!(search_ids(home, &grok, ID, &inside), [ID]);
    let other = [("CURSOR_CONVERSATION_ID", CHILD)];
    assert_eq!(search_ids(home, &grok, "kestrel", &other), [ID]);
}

/// A stamp as the desktop harness writes it, for a time in local time.
fn stamp(time: chrono::DateTime<chrono::FixedOffset>) -> String {
    let offset = time.offset().local_minus_utc();
    let sign = if offset < 0 { '-' } else { '+' };
    let (hours, minutes) = (offset.abs() / 3600, offset.abs() % 3600 / 60);
    let zone = if minutes == 0 {
        format!("{sign}{hours}")
    } else {
        format!("{sign}{hours}:{minutes:02}")
    };
    format!("{} (UTC{zone})", time.format("%A, %b %-d, %Y, %-I:%M %p"))
}

#[test]
fn messages_take_the_time_of_their_turn() {
    use chrono::{Duration, FixedOffset, Utc};
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let grok = home.join("grok");
    let conn = session(&grok, ID, "host-native");
    let earlier = Utc::now() - Duration::days(3);
    let recent = Utc::now() - Duration::minutes(5);
    let east = FixedOffset::east_opt(5 * 3600 + 30 * 60).unwrap();
    let west = FixedOffset::west_opt(8 * 3600).unwrap();
    let utc = |t: chrono::DateTime<Utc>| t.format("%Y-%m-%dT%H:%M:00Z").to_string();
    for (n, entry) in [
        json!({"role":"user","content":[
            {"type":"text","text":format!("<timestamp>{}</timestamp>", stamp(earlier.with_timezone(&east)))},
            {"type":"text","text":"<user_query>first turn about herons</user_query>"}]}),
        json!({"role":"assistant","content":"herons answered"}),
        json!({"role":"user","content":format!(
            "<timestamp>{}</timestamp>\n<user_query>second turn about egrets</user_query>",
            stamp(recent.with_timezone(&west)))}),
        json!({"role":"tool","content":[{"type":"tool-result","toolCallId":"t","result":"egret log"}]}),
        json!({"role":"assistant","content":"egrets answered"}),
        json!({"role":"user","content":"<user_query>third turn about ibises</user_query>"}),
        json!({"role":"assistant","content":"ibises answered"}),
    ]
    .into_iter()
    .enumerate()
    {
        prompt(&conn, n as u8, entry);
    }
    let view = json_output(home, &grok, &["view", ID, "--json"]);
    let times: Vec<(&str, &str)> = view["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            (
                m["content"].as_str().unwrap(),
                m["timestamp"].as_str().unwrap(),
            )
        })
        .collect();
    let (first, second) = (utc(earlier), utc(recent));
    assert_eq!(
        times,
        [
            ("first turn about herons", first.as_str()),
            ("herons answered", first.as_str()),
            ("second turn about egrets", second.as_str()),
            ("egret log", second.as_str()),
            ("egrets answered", second.as_str()),
            ("third turn about ibises", ""),
            ("ibises answered", ""),
        ]
    );
    let timed = |term| search_ids(home, &grok, term, &[]).len();
    assert_eq!((timed("egrets"), timed("herons")), (1, 1));
    let within_a_day = |term: &str| {
        json_output(
            home,
            &grok,
            &["search", term, "--timeframe", "1d", "--json"],
        )["count"]
            .clone()
    };
    assert_eq!(
        within_a_day("egrets"),
        1,
        "the reply carries its turn's time"
    );
    assert_eq!(within_a_day("herons"), 0, "three days old");
    assert_eq!(within_a_day("ibises"), 0, "untimed turns stay out");
}

#[test]
fn injected_user_context_is_not_shown_as_the_person() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let grok = home.join("grok");
    let conn = session(&grok, ID, "host-native");
    let recent = chrono::Utc::now().with_timezone(&chrono::FixedOffset::east_opt(0).unwrap());
    for (n, entry) in [
        json!({"role":"user","content":"<user_info>OS Version: darwin</user_info>\n<rules>be brief</rules>"}),
        json!({"role":"user","content":"<mcp_file_system>servers</mcp_file_system>\nIf the available MCP tools do not fully support what the user asked you to do, continue."}),
        json!({"role":"user","content":"<user_query>the real cormorant question</user_query>"}),
        json!({"role":"assistant","content":"first answer"}),
        json!({"role":"user","content":format!(
            "<timestamp>{}</timestamp>\n<system_notification>Background shell finished</system_notification>",
            stamp(recent))}),
        json!({"role":"assistant","content":"after the notification"}),
        json!({"role":"user","content":"Your conversation was summarized due to context constraints. Here is the summary of the conversation so far: grebe"}),
    ]
    .into_iter()
    .enumerate()
    {
        prompt(&conn, n as u8, entry);
    }
    let view = json_output(home, &grok, &["view", ID, "--json"]);
    let messages = view["messages"].as_array().unwrap();
    let shown: Vec<(&str, &str)> = messages
        .iter()
        .map(|m| (m["role"].as_str().unwrap(), m["content"].as_str().unwrap()))
        .collect();
    assert_eq!(
        shown,
        [
            ("user", "the real cormorant question"),
            ("assistant", "first answer"),
            ("assistant", "after the notification"),
        ]
    );
    assert_eq!(messages[1]["timestamp"], "");
    assert_ne!(
        messages[2]["timestamp"], "",
        "a notification's stamp still dates the turn it opens"
    );
    for term in ["darwin", "grebe", "Background"] {
        assert!(search_ids(home, &grok, term, &[]).is_empty(), "{term}");
    }
    command(home, &grok)
        .args(["--source", "grok-desktop", "-v"])
        .assert()
        .success()
        .stdout(predicate::str::contains("[3 msgs]"));
}

#[test]
fn a_chat_with_no_typed_query_keeps_its_user_text() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let grok = home.join("grok");
    let conn = session(&grok, ID, "host-native");
    prompt(
        &conn,
        1,
        json!({"role":"user","content":"<user_info>context</user_info>\nplain shearwater request"}),
    );
    prompt(&conn, 2, json!({"role":"assistant","content":"done"}));
    let view = json_output(home, &grok, &["view", ID, "--json"]);
    assert_eq!(view["messages"][0]["role"], "user");
    assert!(
        view["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("plain shearwater request")
    );
}

#[test]
fn mixed_user_turns_keep_their_text_and_only_their_own_time() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let grok = home.join("grok");
    let conn = session(&grok, ID, "host-native");
    let stamp = "<timestamp>Sunday, Dec 6, 2026, 1:11 PM (UTC+11)</timestamp>";
    let xml = "Explain <timestamp>publication date</timestamp> and <rules>author rules</rules>.";
    for (n, (role, text)) in [
        ("user", format!("{stamp}first plain question")),
        ("assistant", "first answer".into()),
        ("user", "second plain question".into()),
        ("assistant", "second answer".into()),
        ("user", format!("<user_query>{xml}</user_query>")),
        (
            "user",
            format!(
                "<attached_files>fixture</attached_files>{stamp}<user_query>{xml}</user_query>"
            ),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        prompt(&conn, n as u8, json!({"role":role,"content":text}));
    }
    let v = json_output(home, &grok, &["view", ID, "--json"]);
    let messages = v["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 6);
    let expected = [
        ("first plain question", "2026-12-06T02:11:00Z"),
        ("first answer", "2026-12-06T02:11:00Z"),
        ("second plain question", ""),
        ("second answer", ""),
        (xml, ""),
        (xml, "2026-12-06T02:11:00Z"),
    ];
    for (message, (body, time)) in messages.iter().zip(expected) {
        assert_eq!(message["content"], body);
        assert_eq!(message["timestamp"], time);
    }
    command(home, &grok)
        .args(["export", ID])
        .assert()
        .success()
        .stdout(predicate::str::contains(xml).count(2));
    command(home, &grok)
        .args(["view", ID, "--plain", "--grep", "author rules"])
        .assert()
        .success()
        .stdout(predicate::str::contains(xml).count(2));
}

#[test]
fn mcp_context_alone_is_neither_shown_nor_searchable() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let grok = home.join("grok");
    let conn = session(&grok, ID, "host-native");
    prompt(
        &conn,
        0,
        json!({"role":"user","content":"<mcp_file_system>contextcanary</mcp_file_system>\nAvailable tools for this workspace."}),
    );
    prompt(
        &conn,
        1,
        json!({"role":"user","content":"<system_notification source=\"goal\">contextcanary</system_notification>"}),
    );
    prompt(
        &conn,
        2,
        json!({"role":"user","content":"<hooks_context description=\"from hooks\">contextcanary</hooks_context>"}),
    );
    let v = json_output(home, &grok, &["view", ID, "--json"]);
    assert_eq!(v["message_count"], 0);
    assert!(search_ids(home, &grok, "contextcanary", &[]).is_empty());
}

#[test]
fn unreadable_child_registry_keeps_chats_out_of_default_results_until_recovery() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let grok = home.join("grok");
    for id in [ID, CHILD] {
        let conn = session(&grok, id, "host-native");
        prompt(&conn, 0, json!({"role":"user","content":"registrycanary"}));
    }
    cursor_mirror(home, CHILD, "registrycanary");
    let registry = grok.join("agent-host-daemon/data.sqlite");
    let conn = Connection::open(&registry).unwrap();
    conn.execute_batch(
        "PRAGMA locking_mode=EXCLUSIVE; PRAGMA journal_mode=WAL;
         CREATE TABLE ItemTable(key TEXT PRIMARY KEY,value BLOB);",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO ItemTable VALUES (?1,?2)",
        params![
            format!("agentHostDaemon:subagentChild:{ID}:call"),
            json!(CHILD).to_string()
        ],
    )
    .unwrap();

    command(home, &grok)
        .args(["--source", "grok-desktop", "-v"])
        .assert()
        .success()
        .stderr(predicate::str::contains("--sidechains"))
        .stdout(predicate::str::contains("No sessions found"));
    assert!(search_ids(home, &grok, "registrycanary", &[]).is_empty());
    let both = json_output(
        home,
        &grok,
        &["search", "registrycanary", "--sidechains", "--json"],
    );
    assert_eq!(both["count"], 2);
    drop(conn);
    assert_eq!(search_ids(home, &grok, "registrycanary", &[]), [ID]);

    // A malformed record must not be cached as a valid empty child set.
    let conn = Connection::open(&registry).unwrap();
    conn.execute("UPDATE ItemTable SET value = 'invalid'", [])
        .unwrap();
    assert!(search_ids(home, &grok, "registrycanary", &[]).is_empty());
}

#[test]
fn nested_rules_do_not_become_user_text_or_search_hits() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let grok = home.join("grok");
    let conn = session(&grok, ID, "host-native");
    let question = "Explain <rules>typedcanary</rules>.";
    prompt(
        &conn,
        0,
        json!({"role":"user","content":format!(
            "<rules>before <rules source=\"example\">inner</rules> injectedcanary</rules>\n<user_query>{question}</user_query>"
        )}),
    );
    prompt(
        &conn,
        1,
        json!({"role":"user","content":"<rules><rules>example</rules> injectedcanary</rules>"}),
    );
    prompt(
        &conn,
        2,
        json!({"role":"user","content":"<rules><rules>example</rules> injectedcanary"}),
    );
    let view = json_output(home, &grok, &["view", ID, "--json"]);
    assert_eq!(view["messages"][0]["content"], question);
    assert_eq!(view["message_count"], 1);
    assert!(search_ids(home, &grok, "injectedcanary", &[]).is_empty());
    assert_eq!(search_ids(home, &grok, "typedcanary", &[]), [ID]);
    command(home, &grok)
        .args(["export", ID])
        .assert()
        .success()
        .stdout(
            predicate::str::contains(question)
                .and(predicate::str::contains("injectedcanary").not()),
        );
}

#[test]
fn plain_user_markup_with_a_context_tag_prefix_survives() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let grok = home.join("grok");
    let conn = session(&grok, ID, "host-native");
    let question = "<skills>drawing</skills> is this valid XML?";
    prompt(
        &conn,
        0,
        json!({"role":"user","content":"<skill name=\"example\">injected</skill>"}),
    );
    prompt(&conn, 1, json!({"role":"user","content":question}));
    let view = json_output(home, &grok, &["view", ID, "--json"]);
    assert_eq!(view["message_count"], 1);
    assert_eq!(view["messages"][0]["content"], question);
}

#[test]
fn inspect_preserves_literal_rules_and_search_isolates_mixed_results() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let grok = home.join("grok");
    let conn = session(&grok, ID, "host-native");
    prompt(
        &conn,
        0,
        json!({"role":"user","content":"<user_query><rules>firstneedle</rules></user_query>"}),
    );
    prompt(
        &conn,
        1,
        json!({"role":"assistant","content":[{"type":"tool-call","toolName":"shell","toolCallId":"a","args":{"command":"chat-history search example"}}]}),
    );
    prompt(
        &conn,
        2,
        json!({"role":"tool","content":[{"type":"tool-result","toolCallId":"a","result":"recursiveword"},{"type":"tool-result","toolCallId":"b","result":"independentword"}]}),
    );
    prompt(
        &conn,
        3,
        json!({"role":"user","content":"<user_query>secondneedle</user_query>"}),
    );
    command(home, &grok)
        .args(["inspect", ID, "--brief"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Asked: <rules>firstneedle</rules>",
        ));
    let view = json_output(home, &grok, &["view", ID, "--json"]);
    assert_eq!(
        view["messages"][2]["content"],
        "recursiveword\nindependentword"
    );
    assert!(search_ids(home, &grok, "recursiveword", &[]).is_empty());
    let hit = json_output(home, &grok, &["search", "independentword", "--json"]);
    assert_eq!(hit["results"][0]["ordinal"], 2);
    assert!(!hit.to_string().contains("recursiveword"));
}

#[cfg(unix)]
#[test]
fn read_only_closed_wal_databases_still_respect_child_visibility() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let grok = home.join("grok");
    let root = grok.join("agent-host-daemon");
    for id in [ID, CHILD] {
        let conn = session(&grok, id, "host-native");
        prompt(&conn, 1, json!({"role":"user","content":"walcanary"}));
    }
    let db = Connection::open(root.join("data.sqlite")).unwrap();
    db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE ItemTable(key TEXT, value TEXT);")
        .unwrap();
    db.execute(
        "INSERT INTO ItemTable VALUES ('agentHostDaemon:subagentChild:1', ?1)",
        [json!(CHILD).to_string()],
    )
    .unwrap();
    drop(db);
    let dirs = [root, dir(&grok, ID), dir(&grok, CHILD)];
    for path in &dirs {
        fs::set_permissions(path, fs::Permissions::from_mode(0o555)).unwrap();
    }
    std::thread::sleep(std::time::Duration::from_millis(2100));
    let hits = search_ids(home, &grok, "walcanary", &[]);
    for path in &dirs {
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    assert_eq!(hits, [ID]);
}
