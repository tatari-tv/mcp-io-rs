use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use log::{debug, warn};
use serde_json::json;

use crate::McpIo;
use crate::error::{Error, Result};
use crate::register::Target;

/// The `claude` CLI binary we shell out to. Named as a const so the "run this by
/// hand" fallback message and the actual invocation can never drift.
const CLAUDE_BIN: &str = "claude";

/// The Claude config-scope flag value for a `user`/`project` [`Target`].
/// `Desktop` never reaches here (it uses the direct-write path).
fn scope(target: Target) -> &'static str {
    match target {
        Target::User => "user",
        Target::Project => "project",
        // Desktop is handled by desktop.rs and never dispatched here; treat it
        // as a programmer error rather than silently mapping it to a scope.
        Target::Desktop => unreachable!("desktop target does not use the claude CLI"),
    }
}

/// The `type` our entry declares, and the only value the ownership check accepts
/// when the field is present. Named once so the writer and the check cannot drift.
pub(crate) const STDIO: &str = "stdio";

/// The `args` our entry declares. Same reason: the ownership check compares against
/// exactly what this writer emits.
pub(crate) const SERVE_ARGS: [&str; 2] = ["mcp", "serve"];

/// The `mcpServers` entry we register: `{ "type":"stdio", "command":<abs>, "args":["mcp","serve"] }`,
/// plus an `env` object when `env` is non-empty. Verified byte-for-byte against a real
/// `claude mcp add-json` invocation (Phase 3 notes); an EMPTY `env` yields exactly that
/// checked shape (no `env` key), so an unconfigured host is unchanged. `command` is the
/// resolved absolute path to THIS build, never a $PATH guess. Deterministic env key
/// order (the source is a `BTreeMap`).
pub(crate) fn entry_json(command: &str, env: &BTreeMap<String, String>) -> serde_json::Value {
    let mut entry = json!({
        "type": STDIO,
        "command": command,
        "args": SERVE_ARGS,
    });
    if !env.is_empty() {
        let obj = env
            .iter()
            .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
            .collect();
        entry["env"] = serde_json::Value::Object(obj);
    }
    entry
}

/// The argv for `claude mcp add-json <key> <json> -s <scope>`.
fn add_json_args(key: &str, json: &str, scope: &str) -> Vec<String> {
    vec![
        "mcp".to_string(),
        "add-json".to_string(),
        key.to_string(),
        json.to_string(),
        "-s".to_string(),
        scope.to_string(),
    ]
}

/// The argv for `claude mcp remove <key> -s <scope>`.
fn remove_args(key: &str, scope: &str) -> Vec<String> {
    vec![
        "mcp".to_string(),
        "remove".to_string(),
        key.to_string(),
        "-s".to_string(),
        scope.to_string(),
    ]
}

/// Register `io.server_key` -> `current_exe()` into Claude Code config scope
/// `target` (`user` or `project`) by shelling out to `claude mcp add-json`. This
/// treats the target config (`~/.claude.json` global state, or `./.mcp.json`) as
/// OPAQUE, so no unrelated KEY is ever dropped.
///
/// The one key that is NOT protected by that opacity is our OWN: `claude mcp
/// add-json` refuses to overwrite an existing key (it exits non-zero with "already
/// exists"), so when the key is already present we `remove` it first and then add.
/// That makes a re-register an UPDATE, which is how a changed [`McpIo::env`] (or
/// command path) reaches an already-registered entry -- and it also disarms Claude's
/// own refusal for that key. The ownership guard in [`crate::register::register`]
/// runs BEFORE this and is what keeps the `remove` from deleting somebody else's
/// server that happens to share our key.
pub(crate) fn register(io: &McpIo, target: Target) -> Result<()> {
    let scope = scope(target);
    debug!(
        "claude::register: bin={} server_key={} target={target:?} scope={scope}",
        io.bin, io.server_key
    );
    let command = super::current_exe()?;
    let json = entry_json(&command, &io.env).to_string();
    if super::is_registered(io, target) {
        debug!(
            "claude::register: {} already present in {scope} scope; removing before re-add",
            io.server_key
        );
        run_claude(&remove_args(&io.server_key, scope))?;
    }
    run_claude(&add_json_args(&io.server_key, &json, scope))?;
    debug!("claude::register: registered {} in {scope} scope", io.server_key);
    Ok(())
}

