//! Cursor IDE chats from `state.vscdb` (SQLite).
//! Schema is unofficial and can drift with Cursor releases.

use crate::parser::{clean_first_prompt, extract_text, is_clear_metadata, is_warmup_message};
use crate::session::{
    Message, Session, cursor_entry_timestamp, iso_date, ms_to_iso, parse_any_timestamp, user_home,
};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::Value;
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub fn cursor_user_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("CURSOR_USER_DIR")
        && !dir.is_empty()
    {
        return PathBuf::from(dir);
    }
    let home = user_home().unwrap_or_else(|| PathBuf::from("."));
    if cfg!(target_os = "macos") {
        home.join("Library/Application Support/Cursor/User")
    } else if cfg!(windows) {
        std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or(home)
            .join("Cursor/User")
    } else {
        home.join(".config/Cursor/User")
    }
}

pub(crate) fn global_vscdb() -> PathBuf {
    cursor_user_dir().join("globalStorage/state.vscdb")
}

/// Read-only SQLite handle that waits briefly on a writer's lock instead of
/// failing the whole listing while Cursor (or a hook) is mid-write.
pub(crate) fn open_ro(path: &Path) -> Option<Connection> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    conn.busy_timeout(std::time::Duration::from_secs(2)).ok()?;
    Some(conn)
}

/// The conversation list of Cursor builds from around April 2026, as rows with
/// the columns the listing reads from `composerHeaders`. The dates are in the
/// header JSON, like the title; a subagent is marked there by `subagentInfo`.
/// The CASE keeps `json_type` away from entries that are not objects: a text
/// entry is not JSON, and the terms of an AND may run in either order.
const ITEM_TABLE_HEADERS: &str = "(SELECT json_extract(head.value, '$.composerId') AS composerId,
        json_type(head.value, '$.subagentInfo') = 'object' AS isSubagent,
        head.value AS value
   FROM ItemTable AS item,
        json_each(CAST(item.value AS TEXT), '$.allComposers') AS head
  WHERE item.key = 'composer.composerHeaders'
    AND CASE WHEN head.type = 'object'
             THEN json_type(head.value, '$.composerId') = 'text' END)";

/// Whether there is a `composerHeaders` table. A failed read, such as a
/// locked database, is an error rather than a missing table.
fn has_header_table(conn: &Connection) -> rusqlite::Result<bool> {
    conn.prepare_cached(
        "SELECT 1 FROM sqlite_master
          WHERE type IN ('table', 'view') AND name = 'composerHeaders' COLLATE NOCASE",
    )?
    .exists([])
}

/// What to select conversation headers from: the `composerHeaders` table, or
/// the list in `ItemTable` when there is no such table. A database with
/// neither gets the table's name, so that reading it reports what is missing.
/// Takes the transaction that then reads the headers, so both see one state.
fn header_source(tx: &rusqlite::Transaction) -> rusqlite::Result<&'static str> {
    if has_header_table(tx)? {
        return Ok("composerHeaders");
    }
    let listed_in_item_table = tx
        .prepare_cached(
            "SELECT json_type(CAST(value AS TEXT), '$.allComposers') = 'array' FROM ItemTable
              WHERE key = 'composer.composerHeaders'",
        )
        .and_then(|mut stmt| stmt.query_row([], |row| row.get(0)));
    Ok(if let Ok(true) = listed_in_item_table {
        ITEM_TABLE_HEADERS
    } else {
        "composerHeaders"
    })
}

fn sqlite_identity(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    let identity = {
        use std::os::unix::fs::MetadataExt;
        format!("{}:{}", meta.dev(), meta.ino())
    };
    #[cfg(not(unix))]
    let identity = format!("{}:{:?}", meta.len(), meta.modified().ok());
    Some(identity)
}

/// Hash only this conversation's rows in one read snapshot. Stream raw bytes
/// through the key index; do not sort or deserialize large bubble payloads.
pub(crate) fn conversation_fingerprint(path: &Path, id: &str) -> Option<String> {
    let identity = sqlite_identity(path)?;
    thread_local! {
        static SOURCE: RefCell<Option<(PathBuf, String, Connection)>> = const { RefCell::new(None) };
    }
    SOURCE.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot
            .as_ref()
            .is_none_or(|(old_path, old_identity, _)| old_path != path || *old_identity != identity)
        {
            *slot = open_ro(path).map(|conn| (path.to_path_buf(), identity, conn));
        }
        let (_, _, conn) = slot.as_ref()?;
        let tx = conn.unchecked_transaction().ok()?;
        let mut hash = blake3::Hasher::new();
        let (lower, upper) = bubble_key_bounds(id);
        let mut queries = vec![
            (
                "SELECT key, value FROM cursorDiskKV WHERE key >= ?1 AND key < ?2 ORDER BY key",
                vec![lower, upper],
            ),
            (
                "SELECT key, value FROM cursorDiskKV WHERE key = ?1",
                vec![format!("composerData:{id}")],
            ),
        ];
        // The list in ItemTable is one text for every conversation, too much
        // to parse for each. The title, dates and folder it gives a session
        // are compared beside this digest.
        if has_header_table(&tx).ok()? {
            queries.push((
                "SELECT composerId, value FROM composerHeaders WHERE composerId = ?1",
                vec![id.to_owned()],
            ));
        }
        for (sql, values) in queries {
            hash.update(sql.as_bytes());
            let mut stmt = tx.prepare_cached(sql).ok()?;
            let mut rows = stmt.query(rusqlite::params_from_iter(values)).ok()?;
            while let Some(row) = rows.next().ok()? {
                for column in 0..2 {
                    use rusqlite::types::ValueRef;
                    let value = row.get_ref(column).ok()?;
                    match value {
                        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
                            hash.update(&(bytes.len() as u64).to_le_bytes());
                            hash.update(bytes);
                        }
                        // The reader treats non-text/blob payloads as empty.
                        _ => {
                            hash.update(&0u64.to_le_bytes());
                        }
                    }
                }
            }
        }
        tx.commit().ok()?;
        Some(hash.finalize().to_hex().to_string())
    })
}

/// What the key index and row headers say about every conversation in the
/// database, read in one snapshot without the conversation text: the bubble
/// row count and newest bubble rowid, the composerData row's rowid and byte
/// length, and a hash of the header row. Cursor rewrites this database every
/// few seconds while it is open; comparing shapes tells which conversations
/// changed without hashing the text of all of them.
pub(crate) struct ConversationShapes {
    /// The database stamp the shapes describe, when it held still while they
    /// were read.
    pub(crate) stamp: Option<String>,
    /// Shape, bubble row count and newest bubble rowid per conversation.
    shapes: HashMap<String, (String, u64, i64)>,
    /// The newest bubble rowid in the whole database.
    newest: i64,
}

/// A conversation whose newest bubble row is within this many rows of the
/// newest row in the database was written to recently: a few days of use on a
/// busy profile. Many Cursor conversations carry no update time, so this
/// stands in for one.
const RECENT_BUBBLE_ROWS: i64 = 1000;

impl ConversationShapes {
    /// A conversation without any rows has a shape too.
    pub(crate) fn shape(&self, id: &str) -> String {
        self.shapes
            .get(id)
            .map(|(shape, _, _)| shape.clone())
            .unwrap_or_else(|| "none".into())
    }

    pub(crate) fn bubble_count(&self, id: &str) -> u64 {
        self.shapes.get(id).map_or(0, |(_, count, _)| *count)
    }

    /// Whether the conversation's rows are among the newest in the database.
    pub(crate) fn recently_written(&self, id: &str) -> bool {
        self.shapes
            .get(id)
            .is_some_and(|(_, _, newest)| self.newest - newest < RECENT_BUBBLE_ROWS)
    }
}

/// The shapes of the database as it stands, read at most once per process for
/// a given database state and shared by session discovery and the index sync.
pub(crate) fn current_shapes(path: &Path) -> Option<Arc<ConversationShapes>> {
    shared_shapes(path, true)
}

