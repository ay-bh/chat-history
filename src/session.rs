use crate::parser::{
    clean_first_prompt, clean_prompt, extract_text, indexable_user_text, is_clear_metadata,
    is_contextual_user_fragment, is_warmup_message, slash_command_text,
};
use chrono::{DateTime, FixedOffset, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

// Catalog entry kind for cached transcript metadata. Bump when first-prompt or
// title extraction changes so unchanged files are re-read, not served stale.
const TRANSCRIPT_KIND: &str = "transcript-v2";
// Claude entries also carry the transcript's first timestamp.
const CLAUDE_TRANSCRIPT_KIND: &str = "transcript-v3";

/// The lines of a transcript, like `BufRead::lines`, except that a read
/// error ends them instead of repeating forever: an unreadable path such as a
/// directory fails the same way on every read. The error is kept in `error`.
/// A line that is not UTF-8 is skipped, like any other malformed record.
pub(crate) struct TranscriptLines<R> {
    reader: R,
    buf: Vec<u8>,
    pub(crate) error: Option<std::io::Error>,
}

impl<R: BufRead> TranscriptLines<R> {
    pub(crate) fn new(reader: R) -> Self {
        Self {
            reader,
            buf: Vec::new(),
            error: None,
        }
    }
}

impl<R: BufRead> Iterator for TranscriptLines<R> {
    type Item = String;

    fn next(&mut self) -> Option<String> {
        if self.error.is_some() {
            return None;
        }
        loop {
            self.buf.clear();
            match self.reader.read_until(b'\n', &mut self.buf) {
                Ok(0) => return None,
                Ok(_) => {
                    if self.buf.ends_with(b"\n") {
                        self.buf.pop();
                        if self.buf.ends_with(b"\r") {
                            self.buf.pop();
                        }
                    }
                    if let Ok(line) = std::str::from_utf8(&self.buf) {
                        return Some(line.to_owned());
                    }
                }
                Err(e) => {
                    self.error = Some(e);
                    return None;
                }
            }
        }
    }
}

fn transcript_lines(path: &Path) -> Option<TranscriptLines<BufReader<fs::File>>> {
    Some(TranscriptLines::new(BufReader::new(
        fs::File::open(path).ok()?,
    )))
}

/// Persisted provider names are part of the catalog and search index keys.
#[derive(Clone, Copy, Debug, Eq, PartialEq, clap::ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Source {
    Claude,
    Codex,
    #[value(alias = "cursor-agent")]
    Cursor,
    CursorIde,
    GrokDesktop,
}

impl Source {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Cursor => "cursor",
            Self::CursorIde => "cursor-ide",
            Self::GrokDesktop => "grok-desktop",
        }
    }

    /// The provider whose environment variable names a session of this
    /// source in [`calling_sessions`]. Grok Build desktop's agent host still
    /// exports `CURSOR_CONVERSATION_ID`, set to the session id.
    pub fn calling_provider(self) -> &'static str {
        match self {
            Self::Cursor | Self::CursorIde | Self::GrokDesktop => "cursor",
            other => other.as_str(),
        }
    }

    pub(crate) fn stored(name: &str) -> Option<Self> {
        use clap::ValueEnum;
        Self::value_variants()
            .iter()
            .copied()
            .find(|s| s.as_str() == name)
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
pub struct Session {
    pub source: String,
    pub id: String,
    pub summary: String,
    pub first_prompt: String,
    pub created: String,
    pub modified: String,
    pub date: String,
    pub messages: u64,
    pub branch: String,
    pub project: String,
    pub file: String,
    pub is_sidechain: bool,
    /// Same composer id also exists in Cursor IDE SQLite (sidebar chat).
    pub also_ide: bool,
}

impl Session {
    // Keep the filesystem mtime in the stored session for compatibility
    // with existing indexes. Compression itself was not user activity.
    pub(crate) fn activity_time(&self) -> &str {
        if self.modified.is_empty() || (self.source == "codex" && self.file.ends_with(".zst")) {
            &self.created
        } else {
            &self.modified
        }
    }

    /// See [`Source::calling_provider`].
    pub fn calling_provider(&self) -> Option<&'static str> {
        Source::stored(&self.source).map(Source::calling_provider)
    }

    pub fn is_cursor(&self) -> bool {
        matches!(
            Source::stored(&self.source),
            Some(Source::Cursor | Source::CursorIde)
        )
    }

    pub(crate) fn sqlite_backed(&self) -> bool {
        matches!(
            Path::new(&self.file).extension().and_then(|e| e.to_str()),
            Some("db" | "vscdb" | "sqlite")
        )
    }

    /// A CLI chat whose metadata is available, but whose transcript is not.
    pub fn is_cursor_store_only(&self) -> bool {
        self.source == "cursor"
            && Path::new(&self.file)
                .file_name()
                .is_some_and(|n| n == "store.db")
    }

    /// Listed as `cursor-ide`: SQLite-only composers, or IDE Agent chats that
    /// also have an `agent-transcripts` jsonl with the same id.
    pub fn is_ide_ui(&self) -> bool {
        self.source == "cursor-ide" || self.also_ide
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Message {
    #[allow(dead_code)]
    pub uuid: String,
    pub timestamp: String,
    pub role: String,
    pub content: String,
    pub session_id: String,
    pub project_path: String,
    pub tool_uses: Vec<String>,
    pub files_referenced: Vec<String>,
    pub error_patterns: Vec<String>,
    pub relevance_score: f64,
    pub final_score: f64,
    /// Output of a chat-history command. `view` shows it; search never
    /// indexes it, since it repeats other sessions' text.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub history_output: bool,
}

impl Message {
    pub fn content_lower(&self) -> String {
        self.content.to_lowercase()
    }
}

#[derive(Default)]
pub struct SessionMeta {
    pub summary: Option<String>,
    pub custom_title: Option<String>,
    pub model: Option<String>,
    pub total_tokens: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct IndexFile {
    #[serde(default)]
    entries: Vec<IndexEntry>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct IndexEntry {
    #[serde(default)]
    session_id: String,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    first_prompt: String,
    #[serde(default)]
    created: String,
    #[serde(default)]
    modified: String,
    #[serde(default)]
    message_count: u64,
    #[serde(default)]
    git_branch: String,
    #[serde(default)]
    project_path: String,
    #[serde(default)]
    full_path: String,
    #[serde(default)]
    is_sidechain: bool,
}

fn home_dir() -> PathBuf {
    user_home().unwrap_or_else(|| PathBuf::from("."))
}

/// Resolve the user home directory (macOS/Linux `HOME`, Windows `USERPROFILE`).
pub fn user_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

pub fn claude_projects_dir() -> PathBuf {
    if let Ok(config_dir) = std::env::var("CLAUDE_CONFIG_DIR") {
        return PathBuf::from(config_dir).join("projects");
    }
    home_dir().join(".claude").join("projects")
}

fn cursor_projects_dir() -> PathBuf {
    home_dir().join(".cursor").join("projects")
}

pub fn codex_home() -> PathBuf {
    // A set-but-empty CODEX_HOME conventionally means unset; honoring it
    // would resolve everything relative to the current directory.
    if let Some(dir) = std::env::var_os("CODEX_HOME")
        && !dir.is_empty()
    {
        return PathBuf::from(dir);
    }
    home_dir().join(".codex")
}

fn codex_sessions_dir() -> PathBuf {
    codex_home().join("sessions")
}

/// What the first records of a Claude transcript say about where and when
/// it started.
#[derive(Default)]
struct ClaudeHead {
    cwd: Option<String>,
    branch: Option<String>,
    /// The first record's timestamp: when the session started.
    started: Option<String>,
}

// Reads cwd, gitBranch and the first timestamp from the first records of a
// Claude transcript. The opening records (mode, permission-mode, ...) carry
// none of them, so a few more lines are read than records that do.
fn read_claude_head(path: &Path) -> ClaudeHead {
    let mut head = ClaudeHead::default();
    let Some(lines) = transcript_lines(path) else {
        return head;
    };
    for line in lines.take(20) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let entry: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if head.cwd.is_none()
            && let Some(c) = entry.get("cwd").and_then(Value::as_str)
            && !c.is_empty()
        {
            head.cwd = Some(c.to_string());
        }
        if head.branch.is_none()
            && let Some(b) = entry.get("gitBranch").and_then(Value::as_str)
            && !b.is_empty()
        {
            head.branch = Some(b.to_string());
        }
        if head.started.is_none()
            && let Some(t) = entry.get("timestamp").and_then(Value::as_str)
            && parse_any_timestamp(t).is_some()
        {
            head.started = Some(t.to_string());
        }
        if head.cwd.is_some() && head.branch.is_some() && head.started.is_some() {
            break;
        }
    }
    head
}

// Current Claude Code appends ai-title records as the session title evolves;
// the last one is the current title. Read from the tail to avoid scanning
// whole transcripts during listing.
fn claude_ai_title(path: &Path) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    const TAIL: u64 = 64 * 1024;
    let start = len.saturating_sub(TAIL);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    // The seek may land mid-character; decode lossily and skip the partial line.
    let buf = String::from_utf8_lossy(&bytes);
    let mut ai_title = None;
    let mut custom_title_cleared = false;
    for line in buf.lines().rev() {
        if !line.contains("\"ai-title\"") && !line.contains("\"custom-title\"") {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        match entry.get("type").and_then(Value::as_str) {
            Some("custom-title") => {
                if custom_title_cleared {
                    continue;
                }
                let title = entry
                    .get("customTitle")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if !title.is_empty() {
                    return Some(title.to_string());
                }
                custom_title_cleared = true;
            }
            Some("ai-title") if ai_title.is_none() => {
                let title = entry
                    .get("aiTitle")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if !title.is_empty() {
                    ai_title = Some(title.to_string());
                }
            }
            _ => {}
        }
    }
    ai_title
}

pub fn encode_path_for_claude(path: &Path) -> String {
    // Claude Code encodes project dirs by replacing every character outside
    // ASCII [a-zA-Z0-9] with '-' (claude-code#19972), not just separators.
    path.to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// The folder under `~/.claude/projects` that holds a Claude transcript (a
/// subagent's too): Claude Code's encoding of the workspace it was written
/// from.
fn claude_project_folder(session: &Session) -> Option<String> {
    let relative = Path::new(&session.file)
        .strip_prefix(claude_projects_dir())
        .ok()?;
    Some(
        relative
            .components()
            .next()?
            .as_os_str()
            .to_string_lossy()
            .into_owned(),
    )
}

/// The project folder names Claude Code could have given `cwd`: as spelled
/// and as the system resolves it.
fn claude_project_folders(cwd: &Path) -> Vec<String> {
    let mut folders = vec![encode_path_for_claude(cwd)];
    if let Ok(real) = fs::canonicalize(cwd) {
        folders.push(encode_path_for_claude(&real));
    }
    folders
}

fn normalize_for_project_match(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect::<String>()
        .to_lowercase()
}

pub fn copy_session_to_dir(session: &Session, target_dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(target_dir)?;

    // A Claude subagent resumes as the session that ran it: copy that
    // session's transcript, whose folder holds the subagent.
    let thread = thread_id(session);
    let parent_file = (thread != session.id)
        .then(|| {
            let project = Path::new(&session.file).parent()?.parent()?.parent()?;
            Some(project.join(format!("{thread}.jsonl")))
        })
        .flatten();
    let src = parent_file.as_deref().unwrap_or(Path::new(&session.file));
    let id = if parent_file.is_some() {
        &thread
    } else {
        &session.id
    };
    let filename = src.file_name().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("session file path '{}' has no filename", session.file),
        )
    })?;
    let destination = target_dir.join(filename);
    // A continued copy still records its original workspace. It may already
    // be the selected transcript here, including through a directory alias.
    if same_file(src, &destination) {
        return Ok(());
    }
    // A dangling link also occupies the destination. Detect it before
    // publishing the companion tree, even if the transcript is absent.
    if !matches!(fs::symlink_metadata(&destination), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("refusing to replace {}", destination.display()),
        ));
    }
    // Publish the JSONL last. A failed copy must never become the preferred
    // local transcript on the next invocation, even if two resumes race.
    let staged = tempfile::NamedTempFile::new_in(target_dir)?;
    fs::copy(src, staged.path())?;
    if let Some(parent) = src.parent() {
        if Path::new(id).file_name() != Some(std::ffi::OsStr::new(id)) {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        let companion = parent.join(id);
        if companion.try_exists()? {
            let dest = target_dir.join(id);
            stage_companion(&companion, &dest).map_err(|e| {
                if e.kind() == std::io::ErrorKind::AlreadyExists {
                    return std::io::Error::new(e.kind(), format!(
                        "companion path {} already exists. Check for another resume and inspect the existing files before retrying.",
                        dest.display()
                    ));
                }
                std::io::Error::new(
                    e.kind(),
                    format!("cannot copy companion to {}: {e}", dest.display()),
                )
            })?;
        }
    }
    // Never roll back by deleting a published tree: a concurrent writer
    // may already have added to it.
    staged.persist_noclobber(&destination).map_err(|e| {
        std::io::Error::new(
            e.error.kind(),
            format!("cannot publish {}: {}", destination.display(), e.error),
        )
    })?;
    Ok(())
}

/// How to resume a session in its original tool.
#[derive(Debug, PartialEq, Eq)]
pub enum ResumeAction {
    Exec {
        bin: String,
        args: Vec<String>,
        workdir: Option<PathBuf>,
    },
    Print {
        cmdline: String,
    },
}

/// Keep the string-based library API for callers that launch UTF-8 paths.
/// [`ResumeAction::resolve`] also supports native paths and reports why
/// a session cannot be resumed.
pub fn resume_command(session: &Session) -> Option<ResumeAction> {
    match ResumeAction::resolve(session) {
        ResumePlan::Exec { bin, args, workdir } => Some(ResumeAction::Exec {
            bin: bin.into_string().ok()?,
            args,
            workdir,
        }),
        ResumePlan::Print { cmdline } => Some(ResumeAction::Print { cmdline }),
        ResumePlan::Unavailable | ResumePlan::MissingCursorAgent => None,
    }
}

/// A single lookup of the workspace and launcher, with no lossy path conversions.
#[derive(Debug, PartialEq, Eq)]
pub enum ResumePlan {
    Exec {
        bin: std::ffi::OsString,
        args: Vec<String>,
        workdir: Option<PathBuf>,
    },
    Print {
        cmdline: String,
    },
    MissingCursorAgent,
    Unavailable,
}

impl ResumeAction {
    /// Resolve binary, args, and working directory once for this invocation.
    /// Prefer the named Cursor CLI. Never exec `cursor agent`
    /// (that launcher can download the CLI as a side effect).
    pub fn resolve(session: &Session) -> ResumePlan {
        match session.source.as_str() {
            "codex" => ResumePlan::Exec {
                bin: "codex".into(),
                // Codex knows a continuation page by its thread.
                args: vec!["resume".into(), thread_id(session)],
                workdir: existing_absolute_dir(&session.project),
            },
            "claude" => ResumePlan::Exec {
                bin: "claude".into(),
                // A subagent reopens as the session that ran it.
                args: vec!["--resume".into(), thread_id(session)],
                workdir: existing_absolute_dir(&session.project),
            },
            // A cursor-ide row can still be a CLI chat the IDE indexes (or a
            // CLI chat whose transcript is gone): the store decides, not the tag.
            "cursor" | "cursor-ide" => {
                // Only chats the Agent CLI itself stored can be resumed, and only
                // from their own workspace; anything else would start a blank chat.
                let Some(cwd) = crate::cursor_cli::resume_workspace(session) else {
                    return ResumePlan::Unavailable;
                };
                let bin = executables_on_path("cursor-agent")
                    .next()
                    .or_else(|| executables_on_path("agent").find(|path| !is_grok_launcher(path)));
                let args = vec![
                    "--resume".into(),
                    session.id.clone(),
                    "--workspace".into(),
                    cwd.to_string_lossy().into_owned(),
                ];
                // A bare name would search relative PATH entries again after chdir.
                if let Some(bin) = bin {
                    return ResumePlan::Exec {
                        bin: bin.into_os_string(),
                        args,
                        workdir: Some(cwd),
                    };
                }
                if executables_on_path("cursor").next().is_some() {
                    let quoted = args
                        .iter()
                        .map(|s| shell_quote(s))
                        .collect::<Vec<_>>()
                        .join(" ");
                    return ResumePlan::Print {
                        cmdline: format!("cursor agent {quoted}"),
                    };
                }
                ResumePlan::MissingCursorAgent
            }
            _ => ResumePlan::Unavailable,
        }
    }
}

/// Quote one argument for copy-paste into a POSIX shell.
fn shell_quote(arg: &str) -> String {
    let safe = !arg.is_empty()
        && arg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./:@%+=,".contains(&b));
    if safe {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
}

/// `project` as an existing, absolute directory. Cursor slugs that could not
/// be decoded are kept verbatim (relative) for display; they must never be
/// used as a cwd or `--workspace`, or a same-named subdirectory of the
/// current directory would be picked up silently.
pub(crate) fn existing_absolute_dir(project: &str) -> Option<PathBuf> {
    if project.is_empty() {
        return None;
    }
    let dir = PathBuf::from(project);
    (dir.is_absolute() && dir.is_dir()).then_some(dir)
}

fn executables_on_path(name: &str) -> impl Iterator<Item = PathBuf> + '_ {
    let dirs: Vec<_> = std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).collect())
        .unwrap_or_default();
    dirs.into_iter()
        // Resume changes cwd. Resolve relative PATH entries before that happens.
        .filter_map(move |dir| std::path::absolute(dir.join(name)).ok())
        .filter(|p| p.metadata().is_ok_and(|m| m.is_file()) && is_executable(p))
}

/// Whether this process may execute the file. Mode bits alone are not
/// enough: a file whose owner lacks the execute bit is not executable by its
/// owner, even when the group and others have it.
#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `path` is a NUL-terminated string that outlives the call.
    unsafe { libc::access(path.as_ptr(), libc::X_OK) == 0 }
}

#[cfg(not(unix))]
fn is_executable(_: &Path) -> bool {
    true
}

fn is_grok_launcher(path: &Path) -> bool {
    let Ok(target) = path.canonicalize() else {
        return false;
    };
    target
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n == "grok" || n.starts_with("grok-"))
        || executables_on_path("grok").any(|grok| same_file(&grok, &target))
}

/// Whether two paths name one file. On Unix this compares device and inode,
/// so a hard link counts as well as a symbolic link.
#[cfg(unix)]
fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (fs::metadata(a), fs::metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

// Copy privately on the destination filesystem. A read error drops the
// partial tree, leaving the final name available for the next resume.
fn stage_companion(src: &Path, dst: &Path) -> std::io::Result<()> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(".resume-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let staging = builder.tempdir_in(dst.parent().ok_or(std::io::ErrorKind::InvalidInput)?)?;
    let tree = staging.path().join("companion");
    copy_dir_recursive(src, &tree)?;
    #[cfg(any(target_vendor = "apple", target_os = "linux", target_os = "android"))]
    {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        renameat_with(CWD, tree, CWD, dst, RenameFlags::NOREPLACE)?;
        Ok(())
    }
    #[cfg(windows)]
    {
        // Windows refuses to replace an existing directory.
        fs::rename(tree, dst)
    }
    #[cfg(not(any(
        target_vendor = "apple",
        target_os = "linux",
        target_os = "android",
        windows
    )))]
    {
        // An ordinary Unix rename could silently replace an empty directory.
        // Retain exclusive creation where no exclusive rename is available.
        copy_dir_recursive(&tree, dst)
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    // An existing tree may contain newer subagent transcripts. Never
    // merge into it or follow a pre-existing destination symlink.
    let entries = fs::read_dir(src)?;
    fs::create_dir(dst)?;
    for entry in entries {
        let entry = entry?;
        let dest_path = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_recursive(&entry.path(), &dest_path)?;
        } else {
            let staged = tempfile::NamedTempFile::new_in(dst)?;
            fs::copy(entry.path(), staged.path())?;
            staged.persist_noclobber(dest_path).map_err(|e| e.error)?;
        }
    }
    Ok(())
}

pub(crate) fn mtime_iso(path: &Path) -> Option<String> {
    let meta = crate::catalog::metadata(path).ok()?;
    system_time_iso(meta.modified().ok()?)
}