/// Remove `io.server_key`'s entry from Claude Code config scope `target` via
/// `claude mcp remove`.
pub(crate) fn unregister(io: &McpIo, target: Target) -> Result<()> {
    let scope = scope(target);
    debug!(
        "claude::unregister: bin={} server_key={} target={target:?} scope={scope}",
        io.bin, io.server_key
    );
    let args = remove_args(&io.server_key, scope);
    run_claude(&args)?;
    debug!("claude::unregister: removed {} from {scope} scope", io.server_key);
    Ok(())
}

/// Run `claude <args...>`. `Command::output()` captures the child's stdout AND
/// stderr (they are NOT inherited); we re-emit both on OUR stderr so the user still
/// sees the CLI's "Added stdio MCP server ..." output while our stdout stays clean.
/// A missing `claude` binary fails LOUD with the exact command to run by hand; a
/// non-zero exit propagates as [`Error::ClaudeFailed`].
fn run_claude(args: &[String]) -> Result<()> {
    let printable = format!("{CLAUDE_BIN} {}", args.join(" "));
    debug!("run_claude: {printable}");
    let output = match Command::new(CLAUDE_BIN).args(args).output() {
        Ok(output) => output,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            warn!("run_claude: `{CLAUDE_BIN}` not found on PATH");
            return Err(Error::ClaudeMissing { command: printable });
        }
        Err(e) => return Err(Error::Io(e)),
    };
    // Surface the CLI's own output to the user (it went to captured pipes).
    if !output.stdout.is_empty() {
        eprint!("{}", String::from_utf8_lossy(&output.stdout));
    }
    if !output.stderr.is_empty() {
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
    }
    if !output.status.success() {
        let code = output
            .status
            .code()
            .map_or_else(|| "signal".to_string(), |c| c.to_string());
        warn!("run_claude: `{printable}` exited {code}");
        return Err(Error::ClaudeFailed {
            command: printable,
            code,
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
    }
    Ok(())
}

/// The path a Claude Code `target` writes to, used by `status` for READ-ONLY
/// presence detection (writes always go through the `claude` CLI above):
///   - `user`    -> see [`user_config_path`]
///   - `project` -> `./.mcp.json`
pub(crate) fn config_path(target: Target) -> Result<PathBuf> {
    match target {
        Target::User => {
            let config_dir = std::env::var("CLAUDE_CONFIG_DIR")
                .ok()
                .map(PathBuf::from)
                .and_then(|dir| {
                    if dir.is_absolute() {
                        Some(dir)
                    } else {
                        warn!(
                            "config_path: CLAUDE_CONFIG_DIR={} is not absolute; ignoring it and falling back to $HOME",
                            dir.display()
                        );
                        None
                    }
                });
            user_config_path(config_dir.as_deref(), dirs::home_dir().as_deref()).ok_or_else(|| Error::ConfigPath {
                what: "claude code user".to_string(),
            })
        }
        Target::Project => Ok(PathBuf::from(".mcp.json")),
        Target::Desktop => unreachable!("desktop target uses desktop::config_path"),
    }
}

/// The file Claude Code keeps user-scope MCP servers in, which is the file `claude mcp add-json`
/// writes. Claude Code keeps using a legacy `<config dir>/.config.json` for as long as it exists,
/// where the config dir is `$CLAUDE_CONFIG_DIR` or `~/.claude`. With no legacy file the config
/// lives in `<$CLAUDE_CONFIG_DIR or $HOME>/.claude.json`. Measured against `claude mcp add-json`
/// with an isolated `CLAUDE_CONFIG_DIR`: a dir holding `.config.json` got no `.claude.json`.
///
/// `None` when neither a config dir nor a home dir is known.
pub(crate) fn user_config_path(config_dir: Option<&Path>, home: Option<&Path>) -> Option<PathBuf> {
    let legacy_dir = config_dir
        .map(Path::to_path_buf)
        .or_else(|| home.map(|h| h.join(".claude")))?;
    let legacy = legacy_dir.join(".config.json");
    if legacy.exists() {
        return Some(legacy);
    }
    Some(config_dir.or(home)?.join(".claude.json"))
}

#[cfg(test)]
mod tests;