/// The snapshot this process last took of the database, or a new one. The
/// index sync plans against it so that, while Cursor is writing, discovery
/// and the plan read the shapes once between them rather than twice; a
/// digest reused against it keeps that snapshot's stamp, so a write after it
/// is seen by the next search.
pub(crate) fn latest_shapes(path: &Path) -> Option<Arc<ConversationShapes>> {
    shared_shapes(path, false)
}

fn shared_shapes(path: &Path, current: bool) -> Option<Arc<ConversationShapes>> {
    static SHARED: Mutex<Option<(PathBuf, Arc<ConversationShapes>)>> = Mutex::new(None);
    let mut slot = SHARED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((held, shapes)) = slot.as_ref()
        && held == path
        && (!current
            || (shapes.stamp.is_some() && shapes.stamp == crate::catalog::fingerprint(path, true)))
    {
        return Some(shapes.clone());
    }
    let shapes = Arc::new(conversation_shapes(path)?);
    *slot = Some((path.to_path_buf(), shapes.clone()));
    Some(shapes)
}

fn conversation_shapes(path: &Path) -> Option<ConversationShapes> {
    let before = crate::catalog::fingerprint(path, true);
    let conn = open_ro(path)?;
    let tx = conn.unchecked_transaction().ok()?;
    let mut parts: HashMap<String, ([String; 3], u64, i64)> = HashMap::new();
    let mut newest = 0i64;
    {
        // Per conversation: how many bubble rows, and the newest. Streamed in
        // key order from the covering key index and grouped here; a GROUP BY
        // on substr() makes SQLite sort every key in a temporary b-tree
        // (28-38 ms against 8 ms for the scan on a real database).
        let mut stmt = tx
            .prepare(
                "SELECT key, rowid FROM cursorDiskKV \
                 WHERE key >= 'bubbleId:' AND key < 'bubbleId;' ORDER BY key",
            )
            .ok()?;
        let mut rows = stmt.query([]).ok()?;
        let mut counts: HashMap<String, (i64, i64)> = HashMap::new();
        let mut current: Option<(String, i64, i64)> = None;
        while let Some(row) = rows.next().ok()? {
            let rowid: i64 = row.get(1).ok()?;
            let key = row.get_ref(0).ok()?.as_str().ok()?;
            // substr(key, 10, 36): characters, not bytes.
            let id: std::borrow::Cow<str> = if key.is_ascii() {
                key.get(9..key.len().min(45)).unwrap_or("").into()
            } else {
                key.chars().skip(9).take(36).collect::<String>().into()
            };
            match current.as_mut() {
                Some((held, count, newest_row)) if *held == *id => {
                    *count += 1;
                    *newest_row = (*newest_row).max(rowid);
                }
                _ => {
                    if let Some((held, count, newest_row)) = current.take() {
                        let entry = counts.entry(held).or_default();
                        entry.0 += count;
                        entry.1 = entry.1.max(newest_row);
                    }
                    current = Some((id.into_owned(), 1, rowid));
                }
            }
        }
        if let Some((held, count, newest_row)) = current {
            let entry = counts.entry(held).or_default();
            entry.0 += count;
            entry.1 = entry.1.max(newest_row);
        }
        for (id, (count, newest_row)) in counts {
            let entry = parts.entry(id).or_default();
            entry.0[0] = format!("{count}@{newest_row}");
            entry.1 = count.max(0) as u64;
            entry.2 = newest_row;
            newest = newest.max(newest_row);
        }
    }
    {
        // octet_length reads the row header, not the large payload.
        let mut stmt = tx
            .prepare(
                "SELECT substr(key, 14), rowid, octet_length(value) FROM cursorDiskKV \
                 WHERE key >= 'composerData:' AND key < 'composerData;'",
            )
            .ok()?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                ))
            })
            .ok()?;
        for row in rows {
            let (id, rowid, len) = row.ok()?;
            parts.entry(id).or_default().0[1] = format!("{rowid}:{}", len.unwrap_or(0));
        }
    }
    {
        // Every column: Cursor keeps the update time and the subagent flag
        // beside the header JSON, and the listing's dates come from them.
        let mut stmt = tx
            .prepare(&format!("SELECT * FROM {}", header_source(&tx).ok()?))
            .ok()?;
        let id_column = stmt.column_index("composerId").ok()?;
        let columns = stmt.column_count();
        let rows = stmt
            .query_map([], |row| {
                use rusqlite::types::ValueRef;
                let mut hash = blake3::Hasher::new();
                for column in 0..columns {
                    match row.get_ref(column)? {
                        ValueRef::Null => {
                            hash.update(b"n");
                        }
                        ValueRef::Integer(n) => {
                            hash.update(b"i");
                            hash.update(&n.to_le_bytes());
                        }
                        ValueRef::Real(x) => {
                            hash.update(b"r");
                            hash.update(&x.to_le_bytes());
                        }
                        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
                            hash.update(&(bytes.len() as u64).to_le_bytes());
                            hash.update(bytes);
                        }
                    }
                }
                let header = hash.finalize().to_hex()[..16].to_string();
                Ok((row.get::<_, String>(id_column)?, header))
            })
            .ok()?;
        for row in rows {
            let (id, header) = row.ok()?;
            parts.entry(id).or_default().0[2] = header;
        }
    }
    tx.commit().ok()?;
    let after = crate::catalog::fingerprint(path, true);
    let stamp = before.filter(|b| Some(b) == after.as_ref());
    Some(ConversationShapes {
        stamp,
        shapes: parts
            .into_iter()
            .map(|(id, ([bubbles, data, header], count, newest_row))| {
                (
                    id,
                    (format!("{bubbles}/{data}/{header}"), count, newest_row),
                )
            })
            .collect(),
        newest,
    })
}

