//! Replaceable lexical retrieval over a disposable, incrementally refreshed index.
//! Source transcripts remain authoritative. See docs/search-architecture.md.
use crate::cursor_ide::ConversationShapes;
use crate::parser::{
    cap_excerpt, clean_first_prompt, is_noise, snippet_around_match, strip_terminal_controls,
};
use crate::search::{
    SearchMatch, SearchResult, direct_session_search, parse_timeframe_duration, similar_search,
};
use crate::session::{
    ClaudeTail, Message, Session, parse_any_timestamp, parse_claude_jsonl_from,
    read_session_messages,
};
use chrono::{DateTime, Utc};
use rayon::prelude::*;
use rusqlite::{Connection, ErrorCode, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::hash::BuildHasher;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

pub type SearchError = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T> = std::result::Result<T, SearchError>;
// v3 is still writable by clients that ignore profile ownership. Never
// adopt or seed from their shared database.
pub const INDEX_FILENAME: &str = "search-v5.db";
/// Earlier generations have another schema: v1 wrote full-text rows through
/// an insert trigger, v2 had no tool-output column, v3 had no profile owner, v4
/// ranked from the tables that hold message text. An older binary sharing the
/// directory would recreate its own schema, so they are not migrated in place:
/// a new file is used and the old one emptied once idle.
const PREVIOUS_INDEX_FILENAMES: [&str; 4] = [
    "search-v1.db",
    "search-v2.db",
    "search-v3.db",
    "search-v4.db",
];
const PREVIOUS_INDEX_GRACE: Duration = Duration::from_secs(7 * 86_400);
/// An emptied database is a few pages; anything at or below this is done.
const RECLAIMED_SIZE: u64 = 64 * 1024;
const RECLAIM_TIMEOUT: Duration = Duration::from_millis(250);
// Bump for parser, timestamp, chunking or tokenization changes that require
// re-extracting unchanged sources without changing the relational schema.
const EXTRACTION_VERSION: u32 = 5;
const MAX_ANALYZER_TOKENS: usize = 128;
const MAX_PHRASE_TOKENS: usize = 32;
const MAX_PASSAGE_CHARS: usize = 1600;
const PASSAGE_OVERLAP: usize = 200;
// Each batch is one transaction and one FTS5 flush: larger batches mean fewer
// flushes and merges. Batches are bounded by session count and by source
// bytes, so a run of large transcripts cannot pile up parsed text in memory or
// hold the write lock for long.
const PARSE_BATCH_SIZE: usize = 64;
const PARSE_BATCH_BYTES: u64 = 32 << 20;
// A Cursor IDE conversation lives in a database shared by every chat, and a
// CLI store is read for metadata only, so their file sizes say nothing about
// the text parsed; they weigh at most this much in a batch.
const SHARED_DATABASE_WEIGHT: u64 = 4 << 20;
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
/// A checkpoint after removals truncates the WAL only once it has grown past
/// this; otherwise it is passive and never waits on readers or writers.
const WAL_TRUNCATE_ABOVE: u64 = 4 << 20;
/// FTS5 merge work after removals: a few bounded passes, each writing at most
/// this many leaf pages, rather than an 'optimize' that rewrites the index.
const MERGE_PAGES: i64 = 64;
const MERGE_ROUNDS: usize = 4;
/// Pages freed by removed sessions stay on SQLite's free list until a VACUUM.
/// One runs detached from the search (`chat-history maintain`) once the free
/// list is at least this large and this share of the file, then not again for
/// a day. The run leaves a marker file beside the index.
const COMPACT_MIN_FREE: u64 = 32 << 20;
const COMPACT_MIN_SHARE: f64 = 0.25;
const COMPACT_COOLDOWN: Duration = Duration::from_secs(24 * 3600);
const MAINTAINED_SUFFIX: &str = ".maintained";
const MAINTAINING_SUFFIX: &str = ".maintaining";
/// A maintenance lock older than this belongs to a run that died: a VACUUM
/// of even a large index takes seconds.
const MAINTAINING_STALE: Duration = Duration::from_secs(10 * 60);
const WRITER_STALL: Duration = Duration::from_secs(10);
const CACHE_MISMATCH_ATTEMPTS: usize = 3;
const SNIPPET_CHARS: usize = 400;
/// BM25 weight of tool output (command output, file reads) relative to the
/// conversation text at 1.0: long logs repeat a term many times and would
/// otherwise outrank the message where it was discussed.
const TOOL_OUTPUT_WEIGHT: f64 = 0.3;

/// Every match with what ranking needs. A common word matches hundreds of
/// thousands of passages, so this must not read `passages` or `messages`: they
/// hold the text, and one read per match takes seconds when the index is not
/// in the page cache.
const CANDIDATES_SQL: &str = "
    SELECT message_id, session_id, -bm25(passages_fts, 1.0, 3.0, 2.0, 0.5, 0.5, ?4),
           candidates.id, ordinal, timestamp
    FROM passages_fts
    JOIN candidates ON candidates.id = passages_fts.rowid
    WHERE passages_fts MATCH ?1
      AND (?2 IS NULL OR timestamp >= ?2 OR ordinal = 0)
      AND (?3 != 'errors' OR errors = 1)
      AND (?3 != 'tools' OR tools = 1)
      AND (?3 != 'files' OR files = 1)";

pub(crate) fn grouped_message_oversample(limit: usize) -> usize {
    limit.saturating_mul(6)
}

pub struct SearchRequest<'a> {
    /// Sessions already selected by source, project, branch, date and sidechains.
    pub sessions: &'a [Session],
    pub query: &'a str,
    pub scope: &'a str,
    pub limit: usize,
    pub timeframe: Option<&'a str>,
    pub group_by_session: bool,
}

/// Engines return the same result contract; CLI rendering knows no index details.
pub trait SearchBackend {
    fn search(&mut self, request: &SearchRequest<'_>) -> Result<Vec<SearchResult>>;
}

/// `--scope similar` keeps its own word-overlap ranking over user messages.
fn similar(request: &SearchRequest<'_>) -> Vec<SearchResult> {
    let results = similar_search(
        request.sessions,
        request.query,
        if request.group_by_session {
            grouped_message_oversample(request.limit)
        } else {
            request.limit
        },
        request.timeframe,
    );
    if request.group_by_session {
        crate::search::group_results(results, request.limit)
    } else {
        results
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct SyncStats {
    pub updated: usize,
    pub unchanged: usize,
    pub removed: usize,
}

pub struct Bm25Backend {
    conn: Connection,
}

// A project/source filter keeps corpus statistics. Switching provider
// roots changes the corpus itself, so its term frequencies must be isolated.
fn profile_id() -> String {
    let mut hash = blake3::Hasher::new();
    for root in [
        crate::session::claude_projects_dir(),
        crate::session::codex_home(),
        crate::session::user_home()
            .unwrap_or_default()
            .join(".cursor"),
        crate::cursor_ide::cursor_user_dir(),
        crate::agent_host::grok_home().unwrap_or_default(),
    ] {
        // Remove redundant separators and trailing slashes without resolving
        // symlinks or collapsing ".." through them.
        let root = std::path::absolute(&root).unwrap_or(root);
        let normalized: PathBuf = root.components().collect();
        hash.update(normalized.as_os_str().as_encoded_bytes())
            .update(&[0]);
    }
    hash.finalize().to_hex()[..32].to_owned()
}

fn profile_dir(profile: &str) -> String {
    format!("profile-{profile}")
}

/// When a sandbox needs a temporary copy, prefer this profile's existing
/// subdirectory over a root index that belongs to another profile.
pub fn prepare_cache() -> Option<PathBuf> {
    crate::cache_dir::prepare_profile(INDEX_FILENAME, &profile_dir(&profile_id()))
}

fn has_profile_table(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='index_profile')",
        [],
        |r| r.get(0),
    )?)
}

fn profile_matches(conn: &Connection, profile: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM index_profile WHERE id=1 AND profile=?1)",
        [profile],
        |r| r.get(0),
    )?)
}

// All writers of this generation honor the same first-writer binding.
// Keep the warm path read-only so searches can share a busy index.
fn owns_index(conn: &Connection, profile: &str) -> Result<bool> {
    if !has_profile_table(conn)? {
        let tx = begin_immediate(conn)?;
        tx.execute_batch("CREATE TABLE IF NOT EXISTS index_profile (id INTEGER PRIMARY KEY, profile TEXT NOT NULL)")?;
        tx.execute(
            "INSERT OR IGNORE INTO index_profile VALUES (1, ?1)",
            [profile],
        )?;
        tx.commit()?;
    }
    profile_matches(conn, profile)
}

fn session_key(session: &Session) -> String {
    // Include source and path: providers can reuse IDs, as can separate profiles.
    serde_json::to_string(&(&session.source, &session.id, &session.file)).unwrap()
}

/// What the index identifies a session by. Every search reads all of them, so
/// the text key itself is kept apart, in `session_keys`.
type KeyHash = [u8; 16];

fn key_hash(session: &Session) -> KeyHash {
    let mut hash = KeyHash::default();
    hash.copy_from_slice(&blake3::hash(session_key(session).as_bytes()).as_bytes()[..16]);
    hash
}

fn indexed_session_keys_match(conn: &Connection, corpus: &[Session]) -> Result<bool> {
    let mut stmt = conn.prepare("SELECT key_hash FROM sessions")?;
    let indexed = stmt
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<HashSet<KeyHash>>>()?;
    Ok(corpus.iter().all(|s| indexed.contains(&key_hash(s))))
}

fn source_gone(key: &str) -> bool {
    let Ok((source, id, file)) = serde_json::from_str::<(String, String, String)>(key) else {
        return true;
    };
    match fs::symlink_metadata(&file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
        Ok(_) if source == "cursor-ide" => crate::cursor_ide::open_ro(Path::new(&file))
            .and_then(|c| {
                c.query_row(
                    "SELECT count(*) FROM cursorDiskKV WHERE key = ?1",
                    [format!("composerData:{id}")],
                    |r| r.get::<_, i64>(0),
                )
                .ok()
            })
            .is_some_and(|n| n == 0),
        Ok(_) => false,
    }
}

fn is_corrupt(error: &SearchError) -> bool {
    error
        .downcast_ref::<rusqlite::Error>()
        .and_then(rusqlite::Error::sqlite_error_code)
        .is_some_and(|code| matches!(code, ErrorCode::NotADatabase | ErrorCode::DatabaseCorrupt))
}

/// Another process may already have reset and refilled the cache, so only a
/// database that still fails its checks is wiped. Damage is not confined to
/// `sessions`: the passage b-tree and the FTS segments are probed as well.
fn cache_is_healthy(conn: &Connection) -> bool {
    let ok = |sql: &str| conn.query_row(sql, [], |r| r.get::<_, String>(0));
    conn.query_row("SELECT count(*) FROM sessions", [], |r| r.get::<_, i64>(0))
        .is_ok()
        && ok("PRAGMA quick_check(1)").is_ok_and(|v| v == "ok")
        && conn
            .execute(
                "INSERT INTO passages_fts(passages_fts) VALUES ('integrity-check')",
                [],
            )
            .is_ok()
}

fn reset_in_place(dir: &Path) -> Result<()> {
    let conn = Connection::open(dir.join(INDEX_FILENAME))?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    if cache_is_healthy(&conn) {
        return Ok(());
    }
    reset_database(&conn)
}

/// Empties a database under SQLite's own locking, so connections other
/// processes hold stay valid and see an empty schema on their next statement.
fn reset_database(conn: &Connection) -> Result<()> {
    conn.set_db_config(
        rusqlite::config::DbConfig::SQLITE_DBCONFIG_RESET_DATABASE,
        true,
    )?;
    let vacuum = conn.execute_batch("VACUUM");
    conn.set_db_config(
        rusqlite::config::DbConfig::SQLITE_DBCONFIG_RESET_DATABASE,
        false,
    )?;
    vacuum?;
    Ok(())
}