fn system_time_iso(time: SystemTime) -> Option<String> {
    let duration = time.duration_since(UNIX_EPOCH).ok()?;
    let seconds = i64::try_from(duration.as_secs()).ok()?;
    let dt = DateTime::<Utc>::from_timestamp(seconds, duration.subsec_nanos())?;
    Some(dt.format("%Y-%m-%dT%H:%M:%SZ").to_string())
}

pub fn parse_any_timestamp(s: &str) -> Option<DateTime<FixedOffset>> {
    let s = s.replace('Z', "+00:00");
    DateTime::parse_from_rfc3339(&s)
        .or_else(|_| DateTime::parse_from_str(&s, "%Y-%m-%dT%H:%M:%S%.f%:z"))
        .ok()
        .or_else(|| s.parse::<DateTime<Utc>>().ok().map(|t| t.fixed_offset()))
}

/// Cursor uses ISO strings in transcripts and milliseconds in SQLite metadata.
/// Never substitute a file or session time for an unknown message time.
pub(crate) fn cursor_timestamp(value: &Value) -> String {
    if let Some(s) = value.as_str() {
        return parse_any_timestamp(s)
            .map(|_| s.to_owned())
            .unwrap_or_default();
    }
    value.as_i64().map(ms_to_iso).unwrap_or_default()
}

/// The one epoch-milliseconds formatter for Cursor data: preserves
/// milliseconds when present, keeps whole seconds compact, and treats
/// non-positive or out-of-range values as unknown.
/// The local `YYYY-MM-DD` day of an ISO timestamp ("" for unknown), the
/// same calendar that `today` and `--from`/`--to` are read in. A value that
/// holds only a day is that day.
pub(crate) fn iso_date(iso: &str) -> String {
    if let Some(time) = parse_any_timestamp(iso) {
        return time
            .with_timezone(&chrono::Local)
            .date_naive()
            .format("%Y-%m-%d")
            .to_string();
    }
    iso.get(..10)
        .filter(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").is_ok())
        .unwrap_or("")
        .to_owned()
}

pub(crate) fn ms_to_iso(ms: i64) -> String {
    Some(ms)
        .filter(|ms| *ms > 0)
        .and_then(DateTime::<Utc>::from_timestamp_millis)
        .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true))
        .unwrap_or_default()
}

pub(crate) fn cursor_entry_timestamp(entry: &Value) -> String {
    [
        "/timestamp",
        "/createdAt",
        "/message/timestamp",
        "/message/createdAt",
    ]
    .iter()
    .filter_map(|p| entry.pointer(p))
    .map(cursor_timestamp)
    .find(|ts| !ts.is_empty())
    .unwrap_or_default()
}

fn mtime_date(path: &Path) -> Option<String> {
    mtime_iso(path).map(|iso| iso_date(&iso))
}

fn claude_first_prompt(path: &Path) -> String {
    let Some(lines) = transcript_lines(path) else {
        return String::new();
    };
    for line in lines {
        let trimmed = line.trim().to_string();
        if trimmed.is_empty() {
            continue;
        }
        let entry: Value = match serde_json::from_str(&trimmed) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if entry.get("type").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let content = entry
            .get("message")
            .and_then(|m| m.get("content"))
            .cloned()
            .unwrap_or(Value::String(String::new()));
        let text = extract_text(&content);
        let is_meta = entry.get("isMeta").and_then(Value::as_bool) == Some(true);
        if let Some(command) = slash_command_text(&text) {
            return command.chars().take(300).collect();
        }
        if is_meta {
            continue;
        }
        let cleaned = clean_prompt(&text);
        if !cleaned.is_empty() && !is_warmup_message(&cleaned) && !is_clear_metadata(&cleaned) {
            return cleaned.chars().take(300).collect();
        }
    }
    String::new()
}

pub(crate) fn cursor_first_prompt_jsonl(path: &Path) -> String {
    crate::catalog::read("cursor", "first-jsonl", path, false, || {
        cursor_first_prompt_jsonl_uncached(path)
    })
    .unwrap_or_default()
}

fn cursor_first_prompt_jsonl_uncached(path: &Path) -> Option<String> {
    for line in transcript_lines(path)? {
        let Ok(entry) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        // Role lives at the top level in Cursor agent transcripts; entries
        // without one are kept as candidates for older formats.
        if let Some(role) = entry.get("role").and_then(Value::as_str)
            && role != "user"
        {
            continue;
        }
        let content = entry
            .get("message")
            .and_then(|m| m.get("content"))
            .cloned()
            .unwrap_or(Value::String(String::new()));
        let text = extract_text(&content);
        // Clean before truncating: the first user message often opens with
        // kilobytes of preamble tags, and a raw prefix would cut off before
        // the actual query.
        let cleaned = clean_first_prompt(&text);
        if !cleaned.is_empty() && !is_warmup_message(&cleaned) && !is_clear_metadata(&cleaned) {
            return Some(cleaned.chars().take(300).collect());
        }
    }
    Some(String::new())
}

pub(crate) fn cursor_first_prompt_txt(path: &Path) -> String {
    crate::catalog::read("cursor", "first-txt", path, false, || {
        cursor_first_prompt_txt_uncached(path)
    })
    .unwrap_or_default()
}

fn cursor_first_prompt_txt_uncached(path: &Path) -> Option<String> {
    let content = fs::read_to_string(path).ok()?;
    for (i, line) in content.lines().enumerate() {
        if i == 0 {
            continue;
        }
        if i > 30 {
            break;
        }
        let s = line.trim();
        if !s.is_empty()
            && ![
                "<user_query>",
                "</user_query>",
                "user:",
                "assistant:",
                "<attached_files>",
            ]
            .contains(&s)
        {
            return Some(s.chars().take(300).collect());
        }
    }
    Some(String::new())
}

/// `created`, `modified` and the listed day of a Claude transcript: it
/// started at its first record's timestamp and was last written at its file
/// time. Without a usable first timestamp, the file time stands for both.
fn claude_times(path: &Path, started: Option<String>) -> (String, String, String) {
    let modified = mtime_iso(path).unwrap_or_default();
    let created = started.unwrap_or_else(|| modified.clone());
    let date = iso_date(&created);
    (created, modified, date)
}

#[derive(Default)]
struct ClaudeFiles {
    indexes: Vec<PathBuf>,
    transcripts: Vec<PathBuf>,
    subagents: Vec<PathBuf>,
}

// Collect legacy indexes at any depth in the same walk that finds normal
// transcripts. Only immediate project children are primary transcripts.
fn claude_files(base: &Path) -> ClaudeFiles {
    let mut found = ClaudeFiles::default();
    let mut dirs = vec![(base.to_path_buf(), 0usize)];
    let mut links = HashSet::new();
    while let Some((dir, depth)) = dirs.pop() {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let kind = entry.file_type().ok();
            let link = kind.is_some_and(|t| t.is_symlink());
            if kind.is_some_and(|t| t.is_dir()) || ((link || kind.is_none()) && path.is_dir()) {
                if link && !path.canonicalize().is_ok_and(|p| links.insert(p)) {
                    continue;
                }
                if depth == 1 {
                    found.subagents.push(path.join("subagents"));
                }
                dirs.push((path, depth + 1));
            } else if entry.file_name() == "sessions-index.json" {
                found.indexes.push(path);
            } else if depth == 1 && path.extension().is_some_and(|ext| ext == "jsonl") {
                found.transcripts.push(path);
            }
        }
    }
    found.indexes.sort_unstable();
    found
}

pub fn load_claude_sessions() -> Vec<Session> {
    let base = claude_projects_dir();
    if !base.exists() {
        return Vec::new();
    }
    let mut sessions = Vec::new();
    let mut indexed = BTreeMap::<String, Vec<Session>>::new();
    let mut metadata_only = Vec::new();

    let files = claude_files(&base);
    for idx_path in files.indexes {
        let Some(index) =
            crate::catalog::read::<IndexFile>("claude", "legacy-index", &idx_path, false, || {
                let mut index: IndexFile =
                    serde_json::from_str(&fs::read_to_string(&idx_path).ok()?).ok()?;
                for entry in &mut index.entries {
                    entry.first_prompt = entry.first_prompt.chars().take(300).collect();
                }
                Some(index)
            })
        else {
            continue;
        };
        for entry in index.entries {
            let date = Some(iso_date(&entry.created))
                .filter(|d| !d.is_empty())
                .unwrap_or_else(|| mtime_date(Path::new(&entry.full_path)).unwrap_or_default());
            let row = Session {
                source: "claude".into(),
                id: entry.session_id,
                summary: entry.summary,
                first_prompt: entry.first_prompt.chars().take(300).collect(),
                created: entry.created.clone(),
                modified: entry.modified,
                date,
                messages: entry.message_count,
                branch: entry.git_branch,
                project: entry.project_path,
                file: entry.full_path,
                is_sidechain: entry.is_sidechain,
                also_ide: false,
            };
            if Path::new(&row.file).is_file() {
                indexed.entry(row.id.clone()).or_default().push(row);
            } else {
                metadata_only.push(row);
            }
        }
    }

    for dir in files.subagents {
        push_claude_subagents(&dir, &mut sessions);
    }
    for path in files.transcripts {
        let sid = path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        if sid.starts_with("agent-") {
            continue;
        }
        let (cwd, branch, summary, first, started) =
            crate::catalog::read("claude", CLAUDE_TRANSCRIPT_KIND, &path, false, || {
                fs::File::open(&path).ok()?;
                let head = read_claude_head(&path);
                Some((
                    head.cwd,
                    head.branch,
                    claude_ai_title(&path).unwrap_or_default(),
                    claude_first_prompt(&path),
                    head.started,
                ))
            })
            .unwrap_or_default();
        // Use the index only to fill gaps in this transcript. Resumed
        // copies can share an ID, and symlinks can give one file two paths.
        let legacy = indexed
            .get_mut(&sid)
            .and_then(|rows| {
                rows.extract_if(.., |row| {
                    let file = Path::new(&row.file);
                    file == path || same_file(file, &path)
                })
                // If duplicate entries disagree, keep the child hidden.
                .max_by_key(|row| row.is_sidechain)
            })
            .unwrap_or_default();
        let started =
            started.or_else(|| (!iso_date(&legacy.created).is_empty()).then_some(legacy.created));
        let (created, modified, date) = claude_times(&path, started);
        let project = cwd.unwrap_or_else(|| {
            if !legacy.project.is_empty() {
                return legacy.project;
            }
            path.parent()
                .and_then(Path::file_name)
                .unwrap_or_default()
                .to_string_lossy()
                .replace('-', "/")
        });
        sessions.push(Session {
            source: "claude".into(),
            id: sid,
            summary: if summary.is_empty() {
                legacy.summary
            } else {
                summary
            },
            first_prompt: if first.is_empty() {
                legacy.first_prompt
            } else {
                first
            },
            created,
            modified,
            date,
            messages: 0,
            branch: branch.unwrap_or(legacy.branch),
            project,
            file: path.to_string_lossy().to_string(),
            is_sidechain: legacy.is_sidechain,
            also_ide: false,
        });
    }
    // Some indexed transcripts live outside the normal project layout.
    sessions.extend(indexed.into_values().flatten());
    // Retain legacy titles without transcripts when no live copy supersedes them.
    if !metadata_only.is_empty() {
        let live: HashSet<_> = sessions.iter().map(|s| s.id.as_str()).collect();
        metadata_only.retain(|s| !live.contains(s.id.as_str()));
        sessions.extend(metadata_only);
    }
    sessions
}

/// Claude Code writes each subagent's transcript beside its session, as
/// `<project>/<session>/subagents/agent-<id>.jsonl` with a `.meta.json` whose
/// `description` is the task it was given. Listed only with `--sidechains`.
fn push_claude_subagents(dir: &Path, sessions: &mut Vec<Session>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let (cwd, branch, _, first, started) =
            crate::catalog::read("claude", CLAUDE_TRANSCRIPT_KIND, &path, false, || {
                fs::File::open(&path).ok()?;
                let head = read_claude_head(&path);
                Some((
                    head.cwd,
                    head.branch,
                    String::new(),
                    claude_first_prompt(&path),
                    head.started,
                ))
            })
            .unwrap_or_default();
        let (created, modified, date) = claude_times(&path, started);
        // This file changes independently of the JSONL, including after a cache hit.
        let description = fs::read_to_string(path.with_extension("meta.json"))
            .ok()
            .and_then(|m| serde_json::from_str::<Value>(&m).ok())
            .and_then(|m| m.get("description")?.as_str().map(str::to_owned))
            .unwrap_or_default();
        sessions.push(Session {
            source: "claude".into(),
            id: path
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string(),
            summary: description,
            first_prompt: first,
            created,
            modified,
            date,
            messages: 0,
            branch: branch.unwrap_or_default(),
            project: cwd.unwrap_or_default(),
            file: path.to_string_lossy().to_string(),
            is_sidechain: true,
            also_ide: false,
        });
    }
}

/// Cursor stores each workspace as `~/.cursor/projects/<slug>/` where `<slug>`
/// is the absolute path with `/` replaced by `-`. Recover the spawn directory
/// by matching existing path components so hyphenated folder names survive
/// (e.g. `chat-history` stays one component, not `chat/history`).
fn cursor_workspace_dir(project_dir: &Path) -> String {
    let slug = project_dir
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    match decode_cursor_project_slug(&slug) {
        WorkspaceResolution::Exact(p) => p.to_string_lossy().into_owned(),
        _ => slug.into_owned(),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum WorkspaceResolution {
    Exact(PathBuf),
    Ambiguous,
    Missing,
}

/// Decode a Cursor project folder slug. Hyphen splits are not unique
/// (`a-b/c` vs `a/b-c`), so only a single existing path is trusted.
pub fn decode_cursor_project_slug(slug: &str) -> WorkspaceResolution {
    decode_from_root(Path::new("/"), slug)
}

/// The encode direction of the slug above: Cursor names
/// `~/.cursor/projects/<slug>` by replacing every run of non-alphanumeric
/// characters in the workspace path with one hyphen (matched all 204
/// resolved transcripts on a real install). The decoder only reverses `/`,
/// so a workspace containing other punctuation encodes but never decodes.
pub(crate) fn cursor_project_slug(workspace: &str) -> String {
    let mut slug = String::with_capacity(workspace.len());
    for c in workspace.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c);
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
    }
    slug.trim_end_matches('-').to_owned()
}

fn decode_from_root(root: &Path, slug: &str) -> WorkspaceResolution {
    if slug.is_empty() {
        return WorkspaceResolution::Missing;
    }
    let mut found = existing_slug_paths(root, slug);
    found.sort();
    found.dedup();
    match found.len() {
        1 => WorkspaceResolution::Exact(found.remove(0)),
        0 => WorkspaceResolution::Missing,
        _ => WorkspaceResolution::Ambiguous,
    }
}

#[cfg(test)]
thread_local! {
    /// Directory reads by `subdirectories`, for tests.
    static LISTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

type Subdirectories = std::rc::Rc<Vec<(String, PathBuf)>>;

thread_local! {
    /// Directory listings shared by the slug decodes of one discovery pass.
    static LISTINGS: std::cell::RefCell<Option<HashMap<PathBuf, Subdirectories>>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `f` with directory listings shared between its slug decodes. Every
/// Cursor project slug is decoded from `/` down and they share most of their
/// path, so without this each slug re-read (and stat'ed every entry of) the
/// home directory and its parents again. Outside such a pass every decode
/// reads the directories as they are.
fn with_directory_listings<T>(f: impl FnOnce() -> T) -> T {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            if self.0 {
                LISTINGS.with(|l| *l.borrow_mut() = None);
            }
        }
    }
    let outermost = LISTINGS.with(|l| {
        let mut l = l.borrow_mut();
        let outermost = l.is_none();
        if outermost {
            *l = Some(HashMap::new());
        }
        outermost
    });
    let _reset = Reset(outermost);
    f()
}

/// The subdirectories of `dir`, from the current pass's listings if there is
/// one (see [`with_directory_listings`]).
fn subdirectories(dir: &Path) -> Subdirectories {
    if let Some(found) = LISTINGS.with(|l| l.borrow().as_ref().and_then(|m| m.get(dir).cloned())) {
        return found;
    }
    #[cfg(test)]
    LISTED.with(|n| n.set(n.get() + 1));
    let found: Subdirectories = std::rc::Rc::new(
        fs::read_dir(dir)
            .map(|entries| {
                entries
                    .flatten()
                    .filter_map(|entry| {
                        let path = entry.path();
                        path.is_dir()
                            .then(|| (entry.file_name().to_string_lossy().into_owned(), path))
                    })
                    .collect()
            })
            .unwrap_or_default(),
    );
    LISTINGS.with(|l| {
        if let Some(m) = l.borrow_mut().as_mut() {
            m.insert(dir.to_path_buf(), found.clone());
        }
    });
    found
}

fn existing_slug_paths(root: &Path, rest: &str) -> Vec<PathBuf> {
    if rest.is_empty() {
        return if root.is_dir() {
            vec![root.to_path_buf()]
        } else {
            Vec::new()
        };
    }
    let mut out = Vec::new();
    for (name, path) in subdirectories(root).iter() {
        if rest == name {
            out.push(path.clone());
        } else if let Some(after) = rest.strip_prefix(name.as_str())
            && let Some(tail) = after.strip_prefix('-')
        {
            out.extend(existing_slug_paths(path, tail));
        }
    }
    out
}

pub fn load_cursor_sessions() -> Vec<Session> {
    let mut sessions = load_cursor_transcripts();
    // The CLI store knows the exact directory a chat ran in and can match an
    // undecoded slug; hooks only know the IDE window's roots, so they fill
    // whatever is still unpinned afterwards.
    crate::cursor_cli::merge_cli_sessions(&mut sessions);
    crate::cursor_hooks::merge_registered_transcripts(&mut sessions);
    sessions
}

fn load_cursor_transcripts() -> Vec<Session> {
    with_directory_listings(load_cursor_transcripts_in_pass)
}

fn load_cursor_transcripts_in_pass() -> Vec<Session> {
    let base = cursor_projects_dir();
    if !base.exists() {
        return Vec::new();
    }
    let mut sessions = Vec::new();

    if let Ok(project_dirs) = fs::read_dir(&base) {
        for pd in project_dirs.flatten() {
            let transcripts = pd.path().join("agent-transcripts");
            if !transcripts.is_dir() {
                continue;
            }
            let project = cursor_workspace_dir(&pd.path());
            let mut txt_ids: HashSet<String> = HashSet::new();
            let mut dir_entries: Vec<(String, PathBuf)> = Vec::new();
            if let Ok(entries) = fs::read_dir(&transcripts) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.extension().and_then(|e| e.to_str()) == Some("txt") {
                        let sid = path
                            .file_stem()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_string();
                        txt_ids.insert(sid.clone());
                        let jsonl_alt = transcripts.join(&sid).join(format!("{sid}.jsonl"));
                        let first = cursor_first_prompt_txt(&path);
                        let file = if jsonl_alt.exists() {
                            jsonl_alt.to_string_lossy().to_string()
                        } else {
                            path.to_string_lossy().to_string()
                        };
                        let iso = mtime_iso(Path::new(&file)).unwrap_or_default();
                        let date = mtime_date(Path::new(&file)).unwrap_or_default();
                        sessions.push(Session {
                            source: "cursor".into(),
                            id: sid,
                            summary: String::new(),
                            first_prompt: first,
                            created: iso.clone(),
                            modified: iso,
                            date,
                            messages: 0,
                            branch: String::new(),
                            project: project.clone(),
                            file,
                            is_sidechain: false,
                            also_ide: false,
                        });
                    } else if path.is_dir() {
                        let dirname = path
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_string();
                        dir_entries.push((dirname, path));
                    }
                }
            }
            for (dirname, path) in dir_entries {
                let subagents = path.join("subagents");
                if let Ok(entries) = fs::read_dir(&subagents) {
                    for entry in entries.flatten() {
                        let subagent_path = entry.path();
                        if subagent_path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                            continue;
                        }
                        let sid = subagent_path
                            .file_stem()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_string();
                        let first = cursor_first_prompt_jsonl(&subagent_path);
                        let iso = mtime_iso(&subagent_path).unwrap_or_default();
                        let date = mtime_date(&subagent_path).unwrap_or_default();
                        sessions.push(Session {
                            source: "cursor".into(),
                            id: sid,
                            summary: String::new(),
                            first_prompt: first,
                            created: iso.clone(),
                            modified: iso,
                            date,
                            messages: 0,
                            branch: String::new(),
                            project: project.clone(),
                            file: subagent_path.to_string_lossy().to_string(),
                            is_sidechain: true,
                            also_ide: false,
                        });
                    }
                }
                if txt_ids.contains(&dirname) {
                    continue;
                }
                let jf = path.join(format!("{dirname}.jsonl"));
                if !jf.exists() {
                    continue;
                }
                let first = cursor_first_prompt_jsonl(&jf);
                let iso = mtime_iso(&jf).unwrap_or_default();
                let date = mtime_date(&jf).unwrap_or_default();
                sessions.push(Session {
                    source: "cursor".into(),
                    id: dirname,
                    summary: String::new(),
                    first_prompt: first,
                    created: iso.clone(),
                    modified: iso,
                    date,
                    messages: 0,
                    branch: String::new(),
                    project: project.clone(),
                    file: jf.to_string_lossy().to_string(),
                    is_sidechain: false,
                    also_ide: false,
                });
            }
        }
    }
    sessions
}