pub fn workspace_path(value: &Value) -> String {
    value
        .pointer("/workspaceIdentifier/uri/fsPath")
        .or_else(|| value.pointer("/workspaceIdentifier/uri/path"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn blob_text(value: rusqlite::types::ValueRef<'_>) -> String {
    match value {
        rusqlite::types::ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
        rusqlite::types::ValueRef::Blob(b) => String::from_utf8_lossy(b).into_owned(),
        _ => String::new(),
    }
}

fn bubble_text(entry: &Value) -> &str {
    entry
        .get("text")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .or_else(|| entry.get("richText").and_then(Value::as_str))
        .unwrap_or("")
}

fn bubble_key_bounds(composer_id: &str) -> (String, String) {
    (
        format!("bubbleId:{composer_id}:"),
        format!("bubbleId:{composer_id};"),
    )
}

fn kv_blob(conn: &Connection, key: &str) -> Option<String> {
    try_kv_blob(conn, key).ok().flatten()
}

/// [`kv_blob`], telling a missing key (`Ok(None)`) from a failed query.
fn try_kv_blob(conn: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    conn.prepare_cached("SELECT value FROM cursorDiskKV WHERE key = ?1")?
        .query_row([key], |row| Ok(blob_text(row.get_ref(0)?)))
        .optional()
}

fn message_from_bubble(session: &Session, entry: &Value) -> Option<Message> {
    let ty = entry.get("type").and_then(Value::as_i64).unwrap_or(0);
    let role = match ty {
        1 => "user",
        2 => "assistant",
        _ => return None,
    };
    let text = bubble_text(entry);
    let cleaned = if role == "user" {
        crate::parser::clean_prompt(text)
    } else {
        extract_text(&Value::String(text.to_string()))
    };
    if cleaned.is_empty() {
        return None;
    }
    if role == "user" && (is_warmup_message(&cleaned) || is_clear_metadata(&cleaned)) {
        return None;
    }
    let ts = cursor_entry_timestamp(entry);
    Some(Message {
        uuid: entry
            .get("bubbleId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        timestamp: ts,
        role: role.into(),
        content: cleaned,
        session_id: session.id.clone(),
        project_path: session.project.clone(),
        tool_uses: Vec::new(),
        files_referenced: Vec::new(),
        error_patterns: Vec::new(),
        relevance_score: 0.0,
        final_score: 0.0,
        history_output: false,
    })
}

fn sort_messages_stable(messages: &mut [Message]) {
    messages.sort_by(|a, b| {
        match (
            parse_any_timestamp(&a.timestamp),
            parse_any_timestamp(&b.timestamp),
        ) {
            (Some(a), Some(b)) => a.cmp(&b),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        }
    });
}

fn load_bubbles_range(conn: &Connection, composer_id: &str) -> rusqlite::Result<Vec<Value>> {
    let (lower, upper) = bubble_key_bounds(composer_id);
    let mut stmt =
        conn.prepare_cached("SELECT value FROM cursorDiskKV WHERE key >= ?1 AND key < ?2")?;
    let rows = stmt.query_map(rusqlite::params![lower, upper], |row| {
        Ok(blob_text(row.get_ref(0)?))
    })?;
    let mut entries = Vec::new();
    for row in rows {
        // A bubble that is not JSON is skipped; a failed read is an error.
        if let Ok(entry) = serde_json::from_str::<Value>(&row?) {
            entries.push(entry);
        }
    }
    Ok(entries)
}

fn composer_header_order(conn: &Connection, composer_id: &str) -> Option<Vec<Value>> {
    try_composer_header_order(conn, composer_id).ok().flatten()
}

/// [`composer_header_order`], telling a conversation without a header order
/// (`Ok(None)`) from a failed query.
fn try_composer_header_order(
    conn: &Connection,
    composer_id: &str,
) -> rusqlite::Result<Option<Vec<Value>>> {
    // Avoid deserializing the large context/tool payload just to read the
    // active conversation order. The bundled SQLite supports JSON extraction.
    let raw: Option<Option<String>> = match conn
        .prepare_cached(
            "SELECT json_extract(value, '$.fullConversationHeadersOnly')
         FROM cursorDiskKV WHERE key = ?1",
        )?
        .query_row([format!("composerData:{composer_id}")], |row| row.get(0))
        .optional()
    {
        Ok(raw) => raw,
        // A composerData blob that is not JSON has no usable order; the
        // bubbles are still read by key. Lock and I/O errors still fail.
        Err(rusqlite::Error::SqliteFailure(_, Some(message)))
            if message.contains("malformed JSON") =>
        {
            None
        }
        Err(e) => return Err(e),
    };
    Ok(raw
        .flatten()
        .and_then(|raw| serde_json::from_str::<Vec<Value>>(&raw).ok())
        .filter(|headers| !headers.is_empty()))
}

/// Bubbles for a composer and whether they came in the conversation's own
/// header order (else sorted by time, untimestamped last).
fn load_bubble_entries(
    conn: &Connection,
    composer_id: &str,
) -> rusqlite::Result<(Vec<Value>, bool)> {
    if let Some(headers) = try_composer_header_order(conn, composer_id)? {
        let mut entries = Vec::new();
        for h in headers {
            let Some(bid) = h.get("bubbleId").and_then(Value::as_str) else {
                continue;
            };
            let key = format!("bubbleId:{composer_id}:{bid}");
            if let Some(raw) = try_kv_blob(conn, &key)?
                && let Ok(mut entry) = serde_json::from_str::<Value>(&raw)
            {
                if entry.get("type").is_none()
                    && let Some(t) = h.get("type")
                    && let Some(obj) = entry.as_object_mut()
                {
                    obj.insert("type".into(), t.clone());
                }
                entries.push(entry);
            }
        }
        if !entries.is_empty() {
            return Ok((entries, true));
        }
    }
    let mut entries = load_bubbles_range(conn, composer_id)?;
    // Timestamped first, in order; untimestamped keep their scan order.
    entries.sort_by_cached_key(|entry| {
        let ts = parse_any_timestamp(&cursor_entry_timestamp(entry));
        (ts.is_none(), ts)
    });
    Ok((entries, false))
}

fn first_user_text(conn: &Connection, composer_id: &str, headers: Option<&[Value]>) -> String {
    if let Some(headers) = headers {
        for h in headers {
            if h.get("type").and_then(Value::as_i64) != Some(1) {
                continue;
            }
            let preview = h
                .pointer("/grouping/textPreview")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if !preview.is_empty() {
                let cleaned = clean_first_prompt(preview);
                if !cleaned.is_empty()
                    && !is_warmup_message(&cleaned)
                    && !is_clear_metadata(&cleaned)
                {
                    return cleaned.chars().take(300).collect();
                }
            }
            if let Some(bid) = h.get("bubbleId").and_then(Value::as_str)
                && let Some(raw) = kv_blob(conn, &format!("bubbleId:{composer_id}:{bid}"))
                && let Ok(entry) = serde_json::from_str::<Value>(&raw)
            {
                let cleaned = clean_first_prompt(bubble_text(&entry));
                if !cleaned.is_empty()
                    && !is_warmup_message(&cleaned)
                    && !is_clear_metadata(&cleaned)
                {
                    return cleaned.chars().take(300).collect();
                }
            }
        }
    }
    let stub = Session {
        source: "cursor-ide".into(),
        id: composer_id.into(),
        summary: String::new(),
        first_prompt: String::new(),
        created: String::new(),
        modified: String::new(),
        date: String::new(),
        messages: 0,
        branch: String::new(),
        project: String::new(),
        file: String::new(),
        is_sidechain: false,
        also_ide: false,
    };
    load_bubbles_as_messages(conn, &stub)
        .into_iter()
        .find(|m| m.role == "user")
        .map(|m| m.content.chars().take(300).collect())
        .unwrap_or_default()
}

fn load_bubbles_as_messages(conn: &Connection, session: &Session) -> Vec<Message> {
    try_load_bubbles_as_messages(conn, session).unwrap_or_default()
}

/// [`load_bubbles_as_messages`], or the error of a query that failed (a
/// locked or damaged database), which must not pass for an empty chat.
fn try_load_bubbles_as_messages(
    conn: &Connection,
    session: &Session,
) -> rusqlite::Result<Vec<Message>> {
    let (entries, ordered) = load_bubble_entries(conn, &session.id)?;
    let mut messages: Vec<Message> = entries
        .iter()
        .filter_map(|entry| message_from_bubble(session, entry))
        .collect();
    if !ordered {
        sort_messages_stable(&mut messages);
    }
    Ok(messages)
}

fn bubble_counts(conn: &Connection) -> HashMap<String, u64> {
    let mut counts = HashMap::new();
    let mut stmt = match conn.prepare(
        "SELECT substr(key, 10, 36), count(*) FROM cursorDiskKV \
         WHERE key >= 'bubbleId:' AND key < 'bubbleId;' GROUP BY 1",
    ) {
        Ok(s) => s,
        Err(_) => return counts,
    };
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as u64))
    });
    if let Ok(rows) = rows {
        for row in rows.flatten() {
            counts.insert(row.0, row.1);
        }
    }
    counts
}

pub fn load_cursor_ide_sessions() -> Vec<Session> {
    load_cursor_ide_sessions_from(&global_vscdb())
}

/// [`load_cursor_ide_sessions`], with the subagents named by a read that
/// failed after reaching them. Such a read lists nothing, but the Agent
/// transcripts of those subagents stay hidden for the run.
pub(crate) fn load_cursor_ide_sessions_and_unlisted_children() -> (Vec<Session>, Vec<String>) {
    load_cursor_ide_listing(&global_vscdb())
}

