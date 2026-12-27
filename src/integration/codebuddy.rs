//! Native CodeBuddy Code integration.
//!
//! CodeBuddy Code reads Claude-compatible hooks from `settings.json`, so Herdr
//! owns one managed `SessionStart` hook script and registers one hook group in
//! that file. The hook reports only the session identity of the pane's
//! CodeBuddy process through `herdr pane report-agent-session`; agent state
//! stays with screen detection and nothing else from the payload is read.
//!
//! The `herdr-codebuddy-bridge` plugin reports full agent state for the same
//! agent through its own reporter copy. Two integrations driving one pane would
//! disagree about agent identity, so a native install refuses to run while that
//! reporter is present and [`status`] reports the reason.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use jsonc_parser::ast::{Array as AstArray, Object as AstObject, Value as AstValue};
use jsonc_parser::common::Ranged;
use jsonc_parser::cst::{CstInputValue, CstNode, CstObject, CstRootNode};
use jsonc_parser::{json, parse_to_ast, CollectOptions, ParseOptions};
use serde_json::{json as serde_json_value, Map, Value};

use super::command::{hook_command, legacy_bash_hook_command};
use super::config_edit::{
    ensure_hooks_object, hooks_object_if_present, is_matching_command_hook, push_unique_command,
};
use super::config_file::{check_config_targets, write_config};
use super::file_ops::remove_file_if_exists;
use super::registry::parse_integration_version;
use super::targets::{
    prepare_letta_install_file, publish_letta_install_file, rollback_letta_install_file,
};
use super::IntegrationStatusKind;

const CONFIG_DIR_ENV_VAR: &str = "CODEBUDDY_CONFIG_DIR";
const INTEGRATION_ID: &str = "codebuddy";
const INTEGRATION_ID_MARKER: &str = "HERDR_INTEGRATION_ID=";
const INTEGRATION_VERSION: u32 = 1;
const SETTINGS_FILE_NAME: &str = "settings.json";
const LOCK_FILE_NAME: &str = ".herdr-codebuddy.lock";
const SESSION_START_EVENT: &str = "SessionStart";
/// SessionStart sources that replace the session shown in the pane. The matcher
/// keeps CodeBuddy from starting the hook for other sources; the hook script
/// forwards the same allowlist as `--session-start-source`.
const SESSION_START_MATCHER: &str = "^(startup|resume|clear)$";
const HOOK_TIMEOUT_SEC: u64 = 10;
const HOOK_INSTALL_NAME: &str = if cfg!(windows) {
    "herdr-agent-session.ps1"
} else {
    "herdr-agent-session.sh"
};
const HOOK_ASSET: &str = if cfg!(windows) {
    include_str!("assets/codebuddy/herdr-agent-session.ps1")
} else {
    include_str!("assets/codebuddy/herdr-agent-session.sh")
};
const BRIDGE_PLUGIN_NAME: &str = "herdr-codebuddy-bridge";
const BRIDGE_REPORTER_FILE_NAME: &str = "herdr_agent_state.js";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Status {
    pub(crate) state: IntegrationStatusKind,
    pub(crate) available: bool,
    /// Set only when [`install`] must refuse to change anything.
    pub(crate) reason: Option<String>,
}

// The script and settings are published separately. A competing Herdr
// process must not remove the script during publication or rollback.
// Keep the empty lock file in place so all contenders lock the same file.
fn lock_mutation(dir: &Path) -> io::Result<fs::File> {
    let path = dir.join(LOCK_FILE_NAME);
    if path.is_symlink() {
        return Err(io::Error::other("refusing a symlinked CodeBuddy lock"));
    }
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(fs::TryLockError::WouldBlock) => Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "a CodeBuddy integration change is already in progress. Check status before retrying",
        )),
        Err(fs::TryLockError::Error(err)) => Err(err),
    }
}

// On subsequent runs acquire the lock before inspecting recovery files.
// A Windows writer briefly creates those files even on a successful edit.
// On first use defer creating the lock until preflight accepts the change.
fn preflight(dir: &Path) -> io::Result<Option<fs::File>> {
    let lock = dir
        .join(LOCK_FILE_NAME)
        .try_exists()?
        .then(|| lock_mutation(dir))
        .transpose()?;
    check_config_targets(dir, &[SETTINGS_FILE_NAME])?;
    Ok(lock)
}

pub(crate) fn install() -> io::Result<Vec<String>> {
    let dir = codebuddy_dir()?;
    let lock = preflight(&dir)?;
    if !dir.is_dir() {
        return Err(io::Error::other(format!(
            "codebuddy code config directory not found at {}. install codebuddy code first",
            dir.display()
        )));
    }

    let hooks_dir = dir.join("hooks");
    let hook_path = hooks_dir.join(HOOK_INSTALL_NAME);
    let settings_path = dir.join(SETTINGS_FILE_NAME);

    // Every validation runs before any file changes: an unparseable settings
    // file or a present bridge reporter must leave the install untouched.
    let existing_settings = read_settings(&settings_path)?;
    if let Some(reason) = bridge_block_reason(&dir, existing_settings.as_deref()) {
        return Err(io::Error::other(reason));
    }
    let updated_settings = install_settings(
        existing_settings.as_deref().unwrap_or("{}"),
        &settings_path,
        &hook_path,
    )?;
    ensure_hook_file_owned(&hook_path)?;

    let _lock = lock.map_or_else(|| lock_mutation(&dir), Ok)?;
    // Preflight is read-only so invalid configurations stay untouched.
    // Another writer might have finished between preflight and the lock.
    ensure_settings_unchanged(&settings_path, existing_settings.as_deref(), "install")?;
    ensure_hook_file_owned(&hook_path)?;
    fs::create_dir_all(&hooks_dir)?;
    publish_install(
        &hook_path,
        &settings_path,
        existing_settings.as_deref(),
        &updated_settings,
    )?;

    Ok(vec![
        format!(
            "installed {INTEGRATION_ID} integration hook to {}",
            hook_path.display()
        ),
        format!(
            "ensured {INTEGRATION_ID} settings at {}",
            settings_path.display()
        ),
    ])
}

pub(crate) fn uninstall() -> io::Result<Vec<String>> {
    let dir = codebuddy_dir()?;
    let lock = preflight(&dir)?;
    let hook_path = dir.join("hooks").join(HOOK_INSTALL_NAME);
    let settings_path = dir.join(SETTINGS_FILE_NAME);
    ensure_hook_file_owned(&hook_path)?;
    let existing = read_settings(&settings_path)?;
    let updated = existing
        .as_deref()
        .map(|text| uninstall_settings(text, &settings_path, &hook_path))
        .transpose()?;
    let updated_settings = updated != existing;
    let removed_hook_file = if updated_settings || hook_path.try_exists()? {
        let _lock = lock.map_or_else(|| lock_mutation(&dir), Ok)?;
        ensure_hook_file_owned(&hook_path)?;
        update_settings(
            &settings_path,
            existing.as_deref(),
            updated.as_deref(),
            "uninstall",
        )?;
        remove_file_if_exists(&hook_path)?
    } else {
        false
    };
    let settings_message = if updated_settings {
        format!(
            "removed herdr {INTEGRATION_ID} hook entries from {}",
            settings_path.display()
        )
    } else {
        format!(
            "no herdr {INTEGRATION_ID} hook entry found in {}",
            settings_path.display()
        )
    };
    let hook_message = if removed_hook_file {
        format!("removed {INTEGRATION_ID} hook at {}", hook_path.display())
    } else {
        format!("no {INTEGRATION_ID} hook found at {}", hook_path.display())
    };

    Ok(vec![hook_message, settings_message])
}

pub(crate) fn status() -> Status {
    let dir = match codebuddy_dir() {
        Ok(dir) => dir,
        Err(err) => {
            return Status {
                state: IntegrationStatusKind::NotInstalled,
                available: false,
                reason: Some(err.to_string()),
            };
        }
    };
    status_in(&dir)
}