#[derive(Deserialize, Serialize)]
struct CodexMeta {
    id: String,
    created: String,
    cwd: String,
    branch: String,
    is_subagent: bool,
}

// Codex rollout lines are {"timestamp", "type", "payload": {...}}; older CLI
// versions wrote the payload fields at the top level without a wrapper.
fn codex_payload(entry: &Value) -> &Value {
    entry.get("payload").unwrap_or(entry)
}

/// The desktop app's paginated history continues a thread in a further file,
/// `rollout-<time>-<thread>_<page>.jsonl`, whose header still carries the
/// thread id but which holds only what came after the page it continues.
/// Returns (thread, page) for such a file name.
fn codex_page(file: &str) -> Option<(String, String)> {
    let name = Path::new(file).file_name()?.to_str()?;
    let stem = name
        .strip_suffix(".zst")
        .unwrap_or(name)
        .strip_suffix(".jsonl")?;
    let (head, page) = stem.rsplit_once('_')?;
    let thread = head.get(head.len().checked_sub(36)?..)?;
    let uuid = |s: &str| s.len() == 36 && s.chars().all(|c| c.is_ascii_hexdigit() || c == '-');
    (uuid(thread) && uuid(page)).then(|| (thread.to_owned(), page.to_owned()))
}

/// Thread names Codex shows in its sidebar, from its state database
/// (`state_<version>.sqlite`, newest version). Empty if it can't be read.
fn codex_titles() -> HashMap<String, String> {
    let newest = glob::glob(&format!("{}/state_*.sqlite", codex_home().display()))
        .into_iter()
        .flatten()
        .flatten()
        .max_by_key(|p| {
            p.file_stem()
                .and_then(|s| s.to_str()?.strip_prefix("state_")?.parse::<u32>().ok())
                .unwrap_or(0)
        });
    let read = |path: &Path| -> rusqlite::Result<HashMap<String, String>> {
        let conn = rusqlite::Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        let mut stmt =
            conn.prepare("SELECT id, title FROM threads WHERE title IS NOT NULL AND title != ''")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        Ok(rows.flatten().collect())
    };
    newest.and_then(|p| read(&p).ok()).unwrap_or_default()
}

/// The conversation a session belongs to as its agent knows it: the thread
/// for a Codex continuation page, the parent session for a Claude subagent,
/// else the session's own id.
pub fn thread_id(session: &Session) -> String {
    if session.source == "claude" && session.is_sidechain {
        let parent = Path::new(&session.file).parent();
        if let Some(parent) = parent.filter(|p| p.ends_with("subagents"))
            && let Some(id) = parent.parent().and_then(Path::file_name)
        {
            return id.to_string_lossy().into_owned();
        }
    }
    match codex_page(&session.file) {
        Some((thread, page)) if session.source == "codex" && page == session.id => thread,
        _ => session.id.clone(),
    }
}

/// Codex compresses finished rollouts to `.jsonl.zst`; reads either form.
fn open_rollout(path: &Path) -> Option<Box<dyn Read>> {
    let file = BufReader::new(fs::File::open(path).ok()?);
    if path.extension().is_some_and(|e| e == "zst") {
        Some(Box::new(
            ruzstd::decoding::StreamingDecoder::new(file).ok()?,
        ))
    } else {
        Some(Box::new(file))
    }
}