/// The listed IDE conversations with the shape each row was built from, so
/// that after the database changes only the rows whose conversation changed
/// are read again.
#[derive(Default, serde::Deserialize, serde::Serialize)]
struct IdeListing {
    shapes: HashMap<String, String>,
    sessions: Vec<Session>,
    /// Conversations whose first prompt comes from their own text rather
    /// than the header: the shape does not see an in-place edit of that
    /// text, so the prompt is read again even when the row is reused.
    #[serde(default)]
    text_prompts: std::collections::HashSet<String>,
}

fn load_cursor_ide_sessions_from(db: &Path) -> Vec<Session> {
    load_cursor_ide_listing(db).0
}

fn load_cursor_ide_listing(db: &Path) -> (Vec<Session>, Vec<String>) {
    let mut unlisted_children = Vec::new();
    let mut sessions = crate::catalog::read_with("cursor-ide", "listing", db, true, |previous| {
        read_cursor_ide_sessions_from(db, previous, &mut unlisted_children)
    })
    .map(|listing| listing.sessions)
    .unwrap_or_default();
    // A cached row keeps the day of the run that built it, which may have
    // been in another time zone (or an older build that used UTC days).
    for session in &mut sessions {
        session.date = iso_date(&session.modified);
    }
    (sessions, unlisted_children)
}

/// `unlisted_children` receives the subagents read before a failure that
/// leaves no listing.
fn read_cursor_ide_sessions_from(
    db: &Path,
    previous: Option<IdeListing>,
    unlisted_children: &mut Vec<String>,
) -> Option<IdeListing> {
    if !db.exists() {
        return None;
    }
    let Some(conn) = open_ro(db) else {
        eprintln!(
            "Warning: cannot read Cursor history database {}. Check file permissions and CURSOR_USER_DIR.",
            db.display()
        );
        return None;
    };
    let mut listing = IdeListing::default();
    // Rows built for conversations whose shape has not changed since.
    let mut reusable: HashMap<String, (String, Session, bool)> = HashMap::new();
    if let Some(previous) = previous {
        for session in previous.sessions {
            if let Some(shape) = previous.shapes.get(&session.id) {
                let text_prompt = previous.text_prompts.contains(&session.id);
                reusable.insert(session.id.clone(), (shape.clone(), session, text_prompt));
            }
        }
    }
    // Required columns identify the supported storage family; the message
    // table is checked too so header-only rows never masquerade as readable
    // conversations. Optional header columns vary between Cursor versions and
    // are read by name below, defaulting when absent.
    // One snapshot: Cursor may move the headers while they are read.
    let snapshot = conn.unchecked_transaction().ok()?;
    let supported = header_source(&snapshot).and_then(|headers| {
        snapshot.prepare(&format!("SELECT composerId, value FROM {headers} LIMIT 0"))?;
        snapshot.prepare("SELECT key, value FROM cursorDiskKV LIMIT 0")?;
        snapshot.prepare(&format!("SELECT * FROM {headers}"))
    });
    let mut stmt = match supported {
        Ok(s) => s,
        Err(reason) => {
            eprintln!(
                "Warning: unsupported Cursor history database {}: {reason}. Agent transcript files are still searched; check CURSOR_USER_DIR or update chat-history.",
                db.display()
            );
            return None;
        }
    };
    let optional_int = |row: &rusqlite::Row, name: &str| {
        row.get::<_, Option<i64>>(name).ok().flatten().unwrap_or(0)
    };
    // A read that stops partway gives no listing: a short one would be
    // cached as complete and served until the database next changes.
    let failed = |reason: rusqlite::Error| {
        eprintln!(
            "Warning: reading Cursor history database {} failed: {reason}. Its IDE chats are left out of this run; agent transcript files are still searched.",
            db.display()
        );
    };
    let mut rows = stmt.query([]).map_err(failed).ok()?;
    // Bubble counts come from the shared shapes snapshot, which the index sync
    // reuses; the plain count query stands in when the shapes cannot be read.
    let shapes = current_shapes(db);
    let counts = if shapes.is_none() {
        bubble_counts(&conn)
    } else {
        HashMap::new()
    };
    let file = db.to_string_lossy().to_string();
    loop {
        let row = match rows.next() {
            Ok(Some(row)) => row,
            Ok(None) => break,
            Err(reason) => {
                failed(reason);
                let read = listing.sessions.into_iter();
                unlisted_children.extend(read.filter(|s| s.is_sidechain).map(|s| s.id));
                return None;
            }
        };
        // One row that cannot be used is skipped; the rest are still listed.
        let (Ok(id), Ok(raw)) = (row.get::<_, String>("composerId"), row.get_ref("value")) else {
            continue;
        };
        let raw = blob_text(raw);
        let mut created_ms = optional_int(row, "createdAt");
        let mut updated_ms = optional_int(row, "lastUpdatedAt");
        let mut is_sidechain = optional_int(row, "isSubagent") != 0;
        let shape = shapes.as_ref().map(|s| s.shape(&id));
        if let Some(shape) = shape.as_deref()
            && let Some((kept, session, text_prompt)) = reusable.get(&id)
            && kept == shape
        {
            let mut session = session.clone();
            if *text_prompt {
                let headers = composer_header_order(&conn, &id);
                session.first_prompt = first_user_text(&conn, &id, headers.as_deref());
                listing.text_prompts.insert(id.clone());
            }
            listing.shapes.insert(id, shape.to_string());
            listing.sessions.push(session);
            continue;
        }
        let meta: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
        if created_ms <= 0 {
            created_ms = meta.get("createdAt").and_then(Value::as_i64).unwrap_or(0);
        }
        if updated_ms <= 0 {
            updated_ms = meta
                .get("lastUpdatedAt")
                .and_then(Value::as_i64)
                .unwrap_or(0);
        }
        is_sidechain |= meta
            .get("isSubagent")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let name = meta
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let subtitle = meta
            .get("subtitle")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let mut first: String = if !subtitle.is_empty() {
            subtitle.chars().take(300).collect()
        } else {
            name.chars().take(300).collect()
        };
        // composerData blobs are large (tens of MB across a real DB); read
        // and parse each one once per listing.
        let headers = composer_header_order(&conn, &id);
        let header_len = headers.as_ref().map(|h| h.len() as u64).unwrap_or(0);
        let bubbles = shapes.as_ref().map_or_else(
            || counts.get(&id).copied().unwrap_or(0),
            |s| s.bubble_count(&id),
        );
        let nmsg = header_len.max(bubbles);
        if first.is_empty() && nmsg > 0 {
            first = first_user_text(&conn, &id, headers.as_deref());
        }
        if name.is_empty() && subtitle.is_empty() {
            listing.text_prompts.insert(id.clone());
        }
        let ts = if updated_ms > 0 {
            updated_ms
        } else {
            created_ms
        };
        let iso = ms_to_iso(ts);
        let date = iso_date(&iso);
        // No fabricated creation time: an absent createdAt stays unknown
        // rather than becoming the last-update time.
        let created = ms_to_iso(created_ms);
        if let Some(shape) = shape {
            listing.shapes.insert(id.clone(), shape);
        }
        listing.sessions.push(Session {
            source: "cursor-ide".into(),
            id,
            summary: name,
            first_prompt: first,
            created,
            modified: iso,
            date,
            messages: nmsg,
            branch: String::new(),
            project: workspace_path(&meta),
            file: file.clone(),
            is_sidechain,
            also_ide: false,
        });
    }
    Some(listing)
}

/// Enrich only unambiguous matches. Do not reorder, replace, or drop transcript
/// content, and never turn a session timestamp into a message timestamp.
pub fn enrich_transcript_timestamps(session: &Session, messages: &mut [Message]) {
    if messages.is_empty() || messages.iter().all(|m| !m.timestamp.is_empty()) {
        return;
    }
    let db = global_vscdb();
    let Some(identity) = sqlite_identity(&db) else {
        return;
    };
    // Deep search enriches many sessions from a rayon pool: keep one
    // read-only connection per worker thread instead of reopening the
    // (multi-GB) database for every transcript. The bubbles come from the
    // same loader the IDE reader uses, so every bubble the sidebar shows is
    // a candidate here too, including ones whose `type` only the
    // conversation headers carry.
    ENRICH_SOURCE.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot
            .as_ref()
            .is_none_or(|(path, old_identity, _)| *path != db || *old_identity != identity)
        {
            *slot = open_ro(&db).map(|conn| (db.clone(), identity, conn));
        }
        if let Some((_, _, conn)) = slot.as_ref() {
            merge_message_timestamps(messages, &load_bubbles_as_messages(conn, session));
        }
    });
}

