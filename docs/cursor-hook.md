# Register Cursor transcripts outside the default directories

Use the [Cursor stop hook](https://cursor.com/docs/hooks) if Cursor saves new IDE transcripts outside the [default locations](../README.md#data-sources). The hook cannot backfill old chats or cloud history.

Add the command below to the `hooks.stop` array in `~/.cursor/hooks.json`. If the file does not exist, create it with this content.

```json
{
  "version": 1,
  "hooks": {
    "stop": [{ "command": "chat-history cursor-hook" }]
  }
}
```

Cursor must be able to find `chat-history` on its `PATH`. If necessary, use the full path to the executable in `command`.

The hook records conversation IDs, transcript paths, workspace roots, model identifiers and the Cursor version in `~/.chat-history/cursor-hooks.db`. It excludes prompts, tool output and email. When Cursor sends no transcript path, the hook records nothing.
