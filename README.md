# chat-history

Search local conversations from Claude Code, OpenAI Codex, Cursor and Grok Build desktop. Run `ch` in your terminal or ask your coding agent to look up earlier work with the [history skill](SKILL.md).

<img src="docs/assets/usage.png" alt="Agent using chat-history to summarize past project work" width="420" />

## Install

Install the CLI and the bundled `history` skill. If you already have `ch`, run only `ch install-skill`.

```bash
cargo install chat-history --locked  # Requires Rust 1.91 or later
ch install-skill
```

Cargo installs `ch` and `chat-history` in `~/.cargo/bin` by default. Both accept the same commands. On Windows, `~` refers to `%USERPROFILE%`.

| Agent | Invoke the skill | Installed file |
|---|---|---|
| Claude Code | `/history` | `~/.claude/skills/history/SKILL.md` |
| Codex | `$history` | `~/.agents/skills/history/SKILL.md` |
| Cursor | `/history` | `~/.agents/skills/history/SKILL.md` |

The CLI also installs the skill on first use and refreshes managed copies on upgrades. It leaves local edits alone. Set `CHAT_HISTORY_NO_AUTO_INSTALL=1` to skip automatic installation and updates.

To choose a different skill name, run `ch install-skill --name past-chats`. The deprecated `/chat-history` shortcut (`$chat-history` in Codex) goes away in 1.0. Run `ch install-skill --remove-old-name` to remove it now.

## Usage

### Find a conversation

```bash
ch -L                                      # Current directory and its subdirectories
ch --from yesterday --to yesterday -s      # Sessions from yesterday only
ch search "auth error" --compact -L        # One line per hit in this workspace
ch search "timeout" --scope errors --json  # Structured results for scripts
ch search "auth" --source grok-desktop
ch inspect --last                          # Summarize the most recent session
ch view --last --plain --tail 6
```

Use the short ID from a listing or search result. If a compact result shows `#42`, pass `42` to `--around` to read that message with two messages on either side. Replace the sample IDs below with your own.

```bash
ch view 6b1094cd --around 42 --plain
ch view 6b1094cd --grep "cloudflare|dns" --max-chars 600 --head 12 --plain
ch view 6b1094cd --role user --plain
ch view 6b1094cd --tools
ch inspect 6b1094cd 0f9b82b1 --brief
ch export 6b1094cd -o session.md
ch find 6b1094cd
ch resume 6b1094cd
```

The `Accomplishments` section of `inspect` shows how recent turns ended. Each entry quotes the first informative sentence of the turn's closing reply. Use `--brief` to compare requests and outcomes across sessions. The file list includes files the agent read as well as files it edited.

`find` prints the file path. Use `resume` to reopen a session in Claude Code or Codex. Cursor Agent needs a CLI store and the original workspace. For IDE-only chats and Grok Build desktop, `resume` prints the title and workspace so you can reopen the chat in the app.

### Narrowing scope

Filters apply to listings, search and `--last`. When you pass an ID directly to `view`, `inspect`, `export`, `resume` or `find`, the CLI skips these filters. Subagents stay hidden in both cases unless you pass `--sidechains`.

| Option | Effect |
|---|---|
| `--source cursor-ide` | Show only chats from the [selected source](#data-sources). |
| `--project chat-history` | Match part of a project path. Takes precedence over `-L`. |
| `--branch feature-xyz` | Match part of a Git branch name. |
| `-k auth` | Match the summary, first prompt, branch or project path. Use `search` for transcript text. |
| `--from "3 days ago" --to today` | Include sessions that started or were last active in this range of local dates. |
| `-v` | Show full IDs and paths in listings. |

`--from today` selects sessions that started or were last active since local midnight. `ch search "auth" --timeframe today` looks for messages from the past 24 hours.

### Search results

Search matches whole words and prefixes. See [Search architecture](docs/search-architecture.md#query-and-ranking) for ranking details.

By default, search groups hits by conversation. Use `--group-by message` for individual hits. Search skips the conversation it runs in unless you search for its full session UUID.

For scripts, `search` and `view` support `--json`. The [output reference](docs/output.md) explains how to open a match using its `session_id` and `ordinal`.

Run `ch --help` or `ch search --help` for the full list of options.

## Data sources

| `--source` | Default location |
|---|---|
| `claude` | `~/.claude/projects/*/*.jsonl` and legacy `sessions-index.json` files |
| `codex` | `~/.codex/sessions/YYYY/MM/DD/` and `~/.codex/archived_sessions/`, including `rollout-*.jsonl.zst` |
| `cursor` or `cursor-agent` | `~/.cursor/projects/*/agent-transcripts/` and CLI stores in `~/.cursor/chats/*/*/` |
| `cursor-ide` | `.../Cursor/User/globalStorage/state.vscdb` |
| `grok-desktop` | `~/.grok/agent-host-daemon/sessions/<id>/{meta.json,session.sqlite}` |

For custom locations, set `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `CURSOR_USER_DIR` (the Cursor `User` directory) or `GROK_HOME`.

The CLI reads local transcripts. If an agent deletes a transcript, it disappears from `ch` too. Claude Code removes inactive transcripts after 30 days by default. To keep them longer, increase `cleanupPeriodDays` in `~/.claude/settings.json`.

Cursor chats marked `[metadata only]` support title search, `find` and `resume`. To register new Cursor IDE transcripts outside the default directories, [configure the optional Cursor hook](docs/cursor-hook.md).

### Grok Build desktop

`ch` reads chats started in the Agents Window. Grok terminal sessions and desktop continuations of migrated chats are unsupported.

When Grok and Cursor save the same chat, `ch` lists it once under `grok-desktop`. The Cursor copy remains available under its own source if the Grok database is empty or unreadable.

An unreadable Grok subagent registry hides all Grok desktop chats and triggers a warning. Pass `--sidechains` to include them.

## Cache and privacy

The search index in `~/.chat-history/cache` contains message text. Keep this directory private. Set `CHAT_HISTORY_CACHE_DIR` to move both the metadata cache and the search index, or `CHAT_HISTORY_NO_CACHE=1` to bypass both.

If a warning says recent changes may be missing, retry later or run `ch search "auth" --no-cache` to build the search index in memory. For a single search, `--cache-dir PATH` sets the directory for the search index alone.

### Running inside agent sandboxes

To share the default cache across runs, allow writes to `~/.chat-history`.

| Tool | Setting |
|---|---|
| Codex | In `~/.codex/config.toml`, set `writable_roots = ["~/.chat-history"]` under `[sandbox_workspace_write]`. |
| Claude Code | In `~/.claude/settings.json`, use `"sandbox": {"filesystem": {"allowWrite": ["~/.chat-history"]}}`. |
| Cursor | In `~/.cursor/sandbox.json`, use `"additionalReadwritePaths": ["/home/you/.chat-history"]` with your absolute path. |

## Build from source

```bash
git clone https://github.com/ay-bh/chat-history.git
cd chat-history
cargo install --path . --locked
ch install-skill
```

## Credits

The original search implementation drew on [claude-historian-mcp](https://github.com/Vvkmnn/claude-historian-mcp), [claude-history](https://github.com/raine/claude-history) and [search-sessions](https://github.com/sinzin91/search-sessions). [CASS](https://github.com/Dicklesworthstone/coding_agent_session_search) informed the current search architecture. [cursor-history](https://github.com/S2thend/cursor-history) inspired the Cursor transcript parser.

## License

[MIT](LICENSE)