thread_local! {
    static ENRICH_SOURCE: RefCell<Option<(PathBuf, String, Connection)>> = const { RefCell::new(None) };
}

fn merge_message_timestamps(messages: &mut [Message], bubbles: &[Message]) {
    let content_key = |m: &Message| {
        (
            m.role.clone(),
            if m.role == "user" {
                clean_first_prompt(&m.content)
            } else {
                m.content.trim().to_owned()
            },
        )
    };
    let mut by_id: HashMap<(&str, &str), Vec<&Message>> = HashMap::new();
    let mut by_text: HashMap<(String, String), Vec<&Message>> = HashMap::new();
    let mut occurrences = HashMap::new();
    for bubble in bubbles {
        if !bubble.uuid.is_empty() {
            by_id
                .entry((&bubble.role, &bubble.uuid))
                .or_default()
                .push(bubble);
        }
        by_text.entry(content_key(bubble)).or_default().push(bubble);
    }
    for message in messages.iter() {
        *occurrences.entry(content_key(message)).or_insert(0usize) += 1;
    }
    for message in messages {
        if !message.timestamp.is_empty() {
            continue;
        }
        let key = content_key(message);
        let by_unique_text = || {
            (occurrences.get(&key) == Some(&1) && !key.1.is_empty())
                .then(|| by_text.get(&key))
                .flatten()
        };
        // A transcript id the IDE never assigned must not block the text
        // match; a real bubble id still wins when it resolves.
        let matched = if message.uuid.is_empty() {
            by_unique_text()
        } else {
            by_id
                .get(&(message.role.as_str(), message.uuid.as_str()))
                .or_else(by_unique_text)
        };
        if let Some(matches) = matched
            && matches.len() == 1
        {
            message.timestamp = matches[0].timestamp.clone();
        }
    }
}

pub fn parse_cursor_ide(session: &Session) -> Vec<Message> {
    try_parse_cursor_ide(session).unwrap_or_default()
}