fn status_in(dir: &Path) -> Status {
    let hook_path = dir.join("hooks").join(HOOK_INSTALL_NAME);
    let settings_path = dir.join(SETTINGS_FILE_NAME);

    let hook_issue = match hook_file_issue(&hook_path) {
        Ok(issue) => issue,
        Err(err) => {
            return Status {
                state: IntegrationStatusKind::Outdated,
                available: is_available(dir, IntegrationStatusKind::Outdated),
                reason: Some(err.to_string()),
            };
        }
    };
    let installed_version = if hook_issue.is_none() {
        fs::read_to_string(&hook_path)
            .ok()
            .and_then(|content| parse_integration_version(&content))
    } else {
        None
    };
    let hook_exists = fs::symlink_metadata(&hook_path).is_ok();
    let mut state = if hook_issue.is_some() {
        IntegrationStatusKind::Outdated
    } else {
        match installed_version {
            Some(version) if version >= INTEGRATION_VERSION => IntegrationStatusKind::Current,
            Some(_) => IntegrationStatusKind::Outdated,
            None if hook_exists => IntegrationStatusKind::Outdated,
            None => IntegrationStatusKind::NotInstalled,
        }
    };
    let mut reason = hook_issue;

    let settings = match read_settings(&settings_path) {
        Ok(settings) => settings,
        Err(err) => {
            return Status {
                state,
                available: is_available(dir, state),
                reason: reason.or_else(|| Some(err.to_string())),
            };
        }
    };
    if reason.is_none() {
        reason = bridge_block_reason(dir, settings.as_deref());
    }

    // CodeBuddy only runs the hook while `settings.json` registers it, so a
    // current script with a missing, stale, or dangling registration is a
    // nonfunctional install: report it as outdated so a reinstall repairs it.
    let registered = settings.as_deref().map_or(Ok(false), |content| {
        settings_registered(content, &settings_path, &hook_path)
    });
    match registered {
        Ok(true) if state == IntegrationStatusKind::NotInstalled => {
            state = IntegrationStatusKind::Outdated;
        }
        Ok(false) if state != IntegrationStatusKind::NotInstalled => {
            state = IntegrationStatusKind::Outdated;
        }
        // A registration that cannot be read cannot be trusted either; a
        // reinstall repairs it once the file is fixed by hand.
        Err(err) => {
            if state != IntegrationStatusKind::NotInstalled {
                state = IntegrationStatusKind::Outdated;
            }
            if reason.is_none() {
                reason = Some(err.to_string());
            }
        }
        _ => {}
    }

    Status {
        state,
        available: is_available(dir, state),
        reason,
    }
}

fn is_available(dir: &Path, state: IntegrationStatusKind) -> bool {
    state != IntegrationStatusKind::NotInstalled || dir.is_dir()
}

fn codebuddy_dir() -> io::Result<PathBuf> {
    super::env::config_dir_from_env_or_home(CONFIG_DIR_ENV_VAR, &[".codebuddy"])
}

