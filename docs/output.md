# CLI output

Use `ch search "auth error" --json` to find a session and `ch view 6b1094cd --around 42 --json` to read a match in context. Replace the sample ID and message number with `session_id` and `ordinal` from the search result.

## Search

`search --json` returns the original `query`, the number of returned rows in `count` and a `results` array.

| Result field | Meaning |
|---|---|
| `session_id` | Full ID accepted by `view`, `inspect` and other session commands. |
| `source` | Source of the stored conversation. See [Cursor](#cursor) for sessions present in both stores. |
| `also_ide` | The Cursor transcript also has an IDE entry. |
| `metadata_only` | The Cursor CLI store has no readable transcript. |
| `date` | Session date. Use `timestamp` for the individual match. |
| `summary`, `project` | Session title or summary and project path. |
| `additional_matches` | Other hits in the same conversation. |

The top hit appears directly on the result. Each entry in `additional_matches` has the same match fields.

| Match field | Meaning |
|---|---|
| `score` | Relevance within this query. |
| `role` | `user`, `assistant` or `tool`. |
| `ordinal` | Zero-based message number, or `null` for a title or first-prompt match. |
| `timestamp` | Time associated with the match, when available. |
| `snippet` | Excerpt around the match. |
| `tools`, `files` | Tool names and files referenced by the message. |

By default, BM25 returns the strongest hit per conversation and up to two additional matches. With `--group-by message` each hit gets a row, up to three per conversation. `--limit` counts rows and defaults to 15. Set `CHAT_HISTORY_SEARCH_GROUP_BY` to `session` or `message` to change the default. An explicit `--group-by` takes precedence.

`--scope similar` ranks user messages by word overlap and defaults to message rows. Other scopes are `all`, `errors`, `tools` and `files`.

`--timeframe` skips untimestamped messages and first-prompt previews. Title matches use session activity. A full UUID can match either a message timestamp or session activity. Search identifies the calling conversation through `CLAUDE_CODE_SESSION_ID`, `CODEX_THREAD_ID` or `CURSOR_CONVERSATION_ID`. Clear the corresponding variable for one command to include that conversation in a text search.

## View

Pass either a session ID or `--last` to `ch view`. Passing both exits with code 2. Use `--tail N` to read the last N messages in a specific session.

`view --json` returns `session_id`, `source`, `project`, `message_count` and `messages`. The count covers the full transcript. The array contains only the selected messages. An unmatched `--grep` returns an empty array.

Each message retains its original `ordinal`, `role` and `timestamp`. The `content` field holds the message text and `tools` lists tool calls. The `truncated` flag is true when `--max-chars` shortened the content. Use `--role user,assistant` to omit tool output.

## Source details

### Claude Code

When a resumed session has copies in several project folders, an ID lookup prefers the copy in the current workspace, then the most recent copy. The CLI prints the chosen path and alternatives on stderr. If the copies have different replies, a search hit's message number can refer to different text in the selected copy.

Titles come from `ai-title` or `custom-title` records when available. Pass `--sidechains` to include transcripts under `<session>/subagents/`.

### Codex

Titles come from `state_*.sqlite`. Each continuation page has its own ID. Completed turns show the final answer and omit commentary. Interrupted turns keep the commentary.

### Cursor

A Cursor Agent chat with both a transcript and an IDE entry appears once in search as `cursor-ide`. For these pairs, JSON reports `"source": "cursor"` and `"also_ide": true`. Cursor stores subagent transcripts under `agent-transcripts/*/subagents/`.

### Grok Build desktop

Cursor subagent flags also apply to matching Grok sessions. If the Cursor database is unreadable, the CLI can miss flags stored only there.

Session dates come from desktop metadata. Each turn uses the minute-level `<timestamp>` in its prompt. The reader strips recognized desktop context such as rules and tool lists while preserving markup you typed.