/// Best-effort space reclaim of a previous index generation. Nothing proves a
/// file is unopened, so it is never unlinked: it is emptied in place through
/// SQLite, which an older binary still holding it handles as a fresh cache.
/// Only a regular file holding our tables and not written for a week is
/// touched. An older binary that only read it in that time rebuilds it; a
/// concurrent writer makes the reset wait briefly, then give up until a later
/// run.
fn reclaim_previous_generations(dir: &Path) {
    for stale in PREVIOUS_INDEX_FILENAMES {
        let path = dir.join(stale);
        // Not followed: a symlink can lead to a file outside the cache.
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        let in_use = ["-wal", "-shm", "-journal"]
            .iter()
            .any(|suffix| dir.join(format!("{stale}{suffix}")).exists());
        let idle = meta
            .modified()
            .ok()
            .and_then(|m| m.elapsed().ok())
            .is_some_and(|age| age >= PREVIOUS_INDEX_GRACE);
        if !meta.is_file() || in_use || !idle || meta.len() <= RECLAIMED_SIZE {
            continue;
        }
        let Ok(conn) = Connection::open(&path) else {
            continue;
        };
        if conn.busy_timeout(RECLAIM_TIMEOUT).is_err() {
            continue;
        }
        // Every release that wrote these files created these four tables.
        let is_index = conn.query_row(
            "SELECT count(*) = 4 FROM sqlite_schema WHERE type = 'table'
             AND name IN ('sessions', 'messages', 'passages', 'passages_fts')",
            [],
            |r| r.get(0),
        );
        if let Ok(true) = is_index {
            let _ = reset_database(&conn);
        }
    }
}

/// Index-sync progress on stderr. A terminal gets one line rewritten in
/// place and cleared when the search ends. Anything else, such as an agent
/// capturing output, gets at most one line, and only when the sync is slow
/// enough to notice.
struct Progress {
    terminal: bool,
    last: Instant,
    /// A line has been printed (off a terminal, the only one).
    shown: bool,
    /// A terminal line is on screen and not yet cleared.
    active: bool,
}

impl Progress {
    const INTERVAL: Duration = Duration::from_millis(750);

    fn new() -> Self {
        use std::io::IsTerminal;
        Self::starting_at(std::io::stderr().is_terminal(), Instant::now())
    }

    fn starting_at(terminal: bool, start: Instant) -> Self {
        Self {
            terminal,
            last: start,
            shown: false,
            active: false,
        }
    }

    /// What to print now, if anything.
    fn tick(&mut self, done: usize, total: usize, now: Instant) -> Option<String> {
        if now.duration_since(self.last) < Self::INTERVAL || (self.shown && !self.terminal) {
            return None;
        }
        self.last = now;
        self.shown = true;
        self.active = self.terminal;
        // The same index may be in memory and rebuilt next time, so this
        // makes no promise about later searches.
        Some(if self.terminal {
            format!("\rUpdating search index: {done}/{total} changed sessions")
        } else {
            format!("Updating search index ({total} changed sessions)…\n")
        })
    }

    /// What clears the terminal line once the search is done.
    fn finish(&self) -> Option<String> {
        self.active.then(|| "\r\x1b[2K".to_string())
    }

    /// Clears the terminal line now, so other output starts on a clean line.
    fn clear(&mut self) -> Option<String> {
        let clear = self.finish();
        self.active = false;
        clear
    }

    /// Prints a warning on its own line, clearing any progress first.
    fn warn(&mut self, message: &str) {
        if let Some(clear) = self.clear() {
            eprint!("{clear}");
        }
        eprintln!("{message}");
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        if let Some(clear) = self.clear() {
            eprint!("{clear}");
        }
    }
}

fn sync_corpus(
    backend: &mut Bm25Backend,
    corpus: &[Session],
    rebuild: bool,
    progress: &mut Progress,
) -> Result<SyncStats> {
    let start = Instant::now();
    let result = backend.sync_with_progress(corpus, rebuild, |done, total| {
        if let Some(line) = progress.tick(done, total, Instant::now()) {
            eprint!("{line}");
        }
    });
    if crate::cache_dir::trace_enabled()
        && let Ok(stats) = &result
    {
        eprintln!(
            "chat-history sync updated={} unchanged={} removed={} ms={}",
            stats.updated,
            stats.unchanged,
            stats.removed,
            start.elapsed().as_millis()
        );
    }
    result
}

fn memory_search(
    corpus: &[Session],
    request: &SearchRequest<'_>,
    rebuild: bool,
    progress: &mut Progress,
) -> Result<Vec<SearchResult>> {
    if crate::cache_dir::trace_enabled() {
        eprintln!("chat-history cache=memory");
    }
    let mut backend = Bm25Backend::open(None)?;
    sync_corpus(&mut backend, corpus, rebuild, progress)?;
    backend.search(request)
}

/// Search an index that could not be brought up to date, if it holds any
/// sessions at all; an empty one would only hide every result.
fn stale_search(
    backend: &mut Bm25Backend,
    request: &SearchRequest<'_>,
) -> Option<Vec<SearchResult>> {
    let indexed: i64 = backend
        .conn
        .query_row("SELECT count(*) FROM sessions", [], |r| r.get(0))
        .ok()?;
    if indexed == 0 {
        return None;
    }
    backend.search(request).ok()
}

fn refresh_empty_selection(
    dir: &Path,
    profile: &str,
    corpus: &[Session],
    rebuild: bool,
    progress: &mut Progress,
) -> Result<()> {
    let path = dir.join(INDEX_FILENAME);
    if !path.is_file() {
        return Ok(());
    }
    // The normal open path can create or claim an index. Here only maintain
    // an existing one bound to this exact set of provider roots.
    let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    if !has_profile_table(&conn)? || !profile_matches(&conn, profile)? {
        return Ok(());
    }
    conn.pragma_update(None, "foreign_keys", true)?;
    conn.pragma_update(None, "secure_delete", "ON")?;
    let mut backend = Bm25Backend { conn };
    if rebuild {
        sync_corpus(&mut backend, corpus, true, progress)?;
    } else {
        let live = corpus.iter().map(key_hash).collect();
        backend.prune_missing(&live, &read_existing(&backend.conn)?, false)?;
    }
    backend.finish_disk_search(dir);
    Ok(())
}

/// CLI orchestration. Cache failures preserve BM25 semantics using an ephemeral
/// index; malformed user queries remain errors rather than triggering a rebuild.
pub fn search_corpus(
    corpus: &[Session],
    request: &SearchRequest<'_>,
    directory: Option<&Path>,
    rebuild: bool,
) -> Result<Vec<SearchResult>> {
    if request.limit == 0 {
        return Ok(Vec::new());
    }
    let empty = request.sessions.is_empty();
    if empty && (directory.is_none() || crate::scoring::is_uuid(request.query)) {
        return Ok(Vec::new());
    }
    if let Some(results) = direct_session_search(request.sessions, request.query, request.timeframe)
    {
        return Ok(results);
    }
    if request.scope == "similar" {
        return Ok(similar(request));
    }
    if match_query(request.query)?.is_none() {
        return Ok(Vec::new());
    }
    let mut progress = Progress::new();
    let Some(dir) = directory else {
        return memory_search(corpus, request, rebuild, &mut progress);
    };
    let profile = profile_id();
    let separate = dir.join(profile_dir(&profile));
    let mut dir = if separate.join(INDEX_FILENAME).is_file() {
        separate.as_path()
    } else {
        dir
    };
    if empty {
        // Filters can exclude every session even when the full corpus is large.
        // Only an explicit rebuild should reparse that corpus here.
        if let Err(error) = refresh_empty_selection(dir, &profile, corpus, rebuild, &mut progress) {
            progress.warn(&format!(
                "Warning: could not refresh search cache ({error})."
            ));
        }
        return Ok(Vec::new());
    }
    if dir != separate {
        // After an upgrade this profile may be the first to claim the shared
        // directory, and then it never opens its own one again.
        reclaim_previous_generations(&separate);
    }
    let mut reset_done = false;
    for attempt in 0..CACHE_MISMATCH_ATTEMPTS {
        let mut backend = match Bm25Backend::open(Some(dir)) {
            Ok(backend) => backend,
            Err(error) if is_corrupt(&error) && !reset_done => {
                reset_done = true;
                progress.warn(&format!(
                    "Warning: search cache is corrupt ({error}); resetting it in place."
                ));
                if let Err(e) = reset_in_place(dir) {
                    progress.warn(&format!("Warning: search cache reset failed ({e})."));
                }
                continue;
            }
            Err(error) => {
                progress.warn(&format!("Warning: search cache unavailable ({error}); searching with an in-memory BM25 index."));
                return memory_search(corpus, request, rebuild, &mut progress);
            }
        };
        match owns_index(&backend.conn, &profile) {
            Ok(true) => {}
            Ok(false) if dir != separate => {
                dir = &separate;
                continue;
            }
            other => {
                progress.warn(&format!("Warning: cannot verify search cache profile ({other:?}); searching with an in-memory BM25 index."));
                return memory_search(corpus, request, rebuild, &mut progress);
            }
        }
        if crate::cache_dir::trace_enabled() {
            let path_id = blake3::hash(dir.as_os_str().as_encoded_bytes()).to_hex();
            eprintln!(
                "chat-history cache=disk id={} profile={} selected={}",
                &path_id[..12],
                &profile[..12],
                request.sessions.len()
            );
        }
        if let Err(error) = sync_corpus(&mut backend, corpus, rebuild, &mut progress) {
            if error.to_string().starts_with("no such table")
                && attempt + 1 < CACHE_MISMATCH_ATTEMPTS
            {
                drop(backend);
                continue;
            }
            if is_corrupt(&error) && !reset_done {
                reset_done = true;
                drop(backend);
                progress.warn(&format!(
                    "Warning: search cache is corrupt ({error}); resetting it in place."
                ));
                if let Err(e) = reset_in_place(dir) {
                    progress.warn(&format!("Warning: search cache reset failed ({e})."));
                }
                continue;
            }
            // Another process holding the write lock (a VACUUM, a long sync)
            // or a full disk: the index on disk is still readable, and far
            // cheaper to search as it stands than rebuilding it in memory.
            if !rebuild && let Some(results) = stale_search(&mut backend, request) {
                progress.warn(&format!("Warning: could not update search cache ({error}); results may miss sessions changed since the last update."));
                return Ok(results);
            }
            progress.warn(&format!("Warning: could not save search cache ({error}); searching with an in-memory BM25 index."));
            return memory_search(corpus, request, rebuild, &mut progress);
        }
        match backend.search(request) {
            Ok(results) => match indexed_session_keys_match(&backend.conn, corpus) {
                Ok(true) => {
                    backend.finish_disk_search(dir);
                    return Ok(results);
                }
                Ok(false) if attempt + 1 < CACHE_MISMATCH_ATTEMPTS => {}
                Ok(false) => {
                    progress.warn("Warning: search cache replaced during retrieval; searching with an in-memory BM25 index.");
                    break;
                }
                Err(error) => {
                    progress.warn(&format!("Warning: search cache query failed ({error}); searching with an in-memory BM25 index."));
                    return memory_search(corpus, request, rebuild, &mut progress);
                }
            },
            Err(error) if is_corrupt(&error) && !reset_done => {
                // Damaged postings surface at MATCH time, after a clean sync.
                reset_done = true;
                drop(backend);
                progress.warn(&format!(
                    "Warning: search cache is corrupt ({error}); resetting it in place."
                ));
                if let Err(e) = reset_in_place(dir) {
                    progress.warn(&format!("Warning: search cache reset failed ({e})."));
                }
            }
            Err(error) => {
                progress.warn(&format!("Warning: search cache query failed ({error}); searching with an in-memory BM25 index."));
                return memory_search(corpus, request, rebuild, &mut progress);
            }
        }
    }
    memory_search(corpus, request, rebuild, &mut progress)
}

#[derive(Clone, Deserialize, Serialize)]
struct CursorStamp {
    path: PathBuf,
    observed: Option<String>,
    digest: String,
    /// The conversation's shape when `digest` was last known to match it.
    #[serde(default)]
    shape: Option<String>,
    /// When `digest` was last hashed from the conversation's text, in
    /// milliseconds since the epoch.
    #[serde(default)]
    verified: Option<u64>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Fingerprint {
    version: u32,
    /// Hashes of the session's metadata and of its source's state, in that
    /// order (see `signature`). Every search loads all of these records, so
    /// they hold no session text.
    signature: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cursor: Option<CursorStamp>,
    /// Where the last parse of a Claude transcript stopped, so the next one
    /// can continue from there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tail: Option<ClaudeTail>,
}

const SIGNATURE_PART: usize = 32;

fn signature(session: &Session, source: &impl Serialize) -> Option<String> {
    let part = |json: String| blake3::hash(json.as_bytes()).to_hex()[..SIGNATURE_PART].to_owned();
    Some(part(serde_json::to_string(session).ok()?) + &part(serde_json::to_string(source).ok()?))
}

impl Fingerprint {
    /// Whether both describe the same session metadata, whatever became of
    /// the source.
    fn same_metadata(&self, other: &Self) -> bool {
        let metadata = |f: &Self| Some(f.signature.as_ref()?.get(..SIGNATURE_PART)?.to_owned());
        metadata(self).is_some_and(|m| Some(m) == metadata(other))
    }

