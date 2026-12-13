//! Grok Build desktop's native, per-session agent-host database.
use crate::catalog;
use crate::cursor_ide::open_ro;
use crate::parser::{
    CONTEXT_TAGS, STRIP_TAGS, error_lines, is_agents_md_instructions, is_history_command,
    tool_output_text,
};
use crate::session::{Message, Session, Source, iso_date, ms_to_iso, user_home};
use chrono::{FixedOffset, NaiveDateTime, SecondsFormat, Utc};
use rusqlite::types::ValueRef;
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

const SOURCE: &str = Source::GrokDesktop.as_str();
/// Invalidates both cached summaries and indexed messages when decoding changes.
pub(crate) const PROMPT_VERSION: &str = "desktop-prompts-v5";

pub(crate) fn grok_home() -> Option<PathBuf> {
    std::env::var_os("GROK_HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| user_home().map(|p| p.join(".grok")))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Metadata {
    schema_version: u32,
    session_id: String,
    origin: String,
    created_at_ms: Option<i64>,
    updated_at_ms: Option<i64>,
    title: Option<String>,
    workspace_paths: Option<Vec<String>>,
}

// A closed WAL database may need SQLite to create sidecars even for a
// read-only query. If that creation is denied, open a private copy only
// when the source stays still and has no outstanding journals.
fn closed_wal_snapshot(path: &Path) -> Option<(rusqlite::Connection, tempfile::TempDir)> {
    use std::io::Read;
    let quiet = || {
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut sidecar = path.as_os_str().to_owned();
            sidecar.push(suffix);
            if Path::new(&sidecar).try_exists().ok()? {
                return None;
            }
        }
        catalog::fingerprint(path, true)
    };
    let before = quiet()?;
    let mut file = fs::File::open(path).ok()?;
    let mut header = [0; 20];
    file.read_exact(&mut header).ok()?;
    if !header.starts_with(b"SQLite format 3\0") || header[18..] != [2, 2] {
        return None;
    }
    // fs::copy preserves source permissions. Restrict the directory before
    // creating the snapshot or allowing SQLite to create any sidecars.
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let dir = builder.tempdir().ok()?;
    let copy = dir.path().join("snapshot.sqlite");
    fs::copy(path, &copy).ok()?;
    if quiet()? != before {
        return None;
    }
    Some((open_ro(&copy)?, dir))
}

fn open_desktop(path: &Path) -> Option<(rusqlite::Connection, Option<tempfile::TempDir>)> {
    let conn = open_ro(path)?;
    match conn.query_row("PRAGMA schema_version", [], |_| Ok(())) {
        Ok(()) => Some((conn, None)),
        Err(e)
            if matches!(
                e.sqlite_error_code(),
                Some(rusqlite::ErrorCode::ReadOnly | rusqlite::ErrorCode::CannotOpen)
            ) =>
        {
            drop(conn);
            let (snapshot, dir) = closed_wal_snapshot(path)?;
            Some((snapshot, Some(dir)))
        }
        Err(_) => None,
    }
}

fn child_ids(root: &Path) -> Option<HashSet<String>> {
    let path = root.join("data.sqlite");
    if !path.try_exists().ok()? {
        return Some(HashSet::new());
    }
    catalog::read(SOURCE, "children-v3", &path, true, || {
        let (conn, _snapshot) = open_desktop(&path)?;
        let mut stmt = conn.prepare("SELECT value FROM ItemTable WHERE key >= 'agentHostDaemon:subagentChild:' AND key < 'agentHostDaemon:subagentChild;'").ok()?;
        let mut rows = stmt.query([]).ok()?;
        let mut ids = HashSet::new();
        while let Some(row) = rows.next().ok()? {
            let value = row.get_ref(0).ok()?.as_bytes().ok()?;
            ids.insert(
                serde_json::from_slice::<String>(value)
                    .ok()?
                    .to_ascii_lowercase(),
            );
        }
        Some(ids)
    })
}