fn read_codex_meta(path: &Path) -> Option<CodexMeta> {
    let line = TranscriptLines::new(BufReader::new(open_rollout(path)?)).next()?;
    let entry: Value = serde_json::from_str(line.trim()).ok()?;
    let payload = codex_payload(&entry);
    let id = payload.get("id").and_then(Value::as_str)?.to_string();
    let created = payload
        .get("timestamp")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let cwd = payload
        .get("cwd")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let branch = payload
        .get("git")
        .and_then(|g| g.get("branch"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let is_subagent = payload
        .get("source")
        .and_then(|s| s.get("subagent"))
        .is_some();
    Some(CodexMeta {
        id,
        created,
        cwd,
        branch,
        is_subagent,
    })
}

// Codex injects system wrappers (environment, permissions, goal context,
// aborted-turn markers, subagent notifications) as user-role messages.
fn is_codex_noise(text: &str) -> bool {
    crate::parser::is_contextual_user_fragment(text)
}

fn extract_codex_user_text(content: &Value) -> String {
    match content {
        Value::String(s) => {
            if is_contextual_user_fragment(s) {
                String::new()
            } else {
                s.clone()
            }
        }
        Value::Array(arr) => {
            let mut parts = Vec::new();
            for block in arr {
                let Some(t) = block.get("text").and_then(Value::as_str) else {
                    continue;
                };
                if is_contextual_user_fragment(t) {
                    continue;
                }
                if !t.trim().is_empty() {
                    parts.push(t.to_string());
                }
            }
            parts.join("\n")
        }
        _ => extract_text(content),
    }
}

fn codex_first_prompt(path: &Path) -> String {
    let Some(file) = open_rollout(path) else {
        return String::new();
    };
    for line in TranscriptLines::new(BufReader::new(file)).take(100) {
        let entry: Value = match serde_json::from_str(line.trim()) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let payload = codex_payload(&entry);
        let text = match payload.get("type").and_then(Value::as_str) {
            Some("message") if payload.get("role").and_then(Value::as_str) == Some("user") => {
                let content = payload
                    .get("content")
                    .cloned()
                    .unwrap_or(Value::String(String::new()));
                extract_text(&content)
            }
            // event_msg user_message records carry the literal text the user
            // typed, without Codex's XML wrappers (e.g. <user_action>).
            Some("user_message") => payload
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            _ => continue,
        };
        let trimmed = text.trim();
        if !trimmed.is_empty() && !is_codex_noise(trimmed) && !trimmed.starts_with("<user_action") {
            return trimmed.chars().take(300).collect();
        }
    }
    String::new()
}

pub fn load_codex_sessions() -> Vec<Session> {
    let mut sessions = Vec::new();
    let titles = codex_titles();
    // Archiving a thread only hides it from Codex's sidebar; it is still history.
    let bases = [codex_sessions_dir(), codex_home().join("archived_sessions")];
    let rollouts = bases
        .iter()
        .filter(|base| base.exists())
        .flat_map(|base| {
            ["jsonl", "jsonl.zst"]
                .map(|ext| glob::glob(&format!("{}/**/rollout-*.{ext}", base.display())))
        })
        .flatten()
        .flatten()
        .flatten()
        // A rollout caught mid-compression exists in both forms; the plain
        // one is current.
        .filter(|p| p.extension().is_none_or(|e| e != "zst") || !p.with_extension("").exists());
    for path in rollouts {
        let Some((meta, first)) =
            crate::catalog::read("codex", TRANSCRIPT_KIND, &path, false, || {
                let meta = read_codex_meta(&path)?;
                let first = if meta.is_subagent {
                    String::new()
                } else {
                    codex_first_prompt(&path)
                };
                Some((meta, first))
            })
        else {
            continue;
        };
        if meta.is_subagent {
            continue;
        }
        let modified = mtime_iso(&path).unwrap_or_default();
        let date = Some(iso_date(&meta.created))
            .filter(|d| !d.is_empty())
            .unwrap_or_else(|| mtime_date(&path).unwrap_or_default());
        // The thread's name, which every page of it shares.
        let summary = titles.get(&meta.id).cloned().unwrap_or_default();
        // A continuation page gets its own id, so each file opens on its own.
        let id = match codex_page(&path.to_string_lossy()) {
            Some((thread, page)) if thread == meta.id => page,
            _ => meta.id,
        };
        sessions.push(Session {
            source: "codex".into(),
            id,
            summary,
            first_prompt: first,
            created: meta.created,
            modified,
            date,
            messages: 0,
            branch: meta.branch,
            project: meta.cwd,
            file: path.to_string_lossy().to_string(),
            is_sidechain: false,
            also_ide: false,
        });
    }
    sessions
}

pub fn load_all_sessions() -> Vec<Session> {
    load_sessions(None)
}

/// `cursor-agent` is an alias for the existing Agent transcript source `cursor`.
pub fn normalize_source_filter(source: Option<&str>) -> Option<String> {
    match source {
        None => None,
        Some("cursor-agent") => Some("cursor".into()),
        Some(s) => Some(s.to_string()),
    }
}

pub fn load_sessions(source: Option<&str>) -> Vec<Session> {
    let src = normalize_source_filter(source);
    let sources: Vec<&str> = match src.as_deref() {
        Some("cursor" | "cursor-ide") => vec!["cursor", "cursor-ide", "grok-desktop"],
        Some(s) => vec![s],
        None => <Source as clap::ValueEnum>::value_variants()
            .iter()
            .map(|s| s.as_str())
            .collect(),
    };
    let sessions = crate::catalog::with_catalog(&sources, || load_selected_sources(src.as_deref()));
    record_short_ids(&sessions);
    sessions
}

/// Ids whose displayed prefix needs more than eight characters to be
/// unambiguous, with the length it needs. Codex ids are time-ordered
/// (UUIDv7), so sessions started within about a minute share their first
/// eight characters.
static LONG_SHORT_IDS: std::sync::RwLock<Option<HashMap<String, usize>>> =
    std::sync::RwLock::new(None);

fn record_short_ids(sessions: &[Session]) {
    let mut ids: Vec<&str> = sessions.iter().map(|s| s.id.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    let common = |a: &str, b: &str| a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count();
    let mut long = HashMap::new();
    for (i, id) in ids.iter().enumerate() {
        let before = i.checked_sub(1).map_or(0, |j| common(ids[j], id));
        let after = ids.get(i + 1).map_or(0, |next| common(id, next));
        let need = (before.max(after) + 1).min(id.len());
        if need > 8 {
            long.insert((*id).to_owned(), need);
        }
    }
    if let Ok(mut table) = LONG_SHORT_IDS.write() {
        *table = Some(long);
    }
}

/// The id as shown in listings: its first eight characters, or more when
/// another loaded session shares them.
pub fn short_id(id: &str) -> &str {
    let len = LONG_SHORT_IDS
        .read()
        .ok()
        .and_then(|t| t.as_ref()?.get(id).copied())
        .unwrap_or(8);
    id.get(..len).unwrap_or(id)
}

fn load_selected_sources(source: Option<&str>) -> Vec<Session> {
    let src = normalize_source_filter(source);
    let load_all = src.is_none();
    let mut all = Vec::new();
    if load_all || src.as_deref() == Some("claude") {
        all.extend(load_claude_sessions());
    }
    let load_agent = load_all || src.as_deref() == Some("cursor");
    let load_ide = load_all || src.as_deref() == Some("cursor-ide");
    if load_agent || load_ide {
        let mut agents = load_cursor_sessions();
        let (ide, unlisted_children) =
            crate::cursor_ide::load_cursor_ide_sessions_and_unlisted_children();
        // An IDE read that failed partway lists nothing, but the subagents
        // it had reached still mark their Agent transcripts as children.
        for row in &mut agents {
            row.is_sidechain |= unlisted_children
                .iter()
                .any(|id| id.eq_ignore_ascii_case(&row.id));
        }
        if load_agent && load_ide {
            all.extend(merge_cursor_sessions(agents, ide));
        } else {
            // Either representation can be the only one marking a child.
            // Preserve source-specific rows and only borrow the child flags.
            let (mut selected, other) = if load_agent {
                (agents, ide)
            } else {
                (ide, agents)
            };
            let children: HashSet<_> = other
                .into_iter()
                .filter(|s| s.is_sidechain)
                .map(|s| s.id.to_ascii_lowercase())
                .collect();
            for row in &mut selected {
                row.is_sidechain |= children.contains(&row.id.to_ascii_lowercase());
            }
            // IDE-only listings need messages in SQLite. A matching Agent
            // transcript remains available through merged discovery and search.
            if load_ide {
                selected.retain(|row| row.messages > 0);
            }
            all.extend(selected);
        }
    }
    if load_all || src.as_deref() == Some("codex") {
        all.extend(load_codex_sessions());
    }
    let load_desktop = load_all || src.as_deref() == Some("grok-desktop");
    if load_desktop || load_agent || load_ide {
        let mut desktop = crate::agent_host::native_sessions((!load_desktop).then_some(&all));
        if !desktop.is_empty() && (load_agent || load_ide) {
            reconcile_grok_mirrors(&mut all, &mut desktop);
        }
        if load_desktop {
            all.extend(desktop);
        }
    }
    all
}

/// Grok Build also writes Cursor transcripts with the same session ID.
/// Reconcile before filtering children or indexing, including Cursor-only
/// listings so a hidden desktop child cannot reappear through its mirror.
fn reconcile_grok_mirrors(sessions: &mut Vec<Session>, desktop: &mut Vec<Session>) {
    let mut native: HashMap<_, _> = desktop
        .iter_mut()
        .map(|s| (s.id.to_ascii_lowercase(), s))
        .collect();
    let mut fallback = HashSet::new();
    sessions.retain_mut(|row| {
        if !row.is_cursor() {
            return true;
        }
        let Some(chat) = native.get_mut(&row.id.to_ascii_lowercase()) else {
            return true;
        };
        chat.is_sidechain |= row.is_sidechain;
        // Native prompts include tool output and turn times. If the database
        // is empty or unreadable, keep the transcript we can still open.
        if chat.messages == 0 && !row.is_cursor_store_only() {
            row.is_sidechain |= chat.is_sidechain;
            fallback.insert(chat.id.clone());
            return true;
        }
        false
    });
    desktop.retain(|chat| !fallback.contains(&chat.id));
}

/// Overlay IDE sidebar titles/paths onto every Agent copy of that id.
/// Keep an IDE-only row only when it has bubbles and no Agent transcript.
/// Matching pairs are one Agent row (`also_ide`) so search does not duplicate.
pub fn merge_cursor_sessions(agents: Vec<Session>, ide: Vec<Session>) -> Vec<Session> {
    let mut agents = agents;
    let mut ide = ide;
    // A readable IDE transcript takes precedence over CLI metadata alone,
    // but the store still knows the workspace, title, and creation time the
    // IDE header may lack.
    agents.retain(|s| {
        if !s.is_cursor_store_only() {
            return true;
        }
        let Some(readable) = ide
            .iter_mut()
            .find(|i| i.id.eq_ignore_ascii_case(&s.id) && i.messages > 0)
        else {
            return true;
        };
        // The store's cwd is where the chat ran; the IDE row carries the
        // window root, which resume would otherwise flag as a fallback.
        readable.is_sidechain |= s.is_sidechain;
        if Path::new(&s.project).is_absolute() || readable.project.is_empty() {
            readable.project = s.project.clone();
        }
        if readable.summary.is_empty() {
            readable.summary = s.summary.clone();
        }
        if readable.created.is_empty() {
            readable.created = s.created.clone();
        }
        false
    });
    let mut agent_indexes: HashMap<String, Vec<usize>> = HashMap::new();
    for (index, session) in agents.iter().enumerate() {
        agent_indexes
            .entry(session.id.to_ascii_lowercase())
            .or_default()
            .push(index);
    }
    let mut ide_only = Vec::new();
    for ide_session in ide {
        let key = ide_session.id.to_ascii_lowercase();
        if let Some(indexes) = agent_indexes.get(&key) {
            for &index in indexes {
                agents[index].is_sidechain |= ide_session.is_sidechain;
                // A CLI store proves a CLI chat; an IDE header alone (no
                // bubbles, or the transcript is gone) must not turn it into
                // a sidebar chat that resume refuses.
                if agents[index].is_cursor_store_only() {
                    continue;
                }
                agents[index].also_ide = true;
                if !ide_session.summary.is_empty() {
                    agents[index].summary = ide_session.summary.clone();
                }
                // The CLI store already pinned an absolute workspace when it
                // exists; resume prefers that copy, so keep it.
                if !ide_session.project.is_empty()
                    && !Path::new(&agents[index].project).is_absolute()
                {
                    agents[index].project = ide_session.project.clone();
                }
                // Only a composer with messages carries real activity: a
                // header the sidebar merely touched must not move the
                // transcript's dates or override the CLI store's creation time.
                // Creation is the earliest known time; the CLI store's
                // createdAtMs, set moments earlier, is never pushed later.
                if ide_session.messages > 0
                    && !ide_session.created.is_empty()
                    && (agents[index].created.is_empty()
                        || parse_any_timestamp(&ide_session.created)
                            < parse_any_timestamp(&agents[index].created))
                {
                    agents[index].created = ide_session.created.clone();
                }
                // The transcript's own mtime is its activity time; a
                // composer's lastUpdatedAt also moves when the sidebar merely
                // reopens or renames the chat, so it never overrides it.
                agents[index].messages = agents[index].messages.max(ide_session.messages);
            }
        } else if ide_session.messages > 0 {
            ide_only.push(ide_session);
        }
    }
    agents.extend(ide_only);
    agents
}

/// The state a Claude JSONL parse carries from one record to the next, so a
/// parse can stop at a byte offset and a later one continue from it.
struct ClaudeParser {
    indexing: bool,
    extract_meta: bool,
    messages: Vec<Message>,
    meta: SessionMeta,
    skip_next_assistant: bool,
    // One API response is stored as one JSONL record per content block, each
    // repeating the same message id and usage — count usage once per id.
    counted_usage_ids: HashSet<String>,
    user_texts: Vec<String>,
    // Tool calls that ran chat-history, by tool_use id: their results repeat
    // other sessions and are marked so search skips them.
    history_calls: HashSet<String>,
}

impl ClaudeParser {
    fn new(extract_meta: bool) -> Self {
        Self {
            extract_meta,
            indexing: false,
            messages: Vec::new(),
            meta: SessionMeta::default(),
            skip_next_assistant: false,
            counted_usage_ids: HashSet::new(),
            user_texts: Vec::new(),
            history_calls: HashSet::new(),
        }
    }

    /// Consume one record. Returns whether the line held JSON at all (a torn
    /// final line does not, and must be read again once it is complete).
    fn feed(&mut self, line: &str) -> bool {
        let trimmed = line.trim().to_string();
        if trimmed.is_empty() {
            return true;
        }
        let entry: Value = match serde_json::from_str(&trimmed) {
            Ok(v) => v,
            Err(_) => return false,
        };
        let etype = entry.get("type").and_then(Value::as_str).unwrap_or("");

        if etype == "summary" && self.extract_meta && self.meta.summary.is_none() {
            self.meta.summary = entry
                .get("summary")
                .and_then(Value::as_str)
                .map(String::from);
            return true;
        }
        if etype == "ai-title" && self.extract_meta {
            if let Some(title) = entry.get("aiTitle").and_then(Value::as_str) {
                let title = title.trim();
                if !title.is_empty() {
                    self.meta.summary = Some(title.to_string());
                }
            }
            return true;
        }
        if (etype == "custom-title" || etype == "custom_title") && self.extract_meta {
            let title = entry
                .get("customTitle")
                .or_else(|| entry.get("custom_title"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            self.meta.custom_title = if title.is_empty() { None } else { Some(title) };
            return true;
        }

        if etype != "user" && etype != "assistant" {
            return true;
        }

        let msg_obj = entry
            .get("message")
            .cloned()
            .unwrap_or(Value::Object(Default::default()));
        let mut content_raw = msg_obj
            .get("content")
            .cloned()
            .unwrap_or(Value::String(String::new()));
        if etype == "assistant" {
            for block in content_raw.as_array().into_iter().flatten() {
                if block.get("type").and_then(Value::as_str) == Some("tool_use")
                    && let Some(command) = block.pointer("/input/command").and_then(Value::as_str)
                    && crate::parser::is_history_command(command)
                    && let Some(id) = block.get("id").and_then(Value::as_str)
                {
                    self.history_calls.insert(id.to_owned());
                }
            }
        }
        // Tool results arrive as user records but are not the person's words:
        // they become a `tool` message, and any text beside them stays `user`.
        if etype == "user"
            && let Value::Array(blocks) = &content_raw
            && blocks
                .iter()
                .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
        {
            let (mut results, rest): (Vec<Value>, Vec<Value>) = blocks
                .iter()
                .cloned()
                .partition(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"));
            // Keep one ordinal per record. Only the index projection drops
            // echoes, and only when another result shares this record.
            let history = |b: &Value| {
                b.get("tool_use_id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| self.history_calls.contains(id))
            };
            if self.indexing && results.iter().any(|b| !history(b)) {
                results.retain(|b| !history(b));
            }
            let text = results
                .iter()
                .map(|b| crate::parser::tool_output_text(b.get("content").unwrap_or(&Value::Null)))
                .filter(|t| !t.trim().is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            // One message per record, even without text (an image), so
            // positions match earlier versions and `view -n`.
            let history_output = results.iter().any(history);
            let ctx = crate::parser::extract_context(&Value::Array(results));
            let mut message = claude_message(&entry, "tool", text, ctx);
            message.history_output = history_output;
            self.messages.push(message);
            if rest.is_empty() {
                return true;
            }
            content_raw = Value::Array(rest);
        }
        let mut text = extract_text(&content_raw);
        let is_meta = etype == "user" && entry.get("isMeta").and_then(Value::as_bool) == Some(true);

        if etype == "user" {
            if let Some(command) = slash_command_text(&text) {
                text = command;
            } else if is_meta {
                return true;
            }
            self.user_texts.push(text.clone());
            if is_warmup_message(&text) {
                self.skip_next_assistant = true;
                return true;
            }
            if is_clear_metadata(&text) {
                return true;
            }
        }

        if etype == "assistant" {
            if self.extract_meta
                && self.meta.model.is_none()
                && let Some(m) = msg_obj.get("model").and_then(Value::as_str)
            {
                self.meta.model = Some(m.to_string());
            }
            let msg_id = msg_obj.get("id").and_then(Value::as_str).unwrap_or("");
            if self.extract_meta
                && let Some(usage) = msg_obj.get("usage")
                && (msg_id.is_empty() || self.counted_usage_ids.insert(msg_id.to_string()))
            {
                let tok = usage
                    .get("input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    + usage
                        .get("output_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0)
                    + usage
                        .get("cache_creation_input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0)
                    + usage
                        .get("cache_read_input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                self.meta.total_tokens += tok;
            }
            if self.skip_next_assistant {
                self.skip_next_assistant = false;
                return true;
            }
        }

        let ctx = crate::parser::extract_context(&content_raw);
        let role = msg_obj
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or(etype)
            .to_string();
        self.messages.push(claude_message(&entry, &role, text, ctx));
        true
    }

    fn finish(self) -> (Vec<Message>, Option<SessionMeta>) {
        if self.extract_meta {
            if crate::parser::is_clear_only_conversation(&self.user_texts) {
                return (Vec::new(), Some(self.meta));
            }
            return (self.messages, Some(self.meta));
        }
        (self.messages, None)
    }
}

pub fn parse_claude_jsonl(
    filepath: &str,
    extract_meta: bool,
) -> (Vec<Message>, Option<SessionMeta>) {
    try_parse_claude_jsonl(filepath, extract_meta)
        .unwrap_or_else(|| (Vec::new(), extract_meta.then(SessionMeta::default)))
}

/// [`parse_claude_jsonl`], or `None` when the transcript could not be read
/// to its end.
fn try_parse_claude_jsonl(
    filepath: &str,
    extract_meta: bool,
) -> Option<(Vec<Message>, Option<SessionMeta>)> {
    let mut lines = transcript_lines(Path::new(filepath))?;
    let mut parser = ClaudeParser::new(extract_meta);
    for line in lines.by_ref() {
        parser.feed(&line);
    }
    lines.error.is_none().then(|| parser.finish())
}

/// Where a Claude transcript parse stopped, and what it carried: enough to
/// continue from `offset` and produce exactly the messages a parse from the
/// start would have produced for the bytes after it. `head` fingerprints the
/// first bytes of the file and `pre` the bytes just before `offset`; a
/// transcript that was rewritten rather than appended to fails one of them.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct ClaudeTail {
    pub offset: u64,
    pub head: String,
    pub pre: String,
    /// Messages produced so far: the ordinal base for the next ones.
    pub messages: usize,
    pub skip_next_assistant: bool,
    pub history_calls: Vec<String>,
}

impl ClaudeTail {
    /// The saved head hash covers the entire file for small, complete logs.
    /// A change to ctime alone can then be verified without re-indexing.
    pub(crate) fn covers_unchanged_file(&self, path: &Path) -> bool {
        self.offset <= TAIL_HEAD_BYTES
            && fs::File::open(path).is_ok_and(|mut file| {
                file.metadata().is_ok_and(|m| m.len() == self.offset)
                    && read_span(&mut file, 0, self.offset)
                        .is_ok_and(|bytes| tail_hash(&bytes) == self.head)
            })
    }
}

const TAIL_HEAD_BYTES: u64 = 1024;
const TAIL_PRE_BYTES: u64 = 512;

fn tail_hash(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex()[..16].to_string()
}

fn read_span(file: &mut fs::File, start: u64, len: u64) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut buf = vec![0u8; len as usize];
    file.seek(SeekFrom::Start(start))?;
    file.read_exact(&mut buf)?;
    Ok(buf)
}

/// Parse a Claude transcript for indexing (no metadata), from the start or,
/// with `resume`, from where an earlier parse stopped. Returns the messages
/// produced by this call and where it stopped. `None` when the file cannot be
/// read, or when `resume` no longer describes it (the caller then parses from
/// the start). Only complete lines are consumed; a final line without a
/// newline is taken only if it already holds valid JSON, otherwise it is left
/// for the next parse.
pub fn parse_claude_jsonl_from(
    filepath: &str,
    resume: Option<&ClaudeTail>,
) -> Option<(Vec<Message>, ClaudeTail)> {
    use std::io::{BufRead, Seek, SeekFrom};
    let mut file = fs::File::open(filepath).ok()?;
    let len = file.metadata().ok()?.len();
    // The head covers the first bytes up to the offset, so that a stamp taken
    // on a short transcript still describes the same bytes once it has grown.
    let head_of = |file: &mut fs::File, offset: u64| -> Option<String> {
        Some(tail_hash(
            &read_span(file, 0, offset.min(TAIL_HEAD_BYTES)).ok()?,
        ))
    };
    let mut parser = ClaudeParser::new(false);
    parser.indexing = true;
    let mut offset = 0u64;
    let mut messages_before = 0usize;
    if let Some(resume) = resume {
        let pre_len = resume.offset.min(TAIL_PRE_BYTES);
        if resume.offset > len
            || resume.head != head_of(&mut file, resume.offset)?
            || tail_hash(&read_span(&mut file, resume.offset - pre_len, pre_len).ok()?)
                != resume.pre
        {
            return None;
        }
        offset = resume.offset;
        messages_before = resume.messages;
        parser.skip_next_assistant = resume.skip_next_assistant;
        parser.history_calls = resume.history_calls.iter().cloned().collect();
    }
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut reader = BufReader::new(&mut file);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf).ok()?;
        if n == 0 {
            break;
        }
        let terminated = buf.ends_with(b"\n");
        let parsed = match std::str::from_utf8(&buf) {
            Ok(line) => parser.feed(line),
            // Mirrors `lines()`: a complete record that does not decode is
            // skipped. An unterminated one may be cut inside a multibyte
            // character, so it waits like any torn line.
            Err(_) => terminated,
        };
        if terminated || parsed {
            offset += n as u64;
        } else {
            break;
        }
    }
    let pre_len = offset.min(TAIL_PRE_BYTES);
    let pre = tail_hash(&read_span(&mut file, offset - pre_len, pre_len).ok()?);
    let head = head_of(&mut file, offset)?;
    let history_calls = parser.history_calls.iter().cloned().collect();
    let skip_next_assistant = parser.skip_next_assistant;
    let (messages, _) = parser.finish();
    let tail = ClaudeTail {
        offset,
        head,
        pre,
        messages: messages_before + messages.len(),
        skip_next_assistant,
        history_calls,
    };
    Some((messages, tail))
}

fn claude_message(
    entry: &Value,
    role: &str,
    text: String,
    ctx: crate::parser::MessageContext,
) -> Message {
    let field = |key: &str| {
        entry
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    Message {
        uuid: field("uuid"),
        timestamp: field("timestamp"),
        role: role.to_owned(),
        content: text,
        session_id: field("sessionId"),
        project_path: field("cwd"),
        tool_uses: ctx.tools,
        files_referenced: ctx.files,
        error_patterns: ctx.errors,
        relevance_score: 0.0,
        final_score: 0.0,
        history_output: false,
    }
}

// Commentary-phase assistant messages are dropped only for turns that reach a
// final_answer; interrupted turns have no other assistant text, so their
// commentary is kept. A turn ends at the next user record (real or injected).
fn codex_commentary_to_skip(entries: &[Value]) -> HashSet<usize> {
    let mut skip = HashSet::new();
    let mut open_commentary: Vec<usize> = Vec::new();
    for (i, entry) in entries.iter().enumerate() {
        let payload = codex_payload(entry);
        if payload.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        match payload.get("role").and_then(Value::as_str) {
            Some("user") => open_commentary.clear(),
            Some("assistant") => match payload.get("phase").and_then(Value::as_str) {
                Some("commentary") => open_commentary.push(i),
                Some("final_answer") => skip.extend(open_commentary.drain(..)),
                _ => {}
            },
            _ => {}
        }
    }
    skip
}

/// What a Codex tool call did, recorded as the Claude parser records a tool
/// use: the tools it ran, a `[Tool: name] detail` line per action, and the
/// files it patched. Current Codex runs tools from JavaScript `exec` cells
/// (`tools.exec_command({cmd:"…"})`, `tools.apply_patch("*** Begin Patch…")`);
/// older versions sent `shell` / `exec_command` / `apply_patch` calls.
#[derive(Default)]
struct CodexToolUse {
    tools: Vec<String>,
    lines: Vec<String>,
    files: Vec<String>,
}

impl CodexToolUse {
    fn add(&mut self, mut other: CodexToolUse) {
        self.tools.append(&mut other.tools);
        self.lines.append(&mut other.lines);
        self.files.append(&mut other.files);
    }

    /// Append to an assistant message, as Claude's tool_use blocks are.
    fn attach(self, message: &mut Message) {
        message.tool_uses.extend(self.tools);
        for line in self.lines {
            message.content.push('\n');
            message.content.push_str(&line);
        }
        message.files_referenced.extend(self.files);
    }
}

fn codex_tool_use(name: &str, call: &str) -> CodexToolUse {
    use std::sync::LazyLock;
    static INNER: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"tools\.([A-Za-z_][A-Za-z0-9_]*)\(").unwrap());
    static CMD: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r#"\bcmd\s*:\s*(?:"((?:[^"\\]|\\.)*)"|'((?:[^'\\]|\\.)*)'|`([^`]*)`)"#)
            .unwrap()
    });
    // A patch's file headers, on their own lines or after an escaped `\n`
    // inside a JavaScript string.
    static PATCHED: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r#"\*\*\* (?:Add File|Update File|Delete File|Move to): ([^\n\\"]+)"#)
            .unwrap()
    });
    let clip = |s: &str| s.trim().chars().take(200).collect::<String>();
    let mut out = CodexToolUse::default();
    let mut commands = Vec::new();
    if name == "exec" {
        for m in INNER.captures_iter(call) {
            if !out.tools.contains(&m[1].to_owned()) {
                out.tools.push(m[1].to_owned());
            }
        }
        if out.tools.is_empty() {
            out.tools.push(name.to_owned());
        }
        for m in CMD.captures_iter(call) {
            let raw = m
                .get(1)
                .or(m.get(2))
                .or(m.get(3))
                .map_or("", |g| g.as_str());
            commands.push(
                raw.replace("\\\"", "\"")
                    .replace("\\n", " ")
                    .replace("\\\\", "\\"),
            );
        }
    } else {
        out.tools.push(name.to_owned());
        if let Ok(Value::Object(args)) = serde_json::from_str::<Value>(call) {
            for key in ["cmd", "command"] {
                match args.get(key) {
                    Some(Value::String(c)) => commands.push(c.clone()),
                    Some(Value::Array(parts)) => commands.push(
                        parts
                            .iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(" "),
                    ),
                    _ => {}
                }
            }
            for key in ["title", "path", "file_path", "query"] {
                if let Some(Value::String(v)) = args.get(key) {
                    out.lines.push(format!("[Tool: {name}] {}", clip(v)));
                }
            }
        }
    }
    let command_tool = if name == "exec" { "exec_command" } else { name };
    for c in commands {
        out.lines
            .push(format!("[Tool: {command_tool}] {}", clip(&c)));
    }
    for m in PATCHED.captures_iter(call) {
        let file = m[1].trim().to_owned();
        if !out.files.contains(&file) {
            out.files.push(file);
        }
    }
    if !out.files.is_empty() {
        out.lines
            .push(format!("[Tool: apply_patch] {}", out.files.join(" ")));
    }
    if out.lines.is_empty() {
        out.lines.push(format!("[Tool: {}]", out.tools.join(", ")));
    }
    out
}

pub fn parse_codex_jsonl(filepath: &str) -> Vec<Message> {
    try_parse_codex_jsonl(filepath).unwrap_or_default()
}

/// [`parse_codex_jsonl`], or `None` when the rollout could not be read.
fn try_parse_codex_jsonl(filepath: &str) -> Option<Vec<Message>> {
    // Whole-file read + lossy decode: an unreadable path fails once up front,
    // and an invalid UTF-8 line only corrupts itself instead of truncating the
    // rest of the transcript.
    let mut bytes = Vec::new();
    open_rollout(Path::new(filepath))?
        .read_to_end(&mut bytes)
        .ok()?;
    let entries: Vec<Value> = String::from_utf8_lossy(&bytes)
        .lines()
        .filter_map(|l| serde_json::from_str(l.trim()).ok())
        .collect();
    let skip_commentary = codex_commentary_to_skip(&entries);

    let mut messages: Vec<Message> = Vec::new();
    let mut session_id = String::new();
    let mut project_path = String::new();
    // Tool calls made before the assistant says anything; attached to the
    // next assistant message so they aren't lost.
    let mut pending_tools = CodexToolUse::default();
    // Set while a skipped commentary message is the turn's latest assistant
    // output: tool calls must wait for the turn's final answer instead of
    // attaching to the previous turn's message.
    let mut route_tools_forward = false;
    // Calls that ran chat-history, by call_id; see `Message::history_output`.
    let mut history_calls: HashSet<String> = HashSet::new();

    for (i, entry) in entries.iter().enumerate() {
        // session_meta carries id/cwd; legacy files put them flat on line 1.
        let etype = entry.get("type").and_then(Value::as_str);
        if etype == Some("session_meta") || (etype.is_none() && entry.get("id").is_some()) {
            let p = codex_payload(entry);
            session_id = p
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            project_path = p
                .get("cwd")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            continue;
        }
        let timestamp = entry
            .get("timestamp")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let payload = codex_payload(entry);
        match payload.get("type").and_then(Value::as_str) {
            Some("message") => {
                let role = payload.get("role").and_then(Value::as_str).unwrap_or("");
                if role != "user" && role != "assistant" {
                    continue;
                }
                if skip_commentary.contains(&i) {
                    route_tools_forward = true;
                    continue;
                }
                let content_raw = payload
                    .get("content")
                    .cloned()
                    .unwrap_or(Value::String(String::new()));
                let text = if role == "user" {
                    extract_codex_user_text(&content_raw)
                } else {
                    extract_text(&content_raw)
                };
                if text.trim().is_empty() || (role == "user" && is_codex_noise(&text)) {
                    continue;
                }
                let ctx = crate::parser::extract_context(&content_raw);
                let mut message = Message {
                    uuid: String::new(),
                    timestamp,
                    role: role.to_string(),
                    content: text,
                    session_id: session_id.clone(),
                    project_path: project_path.clone(),
                    tool_uses: ctx.tools,
                    files_referenced: ctx.files,
                    error_patterns: ctx.errors,
                    relevance_score: 0.0,
                    final_score: 0.0,
                    history_output: false,
                };
                if role == "assistant" {
                    std::mem::take(&mut pending_tools).attach(&mut message);
                    route_tools_forward = false;
                }
                messages.push(message);
            }
            // Tool calls are separate records in Codex rollouts; attach the
            // tool name to the assistant message that initiated it, or hold
            // it for the next assistant message if none exists yet.
            Some(kind @ ("function_call" | "custom_tool_call")) => {
                let call = payload
                    .get(if kind == "function_call" {
                        "arguments"
                    } else {
                        "input"
                    })
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if crate::parser::is_history_command(call)
                    && let Some(id) = payload.get("call_id").and_then(Value::as_str)
                {
                    history_calls.insert(id.to_owned());
                }
                if let Some(name) = payload.get("name").and_then(Value::as_str) {
                    let used = codex_tool_use(name, call);
                    match messages.iter_mut().rev().find(|m| m.role != "tool") {
                        Some(last) if last.role == "assistant" && !route_tools_forward => {
                            used.attach(last);
                        }
                        _ => pending_tools.add(used),
                    }
                }
            }
            Some("function_call_output" | "custom_tool_call_output") => {
                let text =
                    crate::parser::tool_output_text(payload.get("output").unwrap_or(&Value::Null));
                if text.trim().is_empty() {
                    continue;
                }
                let errors = crate::parser::error_lines(&text);
                messages.push(Message {
                    uuid: String::new(),
                    timestamp,
                    role: "tool".to_owned(),
                    content: text,
                    session_id: session_id.clone(),
                    project_path: project_path.clone(),
                    tool_uses: Vec::new(),
                    files_referenced: Vec::new(),
                    error_patterns: errors,
                    relevance_score: 0.0,
                    final_score: 0.0,
                    history_output: payload
                        .get("call_id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| history_calls.contains(id)),
                });
            }
            _ => {}
        }
    }
    Some(messages)
}

pub fn parse_cursor_jsonl(filepath: &str) -> Vec<Message> {
    try_parse_cursor_jsonl(filepath).unwrap_or_default()
}

/// [`parse_cursor_jsonl`], or `None` when the transcript could not be read to
/// its end.
fn try_parse_cursor_jsonl(filepath: &str) -> Option<Vec<Message>> {
    let mut lines = transcript_lines(Path::new(filepath))?;
    let mut messages = Vec::new();
    for line in lines.by_ref() {
        let trimmed = line.trim().to_string();
        if trimmed.is_empty() {
            continue;
        }
        let entry: Value = match serde_json::from_str(&trimmed) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let role = entry
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let msg_obj = entry
            .get("message")
            .cloned()
            .unwrap_or(Value::Object(Default::default()));
        let content_raw = msg_obj
            .get("content")
            .cloned()
            .unwrap_or(Value::String(String::new()));
        let text = if role == "user" {
            indexable_user_text(&extract_text(&content_raw))
        } else {
            extract_text(&content_raw)
        };
        let ctx = crate::parser::extract_context(&content_raw);
        if !role.is_empty() && !text.trim().is_empty() {
            messages.push(Message {
                uuid: ["/uuid", "/bubbleId", "/id", "/message/id"]
                    .iter()
                    .filter_map(|p| entry.pointer(p).and_then(Value::as_str))
                    .find(|s| !s.is_empty())
                    .unwrap_or("")
                    .to_owned(),
                timestamp: cursor_entry_timestamp(&entry),
                role,
                content: text,
                session_id: String::new(),
                project_path: String::new(),
                tool_uses: ctx.tools,
                files_referenced: ctx.files,
                error_patterns: ctx.errors,
                relevance_score: 0.0,
                final_score: 0.0,
                history_output: false,
            });
        }
    }
    lines.error.is_none().then_some(messages)
}

pub fn parse_cursor_txt(filepath: &str) -> Vec<Message> {
    try_parse_cursor_txt(filepath).unwrap_or_default()
}

/// [`parse_cursor_txt`], or `None` when the transcript could not be read.
fn try_parse_cursor_txt(filepath: &str) -> Option<Vec<Message>> {
    // Lossy: a stray invalid byte must not make the whole transcript unreadable.
    let content = String::from_utf8_lossy(&fs::read(filepath).ok()?).into_owned();
    let mut messages = Vec::new();
    let mut current_role: Option<String> = None;
    let mut current_lines = Vec::new();

    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("user:") {
            if let Some(role) = current_role.take() {
                let text = current_lines.join("\n").trim().to_string();
                if !text.is_empty() {
                    messages.push(Message {
                        uuid: String::new(),
                        timestamp: String::new(),
                        role,
                        content: text,
                        session_id: String::new(),
                        project_path: String::new(),
                        tool_uses: Vec::new(),
                        files_referenced: Vec::new(),
                        error_patterns: Vec::new(),
                        relevance_score: 0.0,
                        final_score: 0.0,
                        history_output: false,
                    });
                }
            }
            current_role = Some("user".into());
            current_lines = vec![rest.trim().to_string()];
        } else if let Some(rest) = line.strip_prefix("assistant:") {
            if let Some(role) = current_role.take() {
                let text = current_lines.join("\n").trim().to_string();
                if !text.is_empty() {
                    messages.push(Message {
                        uuid: String::new(),
                        timestamp: String::new(),
                        role,
                        content: text,
                        session_id: String::new(),
                        project_path: String::new(),
                        tool_uses: Vec::new(),
                        files_referenced: Vec::new(),
                        error_patterns: Vec::new(),
                        relevance_score: 0.0,
                        final_score: 0.0,
                        history_output: false,
                    });
                }
            }
            current_role = Some("assistant".into());
            current_lines = vec![rest.trim().to_string()];
        } else {
            current_lines.push(line.to_string());
        }
    }
    if let Some(role) = current_role {
        let text = current_lines.join("\n").trim().to_string();
        if !text.is_empty() {
            messages.push(Message {
                uuid: String::new(),
                timestamp: String::new(),
                role,
                content: text,
                session_id: String::new(),
                project_path: String::new(),
                tool_uses: Vec::new(),
                files_referenced: Vec::new(),
                error_patterns: Vec::new(),
                relevance_score: 0.0,
                final_score: 0.0,
                history_output: false,
            });
        }
    }
    Some(messages)
}

pub fn parse_session(session: &Session, extract_meta: bool) -> (Vec<Message>, Option<SessionMeta>) {
    parse_session_inner(session, extract_meta, false)
}

/// Like `parse_session`, but also recovers missing Cursor message timestamps
/// from the IDE database. Used where message times matter (inspect durations,
/// deep-search recency and `--timeframe`); costs one IDE read per session.
pub fn parse_session_recovering_timestamps(
    session: &Session,
    extract_meta: bool,
) -> (Vec<Message>, Option<SessionMeta>) {
    parse_session_inner(session, extract_meta, true)
}

fn parse_session_inner(
    session: &Session,
    extract_meta: bool,
    recover_timestamps: bool,
) -> (Vec<Message>, Option<SessionMeta>) {
    if session.source == "claude" {
        return parse_claude_jsonl(&session.file, extract_meta);
    }
    let messages = read_session_messages(session, recover_timestamps).unwrap_or_default();
    let meta = extract_meta.then(|| {
        if session.source == "codex" {
            return SessionMeta::default();
        }
        SessionMeta {
            summary: (!session.summary.is_empty()).then(|| session.summary.clone()),
            custom_title: None,
            model: if session.source == "cursor" {
                crate::cursor_hooks::registered_model(session)
            } else {
                None
            },
            total_tokens: 0,
        }
    });
    (messages, meta)
}

/// A session's messages, as [`parse_session`] (or, with `recover_timestamps`,
/// [`parse_session_recovering_timestamps`]) returns them, or `None` when its
/// transcript or database could not be read. Unlike those, this tells a read
/// failure apart from a transcript that holds no messages.
pub fn read_session_messages(session: &Session, recover_timestamps: bool) -> Option<Vec<Message>> {
    match Source::stored(&session.source)? {
        Source::Claude => try_parse_claude_jsonl(&session.file, false).map(|(m, _)| m),
        Source::Codex => try_parse_codex_jsonl(&session.file),
        Source::CursorIde => crate::cursor_ide::try_parse_cursor_ide(session),
        Source::Cursor => {
            let mut messages = if session.is_cursor_store_only() {
                Vec::new()
            } else if session.file.ends_with(".txt") {
                try_parse_cursor_txt(&session.file)?
            } else {
                try_parse_cursor_jsonl(&session.file)?
            };
            if recover_timestamps {
                crate::cursor_ide::enrich_transcript_timestamps(session, &mut messages);
            }
            Some(messages)
        }
        Source::GrokDesktop => crate::agent_host::read_messages(session),
    }
}

/// The sessions this process runs inside, as the agent running it reports
/// them to the commands it runs: Claude Code exports `CLAUDE_CODE_SESSION_ID`,
/// Codex `CODEX_THREAD_ID` and Cursor's agent `CURSOR_CONVERSATION_ID`.
/// Pairs of (provider, id); match rows with [`Source::calling_provider`].
pub fn calling_sessions() -> Vec<(&'static str, String)> {
    [
        ("claude", "CLAUDE_CODE_SESSION_ID"),
        ("codex", "CODEX_THREAD_ID"),
        ("cursor", "CURSOR_CONVERSATION_ID"),
    ]
    .into_iter()
    .filter_map(|(source, var)| {
        let id = std::env::var(var).ok()?;
        let id = id.trim();
        (!id.is_empty()).then(|| (source, id.to_owned()))
    })
    .collect()
}

pub fn filter_sessions(
    sessions: &[Session],
    from_date: Option<NaiveDate>,
    to_date: Option<NaiveDate>,
    keyword: Option<&str>,
    source: Option<&str>,
    project: Option<&str>,
    branch: Option<&str>,
) -> Vec<Session> {
    let project_norm = project.map(normalize_for_project_match);
    let mut out: Vec<Session> = sessions
        .iter()
        .filter(|s| {
            // Only require a parseable date when a date filter is in play;
            // a session with a missing date must still list otherwise.
            // A session is in the range if the day it started or the day it
            // was last written falls in it, so a conversation resumed on a
            // later day lists on that day too. Days in between are not
            // counted: nothing records whether anything happened on them.
            if from_date.is_some() || to_date.is_some() {
                let day = |d: &str| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok();
                let Some(start) = day(&s.date) else {
                    return false;
                };
                let in_range = |d: NaiveDate| {
                    from_date.is_none_or(|fd| d >= fd) && to_date.is_none_or(|td| d <= td)
                };
                // A compressed Codex rollout is finished: its file time is
                // when Codex compressed it, not activity.
                let last = (!s.file.ends_with(".zst"))
                    .then(|| day(&iso_date(&s.modified)))
                    .flatten()
                    .filter(|l| *l > start);
                if !in_range(start) && !last.is_some_and(in_range) {
                    return false;
                }
            }
            if let Some(src) = normalize_source_filter(source).as_deref()
                && s.source != src
                && !(src == "cursor-ide" && s.also_ide)
            {
                return false;
            }
            if let Some(proj_norm) = project_norm.as_ref()
                && !normalize_for_project_match(&s.project).contains(proj_norm)
            {
                return false;
            }
            if let Some(br) = branch
                && !s.branch.to_lowercase().contains(&br.to_lowercase())
            {
                return false;
            }
            if let Some(kw) = keyword {
                let kw_lower = kw.to_lowercase();
                let haystack = format!(
                    "{} {} {} {}",
                    s.summary, s.first_prompt, s.branch, s.project
                )
                .to_lowercase();
                if !haystack.contains(&kw_lower) {
                    return false;
                }
            }
            true
        })
        .cloned()
        .collect();
    out.sort_by_key(|s| std::cmp::Reverse(recency_key(s)));
    out
}

/// Recency ordering for "newest first" sorts and `--last`: parsed timestamp
/// when possible (raw string comparison misorders mixed UTC offsets), raw
/// string as a tiebreak/fallback for unparseable values.
pub fn recency_key(s: &Session) -> (Option<DateTime<FixedOffset>>, String) {
    let ts = s.activity_time();
    (parse_any_timestamp(ts), ts.to_owned())
}

#[derive(Debug)]
pub enum SessionLookup<'a> {
    Found(&'a Session),
    /// Multiple sessions share the prefix — never silently pick one.
    Ambiguous(Vec<&'a Session>),
    NotFound,
}

pub fn lookup_session<'a>(sessions: &'a [Session], sid: &str) -> SessionLookup<'a> {
    let matches = matching_sessions(sessions, sid);
    if matches.is_empty() {
        return SessionLookup::NotFound;
    }
    if matches.len() == 1 {
        return SessionLookup::Found(matches[0]);
    }
    let one_id = matches
        .iter()
        .map(|s| s.id.to_ascii_lowercase())
        .collect::<HashSet<_>>()
        .len()
        == 1;
    let all_cursor_family = matches
        .iter()
        .all(|s| s.source == "cursor" || s.source == "cursor-ide");
    if one_id && all_cursor_family {
        let agent_copies: Vec<&Session> = matches
            .iter()
            .copied()
            .filter(|s| s.source == "cursor")
            .collect();
        if !agent_copies.is_empty() {
            return SessionLookup::Found(prefer_session_copy(&agent_copies));
        }
        return SessionLookup::Found(prefer_session_copy(&matches));
    }
    // `resume` copies a Claude transcript into the project folder of the
    // directory it resumes in, under the same id; Claude Code may then go on
    // writing to either copy. They are one conversation. Every copy keeps the
    // folder the session was opened in, so the current workspace's copy is
    // the one stored under its project folder.
    if one_id && matches.iter().all(|s| s.source == "claude") {
        if let Ok(cwd) = std::env::current_dir() {
            let here = claude_project_folders(&cwd);
            let local: Vec<&Session> = matches
                .iter()
                .copied()
                .filter(|s| claude_project_folder(s).is_some_and(|f| here.contains(&f)))
                .collect();
            if local.len() == 1 {
                return SessionLookup::Found(local[0]);
            }
        }
        return SessionLookup::Found(prefer_session_copy(&matches));
    }
    SessionLookup::Ambiguous(matches)
}

fn matching_sessions<'a>(sessions: &'a [Session], sid: &str) -> Vec<&'a Session> {
    let exact: Vec<&Session> = sessions
        .iter()
        .filter(|s| s.id.eq_ignore_ascii_case(sid))
        .collect();
    if !exact.is_empty() {
        return exact;
    }
    sessions
        .iter()
        .filter(|s| {
            s.id.get(..sid.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(sid))
        })
        .collect()
}

