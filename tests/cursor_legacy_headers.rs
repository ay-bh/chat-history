//! Cursor builds from around April 2026 have no `composerHeaders` table: the
//! conversation list is JSON in `ItemTable`, key `composer.composerHeaders`,
//! while the conversations themselves are in `cursorDiskKV` as they are today.

mod common;

use assert_cmd::Command;
use serde_json::{Value, json};
use std::{fs, thread, time::Duration};
use tempfile::TempDir;

const CHAT: &str = "ab120000-0000-4000-8000-00000000c0de";
const OTHER: &str = "cd340000-0000-4000-8000-00000000c0de";
const CHILD: &str = "ef560000-0000-4000-8000-00000000c0de";
const MARCH_1: i64 = 1_772_366_400_000; // 2026-03-01T12:00:00Z
const APRIL_2: i64 = 1_775_131_200_000; // 2026-04-02T12:00:00Z
const APRIL_20: i64 = 1_776_686_400_000; // 2026-04-20T12:00:00Z
/// A database written moments ago is not cached; wait until it counts as still.
const QUIET: Duration = Duration::from_millis(2100);

fn command(tmp: &TempDir) -> Command {
    let mut cmd = common::command("chat-history");
    cmd.env("HOME", tmp.path())
        .env("TZ", "UTC")
        .env("CLAUDE_CONFIG_DIR", tmp.path().join("claude"))
        .env("CODEX_HOME", tmp.path().join("codex"))
        .env("CURSOR_USER_DIR", tmp.path().join("cursor-user"))
        .env("CHAT_HISTORY_CACHE_DIR", tmp.path().join("cache"))
        .env("CHAT_HISTORY_NO_AUTO_INSTALL", "1")
        .env("NO_COLOR", "1");
    cmd
}

/// Standard output and standard error of a run that must succeed.
fn run(tmp: &TempDir, args: &[&str]) -> (String, String) {
    let out = command(tmp).args(args).output().unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(out.status.success(), "{args:?}: {stderr}");
    (String::from_utf8(out.stdout).unwrap(), stderr)
}