    fn matches(&self, other: &Self) -> bool {
        self.version == other.version
            && self.signature.is_some()
            && self.signature == other.signature
    }
}

/// One snapshot for the plan and one per parse batch. An unstamped
/// snapshot may guide this batch, but can never certify a durable digest.
#[derive(Default)]
struct CursorShapes(Mutex<HashMap<PathBuf, Option<Arc<ConversationShapes>>>>);

impl CursorShapes {
    fn load(&self, db: &Path, refresh: bool) -> Option<Arc<ConversationShapes>> {
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(loaded) = map.get(db) {
            return loaded.clone();
        }
        // The plan starts from the snapshot discovery took; a parse that asks
        // for a refresh gets the database as it is now.
        let loaded = if refresh {
            crate::cursor_ide::current_shapes(db)
        } else {
            crate::cursor_ide::latest_shapes(db)
        };
        map.insert(db.to_path_buf(), loaded.clone());
        loaded
    }
}

/// A conversation Cursor updated inside this window, or whose rows are among
/// the newest in the database, is hashed from its text whenever the database
/// changes: its rows may be edited in place while a reply streams. Older
/// conversations are trusted to their shape.
const ACTIVE_WINDOW: Duration = Duration::from_secs(24 * 3600);
/// How long a shape-trusted digest stands before the text is hashed again,
/// plus a per-conversation share of the same length, so conversations come
/// due a few per search rather than all at once.
const VERIFY_INTERVAL: Duration = Duration::from_secs(3600);

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The session changed inside [`ACTIVE_WINDOW`], or when it changed is unknown.
fn recently_active(session: &Session, now_ms: u64) -> bool {
    parse_any_timestamp(&session.modified)
        .map(|t| t.timestamp_millis().max(0) as u64)
        .is_none_or(|modified| now_ms.saturating_sub(modified) < ACTIVE_WINDOW.as_millis() as u64)
}

/// Whether the digest saved in `previous` is due to be hashed from the text
/// again: never hashed with a shape, or older than [`VERIFY_INTERVAL`] plus
/// this conversation's share of a second interval.
fn verify_due(previous: &CursorStamp, id: &str, now_ms: u64) -> bool {
    let Some(verified) = previous.verified else {
        return true;
    };
    let interval = VERIFY_INTERVAL.as_millis() as u64;
    let hash = blake3::hash(id.as_bytes());
    let share = u64::from_le_bytes(hash.as_bytes()[..8].try_into().unwrap()) % interval;
    now_ms.saturating_sub(verified) >= interval + share
}

/// Whether the digest saved in `previous` still describes a conversation of
/// this `shape` without hashing its text again.
fn digest_still_valid(
    previous: &CursorStamp,
    shape: &str,
    active: bool,
    id: &str,
    now_ms: u64,
) -> bool {
    !active && previous.shape.as_deref() == Some(shape) && !verify_due(previous, id, now_ms)
}

fn fingerprint(
    session: &Session,
    previous: Option<&Fingerprint>,
    shapes: &CursorShapes,
    refresh: bool,
) -> Option<Fingerprint> {
    let path = Path::new(&session.file);
    let sqlite = session.sqlite_backed();
    let ide = session.source == "cursor-ide";
    // SQLite conversation bytes, rather than the entire file's mtime, are the
    // authoritative dependency for IDE rows. Files retain conservative stats.
    let source = if ide {
        None
    } else {
        let stamp = crate::catalog::fingerprint(path, sqlite)?;
        Some(if session.source == "grok-desktop" {
            format!("{}:{stamp}", crate::agent_host::PROMPT_VERSION)
        } else {
            stamp
        })
    };
    let cursor = if ide || (session.source == "cursor" && !session.is_cursor_store_only()) {
        let db = if ide {
            path.to_path_buf()
        } else {
            crate::cursor_ide::global_vscdb()
        };
        let previous = previous
            .and_then(|p| p.cursor.as_ref())
            .filter(|p| p.path == db);
        let (observed, digest, shape, verified) = match fs::metadata(&db) {
            Ok(_) => {
                let now = now_ms();
                let current = crate::catalog::fingerprint(&db, true);
                match previous {
                    // The database has not changed since this digest was saved:
                    // one stat, no read. A digest once reused on its shape
                    // still comes due for a hash from the text.
                    Some(p)
                        if current.is_some()
                            && p.observed == current
                            && !verify_due(p, &session.id, now) =>
                    {
                        (current, p.digest.clone(), p.shape.clone(), p.verified)
                    }
                    _ => {
                        let shapes = shapes.load(&db, refresh);
                        let observed = shapes.as_ref().and_then(|s| s.stamp.clone());
                        let shape = shapes.as_ref().map(|s| s.shape(&session.id));
                        match previous {
                            // The database changed, but this conversation's rows did not.
                            Some(p)
                                if shape.as_deref().is_some_and(|s| {
                                    let active = recently_active(session, now)
                                        || shapes
                                            .as_ref()
                                            .is_some_and(|s| s.recently_written(&session.id));
                                    digest_still_valid(p, s, active, &session.id, now)
                                }) =>
                            {
                                (observed, p.digest.clone(), shape, p.verified)
                            }
                            _ => {
                                let digest =
                                    crate::cursor_ide::conversation_fingerprint(&db, &session.id)?;
                                let after = crate::catalog::fingerprint(&db, true);
                                let observed = if observed == after { observed } else { None };
                                (observed, digest, shape, Some(now))
                            }
                        }
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && !ide => {
                (None, "missing".into(), None, None)
            }
            Err(_) => return None,
        };
        Some(CursorStamp {
            path: db,
            observed,
            digest,
            shape,
            verified,
        })
    } else {
        None
    };
    let signature = signature(
        session,
        &(source, cursor.as_ref().map(|c| (&c.path, &c.digest))),
    )?;
    Some(Fingerprint {
        version: EXTRACTION_VERSION,
        signature: Some(signature),
        cursor,
        tail: previous.and_then(|p| p.tail.clone()),
    })
}

// A metadata-only invalidation can touch thousands of tiny SDK logs.
// Validate all bytes, all extracted fields and the stamp across the read.
// The caller updates only the fingerprint using a compare-and-swap.
fn unchanged_small_claude(
    session: &Session,
    now: &Fingerprint,
    previous: &Fingerprint,
    shapes: &CursorShapes,
) -> bool {
    if session.source != "claude" || previous.version != EXTRACTION_VERSION {
        return false;
    }
    let Some(tail) = &previous.tail else {
        return false;
    };
    now.same_metadata(previous)
        && tail.covers_unchanged_file(Path::new(&session.file))
        && fingerprint(session, Some(previous), shapes, false)
            .is_some_and(|after| now.matches(&after))
}

/// The transcript, or for IDE rows the shared database, was modified inside
/// the racy window.
fn still_written(session: &Session) -> bool {
    let sqlite = session.sqlite_backed();
    crate::catalog::recently_written(Path::new(&session.file), sqlite)
}

impl Bm25Backend {
    /// None builds an ephemeral index with identical ranking semantics.
    pub fn open(directory: Option<&Path>) -> Result<Self> {
        let conn = if let Some(dir) = directory {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(dir)?;
            reclaim_previous_generations(dir);
            let path = dir.join(INDEX_FILENAME);
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            match options.open(&path) {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
            Connection::open(path)?
        } else {
            Connection::open_in_memory()?
        };
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.pragma_update(None, "foreign_keys", true)?;
        if directory.is_some() {
            conn.pragma_update(None, "secure_delete", "ON")?;
            conn.pragma_update(None, "journal_size_limit", 67_108_864)?;
            let started = Instant::now();
            loop {
                let mode = conn
                    .query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))
                    .and_then(|m| {
                        if m == "wal" {
                            Ok(m)
                        } else {
                            conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))
                        }
                    });
                match mode {
                    Ok(m) if m == "wal" => break,
                    Err(e)
                        if e.sqlite_error_code() == Some(ErrorCode::DatabaseBusy)
                            && started.elapsed() < BUSY_TIMEOUT =>
                    {
                        std::thread::sleep(Duration::from_millis(10))
                    }
                    Ok(_) if started.elapsed() < BUSY_TIMEOUT => {
                        std::thread::sleep(Duration::from_millis(10))
                    }
                    Ok(m) => return Err(format!("could not enable WAL (journal_mode={m})").into()),
                    Err(e) => return Err(e.into()),
                }
            }
        }
        let core_tables: i64 = conn.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name IN (
             'sessions', 'session_keys', 'messages', 'passages', 'candidates')",
            [],
            |r| r.get(0),
        )?;
        if core_tables != 0 && core_tables != 5 {
            return Err("Search cache has incomplete message tables; remove the disposable search database to recreate it.".into());
        }
        let initialized: bool = conn.query_row(
            "SELECT count(*) = 9 FROM sqlite_schema WHERE name IN (
             'sessions', 'session_keys', 'messages', 'messages_session', 'passages',
             'passages_message', 'candidates', 'passages_fts', 'passages_delete')",
            [],
            |r| r.get(0),
        )?;
        if !initialized {
            let tx = begin_immediate(&conn)?;
            let initialized: bool = tx.query_row(
                "SELECT count(*) = 9 FROM sqlite_schema WHERE name IN (
                 'sessions', 'session_keys', 'messages', 'messages_session', 'passages',
                 'passages_message', 'candidates', 'passages_fts', 'passages_delete')",
                [],
                |r| r.get(0),
            )?;
            if !initialized {
                tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS sessions (
                id INTEGER PRIMARY KEY,
                key_hash BLOB NOT NULL UNIQUE, fingerprint TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS session_keys (
                session_id INTEGER PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
                key TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS messages (
                id INTEGER PRIMARY KEY,
                session_id INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                ordinal INTEGER NOT NULL, payload TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS messages_session ON messages(session_id, ordinal);
             CREATE TABLE IF NOT EXISTS passages (
                id INTEGER PRIMARY KEY,
                message_id INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
                content TEXT NOT NULL, title TEXT NOT NULL, prompt TEXT NOT NULL,
                project TEXT NOT NULL, branch TEXT NOT NULL, tool TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS passages_message ON passages(message_id);
             CREATE TABLE IF NOT EXISTS candidates (
                id INTEGER PRIMARY KEY, message_id INTEGER NOT NULL,
                session_id INTEGER NOT NULL, ordinal INTEGER NOT NULL,
                timestamp INTEGER, errors INTEGER NOT NULL, tools INTEGER NOT NULL,
                files INTEGER NOT NULL
             );
             CREATE VIRTUAL TABLE IF NOT EXISTS passages_fts USING fts5(
                content, title, prompt, project, branch, tool,
                content='passages', content_rowid='id',
                tokenize='unicode61 remove_diacritics 2', prefix='2 3 4'
             );
             CREATE TRIGGER IF NOT EXISTS passages_delete AFTER DELETE ON passages BEGIN
                INSERT INTO passages_fts(passages_fts, rowid, content, title, prompt, project, branch, tool)
                VALUES ('delete', old.id, old.content, old.title, old.prompt, old.project, old.branch, old.tool);
                DELETE FROM candidates WHERE id = old.id;
             END;",
        )?;
                tx.execute(
                    "INSERT INTO passages_fts(passages_fts) VALUES ('rebuild')",
                    [],
                )?;
            }
            tx.commit()?;
        }
        Ok(Self { conn })
    }

    fn prune_missing(
        &self,
        live: &HashSet<KeyHash>,
        existing: &HashMap<KeyHash, String>,
        rebuild: bool,
    ) -> Result<usize> {
        let mut missing: Vec<(&KeyHash, String)> = Vec::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT key FROM session_keys
                 WHERE session_id = (SELECT id FROM sessions WHERE key_hash = ?1)",
            )?;
            for hash in existing.keys().filter(|k| !live.contains(*k)) {
                // No key: another process removed the session since.
                if let Some(key) = stmt.query([hash])?.next()? {
                    missing.push((hash, key.get(0)?));
                }
            }
        }
        let gone: Vec<&KeyHash> = missing
            .par_iter()
            .filter(|(_, key)| source_gone(key))
            .map(|(hash, _)| *hash)
            .collect();
        // A missing mount looks like a mass deletion. Keep the automatic
        // guard, but honor an explicit rebuild for confirmed missing files.
        if gone.is_empty() || (!rebuild && gone.len() > 100 && gone.len() * 2 > existing.len()) {
            return Ok(0);
        }
        let mut removed = 0;
        let tx = begin_immediate(&self.conn)?;
        for hash in gone {
            removed += tx.execute(
                "DELETE FROM sessions WHERE key_hash = ?1 AND fingerprint = ?2",
                params![hash, existing[hash]],
            )?;
        }
        tx.commit()?;
        if removed > 0 {
            // Fold the deletions into the FTS segments a little at a time;
            // the free list is handed back by `maintain`, not here.
            let tx = begin_immediate(&self.conn)?;
            for _ in 0..MERGE_ROUNDS {
                tx.execute(
                    "INSERT INTO passages_fts(passages_fts, rank) VALUES('merge', ?1)",
                    [MERGE_PAGES],
                )?;
            }
            tx.commit()?;
            let wal = self
                .conn
                .path()
                .map(|p| format!("{p}-wal"))
                .and_then(|p| fs::metadata(p).ok())
                .map_or(0, |m| m.len());
            let _ = self
                .conn
                .execute_batch(&format!("PRAGMA wal_checkpoint({})", checkpoint_mode(wal)));
        }
        Ok(removed)
    }

    /// Refresh against a complete discovery snapshot, before applying user filters.
    /// Missing sessions are dropped from this disposable cache, never from sources.
    pub fn sync(&mut self, corpus: &[Session], rebuild: bool) -> Result<SyncStats> {
        self.sync_with_progress(corpus, rebuild, |_, _| {})
    }

    pub fn sync_with_progress(
        &mut self,
        corpus: &[Session],
        rebuild: bool,
        mut progress: impl FnMut(usize, usize),
    ) -> Result<SyncStats> {
        let live: HashSet<KeyHash> = corpus.iter().map(key_hash).collect();
        let existing = read_existing(&self.conn)?;
        let shapes = CursorShapes::default();
        let fingerprints: HashMap<_, Fingerprint> = existing
            .iter()
            .filter_map(|(k, v)| serde_json::from_str(v).ok().map(|stamp| (*k, stamp)))
            .collect();
        let plan: Vec<(KeyHash, Option<Fingerprint>, bool)> = corpus
            .par_iter()
            .map(|session| {
                let key = key_hash(session);
                let previous = fingerprints.get(&key);
                let before = fingerprint(session, previous, &shapes, false);
                let skip = !rebuild
                    && match (before.as_ref(), previous) {
                        (Some(now), Some(then)) => {
                            now.matches(then) || unchanged_small_claude(session, now, then, &shapes)
                        }
                        // The file was modified moments ago and is still being
                        // written (the calling conversation always is, its
                        // harness appends the search command just before
                        // running it). Keep the rows it already has and parse
                        // it on the next sync that finds it quiet, rather than
                        // re-parsing it on every search. A stamp missing for
                        // any other reason, such as an unreadable Cursor
                        // database, still gets the parse and retry it always had.
                        (None, Some(then)) => {
                            then.version == EXTRACTION_VERSION && still_written(session)
                        }
                        (_, None) => false,
                    };
                (key, before, !skip)
            })
            .collect();
        // A shared Cursor database changes far more often than any one
        // conversation in it. Save the new observation with the unchanged
        // digest; otherwise every later search re-hashes every conversation.
        let restamp: Vec<(&KeyHash, String)> = plan
            .iter()
            .filter(|(_, _, parse)| !parse)
            .filter_map(|(key, stamp, _)| {
                let stamp = stamp.as_ref()?;
                let cursor = stamp.cursor.as_ref().is_some_and(|c| c.observed.is_some());
                if !cursor && stamp.signature == fingerprints.get(key)?.signature {
                    return None;
                }
                let stamp = serde_json::to_string(stamp).ok()?;
                (existing.get(key) != Some(&stamp)).then_some((key, stamp))
            })
            .collect();
        if !restamp.is_empty() {
            // Best effort: losing this write costs time on the next search only.
            let _ = restamp_sessions(&self.conn, &existing, &restamp);
        }
        let removed = self.prune_missing(&live, &existing, rebuild)?;
        let todo: Vec<usize> = (0..corpus.len()).filter(|&i| plan[i].2).collect();
        if crate::cache_dir::trace_enabled() {
            let new = plan
                .iter()
                .filter(|(key, _, _)| !existing.contains_key(key))
                .count();
            let deferred = plan
                .iter()
                .filter(|(_, stamp, parse)| !parse && stamp.is_none())
                .count();
            eprintln!(
                "chat-history plan corpus={} existing={} new={new} parse={} restamp={} deferred={deferred} remove={} rebuild={rebuild}",
                corpus.len(),
                existing.len(),
                todo.len(),
                restamp.len(),
                removed
            );
        }
        let mut stats = SyncStats {
            removed,
            unchanged: corpus.len() - todo.len(),
            ..SyncStats::default()
        };
        if todo.is_empty() {
            return Ok(stats);
        }
        let order = std::collections::hash_map::RandomState::new();
        let mut todo = todo;
        todo.sort_by_cached_key(|&i| order.hash_one(plan[i].0));
        let refreshing = todo.len();
        let mut refreshed = 0;
        let source_bytes = |i: usize| {
            let size = fs::metadata(&corpus[i].file).map(|m| m.len()).unwrap_or(0);
            if corpus[i].source == "cursor-ide" || corpus[i].is_cursor_store_only() {
                size.min(SHARED_DATABASE_WEIGHT)
            } else {
                size
            }
        };
        for batch in batches(&todo, source_bytes, PARSE_BATCH_SIZE, PARSE_BATCH_BYTES) {
            let mut need = Vec::with_capacity(batch.len());
            for &i in &batch {
                let current = stored_session(&self.conn, &plan[i].0)?.map(|s| s.fingerprint);
                if published_elsewhere(&current, existing.get(&plan[i].0), plan[i].1.as_ref()) {
                    stats.unchanged += 1;
                    refreshed += 1;
                } else {
                    need.push(i);
                }
            }
            // A Claude transcript the index already holds, whose rows end where
            // its last parse stopped, is parsed from that byte on.
            let resume: Vec<Option<ClaudeTail>> = need
                .iter()
                .map(|&i| {
                    let session = &corpus[i];
                    if session.source != "claude" || rebuild {
                        return None;
                    }
                    // A stamp from another extraction version is parsed from
                    // the start, so that its stored rows are extracted again.
                    let previous = fingerprints
                        .get(&plan[i].0)
                        .filter(|p| p.version == EXTRACTION_VERSION)?;
                    let tail = previous.tail.clone()?;
                    let newest: Option<usize> = self
                        .conn
                        .query_row(
                            "SELECT max(ordinal) FROM messages
                             WHERE session_id = (SELECT id FROM sessions WHERE key_hash = ?1)",
                            [&plan[i].0],
                            |r| r.get(0),
                        )
                        .ok()?;
                    (newest.is_none_or(|n| n < tail.messages + 2)).then_some(tail)
                })
                .collect();
            let batch_shapes = CursorShapes::default();
            let prepared: Vec<_> = need
                .par_iter()
                .zip(resume.par_iter())
                .map(|(&i, resume)| {
                    let session = &corpus[i];
                    let before = plan[i].1.clone();
                    let parsed = if session.source == "claude" {
                        let resumed = resume
                            .as_ref()
                            .and_then(|t| parse_claude_jsonl_from(&session.file, Some(t)));
                        match resumed {
                            Some((messages, tail)) => Parsed::Tail {
                                messages,
                                from: resume.as_ref().map_or(0, |t| t.messages),
                                tail,
                            },
                            None => match parse_claude_jsonl_from(&session.file, None) {
                                Some((messages, tail)) => Parsed::Whole {
                                    messages,
                                    tail: Some(tail),
                                },
                                None => Parsed::Unreadable,
                            },
                        }
                    } else {
                        let messages = if session.source == "grok-desktop" {
                            crate::agent_host::collect_messages(session, true)
                        } else {
                            read_session_messages(session, true)
                        };
                        match messages {
                            Some(messages) => Parsed::Whole {
                                messages,
                                tail: None,
                            },
                            None => Parsed::Unreadable,
                        }
                    };
                    let unreadable = matches!(parsed, Parsed::Unreadable);
                    let mut after = fingerprint(session, before.as_ref(), &batch_shapes, true);
                    if let Some(after) = after.as_mut() {
                        after.tail = parsed.tail().cloned();
                    }
                    (
                        i,
                        unreadable,
                        extract_parsed(session, before, parsed, after),
                    )
                })
                .collect();
            let mut writes = Vec::new();
            for (i, unreadable, (stamp, extracted, from)) in prepared {
                let current = stored_session(&self.conn, &plan[i].0)?;
                if unreadable && current.is_some() {
                    // A transcript that could not be read keeps the rows and
                    // the stamp it has; the stamp no longer matches the file,
                    // so the next sync reads it again.
                    stats.unchanged += 1;
                    refreshed += 1;
                    progress(refreshed, refreshing);
                } else if let Some(current) = current.as_ref().filter(|c| c.fingerprint == stamp)
                    && from.is_none()
                    && !rebuild
                    && matches!(
                        stored_rows(&self.conn, current.id, &extracted)?,
                        Stored::Identical
                    )
                {
                    stats.unchanged += 1;
                    refreshed += 1;
                    progress(refreshed, refreshing);
                } else {
                    writes.push((i, unreadable, stamp, extracted, from, current));
                }
            }
            if writes.is_empty() {
                progress(refreshed, refreshing);
                continue;
            }
            let tx = begin_immediate(&self.conn)?;
            for (i, unreadable, stamp, extracted, from, seen) in writes {
                let key = &plan[i].0;
                let current = stored_session(&tx, key)?;
                if unreadable && current.is_some() {
                    // Published by another process since it was checked.
                    stats.unchanged += 1;
                } else if current != seen
                    && current
                        .as_ref()
                        .and_then(|c| serde_json::from_str::<Fingerprint>(&c.fingerprint).ok())
                        .zip(serde_json::from_str::<Fingerprint>(&stamp).ok())
                        .is_some_and(|(c, s)| c.matches(&s))
                {
                    stats.unchanged += 1;
                } else if let Some(from) = from {
                    // A resumed parse continues the rows the stamp described.
                    // If another process published since they were read, the
                    // partial extraction is dropped and the next sync parses
                    // the transcript again.
                    if let Some(current) = current.filter(|c| seen.as_ref() == Some(c))
                        && append_tail(&tx, &corpus[i], current.id, &stamp, extracted, from)?
                    {
                        stats.updated += 1;
                    }
                } else {
                    publish_session(
                        &tx,
                        &corpus[i],
                        key,
                        current.as_ref(),
                        &stamp,
                        extracted,
                        rebuild,
                    )?;
                    stats.updated += 1;
                }
                refreshed += 1;
                progress(refreshed, refreshing);
            }
            tx.commit()?;
        }
        Ok(stats)
    }
}

