//! Grok Build desktop's native, per-session agent-host database.
use crate::catalog;
use crate::cursor_ide::open_ro;
use crate::parser::{
    clean_first_prompt, error_lines, indexable_user_text, is_contextual_user_fragment,
    is_history_command, tool_output_text,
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

fn grok_home() -> Option<PathBuf> {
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

fn child_ids(root: &Path) -> Option<HashSet<String>> {
    let path = root.join("data.sqlite");
    if !path.exists() {
        return Some(HashSet::new());
    }
    catalog::read(SOURCE, "children-v1", &path, true, || {
        let conn = open_ro(&path)?;
        let mut stmt = conn.prepare("SELECT value FROM ItemTable WHERE key >= 'agentHostDaemon:subagentChild:' AND key < 'agentHostDaemon:subagentChild;'").ok()?;
        let mut rows = stmt.query([]).ok()?;
        let mut ids = HashSet::new();
        while let Some(row) = rows.next().ok()? {
            if let Ok(id) = serde_json::from_slice::<String>(row.get_ref(0).ok()?.as_bytes().ok()?)
            {
                ids.insert(id);
            }
        }
        Some(ids)
    })
}

pub(crate) fn native_sessions() -> Vec<Session> {
    let Some(root) = grok_home().map(|p| p.join("agent-host-daemon")) else {
        return vec![];
    };
    let Ok(dirs) = fs::read_dir(root.join("sessions")) else {
        return vec![];
    };
    let children = child_ids(&root).unwrap_or_default();
    dirs.flatten()
        .filter_map(|dir| {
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
                is_sidechain: children.contains(&meta.session_id),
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
            if let Some((count, first)) =
                catalog::read(SOURCE, "prompt-summary-v2", &db, true, || {
                    let mut count = 0u64;
                    let mut first = String::new();
                    visit_messages(&session, |m| {
                        count += 1;
                        if first.is_empty() && m.role == "user" {
                            first = clean_first_prompt(&m.content).chars().take(300).collect();
                        }
                    })?;
                    Some((count, first))
                })
            {
                session.messages = count;
                session.first_prompt = first;
            }
            Some(session)
        })
        .collect()
}

// This ordered pointer list is the conversation. Other blobs may be unrelated
// workspace files, checkpoints or earlier versions of the prompt.
pub(crate) fn read_messages(session: &Session) -> Option<Vec<Message>> {
    let mut messages = Vec::new();
    visit_messages(session, |m| messages.push(m))?;
    Some(messages)
}

/// The session's prompt entries in order, read in one statement. A missing or
/// non-JSON entry fails the whole read, so callers retry it later.
fn prompt_entries(db: &Path) -> Option<Vec<Value>> {
    let conn = open_ro(db)?;
    let mut stmt = conn
        .prepare(
            "SELECT b.value FROM cursorDiskKV p
         LEFT JOIN cursorDiskKV b ON b.key = 'agentKv:blob:' || lower(hex(p.value))
         WHERE p.key >= 'agentHost:prompt:' AND p.key < 'agentHost:prompt;'
         ORDER BY p.key",
        )
        .ok()?;
    let mut rows = stmt.query([]).ok()?;
    let mut entries = Vec::new();
    while let Some(row) = rows.next().ok()? {
        let bytes = match row.get_ref(0).ok()? {
            ValueRef::Blob(b) | ValueRef::Text(b) => b,
            _ => return None,
        };
        entries.push(serde_json::from_slice(bytes).ok()?);
    }
    Some(entries)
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

/// The desktop harness wraps what the person typed in `<user_query>`.
fn is_typed(text: &str) -> bool {
    text.contains("<user_query>")
}

/// The `<timestamp>` block the desktop harness adds to the entry that opens a
/// turn: its body and the text around it.
fn timestamp_block(text: &str) -> Option<(&str, String)> {
    let open = text.find("<timestamp>")?;
    let body_start = open + "<timestamp>".len();
    let (body, rest) = text[body_start..].split_once("</timestamp>")?;
    Some((body, format!("{}{rest}", &text[..open])))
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
            let seconds = hours.parse::<i32>().ok()? * 3600 + minutes.parse::<i32>().ok()? * 60;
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

fn visit_messages(session: &Session, mut visit: impl FnMut(Message)) -> Option<()> {
    let entries = prompt_entries(Path::new(&session.file))?;
    // User-role entries without a typed query are context the harness
    // injected: rules, MCP tool listings, notifications, compaction summaries.
    // A session with no typed query at all keeps them, so a harness that stops
    // wrapping queries still shows what the person wrote.
    let skip_injected = entries
        .iter()
        .any(|e| e["role"] == "user" && is_typed(&text_of(e)));
    // Messages carry the time of the turn they belong to. A typed query
    // without a stamp starts a turn whose time is unknown.
    let mut time = String::new();
    let mut history_calls = HashSet::new();
    for entry in &entries {
        let role = entry["role"].as_str()?;
        if !matches!(role, "user" | "assistant" | "tool") {
            continue;
        }
        let mut text = Vec::new();
        let mut tools = Vec::new();
        let mut files = Vec::new();
        let mut history_output = false;
        let content = if role == "user" {
            let raw = text_of(entry);
            let typed = is_typed(&raw);
            let (stamp, rest) = timestamp_block(&raw)
                .map_or((None, raw.clone()), |(stamp, rest)| {
                    (turn_time(stamp), rest)
                });
            match stamp {
                Some(stamp) => time = stamp,
                None if typed => time.clear(),
                None => {}
            }
            if skip_injected && !typed {
                continue;
            }
            let content = indexable_user_text(&rest);
            if is_contextual_user_fragment(&content) {
                continue;
            }
            content
        } else {
            let content = &entry["content"];
            if let Some(s) = content.as_str() {
                text.push(s.to_owned());
            }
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
                        history_output |= part["toolCallId"]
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
                        text.push(tool_output_text(&output));
                    }
                    _ => {}
                }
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
            "Monday, Dec 6, 2026, 1:11 PM (UTC+11)",
        ] {
            assert_eq!(turn_time(stamp), None, "{stamp}");
        }
    }

    #[test]
    fn timestamp_block_is_removed_wherever_it_sits() {
        let (stamp, rest) = timestamp_block("a <timestamp> T </timestamp>b").unwrap();
        assert_eq!((stamp, rest.as_str()), (" T ", "a b"));
        assert!(timestamp_block("<timestamp>unclosed").is_none());
    }
}