pub(crate) fn native_sessions(mirrors_of: Option<&[Session]>) -> Vec<Session> {
    let Some(root) = grok_home().map(|p| p.join("agent-host-daemon")) else {
        return vec![];
    };
    let Ok(dirs) = fs::read_dir(root.join("sessions")) else {
        return vec![];
    };
    // A Cursor-only listing needs to check for mirrors, but should not
    // open unrelated desktop databases or warn about their contents.
    let ids = mirrors_of.map(|rows| {
        rows.iter()
            .map(|row| row.id.to_ascii_lowercase())
            .collect::<HashSet<_>>()
    });
    let mut dirs = dirs
        .flatten()
        .filter(|dir| {
            ids.as_ref().is_none_or(|ids| {
                ids.contains(&dir.file_name().to_string_lossy().to_ascii_lowercase())
            })
        })
        .peekable();
    if dirs.peek().is_none() {
        return vec![];
    }
    let children = child_ids(&root);
    if children.is_none() {
        eprintln!(
            "Warning: could not read Grok Build subagent records. Desktop chats are hidden unless --sidechains is set. Check access to data.sqlite and its SQLite sidecars."
        );
    }
    dirs.filter_map(|dir| {
            let path = dir.path();
            let meta: Metadata =
                serde_json::from_slice(&fs::read(path.join("meta.json")).ok()?).ok()?;
            // Imported copies still belong to the established Cursor readers until
            // we can reconcile divergent copies without discarding either history.
            if meta.schema_version != 1
                || meta.origin != "host-native"
                || dir.file_name().to_str() != Some(&meta.session_id)
            {
                return None;
            }
            let db = path.join("session.sqlite");
            if !db.is_file() {
                return None;
            }
            let created = ms_to_iso(meta.created_at_ms.unwrap_or_default());
            let modified = meta
                .updated_at_ms
                .map(ms_to_iso)
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| created.clone());
            let mut session = Session {
                source: SOURCE.to_owned(),
                date: iso_date(if created.is_empty() {
                    &modified
                } else {
                    &created
                }),
                created,
                modified,
                // Unclassified chats must also require explicit --sidechains.
                is_sidechain: children
                    .as_ref()
                    .is_none_or(|ids| ids.contains(&meta.session_id.to_ascii_lowercase())),
                id: meta.session_id,
                summary: meta.title.unwrap_or_default(),
                project: meta
                    .workspace_paths
                    .unwrap_or_default()
                    .into_iter()
                    .next()
                    .unwrap_or_default(),
                file: db.to_str()?.to_owned(),
                ..Session::default()
            };
            if let Some((count, first)) = catalog::read(SOURCE, PROMPT_VERSION, &db, true, || {
                let mut count = 0u64;
                let mut first = String::new();
                visit_messages(&session, false, |m| {
                    count += 1;
                    if first.is_empty() && m.role == "user" {
                        first = m.content.chars().take(300).collect();
                    }
                })?;
                Some((count, first))
            }) {
                session.messages = count;
                session.first_prompt = first;
            } else {
                eprintln!("Warning: could not read Grok Build session {}. The database may be inaccessible or its prompt data incomplete.", session.id);
            }
            Some(session)
        })
        .collect()
}

// This ordered pointer list is the conversation. Other blobs may be unrelated
// workspace files, checkpoints or earlier versions of the prompt.
pub(crate) fn read_messages(session: &Session) -> Option<Vec<Message>> {
    collect_messages(session, false)
}

pub(crate) fn collect_messages(session: &Session, indexing: bool) -> Option<Vec<Message>> {
    let mut messages = Vec::new();
    visit_messages(session, indexing, |m| messages.push(m))?;
    Some(messages)
}