/// Splits work into batches bounded by item count and by total size. An item
/// larger than the byte bound forms a batch of its own.
fn batches<'a>(
    items: &'a [usize],
    size: impl Fn(usize) -> u64 + 'a,
    max_items: usize,
    max_bytes: u64,
) -> impl Iterator<Item = Vec<usize>> + 'a {
    let mut next = 0;
    std::iter::from_fn(move || {
        let first = *items.get(next)?;
        let mut batch = vec![first];
        let mut bytes = size(first);
        next += 1;
        while next < items.len() && batch.len() < max_items {
            let item = items[next];
            let more = size(item);
            if bytes + more > max_bytes {
                break;
            }
            batch.push(item);
            bytes += more;
            next += 1;
        }
        Some(batch)
    })
}

fn checkpoint_mode(wal_bytes: u64) -> &'static str {
    if wal_bytes > WAL_TRUNCATE_ABOVE {
        "TRUNCATE"
    } else {
        "PASSIVE"
    }
}

/// Whether a free list of `free` bytes in a file of `total` bytes is worth a
/// VACUUM now, given when the last one ran.
fn compaction_due(free: u64, total: u64, last: Option<SystemTime>, now: SystemTime) -> bool {
    if total == 0 || free < COMPACT_MIN_FREE || (free as f64) < COMPACT_MIN_SHARE * total as f64 {
        return false;
    }
    last.is_none_or(|last| {
        now.duration_since(last)
            .is_ok_and(|age| age >= COMPACT_COOLDOWN)
    })
}

