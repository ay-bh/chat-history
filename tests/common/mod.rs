use std::process::Command;

// Fixtures supply their own HOME and optional overrides after this point.
// Never load outside stores, write a caller's cache or silently filter IDs.
pub fn isolated(bin: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut cmd = Command::new(bin);
    for key in [
        "CLAUDE_CONFIG_DIR",
        "CODEX_HOME",
        "CURSOR_USER_DIR",
        "GROK_HOME",
        "CLAUDE_CODE_SESSION_ID",
        "CODEX_THREAD_ID",
        "CURSOR_CONVERSATION_ID",
        "CHAT_HISTORY_NO_AUTO_INSTALL",
        "CHAT_HISTORY_NO_CACHE",
        "CHAT_HISTORY_CACHE_DIR",
        "CHAT_HISTORY_FALLBACK_ROOT",
        "CHAT_HISTORY_REBUILD_INDEX",
        "CHAT_HISTORY_SEARCH_ENGINE",
        "CHAT_HISTORY_SEARCH_GROUP_BY",
    ] {
        cmd.env_remove(key);
    }
    cmd
}

pub fn command(name: &str) -> assert_cmd::Command {
    assert_cmd::Command::from_std(isolated(assert_cmd::cargo::cargo_bin(name)))
}