/// An entry's string content, or its `text` parts joined.
fn text_of(entry: &Value) -> String {
    let content = &entry["content"];
    if let Some(s) = content.as_str() {
        return s.to_owned();
    }
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| p["type"] == "text")
        .filter_map(|p| p["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// A rules file can itself contain examples of the enclosing tag. Stop at
/// its matching close, without scanning into the following human query.
fn context_body<'a>(after: &'a str, tag: &str) -> Option<(&'a str, &'a str)> {
    let close = format!("</{tag}>");
    let mut depth = 1usize;
    for (i, _) in after.match_indices('<') {
        let tail = &after[i..];
        if let Some(rest) = tail.strip_prefix(&close) {
            depth -= 1;
            if depth == 0 {
                return Some((&after[..i], rest));
            }
        } else if let Some(attrs) = tail[1..].strip_prefix(tag)
            && (attrs.starts_with('>') || attrs.starts_with(char::is_whitespace))
            && let Some(end) = attrs.find(['<', '>'])
            && attrs.as_bytes()[end] == b'>'
            && !attrs[..end].trim_end().ends_with('/')
        {
            depth += 1;
        }
    }
    None
}

/// Consume only the desktop envelope. Once we reach a human query, its
/// markup is data. A stamped notification can open an assistant turn too.
fn user_text<'a>(raw: &'a str, time: &mut String) -> Option<&'a str> {
    let mut rest = raw.trim();
    let mut stamp = None;
    let mut mcp_listing = false;
    while let Some((header, after)) = rest.strip_prefix('<').and_then(|s| s.split_once('>')) {
        let tag = header.split_ascii_whitespace().next().unwrap_or_default();
        if tag == "user_query" {
            if let Some((query, tail)) = after.rsplit_once("</user_query>") {
                let trailing_stamp = tail
                    .trim()
                    .strip_prefix("<timestamp>")
                    .and_then(|s| s.strip_suffix("</timestamp>"))
                    .and_then(turn_time);
                *time = stamp.or(trailing_stamp).unwrap_or_default();
                return Some(query.trim());
            }
            break;
        }
        let is_mcp_listing = matches!(
            tag,
            "mcp_file_system" | "mcp_meta_tools" | "mcp_server_catalog"
        );
        if !is_mcp_listing
            && !STRIP_TAGS.contains(&tag)
            && !CONTEXT_TAGS.contains(&tag)
            && !tag.starts_with("external_")
            && !matches!(
                tag,
                "timestamp"
                    | "system_notification"
                    | "conversation_summary"
                    | "attached_files"
                    | "image_files"
                    | "uploaded_documents"
                    | "cursor_commands"
                    | "available_subagent_types"
            )
        {
            break;
        }
        // An incomplete context block is not a plain human turn.
        let (body, tail) = context_body(after, tag)?;
        if tag == "timestamp" {
            stamp = Some(turn_time(body).unwrap_or_default());
        }
        mcp_listing |= is_mcp_listing;
        rest = tail.trim_start();
    }
    if rest.is_empty()
        || is_agents_md_instructions(rest)
        || mcp_listing
        || rest.starts_with("Your conversation was summarized due to context constraints.")
        || rest.starts_with("[Previous conversation summary]:")
    {
        if let Some(stamp) = stamp {
            *time = stamp;
        }
        return None;
    }
    // Every accepted human message opens a turn, including plain-text ones.
    *time = stamp.unwrap_or_default();
    Some(rest)
}