impl Bm25Backend {
    // Close the search connection before starting VACUUM so the checkpoint
    // on close cannot get stuck waiting for our own maintenance process.
    fn finish_disk_search(self, dir: &Path) {
        let compact = self.compaction_wanted(dir);
        drop(self);
        if compact {
            start_compaction(dir);
        }
    }

    /// Whether the free list is worth a VACUUM now (see `compaction_due`).
    fn compaction_wanted(&self, dir: &Path) -> bool {
        let pragma = |name: &str| -> rusqlite::Result<u64> {
            self.conn
                .query_row(&format!("PRAGMA {name}"), [], |r| r.get::<_, i64>(0))
                .map(|v| v.max(0) as u64)
        };
        let Ok((page, free, pages)) = pragma("page_size")
            .and_then(|page| Ok((page, pragma("freelist_count")?, pragma("page_count")?)))
        else {
            return false;
        };
        let marker = dir.join(format!("{INDEX_FILENAME}{MAINTAINED_SUFFIX}"));
        let last = fs::metadata(&marker).and_then(|m| m.modified()).ok();
        compaction_due(free * page, pages * page, last, SystemTime::now())
    }
}

/// Start a detached `maintain` run so that no search waits for the VACUUM.
/// Called once this process has closed its own index connection: a connection
/// closing while the VACUUM holds the write lock waits on it to checkpoint.
/// A lock file keeps concurrent searches from each starting a run; the marker
/// file records the last one.
fn maintenance_lock_stale(age: Duration) -> bool {
    age >= MAINTAINING_STALE
}

fn start_compaction(dir: &Path) {
    {
        let lock = dir.join(format!("{INDEX_FILENAME}{MAINTAINING_SUFFIX}"));
        if let Ok(meta) = fs::metadata(&lock) {
            let stale = meta
                .modified()
                .ok()
                .and_then(|m| m.elapsed().ok())
                .is_some_and(maintenance_lock_stale);
            if !stale {
                return;
            }
            let _ = fs::remove_file(&lock);
        }
        if fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock)
            .is_err()
        {
            return;
        }
        let Ok(exe) = std::env::current_exe() else {
            let _ = fs::remove_file(&lock);
            return;
        };
        use std::process::Stdio;
        let mut command = std::process::Command::new(exe);
        command
            .arg("maintain")
            .arg("--cache-dir")
            .arg(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // Its own process group: a harness that ends the search by signalling
        // the search's group (a timeout, Ctrl-C) must not kill the VACUUM.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        if command.spawn().is_err() {
            let _ = fs::remove_file(&lock);
        }
    }
}

/// Give the pages freed by removed sessions back to the file system: VACUUM
/// the index in `dir` and truncate its WAL. Readers keep reading their
/// snapshot meanwhile; a writer waits at most its busy timeout. Records the
/// run in a marker file and releases the scheduling lock.
pub fn maintain(dir: &Path) -> Result<()> {
    let path = dir.join(INDEX_FILENAME);
    let lock = dir.join(format!("{INDEX_FILENAME}{MAINTAINING_SUFFIX}"));
    let result = (|| -> Result<()> {
        if !path.exists() {
            return Ok(());
        }
        let conn = Connection::open(&path)?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        let vacuum = conn.execute_batch("VACUUM");
        if vacuum.is_ok() {
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
        }
        // Recorded whether or not it worked: a VACUUM that fails (a writer
        // holding the lock, too little disk for the copy) is not retried by
        // every search until the cooldown has passed.
        let marker = fs::write(
            dir.join(format!("{INDEX_FILENAME}{MAINTAINED_SUFFIX}")),
            b"",
        );
        vacuum?;
        marker?;
        Ok(())
    })();
    let _ = fs::remove_file(lock);
    result
}

fn restamp_sessions(
    conn: &Connection,
    existing: &HashMap<KeyHash, String>,
    restamp: &[(&KeyHash, String)],
) -> Result<()> {
    // Best effort, so never wait for the lock: another process may be
    // publishing for seconds, or vacuuming the file. The next search redoes
    // the stamps.
    conn.busy_timeout(Duration::ZERO)?;
    let attempt = Transaction::new_unchecked(conn, TransactionBehavior::Immediate);
    conn.busy_timeout(BUSY_TIMEOUT)?;
    let Ok(tx) = attempt else {
        return Ok(());
    };
    {
        let mut update = tx.prepare_cached(
            "UPDATE sessions SET fingerprint = ?2 WHERE key_hash = ?1 AND fingerprint = ?3",
        )?;
        for (key, stamp) in restamp {
            update.execute(params![key, stamp, existing[*key]])?;
        }
    }
    tx.commit()?;
    Ok(())
}

fn read_existing(conn: &Connection) -> Result<HashMap<KeyHash, String>> {
    Ok(conn
        .prepare("SELECT key_hash, fingerprint FROM sessions")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?)
}

/// BEGIN IMMEDIATE, waiting as long as other writers keep committing. SQLite's
/// busy handler is not fair: under sustained contention one connection can lose
/// every retry within busy_timeout although the system is making progress.
fn begin_immediate(conn: &Connection) -> Result<Transaction<'_>> {
    let mut last_version: Option<i64> = None;
    let mut last_progress = Instant::now();
    loop {
        match Transaction::new_unchecked(conn, TransactionBehavior::Immediate) {
            Ok(tx) => return Ok(tx),
            Err(e) if e.sqlite_error_code() == Some(ErrorCode::DatabaseBusy) => {
                let version: i64 = conn.query_row("PRAGMA data_version", [], |r| r.get(0))?;
                if last_version != Some(version) {
                    last_version = Some(version);
                    last_progress = Instant::now();
                } else if last_progress.elapsed() > WRITER_STALL {
                    return Err(e.into());
                }
            }
            Err(e) => return Err(e.into()),
        }
    }
}

/// A session's row. SQLite can give the id of a removed session to the next one
/// added, so a write looks the session up again inside its own transaction.
#[derive(PartialEq)]
struct StoredSession {
    id: i64,
    fingerprint: String,
}