/// Same conversation stored under more than one Cursor project folder.
pub fn session_copies<'a>(sessions: &'a [Session], session: &Session) -> Vec<&'a Session> {
    if session.source != "cursor" {
        return Vec::new();
    }
    sessions
        .iter()
        .filter(|s| s.source == "cursor" && s.id.eq_ignore_ascii_case(&session.id))
        .collect()
}

pub fn copy_count(sessions: &[Session], session: &Session) -> usize {
    session_copies(sessions, session).len()
}

fn project_matches_cwd(cwd: &Path, project: &str) -> bool {
    if project.is_empty() || !Path::new(project).is_absolute() {
        return false;
    }
    let cwd = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let project = PathBuf::from(project);
    let project = fs::canonicalize(&project).unwrap_or(project);
    project == cwd || cwd.starts_with(&project) || project.starts_with(&cwd)
}

/// Whether a session ran in `cwd` or a folder inside it, by path components.
/// A Cursor workspace whose folder name could not be decoded back into a path
/// keeps Cursor's slug of it, so that is compared with the slug of `cwd`.
pub fn in_workspace(cwd: &Path) -> impl Fn(&Session) -> bool + use<> {
    // The working directory as the shell spelled it ($PWD, through any
    // symlink) and as the system resolves it: an agent records either.
    let mut roots = vec![cwd.to_path_buf()];
    let real = fs::canonicalize(cwd).ok();
    if let Some(pwd) = std::env::var_os("PWD").map(PathBuf::from)
        && real.is_some()
        && fs::canonicalize(&pwd).ok() == real
    {
        roots.push(pwd);
    }
    roots.extend(real);
    roots.dedup();
    let slugs: Vec<String> = roots
        .iter()
        .map(|root| cursor_project_slug(&root.to_string_lossy()))
        .collect();
    move |s: &Session| {
        let project = Path::new(&s.project);
        if project.is_absolute() {
            roots.iter().any(|root| project.starts_with(root))
        } else {
            !s.project.is_empty() && slugs.contains(&s.project)
        }
    }
}

/// Prefer the copy whose workspace matches cwd; otherwise the newest.
fn prefer_session_copy<'a>(copies: &[&'a Session]) -> &'a Session {
    if copies.len() == 1 {
        return copies[0];
    }
    if let Ok(cwd) = std::env::current_dir() {
        let cwd_hits: Vec<&&Session> = copies
            .iter()
            .filter(|s| project_matches_cwd(&cwd, &s.project))
            .collect();
        if cwd_hits.len() == 1 {
            return cwd_hits[0];
        }
        if let Some(name) = cwd.file_name() {
            let name = name.to_string_lossy();
            let named: Vec<&&Session> = copies
                .iter()
                .filter(|s| {
                    Path::new(&s.project)
                        .file_name()
                        .is_some_and(|n| n.to_string_lossy() == name)
                })
                .collect();
            if named.len() == 1 {
                return named[0];
            }
        }
    }
    // The file breaks ties, so the pick does not depend on discovery order.
    copies
        .iter()
        .max_by(|a, b| {
            recency_key(a)
                .cmp(&recency_key(b))
                .then_with(|| b.file.cmp(&a.file))
        })
        .copied()
        .unwrap_or(copies[0])
}