/// The start of a turn, in UTC, from a stamp such as
/// `Sunday, Dec 6, 2026, 1:11 PM (UTC+11)`. Minutes are the finest unit.
fn turn_time(stamp: &str) -> Option<String> {
    let (local, zone) = stamp.trim().rsplit_once(" (")?;
    let zone = zone.strip_suffix(')')?.strip_prefix("UTC")?;
    let seconds = match zone.as_bytes().first() {
        None => 0,
        Some(sign @ (b'+' | b'-')) => {
            let (hours, minutes) = zone[1..].split_once(':').unwrap_or((&zone[1..], "0"));
            if !hours.bytes().all(|b| b.is_ascii_digit())
                || !minutes.bytes().all(|b| b.is_ascii_digit())
            {
                return None;
            }
            let hours = hours.parse::<u8>().ok()?;
            let minutes = minutes.parse::<u8>().ok()?;
            if hours >= 24 || minutes >= 60 {
                return None;
            }
            let seconds = i32::from(hours) * 3600 + i32::from(minutes) * 60;
            if *sign == b'-' { -seconds } else { seconds }
        }
        Some(_) => return None,
    };
    let offset = FixedOffset::east_opt(seconds)?;
    let time = NaiveDateTime::parse_from_str(local, "%A, %b %d, %Y, %I:%M %p")
        .ok()?
        .and_local_timezone(offset)
        .single()?;
    Some(
        time.with_timezone(&Utc)
            .to_rfc3339_opts(SecondsFormat::AutoSi, true),
    )
}