fn stored_session(conn: &Connection, key: &KeyHash) -> Result<Option<StoredSession>> {
    let mut stmt =
        conn.prepare_cached("SELECT id, fingerprint FROM sessions WHERE key_hash = ?1")?;
    match stmt.query_row([key], |r| {
        Ok(StoredSession {
            id: r.get(0)?,
            fingerprint: r.get(1)?,
        })
    }) {
        Ok(v) => Ok(Some(v)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn published_elsewhere(
    current: &Option<String>,
    planned: Option<&String>,
    want: Option<&Fingerprint>,
) -> bool {
    current.as_ref() != planned
        && current
            .as_deref()
            .and_then(|c| serde_json::from_str::<Fingerprint>(c).ok())
            .zip(want)
            .is_some_and(|(c, w)| c.matches(w))
}

type Extracted = Vec<(usize, Message, bool)>;

/// What a parse of a changed transcript produced.
enum Parsed {
    /// Every message, as for any source.
    Whole {
        messages: Vec<Message>,
        tail: Option<ClaudeTail>,
    },
    /// Only the messages after the byte where the last parse stopped; `from`
    /// is how many messages the transcript had before them.
    Tail {
        messages: Vec<Message>,
        from: usize,
        tail: ClaudeTail,
    },
    /// The transcript or database could not be read. Rows already stored
    /// for it are kept; a session not yet stored gets its title and prompt
    /// rows, under a stamp that is retried.
    Unreadable,
}

impl Parsed {
    fn tail(&self) -> Option<&ClaudeTail> {
        match self {
            Parsed::Whole { tail, .. } => tail.as_ref(),
            Parsed::Tail { tail, .. } => Some(tail),
            Parsed::Unreadable => None,
        }
    }
}

/// Extracted rows plus, for a resumed parse, the count of messages that came
/// before them (the extraction then holds only the metadata rows and the new
/// messages).
fn extract_parsed(
    session: &Session,
    before: Option<Fingerprint>,
    parsed: Parsed,
    after: Option<Fingerprint>,
) -> (String, Extracted, Option<usize>) {
    match parsed {
        Parsed::Whole { messages, .. } => {
            let (stamp, extracted) = extract_session(session, before, messages, after);
            (stamp, extracted, None)
        }
        Parsed::Unreadable => {
            let (stamp, extracted) = extract_session(session, before, Vec::new(), None);
            (stamp, extracted, None)
        }
        Parsed::Tail { messages, from, .. } => {
            // Stable when the file held still through the parse: it was read
            // cleanly to the offset whether or not it gained messages.
            let stable = before
                .as_ref()
                .zip(after.as_ref())
                .is_some_and(|(a, b)| a.matches(b));
            let mut stamp = after.unwrap_or(Fingerprint {
                version: EXTRACTION_VERSION,
                signature: None,
                cursor: None,
                tail: None,
            });
            if !stable {
                stamp.signature = None;
            }
            let stamp = serde_json::to_string(&stamp).unwrap();
            // The title row carries the modification time, so it is refreshed;
            // the prompt row needs the first messages and is left as stored.
            let mut extracted = Vec::new();
            let title = metadata_message(session);
            if !title.content.is_empty() {
                extracted.push((0, title, true));
            }
            for (k, mut message) in messages.into_iter().enumerate() {
                if message.history_output || is_noise(&message.content_lower()) {
                    continue;
                }
                message.session_id = session.id.clone();
                message.project_path = session.project.clone();
                extracted.push((from + k + 2, message, false));
            }
            (stamp, extracted, Some(from))
        }
    }
}

/// Publish a resumed parse: refresh the title and prompt rows if they changed
/// and append the new messages after the rows already stored. Returns false,
/// publishing nothing, if the stored rows no longer end where the resumed
/// parse began.
fn append_tail(
    tx: &Connection,
    session: &Session,
    session_id: i64,
    stamp: &str,
    extracted: Extracted,
    from: usize,
) -> Result<bool> {
    let newest: Option<usize> = tx.query_row(
        "SELECT max(ordinal) FROM messages WHERE session_id = ?1",
        [session_id],
        |r| r.get(0),
    )?;
    if newest.is_some_and(|n| n >= from + 2) {
        return Ok(false);
    }
    tx.execute(
        "UPDATE sessions SET fingerprint = ?2 WHERE id = ?1",
        params![session_id, stamp],
    )?;
    let mut stored = tx.prepare_cached(
        "SELECT id, payload FROM messages WHERE session_id = ?1 AND ordinal = ?2",
    )?;
    for (ordinal, message, metadata) in &extracted {
        if *metadata {
            let row: Option<(i64, String)> = stored
                .query_row(params![session_id, *ordinal], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .ok();
            match row {
                Some((_, payload)) if payload == serde_json::to_string(message)? => {}
                Some((id, _)) => {
                    replace_message(tx, id, session_id, session, message, *ordinal, true)?
                }
                None => insert_message(tx, session_id, session, message, *ordinal, true)?,
            }
        } else {
            insert_message(tx, session_id, session, message, *ordinal, false)?;
        }
    }
    Ok(true)
}

/// An empty parse of a plain transcript is kept only when the file reads
/// cleanly from start to end; SQLite-backed sources cannot be checked this way
/// and are retried.
fn empty_parse_is_durable(session: &Session) -> bool {
    let sqlite = session.sqlite_backed();
    !sqlite
        && session.source != "cursor-ide"
        && fs::File::open(&session.file)
            .and_then(|mut file| std::io::copy(&mut file, &mut std::io::sink()))
            .is_ok()
}

fn extract_session(
    session: &Session,
    before: Option<Fingerprint>,
    messages: Vec<Message>,
    after: Option<Fingerprint>,
) -> (String, Extracted) {
    let stable = before
        .as_ref()
        .zip(after.as_ref())
        .is_some_and(|(a, b)| a.matches(b))
        && (!messages.is_empty()
            || session.is_cursor_store_only()
            || empty_parse_is_durable(session));
    let mut stamp = after.unwrap_or(Fingerprint {
        version: EXTRACTION_VERSION,
        signature: None,
        cursor: None,
        tail: None,
    });
    if !stable {
        stamp.signature = None;
    }
    let stamp = serde_json::to_string(&stamp).unwrap();
    let mut extracted = Vec::new();
    let metadata = metadata_message(session);
    if !metadata.content.is_empty() {
        extracted.push((0, metadata.clone(), true));
    }
    if !session.first_prompt.is_empty() {
        let mut prompt = metadata.clone();
        prompt.uuid = "index-prompt".into();
        prompt.content = session.first_prompt.clone();
        let preview = clean_first_prompt(&session.first_prompt);
        prompt.timestamp = messages
            .iter()
            .find(|m| {
                m.role == "user"
                    && !preview.is_empty()
                    && clean_first_prompt(&m.content).starts_with(&preview)
            })
            .map(|m| m.timestamp.clone())
            .unwrap_or_default();
        extracted.push((1, prompt, true));
    }
    for (ordinal, mut message) in messages.into_iter().enumerate() {
        if message.history_output || is_noise(&message.content_lower()) {
            continue;
        }
        message.session_id = session.id.clone();
        message.project_path = session.project.clone();
        extracted.push((ordinal + 2, message, false));
    }
    (stamp, extracted)
}

/// How the rows a session has in the index relate to a fresh extraction.
enum Stored {
    /// Every stored row matches and the transcript gained nothing.
    Identical,
    /// The stored rows match the extraction up to `extracted[keep]`. `replace`
    /// names title or prompt rows among them whose payload changed (their
    /// timestamp follows the transcript's modification time), as (stored id,
    /// extracted index). Stored rows after the kept ones are deleted (`trim`)
    /// and `extracted[keep..]` inserted. An active transcript usually only
    /// grows, so this inserts its new messages; a Codex rollout also changes
    /// its last assistant message (a tool call names itself there), and then
    /// only that message is replaced rather than every row of the session.
    Changed {
        replace: Vec<(i64, usize)>,
        keep: usize,
        trim: bool,
    },
}

fn stored_rows(conn: &Connection, session_id: i64, extracted: &Extracted) -> Result<Stored> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, ordinal, payload FROM messages WHERE session_id = ?1 ORDER BY ordinal",
    )?;
    let mut rows = stmt.query([session_id])?;
    let mut replace = Vec::new();
    let mut keep = 0;
    let mut diverged = false;
    for (n, (ordinal, message, metadata)) in extracted.iter().enumerate() {
        let Some(row) = rows.next()? else {
            break;
        };
        if row.get::<_, usize>(1)? != *ordinal {
            diverged = true;
            break;
        }
        if row.get::<_, String>(2)? != serde_json::to_string(message)? {
            if !*metadata {
                diverged = true;
                break;
            }
            replace.push((row.get::<_, i64>(0)?, n));
        }
        keep = n + 1;
    }
    let trim = diverged || rows.next()?.is_some();
    if !trim && keep == extracted.len() && replace.is_empty() {
        return Ok(Stored::Identical);
    }
    Ok(Stored::Changed {
        replace,
        keep,
        trim,
    })
}

fn publish_session(
    tx: &Connection,
    session: &Session,
    key: &KeyHash,
    current: Option<&StoredSession>,
    stamp: &str,
    extracted: Extracted,
    rebuild: bool,
) -> Result<()> {
    let same_version = |current: &&StoredSession| {
        serde_json::from_str::<Fingerprint>(&current.fingerprint)
            .is_ok_and(|value| value.version == EXTRACTION_VERSION)
    };
    if let Some(current) = current.filter(same_version)
        && !rebuild
    {
        let id = current.id;
        match stored_rows(tx, id, &extracted)? {
            Stored::Identical => {
                if current.fingerprint != stamp {
                    tx.execute(
                        "UPDATE sessions SET fingerprint = ?2 WHERE id = ?1",
                        params![id, stamp],
                    )?;
                }
                return Ok(());
            }
            // Keeping the rows that still match keeps their ids and postings
            // and costs a few passage inserts instead of re-tokenizing every
            // message twice.
            Stored::Changed {
                replace,
                keep,
                trim,
            } => {
                tx.execute(
                    "UPDATE sessions SET fingerprint = ?2 WHERE id = ?1",
                    params![id, stamp],
                )?;
                for (row, n) in replace {
                    let (ordinal, message, metadata) = &extracted[n];
                    replace_message(tx, row, id, session, message, *ordinal, *metadata)?;
                }
                if trim {
                    // Ordinals increase along the rows, so everything after
                    // the last kept row goes.
                    let last_kept = keep.checked_sub(1).map_or(-1, |n| extracted[n].0 as i64);
                    tx.execute(
                        "DELETE FROM messages WHERE session_id = ?1 AND ordinal > ?2",
                        params![id, last_kept],
                    )?;
                }
                for (ordinal, message, metadata) in &extracted[keep..] {
                    insert_message(tx, id, session, message, *ordinal, *metadata)?;
                }
                return Ok(());
            }
        }
    }
    // The cascading delete is a multi-write statement and takes a savepoint,
    // which makes FTS5 flush; a session absent from the index has nothing to
    // remove.
    if let Some(current) = current {
        tx.execute("DELETE FROM sessions WHERE id = ?1", [current.id])?;
    }
    tx.execute(
        "INSERT INTO sessions(key_hash, fingerprint) VALUES (?1, ?2)",
        params![key, stamp],
    )?;
    let id = tx.last_insert_rowid();
    tx.execute(
        "INSERT INTO session_keys VALUES (?1, ?2)",
        params![id, session_key(session)],
    )?;
    for (ordinal, message, metadata) in extracted {
        insert_message(tx, id, session, &message, ordinal, metadata)?;
    }
    Ok(())
}

fn metadata_message(session: &Session) -> Message {
    let mut fields = Vec::new();
    for value in [&session.summary, &session.project, &session.branch] {
        if !value.is_empty() && !fields.contains(&value) {
            fields.push(value);
        }
    }
    Message {
        uuid: "index-title".into(),
        timestamp: session.activity_time().to_owned(),
        role: "user".into(),
        content: fields
            .into_iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(" · "),
        session_id: session.id.clone(),
        project_path: session.project.clone(),
        tool_uses: Vec::new(),
        files_referenced: Vec::new(),
        error_patterns: Vec::new(),
        relevance_score: 0.0,
        final_score: 0.0,
        history_output: false,
    }
}

/// Prefer 1,600-character passages with up to 200 characters of overlap, but
/// never invent a token by cutting a whitespace-delimited span. A single span
/// longer than the budget stays intact (e.g. a minified identifier or CJK run).
fn passages(content: &str) -> Vec<&str> {
    let mut boundaries = vec![(0, 0)];
    let mut chars = 0;
    for (byte, ch) in content.char_indices() {
        chars += 1;
        if ch.is_whitespace() {
            boundaries.push((byte + ch.len_utf8(), chars));
        }
    }
    if boundaries.last().unwrap().0 != content.len() {
        boundaries.push((content.len(), chars));
    }
    let mut result = Vec::new();
    let mut start = 0;
    while start + 1 < boundaries.len() {
        let target = boundaries[start].1 + MAX_PASSAGE_CHARS;
        let end = boundaries
            .partition_point(|&(_, chars)| chars <= target)
            .saturating_sub(1)
            .max(start + 1);
        result.push(&content[boundaries[start].0..boundaries[end].0]);
        if end == boundaries.len() - 1 {
            break;
        }
        let overlap = boundaries[end].1.saturating_sub(PASSAGE_OVERLAP);
        start = boundaries
            .partition_point(|&(_, chars)| chars < overlap)
            .max(start + 1)
            .min(end);
    }
    result
}

fn insert_message(
    conn: &Connection,
    session_id: i64,
    session: &Session,
    message: &Message,
    ordinal: usize,
    metadata: bool,
) -> Result<()> {
    conn.execute(
        "INSERT INTO messages(session_id, ordinal, payload) VALUES (?1, ?2, ?3)",
        params![session_id, ordinal, serde_json::to_string(message)?],
    )?;
    let id = conn.last_insert_rowid();
    write_passages(conn, id, session_id, session, message, ordinal, metadata)
}

/// Rewrites an indexed message in place, keeping its id: the row itself and
/// its passages. Used for the title and prompt rows, whose payload follows
/// the transcript's modification time.
fn replace_message(
    conn: &Connection,
    id: i64,
    session_id: i64,
    session: &Session,
    message: &Message,
    ordinal: usize,
    metadata: bool,
) -> Result<()> {
    conn.execute(
        "UPDATE messages SET payload = ?2 WHERE id = ?1",
        params![id, serde_json::to_string(message)?],
    )?;
    conn.execute("DELETE FROM passages WHERE message_id = ?1", [id])?;
    write_passages(conn, id, session_id, session, message, ordinal, metadata)
}

fn write_passages(
    conn: &Connection,
    id: i64,
    session_id: i64,
    session: &Session,
    message: &Message,
    ordinal: usize,
    metadata: bool,
) -> Result<()> {
    // Written directly rather than through an AFTER INSERT trigger: a trigger
    // makes each passage insert a multi-write statement with its own savepoint,
    // and FTS5 flushes its pending index to disk on every savepoint.
    let mut row = conn.prepare_cached(
        "INSERT INTO passages(message_id, content, title, prompt, project, branch, tool)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?;
    let mut fts = conn.prepare_cached(
        "INSERT INTO passages_fts(rowid, content, title, prompt, project, branch, tool)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?;
    let mut candidate =
        conn.prepare_cached("INSERT INTO candidates VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)")?;
    let timestamp = parse_any_timestamp(&message.timestamp).map(|t| t.timestamp_millis());
    let errors = !metadata
        && (!message.error_patterns.is_empty() || message.content_lower().contains("error"));
    let tools = !message.tool_uses.is_empty();
    let files = !message.files_referenced.is_empty();
    let mut insert = |[content, title, prompt, project, branch, tool]: [&str; 6]| {
        row.execute(params![id, content, title, prompt, project, branch, tool])?;
        let passage = conn.last_insert_rowid();
        fts.execute(params![
            passage, content, title, prompt, project, branch, tool
        ])?;
        candidate.execute(params![
            passage, id, session_id, ordinal, timestamp, errors, tools, files
        ])?;
        Ok::<(), rusqlite::Error>(())
    };
    if metadata {
        let prompt = message.uuid == "index-prompt";
        if prompt {
            insert(["", "", &session.first_prompt, "", "", ""])?;
        } else {
            insert([
                "",
                &session.summary,
                "",
                &session.project,
                &session.branch,
                "",
            ])?;
        }
    } else if message.role == "tool" {
        for passage in passages(&message.content) {
            insert(["", "", "", "", "", passage])?;
        }
    } else {
        for passage in passages(&message.content) {
            insert([passage, "", "", "", "", ""])?;
        }
    }
    Ok(())
}

/// Plain user text, never an executable FTS expression. Let the same Unicode61
/// analyzer handle both sides. Quoted chunks preserve adjacent identifier/path
/// components instead of broadening `src/foo.rs` into `src OR foo OR rs`.
struct LexicalQuery {
    broad: String,
    complete: Option<String>,
    phrase: Option<String>,
}

fn analyzer_tokens(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for c in text.chars() {
        if is_analyzer_token_char(c) {
            current.extend(c.to_lowercase());
        } else if !current.is_empty() {
            tokens.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn is_analyzer_token_char(c: char) -> bool {
    c.is_alphanumeric()
        || c == '_'
        || matches!(
            c,
            '\u{0300}'..='\u{036F}'
                | '\u{1AB0}'..='\u{1AFF}'
                | '\u{20D0}'..='\u{20FF}'
                | '\u{FE20}'..='\u{FE2F}'
        )
}

fn match_query(query: &str) -> Result<Option<LexicalQuery>> {
    let query = strip_terminal_controls(query);
    if crate::scoring::is_uuid(&query) {
        return Ok(Some(LexicalQuery {
            broad: format!("\"{}\"", query.trim().to_lowercase()),
            complete: None,
            phrase: None,
        }));
    }
    let mut terms = Vec::new();
    let mut unique_analyzer = HashSet::new();
    let mut seen_terms = HashSet::new();
    let mut analyzer_count = 0usize;
    for chunk in query.split_whitespace() {
        let toks = analyzer_tokens(chunk);
        if toks.is_empty() {
            continue;
        }
        analyzer_count = analyzer_count.saturating_add(toks.len());
        if toks.len() <= MAX_PHRASE_TOKENS {
            // A pasted log repeats the same words thousands of times. Each
            // distinct chunk is one clause, however often it occurs.
            let term = chunk.to_lowercase();
            if terms.len() < MAX_ANALYZER_TOKENS && seen_terms.insert(term.clone()) {
                terms.push(term);
                unique_analyzer.extend(toks);
            }
        } else {
            for tok in toks {
                if unique_analyzer.insert(tok.clone()) && terms.len() < MAX_ANALYZER_TOKENS {
                    terms.push(tok);
                }
            }
        }
        if unique_analyzer.len() >= MAX_ANALYZER_TOKENS || terms.len() >= MAX_ANALYZER_TOKENS {
            break;
        }
    }
    if terms.is_empty() {
        return Ok(None);
    }
    let clauses: Vec<String> = terms
        .iter()
        .map(|term| {
            let literal = format!("\"{}\"", term.replace('"', "\"\""));
            if term.chars().filter(|c| c.is_alphanumeric()).count() >= 2 {
                // Exact words contribute their own IDF in addition to the
                // broader prefix. Otherwise WAL can lose to wall/Waltham.
                format!("({literal} OR {literal}*)")
            } else {
                literal
            }
        })
        .collect();
    Ok(Some(LexicalQuery {
        broad: clauses.join(" OR "),
        complete: (clauses.len() > 1).then(|| clauses.join(" AND ")),
        phrase: (clauses.len() > 1 && analyzer_count <= MAX_PHRASE_TOKENS)
            .then(|| format!("\"{}\"", query.replace('"', "\"\""))),
    }))
}

/// Comparable text of an accepted hit and, for a title or prompt row, its uuid.
type Echo = (String, Option<String>);

fn is_synthetic(message: &Message) -> bool {
    message.uuid == "index-title" || message.uuid == "index-prompt"
}

/// Comparable form of a title, prompt preview or user message. Titles and
/// previews are truncated, so callers compare by prefix.
fn echo_text(text: &str) -> String {
    clean_first_prompt(text)
        .trim_end_matches(['…', '.', ' '])
        .to_lowercase()
}

impl SearchBackend for Bm25Backend {
    fn search(&mut self, request: &SearchRequest<'_>) -> Result<Vec<SearchResult>> {
        if request.limit == 0 || request.sessions.is_empty() {
            return Ok(Vec::new());
        }
        if let Some(results) =
            direct_session_search(request.sessions, request.query, request.timeframe)
        {
            return Ok(results);
        }
        // Similarity remains the existing user-message similarity operation.
        if request.scope == "similar" {
            return Ok(similar(request));
        }
        let Some(query) = match_query(request.query)? else {
            return Ok(Vec::new());
        };
        let cutoff = match request.timeframe {
            Some(tf) => Some(
                parse_timeframe_duration(tf)
                    .map(|dur| {
                        Utc::now()
                            .checked_sub_signed(dur)
                            .unwrap_or(DateTime::<Utc>::MIN_UTC)
                            .timestamp_millis()
                    })
                    .map_err(|e| -> SearchError { e.into() })?,
            ),
            None => None,
        };
        let selected: HashMap<String, &Session> = request
            .sessions
            .iter()
            .map(|s| (session_key(s), s))
            .collect();
        let tx = self.conn.savepoint()?;
        // Passages that match every term, and the query as a phrase: each a
        // small set that lifts a candidate's score.
        let matching = |expr: &Option<String>| -> Result<HashSet<i64>> {
            let mut ids = HashSet::new();
            if let Some(expr) = expr {
                let mut stmt = tx
                    .prepare_cached("SELECT rowid FROM passages_fts WHERE passages_fts MATCH ?1")?;
                let mut rows = stmt.query([expr])?;
                while let Some(row) = rows.next()? {
                    ids.insert(row.get(0)?);
                }
            }
            Ok(ids)
        };
        let complete = matching(&query.complete)?;
        let phrase = matching(&query.phrase)?;
        // Session keys in SQLite's BINARY order, so that a rank compares as
        // the key itself does.
        let mut keys: Vec<&String> = selected.keys().collect();
        keys.sort();
        let selected_ranks: HashMap<KeyHash, usize> = keys
            .iter()
            .enumerate()
            .map(|(i, key)| (key_hash(selected[*key]), i))
            .collect();
        // The selected sessions' ids in this snapshot of the index.
        let mut rank: HashMap<i64, usize> = HashMap::new();
        {
            let mut stmt = tx.prepare("SELECT id, key_hash FROM sessions")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                if let Some(&key) = selected_ranks.get(&row.get::<_, KeyHash>(1)?) {
                    rank.insert(row.get(0)?, key);
                }
            }
        }
        // Apply filters before consuming ranked candidates. No fixed oversampling
        // limit: duplicates or a busy session must not starve later sessions.
        // Scoring and ordering happen here rather than in SQLite: joining every
        // candidate to the two sets and sorting there cost more than the match.
        struct Candidate {
            score: f64,
            timestamp: Option<i64>,
            key: usize,
            ordinal: i64,
            passage: i64,
            message: i64,
        }
        let mut candidates = Vec::new();
        {
            let mut stmt = tx.prepare(CANDIDATES_SQL)?;
            let mut rows = stmt.query(params![
                query.broad,
                cutoff,
                request.scope,
                TOOL_OUTPUT_WEIGHT
            ])?;
            while let Some(row) = rows.next()? {
                let Some(&key) = rank.get(&row.get(1)?) else {
                    continue;
                };
                // Older indexes may date compressed titles by session start.
                // Use live activity without reindexing the transcript.
                let ordinal: i64 = row.get(4)?;
                let timestamp = if ordinal == 0 {
                    let time = parse_any_timestamp(selected[keys[key]].activity_time())
                        .map(|t| t.timestamp_millis());
                    if cutoff.is_some() && time < cutoff {
                        continue;
                    }
                    time
                } else {
                    row.get(5)?
                };
                let passage: i64 = row.get(3)?;
                let bm25: f64 = row.get(2)?;
                // The same operations, in the same order, as the SQL it replaces.
                let all = if complete.contains(&passage) {
                    1.0
                } else {
                    0.0
                };
                let together = if phrase.contains(&passage) { 1.0 } else { 0.0 };
                candidates.push(Candidate {
                    score: bm25 * (1.0 + 0.25 * all + 0.15 * together),
                    timestamp,
                    key,
                    ordinal,
                    passage,
                    message: row.get(0)?,
                });
            }
        }
        // ORDER BY score DESC, timestamp DESC (NULL last), session_key,
        // ordinal, passage id.
        candidates.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| match (a.timestamp, b.timestamp) {
                    (Some(x), Some(y)) => y.cmp(&x),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => std::cmp::Ordering::Equal,
                })
                .then(a.key.cmp(&b.key))
                .then(a.ordinal.cmp(&b.ordinal))
                .then(a.passage.cmp(&b.passage))
        });
        // Keep full message JSON out of SQLite's candidate sorter. A long
        // message can have thousands of matching passages but is hydrated once.
        let mut hydrate = tx.prepare_cached("SELECT payload FROM messages WHERE id = ?1")?;
        let mut seen_messages = HashSet::new();
        let mut seen_content = HashSet::new();
        let mut counts: HashMap<(String, String), usize> = HashMap::new();
        let mut groups: HashMap<(String, String), usize> = HashMap::new();
        let mut echoes: HashMap<(String, String), Vec<Echo>> = HashMap::new();
        let mut results: Vec<SearchResult> = Vec::new();
        for candidate in &candidates {
            let id = candidate.message;
            if !seen_messages.insert(id) {
                continue;
            }
            let session = selected[keys[candidate.key]];
            let logical_session = (session.source.clone(), session.id.to_lowercase());
            if request.group_by_session
                && results.len() == request.limit
                && !groups.contains_key(&logical_session)
            {
                continue;
            }
            if counts.get(&logical_session).copied().unwrap_or(0) >= 3 {
                continue;
            }
            let payload: String = hydrate.query_row([id], |r| r.get(0))?;
            let mut message: Message = serde_json::from_str(&payload)?;
            if candidate.ordinal == 0 {
                message.timestamp = session.activity_time().to_owned();
            }
            // Preserve code, digits, quotes, case and the full message. The
            // similar-search fuzzy signature conflates E100/E200 and shared preambles.
            // Dedup is per conversation so the same error text in another
            // session remains a separate hit.
            let sig = (
                logical_session.clone(),
                message.role.clone(),
                message.content.trim().to_owned(),
                message.tool_uses.clone(),
                message.files_referenced.clone(),
            );
            if !seen_content.insert(sig) {
                continue;
            }
            // The title and prompt rows usually repeat the first user message.
            // One sentence must not fill a conversation's three slots: a
            // synthetic row yields to, or is replaced by, the real message.
            let synthetic = is_synthetic(&message);
            let echo = match message.uuid.as_str() {
                "index-title" => echo_text(&session.summary),
                _ if synthetic || message.role == "user" => echo_text(&message.content),
                _ => String::new(),
            };
            let shown = echoes.entry(logical_session.clone()).or_default();
            let twin = (!echo.is_empty())
                .then(|| {
                    shown.iter().position(|(other, other_synthetic): &Echo| {
                        (synthetic || other_synthetic.is_some())
                            && (other.starts_with(&echo) || echo.starts_with(other.as_str()))
                    })
                })
                .flatten();
            if synthetic && twin.is_some() {
                continue;
            }
            let score = candidate.score;
            message.relevance_score = score;
            message.final_score = score;
            let passage_id = candidate.passage;
            // Stored ordinals 0 and 1 are the title and prompt rows; real
            // messages are stored at their transcript position + 2.
            let ordinal = (!synthetic)
                .then_some(candidate.ordinal)
                .and_then(|stored| usize::try_from(stored).ok()?.checked_sub(2));
            // The excerpt is computed for all accepted hits after the loop;
            // until then a hit's snippet holds its passage id.
            let snippet = passage_id.to_string();
            if let Some(twin) = twin {
                // Keep the synthetic row's rank; show the message it echoed.
                // The title and prompt rows are distinct: replace the twin.
                let twin_uuid = std::mem::replace(&mut shown[twin], (echo, None)).1;
                let slot = results
                    .iter_mut()
                    .filter(|r| {
                        r.session.source == session.source
                            && r.session.id.eq_ignore_ascii_case(&session.id)
                    })
                    .flat_map(|r| {
                        std::iter::once((&mut r.message, &mut r.snippet, &mut r.ordinal)).chain(
                            r.additional_matches
                                .iter_mut()
                                .map(|m| (&mut m.message, &mut m.snippet, &mut m.ordinal)),
                        )
                    })
                    .find(|(m, _, _)| Some(&m.uuid) == twin_uuid.as_ref());
                if let Some((slot_message, slot_snippet, slot_ordinal)) = slot {
                    message.relevance_score = slot_message.relevance_score;
                    message.final_score = slot_message.final_score;
                    *slot_message = message;
                    *slot_snippet = Some(snippet);
                    *slot_ordinal = ordinal;
                }
                continue;
            }
            if !echo.is_empty() {
                shown.push((echo, synthetic.then(|| message.uuid.clone())));
            }
            *counts.entry(logical_session.clone()).or_default() += 1;
            if request.group_by_session
                && let Some(&group) = groups.get(&logical_session)
            {
                results[group].additional_matches.push(SearchMatch {
                    message,
                    snippet: Some(snippet),
                    ordinal,
                });
            } else {
                groups.insert(logical_session, results.len());
                results.push(SearchResult {
                    session: session.clone(),
                    message,
                    snippet: Some(snippet),
                    ordinal,
                    additional_matches: Vec::new(),
                });
            }
            if results.len() == request.limit
                && (!request.group_by_session || counts.values().all(|count| *count >= 3))
            {
                break;
            }
        }
        let wanted: Vec<i64> = results
            .iter()
            .flat_map(|r| {
                std::iter::once(&r.snippet).chain(r.additional_matches.iter().map(|m| &m.snippet))
            })
            .filter_map(|s| s.as_deref()?.parse().ok())
            .collect();
        let excerpts = excerpts(&tx, &query.broad, &wanted)?;
        let fallback = if request.query.len() > 4096 {
            &request.query[..request.query.floor_char_boundary(4096)]
        } else {
            request.query
        };
        let finish = |message: &Message, snippet: &mut Option<String>| {
            let Some(id) = snippet.as_deref().and_then(|s| s.parse::<i64>().ok()) else {
                return;
            };
            let raw = excerpts.get(&id).map(String::as_str).unwrap_or("");
            let text = if raw.trim().is_empty() {
                snippet_around_match(&message.content, fallback, 200)
            } else {
                raw.to_owned()
            };
            *snippet = Some(cap_excerpt(&text, SNIPPET_CHARS));
        };
        for result in &mut results {
            finish(&result.message, &mut result.snippet);
            for extra in &mut result.additional_matches {
                finish(&extra.message, &mut extra.snippet);
            }
        }
        Ok(results)
    }
}

/// FTS5 excerpts of the given passages for one MATCH expression, in a single
/// statement: the expression is expanded once (a short prefix such as `4*`
/// can cost tens of milliseconds) and `snippet()` runs only on these rows.
fn excerpts(conn: &Connection, expr: &str, ids: &[i64]) -> Result<HashMap<i64, String>> {
    let mut out = HashMap::new();
    let (Some(&low), Some(&high)) = (ids.iter().min(), ids.iter().max()) else {
        return Ok(out);
    };
    let mut stmt = conn.prepare_cached(
        "SELECT rowid,
                CASE WHEN rowid IN (SELECT value FROM json_each(?2))
                     THEN snippet(passages_fts, -1, '', '', ' … ', 40) END
         FROM passages_fts
         WHERE passages_fts MATCH ?1 AND rowid BETWEEN ?3 AND ?4",
    )?;
    let mut rows = stmt.query(params![expr, serde_json::to_string(ids)?, low, high])?;
    while let Some(row) = rows.next()? {
        if let Some(excerpt) = row.get::<_, Option<String>>(1)? {
            out.insert(row.get(0)?, excerpt);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::Progress;
    use std::time::{Duration, Instant};

    /// `passages` and `messages` hold the full text. Ranking reads one row per
    /// match, so touching either costs seconds when the index is not cached.
    #[test]
    fn ranking_never_reads_the_tables_that_hold_message_text() {
        let index = super::Bm25Backend::open(None).unwrap();
        let mut stmt = index
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {}", super::CANDIDATES_SQL))
            .unwrap();
        let steps: Vec<String> = stmt
            .query_map(rusqlite::params!["word", None::<i64>, "all", 0.3], |r| {
                r.get(3)
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(steps.len(), 2, "{steps:?}");
        assert!(steps[0].starts_with("SCAN passages_fts "), "{steps:?}");
        assert!(
            steps[1].starts_with("SEARCH candidates USING INTEGER PRIMARY KEY"),
            "{steps:?}"
        );
    }

    #[test]
    fn a_writing_cursor_database_is_scanned_once_per_batch() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("state.vscdb");
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE composerHeaders(composerId TEXT PRIMARY KEY,value TEXT);
                           CREATE TABLE cursorDiskKV(key TEXT PRIMARY KEY,value BLOB);",
        )
        .unwrap();
        let batch = super::CursorShapes::default();
        let first = batch.load(&path, true).unwrap();
        assert!(first.stamp.is_none());
        for _ in 0..48 {
            assert!(std::sync::Arc::ptr_eq(
                &first,
                &batch.load(&path, true).unwrap()
            ));
        }
        let next = super::CursorShapes::default().load(&path, true).unwrap();
        assert!(!std::sync::Arc::ptr_eq(&first, &next));
    }

    #[test]
    fn sync_batches_are_bounded_by_session_count_and_source_bytes() {
        let sizes = [10u64, 30, 5, 1, 1, 1, 50];
        let batches: Vec<Vec<usize>> =
            super::batches(&[0, 1, 2, 3, 4, 5, 6], |i| sizes[i], 3, 32).collect();
        // 10 fits; 30 would exceed 32 bytes; 5 joins nothing after 30; then a
        // count-bounded run of three; an oversized session is its own batch.
        assert_eq!(
            batches,
            vec![vec![0], vec![1], vec![2, 3, 4], vec![5], vec![6]]
        );
    }

    use super::{grouped_message_oversample, match_query};

    #[test]
    fn a_maintenance_lock_from_a_run_that_died_is_reclaimed_within_minutes() {
        use std::time::Duration;
        assert!(
            !super::maintenance_lock_stale(Duration::from_secs(30)),
            "a run in progress"
        );
        assert!(
            super::maintenance_lock_stale(Duration::from_secs(11 * 60)),
            "a VACUUM takes seconds; a lock this old belongs to a run that was killed"
        );
    }

    #[test]
    fn a_checkpoint_after_removals_is_passive_unless_the_wal_has_grown() {
        assert_eq!(super::checkpoint_mode(0), "PASSIVE");
        assert_eq!(super::checkpoint_mode(super::WAL_TRUNCATE_ABOVE), "PASSIVE");
        assert_eq!(
            super::checkpoint_mode(super::WAL_TRUNCATE_ABOVE + 1),
            "TRUNCATE"
        );
    }

    #[test]
    fn compaction_is_due_for_a_bloated_index_at_most_once_a_day() {
        use std::time::{Duration, SystemTime};
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let mib = 1u64 << 20;
        let due = |free: u64, total: u64, last: Option<SystemTime>| {
            super::compaction_due(free, total, last, now)
        };
        assert!(due(400 * mib, 750 * mib, None), "half the file is free");
        assert!(
            !due(20 * mib, 40 * mib, None),
            "half free but too small to be worth a vacuum"
        );
        assert!(
            !due(100 * mib, 1000 * mib, None),
            "a tenth free is below the ratio"
        );
        assert!(
            !due(400 * mib, 750 * mib, Some(now - Duration::from_secs(3600))),
            "compacted an hour ago"
        );
        assert!(
            due(
                400 * mib,
                750 * mib,
                Some(now - super::COMPACT_COOLDOWN - Duration::from_secs(1))
            ),
            "the cooldown has passed"
        );
        assert!(!due(0, 0, None), "an empty file");
    }

    #[test]
    fn a_cursor_digest_is_trusted_to_its_shape_until_its_check_is_due() {
        let stamp = super::CursorStamp {
            path: "state.vscdb".into(),
            observed: None,
            digest: "digest".into(),
            shape: Some("3@17/9:120/abcd".into()),
            verified: Some(1_000_000),
        };
        let soon = 1_000_000 + 60_000;
        let valid = |stamp: &super::CursorStamp, shape: &str, active: bool, now: u64| {
            super::digest_still_valid(stamp, shape, active, "conversation", now)
        };
        assert!(valid(&stamp, "3@17/9:120/abcd", false, soon));
        assert!(!valid(&stamp, "4@18/9:120/abcd", false, soon), "a new row");
        assert!(
            !valid(&stamp, "3@17/9:121/abcd", false, soon),
            "a longer composerData"
        );
        assert!(
            !valid(&stamp, "3@17/9:120/ef01", false, soon),
            "a changed header"
        );
        assert!(
            !valid(&stamp, "3@17/9:120/abcd", true, soon),
            "an active conversation"
        );
        let late = 1_000_000 + 2 * super::VERIFY_INTERVAL.as_millis() as u64;
        assert!(
            !valid(&stamp, "3@17/9:120/abcd", false, late),
            "the periodic check is due"
        );
        let unverified = super::CursorStamp {
            verified: None,
            ..stamp.clone()
        };
        assert!(
            !valid(&unverified, "3@17/9:120/abcd", false, soon),
            "a stamp from an index that never hashed with a shape"
        );
        let shapeless = super::CursorStamp {
            shape: None,
            ..stamp
        };
        assert!(!valid(&shapeless, "3@17/9:120/abcd", false, soon));
    }

    #[test]
    fn progress_off_a_terminal_is_one_line_and_only_when_slow() {
        let start = Instant::now();
        let mut p = Progress::starting_at(false, start);
        assert_eq!(
            p.tick(10, 100, start + Duration::from_millis(200)),
            None,
            "fast syncs say nothing"
        );
        let first = p.tick(40, 100, start + Duration::from_millis(800));
        assert_eq!(
            first.as_deref(),
            Some("Updating search index (100 changed sessions)…\n")
        );
        assert_eq!(p.tick(70, 100, start + Duration::from_secs(3)), None);
        assert_eq!(p.tick(99, 100, start + Duration::from_secs(9)), None);
        assert_eq!(p.finish(), None);
    }

    #[test]
    fn progress_on_a_terminal_rewrites_one_line_and_clears_it() {
        let start = Instant::now();
        let mut p = Progress::starting_at(true, start);
        assert_eq!(p.finish(), None, "nothing shown, nothing to clear");
        assert_eq!(p.tick(1, 100, start + Duration::from_millis(100)), None);
        assert_eq!(
            p.tick(40, 100, start + Duration::from_millis(800))
                .as_deref(),
            Some("\rUpdating search index: 40/100 changed sessions")
        );
        assert_eq!(p.tick(41, 100, start + Duration::from_millis(900)), None);
        assert_eq!(
            p.tick(90, 100, start + Duration::from_millis(1600))
                .as_deref(),
            Some("\rUpdating search index: 90/100 changed sessions")
        );
        assert_eq!(p.finish().as_deref(), Some("\r\x1b[2K"));
    }

    #[test]
    fn progress_is_cleared_before_a_warning_on_a_terminal() {
        let start = Instant::now();
        let mut p = Progress::starting_at(true, start);
        assert_eq!(p.clear(), None, "nothing shown yet");
        p.tick(40, 100, start + Duration::from_millis(800));
        assert_eq!(
            p.clear().as_deref(),
            Some("\r\x1b[2K"),
            "clear the line first"
        );
        assert_eq!(p.finish(), None, "already cleared; nothing left to clear");
        // Progress resumes on a fresh line after the warning.
        assert!(
            p.tick(60, 100, start + Duration::from_millis(1600))
                .is_some()
        );
        assert_eq!(p.finish().as_deref(), Some("\r\x1b[2K"));

        let mut captured = Progress::starting_at(false, start);
        captured.tick(40, 100, start + Duration::from_millis(800));
        assert_eq!(
            captured.clear(),
            None,
            "a captured line ends in a newline already"
        );
    }

    #[test]
    fn grouped_oversample_stays_bounded() {
        assert_eq!(grouped_message_oversample(2), 12);
        assert!(grouped_message_oversample(15) < usize::MAX / 2);
    }

    #[test]
    fn match_query_caps_analyzer_tokens_on_dotted_repeats() {
        let parsed = match_query(&"sqlite.rust.".repeat(5000))
            .unwrap()
            .expect("repeated dotted text still has analyzer tokens");
        assert!(parsed.phrase.is_none(), "{}", parsed.broad);
        assert!(parsed.broad.len() < 200, "{}", parsed.broad);
        assert!(parsed.broad.contains("sqlite"));
        assert!(parsed.broad.contains("rust"));
    }

    #[test]
    fn match_query_deduplicates_repeated_words() {
        let parsed = match_query(&"error fix ".repeat(3000))
            .unwrap()
            .expect("repeated words still form a query");
        assert_eq!(parsed.broad.matches(" OR (").count(), 1, "{}", parsed.broad);
        assert!(parsed.phrase.is_none());
        // Distinct chunks that share analyzer tokens are still bounded.
        let noisy: String = (0..5000)
            .map(|i| format!("{} ", "-".repeat(i % 700 + 1) + "x"))
            .collect();
        let parsed = match_query(&noisy).unwrap().unwrap();
        assert!(parsed.broad.matches(" OR ").count() <= 2 * super::MAX_ANALYZER_TOKENS);
    }

    #[test]
    fn match_query_accepts_more_than_sixty_four_terms() {
        let query = (0..100)
            .map(|i| format!("term{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let parsed = match_query(&query)
            .unwrap()
            .expect("long term lists are capped, not rejected");
        assert!(parsed.phrase.is_none());
        assert!(parsed.broad.contains("term0"));
        assert!(parsed.broad.contains("term99"));
    }
}