/// [`parse_cursor_ide`], or `None` when the database could not be opened or
/// queried.
pub(crate) fn try_parse_cursor_ide(session: &Session) -> Option<Vec<Message>> {
    let conn = open_ro(Path::new(&session.file))?;
    try_load_bubbles_as_messages(&conn, session).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_composer_data_falls_back_to_bubble_rows() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = tmp.path().join("state.vscdb");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE composerHeaders (composerId TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE cursorDiskKV (key TEXT PRIMARY KEY, value BLOB);",
        )
        .unwrap();
        let session = |id: &str| Session {
            source: "cursor-ide".into(),
            id: id.into(),
            file: db.to_string_lossy().into(),
            ..Session::default()
        };
        // composerData that is not JSON, as text and as a binary blob: the
        // header order is unusable, the bubbles are not.
        for (id, data) in [
            ("aaaa1111-bbbb-cccc-dddd-eeeeeeeeeee1", "'{not json'"),
            ("aaaa1111-bbbb-cccc-dddd-eeeeeeeeeee2", "x'00ff10'"),
        ] {
            conn.execute(
                &format!("INSERT INTO cursorDiskKV VALUES (?1, {data})"),
                [format!("composerData:{id}")],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO cursorDiskKV VALUES (?1, ?2)",
                [
                    format!("bubbleId:{id}:1"),
                    r#"{"type":1,"text":"readable bubble"}"#.to_string(),
                ],
            )
            .unwrap();
            let messages = try_parse_cursor_ide(&session(id)).expect("readable database");
            assert_eq!(messages.len(), 1, "{data}");
            assert_eq!(messages[0].content, "readable bubble");
        }
    }

    /// Three chats behind a `composerHeaders` view, read in rowid order.
    fn listing_db(dir: &Path) -> (std::path::PathBuf, Connection) {
        let db = dir.join("state.vscdb");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE stored (composerId, value TEXT);
             CREATE VIEW composerHeaders AS
               SELECT composerId, json_extract(value, '$.createdAt') AS createdAt, value FROM stored;
             CREATE TABLE cursorDiskKV (key TEXT PRIMARY KEY, value BLOB);",
        )
        .unwrap();
        for n in 1..=3 {
            conn.execute(
                "INSERT INTO stored VALUES (?1, ?2)",
                [
                    format!("aaaa1111-bbbb-cccc-dddd-eeeeeeeeeee{n}"),
                    format!(r#"{{"name":"Chat {n}","createdAt":{n}000}}"#),
                ],
            )
            .unwrap();
        }
        (db, conn)
    }

    fn listed(db: &Path) -> Option<Vec<String>> {
        let listing = read_cursor_ide_sessions_from(db, None, &mut Vec::new())?;
        Some(listing.sessions.into_iter().map(|s| s.summary).collect())
    }

    #[test]
    fn a_read_that_fails_partway_gives_no_listing_rather_than_a_short_one() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (db, conn) = listing_db(tmp.path());
        assert_eq!(listed(&db).expect("readable").len(), 3);
        // The view raises "malformed JSON" when the scan reaches the second row.
        conn.execute("UPDATE stored SET value = '{broken' WHERE rowid = 2", [])
            .unwrap();
        assert_eq!(listed(&db), None);
    }

    #[test]
    fn a_row_whose_id_is_not_text_is_skipped_without_failing_the_listing() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (db, conn) = listing_db(tmp.path());
        conn.execute("UPDATE stored SET composerId = x'ff' WHERE rowid = 2", [])
            .unwrap();
        assert_eq!(listed(&db).expect("readable"), ["Chat 1", "Chat 3"]);
    }

    #[test]
    fn bubble_counts_in_shapes_match_sqlite_grouping_including_odd_keys() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = tmp.path().join("state.vscdb");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE composerHeaders (composerId TEXT PRIMARY KEY, createdAt INTEGER, lastUpdatedAt INTEGER, isSubagent INTEGER, value TEXT);
             CREATE TABLE cursorDiskKV (key TEXT PRIMARY KEY, value BLOB);",
        )
        .unwrap();
        let a = "aaaa1111-bbbb-cccc-dddd-eeeeeeeeeee1";
        let b = "aaaa1111-bbbb-cccc-dddd-eeeeeeeeeee2";
        for key in [
            format!("bubbleId:{a}:1"),
            format!("bubbleId:{b}:1"),
            format!("bubbleId:{a}:2"),
            format!("bubbleId:{b}:2"),
            format!("bubbleId:{b}:3"),
            "bubbleId:short".to_string(),
            "bubbleId:shortx".to_string(),
            format!("bubbleId:{a}"),
            "bubbleId:é-not-ascii-key-padding-to-forty-five:z".to_string(),
        ] {
            conn.execute("INSERT INTO cursorDiskKV VALUES (?1, '{}')", [key])
                .unwrap();
        }
        let expected: Vec<(String, i64, i64)> = conn
            .prepare(
                "SELECT substr(key, 10, 36), count(*), max(rowid) FROM cursorDiskKV \
                 WHERE key >= 'bubbleId:' AND key < 'bubbleId;' GROUP BY 1",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let shapes = conversation_shapes(&db).unwrap();
        for (id, count, newest) in &expected {
            assert_eq!(shapes.bubble_count(id), *count as u64, "{id}");
            assert!(
                shapes.shape(id).starts_with(&format!("{count}@{newest}/")),
                "{id}: {}",
                shapes.shape(id)
            );
        }
        assert_eq!(shapes.shapes.len(), expected.len());
    }

    #[test]
    fn the_sync_reuses_the_snapshot_discovery_took_even_while_the_database_is_written() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = tmp.path().join("state.vscdb");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE composerHeaders (composerId TEXT PRIMARY KEY, createdAt INTEGER, lastUpdatedAt INTEGER, isSubagent INTEGER, value TEXT);
             CREATE TABLE cursorDiskKV (key TEXT PRIMARY KEY, value BLOB);",
        )
        .unwrap();
        // Written moments ago: the snapshot has no stable stamp.
        let taken = current_shapes(&db).expect("readable");
        assert!(taken.stamp.is_none());
        let reused = latest_shapes(&db).expect("readable");
        assert!(
            std::sync::Arc::ptr_eq(&taken, &reused),
            "the sync judges against the snapshot this process already took"
        );
        let checked = current_shapes(&db).expect("readable");
        assert!(
            !std::sync::Arc::ptr_eq(&taken, &checked),
            "a caller that needs the current state still reads it again"
        );
    }

    #[test]
    fn shapes_are_read_once_per_database_state_and_again_after_a_change() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = tmp.path().join("state.vscdb");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE composerHeaders (composerId TEXT PRIMARY KEY, createdAt INTEGER, lastUpdatedAt INTEGER, isSubagent INTEGER, value TEXT);
             CREATE TABLE cursorDiskKV (key TEXT PRIMARY KEY, value BLOB);
             INSERT INTO composerHeaders VALUES ('aaaa1111-bbbb-cccc-dddd-eeeeeeeeeee1', 1, 1, 0, '{}');
             INSERT INTO cursorDiskKV VALUES ('bubbleId:aaaa1111-bbbb-cccc-dddd-eeeeeeeeeee1:b1', '{\"type\":1,\"text\":\"hello\"}');",
        )
        .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2100));
        let first = current_shapes(&db).expect("readable");
        let again = current_shapes(&db).expect("readable");
        assert!(
            std::sync::Arc::ptr_eq(&first, &again),
            "an unchanged database is not read twice"
        );
        assert_eq!(
            first.bubble_count("aaaa1111-bbbb-cccc-dddd-eeeeeeeeeee1"),
            1
        );
        conn.execute_batch(
            "INSERT INTO cursorDiskKV VALUES ('bubbleId:aaaa1111-bbbb-cccc-dddd-eeeeeeeeeee1:b2', '{\"type\":1,\"text\":\"more\"}');",
        )
        .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2100));
        let changed = current_shapes(&db).expect("readable");
        assert!(
            !std::sync::Arc::ptr_eq(&first, &changed),
            "a changed database is read again"
        );
        assert_eq!(
            changed.bubble_count("aaaa1111-bbbb-cccc-dddd-eeeeeeeeeee1"),
            2
        );
        assert_ne!(
            first.shape("aaaa1111-bbbb-cccc-dddd-eeeeeeeeeee1"),
            changed.shape("aaaa1111-bbbb-cccc-dddd-eeeeeeeeeee1")
        );
        assert_eq!(changed.shape("absent"), "none");
    }
    use rusqlite::Connection;

    fn empty_schema(conn: &Connection) {
        conn.execute_batch(
            r#"
            CREATE TABLE composerHeaders (
                composerId TEXT PRIMARY KEY,
                workspaceId TEXT,
                createdAt INTEGER,
                lastUpdatedAt INTEGER,
                isArchived INTEGER,
                isSubagent INTEGER,
                recency INTEGER,
                checkpointAt INTEGER,
                value TEXT
            );
            CREATE TABLE cursorDiskKV (key TEXT UNIQUE, value BLOB);
            "#,
        )
        .unwrap();
    }

    fn fixture_db() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::TempDir::new().unwrap();
        let user = tmp.path().join("User");
        let dir = user.join("globalStorage");
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("state.vscdb");
        let conn = Connection::open(&db).unwrap();
        empty_schema(&conn);
        let header = serde_json::json!({
            "name": "Explain the error handler",
            "unifiedMode": "agent",
            "subtitle": "Read src/main.rs",
            "workspaceIdentifier": {"uri": {"fsPath": "/home/alice/src/myapp", "path": "/home/alice/src/myapp"}}
        });
        conn.execute(
            "INSERT INTO composerHeaders (composerId, createdAt, lastUpdatedAt, isSubagent, value)
             VALUES (?1, 1782941109570, 1782941109570, 0, ?2)",
            rusqlite::params!["aaaa1111-bbbb-cccc-dddd-eeeeeeeeeeee", header.to_string()],
        )
        .unwrap();
        let bubble = serde_json::json!({
            "type": 1,
            "text": "How does the error handler work?",
            "bubbleId": "b1",
            "createdAt": "2026-07-01T21:25:09.594Z"
        });
        conn.execute(
            "INSERT INTO cursorDiskKV (key, value) VALUES (?1, ?2)",
            rusqlite::params![
                "bubbleId:aaaa1111-bbbb-cccc-dddd-eeeeeeeeeeee:b1",
                bubble.to_string()
            ],
        )
        .unwrap();
        drop(conn);
        (tmp, db)
    }

    #[test]
    fn loads_ide_chat_from_vscdb() {
        let (_tmp, db) = fixture_db();
        let sessions = load_cursor_ide_sessions_from(&db);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].source, "cursor-ide");
        assert_eq!(sessions[0].summary, "Explain the error handler");
        assert!(
            sessions[0].first_prompt.contains("error handler")
                || sessions[0].first_prompt.contains("main.rs")
        );
        assert_eq!(sessions[0].project, "/home/alice/src/myapp");
        assert!(sessions[0].messages >= 1);
        let msgs = parse_cursor_ide(&sessions[0]);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].role, "user");
    }

    #[test]
    fn range_query_uses_index() {
        let (_tmp, db) = fixture_db();
        let conn = Connection::open(&db).unwrap();
        let mut stmt = conn
            .prepare(
                "EXPLAIN QUERY PLAN SELECT value FROM cursorDiskKV WHERE key >= ?1 AND key < ?2",
            )
            .unwrap();
        let plan: String = stmt
            .query_map(
                [
                    "bubbleId:aaaa1111-bbbb-cccc-dddd-eeeeeeeeeeee:",
                    "bubbleId:aaaa1111-bbbb-cccc-dddd-eeeeeeeeeeee;",
                ],
                |row| row.get::<_, String>(3),
            )
            .unwrap()
            .flatten()
            .collect::<Vec<_>>()
            .join(" ");
        let upper = plan.to_ascii_uppercase();
        assert!(
            upper.contains("SEARCH") && upper.contains("INDEX"),
            "expected index search, got {plan}"
        );
        assert!(
            !upper.contains("SCAN CURSORDISKKV"),
            "full table scan: {plan}"
        );
    }

    #[test]
    fn sorts_bubbles_by_created_at_not_insert_order() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = tmp.path().join("state.vscdb");
        let conn = Connection::open(&db).unwrap();
        empty_schema(&conn);
        let id = "bbbb2222-cccc-dddd-eeee-ffffffffffff";
        conn.execute(
            "INSERT INTO composerHeaders (composerId, createdAt, lastUpdatedAt, isSubagent, value)
             VALUES (?1, 1, 1, 0, '{}')",
            [id],
        )
        .unwrap();
        let assistant = serde_json::json!({
            "type": 2, "text": "later assistant", "bubbleId": "a",
            "createdAt": "2026-08-01T10:00:05Z"
        });
        let user = serde_json::json!({
            "type": 1, "text": "earlier user prompt here", "bubbleId": "u",
            "createdAt": "2026-08-01T10:00:00Z"
        });
        conn.execute(
            "INSERT INTO cursorDiskKV (key, value) VALUES (?1, ?2)",
            rusqlite::params![format!("bubbleId:{id}:a"), assistant.to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cursorDiskKV (key, value) VALUES (?1, ?2)",
            rusqlite::params![format!("bubbleId:{id}:u"), user.to_string()],
        )
        .unwrap();
        drop(conn);
        let session = Session {
            source: "cursor-ide".into(),
            id: id.into(),
            summary: String::new(),
            first_prompt: String::new(),
            created: String::new(),
            modified: String::new(),
            date: String::new(),
            messages: 0,
            branch: String::new(),
            project: String::new(),
            file: db.to_string_lossy().into(),
            is_sidechain: false,
            also_ide: false,
        };
        let msgs = parse_cursor_ide(&session);
        assert_eq!(msgs[0].role, "user");
        assert_eq!(msgs[1].role, "assistant");
    }

    #[test]
    fn prefers_composer_data_header_order() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = tmp.path().join("state.vscdb");
        let conn = Connection::open(&db).unwrap();
        empty_schema(&conn);
        let id = "cccc3333-dddd-eeee-ffff-111111111111";
        conn.execute(
            "INSERT INTO composerHeaders (composerId, createdAt, lastUpdatedAt, isSubagent, value)
             VALUES (?1, 1, 1, 0, '{}')",
            [id],
        )
        .unwrap();
        let u1 = serde_json::json!({"type": 1, "text": "first user message body", "bubbleId": "u1", "createdAt": "2026-08-01T10:01:00Z"});
        let a1 = serde_json::json!({"type": 2, "text": "assistant reply body", "bubbleId": "a1", "createdAt": "2026-08-01T10:00:05Z"});
        let u2 = serde_json::json!({"type": 1, "text": "second user message body", "bubbleId": "u2", "createdAt": "2026-08-01T09:00:00Z"});
        for (k, v) in [("u1", &u1), ("a1", &a1), ("u2", &u2)] {
            conn.execute(
                "INSERT INTO cursorDiskKV (key, value) VALUES (?1, ?2)",
                rusqlite::params![format!("bubbleId:{id}:{k}"), v.to_string()],
            )
            .unwrap();
        }
        let data = serde_json::json!({
            "fullConversationHeadersOnly": [
                {"bubbleId": "u1", "type": 1, "createdAt": "2026-08-01T10:00:00Z"},
                {"bubbleId": "a1", "type": 2, "createdAt": "2026-08-01T10:00:05Z"},
                {"bubbleId": "u2", "type": 1, "createdAt": "2026-08-01T10:01:00Z"}
            ]
        });
        conn.execute(
            "INSERT INTO cursorDiskKV (key, value) VALUES (?1, ?2)",
            rusqlite::params![format!("composerData:{id}"), data.to_string()],
        )
        .unwrap();
        drop(conn);
        let session = Session {
            source: "cursor-ide".into(),
            id: id.into(),
            summary: String::new(),
            first_prompt: String::new(),
            created: String::new(),
            modified: String::new(),
            date: String::new(),
            messages: 0,
            branch: String::new(),
            project: String::new(),
            file: db.to_string_lossy().into(),
            is_sidechain: false,
            also_ide: false,
        };
        let msgs = parse_cursor_ide(&session);
        assert_eq!(msgs.len(), 3);
        assert!(msgs[0].content.contains("first user"));
        assert!(msgs[1].content.contains("assistant"));
        assert!(msgs[2].content.contains("second user"));
    }

    #[test]
    fn rich_text_only_bubble_is_indexed() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = tmp.path().join("state.vscdb");
        let conn = Connection::open(&db).unwrap();
        empty_schema(&conn);
        let id = "dddd4444-eeee-ffff-aaaa-222222222222";
        conn.execute(
            "INSERT INTO composerHeaders (composerId, createdAt, lastUpdatedAt, isSubagent, value)
             VALUES (?1, 1, 1, 0, '{\"name\":\"\"}')",
            [id],
        )
        .unwrap();
        let bubble = serde_json::json!({
            "type": 1, "text": "", "richText": "please explain the cache layer design",
            "bubbleId": "r1", "createdAt": "2026-08-01T10:00:00Z"
        });
        conn.execute(
            "INSERT INTO cursorDiskKV (key, value) VALUES (?1, ?2)",
            rusqlite::params![format!("bubbleId:{id}:r1"), bubble.to_string()],
        )
        .unwrap();
        drop(conn);
        let sessions = load_cursor_ide_sessions_from(&db);
        assert_eq!(sessions.len(), 1);
        assert!(sessions[0].first_prompt.contains("cache layer"));
        let msgs = parse_cursor_ide(&sessions[0]);
        assert_eq!(msgs[0].content, "please explain the cache layer design");
    }

    #[test]
    fn opens_db_when_path_contains_hash() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("cursor#profile").join("globalStorage");
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("state.vscdb");
        let conn = Connection::open(&db).unwrap();
        empty_schema(&conn);
        conn.execute(
            "INSERT INTO composerHeaders (composerId, createdAt, lastUpdatedAt, isSubagent, value)
             VALUES ('eeee5555-ffff-aaaa-bbbb-333333333333', 1, 1, 0, '{\"name\":\"hash path\"}')",
            [],
        )
        .unwrap();
        drop(conn);
        let sessions = load_cursor_ide_sessions_from(&db);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].summary, "hash path");
    }

    #[test]
    fn cursor_ide_preserves_creation_and_activity_times() {
        let (_tmp, db) = fixture_db();
        let conn = Connection::open(&db).unwrap();
        conn.execute(
            "UPDATE composerHeaders SET createdAt = 1788220800000, lastUpdatedAt = 1788307200000",
            [],
        )
        .unwrap();
        let sessions = load_cursor_ide_sessions_from(&db);
        assert_eq!(sessions[0].created, "2026-09-01T00:00:00Z");
        assert_eq!(sessions[0].modified, "2026-09-02T00:00:00Z");
        assert_eq!(sessions[0].date, "2026-09-02");
        assert_eq!(ms_to_iso(0), "");
    }

    #[test]
    fn cursor_ide_tolerates_missing_optional_header_columns() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = tmp.path().join("state.vscdb");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch("CREATE TABLE composerHeaders (composerId TEXT PRIMARY KEY, value TEXT);
            CREATE TABLE cursorDiskKV (key TEXT PRIMARY KEY, value BLOB);
            INSERT INTO composerHeaders VALUES ('id', '{\"name\":\"older header\",\"createdAt\":1788220800000,\"isSubagent\":true}');
            INSERT INTO composerHeaders VALUES ('id2', '{\"name\":\"no times\",\"lastUpdatedAt\":1788307200000}');").unwrap();
        let mut sessions = load_cursor_ide_sessions_from(&db);
        sessions.sort_by(|a, b| a.id.cmp(&b.id));
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].summary, "older header");
        assert_eq!(sessions[0].created, "2026-09-01T00:00:00Z");
        assert!(sessions[0].is_sidechain);
        // No createdAt anywhere: creation stays unknown, activity is known.
        assert_eq!(sessions[1].created, "");
        assert_eq!(sessions[1].date, "2026-09-02");
    }

    #[test]
    fn an_item_table_chat_keeps_its_creation_and_activity_times() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = tmp.path().join("state.vscdb");
        Connection::open(&db)
            .unwrap()
            .execute_batch(
                r#"CREATE TABLE ItemTable (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB);
                CREATE TABLE cursorDiskKV (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB);
                INSERT INTO ItemTable VALUES ('composer.composerHeaders',
                    '{"allComposers":[{"type":"head","composerId":"id","name":"older build","createdAt":1788220800000,"lastUpdatedAt":1788307200000}]}');"#,
            )
            .unwrap();
        let sessions = load_cursor_ide_sessions_from(&db);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].summary, "older build");
        assert_eq!(sessions[0].created, "2026-09-01T00:00:00Z");
        assert_eq!(sessions[0].modified, "2026-09-02T00:00:00Z");
    }

    #[test]
    fn an_item_table_entry_without_an_id_does_not_hide_the_shapes_of_the_others() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = tmp.path().join("state.vscdb");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            r#"CREATE TABLE ItemTable (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB);
            CREATE TABLE cursorDiskKV (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB);
            INSERT INTO ItemTable VALUES ('composer.composerHeaders',
                '{"allComposers":[null,"text",7,{},{"composerId":null},{"composerId":5},{"composerId":"id","name":"kept"}]}');"#,
        )
        .unwrap();
        let shapes = conversation_shapes(&db).expect("the other chat is readable");
        assert_ne!(shapes.shape("id"), "none");
        let sessions = load_cursor_ide_sessions_from(&db);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].summary, "kept");
    }

    #[test]
    fn the_header_table_is_found_the_way_sqlite_resolves_its_name() {
        let list = r#"CREATE TABLE ItemTable (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB);
            CREATE TABLE cursorDiskKV (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB);
            INSERT INTO ItemTable VALUES ('composer.composerHeaders',
                '{"allComposers":[{"composerId":"id","name":"from the list"}]}');"#;
        for (extra, expected) in [
            // Table names are not case sensitive.
            (
                r#"CREATE TABLE ComposerHeaders (composerId TEXT PRIMARY KEY, value TEXT);
                INSERT INTO ComposerHeaders VALUES ('id', '{"name":"from the table"}');"#,
                "from the table",
            ),
            // An index of that name is not a table.
            (
                "CREATE INDEX composerHeaders ON cursorDiskKV (value);",
                "from the list",
            ),
        ] {
            let tmp = tempfile::TempDir::new().unwrap();
            let db = tmp.path().join("state.vscdb");
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch(list).unwrap();
            conn.execute_batch(extra).unwrap();
            let sessions = load_cursor_ide_sessions_from(&db);
            assert_eq!(sessions.len(), 1, "{extra}");
            assert_eq!(sessions[0].summary, expected);
        }
    }

    #[test]
    fn a_locked_database_is_not_taken_for_one_without_a_header_table() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = tmp.path().join("state.vscdb");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            r#"CREATE TABLE ItemTable (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB);
            INSERT INTO ItemTable VALUES ('composer.composerHeaders', '{"allComposers":[]}');"#,
        )
        .unwrap();
        let reader = open_ro(&db).unwrap();
        reader.busy_timeout(std::time::Duration::ZERO).unwrap();
        conn.execute_batch("BEGIN EXCLUSIVE").unwrap();
        let tx = reader.unchecked_transaction().unwrap();
        let error = header_source(&tx).expect_err("locked");
        assert_eq!(
            error.sqlite_error_code(),
            Some(rusqlite::ErrorCode::DatabaseBusy)
        );
        conn.execute_batch("COMMIT").unwrap();
        assert_eq!(header_source(&tx).unwrap(), ITEM_TABLE_HEADERS);
    }

    #[test]
    fn an_item_table_header_change_moves_only_its_own_conversation() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = tmp.path().join("state.vscdb");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE ItemTable (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB);
             CREATE TABLE cursorDiskKV (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB);",
        )
        .unwrap();
        let state = |name: &str| {
            let list = serde_json::json!({"allComposers": [
                {"composerId": "a", "name": name}, {"composerId": "b", "name": "kept"}
            ]});
            // Stored as bytes: the column is a BLOB.
            conn.execute(
                "INSERT INTO ItemTable VALUES ('composer.composerHeaders', ?1)",
                [list.to_string().into_bytes()],
            )
            .unwrap();
            let shapes = conversation_shapes(&db).expect("readable");
            ["a", "b"].map(|id| shapes.shape(id))
        };
        let before = state("first");
        let after = state("second");
        assert_ne!(before[0], after[0], "the renamed chat");
        assert_eq!(before[1], after[1], "the other chat did not change");
    }

    #[test]
    fn enrichment_recovers_bubble_type_from_conversation_headers() {
        let (_tmp, db) = fixture_db();
        let conn = Connection::open(&db).unwrap();
        let id = "aaaa1111-bbbb-cccc-dddd-eeeeeeeeeeee";
        // Some bubbles carry no `type`; the IDE reader takes it from the
        // conversation headers, and enrichment must do the same.
        conn.execute(
            "INSERT INTO cursorDiskKV (key, value) VALUES (?1, ?2)",
            rusqlite::params![
                format!("bubbleId:{id}:b2"),
                serde_json::json!({"text":"Second question","bubbleId":"b2","createdAt":"2026-07-01T21:30:00.000Z"}).to_string()
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cursorDiskKV (key, value) VALUES (?1, ?2)",
            rusqlite::params![
                format!("composerData:{id}"),
                serde_json::json!({"fullConversationHeadersOnly":[{"bubbleId":"b1","type":1},{"bubbleId":"b2","type":1}]}).to_string()
            ],
        )
        .unwrap();
        let sessions = load_cursor_ide_sessions_from(&db);
        let mut messages = parse_cursor_ide(&sessions[0]);
        assert_eq!(messages.len(), 2, "IDE reader sees both bubbles");
        for m in &mut messages {
            m.timestamp.clear();
            m.uuid.clear();
        }
        merge_message_timestamps(
            &mut messages,
            &load_bubbles_as_messages(&conn, &sessions[0]),
        );
        assert_eq!(messages[0].timestamp, "2026-07-01T21:25:09.594Z");
        assert_eq!(messages[1].timestamp, "2026-07-01T21:30:00.000Z");
    }

    #[test]
    fn unique_text_fallback_applies_when_uuid_is_not_a_bubble_id() {
        let (_tmp, db) = fixture_db();
        let sessions = load_cursor_ide_sessions_from(&db);
        let original = parse_cursor_ide(&sessions[0]).remove(0);
        let mut message = original.clone();
        message.uuid = "msg_01X-not-a-bubble-id".into();
        message.timestamp.clear();
        let mut messages = vec![message];
        merge_message_timestamps(&mut messages, std::slice::from_ref(&original));
        assert_eq!(messages[0].timestamp, original.timestamp);
    }

    #[test]
    fn cursor_ide_enrichment_preserves_content_and_rejects_ambiguous_matches() {
        let (_tmp, db) = fixture_db();
        let sessions = load_cursor_ide_sessions_from(&db);
        let original = parse_cursor_ide(&sessions[0]).remove(0);
        let mut unknown = original.clone();
        unknown.uuid.clear();
        unknown.timestamp.clear();
        let mut messages = vec![unknown.clone()];
        merge_message_timestamps(&mut messages, std::slice::from_ref(&original));
        assert_eq!(messages[0].timestamp, original.timestamp);
        assert_eq!(messages[0].content, unknown.content);
        assert!(messages[0].uuid.is_empty());

        let mut repeated = vec![unknown.clone(), unknown.clone()];
        merge_message_timestamps(&mut repeated, std::slice::from_ref(&original));
        assert!(repeated.iter().all(|m| m.timestamp.is_empty()));
        let mut repeated_bubbles = vec![unknown.clone()];
        merge_message_timestamps(&mut repeated_bubbles, &[original.clone(), original.clone()]);
        assert!(repeated_bubbles[0].timestamp.is_empty());

        let mut native = original.clone();
        native.timestamp = "2026-09-07T10:00:00Z".into();
        let mut with_native = vec![native.clone()];
        merge_message_timestamps(&mut with_native, std::slice::from_ref(&original));
        assert_eq!(with_native[0].timestamp, native.timestamp);

        unknown.uuid = original.uuid.clone();
        unknown.content = "same ID, richer transcript text with tools".into();
        let mut by_id = vec![unknown];
        merge_message_timestamps(&mut by_id, std::slice::from_ref(&original));
        assert_eq!(by_id[0].timestamp, original.timestamp);
        assert_eq!(
            by_id[0].content,
            "same ID, richer transcript text with tools"
        );
    }
}