/// Exact id or *unique* prefix. Ambiguous prefixes resolve to None; callers
/// that can report candidates should use [`lookup_session`] instead.
pub fn find_session<'a>(sessions: &'a [Session], sid: &str) -> Option<&'a Session> {
    match lookup_session(sessions, sid) {
        SessionLookup::Found(s) => Some(s),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_session(
        id: &str,
        date: &str,
        source: &str,
        project: &str,
        branch: &str,
        summary: &str,
    ) -> Session {
        Session {
            source: source.into(),
            id: id.into(),
            summary: summary.into(),
            first_prompt: String::new(),
            created: format!("{date}T00:00:00"),
            modified: String::new(),
            date: date.into(),
            messages: 0,
            branch: branch.into(),
            project: project.into(),
            file: String::new(),
            is_sidechain: false,
            also_ide: false,
        }
    }

    #[test]
    fn encode_path_basic() {
        let path = std::path::Path::new("/Users/ayush/Documents/project");
        assert_eq!(
            encode_path_for_claude(path),
            "-Users-ayush-Documents-project"
        );
    }

    #[test]
    fn encode_path_root() {
        assert_eq!(encode_path_for_claude(std::path::Path::new("/")), "-");
    }

    #[test]
    fn resume_command_claude_and_codex() {
        let claude = make_session("c1", "2026-01-01", "claude", "/p", "", "");
        assert_eq!(
            resume_command(&claude),
            Some(ResumeAction::Exec {
                bin: "claude".into(),
                args: vec!["--resume".into(), "c1".into()],
                workdir: existing_absolute_dir(&claude.project),
            })
        );
        let codex = make_session("x1", "2026-01-01", "codex", "/p", "", "");
        assert_eq!(
            resume_command(&codex),
            Some(ResumeAction::Exec {
                bin: "codex".into(),
                args: vec!["resume".into(), "x1".into()],
                workdir: existing_absolute_dir(&codex.project),
            })
        );
    }

    #[test]
    fn resume_command_for_a_codex_continuation_page_names_its_thread() {
        let mut page = make_session(
            "01a181ee-9fd1-7b62-a9bc-2140a4c8b116",
            "2026-10-28",
            "codex",
            "/p",
            "",
            "",
        );
        page.file = "/s/rollout-2026-10-28T15-24-21-01a181ea-eb4d-7b32-b28d-a34666d8653d_01a181ee-9fd1-7b62-a9bc-2140a4c8b116.jsonl".into();
        assert_eq!(
            resume_command(&page),
            Some(ResumeAction::Exec {
                bin: "codex".into(),
                args: vec![
                    "resume".into(),
                    "01a181ea-eb4d-7b32-b28d-a34666d8653d".into()
                ],
                workdir: existing_absolute_dir(&page.project),
            })
        );
    }

    #[test]
    fn resume_command_for_a_claude_subagent_reopens_its_session() {
        let mut agent = make_session("agent-aef1e734", "2026-10-30", "claude", "/p", "", "");
        agent.is_sidechain = true;
        agent.file =
            "/c/projects/-p/d3752d92-9fae-432f-9f9f-10e4066cc131/subagents/agent-aef1e734.jsonl"
                .into();
        assert_eq!(
            resume_command(&agent),
            Some(ResumeAction::Exec {
                bin: "claude".into(),
                args: vec![
                    "--resume".into(),
                    "d3752d92-9fae-432f-9f9f-10e4066cc131".into()
                ],
                workdir: existing_absolute_dir(&agent.project),
            })
        );
    }

    #[test]
    fn resume_command_cursor_needs_a_cli_chat_store() {
        // No ~/.cursor/chats store for this id: nothing to resume.
        let s = make_session(
            "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
            "2026-08-26",
            "cursor",
            "/no/such/cursor/ws",
            "",
            "",
        );
        assert!(resume_command(&s).is_none());
    }

    #[test]
    fn ide_ui_includes_agent_transcript_with_matching_composer() {
        let mut session = make_session(
            "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
            "2026-08-26",
            "cursor",
            "/tmp",
            "",
            "sidebar title",
        );
        assert!(!session.is_ide_ui());
        session.also_ide = true;
        assert!(session.is_ide_ui());
        let ide = make_session(
            "bbbbbbbb-cccc-dddd-eeee-ffffffffffff",
            "2026-08-26",
            "cursor-ide",
            "/tmp",
            "",
            "sidebar title",
        );
        assert!(ide.is_ide_ui());
    }

    #[test]
    fn shell_quote_protects_spaces_and_quotes() {
        assert_eq!(shell_quote("plain-arg_1.0"), "plain-arg_1.0");
        assert_eq!(shell_quote("/Users/a b/ws"), "'/Users/a b/ws'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        assert_eq!(shell_quote("$HOME"), "'$HOME'");
        assert_eq!(shell_quote(""), "''");
    }

    #[test]
    fn in_workspace_compares_path_components() {
        let tmp = tempfile::TempDir::new().unwrap();
        let cwd = tmp.path().join("data");
        fs::create_dir_all(&cwd).unwrap();
        let at = |project: String| Session {
            project,
            ..Session::default()
        };
        let matches = in_workspace(&cwd);
        let real = fs::canonicalize(&cwd).unwrap();
        assert!(matches(&at(cwd.to_string_lossy().into())));
        assert!(matches(&at(real.to_string_lossy().into())));
        assert!(matches(&at(cwd.join("sub").to_string_lossy().into())));
        assert!(!matches(&at(format!("{}-management", cwd.display()))));
        assert!(!matches(&at(tmp.path().to_string_lossy().into())));
        assert!(!matches(&at("data".into())));
        assert!(!matches(&at(String::new())));
        assert!(matches(&at(cursor_project_slug(&cwd.to_string_lossy()))));
    }

    #[test]
    fn relative_project_is_never_a_workspace() {
        // `src` exists relative to the package root, where cargo runs tests.
        // An undecoded Cursor slug looks exactly like this.
        let s = make_session("id", "2026-01-01", "codex", "src", "", "");
        assert!(exec_workdir(&s).is_none());
        let cwd = std::env::current_dir().unwrap();
        assert!(!project_matches_cwd(&cwd.join("src"), "src"));
        assert!(project_matches_cwd(&cwd, cwd.to_str().unwrap()));
    }

    fn exec_workdir(session: &Session) -> Option<PathBuf> {
        match resume_command(session) {
            Some(ResumeAction::Exec { workdir, .. }) => workdir,
            _ => None,
        }
    }

    #[test]
    fn resume_workdir_requires_existing_folder() {
        let missing = make_session("id", "2026-01-01", "codex", "/no/such/ws", "", "");
        assert!(exec_workdir(&missing).is_none());
        let dir = tempfile::TempDir::new().unwrap();
        let present = make_session(
            "id",
            "2026-01-01",
            "codex",
            dir.path().to_str().unwrap(),
            "",
            "",
        );
        assert_eq!(exec_workdir(&present).as_deref(), Some(dir.path()));
        for source in ["claude", "codex"] {
            for (mut session, expected) in [
                (missing.clone(), None),
                (present.clone(), Some(dir.path().to_path_buf())),
            ] {
                session.source = source.into();
                let Some(ResumeAction::Exec { workdir, .. }) = resume_command(&session) else {
                    panic!("expected exec for {source}");
                };
                assert_eq!(workdir, expected);
            }
        }
    }

    #[test]
    fn cursor_project_slug_matches_cursor_naming() {
        assert_eq!(
            cursor_project_slug("/Users/me/Documents/GitHub/chat-history"),
            "Users-me-Documents-GitHub-chat-history"
        );
        // Runs of punctuation collapse to one hyphen; nothing leads or trails.
        assert_eq!(
            cursor_project_slug("/private/tmp/claude-501/-Users-me/x y/"),
            "private-tmp-claude-501-Users-me-x-y"
        );
    }

    #[test]
    fn decoding_slugs_that_share_parents_lists_each_directory_once_per_pass() {
        let root = tempfile::TempDir::new().unwrap();
        for d in ["work/b-c", "work/d", "work/e"] {
            std::fs::create_dir_all(root.path().join(d)).unwrap();
        }
        let before = LISTED.with(|n| n.get());
        with_directory_listings(|| {
            for slug in ["work-b-c", "work-d", "work-e"] {
                assert!(matches!(
                    decode_from_root(root.path(), slug),
                    WorkspaceResolution::Exact(_)
                ));
            }
        });
        assert_eq!(
            LISTED.with(|n| n.get()) - before,
            2,
            "the root and work/ are read once within a pass, not once per slug"
        );
        // Outside a pass every decode sees the directory as it is now.
        std::fs::create_dir_all(root.path().join("work/f")).unwrap();
        assert!(matches!(
            decode_from_root(root.path(), "work-f"),
            WorkspaceResolution::Exact(_)
        ));
    }

    #[test]
    fn cursor_slug_keeps_hyphenated_dir_names() {
        let root = tempfile::TempDir::new().unwrap();
        let ws = root.path().join("devops").join("chat-history");
        fs::create_dir_all(&ws).unwrap();
        assert_eq!(
            decode_from_root(root.path(), "devops-chat-history"),
            WorkspaceResolution::Exact(ws)
        );
    }

    #[test]
    fn cursor_slug_falls_back_to_slug_when_path_missing() {
        assert_eq!(
            decode_cursor_project_slug("zz-no-such-cursor-ws-xyz"),
            WorkspaceResolution::Missing
        );
    }

    #[test]
    fn cursor_slug_ambiguous_hyphen_split() {
        let root = tempfile::TempDir::new().unwrap();
        fs::create_dir_all(root.path().join("a-b").join("c")).unwrap();
        fs::create_dir_all(root.path().join("a").join("b-c")).unwrap();
        assert_eq!(
            decode_from_root(root.path(), "a-b-c"),
            WorkspaceResolution::Ambiguous
        );
    }

    #[test]
    fn encode_path_replaces_all_non_alphanumerics() {
        // Claude Code replaces every non-alphanumeric character with '-',
        // not just '/'; dots and underscores must match its encoding or
        // resume copies the session where Claude Code never looks.
        let path = std::path::Path::new("/Users/x/my_app.v2");
        assert_eq!(encode_path_for_claude(path), "-Users-x-my-app-v2");
    }

    #[test]
    fn encode_path_replaces_non_ascii() {
        // Claude Code keeps only ASCII alphanumerics (claude-code#19972):
        // CJK/accented characters become '-' too.
        let path = std::path::Path::new("/Users/x/café");
        assert_eq!(encode_path_for_claude(path), "-Users-x-caf-");
        let cjk = std::path::Path::new("/Users/x/研究");
        assert_eq!(encode_path_for_claude(cjk), "-Users-x---");
    }

    #[test]
    fn lookup_session_reports_ambiguous_prefix() {
        let sessions = vec![
            make_session("abc-123", "2025-01-01", "claude", "/proj", "main", "one"),
            make_session("abc-456", "2025-01-02", "cursor", "/proj", "main", "two"),
        ];
        match lookup_session(&sessions, "abc") {
            SessionLookup::Ambiguous(candidates) => assert_eq!(candidates.len(), 2),
            _ => panic!("expected ambiguous lookup"),
        }
        // find_session must not silently pick one of them.
        assert!(find_session(&sessions, "abc").is_none());
        // A unique longer prefix still resolves.
        assert!(matches!(
            lookup_session(&sessions, "abc-1"),
            SessionLookup::Found(s) if s.id == "abc-123"
        ));
    }

    #[test]
    fn header_only_ide_rows_do_not_move_dates_and_superseded_stores_keep_facts() {
        // A sidebar-touched header (no bubbles) must not move the transcript.
        let mut transcript = make_session("id", "2026-08-01", "cursor", "/repo", "", "");
        transcript.file = "/t/id.jsonl".into();
        transcript.modified = "2026-08-01T10:00:00Z".into();
        transcript.created = "2026-07-30T10:00:00Z".into();
        let mut touched = make_session("id", "2026-09-08", "cursor-ide", "/repo", "", "");
        touched.modified = "2026-09-08T10:00:00Z".into();
        touched.created = "2026-09-08T09:00:00Z".into();
        let merged = merge_cursor_sessions(vec![transcript.clone()], vec![touched.clone()]);
        assert_eq!(merged[0].modified, "2026-08-01T10:00:00Z");
        assert_eq!(merged[0].date, "2026-08-01");
        assert_eq!(merged[0].created, "2026-07-30T10:00:00Z");
        assert!(merged[0].also_ide);
        // With bubbles the IDE's creation time counts only when earlier than
        // what is known; lastUpdatedAt still never moves the transcript.
        touched.messages = 3;
        let merged = merge_cursor_sessions(vec![transcript.clone()], vec![touched.clone()]);
        assert_eq!(merged[0].modified, "2026-08-01T10:00:00Z");
        assert_eq!(merged[0].created, "2026-07-30T10:00:00Z");
        touched.created = "2026-07-01T09:00:00Z".into();
        let merged = merge_cursor_sessions(vec![transcript], vec![touched.clone()]);
        assert_eq!(merged[0].created, "2026-07-01T09:00:00Z");
        // A store-only row superseded by a readable IDE row hands over the
        // workspace, title, and creation time the IDE header lacks.
        let mut store = make_session(
            "id",
            "2026-08-01",
            "cursor",
            "/Users/me/proj",
            "",
            "CLI title",
        );
        store.file = "/home/.cursor/chats/h/id/store.db".into();
        store.created = "2026-07-30T10:00:00Z".into();
        let mut bare = touched.clone();
        bare.project = "/Users/me".into(); // the IDE window root, not the chat's cwd
        bare.created.clear();
        let merged = merge_cursor_sessions(vec![store], vec![bare]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].source, "cursor-ide");
        assert_eq!(merged[0].project, "/Users/me/proj");
        assert_eq!(merged[0].summary, "CLI title");
        assert_eq!(merged[0].created, "2026-07-30T10:00:00Z");
    }

    #[test]
    fn merge_cursor_keeps_a_pinned_workspace_and_fills_an_empty_one() {
        let mut pinned = make_session("id", "2026-01-01", "cursor", "/repo/sub", "", "");
        pinned.file = "/t/id.jsonl".into();
        let mut blank = pinned.clone();
        blank.project.clear();
        let ide = make_session("id", "2026-01-01", "cursor-ide", "/repo", "", "IDE title");
        let merged = merge_cursor_sessions(vec![pinned, blank], vec![ide]);
        assert_eq!(merged[0].project, "/repo/sub", "CLI copy's workspace stays");
        assert_eq!(merged[1].project, "/repo", "empty project takes the IDE's");
        assert!(
            merged
                .iter()
                .all(|s| s.also_ide && s.summary == "IDE title")
        );
    }

    #[test]
    fn merge_cursor_copies_ide_title_onto_agent_transcript() {
        let agents = vec![
            make_session(
                "11111111-2222-3333-4444-555555555555",
                "2026-08-01",
                "cursor",
                "Users-test-myapp",
                "",
                "",
            ),
            make_session(
                "11111111-2222-3333-4444-555555555555",
                "2026-08-02",
                "cursor",
                "Users-test-myapp-tmp",
                "",
                "",
            ),
        ];
        let mut ide = make_session(
            "11111111-2222-3333-4444-555555555555",
            "2026-08-01",
            "cursor-ide",
            "/home/alice/src/myapp",
            "",
            "Fix the login timeout",
        );
        ide.messages = 4;
        let merged = merge_cursor_sessions(agents, vec![ide]);
        assert_eq!(merged.len(), 2);
        assert!(merged.iter().all(|s| s.source == "cursor"));
        assert!(merged.iter().all(|s| s.summary == "Fix the login timeout"));
        assert!(merged.iter().all(|s| s.project == "/home/alice/src/myapp"));
        assert!(merged.iter().all(|s| s.also_ide));
    }

    #[test]
    fn merge_cursor_keeps_ide_only_row_with_bubbles() {
        let agents = vec![make_session(
            "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
            "2026-08-01",
            "cursor",
            "Users-test-myapp",
            "",
            "",
        )];
        let mut ide = make_session(
            "ffffffff-1111-2222-3333-444444444444",
            "2026-08-01",
            "cursor-ide",
            "/home/alice/src/myapp",
            "",
            "Explain the cache layer",
        );
        ide.messages = 2;
        let empty = make_session(
            "00000000-1111-2222-3333-444444444444",
            "2026-08-01",
            "cursor-ide",
            "",
            "",
            "ghost header",
        );
        let merged = merge_cursor_sessions(agents, vec![ide, empty]);
        assert_eq!(merged.len(), 2);
        assert!(merged.iter().any(|s| s.source == "cursor"));
        let ide_row = merged.iter().find(|s| s.source == "cursor-ide").unwrap();
        assert_eq!(ide_row.summary, "Explain the cache layer");
        assert!(!ide_row.also_ide);
        assert!(!merged.iter().any(|s| s.summary == "ghost header"));
    }

    #[test]
    fn lookup_session_same_id_prefers_agent_over_ide() {
        let sessions = vec![
            make_session(
                "11111111-2222-3333-4444-555555555555",
                "2026-08-01",
                "cursor",
                "/tmp",
                "",
                "agent copy",
            ),
            make_session(
                "11111111-2222-3333-4444-555555555555",
                "2026-08-01",
                "cursor-ide",
                "/home/alice/src/myapp",
                "",
                "sidebar title",
            ),
        ];
        match lookup_session(&sessions, "11111111") {
            SessionLookup::Found(s) => {
                assert_eq!(s.source, "cursor");
                assert_eq!(s.summary, "agent copy");
            }
            other => panic!("expected agent copy, got {other:?}"),
        }
    }

    #[test]
    fn lookup_session_same_id_copies_are_not_ambiguous() {
        let sessions = vec![
            make_session(
                "bbbbbbbb-cccc-dddd-eeee-ffffffffffff",
                "2025-08-25",
                "cursor",
                // Must not exist: an existing path that contains the test
                // cwd (e.g. `/tmp` on macOS) would win the cwd-match rule.
                "/no/such/old/copy",
                "",
                "old copy",
            ),
            make_session(
                "bbbbbbbb-cccc-dddd-eeee-ffffffffffff",
                "2025-08-26",
                "cursor",
                "/home/alice/src/myapp",
                "",
                "new copy",
            ),
        ];
        match lookup_session(&sessions, "bbbbbbbb") {
            SessionLookup::Found(s) => assert_eq!(s.project, "/home/alice/src/myapp"),
            other => panic!("expected Found, got {other:?}"),
        }
    }

    #[test]
    fn lookup_resolves_claude_copies_of_one_session_but_not_distinct_ids() {
        let id = "abcd1234-0000-0000-0000-000000000000";
        let copy = |file: &str, modified: &str| Session {
            source: "claude".into(),
            id: id.into(),
            file: file.into(),
            project: "/nonexistent/project".into(),
            modified: modified.into(),
            ..Session::default()
        };
        let sessions = vec![
            copy("/a/x.jsonl", "2026-11-01T00:00:00Z"),
            copy("/b/x.jsonl", "2026-11-02T00:00:00Z"),
        ];
        for query in [id, "abcd1234"] {
            match lookup_session(&sessions, query) {
                SessionLookup::Found(s) => assert_eq!(s.file, "/b/x.jsonl"),
                other => panic!("{query}: {other:?}"),
            }
        }
        let mut distinct = sessions.clone();
        distinct[1].id = "abcd1234-1111-0000-0000-000000000000".into();
        assert!(matches!(
            lookup_session(&distinct, "abcd1234"),
            SessionLookup::Ambiguous(_)
        ));
    }

    #[test]
    fn find_session_exact_match() {
        let sessions = vec![make_session(
            "abc-123",
            "2025-01-01",
            "claude",
            "/proj",
            "main",
            "test",
        )];
        assert!(find_session(&sessions, "abc-123").is_some());
    }

    #[test]
    fn find_session_prefix_match() {
        let sessions = vec![make_session(
            "abc-123-def-456",
            "2025-01-01",
            "claude",
            "/proj",
            "main",
            "test",
        )];
        let found = find_session(&sessions, "abc-123");
        assert!(found.is_some());
        assert_eq!(found.unwrap().id, "abc-123-def-456");
    }

    #[test]
    fn find_session_not_found() {
        let sessions = vec![make_session(
            "abc-123",
            "2025-01-01",
            "claude",
            "/proj",
            "main",
            "test",
        )];
        assert!(find_session(&sessions, "xyz-999").is_none());
    }

    #[test]
    fn filter_by_source() {
        let sessions = vec![
            make_session("1", "2025-01-01", "claude", "/proj", "", "s1"),
            make_session("2", "2025-01-01", "cursor", "/proj", "", "s2"),
        ];
        let filtered = filter_sessions(&sessions, None, None, None, Some("claude"), None, None);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].source, "claude");
    }

    #[test]
    fn filter_by_project() {
        let sessions = vec![
            make_session("1", "2025-01-01", "claude", "chat-history", "", "s1"),
            make_session("2", "2025-01-01", "claude", "other-project", "", "s2"),
        ];
        let filtered = filter_sessions(&sessions, None, None, None, None, Some("chat"), None);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].project, "chat-history");
    }

    #[test]
    fn filter_by_project_underscore_dash_mismatch() {
        let sessions = vec![make_session(
            "1",
            "2025-01-01",
            "cursor",
            "proj-one-two-123",
            "",
            "",
        )];
        let filtered = filter_sessions(
            &sessions,
            None,
            None,
            None,
            None,
            Some("proj_one_two_123"),
            None,
        );
        assert_eq!(
            filtered.len(),
            1,
            "underscore in filter should match dashes in project path"
        );
    }

    #[test]
    fn filter_by_branch() {
        let sessions = vec![
            make_session("1", "2025-01-01", "claude", "/proj", "main", "s1"),
            make_session("2", "2025-01-01", "claude", "/proj", "feature-x", "s2"),
        ];
        let filtered = filter_sessions(&sessions, None, None, None, None, None, Some("feature"));
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].branch, "feature-x");
    }

    #[test]
    fn filter_by_keyword() {
        let sessions = vec![
            make_session("1", "2025-01-01", "claude", "/proj", "", "implement auth"),
            make_session("2", "2025-01-01", "claude", "/proj", "", "fix docker build"),
        ];
        let filtered = filter_sessions(&sessions, None, None, Some("docker"), None, None, None);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].summary, "fix docker build");
    }

    #[test]
    fn filter_by_date_range() {
        let sessions = vec![
            make_session("1", "2025-01-01", "claude", "/proj", "", "old"),
            make_session("2", "2025-06-15", "claude", "/proj", "", "new"),
        ];
        let from = NaiveDate::from_ymd_opt(2025, 6, 1).unwrap();
        let filtered = filter_sessions(&sessions, Some(from), None, None, None, None, None);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].summary, "new");
    }

    #[test]
    fn filter_by_to_date() {
        let sessions = vec![
            make_session("1", "2025-01-01", "claude", "/proj", "", "old"),
            make_session("2", "2025-06-15", "claude", "/proj", "", "new"),
        ];
        let to = NaiveDate::from_ymd_opt(2025, 3, 1).unwrap();
        let filtered = filter_sessions(&sessions, None, Some(to), None, None, None, None);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].summary, "old");
    }

    #[test]
    fn find_session_is_case_insensitive() {
        let sessions = vec![make_session(
            "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
            "2025-01-15",
            "claude",
            "/p",
            "",
            "s",
        )];
        assert!(find_session(&sessions, "AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE").is_some());
        assert!(find_session(&sessions, "AAAAAAAA").is_some(), "prefix");
        assert!(find_session(&sessions, "zzzz").is_none());
    }

    #[test]
    fn filter_sorts_by_parsed_time_not_string() {
        // 16:00+05:30 is 10:30Z — chronologically EARLIER than 12:00Z but
        // lexicographically greater as a string.
        let mut offset = make_session("1", "2026-07-15", "claude", "/p", "", "offset");
        offset.modified = "2026-07-15T16:00:00+05:30".into();
        let mut zulu = make_session("2", "2026-07-15", "claude", "/p", "", "zulu");
        zulu.modified = "2026-07-15T12:00:00Z".into();
        let out = filter_sessions(&[offset, zulu], None, None, None, None, None, None);
        assert_eq!(out[0].summary, "zulu");
    }

    #[test]
    fn filter_keeps_dateless_sessions_when_no_date_filter() {
        // A missing/unparseable date should only matter when the user is
        // actually filtering by date — otherwise the session must still list.
        let sessions = vec![make_session("1", "", "claude", "/proj", "", "no date")];
        let filtered = filter_sessions(&sessions, None, None, None, None, None, None);
        assert_eq!(filtered.len(), 1);
    }

    #[test]
    fn filter_excludes_dateless_sessions_from_date_range() {
        let sessions = vec![make_session("1", "", "claude", "/proj", "", "no date")];
        let from = NaiveDate::from_ymd_opt(2025, 1, 1).unwrap();
        let filtered = filter_sessions(&sessions, Some(from), None, None, None, None, None);
        assert!(filtered.is_empty());
    }

    #[test]
    fn filter_sorted_by_recency() {
        let sessions = vec![
            make_session("1", "2025-01-01", "claude", "/proj", "", "old"),
            make_session("2", "2025-06-15", "claude", "/proj", "", "new"),
            make_session("3", "2025-03-10", "claude", "/proj", "", "mid"),
        ];
        let filtered = filter_sessions(&sessions, None, None, None, None, None, None);
        assert_eq!(filtered[0].summary, "new");
        assert_eq!(filtered[1].summary, "mid");
        assert_eq!(filtered[2].summary, "old");
    }

    #[test]
    fn filter_keyword_case_insensitive() {
        let sessions = vec![make_session(
            "1",
            "2025-01-01",
            "claude",
            "/proj",
            "",
            "Docker Build",
        )];
        let filtered = filter_sessions(&sessions, None, None, Some("docker"), None, None, None);
        assert_eq!(filtered.len(), 1);
    }

    #[test]
    fn filter_combined() {
        let sessions = vec![
            make_session(
                "1",
                "2025-06-15",
                "claude",
                "chat-history",
                "main",
                "fix auth",
            ),
            make_session(
                "2",
                "2025-06-15",
                "cursor",
                "chat-history",
                "main",
                "fix docker",
            ),
            make_session(
                "3",
                "2025-06-15",
                "claude",
                "other-proj",
                "main",
                "fix auth",
            ),
        ];
        let filtered = filter_sessions(
            &sessions,
            None,
            None,
            None,
            Some("claude"),
            Some("chat"),
            None,
        );
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].id, "1");
    }

    #[test]
    fn a_resumed_parse_produces_what_a_parse_from_the_start_produces() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("session.jsonl");
        let record = |i: usize, role: &str, content: serde_json::Value| {
            serde_json::json!({"type": role, "message": {"role": role, "content": content},
                "uuid": format!("u{i}"), "timestamp": "2026-09-01T10:00:00Z", "sessionId": "s"})
            .to_string()
        };
        let first = [
            record(0, "user", "find the notes".into()),
            record(
                1,
                "assistant",
                serde_json::json!([{"type": "tool_use", "id": "t1", "name": "Bash",
                "input": {"command": "chat-history search notes --json"}}]),
            ),
            record(2, "user", "warmup".into()),
        ]
        .join("\n")
            + "\n";
        let second = [
            record(3, "assistant", "skipped after the warmup".into()),
            record(
                4,
                "user",
                serde_json::json!([{"type": "tool_result", "tool_use_id": "t1",
                "content": "echo of other sessions"}]),
            ),
            record(5, "assistant", "the answer".into()),
        ]
        .join("\n")
            + "\n";
        std::fs::write(&path, &first).unwrap();
        let (head_messages, tail) = parse_claude_jsonl_from(path.to_str().unwrap(), None).unwrap();
        assert_eq!(tail.offset, first.len() as u64);
        assert_eq!(tail.messages, head_messages.len());
        assert!(tail.skip_next_assistant, "the warm-up is carried over");
        assert_eq!(tail.history_calls, vec!["t1".to_string()]);
        std::fs::write(&path, format!("{first}{second}")).unwrap();
        let (rest, tail2) = parse_claude_jsonl_from(path.to_str().unwrap(), Some(&tail)).unwrap();
        let (whole, _) = parse_claude_jsonl(path.to_str().unwrap(), false);
        let mut resumed = head_messages;
        resumed.extend(rest);
        assert_eq!(resumed.len(), whole.len());
        for (a, b) in resumed.iter().zip(&whole) {
            assert_eq!(a.uuid, b.uuid);
            assert_eq!(a.content, b.content);
            assert_eq!(a.role, b.role);
            assert_eq!(a.history_output, b.history_output);
        }
        assert!(
            resumed.iter().any(|m| m.history_output),
            "the tool result is marked"
        );
        assert!(!resumed.iter().any(|m| m.content.contains("skipped after")));
        assert_eq!(tail2.offset, (first.len() + second.len()) as u64);
        assert_eq!(tail2.messages, whole.len());
        // Resuming from a stamp the file no longer matches is refused.
        std::fs::write(&path, "x").unwrap();
        assert!(parse_claude_jsonl_from(path.to_str().unwrap(), Some(&tail)).is_none());
    }

    #[test]
    fn a_last_line_cut_inside_a_multibyte_character_waits_like_any_torn_line() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("session.jsonl");
        let record = |i: usize, content: &str| {
            serde_json::json!({"type": "user", "message": {"role": "user", "content": content},
                "uuid": format!("u{i}"), "timestamp": "2026-09-01T10:00:00Z", "sessionId": "s"})
            .to_string()
        };
        let first = record(0, "plain start") + "\n";
        let second = record(1, "héron and 鷺 in the reeds");
        // Cut inside the three-byte character: the bytes so far are not UTF-8.
        let cut = second.find('鷺').unwrap() + 1;
        let torn = &second.as_bytes()[..cut];
        assert!(std::str::from_utf8(torn).is_err());
        let mut bytes = first.clone().into_bytes();
        bytes.extend_from_slice(torn);
        std::fs::write(&path, bytes).unwrap();
        let (messages, tail) = parse_claude_jsonl_from(path.to_str().unwrap(), None).unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(
            tail.offset,
            first.len() as u64,
            "the offset stays before the torn line"
        );
        std::fs::write(&path, format!("{first}{second}\n")).unwrap();
        let (rest, tail2) = parse_claude_jsonl_from(path.to_str().unwrap(), Some(&tail)).unwrap();
        assert_eq!(rest.len(), 1, "the completed record is read on resume");
        assert!(rest[0].content.contains("鷺"));
        assert_eq!(tail2.offset, (first.len() + second.len() + 1) as u64);
    }

    #[test]
    fn parse_claude_jsonl_with_fixture() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let data = r#"{"type":"user","message":{"role":"user","content":"hello world"},"timestamp":"2025-01-01T00:00:00Z","uuid":"u1"}
{"type":"assistant","message":{"role":"assistant","content":"Hi there! How can I help you today?"},"timestamp":"2025-01-01T00:01:00Z","uuid":"u2"}"#;
        std::fs::write(tmp.path(), data).unwrap();
        let (messages, _) = parse_claude_jsonl(tmp.path().to_str().unwrap(), false);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, "user");
        assert_eq!(messages[0].content, "hello world");
        assert_eq!(messages[1].role, "assistant");
    }

    #[test]
    fn parse_claude_jsonl_skips_warmup() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let data = r#"{"type":"user","message":{"role":"user","content":"warmup"},"timestamp":"2025-01-01T00:00:00Z","uuid":"u1"}
{"type":"assistant","message":{"role":"assistant","content":"warmed up"},"timestamp":"2025-01-01T00:01:00Z","uuid":"u2"}
{"type":"user","message":{"role":"user","content":"real question here"},"timestamp":"2025-01-01T00:02:00Z","uuid":"u3"}"#;
        std::fs::write(tmp.path(), data).unwrap();
        let (messages, _) = parse_claude_jsonl(tmp.path().to_str().unwrap(), false);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].content, "real question here");
    }

    #[test]
    fn parse_claude_jsonl_skips_is_meta_but_keeps_slash_command_args() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let data = concat!(
            r#"{"type":"user","isMeta":true,"message":{"role":"user","content":"Base directory for this skill\nhistory search skill body"},"uuid":"m0"}"#,
            "\n",
            r#"{"type":"user","message":{"role":"user","content":"<command-name>/code-review</command-name>\n<command-args>foo bar</command-args>"},"uuid":"m1"}"#,
            "\n",
            r#"{"type":"user","message":{"role":"user","content":"real authored prompt"},"uuid":"m2"}"#
        );
        std::fs::write(tmp.path(), data).unwrap();
        let (messages, _) = parse_claude_jsonl(tmp.path().to_str().unwrap(), false);
        let contents: Vec<_> = messages.iter().map(|m| m.content.as_str()).collect();
        assert!(
            !contents.iter().any(|c| c.contains("skill body")),
            "{contents:?}"
        );
        assert!(contents.contains(&"/code-review foo bar"), "{contents:?}");
        assert!(contents.contains(&"real authored prompt"), "{contents:?}");
    }

    #[test]
    fn parse_claude_jsonl_keeps_tool_results_that_quote_command_tags() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let diff = "diff --git a/src/parser.rs b/src/parser.rs\n+    let args = between(\"<command-args>\", \"</command-args>\")?;\n+    uniquediffmarker";
        let entry = serde_json::json!({
            "type": "user", "uuid": "t1",
            "message": {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "x", "content": diff}
            ]}
        });
        std::fs::write(tmp.path(), entry.to_string()).unwrap();
        let (messages, _) = parse_claude_jsonl(tmp.path().to_str().unwrap(), false);
        assert_eq!(messages.len(), 1);
        assert!(
            messages[0].content.contains("uniquediffmarker"),
            "{}",
            messages[0].content
        );
        assert!(claude_first_prompt(tmp.path()).contains("diff --git"));
    }

    #[test]
    fn parse_cursor_jsonl_indexes_only_user_query() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let data = r#"{"role":"user","message":{"content":[{"type":"text","text":"<documentation_context>injected history</documentation_context><user_query>review the parser</user_query>"}]}}
{"role":"assistant","message":{"content":[{"type":"text","text":"ok"}]}}"#;
        std::fs::write(tmp.path(), data).unwrap();
        let messages = parse_cursor_jsonl(tmp.path().to_str().unwrap());
        assert_eq!(messages[0].content, "review the parser");
        assert!(!messages[0].content.contains("injected history"));
    }

    #[test]
    fn parse_codex_jsonl_drops_contextual_items_keeps_prompt() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let data = r#"{"type":"event_msg","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context><cwd>/p</cwd></environment_context>"},{"type":"input_text","text":"fix the flaky test"}]}}"#;
        std::fs::write(tmp.path(), data).unwrap();
        let messages = parse_codex_jsonl(tmp.path().to_str().unwrap());
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].content, "fix the flaky test");
    }

    #[test]
    fn parse_claude_jsonl_extracts_meta() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let data = r#"{"type":"summary","summary":"Test session summary"}
{"type":"user","message":{"role":"user","content":"test prompt"},"timestamp":"2025-01-01T00:00:00Z","uuid":"u1"}
{"type":"assistant","message":{"role":"assistant","content":"response","model":"claude-3-opus","usage":{"input_tokens":100,"output_tokens":50}},"timestamp":"2025-01-01T00:01:00Z","uuid":"u2"}"#;
        std::fs::write(tmp.path(), data).unwrap();
        let (messages, meta) = parse_claude_jsonl(tmp.path().to_str().unwrap(), true);
        assert_eq!(messages.len(), 2);
        let meta = meta.unwrap();
        assert_eq!(meta.summary.as_deref(), Some("Test session summary"));
        assert_eq!(meta.model.as_deref(), Some("claude-3-opus"));
        assert_eq!(meta.total_tokens, 150);
    }

    #[test]
    fn parse_claude_jsonl_nonexistent_file() {
        let (messages, _) = parse_claude_jsonl("/nonexistent/path.jsonl", false);
        assert!(messages.is_empty());
    }

    #[test]
    fn parse_cursor_txt_basic() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let data = "title line\nuser: hello world\nassistant: hi there\nuser: another question\nassistant: another answer";
        std::fs::write(tmp.path(), data).unwrap();
        let messages = parse_cursor_txt(tmp.path().to_str().unwrap());
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0].role, "user");
        assert!(messages[0].content.contains("hello world"));
        assert_eq!(messages[1].role, "assistant");
        assert_eq!(messages[2].role, "user");
        assert_eq!(messages[3].role, "assistant");
    }

    const CODEX_FIXTURE: &str = r#"{"timestamp":"2026-06-10T10:00:00.000Z","type":"session_meta","payload":{"id":"019e0000-aaaa-bbbb-cccc-000000000001","timestamp":"2026-06-10T10:00:00.000Z","cwd":"/Users/test/myproj","originator":"codex-tui","cli_version":"0.136.0","git":{"commit_hash":"abc123","branch":"feature-codex"}}}
{"timestamp":"2026-06-10T10:00:01.000Z","type":"response_item","payload":{"type":"message","role":"developer","content":[{"type":"input_text","text":"<permissions instructions>\nsandbox stuff"}]}}
{"timestamp":"2026-06-10T10:00:01.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>\n<cwd>/Users/test/myproj</cwd>\n</environment_context>"}]}}
{"timestamp":"2026-06-10T10:00:02.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"add connection pooling to the database layer"}]}}
{"timestamp":"2026-06-10T10:00:05.000Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"I'll add connection pooling using a bounded pool."}],"phase":"final_answer"}}
{"timestamp":"2026-06-10T10:00:06.000Z","type":"response_item","payload":{"type":"function_call","name":"shell","arguments":"{\"command\":[\"ls\"]}","call_id":"call_1"}}
{"timestamp":"2026-06-10T10:00:07.000Z","type":"response_item","payload":{"type":"function_call_output","call_id":"call_1","output":"src tests"}}
{"timestamp":"2026-06-10T10:00:09.000Z","type":"event_msg","payload":{"type":"token_count","info":{}}}"#;

    #[test]
    fn parse_codex_jsonl_with_fixture() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), CODEX_FIXTURE).unwrap();
        let messages = parse_codex_jsonl(tmp.path().to_str().unwrap());
        assert_eq!(
            messages.len(),
            3,
            "developer and environment_context messages should be filtered"
        );
        assert_eq!(messages[2].role, "tool");
        assert_eq!(messages[2].content, "src tests");
        assert_eq!(messages[0].role, "user");
        assert_eq!(
            messages[0].content,
            "add connection pooling to the database layer"
        );
        assert_eq!(
            messages[0].session_id,
            "019e0000-aaaa-bbbb-cccc-000000000001"
        );
        assert_eq!(messages[0].project_path, "/Users/test/myproj");
        assert_eq!(messages[0].timestamp, "2026-06-10T10:00:02.000Z");
        assert_eq!(messages[1].role, "assistant");
        assert_eq!(
            messages[1].tool_uses,
            vec!["shell".to_string()],
            "function_call tool name should attach to preceding assistant message"
        );
    }

    #[test]
    fn parse_codex_jsonl_legacy_flat_records() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let data = r#"{"id":"legacy-id","timestamp":"2025-08-01T10:00:00.000Z","instructions":null}
{"type":"message","role":"user","content":[{"type":"input_text","text":"legacy format question"}]}
{"type":"message","role":"assistant","content":[{"type":"output_text","text":"legacy format answer"}]}"#;
        std::fs::write(tmp.path(), data).unwrap();
        let messages = parse_codex_jsonl(tmp.path().to_str().unwrap());
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].content, "legacy format question");
        assert_eq!(messages[1].content, "legacy format answer");
        assert_eq!(
            messages[0].session_id, "legacy-id",
            "session id should be read from the legacy flat meta line"
        );
    }

    #[test]
    fn parse_codex_jsonl_attaches_leading_tool_calls_to_next_assistant() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let data = r#"{"timestamp":"2026-06-10T10:00:00.000Z","type":"session_meta","payload":{"id":"s1","timestamp":"2026-06-10T10:00:00.000Z","cwd":"/p"}}
{"timestamp":"2026-06-10T10:00:01.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"run the tests"}]}}
{"timestamp":"2026-06-10T10:00:02.000Z","type":"response_item","payload":{"type":"function_call","name":"shell","arguments":"{}","call_id":"c1"}}
{"timestamp":"2026-06-10T10:00:03.000Z","type":"response_item","payload":{"type":"function_call","name":"read_file","arguments":"{}","call_id":"c2"}}
{"timestamp":"2026-06-10T10:00:04.000Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"All tests pass."}]}}"#;
        std::fs::write(tmp.path(), data).unwrap();
        let messages = parse_codex_jsonl(tmp.path().to_str().unwrap());
        assert_eq!(messages.len(), 2);
        assert_eq!(
            messages[1].tool_uses,
            vec!["shell".to_string(), "read_file".to_string()],
            "tool calls made before any assistant text should attach to the next assistant message"
        );
    }

    #[test]
    fn is_codex_noise_covers_injected_wrappers() {
        for noise in [
            "<environment_context>\n<cwd>/p</cwd>",
            "<permissions instructions>\nsandbox",
            "<user_instructions>do x</user_instructions>",
            "<turn_aborted>user interrupted</turn_aborted>",
            "<goal_context>...</goal_context>",
            "<subagent_notification>done</subagent_notification>",
        ] {
            assert!(is_codex_noise(noise), "should filter: {noise}");
        }
        assert!(!is_codex_noise("fix the <div> rendering bug"));
        assert!(!is_codex_noise("plain user prompt"));
    }

    #[test]
    fn parse_codex_jsonl_nonexistent_file() {
        assert!(parse_codex_jsonl("/nonexistent/rollout.jsonl").is_empty());
    }

    #[test]
    fn cursor_first_prompt_recovers_query_after_long_preamble() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let filler = "x".repeat(500);
        let data = format!(
            concat!(
                r#"{{"role":"user","message":{{"content":[{{"type":"text","text":"<manually_attached_skills>\n{}\n</manually_attached_skills>\n<timestamp>Tuesday, Jul 21, 2026</timestamp>\n<user_query>\nreview security compliance\n</user_query>"}}]}}}}"#,
                "\n",
                r#"{{"role":"assistant","message":{{"content":[{{"type":"text","text":"On it."}}]}}}}"#
            ),
            filler
        );
        std::fs::write(tmp.path(), data).unwrap();
        assert_eq!(
            cursor_first_prompt_jsonl(tmp.path()),
            "review security compliance"
        );
    }

    #[test]
    fn cursor_first_prompt_skips_assistant_lines() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let data = concat!(
            r#"{"role":"assistant","message":{"content":[{"type":"text","text":"Thinking about the plan."}]}}"#,
            "\n",
            r#"{"role":"user","message":{"content":[{"type":"text","text":"fix the login bug"}]}}"#
        );
        std::fs::write(tmp.path(), data).unwrap();
        assert_eq!(cursor_first_prompt_jsonl(tmp.path()), "fix the login bug");
    }

    #[test]
    fn cursor_jsonl_preserves_native_timestamps_without_inventing_missing_ones() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        fs::write(tmp.path(), concat!(
            "{\"role\":\"user\",\"id\":\"u1\",\"timestamp\":\"2026-09-01T10:00:00Z\",\"message\":{\"content\":\"user prompt\"}}\n",
            "{\"role\":\"assistant\",\"timestamp\":\"invalid\",\"message\":{\"id\":\"a1\",\"createdAt\":1788307200123,\"content\":\"assistant reply\"}}\n",
            "{\"role\":\"user\",\"message\":{\"content\":\"no timestamp\"}}\n"
        )).unwrap();
        let messages = parse_cursor_jsonl(tmp.path().to_str().unwrap());
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0].uuid, "u1");
        assert_eq!(messages[0].timestamp, "2026-09-01T10:00:00Z");
        assert_eq!(messages[1].uuid, "a1");
        assert_eq!(messages[1].timestamp, "2026-09-02T00:00:00.123Z");
        assert!(messages[2].timestamp.is_empty());
        assert!(cursor_timestamp(&serde_json::json!(0)).is_empty());
        assert!(cursor_timestamp(&serde_json::json!(i64::MAX)).is_empty());
    }

    #[test]
    fn cursor_timestamps_round_trip_milliseconds_and_preserve_iso_strings() {
        for ms in [
            1,
            1788307200000,
            1788307200001,
            1788307200123,
            1788307200999,
        ] {
            let timestamp = cursor_timestamp(&serde_json::json!(ms));
            assert_eq!(
                parse_any_timestamp(&timestamp).unwrap().timestamp_millis(),
                ms
            );
        }
        assert_eq!(
            cursor_timestamp(&serde_json::json!(1788307200000i64)),
            "2026-09-02T00:00:00Z"
        );
        let iso = "2026-09-02T05:30:00.123456+05:30";
        assert_eq!(cursor_timestamp(&serde_json::json!(iso)), iso);
        for invalid in [
            Value::Null,
            serde_json::json!(-1),
            serde_json::json!(0),
            serde_json::json!(i64::MAX),
            serde_json::json!("invalid"),
        ] {
            assert!(cursor_timestamp(&invalid).is_empty());
        }
    }

    #[test]
    fn codex_first_prompt_skips_noise() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), CODEX_FIXTURE).unwrap();
        assert_eq!(
            codex_first_prompt(tmp.path()),
            "add connection pooling to the database layer"
        );
    }

    #[test]
    fn codex_first_prompt_prefers_typed_user_message_over_user_action_wrapper() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let data = r#"{"timestamp":"2026-06-10T10:00:00.000Z","type":"session_meta","payload":{"id":"s1","timestamp":"2026-06-10T10:00:00.000Z","cwd":"/p"}}
{"timestamp":"2026-06-10T10:00:01.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<user_action>\n<context>User initiated a review task.</context>\n</user_action>"}]}}
{"timestamp":"2026-06-10T10:00:02.000Z","type":"event_msg","payload":{"type":"user_message","message":"https://github.com/org/repo/pull/31","images":null}}"#;
        std::fs::write(tmp.path(), data).unwrap();
        assert_eq!(
            codex_first_prompt(tmp.path()),
            "https://github.com/org/repo/pull/31"
        );
    }

    #[test]
    fn read_codex_meta_basic() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), CODEX_FIXTURE).unwrap();
        let meta = read_codex_meta(tmp.path()).unwrap();
        assert_eq!(meta.id, "019e0000-aaaa-bbbb-cccc-000000000001");
        assert_eq!(meta.created, "2026-06-10T10:00:00.000Z");
        assert_eq!(meta.cwd, "/Users/test/myproj");
        assert_eq!(meta.branch, "feature-codex");
        assert!(!meta.is_subagent);
    }

    #[test]
    fn read_codex_meta_detects_subagent() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let data = r#"{"timestamp":"2026-06-10T10:00:00.000Z","type":"session_meta","payload":{"id":"sub-1","timestamp":"2026-06-10T10:00:00.000Z","cwd":"/p","source":{"subagent":{"parent_thread_id":"parent-1","depth":1}}}}"#;
        std::fs::write(tmp.path(), data).unwrap();
        assert!(read_codex_meta(tmp.path()).unwrap().is_subagent);
    }

    #[test]
    fn copy_session_to_dir_creates_target() {
        let tmp = tempfile::TempDir::new().unwrap();
        let src_file = tmp.path().join("test.jsonl");
        std::fs::write(&src_file, "test data").unwrap();

        let session = Session {
            source: "claude".into(),
            id: "test-id".into(),
            summary: String::new(),
            first_prompt: String::new(),
            created: String::new(),
            modified: String::new(),
            date: String::new(),
            messages: 0,
            branch: String::new(),
            project: String::new(),
            file: src_file.to_string_lossy().to_string(),
            is_sidechain: false,
            also_ide: false,
        };

        let target = tmp.path().join("target-dir");
        copy_session_to_dir(&session, &target).unwrap();
        assert!(target.join("test.jsonl").exists());
        assert_eq!(
            std::fs::read_to_string(target.join("test.jsonl")).unwrap(),
            "test data"
        );
    }

    #[test]
    fn resume_never_overwrites_a_different_transcript_or_companion() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut s = make_session("thread", "2026-12-01", "claude", "/gone", "", "");
        let src = tmp.path().join("thread.jsonl");
        s.file = src.to_string_lossy().into_owned();
        std::fs::write(&src, "old").unwrap();
        let target = tmp.path().join("new");
        std::fs::create_dir(&target).unwrap();
        let dest = target.join("thread.jsonl");
        std::fs::write(&dest, "continued").unwrap();
        assert!(copy_session_to_dir(&s, &target).is_err());
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "continued");

        std::fs::remove_file(&dest).unwrap();
        for (dir, text) in [(tmp.path(), "old"), (&target, "continued")] {
            std::fs::create_dir(dir.join("thread")).unwrap();
            std::fs::write(dir.join("thread/child"), text).unwrap();
        }
        assert!(copy_session_to_dir(&s, &target).is_err());
        assert!(!dest.exists());
        assert_eq!(
            std::fs::read_to_string(target.join("thread/child")).unwrap(),
            "continued"
        );
        std::fs::hard_link(&src, &dest).unwrap();
        copy_session_to_dir(&s, &target).unwrap();
        assert_eq!(std::fs::read_to_string(&src).unwrap(), "old");
    }

    #[test]
    fn copy_session_to_dir_copies_the_session_a_subagent_resumes_as() {
        let tmp = tempfile::TempDir::new().unwrap();
        let project = tmp.path().join("-gone-proj");
        let parent = "d3752d92-9fae-432f-9f9f-10e4066cc131";
        let subagents = project.join(parent).join("subagents");
        std::fs::create_dir_all(&subagents).unwrap();
        std::fs::write(project.join(format!("{parent}.jsonl")), "parent").unwrap();
        std::fs::write(subagents.join("agent-a1.jsonl"), "subagent").unwrap();
        let mut agent = make_session("agent-a1", "2026-10-30", "claude", "/gone", "", "");
        agent.is_sidechain = true;
        agent.file = subagents
            .join("agent-a1.jsonl")
            .to_string_lossy()
            .into_owned();

        let target = tmp.path().join("target-dir");
        copy_session_to_dir(&agent, &target).unwrap();
        assert_eq!(
            std::fs::read_to_string(target.join(format!("{parent}.jsonl"))).unwrap(),
            "parent"
        );
        assert!(
            target
                .join(parent)
                .join("subagents/agent-a1.jsonl")
                .exists()
        );
    }

    #[test]
    fn read_claude_head_extracts_cwd_branch_and_start() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let data = [
            r#"{"type":"mode","mode":"normal","sessionId":"s"}"#,
            r#"{"type":"permission-mode","permissionMode":"auto","sessionId":"s"}"#,
            r#"{"type":"user","cwd":"/Users/test/project","gitBranch":"feature-x","timestamp":"2026-11-01T19:10:00.000Z","message":{"content":"hello"}}"#,
            r#"{"type":"assistant","timestamp":"2026-11-02T08:00:00.000Z","message":{"content":"hi"}}"#,
        ]
        .join("\n");
        std::fs::write(tmp.path(), data).unwrap();
        let head = read_claude_head(tmp.path());
        assert_eq!(head.cwd.as_deref(), Some("/Users/test/project"));
        assert_eq!(head.branch.as_deref(), Some("feature-x"));
        assert_eq!(head.started.as_deref(), Some("2026-11-01T19:10:00.000Z"));
    }

    #[test]
    fn read_claude_head_no_fields() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let data = r#"{"type":"user","message":{"content":"hello"}}"#;
        std::fs::write(tmp.path(), data).unwrap();
        let head = read_claude_head(tmp.path());
        assert_eq!((head.cwd, head.branch, head.started), (None, None, None));
    }

    #[test]
    fn transcript_lines_skip_undecodable_lines_and_stop_on_read_errors() {
        let mut bytes = b"one\r\n".to_vec();
        bytes.extend_from_slice(b"\xff\xfe\n");
        bytes.extend_from_slice(b"two");
        let mut lines = TranscriptLines::new(std::io::Cursor::new(bytes));
        assert_eq!(lines.by_ref().collect::<Vec<_>>(), ["one", "two"]);
        assert!(lines.error.is_none());

        // A directory opens, then fails every read: `lines()` would spin.
        let dir = tempfile::TempDir::new().unwrap();
        let mut lines = transcript_lines(dir.path()).unwrap();
        assert_eq!(lines.by_ref().count(), 0);
        assert!(lines.error.is_some());
        assert_eq!(claude_first_prompt(dir.path()), "");
        assert!(try_parse_claude_jsonl(&dir.path().to_string_lossy(), false).is_none());
        assert!(try_parse_cursor_jsonl(&dir.path().to_string_lossy()).is_none());
    }

    #[test]
    fn iso_date_is_the_local_day() {
        let utc = "2026-10-31T19:10:00Z";
        let local = parse_any_timestamp(utc)
            .unwrap()
            .with_timezone(&chrono::Local)
            .date_naive()
            .format("%Y-%m-%d")
            .to_string();
        assert_eq!(iso_date(utc), local);
        assert_eq!(iso_date("2026-09-02"), "2026-09-02");
        assert_eq!(iso_date(""), "");
        assert_eq!(iso_date("garbage"), "");
    }

    #[test]
    fn claude_ai_title_reads_last_title_from_tail() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let mut lines =
            vec![r#"{"type":"ai-title","aiTitle":"First title","sessionId":"abc"}"#.to_string()];
        lines.extend(std::iter::repeat_n(
            r#"{"type":"assistant","message":{"role":"assistant","content":"x"}}"#.to_string(),
            50,
        ));
        lines.push(r#"{"type":"ai-title","aiTitle":"Final title","sessionId":"abc"}"#.to_string());
        std::fs::write(tmp.path(), lines.join("\n")).unwrap();
        assert_eq!(claude_ai_title(tmp.path()), Some("Final title".to_string()));
    }

    #[test]
    fn claude_ai_title_custom_title_beats_later_ai_title() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let data = [
            r#"{"type":"ai-title","aiTitle":"Auto title","sessionId":"abc"}"#,
            r#"{"type":"custom-title","customTitle":"Manual title","sessionId":"abc"}"#,
            r#"{"type":"ai-title","aiTitle":"Newer auto title","sessionId":"abc"}"#,
        ]
        .join("\n");
        std::fs::write(tmp.path(), data).unwrap();
        assert_eq!(
            claude_ai_title(tmp.path()),
            Some("Manual title".to_string())
        );
    }

    // The tail window is a deliberate tradeoff: titles more than 64KB before
    // EOF are not found during listing. These two tests pin both sides of it.
    #[test]
    fn claude_ai_title_finds_title_within_64k_tail_of_large_file() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let filler = format!(
            r#"{{"type":"assistant","message":{{"role":"assistant","content":"{}"}}}}"#,
            "x".repeat(200)
        );
        let mut lines: Vec<String> = std::iter::repeat_n(filler, 400).collect();
        lines.push(r#"{"type":"ai-title","aiTitle":"Tail title","sessionId":"abc"}"#.to_string());
        let data = lines.join("\n");
        assert!(
            data.len() > 64 * 1024,
            "fixture must exceed the tail window"
        );
        std::fs::write(tmp.path(), data).unwrap();
        assert_eq!(claude_ai_title(tmp.path()), Some("Tail title".to_string()));
    }

    #[test]
    fn claude_ai_title_misses_title_older_than_64k_tail() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let filler = format!(
            r#"{{"type":"assistant","message":{{"role":"assistant","content":"{}"}}}}"#,
            "x".repeat(200)
        );
        let mut lines =
            vec![r#"{"type":"ai-title","aiTitle":"Head title","sessionId":"abc"}"#.to_string()];
        lines.extend(std::iter::repeat_n(filler, 400));
        let data = lines.join("\n");
        assert!(
            data.len() > 64 * 1024,
            "fixture must exceed the tail window"
        );
        std::fs::write(tmp.path(), data).unwrap();
        assert_eq!(claude_ai_title(tmp.path()), None);
    }

    #[test]
    fn claude_ai_title_empty_custom_title_falls_back_to_ai_title() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let data = [
            r#"{"type":"ai-title","aiTitle":"Auto title","sessionId":"abc"}"#,
            r#"{"type":"custom-title","customTitle":"Manual title","sessionId":"abc"}"#,
            r#"{"type":"custom-title","customTitle":"","sessionId":"abc"}"#,
        ]
        .join("\n");
        std::fs::write(tmp.path(), data).unwrap();
        assert_eq!(claude_ai_title(tmp.path()), Some("Auto title".to_string()));
    }

    #[test]
    fn parse_claude_jsonl_ai_title_updates_summary() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let data = concat!(
            r#"{"type":"ai-title","aiTitle":"Old title"}"#,
            "\n",
            r#"{"type":"user","message":{"role":"user","content":"hi"}}"#,
            "\n",
            r#"{"type":"ai-title","aiTitle":"Current title"}"#,
        );
        std::fs::write(tmp.path(), data).unwrap();
        let (_, meta) = parse_claude_jsonl(tmp.path().to_str().unwrap(), true);
        assert_eq!(meta.unwrap().summary.as_deref(), Some("Current title"));
    }

    #[test]
    fn parse_claude_jsonl_custom_title_overrides_ai_title() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let data = concat!(
            r#"{"type":"ai-title","aiTitle":"Auto title"}"#,
            "\n",
            r#"{"type":"custom-title","customTitle":"Manual title"}"#,
            "\n",
            r#"{"type":"user","message":{"role":"user","content":"hi"}}"#,
        );
        std::fs::write(tmp.path(), data).unwrap();
        let (_, meta) = parse_claude_jsonl(tmp.path().to_str().unwrap(), true);
        let meta = meta.unwrap();
        assert_eq!(meta.summary.as_deref(), Some("Auto title"));
        assert_eq!(meta.custom_title.as_deref(), Some("Manual title"));
    }

    #[test]
    fn parse_claude_jsonl_empty_custom_title_clears_manual_title() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let data = concat!(
            r#"{"type":"ai-title","aiTitle":"Auto title"}"#,
            "\n",
            r#"{"type":"custom-title","customTitle":"Manual title"}"#,
            "\n",
            r#"{"type":"custom-title","customTitle":""}"#,
            "\n",
            r#"{"type":"user","message":{"role":"user","content":"hi"}}"#,
        );
        std::fs::write(tmp.path(), data).unwrap();
        let (_, meta) = parse_claude_jsonl(tmp.path().to_str().unwrap(), true);
        let meta = meta.unwrap();
        assert_eq!(meta.summary.as_deref(), Some("Auto title"));
        assert_eq!(meta.custom_title, None);
    }

    #[test]
    fn parse_codex_jsonl_skips_commentary_assistant_messages() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let data = r#"{"timestamp":"2026-06-10T10:00:00.000Z","type":"session_meta","payload":{"id":"s1","timestamp":"2026-06-10T10:00:00.000Z","cwd":"/p"}}
{"timestamp":"2026-06-10T10:00:01.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"fix the parser"}]}}
{"timestamp":"2026-06-10T10:00:02.000Z","type":"response_item","payload":{"type":"message","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"I will inspect the files first."}]}}
{"timestamp":"2026-06-10T10:00:03.000Z","type":"response_item","payload":{"type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"The parser is fixed."}]}}"#;
        std::fs::write(tmp.path(), data).unwrap();
        let messages = parse_codex_jsonl(tmp.path().to_str().unwrap());
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1].content, "The parser is fixed.");
        assert!(
            messages
                .iter()
                .all(|m| !m.content.contains("inspect the files")),
            "commentary assistant messages should not be included"
        );
    }

    #[test]
    fn parse_codex_jsonl_continues_past_invalid_utf8_lines() {
        use std::io::Write;
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let mut f = std::fs::File::create(tmp.path()).unwrap();
        writeln!(
            f,
            r#"{{"timestamp":"2026-06-10T10:00:01.000Z","type":"response_item","payload":{{"type":"message","role":"user","content":[{{"type":"input_text","text":"first prompt"}}]}}}}"#
        )
        .unwrap();
        f.write_all(b"\xff\xfe invalid utf8 line \xff\n").unwrap();
        writeln!(
            f,
            r#"{{"timestamp":"2026-06-10T10:00:03.000Z","type":"response_item","payload":{{"type":"message","role":"assistant","phase":"final_answer","content":[{{"type":"output_text","text":"answer after bad line"}}]}}}}"#
        )
        .unwrap();
        drop(f);
        let messages = parse_codex_jsonl(tmp.path().to_str().unwrap());
        assert_eq!(
            messages.len(),
            2,
            "lines after an invalid UTF-8 line must still be parsed"
        );
        assert_eq!(messages[1].content, "answer after bad line");
    }

    #[test]
    fn parse_codex_jsonl_keeps_commentary_for_turns_without_final_answer() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let data = r#"{"timestamp":"2026-06-10T10:00:00.000Z","type":"session_meta","payload":{"id":"s1","timestamp":"2026-06-10T10:00:00.000Z","cwd":"/p"}}
{"timestamp":"2026-06-10T10:00:01.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"refactor the auth module"}]}}
{"timestamp":"2026-06-10T10:00:02.000Z","type":"response_item","payload":{"type":"message","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"I found a blocker in the token refresh path."}]}}
{"timestamp":"2026-06-10T10:00:03.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<turn_aborted>user interrupted</turn_aborted>"}]}}
{"timestamp":"2026-06-10T10:00:04.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"just fix the login bug instead"}]}}
{"timestamp":"2026-06-10T10:00:05.000Z","type":"response_item","payload":{"type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"Login bug fixed."}]}}"#;
        std::fs::write(tmp.path(), data).unwrap();
        let messages = parse_codex_jsonl(tmp.path().to_str().unwrap());
        let contents: Vec<&str> = messages.iter().map(|m| m.content.as_str()).collect();
        assert!(
            contents.contains(&"I found a blocker in the token refresh path."),
            "commentary from an aborted turn (no final_answer) should be kept, got: {contents:?}"
        );
        assert!(contents.contains(&"Login bug fixed."));
    }

    #[test]
    fn parse_codex_jsonl_attaches_tools_to_turn_final_answer_after_skipped_commentary() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let data = r#"{"timestamp":"2026-06-10T10:00:00.000Z","type":"session_meta","payload":{"id":"s1","timestamp":"2026-06-10T10:00:00.000Z","cwd":"/p"}}
{"timestamp":"2026-06-10T10:00:01.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"do task A"}]}}
{"timestamp":"2026-06-10T10:00:02.000Z","type":"response_item","payload":{"type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"Task A is done."}]}}
{"timestamp":"2026-06-10T10:00:03.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>\n<cwd>/p</cwd>"}]}}
{"timestamp":"2026-06-10T10:00:04.000Z","type":"response_item","payload":{"type":"message","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"Checking the repo layout first."}]}}
{"timestamp":"2026-06-10T10:00:05.000Z","type":"response_item","payload":{"type":"function_call","name":"shell","arguments":"{\"command\":[\"ls\"]}","call_id":"call_1"}}
{"timestamp":"2026-06-10T10:00:06.000Z","type":"response_item","payload":{"type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"Task B is done."}]}}"#;
        std::fs::write(tmp.path(), data).unwrap();
        let messages = parse_codex_jsonl(tmp.path().to_str().unwrap());
        let task_a = messages
            .iter()
            .find(|m| m.content == "Task A is done.")
            .expect("turn 1 final answer present");
        let task_b = messages
            .iter()
            .find(|m| m.content.starts_with("Task B is done."))
            .expect("turn 2 final answer present");
        assert_eq!(task_b.content, "Task B is done.\n[Tool: shell] ls");
        assert!(
            task_a.tool_uses.is_empty(),
            "turn 2's tool call must not attach to turn 1's answer, got {:?}",
            task_a.tool_uses
        );
        assert_eq!(
            task_b.tool_uses,
            vec!["shell".to_string()],
            "tool call after skipped commentary should attach to the turn's final answer"
        );
    }

    #[test]
    #[ignore = "manual: requires local Claude transcript"]
    fn load_claude_sessions_populates_ai_title_summary() {
        let sessions = load_claude_sessions();
        let Some(s) = sessions.iter().find(|s| s.id.starts_with("5e081f75")) else {
            return; // transcript only exists on the machine that recorded it
        };
        assert!(
            !s.summary.is_empty(),
            "expected ai-title summary, got empty (branch={:?})",
            s.branch
        );
        assert!(!s.branch.is_empty(), "expected gitBranch from JSONL");
    }

    #[test]
    #[ignore = "manual: requires local Claude transcript"]
    fn claude_ai_title_real_session() {
        // Resolve HOME at runtime: env! would make compilation fail on any
        // host without HOME set (e.g. Windows), even though this test is
        // ignored — ignored tests are still compiled.
        let Ok(home) = std::env::var("HOME") else {
            return;
        };
        let p = std::path::PathBuf::from(home).join(
            ".claude/projects/-Users-ayushbhardwaj-Documents-GitHub-chat-history/5e081f75-04b9-4461-a805-8bfb9f8c75fc.jsonl",
        );
        let p = p.as_path();
        if !p.exists() {
            return;
        }
        assert_eq!(
            claude_ai_title(p).as_deref(),
            Some("Add Codex chat-history integrations with graceful fallbacks")
        );
    }

    #[test]
    fn parse_any_timestamp_rfc3339() {
        assert!(parse_any_timestamp("2025-01-15T10:30:00+00:00").is_some());
    }

    #[test]
    fn parse_any_timestamp_z_suffix() {
        assert!(parse_any_timestamp("2025-01-15T10:30:00Z").is_some());
    }

    #[test]
    fn parse_any_timestamp_invalid() {
        assert!(parse_any_timestamp("not-a-date").is_none());
        assert!(parse_any_timestamp("").is_none());
    }

    #[test]
    fn mtime_iso_appends_z() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let ts = mtime_iso(tmp.path()).unwrap();
        assert!(
            ts.ends_with('Z'),
            "mtime_iso should produce Z-suffixed timestamps, got: {ts}"
        );
        assert!(
            parse_any_timestamp(&ts).is_some(),
            "mtime_iso output should be parseable"
        );
    }

    #[test]
    fn system_time_iso_rejects_unrepresentable_times() {
        assert_eq!(
            system_time_iso(UNIX_EPOCH).as_deref(),
            Some("1970-01-01T00:00:00Z")
        );
        assert!(system_time_iso(UNIX_EPOCH - std::time::Duration::from_secs(1)).is_none());
        if let Some(too_late) = UNIX_EPOCH.checked_add(std::time::Duration::from_secs(
            DateTime::<Utc>::MAX_UTC.timestamp() as u64 + 1,
        )) {
            assert!(system_time_iso(too_late).is_none());
        }
    }
}