fn visit_messages(session: &Session, indexing: bool, mut visit: impl FnMut(Message)) -> Option<()> {
    let (conn, _snapshot) = open_desktop(Path::new(&session.file))?;
    let mut stmt = conn
        .prepare(
            "SELECT b.value FROM cursorDiskKV p
         LEFT JOIN cursorDiskKV b ON b.key = 'agentKv:blob:' || lower(hex(p.value))
         WHERE p.key >= 'agentHost:prompt:' AND p.key < 'agentHost:prompt;'
         ORDER BY p.key",
        )
        .ok()?;
    let mut rows = stmt.query([]).ok()?;
    let mut time = String::new();
    let mut history_calls = HashSet::new();
    // One SQLite read snapshot; decoded blobs can be dropped after each row.
    while let Some(row) = rows.next().ok()? {
        let bytes = match row.get_ref(0).ok()? {
            ValueRef::Blob(b) | ValueRef::Text(b) => b,
            _ => return None,
        };
        let entry: Value = serde_json::from_slice(bytes).ok()?;
        let role = entry["role"].as_str()?;
        if !matches!(role, "user" | "assistant" | "tool") {
            continue;
        }
        let mut text = Vec::new();
        let mut tools = Vec::new();
        let mut files = Vec::new();
        let mut history_output = false;
        let content = if role == "user" {
            let raw = text_of(&entry);
            let Some(text) = user_text(&raw, &mut time) else {
                continue;
            };
            text.to_owned()
        } else {
            let content = &entry["content"];
            if let Some(s) = content.as_str() {
                text.push(s.to_owned());
            }
            let mut echoes = Vec::new();
            for part in content.as_array().into_iter().flatten() {
                match part["type"].as_str() {
                    Some("text") => {
                        if let Some(s) = part["text"].as_str() {
                            text.push(s.to_owned());
                        }
                    }
                    Some("tool-call") if role == "assistant" => {
                        if let Some(name) = part["toolName"].as_str() {
                            tools.push(name.to_owned());
                            text.push(format!("[Tool: {name}]"));
                        }
                        for key in ["file_path", "path"] {
                            if let Some(path) = part["args"][key].as_str() {
                                files.push(path.to_owned());
                                text.push(path.to_owned());
                            }
                        }
                        if let Some(cmd) = part["args"]["command"].as_str() {
                            text.push(cmd.to_owned());
                            if is_history_command(cmd)
                                && let Some(id) = part["toolCallId"].as_str()
                            {
                                history_calls.insert(id.to_owned());
                            }
                        }
                    }
                    Some("tool-result") if role == "tool" => {
                        let echo = part["toolCallId"]
                            .as_str()
                            .is_some_and(|id| history_calls.contains(id));
                        let result = &part["result"];
                        let output = if let Some(parts) = result.as_array() {
                            Value::String(
                                parts
                                    .iter()
                                    .filter(|p| p["type"] == "text")
                                    .filter_map(|p| p["text"].as_str())
                                    .collect::<Vec<_>>()
                                    .join("\n"),
                            )
                        } else {
                            result.clone()
                        };
                        let output = tool_output_text(&output);
                        if indexing && echo {
                            echoes.push(output);
                        } else {
                            history_output |= echo;
                            text.push(output);
                        }
                    }
                    _ => {}
                }
            }
            // An echo-only message still occupies its original ordinal.
            if !echoes.is_empty() && text.iter().all(|t| t.trim().is_empty()) {
                history_output = true;
                text = echoes;
            }
            text.join("\n")
        };
        if content.trim().is_empty() {
            continue;
        }
        let errors = if role == "tool" {
            error_lines(&content)
        } else {
            Vec::new()
        };
        visit(Message {
            uuid: entry["id"].as_str().unwrap_or_default().to_owned(),
            timestamp: time.clone(),
            role: role.to_owned(),
            content,
            session_id: session.id.clone(),
            project_path: session.project.clone(),
            tool_uses: tools,
            files_referenced: files,
            error_patterns: errors,
            relevance_score: 0.0,
            final_score: 0.0,
            history_output,
        });
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshots_require_a_quiet_wal_database_without_sidecars() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("session.sqlite");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; CREATE TABLE fixture(n); INSERT INTO fixture VALUES (42);",
        )
        .unwrap();
        drop(conn);
        std::thread::sleep(std::time::Duration::from_millis(2100));
        let (copy, _dir) = closed_wal_snapshot(&db).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                _dir.path().metadata().unwrap().permissions().mode() & 0o077,
                0
            );
        }
        assert_eq!(
            copy.query_row("SELECT n FROM fixture", [], |r| r.get::<_, i32>(0))
                .unwrap(),
            42
        );
        for suffix in ["-wal", "-shm", "-journal"] {
            let file = tmp.path().join(format!("session.sqlite{suffix}"));
            fs::write(&file, b"pending").unwrap();
            assert!(closed_wal_snapshot(&db).is_none());
            fs::remove_file(file).unwrap();
        }
    }

    #[test]
    fn turn_time_reads_the_desktop_stamp_in_utc() {
        for (stamp, utc) in [
            (
                "Sunday, Dec 6, 2026, 1:11 PM (UTC+11)",
                "2026-12-06T02:11:00Z",
            ),
            (
                "Friday, Jul 24, 2026, 7:19 PM (UTC+5:30)",
                "2026-07-24T13:49:00Z",
            ),
            (
                "Thursday, Jan 1, 2026, 12:05 AM (UTC-8)",
                "2026-01-01T08:05:00Z",
            ),
            (
                " Monday, Nov 30, 2026, 9:00 AM (UTC) ",
                "2026-11-30T09:00:00Z",
            ),
        ] {
            assert_eq!(turn_time(stamp).as_deref(), Some(utc), "{stamp}");
        }
    }

    #[test]
    fn turn_time_rejects_other_shapes() {
        for stamp in [
            "now",
            "2026-12-06T02:11:00Z",
            "Sunday, Dec 6, 2026, 1:11 PM",
            "Sunday, Dec 6, 2026, 1:11 PM (AEDT)",
            "Sunday, Dec 6, 2026, 1:11 PM (UTC+x)",
            "Sunday, Dec 6, 2026, 1:11 PM (UTC+24)",
            "Sunday, Dec 6, 2026, 1:11 PM (UTC+1:60)",
            "Sunday, Dec 6, 2026, 1:11 PM (UTC-999999999)",
            "Sunday, Dec 6, 2026, 1:11 PM (UTC+1:-5)",
            "Monday, Dec 6, 2026, 1:11 PM (UTC+11)",
        ] {
            assert_eq!(turn_time(stamp), None, "{stamp}");
        }
    }
}