fn search_ids(tmp: &TempDir, args: &[&str]) -> Vec<String> {
    let (stdout, stderr) = run(tmp, &[&["search", "--json"], args].concat());
    assert_eq!(stderr, "", "{args:?}");
    let found: Value = serde_json::from_str(&stdout).unwrap();
    found["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["session_id"].as_str().unwrap().to_string())
        .collect()
}

/// The listing line above a title: source, date, id and folder.
fn row_titled(rows: &str, title: &str) -> String {
    let lines: Vec<&str> = rows.lines().collect();
    let at = lines.iter().position(|line| line.trim() == title);
    at.map(|at| lines[at - 1].to_string())
        .unwrap_or_else(|| panic!("no chat titled {title}: {rows}"))
}

fn header(id: &str, name: &str, updated_ms: i64) -> Value {
    json!({
        "type": "head", "composerId": id, "name": name,
        "createdAt": MARCH_1, "lastUpdatedAt": updated_ms,
        "workspaceIdentifier": {"uri": {"fsPath": "/home/alice/src/myapp"}}
    })
}

fn headers() -> Vec<Value> {
    let mut child = header(CHILD, "Delegated lookup", APRIL_2);
    // The header JSON has no isSubagent field: a subagent's header carries
    // what spawned it.
    child["subagentInfo"] = json!({"parentComposerId": CHAT, "subagentTypeName": "explore"});
    vec![
        header(CHAT, "Explain the cache layer", APRIL_2),
        header(OTHER, "Rename the parser", APRIL_2),
        header("empty", "Empty sidebar entry", APRIL_20),
        child,
    ]
}

fn set_headers(conn: &rusqlite::Connection, headers: &[Value]) {
    conn.execute(
        "INSERT INTO ItemTable VALUES ('composer.composerHeaders', ?1)",
        [json!({ "allComposers": headers }).to_string()],
    )
    .unwrap();
}

/// The older layout without its conversation list: the key/value tables, and
/// one question and answer for each conversation.
fn chats_without_headers(tmp: &TempDir) -> rusqlite::Connection {
    let dir = tmp.path().join("cursor-user/globalStorage");
    fs::create_dir_all(&dir).unwrap();
    let conn = rusqlite::Connection::open(dir.join("state.vscdb")).unwrap();
    conn.execute_batch(
        "CREATE TABLE ItemTable (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB);
         CREATE TABLE cursorDiskKV (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB);",
    )
    .unwrap();
    let put = |key: String, value: Value| {
        conn.execute(
            "INSERT INTO cursorDiskKV VALUES (?1, ?2)",
            [key, value.to_string()],
        )
        .unwrap();
    };
    for (id, question) in [
        (CHAT, "why does uniquewarm miss on restart"),
        (OTHER, "please rename uniqueparser everywhere"),
        (CHILD, "look up uniquechild callers"),
    ] {
        put(
            format!("composerData:{id}"),
            json!({"composerId": id, "fullConversationHeadersOnly": [
                {"bubbleId": "b1", "type": 1}, {"bubbleId": "b2", "type": 2}
            ]}),
        );
        for (bubble, ty, text) in [("b1", 1, question), ("b2", 2, "the reply to that")] {
            put(
                format!("bubbleId:{id}:{bubble}"),
                json!({"type": ty, "bubbleId": bubble, "text": text, "createdAt": "2026-04-02T12:00:00Z"}),
            );
        }
    }
    conn
}

fn legacy_db(tmp: &TempDir) -> rusqlite::Connection {
    let conn = chats_without_headers(tmp);
    set_headers(&conn, &headers());
    conn
}

#[test]
fn chats_listed_only_in_the_item_table_appear_with_their_title_date_and_project() {
    let tmp = TempDir::new().unwrap();
    legacy_db(&tmp);
    for args in [&[][..], &["--source", "cursor-ide"]] {
        let (rows, stderr) = run(&tmp, args);
        assert_eq!(stderr, "", "a supported database is read without a warning");
        assert!(!rows.contains("Empty sidebar entry"), "{rows}");
        let row = row_titled(&rows, "Explain the cache layer");
        for expected in [&CHAT[..8], "2026-04-02", "/home/alice/src/myapp"] {
            assert!(row.contains(expected), "{expected}: {row}");
        }
        assert!(row_titled(&rows, "Rename the parser").contains(&OTHER[..8]));
    }
}

#[test]
fn a_chat_listed_only_in_the_item_table_can_be_viewed_and_inspected() {
    let tmp = TempDir::new().unwrap();
    legacy_db(&tmp);
    let (text, stderr) = run(&tmp, &["view", &CHAT[..8], "--plain"]);
    assert_eq!(stderr, "");
    assert!(text.contains("uniquewarm") && text.contains("the reply to that"));
    let (details, _) = run(&tmp, &["inspect", &CHAT[..8]]);
    assert!(details.contains("date: 2026-04-02"), "{details}");
}

#[test]
fn chats_listed_only_in_the_item_table_are_searched_by_text_and_title() {
    let tmp = TempDir::new().unwrap();
    legacy_db(&tmp);
    assert_eq!(search_ids(&tmp, &["uniquewarm"]), [CHAT]);
    assert_eq!(search_ids(&tmp, &["uniqueparser"]), [OTHER]);
    assert_eq!(search_ids(&tmp, &["\"cache layer\""]), [CHAT]);
}

#[test]
fn a_subagent_listed_only_in_the_item_table_stays_hidden_by_default() {
    let tmp = TempDir::new().unwrap();
    legacy_db(&tmp);
    assert!(!run(&tmp, &[]).0.contains("Delegated lookup"));
    assert!(
        run(&tmp, &["--sidechains"]).0.contains("Delegated lookup"),
        "still reachable on request"
    );
    assert!(search_ids(&tmp, &["uniquechild"]).is_empty());
    assert_eq!(search_ids(&tmp, &["uniquechild", "--sidechains"]), [CHILD]);
}

#[test]
fn a_header_changed_in_the_item_table_is_seen_by_the_next_search() {
    let tmp = TempDir::new().unwrap();
    let conn = legacy_db(&tmp);
    thread::sleep(QUIET);
    assert_eq!(search_ids(&tmp, &["uniquewarm"]), [CHAT], "indexed");
    assert!(search_ids(&tmp, &["uniquerenamed"]).is_empty());

    let mut changed = headers();
    changed[0] = header(CHAT, "The uniquerenamed investigation", APRIL_20);
    set_headers(&conn, &changed);
    thread::sleep(QUIET);
    assert_eq!(search_ids(&tmp, &["uniquerenamed"]), [CHAT], "new title");
    let (rows, _) = run(&tmp, &[]);
    let row = row_titled(&rows, "The uniquerenamed investigation");
    assert!(row.contains("2026-04-20"), "new activity date: {row}");
    assert!(!rows.contains("Explain the cache layer"), "{rows}");
}

#[test]
fn the_header_table_is_used_alone_when_both_lists_exist() {
    let tmp = TempDir::new().unwrap();
    let conn = legacy_db(&tmp);
    conn.execute_batch(
        "CREATE TABLE composerHeaders (composerId TEXT PRIMARY KEY, createdAt INTEGER, lastUpdatedAt INTEGER, isSubagent INTEGER, value TEXT);",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO composerHeaders VALUES (?1, ?2, ?2, 0, '{\"name\":\"Title from the table\"}')",
        rusqlite::params![CHAT, APRIL_20],
    )
    .unwrap();
    let (rows, stderr) = run(&tmp, &["--sidechains"]);
    assert_eq!(stderr, "");
    assert!(rows.contains("Title from the table"), "{rows}");
    for stale in [
        "Explain the cache layer",
        "Rename the parser",
        "Delegated lookup",
    ] {
        assert!(!rows.contains(stale), "{stale} is in the old list: {rows}");
    }
}

#[test]
fn a_database_without_a_readable_chat_list_still_warns() {
    for list in [None, Some("{not json"), Some("{\"allComposers\":null}")] {
        let tmp = TempDir::new().unwrap();
        let conn = chats_without_headers(&tmp);
        if let Some(list) = list {
            conn.execute(
                "INSERT INTO ItemTable VALUES ('composer.composerHeaders', ?1)",
                [list],
            )
            .unwrap();
        }
        let (_, stderr) = run(&tmp, &[]);
        assert!(
            stderr.contains("unsupported Cursor history database")
                && stderr.contains("no such table: composerHeaders"),
            "{list:?}: {stderr}"
        );
    }
}