fn read_settings(settings_path: &Path) -> io::Result<Option<String>> {
    match fs::read_to_string(settings_path) {
        Ok(content) => Ok(Some(content)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HookOwnership {
    Owned,
    Foreign,
    Ambiguous,
}

fn ensure_hook_file_owned(hook_path: &Path) -> io::Result<()> {
    match hook_file_issue(hook_path)? {
        Some(reason) => Err(io::Error::other(reason)),
        None => Ok(()),
    }
}

fn hook_file_issue(hook_path: &Path) -> io::Result<Option<String>> {
    let metadata = match fs::symlink_metadata(hook_path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    if metadata.file_type().is_symlink() {
        return Ok(Some(format!(
            "codebuddy hook path {} is a symlink (symbolic link); refusing to modify it",
            hook_path.display()
        )));
    }
    if !metadata.is_file() {
        return Ok(Some(format!(
            "codebuddy hook path {} is not a regular file; refusing to modify it",
            hook_path.display()
        )));
    }
    let bytes = fs::read(hook_path)?;
    let Ok(content) = String::from_utf8(bytes) else {
        return Ok(Some(format!(
            "codebuddy hook path {} is a foreign file that is not valid UTF-8; refusing to replace or remove it",
            hook_path.display()
        )));
    };
    match hook_ownership(&content) {
        HookOwnership::Owned => Ok(None),
        HookOwnership::Foreign => Ok(Some(format!(
            "codebuddy hook path {} is a foreign file without {INTEGRATION_ID_MARKER}{INTEGRATION_ID}; refusing to replace or remove it",
            hook_path.display()
        ))),
        HookOwnership::Ambiguous => Ok(Some(format!(
            "codebuddy hook path {} is an ambiguous foreign file with conflicting {INTEGRATION_ID_MARKER} markers (expected {INTEGRATION_ID_MARKER}{INTEGRATION_ID}); refusing to replace or remove it",
            hook_path.display()
        ))),
    }
}

fn hook_ownership(content: &str) -> HookOwnership {
    let mut ids = Vec::new();
    for line in content.lines() {
        let marker_line = line
            .trim()
            .trim_start_matches('/')
            .trim_start_matches('#')
            .trim();
        if let Some(id) = marker_line.strip_prefix(INTEGRATION_ID_MARKER) {
            ids.push(id.trim());
        }
    }
    match ids.as_slice() {
        [] => HookOwnership::Foreign,
        [id] if *id == INTEGRATION_ID => HookOwnership::Owned,
        [_] => HookOwnership::Foreign,
        _ => HookOwnership::Ambiguous,
    }
}

fn cleanup_install_artifact(path: &Path) {
    if let Err(err) = remove_file_if_exists(path) {
        tracing::warn!(path = %path.display(), %err, "failed to remove codebuddy install artifact");
    }
}

fn combine_install_errors(primary: io::Error, rollback: io::Result<()>) -> io::Error {
    match rollback {
        Ok(()) => primary,
        Err(rollback_err) => io::Error::new(
            primary.kind(),
            format!("{primary}; rollback failed: {rollback_err}"),
        ),
    }
}

fn publish_install(
    hook_path: &Path,
    settings_path: &Path,
    original: Option<&str>,
    updated: &str,
) -> io::Result<()> {
    let (staged, backup) =
        prepare_letta_install_file(hook_path, HOOK_ASSET.as_bytes(), true, false)?;
    let had_original = publish_letta_install_file(hook_path, &staged, &backup)
        .inspect_err(|_| cleanup_install_artifact(&staged))?;
    if let Err(err) = update_settings(settings_path, original, Some(updated), "install") {
        // Windows can report a backup cleanup error after committing the
        // settings. Do not roll back the script they now reference.
        if original != Some(updated)
            && fs::read(settings_path).is_ok_and(|bytes| bytes == updated.as_bytes())
        {
            if had_original {
                cleanup_install_artifact(&backup);
            }
            return Err(err);
        }
        return Err(combine_install_errors(
            err,
            rollback_letta_install_file(hook_path, &backup, had_original),
        ));
    }
    if had_original {
        cleanup_install_artifact(&backup);
    }
    Ok(())
}

fn ensure_settings_unchanged(path: &Path, original: Option<&str>, action: &str) -> io::Result<()> {
    if read_settings(path)?.as_deref() != original {
        return Err(io::Error::other(format!(
            "codebuddy settings at {} changed during {action}; retry the {action}",
            path.display()
        )));
    }
    Ok(())
}

fn update_settings(
    path: &Path,
    original: Option<&str>,
    updated: Option<&str>,
    action: &str,
) -> io::Result<()> {
    ensure_settings_unchanged(path, original, action)?;
    // The managed script may be replaced. User settings need the shared
    // config writer to follow symlinks and preserve permissions and ACLs.
    if let Some(updated) = updated.filter(|text| original != Some(*text)) {
        write_config(path, updated)?;
    }
    Ok(())
}

fn bridge_reporter_path(dir: &Path) -> PathBuf {
    dir.join(BRIDGE_PLUGIN_NAME)
        .join("hooks")
        .join(BRIDGE_REPORTER_FILE_NAME)
}

fn bridge_hook_event(settings_content: Option<&str>) -> Option<String> {
    let settings = serde_json::from_str::<Value>(settings_content?).ok()?;
    bridge_hook_commands(&settings)
        .into_iter()
        .next()
        .map(|(event, _command)| event)
}

/// Why a native install must refuse to run, or `None` when nothing blocks it.
/// Diagnostics keep the plugin and event names but never a third-party command
/// or path.
fn bridge_block_reason(dir: &Path, settings_content: Option<&str>) -> Option<String> {
    let evidence = if let Some(event) = bridge_hook_event(settings_content) {
        format!("hook for {event}")
    } else if bridge_reporter_path(dir).is_file() {
        "reporter".to_string()
    } else {
        return None;
    };
    Some(format!(
        "{BRIDGE_PLUGIN_NAME} {evidence} conflict; remove hooks before installing"
    ))
}

/// Hook commands in `settings` that run the bridge reporter, as
/// `(event, command)`. The bridge deploys its reporter under a
/// `herdr-codebuddy-bridge` directory and points every event at that copy.
fn bridge_hook_commands(settings: &Value) -> Vec<(String, String)> {
    let mut commands = Vec::new();
    let Some(hooks) = settings.get("hooks").and_then(Value::as_object) else {
        return commands;
    };
    for (event, groups) in hooks {
        let Some(groups) = groups.as_array() else {
            continue;
        };
        for group in groups {
            let Some(group_hooks) = group.get("hooks").and_then(Value::as_array) else {
                continue;
            };
            for hook in group_hooks {
                let Some(command) = hook.get("command").and_then(Value::as_str) else {
                    continue;
                };
                if is_bridge_reporter_command(command) {
                    commands.push((event.clone(), command.to_string()));
                }
            }
        }
    }
    commands
}

fn is_bridge_reporter_command(command: &str) -> bool {
    let normalized = command.replace('\\', "/");
    normalized.contains(BRIDGE_PLUGIN_NAME) && normalized.contains(BRIDGE_REPORTER_FILE_NAME)
}

/// Every command string an earlier install of this integration may have
/// registered for the hook script, regardless of platform or action argument.
fn owned_commands(hook_path: &Path) -> Vec<String> {
    let mut commands = Vec::new();
    for action in [None, Some("session")] {
        push_unique_command(&mut commands, hook_command(hook_path, action));
        push_unique_command(&mut commands, legacy_bash_hook_command(hook_path, action));
    }
    commands
}

fn canonical_hook_value(hook_path: &Path) -> Value {
    serde_json_value!({
        "matcher": SESSION_START_MATCHER,
        "hooks": [{
            "type": "command",
            "command": hook_command(hook_path, Some("session")),
            "timeout": HOOK_TIMEOUT_SEC,
        }],
    })
}

fn canonical_hook_json(hook_path: &Path) -> io::Result<String> {
    let command = serde_json::to_string(&hook_command(hook_path, Some("session")))?;
    Ok(format!(
        "{{\"matcher\":\"{SESSION_START_MATCHER}\",\"hooks\":[{{\"type\":\"command\",\"command\":{command},\"timeout\":{HOOK_TIMEOUT_SEC}}}]}}"
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsEdit {
    Install,
    Uninstall,
}

fn install_settings(content: &str, settings_path: &Path, hook_path: &Path) -> io::Result<String> {
    let original = parse_value(content, settings_path)?;
    parse_settings_cst(content, settings_path)?;
    validate_hooks_shape(&original, settings_path)?;
    let mut desired = original.clone();
    let hooks = ensure_hooks_object(
        &mut desired,
        settings_path,
        "codebuddy settings",
        "codebuddy settings hooks",
    )?;
    let canonical = canonical_hook_value(hook_path);
    let (_, canonical_preserved) = remove_owned_groups(hooks, hook_path, Some(&canonical))?;
    if !canonical_preserved {
        let entries = hooks
            .entry(SESSION_START_EVENT)
            .or_insert_with(|| Value::Array(Vec::new()));
        entries
            .as_array_mut()
            .ok_or_else(|| {
                io::Error::other(format!(
                    "codebuddy settings hook entries for {SESSION_START_EVENT} must be an array"
                ))
            })?
            .push(canonical);
    }
    if desired == original {
        return Ok(content.to_string());
    }
    rewrite(
        content,
        settings_path,
        hook_path,
        SettingsEdit::Install,
        &desired,
    )
}

fn uninstall_settings(content: &str, settings_path: &Path, hook_path: &Path) -> io::Result<String> {
    let original = parse_value(content, settings_path)?;
    parse_settings_cst(content, settings_path)?;
    validate_hooks_shape(&original, settings_path)?;
    let mut desired = original.clone();
    let mut removed = false;
    if let Some(hooks) = hooks_object_if_present(
        &mut desired,
        settings_path,
        "codebuddy settings",
        "codebuddy settings hooks",
    )? {
        let (removed_now, _) = remove_owned_groups(hooks, hook_path, None)?;
        removed = removed_now;
    }
    if !removed {
        return Ok(content.to_string());
    }
    rewrite(
        content,
        settings_path,
        hook_path,
        SettingsEdit::Uninstall,
        &desired,
    )
}

/// Whether `content` registers exactly the canonical Herdr group. `Ok(false)`
/// means the registration is missing or stale; `Err` means the file is
/// malformed and must be fixed by hand before Herdr touches it.
fn settings_registered(content: &str, settings_path: &Path, hook_path: &Path) -> io::Result<bool> {
    parse_settings_cst(content, settings_path)?;
    let settings = parse_value(content, settings_path)?;
    validate_hooks_shape(&settings, settings_path)?;
    let canonical = canonical_hook_value(hook_path);
    let commands = owned_commands(hook_path);
    let mut registered = false;
    for entry in session_start_entries(&settings, settings_path)? {
        if entry == &canonical {
            if registered {
                return Ok(false);
            }
            registered = true;
            continue;
        }
        let stale = entry
            .get("hooks")
            .and_then(Value::as_array)
            .is_some_and(|hooks| {
                hooks.iter().any(|hook| {
                    commands
                        .iter()
                        .any(|command| is_matching_command_hook(hook, command))
                })
            });
        if stale {
            return Ok(false);
        }
    }
    Ok(registered)
}

fn session_start_entries<'a>(settings: &'a Value, settings_path: &Path) -> io::Result<&'a [Value]> {
    let Some(hooks) = settings.get("hooks") else {
        return Ok(&[]);
    };
    let hooks = hooks.as_object().ok_or_else(|| {
        io::Error::other(format!(
            "codebuddy settings hooks at {} must be a JSON object",
            settings_path.display()
        ))
    })?;
    match hooks.get(SESSION_START_EVENT) {
        Some(entries) => entries.as_array().map(Vec::as_slice).ok_or_else(|| {
            io::Error::other(format!(
                "codebuddy settings hook entries for {SESSION_START_EVENT} must be an array"
            ))
        }),
        None => Ok(&[]),
    }
}

fn validate_hooks_shape(settings: &Value, settings_path: &Path) -> io::Result<()> {
    let Some(hooks) = settings.get("hooks") else {
        return Ok(());
    };
    let hooks = hooks.as_object().ok_or_else(|| {
        io::Error::other(format!(
            "codebuddy settings hooks at {} must be a JSON object",
            settings_path.display()
        ))
    })?;
    for (event, entries) in hooks {
        let entries = entries.as_array().ok_or_else(|| {
            io::Error::other(format!(
                "codebuddy settings hook entries for {event} must be an array"
            ))
        })?;
        for entry in entries {
            let group = entry.as_object().ok_or_else(|| {
                io::Error::other(format!(
                    "codebuddy settings {event} hook group at {} must be a JSON object",
                    settings_path.display()
                ))
            })?;
            let group_hooks = group.get("hooks").ok_or_else(|| {
                io::Error::other(format!(
                    "codebuddy settings {event} hook group at {} must contain a hooks array",
                    settings_path.display()
                ))
            })?;
            let group_hooks = group_hooks.as_array().ok_or_else(|| {
                io::Error::other(format!(
                    "codebuddy settings {event} hook group hooks at {} must be an array",
                    settings_path.display()
                ))
            })?;
            for hook in group_hooks {
                if !hook.is_object() {
                    return Err(io::Error::other(format!(
                        "codebuddy settings {event} hook at {} must be a JSON object",
                        settings_path.display()
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Removes Herdr-owned commands from every `SessionStart` group, keeping the
/// rest of each group. While installing, the first group that already equals
/// `canonical` is kept in place so a reinstall is a byte-exact no-op. Returns
/// whether anything was removed and whether the canonical group was kept.
fn remove_owned_groups(
    hooks: &mut Map<String, Value>,
    hook_path: &Path,
    canonical: Option<&Value>,
) -> io::Result<(bool, bool)> {
    let Some(entries) = hooks.get_mut(SESSION_START_EVENT) else {
        return Ok((false, false));
    };
    let entries = entries.as_array_mut().ok_or_else(|| {
        io::Error::other(format!(
            "codebuddy settings hook entries for {SESSION_START_EVENT} must be an array"
        ))
    })?;
    let commands = owned_commands(hook_path);
    let mut removed = false;
    let mut canonical_preserved = false;

    entries.retain_mut(|entry| {
        if !canonical_preserved && canonical.is_some_and(|canonical| *entry == *canonical) {
            canonical_preserved = true;
            return true;
        }
        let Some(command_entries) = entry.get_mut("hooks").and_then(Value::as_array_mut) else {
            return true;
        };
        let before = command_entries.len();
        command_entries.retain(|hook| {
            !commands
                .iter()
                .any(|command| is_matching_command_hook(hook, command))
        });
        let removed_here = command_entries.len() != before;
        removed |= removed_here;
        !(removed_here && command_entries.is_empty())
    });

    if entries.is_empty() && canonical.is_none() {
        hooks.remove(SESSION_START_EVENT);
    }
    Ok((removed, canonical_preserved))
}

fn parse_value(content: &str, settings_path: &Path) -> io::Result<Value> {
    serde_json::from_str(content).map_err(|err| {
        io::Error::other(format!(
            "failed to parse {}: {err}",
            settings_path.display()
        ))
    })
}

fn settings_must_be_object(settings_path: &Path) -> io::Error {
    io::Error::other(format!(
        "codebuddy settings at {} must be a JSON object",
        settings_path.display()
    ))
}

fn strict_parse_options() -> ParseOptions {
    ParseOptions {
        allow_comments: false,
        allow_loose_object_property_names: false,
        allow_trailing_commas: false,
        allow_missing_commas: false,
        allow_single_quoted_strings: false,
        allow_hexadecimal_numbers: false,
        allow_unary_plus_numbers: false,
    }
}

/// Parses `content` without comments or duplicate keys so the rewrite never
/// has to guess which value a malformed document meant.
fn parse_settings_cst(content: &str, settings_path: &Path) -> io::Result<CstRootNode> {
    let root = CstRootNode::parse(content, &strict_parse_options()).map_err(|err| {
        io::Error::other(format!(
            "failed to parse {}: {err}",
            settings_path.display()
        ))
    })?;
    let root_value = root
        .value()
        .ok_or_else(|| settings_must_be_object(settings_path))?;
    reject_duplicate_keys(&root_value, settings_path)?;
    if root_value.as_object().is_none() {
        return Err(settings_must_be_object(settings_path));
    }
    Ok(root)
}

/// Edits the concrete syntax tree so unrelated bytes, key order, and spacing
/// survive, then proves the result still means `desired`.
fn rewrite(
    content: &str,
    settings_path: &Path,
    hook_path: &Path,
    edit: SettingsEdit,
    desired: &Value,
) -> io::Result<String> {
    let root = parse_settings_cst(content, settings_path)?;
    let root_value = root
        .value()
        .ok_or_else(|| settings_must_be_object(settings_path))?;
    let root_object = root_value
        .as_object()
        .ok_or_else(|| settings_must_be_object(settings_path))?;

    let hooks = match root_object.get("hooks") {
        Some(property) => property.object_value().ok_or_else(|| {
            io::Error::other(format!(
                "codebuddy settings hooks at {} must be a JSON object",
                settings_path.display()
            ))
        })?,
        None if edit == SettingsEdit::Install
            && direct_children_are_compact(&root_object.children()) =>
        {
            let updated = append_hooks_property_compact(content, hook_path, settings_path)?;
            return verify_updated(updated, settings_path, desired);
        }
        None if edit == SettingsEdit::Install => root_object
            .append("hooks", CstInputValue::Object(Vec::new()))
            .object_value()
            .ok_or_else(|| io::Error::other("failed to create codebuddy settings hooks object"))?,
        None => return Ok(content.to_string()),
    };

    let canonical = canonical_hook_value(hook_path);
    let canonical_preserved = remove_cst_session_start_commands(
        &hooks,
        hook_path,
        edit == SettingsEdit::Install,
        &canonical,
    )?;

    if edit == SettingsEdit::Install && !canonical_preserved {
        match hooks.get(SESSION_START_EVENT) {
            Some(property) => {
                let session_start = property.array_value().ok_or_else(|| {
                    io::Error::other(format!(
                        "codebuddy settings hook entries for {SESSION_START_EVENT} must be an array"
                    ))
                })?;
                if direct_children_are_compact(&session_start.children()) {
                    let updated =
                        append_session_entry_compact(&root.to_string(), hook_path, settings_path)?;
                    return verify_updated(updated, settings_path, desired);
                }
                session_start.append(canonical_hook_input(hook_path));
            }
            None if direct_children_are_compact(&hooks.children()) => {
                let updated =
                    append_session_property_compact(&root.to_string(), hook_path, settings_path)?;
                return verify_updated(updated, settings_path, desired);
            }
            None => {
                let session_start = hooks
                    .append(SESSION_START_EVENT, CstInputValue::Array(Vec::new()))
                    .array_value()
                    .ok_or_else(|| io::Error::other("failed to create SessionStart hook array"))?;
                session_start.append(canonical_hook_input(hook_path));
            }
        }
    }

    verify_updated(root.to_string(), settings_path, desired)
}

fn remove_cst_session_start_commands(
    hooks: &CstObject,
    hook_path: &Path,
    installing: bool,
    canonical: &Value,
) -> io::Result<bool> {
    let Some(event_property) = hooks.get(SESSION_START_EVENT) else {
        return Ok(false);
    };
    let entries = event_property.array_value().ok_or_else(|| {
        io::Error::other(format!(
            "codebuddy settings hook entries for {SESSION_START_EVENT} must be an array"
        ))
    })?;
    let commands = owned_commands(hook_path);
    let mut canonical_preserved = false;

    for entry in entries.elements() {
        if installing && !canonical_preserved && entry.to_serde_value().as_ref() == Some(canonical)
        {
            canonical_preserved = true;
            continue;
        }
        let Some(entry_object) = entry.as_object() else {
            continue;
        };
        let Some(command_entries) = entry_object
            .get("hooks")
            .and_then(|property| property.array_value())
        else {
            continue;
        };
        let mut removed_here = false;
        for command_entry in command_entries.elements() {
            let owned = command_entry.to_serde_value().is_some_and(|value| {
                commands
                    .iter()
                    .any(|command| is_matching_command_hook(&value, command))
            });
            if owned {
                command_entry.remove();
                removed_here = true;
            }
        }
        if removed_here && command_entries.elements().is_empty() {
            entry.remove();
        }
    }

    if entries.elements().is_empty() && !installing {
        event_property.remove();
    }
    Ok(canonical_preserved)
}

fn reject_duplicate_keys(node: &CstNode, settings_path: &Path) -> io::Result<()> {
    if let Some(object) = node.as_object() {
        let mut seen = HashSet::new();
        for property in object.properties() {
            let name = property
                .name()
                .ok_or_else(|| io::Error::other("JSON object property is missing a name"))?
                .decoded_value()
                .map_err(|err| io::Error::other(format!("failed to decode JSON key: {err}")))?;
            if !seen.insert(name.clone()) {
                return Err(io::Error::other(format!(
                    "codebuddy settings at {} contains duplicate key \"{name}\"; remove the duplicate before installing",
                    settings_path.display()
                )));
            }
            if let Some(value) = property.value() {
                reject_duplicate_keys(&value, settings_path)?;
            }
        }
    } else if let Some(array) = node.as_array() {
        for element in array.elements() {
            reject_duplicate_keys(&element, settings_path)?;
        }
    }
    Ok(())
}

fn direct_children_are_compact(children: &[CstNode]) -> bool {
    !children.iter().any(CstNode::is_newline)
}

fn verify_updated(updated: String, settings_path: &Path, desired: &Value) -> io::Result<String> {
    if parse_value(&updated, settings_path)? != *desired {
        return Err(io::Error::other(format!(
            "failed to update codebuddy settings at {} without changing unrelated content",
            settings_path.display()
        )));
    }
    Ok(updated)
}

fn canonical_hook_input(hook_path: &Path) -> CstInputValue {
    let command = hook_command(hook_path, Some("session"));
    json!({
        matcher: SESSION_START_MATCHER,
        hooks: [{
            "type": "command",
            command: command,
            timeout: HOOK_TIMEOUT_SEC,
        }],
    })
}

/// Appends `"hooks":{"SessionStart":[...]}` when the root object is written
/// on a single line, so a compact file stays compact.
fn append_hooks_property_compact(
    content: &str,
    hook_path: &Path,
    settings_path: &Path,
) -> io::Result<String> {
    let root = parse_ast_root_object(content, settings_path)?;
    let value = format!(
        "{{\"{SESSION_START_EVENT}\":[{}]}}",
        canonical_hook_json(hook_path)?
    );
    Ok(append_object_property(content, &root, "hooks", &value))
}

/// Appends `"SessionStart":[...]` when the `hooks` object is written on a
/// single line.
fn append_session_property_compact(
    content: &str,
    hook_path: &Path,
    settings_path: &Path,
) -> io::Result<String> {
    let root = parse_ast_root_object(content, settings_path)?;
    let hooks = root.get_object("hooks").ok_or_else(|| {
        io::Error::other(format!(
            "codebuddy settings hooks at {} must be a JSON object",
            settings_path.display()
        ))
    })?;
    let value = format!("[{}]", canonical_hook_json(hook_path)?);
    Ok(append_object_property(
        content,
        hooks,
        SESSION_START_EVENT,
        &value,
    ))
}

/// Appends the canonical group when the `SessionStart` array is written on a
/// single line.
fn append_session_entry_compact(
    content: &str,
    hook_path: &Path,
    settings_path: &Path,
) -> io::Result<String> {
    let root = parse_ast_root_object(content, settings_path)?;
    let entries = root
        .get_object("hooks")
        .and_then(|hooks| hooks.get_array(SESSION_START_EVENT))
        .ok_or_else(|| {
            io::Error::other(format!(
                "codebuddy settings hook entries for {SESSION_START_EVENT} must be an array"
            ))
        })?;
    Ok(append_array_element(
        content,
        entries,
        &canonical_hook_json(hook_path)?,
    ))
}

fn parse_ast_root_object<'a>(content: &'a str, settings_path: &Path) -> io::Result<AstObject<'a>> {
    let parsed = parse_to_ast(content, &CollectOptions::default(), &strict_parse_options())
        .map_err(|err| {
            io::Error::other(format!(
                "failed to parse {}: {err}",
                settings_path.display()
            ))
        })?;
    match parsed.value {
        Some(AstValue::Object(object)) => Ok(object),
        _ => Err(settings_must_be_object(settings_path)),
    }
}

/// Inserts `value` after the last property of the object spanning `object`.
/// Everything else, including whitespace inside the container, is kept.
fn append_object_property(
    content: &str,
    object: &AstObject<'_>,
    name: &str,
    value: &str,
) -> String {
    let key = serde_json::to_string(name).expect("JSON object keys are serializable");
    let key_value_separator = object
        .properties
        .first()
        .map(|property| &content[property.name.range().end..property.value.range().start])
        .unwrap_or(":");
    let insertion = format!("{key}{key_value_separator}{value}");
    let delimiter = object_delimiter(content, object);
    append_to_container(
        content,
        object.range,
        !object.properties.is_empty(),
        delimiter,
        &insertion,
    )
}

/// Inserts `value` after the last element of the array spanning `array`.
fn append_array_element(content: &str, array: &AstArray<'_>, value: &str) -> String {
    let delimiter = array_delimiter(content, array);
    append_to_container(
        content,
        array.range,
        !array.elements.is_empty(),
        delimiter,
        value,
    )
}

fn object_delimiter<'a>(content: &'a str, object: &AstObject<'_>) -> &'a str {
    match object.properties.as_slice() {
        [first, second, ..] => delimiter_suffix(&content[first.range.end..second.range.start]),
        [first] => &content[object.range.start + 1..first.range.start],
        [] => "",
    }
}

fn array_delimiter<'a>(content: &'a str, array: &AstArray<'_>) -> &'a str {
    match array.elements.as_slice() {
        [first, second, ..] => delimiter_suffix(&content[first.range().end..second.range().start]),
        [first] => &content[array.range.start + 1..first.range().start],
        [] => "",
    }
}

fn delimiter_suffix(delimiter: &str) -> &str {
    delimiter
        .split_once(',')
        .map(|(_, suffix)| suffix)
        .unwrap_or(delimiter)
}

fn append_to_container(
    content: &str,
    range: jsonc_parser::common::Range,
    has_elements: bool,
    delimiter: &str,
    value: &str,
) -> String {
    let closing = range.end - 1;
    let insertion_index = if has_elements {
        content[..closing].trim_end_matches([' ', '\t']).len()
    } else {
        closing
    };
    let mut updated = String::with_capacity(content.len() + delimiter.len() + value.len() + 1);
    updated.push_str(&content[..insertion_index]);
    if has_elements {
        updated.push(',');
        updated.push_str(delimiter);
    }
    updated.push_str(value);
    updated.push_str(&content[insertion_index..]);
    updated
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::ffi::{OsStr, OsString};

    const HOOK_ASSETS: [&str; 2] = [
        include_str!("assets/codebuddy/herdr-agent-session.ps1"),
        include_str!("assets/codebuddy/herdr-agent-session.sh"),
    ];
    const VERSION_MARKER: &str = super::super::INTEGRATION_VERSION_MARKER;

    /// Restores a process environment variable when dropped.
    struct EnvGuard(Vec<(&'static str, Option<OsString>)>);

    impl EnvGuard {
        fn set(name: &'static str, value: impl AsRef<OsStr>) -> Self {
            let previous = std::env::var_os(name);
            std::env::set_var(name, value);
            Self(vec![(name, previous)])
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (name, previous) in &self.0 {
                match previous {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
    }

    /// A temporary CodeBuddy config directory selected through
    /// `CODEBUDDY_CONFIG_DIR`. Environment changes are process-wide, so every
    /// fixture holds the integration environment lock while it exists.
    struct Fixture {
        _env: EnvGuard,
        _lock: super::super::env::IntegrationEnvLock,
        base: PathBuf,
        dir: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let lock = super::super::integration_env_lock();
            let base = std::env::temp_dir().join(format!(
                "herdr-codebuddy-integration-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .expect("system clock")
                    .as_nanos()
            ));
            let dir = base.join(".codebuddy");
            let env = EnvGuard::set(CONFIG_DIR_ENV_VAR, &dir);
            Self {
                _env: env,
                _lock: lock,
                base,
                dir,
            }
        }

        fn with_settings(content: &str) -> Self {
            let fixture = Self::new();
            fs::create_dir_all(&fixture.dir).unwrap();
            fs::write(fixture.settings_path(), content).unwrap();
            fixture
        }

        fn settings_path(&self) -> PathBuf {
            self.dir.join(SETTINGS_FILE_NAME)
        }

        fn hook_path(&self) -> PathBuf {
            self.dir.join("hooks").join(HOOK_INSTALL_NAME)
        }

        fn settings_text(&self) -> String {
            fs::read_to_string(self.settings_path()).unwrap()
        }

        fn settings(&self) -> Value {
            serde_json::from_str(&self.settings_text()).unwrap()
        }

        fn session_start_groups(&self) -> Vec<Value> {
            self.settings()["hooks"][SESSION_START_EVENT]
                .as_array()
                .cloned()
                .unwrap_or_default()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    #[test]
    fn install_writes_hook_and_registers_session_start_without_reformatting() {
        let fixture = Fixture::with_settings(concat!(
            "{\r\n",
            "  \"permissions\" : { \"allow\" : [\"Read\"] },\r\n",
            "  \"hooks\" : {\r\n",
            "    \"SessionStart\" : [\r\n",
            "      { \"matcher\" : \"startup\", \"hooks\" : [ { \"type\" : \"command\", \"command\" : \"echo user\" } ] }\r\n",
            "    ]\r\n",
            "  }\r\n",
            "}\r\n"
        ));

        let messages = install().unwrap();

        assert_eq!(messages.len(), 2);
        assert!(messages[0].contains(&fixture.hook_path().display().to_string()));
        assert!(messages[1].contains(&fixture.settings_path().display().to_string()));
        let hook = fs::read_to_string(fixture.hook_path()).unwrap();
        assert_eq!(parse_integration_version(&hook), Some(INTEGRATION_VERSION));
        assert!(hook.contains(&format!("HERDR_INTEGRATION_ID={INTEGRATION_ID}")));

        // The user's bytes around the inserted group are untouched.
        let settings_text = fixture.settings_text();
        assert!(settings_text.starts_with(concat!(
            "{\r\n",
            "  \"permissions\" : { \"allow\" : [\"Read\"] },\r\n",
            "  \"hooks\" : {\r\n",
            "    \"SessionStart\" : [\r\n",
            "      { \"matcher\" : \"startup\", \"hooks\" : [ { \"type\" : \"command\", \"command\" : \"echo user\" } ] }",
        )));
        assert!(settings_text.ends_with("\r\n    ]\r\n  }\r\n}\r\n"));
        assert!(
            !settings_text.replace("\r\n", "").contains('\n'),
            "inserted content must reuse the file's CRLF line endings"
        );
        let groups = fixture.session_start_groups();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0]["hooks"][0]["command"], "echo user");
        assert_eq!(groups[1], canonical_hook_value(&fixture.hook_path()));
        assert_eq!(groups[1]["matcher"], SESSION_START_MATCHER);
        assert_eq!(groups[1]["hooks"][0]["timeout"], HOOK_TIMEOUT_SEC);
        assert_eq!(fixture.settings()["permissions"]["allow"][0], "Read");

        // Repeating the install changes nothing in either file.
        install().unwrap();
        assert_eq!(fixture.settings_text(), settings_text);
        assert_eq!(fs::read_to_string(fixture.hook_path()).unwrap(), hook);
    }

    #[test]
    fn install_and_uninstall_preserve_symlinked_settings() {
        let fixture = Fixture::new();
        fs::create_dir_all(&fixture.dir).unwrap();
        let target = fixture.base.join("shared-settings.json");
        fs::write(&target, r#"{"theme":"dark"}"#).unwrap();
        if !super::super::test_support::symlink_file(&target, &fixture.settings_path()) {
            return;
        }
        install().unwrap();
        assert!(fixture.settings_path().is_symlink());
        let registered = fs::read_to_string(&target).unwrap();
        assert!(settings_registered(&registered, &target, &fixture.hook_path()).unwrap());
        uninstall().unwrap();
        assert!(fixture.settings_path().is_symlink());
        let removed = fs::read_to_string(&target).unwrap();
        assert!(!removed.contains(HOOK_INSTALL_NAME));
        assert_eq!(fixture.settings()["theme"], "dark");
    }

    #[test]
    fn concurrent_mutations_leave_the_installed_pair_untouched() {
        let fixture = Fixture::with_settings(r#"{"theme":"dark"}"#);
        install().unwrap();
        let settings = fixture.settings_text();
        let hook = fs::read(fixture.hook_path()).unwrap();
        let lock = lock_mutation(&fixture.dir).unwrap();
        for change in [install, uninstall] {
            assert_eq!(change().unwrap_err().kind(), io::ErrorKind::WouldBlock);
            assert_eq!(fixture.settings_text(), settings);
            assert_eq!(fs::read(fixture.hook_path()).unwrap(), hook);
        }
        assert_eq!(status().state, IntegrationStatusKind::Current);
        drop(lock);
        uninstall().unwrap();
        assert!(!fixture.hook_path().exists());
        assert!(fixture.session_start_groups().is_empty());
        assert_eq!(fixture.settings()["theme"], "dark");
        install().unwrap();
        assert_eq!(fixture.session_start_groups().len(), 1);
    }

    #[test]
    fn locked_mutation_reports_contention_before_inspecting_config_links() {
        let fixture = Fixture::with_settings("{}");
        let lock = lock_mutation(&fixture.dir).unwrap();
        fs::hard_link(fixture.settings_path(), fixture.base.join("alias")).unwrap();
        for change in [install, uninstall] {
            assert_eq!(change().unwrap_err().kind(), io::ErrorKind::WouldBlock);
        }
        drop(lock);
        assert!(install()
            .unwrap_err()
            .to_string()
            .contains("multiple hard links"));
        assert!(!fixture.hook_path().exists());
    }

    #[test]
    fn publication_error_preserves_the_script_if_settings_already_reference_it() {
        let fixture = Fixture::with_settings("{}");
        let path = fixture.settings_path();
        let hook = fixture.hook_path();
        fs::create_dir_all(hook.parent().unwrap()).unwrap();
        let updated = install_settings("{}", &path, &hook).unwrap();
        // Reproduce the on-disk state of a post-commit error at the same
        // rollback boundary, without requiring a platform-specific fault.
        fs::write(&path, &updated).unwrap();
        let error = publish_install(&hook, &path, Some("{}"), &updated).unwrap_err();
        assert!(error.to_string().contains("changed during install"));
        assert_eq!(fixture.settings_text(), updated);
        assert_eq!(fs::read_to_string(&hook).unwrap(), HOOK_ASSET);
    }

    #[test]
    fn no_op_uninstall_and_invalid_install_leave_no_lock_file() {
        let fixture = Fixture::new();
        uninstall().unwrap();
        assert!(!fixture.dir.exists());
        fs::create_dir_all(&fixture.dir).unwrap();
        uninstall().unwrap();
        assert_eq!(fs::read_dir(&fixture.dir).unwrap().count(), 0);
        fs::write(fixture.settings_path(), "not json").unwrap();
        assert!(install().is_err());
        assert_eq!(fs::read_dir(&fixture.dir).unwrap().count(), 1);
    }

    #[test]
    fn settings_changes_during_install_roll_back_only_the_managed_hook() {
        for previous_hook in [false, true] {
            let fixture = Fixture::with_settings("{}");
            let path = fixture.settings_path();
            let hook = fixture.hook_path();
            let hooks = hook.parent().unwrap();
            fs::create_dir_all(hooks).unwrap();
            let old = "# HERDR_INTEGRATION_ID=codebuddy\n# HERDR_INTEGRATION_VERSION=0\n";
            if previous_hook {
                fs::write(&hook, old).unwrap();
            }
            let updated = install_settings("{}", &path, &hook).unwrap();
            let user_edit = r#"{"theme":"new"}"#;
            fs::write(&path, user_edit).unwrap();
            let err = publish_install(&hook, &path, Some("{}"), &updated).unwrap_err();
            assert!(err.to_string().contains("changed during install"));
            assert_eq!(fixture.settings_text(), user_edit);
            assert_eq!(
                fs::read_dir(hooks).unwrap().count(),
                usize::from(previous_hook)
            );
            if previous_hook {
                assert_eq!(fs::read_to_string(&hook).unwrap(), old);
            }
        }
    }

    #[test]
    fn install_rechecks_config_links_before_writing_and_rolls_back_on_failure() {
        let fixture = Fixture::with_settings("{}");
        let path = fixture.settings_path();
        let hook = fixture.hook_path();
        fs::create_dir_all(hook.parent().unwrap()).unwrap();
        let updated = install_settings("{}", &path, &hook).unwrap();
        // A new hard link preserves the content but invalidates the write target.
        let alias = fixture.base.join("alias");
        fs::hard_link(&path, &alias).unwrap();
        let err = publish_install(&hook, &path, Some("{}"), &updated).unwrap_err();
        assert!(err.to_string().contains("multiple hard links"));
        assert!(!hook.exists());
        assert_eq!(fixture.settings_text(), "{}");
        assert_eq!(fs::read_to_string(alias).unwrap(), "{}");
    }

    #[test]
    fn install_creates_compact_settings_when_the_file_is_missing() {
        let fixture = Fixture::new();
        fs::create_dir_all(&fixture.dir).unwrap();

        install().unwrap();

        assert_eq!(
            fixture.settings_text(),
            format!(
                "{{\"hooks\":{{\"{SESSION_START_EVENT}\":[{}]}}}}",
                canonical_hook_json(&fixture.hook_path()).unwrap()
            )
        );
        assert!(fixture.hook_path().is_file());

        // Bridge-style leftover empty arrays are reused rather than duplicated.
        fs::write(
            fixture.settings_path(),
            r#"{"hooks":{"SessionStart":[],"Stop":[]}}"#,
        )
        .unwrap();
        install().unwrap();
        let settings = fixture.settings();
        assert_eq!(
            settings["hooks"][SESSION_START_EVENT]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(settings["hooks"]["Stop"], json!([]));
    }

    #[test]
    fn duplicate_registrations_need_repair_and_reinstall_keeps_one() {
        let fixture = Fixture::with_settings("{}");
        install().unwrap();
        let group = canonical_hook_value(&fixture.hook_path());
        let settings = serde_json_value!({"hooks": {"SessionStart": [group, group]}});
        fs::write(fixture.settings_path(), settings.to_string()).unwrap();
        assert_eq!(status().state, IntegrationStatusKind::Outdated);
        install().unwrap();
        assert_eq!(fixture.session_start_groups(), vec![group]);
        assert_eq!(status().state, IntegrationStatusKind::Current);
    }

    #[test]
    fn session_start_registration_is_scoped_to_supported_sources() {
        let fixture = Fixture::with_settings("{}");
        install().unwrap();

        let settings = fixture.settings();
        let matcher = settings["hooks"][SESSION_START_EVENT][0]["matcher"]
            .as_str()
            .unwrap();
        assert_eq!(matcher, SESSION_START_MATCHER);
        let pattern = regex::Regex::new(matcher).unwrap();
        for source in ["startup", "resume", "clear"] {
            assert!(pattern.is_match(source), "{source} must start the hook");
        }
        for source in ["compact", "fork", "startup-extra", ""] {
            assert!(
                !pattern.is_match(source),
                "{source} must not start the hook"
            );
        }
        // The scripts forward the same allowlist as --session-start-source.
        for asset in HOOK_ASSETS {
            assert!(asset.contains("\"startup\", \"resume\", \"clear\""));
            assert!(asset.contains("--session-start-source"));
        }
    }

    #[test]
    fn install_rejects_malformed_settings_before_writing_the_hook() {
        for content in [
            "not json",
            "[]",
            r#"{"hooks":[]}"#,
            r#"{"hooks":{"SessionStart":{}}}"#,
            r#"{"hooks":null}"#,
        ] {
            let fixture = Fixture::with_settings(content);
            let err = install().unwrap_err().to_string();
            assert!(err.contains(INTEGRATION_ID), "{content}: {err}");
            assert_eq!(fixture.settings_text(), content);
            assert!(!fixture.hook_path().exists(), "{content} wrote the hook");
        }

        let fixture = Fixture::with_settings(r#"{"alpha": 1, "alpha": 2}"#);
        let err = install().unwrap_err().to_string();
        assert!(err.contains("duplicate key \"alpha\""), "{err}");
        assert_eq!(fixture.settings_text(), r#"{"alpha": 1, "alpha": 2}"#);
        assert!(!fixture.hook_path().exists());
    }

    #[test]
    fn install_replaces_stale_registrations_and_keeps_user_groups() {
        let fixture = Fixture::with_settings("{}");
        install().unwrap();
        // A registration from an older layout: no matcher, duplicated.
        let stale = json!({
            "hooks": [{
                "type": "command",
                "command": hook_command(&fixture.hook_path(), Some("session")),
            }],
        });
        let mut settings = fixture.settings();
        let groups = settings["hooks"][SESSION_START_EVENT]
            .as_array_mut()
            .unwrap();
        groups.insert(
            0,
            json!({"matcher": "startup", "hooks": [{"type": "command", "command": "echo user"}]}),
        );
        groups.push(stale.clone());
        groups.push(stale);
        fs::write(
            fixture.settings_path(),
            serde_json::to_string_pretty(&settings).unwrap(),
        )
        .unwrap();
        assert_eq!(status().state, IntegrationStatusKind::Outdated);

        install().unwrap();

        let groups = fixture.session_start_groups();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0]["hooks"][0]["command"], "echo user");
        assert_eq!(groups[1], canonical_hook_value(&fixture.hook_path()));
        let status = status();
        assert_eq!(status.state, IntegrationStatusKind::Current);
        assert_eq!(status.reason, None);
    }

    #[test]
    fn install_refuses_while_the_bridge_reporter_is_present() {
        // The reporter copy the bridge deploys next to settings.json.
        let fixture = Fixture::with_settings("{}");
        let reporter = fixture
            .dir
            .join(BRIDGE_PLUGIN_NAME)
            .join("hooks")
            .join(BRIDGE_REPORTER_FILE_NAME);
        fs::create_dir_all(reporter.parent().unwrap()).unwrap();
        fs::write(&reporter, "// reporter").unwrap();

        let err = install().unwrap_err().to_string();
        assert!(err.contains(BRIDGE_PLUGIN_NAME), "{err}");
        assert!(!fixture.hook_path().exists());
        let status = status();
        assert_eq!(status.state, IntegrationStatusKind::NotInstalled);
        assert!(status
            .reason
            .is_some_and(|reason| reason.contains(BRIDGE_PLUGIN_NAME)));

        // Bridge hook groups registered without the deployed copy.
        fs::remove_dir_all(fixture.dir.join(BRIDGE_PLUGIN_NAME)).unwrap();
        let bridge_command =
            r#"node "C:\Users\u\.codebuddy\herdr-codebuddy-bridge\hooks\herdr_agent_state.js""#;
        fs::write(
            fixture.settings_path(),
            json!({"hooks": {"Stop": [{"hooks": [{"type": "command", "command": bridge_command}]}]}})
                .to_string(),
        )
        .unwrap();

        let err = install().unwrap_err().to_string();
        assert!(err.contains(BRIDGE_PLUGIN_NAME), "{err}");
        assert!(err.contains("Stop"), "{err}");
        assert!(!fixture.hook_path().exists());

        // Uninstalling never touches the bridge's registration.
        uninstall().unwrap();
        assert!(fixture.settings_text().contains("herdr_agent_state.js"));
    }

    #[test]
    fn install_errors_when_config_dir_is_missing() {
        let _fixture = Fixture::new();
        let err = install().unwrap_err().to_string();
        assert!(
            err.contains("codebuddy code config directory not found"),
            "{err}"
        );
    }

    #[test]
    fn foreign_and_symlinked_hook_files_are_preserved() {
        for content in [
            "#!/bin/sh\necho user\n",
            "#!/bin/sh\n# HERDR_INTEGRATION_ID=qwen\n",
            "#!/bin/sh\n# HERDR_INTEGRATION_ID=codebuddy\n# HERDR_INTEGRATION_ID=qwen\n",
        ] {
            let fixture = Fixture::with_settings("{}");
            fs::create_dir_all(fixture.hook_path().parent().unwrap()).unwrap();
            fs::write(fixture.hook_path(), content).unwrap();

            assert!(install().is_err());
            assert!(uninstall().is_err());
            assert_eq!(fs::read_to_string(fixture.hook_path()).unwrap(), content);
            assert_eq!(fixture.settings_text(), "{}");
            let status = status();
            assert_eq!(status.state, IntegrationStatusKind::Outdated);
            assert!(status
                .reason
                .is_some_and(|reason| reason.contains("foreign")));
        }

        let fixture = Fixture::with_settings("{}");
        fs::create_dir_all(fixture.hook_path().parent().unwrap()).unwrap();
        let target = fixture.base.join("user-hook");
        fs::write(&target, "#!/bin/sh\necho user\n").unwrap();
        if !super::super::test_support::symlink_file(&target, &fixture.hook_path()) {
            return;
        }
        assert!(install().is_err());
        assert!(uninstall().is_err());
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "#!/bin/sh\necho user\n"
        );
        let status = status();
        assert_eq!(status.state, IntegrationStatusKind::Outdated);
        assert!(status
            .reason
            .is_some_and(|reason| reason.contains("symbolic link")));
    }

    #[test]
    fn uninstall_removes_only_the_herdr_registration() {
        let fixture = Fixture::with_settings(
            r#"{"theme":"dark","hooks":{"SessionStart":[{"matcher":"startup","hooks":[{"type":"command","command":"echo user"}]}]}}"#,
        );
        install().unwrap();

        let messages = uninstall().unwrap();

        assert!(messages
            .iter()
            .any(|message| message.contains("removed herdr codebuddy hook entries")));
        assert!(messages
            .iter()
            .any(|message| message.contains("removed codebuddy hook at")));
        assert!(!fixture.hook_path().exists());
        let settings = fixture.settings();
        assert_eq!(settings["theme"], "dark");
        let groups = settings["hooks"][SESSION_START_EVENT].as_array().unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0]["hooks"][0]["command"], "echo user");

        // Repeating the uninstall reports nothing left to remove.
        let messages = uninstall().unwrap();
        assert!(messages
            .iter()
            .any(|message| message.contains("no herdr codebuddy hook entry found")));
        assert!(messages
            .iter()
            .any(|message| message.contains("no codebuddy hook found")));
    }

    #[test]
    fn uninstall_removes_the_event_it_created_and_leaves_other_events() {
        let fixture = Fixture::with_settings("{}");
        install().unwrap();
        let mut settings = fixture.settings();
        settings["hooks"]["Notification"] =
            json!([{"hooks": [{"type": "command", "command": "echo notify"}]}]);
        fs::write(fixture.settings_path(), settings.to_string()).unwrap();

        uninstall().unwrap();

        let settings = fixture.settings();
        assert!(settings["hooks"].get(SESSION_START_EVENT).is_none());
        assert_eq!(
            settings["hooks"]["Notification"][0]["hooks"][0]["command"],
            "echo notify"
        );
    }

    #[test]
    fn status_tracks_registration_version_and_repair() {
        let fixture = Fixture::with_settings("{}");

        let initial = status();
        assert_eq!(initial.state, IntegrationStatusKind::NotInstalled);
        assert_eq!(initial.reason, None);
        assert!(initial.available, "the config directory exists");

        install().unwrap();
        let current = status();
        assert_eq!(current.state, IntegrationStatusKind::Current);
        assert_eq!(current.reason, None);
        assert!(current.available);

        // Registration removed by hand: the hook is nonfunctional until repaired.
        fs::write(fixture.settings_path(), "{}").unwrap();
        assert_eq!(status().state, IntegrationStatusKind::Outdated);
        install().unwrap();
        assert_eq!(status().state, IntegrationStatusKind::Current);

        // Registration without the hook script is equally nonfunctional.
        fs::remove_file(fixture.hook_path()).unwrap();
        assert_eq!(status().state, IntegrationStatusKind::Outdated);
        install().unwrap();
        assert_eq!(status().state, IntegrationStatusKind::Current);

        // An older hook script is outdated until reinstalled.
        let hook = fs::read_to_string(fixture.hook_path()).unwrap().replace(
            &format!("{VERSION_MARKER}{INTEGRATION_VERSION}"),
            &format!("{VERSION_MARKER}0"),
        );
        fs::write(fixture.hook_path(), hook).unwrap();
        assert_eq!(status().state, IntegrationStatusKind::Outdated);
        install().unwrap();
        assert_eq!(status().state, IntegrationStatusKind::Current);

        // A malformed settings file explains why a repair cannot run.
        fs::write(fixture.settings_path(), "not json").unwrap();
        let broken = status();
        assert_eq!(broken.state, IntegrationStatusKind::Outdated);
        assert!(broken
            .reason
            .is_some_and(|reason| reason.contains("failed to parse")));
        assert!(install().is_err());
    }

    #[test]
    fn hook_assets_report_session_identity_only() {
        for asset in HOOK_ASSETS {
            assert!(asset.contains(&format!("HERDR_INTEGRATION_ID={INTEGRATION_ID}")));
            assert_eq!(parse_integration_version(asset), Some(INTEGRATION_VERSION));
            assert!(asset.contains("report-agent-session"));
            assert!(asset.contains("\"--source\", \"herdr:codebuddy\", \"--agent\", \"codebuddy\""));
            assert!(asset.contains("\"--agent-session-id\""));
            assert!(asset.contains("\"--seq\""));
            // No state reports, no lifecycle release, and no prompt data may
            // leave the CodeBuddy process.
            for forbidden in [
                "\"report-agent\"",
                "--state",
                "release-agent",
                "prompt",
                "transcript",
            ] {
                assert!(!asset.contains(forbidden), "{forbidden:?} in hook asset");
            }
        }
        let powershell_hook = HOOK_ASSETS[0];
        assert!(powershell_hook.contains("[Console]::OpenStandardInput()"));
        assert!(powershell_hook.contains("[System.Text.Encoding]::UTF8"));
        assert!(!powershell_hook.contains("[Console]::In.ReadToEnd()"));
    }

    #[cfg(unix)]
    #[test]
    fn unix_hook_reports_only_session_identity() {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        use std::process::{Command, Stdio};

        if Command::new("python3").arg("--version").output().is_err() {
            eprintln!("skipping: python3 is not available to run the codebuddy hook");
            return;
        }

        let fixture = Fixture::with_settings("{}");
        install().unwrap();
        let capture = fixture.base.join("args.txt");
        let fake_herdr = fixture.base.join("herdr");
        fs::write(
            &fake_herdr,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" > '{}'\n",
                capture.display()
            ),
        )
        .unwrap();
        let mut permissions = fs::metadata(&fake_herdr).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&fake_herdr, permissions).unwrap();

        let run = |payload: &str, action: &str, herdr_env: &str| {
            let mut child = Command::new("sh")
                .arg(fixture.hook_path())
                .arg(action)
                .env("HERDR_ENV", herdr_env)
                .env("HERDR_PANE_ID", "w1:p2")
                .env("HERDR_SOCKET_PATH", "/tmp/herdr.sock")
                .env("HERDR_BIN_PATH", &fake_herdr)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(payload.as_bytes())
                .unwrap();
            child.wait_with_output().unwrap()
        };
        let captured = || fs::read_to_string(&capture).ok();

        let output = run(
            r#"{"hook_event_name":"SessionStart","session_id":"abc-123","source":"resume","prompt":"secret"}"#,
            "session",
            "1",
        );
        assert!(output.status.success());
        assert!(output.stdout.is_empty() && output.stderr.is_empty());
        let args = captured().expect("hook must report the session");
        assert!(
            args.contains(
                "pane report-agent-session w1:p2 --source herdr:codebuddy --agent codebuddy --agent-session-id abc-123 --seq "
            ),
            "{args}"
        );
        assert!(args.contains("--session-start-source resume"), "{args}");
        assert!(!args.contains("secret"), "{args}");

        // An empty agent_id still identifies a top-level session.
        let _ = fs::remove_file(&capture);
        run(
            r#"{"hook_event_name":"SessionStart","session_id":"abc-123","agent_id":""}"#,
            "session",
            "1",
        );
        let args = captured().expect("empty agent_id must still report the session");
        assert!(args.contains("--agent-session-id abc-123"), "{args}");

        // Sources outside the allowlist are dropped, not forwarded.
        let _ = fs::remove_file(&capture);
        run(
            r#"{"hook_event_name":"SessionStart","session_id":"abc-123","source":"compact"}"#,
            "session",
            "1",
        );
        let args = captured().expect("hook must still report the session");
        assert!(!args.contains("--session-start-source"), "{args}");

        // Subagent hooks, other events, malformed ids, other actions, and runs
        // outside Herdr report nothing.
        let long_payload = format!(
            r#"{{"hook_event_name":"SessionStart","session_id":"{}"}}"#,
            "a".repeat(129)
        );
        for (payload, action, herdr_env) in [
            (
                r#"{"hook_event_name":"SessionStart","session_id":"abc-123","agent_id":"agent-9"}"#,
                "session",
                "1",
            ),
            (
                r#"{"hook_event_name":"Stop","session_id":"abc-123","source":"resume"}"#,
                "session",
                "1",
            ),
            (
                r#"{"session_id":"abc-123","source":"resume"}"#,
                "session",
                "1",
            ),
            (
                r#"{"hook_event_name":"SessionStart","session_id":"-abc","source":"resume"}"#,
                "session",
                "1",
            ),
            (
                r#"{"hook_event_name":"SessionStart","session_id":"","source":"resume"}"#,
                "session",
                "1",
            ),
            (
                r#"{"hook_event_name":"SessionStart","session_id":42}"#,
                "session",
                "1",
            ),
            (
                r#"{"hook_event_name":"SessionStart","session_id":"abc-123\n"}"#,
                "session",
                "1",
            ),
            (long_payload.as_str(), "session", "1"),
            (
                r#"{"hook_event_name":"SessionStart","source":"resume"}"#,
                "session",
                "1",
            ),
            (
                r#"{"hook_event_name":"SessionStart","session_id":"abc-123","source":"resume"}"#,
                "working",
                "1",
            ),
            (
                r#"{"hook_event_name":"SessionStart","session_id":"abc-123","source":"resume"}"#,
                "session",
                "0",
            ),
            ("not json", "session", "1"),
        ] {
            let _ = fs::remove_file(&capture);
            let output = run(payload, action, herdr_env);
            assert!(output.status.success());
            assert!(output.stdout.is_empty() && output.stderr.is_empty());
            assert!(
                captured().is_none(),
                "{payload} ({action}) reported a session"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_hook_reports_only_session_identity() {
        use std::io::Write;
        use std::process::{Command, Stdio};

        let fixture = Fixture::with_settings("{}");
        install().unwrap();
        let capture = fixture.base.join("args.txt");
        let fake_herdr = fixture.base.join("herdr-capture.ps1");
        fs::write(
            &fake_herdr,
            "$capture = $env:HERDR_TEST_CAPTURE\n[System.IO.File]::WriteAllText($capture, ($args -join \"`n\"), [System.Text.UTF8Encoding]::new($false))\n",
        )
        .unwrap();

        let run = |payload: &str, action: &str| {
            let mut child = Command::new("powershell")
                .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
                .arg(fixture.hook_path())
                .arg(action)
                .env("HERDR_ENV", "1")
                .env("HERDR_PANE_ID", "w1:p2")
                .env("HERDR_SOCKET_PATH", "sock")
                .env("HERDR_BIN_PATH", &fake_herdr)
                .env("HERDR_TEST_CAPTURE", &capture)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(payload.as_bytes())
                .unwrap();
            child.wait_with_output().unwrap()
        };
        let captured = || fs::read_to_string(&capture).ok();

        let output = run(
            r#"{"hook_event_name":"SessionStart","session_id":"abc-123","source":"resume","prompt":"secret"}"#,
            "session",
        );
        assert!(
            output.status.success(),
            "hook failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let args = captured().expect("hook must report the session");
        assert!(
            args.contains(
                "report-agent-session\nw1:p2\n--source\nherdr:codebuddy\n--agent\ncodebuddy"
            ),
            "{args}"
        );
        assert!(args.contains("--agent-session-id\nabc-123"), "{args}");
        assert!(args.contains("--session-start-source\nresume"), "{args}");
        assert!(!args.contains("secret"), "{args}");

        // An empty agent_id still identifies a top-level session.
        let _ = fs::remove_file(&capture);
        run(
            r#"{"hook_event_name":"SessionStart","session_id":"abc-123","agent_id":""}"#,
            "session",
        );
        let args = captured().expect("empty agent_id must still report the session");
        assert!(args.contains("--agent-session-id\nabc-123"), "{args}");

        let _ = fs::remove_file(&capture);
        run(
            r#"{"hook_event_name":"SessionStart","session_id":"abc-123","source":"RESUME"}"#,
            "session",
        );
        let args = captured().expect("unknown source still reports identity");
        assert!(!args.contains("--session-start-source"), "{args}");

        let long_payload = format!(
            r#"{{"hook_event_name":"SessionStart","session_id":"{}"}}"#,
            "a".repeat(129)
        );
        for (payload, action) in [
            (
                r#"[{"hook_event_name":"SessionStart","session_id":"abc-123"}]"#,
                "session",
            ),
            (
                r#"{"hook_event_name":"sessionstart","session_id":"abc-123"}"#,
                "session",
            ),
            (
                r#"{"hook_event_name":"SessionStart","session_id":"abc-123","agent_id":[]}"#,
                "session",
            ),
            (
                r#"{"hook_event_name":"SessionStart","session_id":"abc-123","agent_id":"agent-9"}"#,
                "session",
            ),
            (
                r#"{"hook_event_name":"Stop","session_id":"abc-123","source":"resume"}"#,
                "session",
            ),
            (r#"{"session_id":"abc-123","source":"resume"}"#, "session"),
            (
                r#"{"hook_event_name":"SessionStart","session_id":"-abc","source":"resume"}"#,
                "session",
            ),
            (
                r#"{"hook_event_name":"SessionStart","session_id":42}"#,
                "session",
            ),
            (
                r#"{"hook_event_name":"SessionStart","session_id":"abc-123\n"}"#,
                "session",
            ),
            (long_payload.as_str(), "session"),
            (
                r#"{"hook_event_name":"SessionStart","session_id":"abc-123","source":"resume"}"#,
                "working",
            ),
            ("not json", "session"),
        ] {
            let _ = fs::remove_file(&capture);
            let output = run(payload, action);
            assert!(output.status.success());
            assert!(
                captured().is_none(),
                "{payload} ({action}) reported a session"
            );
        }
    }
}
