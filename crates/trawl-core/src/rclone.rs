//! rclone integration — shells out to the rclone CLI (v1.74+).
//!
//! Design: NO rc daemon. All sync calls use std::process::Command; the streaming
//! copy uses tokio::process::Command so we can read stderr line-by-line without
//! blocking the async executor.
//!
//! rclone fs connection strings used throughout:
//!   folder_id     → "<remote>,root_folder_id=<ID>:"
//!   shared_with_me→ "<remote>,shared_with_me=true:"
//! Append ",acknowledge_abuse=true" (before the colon) when the mapping requests it.
//! The subpath follows the colon: "<fs>:<subpath>".

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Child;
use tokio::sync::Mutex;

use crate::models::{
    ConnectionPhase, ConnectionState, FolderNode, ListSourceArgs, Mapping, MappingStatus,
    ProgressFn, RunLogKind, RunLogLine, RunProgress, SourceKind,
};

// ---------------------------------------------------------------------------
// Drive folder ID charset — Drive IDs are [A-Za-z0-9_-]
// ---------------------------------------------------------------------------
fn is_valid_drive_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

// ---------------------------------------------------------------------------
// Locate the rclone binary.
//
// Production builds bundle rclone as a Tauri sidecar (`externalBin`), placed
// next to the app executable — so an installed Trawl is self-contained and
// needs no separate `brew install rclone`. In development (running from
// `target/debug`, where no sidecar is bundled) — and for anyone who prefers
// their own rclone — we fall back to `rclone` on the PATH.
// ---------------------------------------------------------------------------
fn rclone_bin() -> std::path::PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let name = if cfg!(target_os = "windows") {
                "rclone.exe"
            } else {
                "rclone"
            };
            let bundled = dir.join(name);
            if bundled.exists() {
                return bundled;
            }
        }
    }
    std::path::PathBuf::from("rclone")
}

// ---------------------------------------------------------------------------
// Trawl's own Google OAuth client.
//
// Release builds get it from the TRAWL_GOOGLE_CLIENT_ID / _SECRET repo secrets
// at compile time. A Desktop-app client secret isn't really secret (Google says
// as much), but keeping it out of the public repo stops leak scanners from
// flagging and revoking it. Builds without it (local dev, `cargo install`) fall
// back to rclone's built-in client.
// ---------------------------------------------------------------------------
const GOOGLE_CLIENT: Option<(&str, &str)> =
    match (option_env!("TRAWL_GOOGLE_CLIENT_ID"), option_env!("TRAWL_GOOGLE_CLIENT_SECRET")) {
        // An unset Actions secret arrives as "", not as missing.
        (Some(id), Some(secret)) if !id.is_empty() && !secret.is_empty() => Some((id, secret)),
        _ => None,
    };

/// Shown when a Drive remote was signed in with another OAuth client (rclone's
/// shared one, which Google is retiring): it has to sign in again with Trawl's.
const RESIGN_IN: &str = "Trawl has its own Google sign-in now. Sign in again to keep copying your Drive folders.";

/// Shown when a Drive remote has nothing to sign in with, which is what a
/// sign-in abandoned halfway leaves in rclone's config.
const SIGN_IN_UNFINISHED: &str = "Google sign-in wasn't finished. Trawl can't copy from Drive until you sign in.";

/// The remote's section of rclone's config, as JSON. `None` when it can't be
/// read: `config dump` doesn't run, exits non-zero or prints something that
/// isn't JSON, or there is no section for the remote.
fn remote_config(remote: &str) -> Option<serde_json::Value> {
    let out = Command::new(rclone_bin()).args(["config", "dump"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let mut config: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    Some(config.get_mut(remote)?.take())
}

// ---------------------------------------------------------------------------
// Build the rclone "fs" (connection-string) portion that precedes the colon.
// Examples:
//   build_fs("gdrive", SourceKind::FolderId, Some("1abc_XYZ"), false, false)
//     → Ok("gdrive,root_folder_id=1abc_XYZ")
//   build_fs("gdrive", SourceKind::SharedWithMe, None, true, true)
//     → Ok("gdrive,shared_with_me=true,acknowledge_abuse=true,skip_shortcuts=true")
// ---------------------------------------------------------------------------
fn build_fs(
    remote: &str,
    kind: SourceKind,
    source_id: Option<&str>,
    acknowledge_abuse: bool,
    skip_shortcuts: bool,
) -> Result<String, String> {
    let mut fs = match kind {
        SourceKind::FolderId => {
            let id = source_id.unwrap_or("").trim();
            if !is_valid_drive_id(id) {
                return Err(format!(
                    "Invalid Drive folder ID '{}'. Expected characters: A-Z a-z 0-9 _ -",
                    id
                ));
            }
            format!("{},root_folder_id={}", remote, id)
        }
        SourceKind::SharedWithMe => {
            format!("{},shared_with_me=true", remote)
        }
    };
    if acknowledge_abuse {
        fs.push_str(",acknowledge_abuse=true");
    }
    // Ignore Google Drive shortcuts. A shortcut that points back to an ancestor
    // folder makes rclone recurse forever (a folder loop); skipping shortcuts
    // breaks the cycle while still copying all real files.
    if skip_shortcuts {
        fs.push_str(",skip_shortcuts=true");
    }
    Ok(fs)
}

// ---------------------------------------------------------------------------
// 1. detect_connection
// ---------------------------------------------------------------------------

/// Probe rclone to find a configured Google Drive remote.
///
/// - Runs `rclone listremotes --long` and picks the drive remote named
///   `remote`, else the first drive remote listed.
/// - Returns Disconnected, with no message, if no drive remote is listed.
/// - Otherwise runs `rclone config dump` and returns Disconnected, with the
///   reason, if the picked remote has to sign in (see `sign_in_reason`).
/// - Otherwise returns Connected. Nothing is checked with Google, so a revoked
///   sign-in still counts.
/// - Returns Error if `listremotes` can't run or exits non-zero.
pub fn detect_connection(remote: &str) -> ConnectionState {
    // `rclone listremotes --long` outputs lines like:
    //   gdrive:  drive
    //   s3:      s3
    let output = match Command::new(rclone_bin()).args(["listremotes", "--long"]).output() {
        Ok(o) => o,
        Err(e) => {
            let msg = if e.kind() == std::io::ErrorKind::NotFound {
                "rclone not found — install rclone".to_string()
            } else {
                format!("rclone not found — install rclone ({})", e)
            };
            return ConnectionState {
                phase: ConnectionPhase::Error,
                remote: remote.to_string(),
                error: Some(msg),
            };
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return ConnectionState {
            phase: ConnectionPhase::Error,
            remote: remote.to_string(),
            error: Some(friendly_error(&stderr)),
        };
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    // Parse "name:  type" lines. rclone uses at least one space + optional trailing spaces.
    let mut first_drive: Option<String> = None;
    let mut exact_match = false;

    for line in stdout.lines() {
        // Lines are "<name>:<spaces><type>" — split on first ':'
        let mut parts = line.splitn(2, ':');
        let name = match parts.next() {
            Some(n) => n.trim().to_string(),
            None => continue,
        };
        let type_str = parts.next().unwrap_or("").trim();

        if type_str == "drive" {
            if first_drive.is_none() {
                first_drive = Some(name.clone());
            }
            if name == remote {
                exact_match = true;
            }
        }
    }

    let found = if exact_match { Some(remote.to_string()) } else { first_drive };
    match found {
        Some(name) => {
            let conf = remote_config(&name);
            let env_set = auth_env_set(&name, |key| std::env::var_os(key));
            let reason = sign_in_reason(conf.as_ref(), env_set, GOOGLE_CLIENT.is_some());
            ConnectionState {
                phase: if reason.is_some() {
                    ConnectionPhase::Disconnected
                } else {
                    ConnectionPhase::Connected
                },
                remote: name,
                error: reason.map(str::to_string),
            }
        }
        None => ConnectionState {
            phase: ConnectionPhase::Disconnected,
            remote: remote.to_string(),
            error: None,
        },
    }
}

/// Why the remote has to sign in, or `None` to leave it connected. `conf` is its
/// config section, `env_set` whether the environment supplies a sign-in, and
/// `own_client` whether this build has Trawl's own client.
///
/// Only a config that shows the sign-in is missing or outdated signs anyone out.
/// An unreadable config says nothing about the sign-in, and one supplied by the
/// environment is not Trawl's to judge, so both stay connected. A section with a
/// service account, `env_auth` or `client_credentials` stays connected too:
/// those are not the Google sign-in Trawl asks for. A token from a client_id of
/// its own (Trawl's, or a power user's) doesn't have to be redone.
fn sign_in_reason(
    conf: Option<&serde_json::Value>,
    env_set: bool,
    own_client: bool,
) -> Option<&'static str> {
    let conf = conf?;
    if env_set {
        return None;
    }
    let set = |k: &str| conf[k].as_str().is_some_and(|v| !v.is_empty());
    // The spellings rclone reads as true.
    let on = |k: &str| matches!(conf[k].as_str(), Some("1" | "t" | "T" | "true" | "True" | "TRUE"));
    if set("service_account_file")
        || set("service_account_credentials")
        || on("env_auth")
        || on("client_credentials")
    {
        return None;
    }
    // rclone keeps the token as a string holding a JSON object.
    let has_token = conf["token"]
        .as_str()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(t).ok())
        .is_some_and(|token| {
            ["access_token", "refresh_token"]
                .iter()
                .any(|k| token[*k].as_str().is_some_and(|v| !v.is_empty()))
        });
    if !has_token {
        return Some(SIGN_IN_UNFINISHED);
    }
    (own_client && uses_shared_client(conf)).then_some(RESIGN_IN)
}

/// True when the environment holds sign-in settings for `remote`, which rclone
/// reads on top of its config file. `get` reads one variable.
fn auth_env_set(remote: &str, get: impl Fn(&str) -> Option<OsString>) -> bool {
    let remote = remote.to_uppercase();
    [
        "TOKEN",
        "SERVICE_ACCOUNT_FILE",
        "SERVICE_ACCOUNT_CREDENTIALS",
        "ENV_AUTH",
        "CLIENT_CREDENTIALS",
    ]
    .iter()
    .any(|key| {
        [format!("RCLONE_CONFIG_{remote}_{key}"), format!("RCLONE_DRIVE_{key}")]
            .iter()
            .any(|name| get(name).is_some_and(|v| !v.is_empty()))
    })
}

fn uses_shared_client(conf: &serde_json::Value) -> bool {
    let set = |k: &str| conf[k].as_str().is_some_and(|v| !v.is_empty());
    set("token") && !set("client_id") && !set("service_account_file")
}

// ---------------------------------------------------------------------------
// 2. connect_drive
// ---------------------------------------------------------------------------

/// Launch `rclone config create <remote> drive` which opens the system browser
/// for OAuth and writes the token to rclone's config file.
///
/// Inherits stdin/stderr so the OAuth prompt/callback can proceed; stdout is
/// discarded because rclone echoes the new token there.
/// Blocks until rclone exits (the user completes the flow).
pub fn connect_drive(remote: &str) -> ConnectionState {
    // `rclone config create <name> type` — inherits stdio so OAuth can open browser
    // Re-creating an existing remote replaces it (token included).
    let mut cmd = Command::new(rclone_bin());
    cmd.args(["config", "create", remote, "drive"]);
    if let Some((id, secret)) = GOOGLE_CLIENT {
        // Read-only: Trawl only ever copies out of Drive.
        cmd.arg(format!("client_id={id}"))
            .arg(format!("client_secret={secret}"))
            .arg("scope=drive.readonly");
    }
    // On success rclone prints the new remote, OAuth token included, to stdout.
    // Discard it so the token never lands in a log.
    let status = cmd.stdout(std::process::Stdio::null()).status();

    match status {
        Ok(s) if s.success() => detect_connection(remote),
        Ok(s) => ConnectionState {
            phase: ConnectionPhase::Error,
            remote: remote.to_string(),
            error: Some(format!(
                "rclone config failed (exit {}). Re-run connection setup.",
                s.code().unwrap_or(-1)
            )),
        },
        Err(e) => {
            let msg = if e.kind() == std::io::ErrorKind::NotFound {
                "rclone not found — install rclone".to_string()
            } else {
                format!("rclone not found — install rclone ({})", e)
            };
            ConnectionState {
                phase: ConnectionPhase::Error,
                remote: remote.to_string(),
                error: Some(msg),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 3. list_source_folders
// ---------------------------------------------------------------------------

/// Serde shape for one entry from `rclone lsjson`.
#[derive(Deserialize)]
struct LsJsonEntry {
    #[serde(rename = "Path")]
    path: String,
    #[serde(rename = "Name")]
    name: String,
    #[serde(rename = "IsDir", default)]
    is_dir: bool,
}

/// List immediate child directories of the given source location.
///
/// Uses `rclone lsjson "<fs>:<subpath>" --dirs-only` (no recursion).
/// has_children is conservatively set to `true` for every dir because lsjson
/// doesn't cheaply report grandchildren — the UI will reveal "no subfolders"
/// on expand if the next level is empty.
pub fn list_source_folders(remote: &str, args: &ListSourceArgs) -> Result<Vec<FolderNode>, String> {
    let source_id = args.source_id.as_deref();
    // Listing/browsing follows shortcuts normally; skip_shortcuts only matters
    // for the recursive copy, where a shortcut loop would otherwise recurse.
    let fs = build_fs(remote, args.kind, source_id, false, false)?;

    // Build the rclone target: "<fs>:<subpath>"
    // Command args are NOT shell-interpreted, so we compose the full path as a
    // single string argument — no injection risk.
    let target = format!("{}:{}", fs, args.subpath);

    let output = Command::new(rclone_bin())
        .args([
            "lsjson",
            &target,
            "--dirs-only", // list directories only
            "--no-modtime", // skip mtime fetch for speed
        ])
        .output()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                "rclone not found — install rclone".to_string()
            } else {
                friendly_error(&e.to_string())
            }
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(friendly_error(&stderr));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let entries: Vec<LsJsonEntry> =
        serde_json::from_str(&stdout).map_err(|e| format!("Failed to parse rclone output: {}", e))?;

    let mut nodes: Vec<FolderNode> = entries
        .into_iter()
        .filter(|e| e.is_dir)
        .map(|e| {
            // Build the relative path from the source root.
            // If we're at the root (subpath is empty) the path IS the name.
            // Otherwise prefix the current subpath.
            let path = if args.subpath.is_empty() {
                e.path.clone()
            } else {
                // Normalise: strip trailing slash from subpath just in case.
                format!("{}/{}", args.subpath.trim_end_matches('/'), e.path)
            };
            FolderNode {
                path,
                name: e.name,
                has_children: true, // conservative — expand reveals emptiness
            }
        })
        .collect();

    nodes.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    Ok(nodes)
}

// ---------------------------------------------------------------------------
// 4. resolve_source_name
// ---------------------------------------------------------------------------

/// Best-effort human display name for a source root. Never errors.
/// Returns an EMPTY string when the name can't be resolved; callers treat ""
/// as "unknown" and fall back to a placeholder label.
pub fn resolve_source_name(remote: &str, kind: SourceKind, source_id: Option<&str>) -> String {
    match kind {
        SourceKind::SharedWithMe => "Shared with me".to_string(),
        SourceKind::FolderId => {
            let id = source_id.unwrap_or("").trim();
            if !is_valid_drive_id(id) {
                return String::new();
            }
            drive_folder_name(remote, id).unwrap_or_default()
        }
    }
}

/// The folder's own name, from the Drive API (`files.get`). rclone can't give
/// us this: `lsjson --stat` on a `root_folder_id` remote reports the root with
/// an empty Name. We borrow the OAuth token rclone keeps in its config.
fn drive_folder_name(remote: &str, id: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct File {
        name: String,
    }
    let url = format!(
        "https://www.googleapis.com/drive/v3/files/{id}?fields=name&supportsAllDrives=true"
    );
    let mut refreshed = false;
    for attempt in 0..5 {
        let token = drive_access_token(remote)?;
        match ureq::get(&url)
            .set("Authorization", &format!("Bearer {token}"))
            .timeout(Duration::from_secs(15))
            .call()
        {
            Ok(resp) => {
                return resp.into_json::<File>().ok().map(|f| f.name).filter(|n| !n.is_empty())
            }
            // Expired token: any rclone API call refreshes it and saves it back.
            Err(ureq::Error::Status(401, _)) if !refreshed => {
                refreshed = true;
                let _ = Command::new(rclone_bin()).args(["about", &format!("{remote}:")]).output();
            }
            // Rate limited (rclone's shared client hits this often) or a Google
            // hiccup: back off and retry. Any other 403 is a real "no access".
            Err(ureq::Error::Status(code, resp)) => {
                let retry = code == 429
                    || code >= 500
                    || (code == 403
                        && resp.into_string().unwrap_or_default().to_lowercase().contains("ratelimitexceeded"));
                if !retry {
                    return None;
                }
                std::thread::sleep(Duration::from_secs(1 << attempt));
            }
            Err(_) => return None,
        }
    }
    None
}

/// `access_token` from the remote's `token` entry in rclone's config.
fn drive_access_token(remote: &str) -> Option<String> {
    let token: serde_json::Value = serde_json::from_str(remote_config(remote)?["token"].as_str()?).ok()?;
    token["access_token"].as_str().map(str::to_string)
}

// ---------------------------------------------------------------------------
// 5. run_sync (async, streaming)
// ---------------------------------------------------------------------------

/// Serde shapes for rclone's --use-json-log output.
///
/// rclone emits one JSON object per line to stderr. Two main shapes:
///
/// Stats line (level "notice", msg contains "Transferred:" or object is empty):
///   { "level":"notice", "msg":"Transferred: ...", "stats": { "bytes":…, "totalBytes":…,
///     "transfers":…, "totalTransfers":…, "speed":…, "eta":… } }
///
/// Log line:
///   { "level":"info"|"notice"|"error"|"warning",
///     "msg":"some message", "object":"optional/path" }
///
/// We decode into a single flexible struct.
#[derive(Deserialize, Default)]
struct RcloneJsonLine {
    #[serde(default)]
    level: String,
    #[serde(default)]
    msg: String,
    #[serde(default)]
    object: String,
    #[serde(default)]
    stats: Option<RcloneStats>,
}

#[derive(Deserialize, Default, Clone)]
struct RcloneStats {
    #[serde(default)]
    bytes: i64,
    #[serde(rename = "totalBytes", default)]
    total_bytes: i64,
    #[serde(default)]
    transfers: i64,
    #[serde(rename = "totalTransfers", default)]
    total_transfers: i64,
    #[serde(default)]
    speed: f64,
    #[serde(default)]
    eta: Option<f64>,
    /// rclone reports the running error count here. Per the product spec a run
    /// is only "succeeded" when errors == 0, so we track the max seen.
    #[serde(default)]
    errors: i64,
}

/// Where replaced files are parked when a mapping has `protect_local_edits`.
///
/// A hidden, timestamped folder beside the destination — NOT inside it, because
/// rclone rejects a `--backup-dir` that overlaps the destination, and because a
/// backup folder inside the tree would itself look like content to sync. Being
/// on the same volume keeps the move a rename instead of a full re-copy.
///
/// Returns `None` when the destination has no parent (a filesystem root), where
/// there is nowhere safe to put it.
fn backup_dir_for(dest_abs: &Path, run_id: i64) -> Option<PathBuf> {
    let parent = dest_abs.parent()?;
    let name = dest_abs.file_name()?.to_string_lossy().into_owned();
    Some(
        parent
            .join(".trawl-replaced")
            .join(name)
            .join(format!("run-{run_id}")),
    )
}

/// A running rclone job: the child process plus a cancel flag set by `cancel()`.
/// Keeping the flag alongside the child lets `run_sync` distinguish a real
/// cancellation from a normal completion that merely raced with a late cancel.
pub struct Job {
    /// rclone child process (gdrive). None for the pCloud engine, which has no
    /// subprocess and cooperatively checks `cancel` between files.
    pub child: Option<Child>,
    /// Shared cancel flag — set by `cancel()`, observed by both engines.
    pub cancel: Arc<std::sync::atomic::AtomicBool>,
}

/// Maximum log lines kept in the progress snapshot sent to the UI.
const MAX_LOG_LINES: usize = 50;

/// Hard cap on a single log line's length (defends against a maliciously huge
/// Drive object name blowing up the JSON-log line / the UI payload).
const MAX_LOG_LINE_CHARS: usize = 400;

/// Throttle: minimum gap between emitted progress events (milliseconds).
const EMIT_INTERVAL_MS: u64 = 300;

/// Stats ticks (~1s each, from `--stats 1s`) between destination liveness
/// checks while a run is in flight. See the `dest_lost` guard in `run_sync`.
const DEST_CHECK_EVERY_TICKS: u32 = 30;

/// A liveness stat that takes longer than this means the mount is wedged, not
/// merely slow — a hung SMB/NFS share blocks `stat` indefinitely.
pub const DEST_CHECK_TIMEOUT: Duration = Duration::from_secs(45);

/// Run `f` on its own std thread and wait up to `dur` for it to finish.
/// Returns `None` on timeout.
///
/// ponytail: a timed-out closure's thread is leaked — there is no
/// cancellation, so a thread blocked on a wedged mount just sits there
/// forever. Acceptable because the caller is already reporting failure and
/// moving on; a cancellable worker pool would be the upgrade if leaked
/// threads ever pile up in practice.
pub fn with_timeout<T: Send + 'static>(dur: Duration, f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(dur).ok()
}

/// The message shown when a destination stops responding — used both by the
/// pre-flight check (`prepare_dest_bounded`) and the mid-run liveness probe in
/// `run_sync`, so the text exists in exactly one place.
fn dest_unreachable_msg(dest: &str) -> String {
    format!(
        "Destination stopped responding — \u{201c}{}\u{201d} is unreachable. \
         Reconnect it and sync again.",
        dest
    )
}

/// Pre-flight destination check + creation, bounded by `DEST_CHECK_TIMEOUT` so
/// a wedged mount can't hang a sync indefinitely. Checks the volume is really
/// mounted (see `store::check_dest_available`) then creates the folder.
pub fn prepare_dest_bounded(dest: &Path) -> Result<(), String> {
    let dest_owned = dest.to_path_buf();
    let dest_str = dest.display().to_string();
    match with_timeout(DEST_CHECK_TIMEOUT, move || {
        crate::store::check_dest_available(&dest_owned)?;
        std::fs::create_dir_all(&dest_owned).map_err(|e| {
            format!("Cannot create destination folder \u{201c}{}\u{201d}: {}", dest_owned.display(), e)
        })
    }) {
        Some(result) => result,
        None => Err(dest_unreachable_msg(&dest_str)),
    }
}

/// Run `rclone copy` for a single mapping, streaming progress snapshots to
/// `emit` as the run proceeds.
///
/// # Arguments
/// - `emit`      — Callback invoked with each progress snapshot.
/// - `jobs`      — Shared map of active Child processes, keyed by run_id.
/// - `remote`    — rclone remote name (e.g. "gdrive").
/// - `mapping`   — The saved mapping to execute.
/// - `dest_abs`  — Absolute filesystem path for the destination.
/// - `run_id`    — Unique ID for this run (monotonic i64 from the commands layer).
pub async fn run_sync(
    emit: ProgressFn,
    jobs: Arc<Mutex<HashMap<i64, Job>>>,
    remote: String,
    mapping: Mapping,
    dest_abs: PathBuf,
    run_id: i64,
) -> RunProgress {
    // ---------- build rclone source fs ----------
    let fs = match build_fs(
        &remote,
        mapping.source_kind,
        mapping.source_id.as_deref(),
        mapping.acknowledge_abuse,
        mapping.skip_shortcuts,
    ) {
        Ok(f) => f,
        Err(e) => {
            let progress = RunProgress {
                run_id,
                mapping_id: mapping.id.clone(),
                name: mapping.source_name.clone(),
                src: String::new(),
                dest: dest_abs.display().to_string(),
                status: MappingStatus::Failed,
                bytes_done: 0,
                bytes_total: 0,
                files_done: 0,
                files_total: 0,
                speed: 0.0,
                eta_sec: 0.0,
                log: vec![RunLogLine {
                    text: e.clone(),
                    kind: RunLogKind::Error,
                }],
                error: Some(e),
            };
            emit(&progress);
            return progress;
        }
    };

    let src_label = format!("{}:{}", fs, mapping.source_subpath);
    let dest_str = dest_abs.display().to_string();

    // ---------- ensure destination directory exists ----------
    // Pre-flight: clear message when the destination volume isn't mounted,
    // bounded so a wedged mount can't hang the run before it even starts.
    let dir_result = tokio::task::spawn_blocking({
        let dest_abs = dest_abs.clone();
        move || prepare_dest_bounded(&dest_abs)
    })
    .await
    .unwrap_or_else(|e| Err(format!("Internal error (thread panic): {}", e)));
    if let Err(msg) = dir_result {
        let progress = RunProgress {
            run_id,
            mapping_id: mapping.id.clone(),
            name: mapping.source_name.clone(),
            src: src_label.clone(),
            dest: dest_str.clone(),
            status: MappingStatus::Failed,
            bytes_done: 0,
            bytes_total: 0,
            files_done: 0,
            files_total: 0,
            speed: 0.0,
            eta_sec: 0.0,
            log: vec![RunLogLine {
                text: msg.clone(),
                kind: RunLogKind::Error,
            }],
            error: Some(msg),
        };
        emit(&progress);
        return progress;
    }

    // ---------- spawn rclone copy ----------
    // Args:
    //   rclone copy <src> <dest>
    //     --use-json-log        → machine-readable JSON per line on stderr
    //     --stats 1s            → emit stats every second
    //     --stats-log-level NOTICE → stats appear in JSON log stream
    //     --create-empty-src-dirs → mirror empty directories
    //     -v                    → verbose — includes per-file Copied/Failed notices
    let mut args: Vec<String> = vec![
        "copy".into(),
        src_label.clone(),
        dest_str.clone(),
        "--use-json-log".into(),
        "--stats".into(),
        "1s".into(),
        "--stats-log-level".into(),
        "NOTICE".into(),
        "--create-empty-src-dirs".into(),
        "-v".into(),
    ];

    // ---------- protect local edits ----------
    // Default behaviour makes the destination a strict replica: a file edited in
    // place differs from the source, and "differs" is what triggers a
    // re-download, so the edit is destroyed silently with nothing to recover.
    // Two flags together close that hole:
    //   --update     → never replace a file that is NEWER at the destination,
    //                  which is exactly the shape of a local edit.
    //   --backup-dir → if a file IS replaced (the source genuinely changed and
    //                  is newer), move the old copy aside instead of
    //                  overwriting it. This covers the case --update cannot.
    // The backup dir MUST live outside the destination tree or rclone refuses
    // to run, so it goes in a hidden sibling folder on the same volume — same
    // filesystem means rclone renames rather than re-copies.
    if mapping.protect_local_edits {
        if let Some(backup) = backup_dir_for(&dest_abs, run_id) {
            args.push("--update".into());
            args.push("--backup-dir".into());
            args.push(backup.display().to_string());
        } else {
            // No usable sibling (dest is a filesystem root) — --update alone
            // still protects edits; only the replaced-by-newer-source case
            // loses its safety net.
            args.push("--update".into());
        }
    }

    let mut child = match tokio::process::Command::new(rclone_bin())
        .args(&args)
        .stderr(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null()) // rclone copy sends everything to stderr with --use-json-log
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            let msg = if e.kind() == std::io::ErrorKind::NotFound {
                "rclone not found — install rclone".to_string()
            } else {
                friendly_error(&e.to_string())
            };
            let progress = RunProgress {
                run_id,
                mapping_id: mapping.id.clone(),
                name: mapping.source_name.clone(),
                src: src_label.clone(),
                dest: dest_str.clone(),
                status: MappingStatus::Failed,
                bytes_done: 0,
                bytes_total: 0,
                files_done: 0,
                files_total: 0,
                speed: 0.0,
                eta_sec: 0.0,
                log: vec![RunLogLine { text: msg.clone(), kind: RunLogKind::Error }],
                error: Some(msg),
            };
            emit(&progress);
            return progress;
        }
    };

    // Take stderr before inserting into jobs (Child is moved)
    let stderr = child.stderr.take().expect("stderr was piped");

    // Register child in the shared jobs map so cancel() can kill it.
    // cancel() flips the shared `cancel` flag in place (and kills the child);
    // run_sync stays the sole owner that waits/reaps the child.
    {
        let mut guard = jobs.lock().await;
        guard.insert(
            run_id,
            Job {
                child: Some(child),
                cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
        );
    }

    // ---------- stream stderr ----------
    let mut lines = BufReader::new(stderr).lines();

    let mut progress = RunProgress {
        run_id,
        mapping_id: mapping.id.clone(),
        name: mapping.source_name.clone(),
        src: src_label.clone(),
        dest: dest_str.clone(),
        status: MappingStatus::Running,
        bytes_done: 0,
        bytes_total: 0,
        files_done: 0,
        files_total: 0,
        speed: 0.0,
        eta_sec: 0.0,
        log: vec![RunLogLine {
            text: format!("Starting copy: {} → {}", src_label, dest_str),
            kind: RunLogKind::Meta,
        }],
        error: None,
    };

    emit(&progress);

    let mut last_emit = Instant::now();
    let mut error_lines: Vec<String> = Vec::new();
    let mut had_errors = false;
    let mut max_errors: i64 = 0; // highest stats.errors seen (spec: success ⇒ errors == 0)
    // Folder-loop guard: set to the repeated folder name when a source cycle is
    // detected (see runaway_component), which then aborts the run.
    let mut loop_culprit: Option<String> = None;
    // Destination-lost guard: set when the volume disappears mid-run, which then
    // aborts the run. Pre-flight `check_dest_available` is not enough — a share
    // that drops *during* a run leaves rclone reading an empty destination, so it
    // re-queues the entire source and re-downloads files that are already there.
    let mut dest_lost: Option<String> = None;
    let mut ticks_since_dest_check: u32 = 0;

    while let Ok(Some(line)) = lines.next_line().await {
        let parsed: RcloneJsonLine = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => {
                // Non-JSON line — treat as raw info
                push_log(
                    &mut progress.log,
                    RunLogLine { text: line, kind: RunLogKind::Info },
                );
                continue;
            }
        };

        // ---------- stats update ----------
        if let Some(stats) = &parsed.stats {
            progress.bytes_done = stats.bytes;
            progress.bytes_total = stats.total_bytes;
            progress.files_done = stats.transfers;
            progress.files_total = stats.total_transfers;
            progress.speed = stats.speed;
            progress.eta_sec = stats.eta.unwrap_or(0.0);
            max_errors = max_errors.max(stats.errors);

            // ---------- destination liveness ----------
            // Only on stats ticks, so this costs one stat per ~30s. A wedged
            // mount blocks `stat` forever, hence the timeout — a check that
            // cannot complete IS the failure we are looking for.
            ticks_since_dest_check += 1;
            if ticks_since_dest_check >= DEST_CHECK_EVERY_TICKS {
                ticks_since_dest_check = 0;
                let probe = dest_abs.clone();
                let verdict = tokio::time::timeout(
                    DEST_CHECK_TIMEOUT,
                    tokio::task::spawn_blocking(move || crate::store::check_dest_available(&probe)),
                )
                .await;
                let lost = match verdict {
                    Ok(Ok(Err(msg))) => Some(msg),
                    Err(_) => Some(dest_unreachable_msg(&dest_str)),
                    // Join error (blocking task panicked) or a healthy check.
                    Ok(Err(_)) | Ok(Ok(Ok(()))) => None,
                };
                if let Some(msg) = lost {
                    dest_lost = Some(msg);
                    let mut guard = jobs.lock().await;
                    if let Some(job) = guard.get_mut(&run_id) {
                        if let Some(child) = job.child.as_mut() {
                            let _ = child.start_kill();
                        }
                    }
                    break;
                }
            }
        }

        // ---------- folder-loop guard ----------
        // A source cycle makes rclone recurse forever, re-copying the same files
        // at ever-deeper paths until the OS path limit — a single run can balloon
        // to hundreds of GB. Catch the repeated-path signature early and hard-kill
        // rclone before that happens. Only the first hit matters.
        if loop_culprit.is_none() {
            if let Some(name) = runaway_component(&parsed.object) {
                loop_culprit = Some(name);
                {
                    let mut guard = jobs.lock().await;
                    if let Some(job) = guard.get_mut(&run_id) {
                        if let Some(child) = job.child.as_mut() {
                            let _ = child.start_kill();
                        }
                    }
                }
                break;
            }
        }

        // ---------- log line ----------
        let (kind, relevant) = classify_log_line(&parsed);
        if relevant {
            let text = format_log_text(&parsed);
            if matches!(kind, RunLogKind::Error) {
                had_errors = true;
                error_lines.push(text.clone());
            }
            // Detect "Copied" → mark as success-flavour
            let actual_kind = if parsed.msg.contains("Copied") || parsed.msg.starts_with("Copied") {
                RunLogKind::Success
            } else {
                kind
            };
            push_log(&mut progress.log, RunLogLine { text, kind: actual_kind });
        }

        // ---------- throttled emit ----------
        let now = Instant::now();
        if now.duration_since(last_emit) >= Duration::from_millis(EMIT_INTERVAL_MS)
            || parsed.stats.is_some()
        {
            emit(&progress);
            last_emit = now;
        }
    }

    // ---------- wait for child ----------
    // Remove the Job from the map (capturing the cancel flag), DROP the guard,
    // then await wait() OUTSIDE the lock so a stalled wait never blocks cancel()
    // or other job registration.
    let (mut child, was_cancelled) = {
        let mut guard = jobs.lock().await;
        match guard.remove(&run_id) {
            Some(job) => (
                job.child,
                job.cancel.load(std::sync::atomic::Ordering::SeqCst),
            ),
            None => (None, false),
        }
    };
    let exit_status = match child.as_mut() {
        Some(c) => c.wait().await.ok(),
        None => None,
    };

    // ---------- finalize status ----------
    // Why this run failed, in one self-contained sentence. It becomes both the
    // closing error line in the run log and the mapping's persisted
    // `last_error`, so it must never lean on surrounding context — the card
    // shows it alone, and push_log caps the log at MAX_LOG_LINES, so earlier
    // lines may be gone even in the run view.
    let mut failure_reason: Option<String> = None;

    // `was_cancelled` is authoritative: cancel() set it BEFORE the stream ended.
    // A cancel that races in after normal completion (child already removed)
    // leaves was_cancelled == false, so a finished run is never mislabeled.
    let final_status = if was_cancelled {
        MappingStatus::Cancelled
    } else if let Some(msg) = &dest_lost {
        // We killed rclone on purpose after the destination volume vanished.
        // Report it as the mount problem it is, not as an rclone crash.
        failure_reason = Some(msg.clone());
        MappingStatus::Failed
    } else if loop_culprit.is_some() {
        // We killed rclone on purpose after detecting a source folder loop.
        MappingStatus::Failed
    } else {
        match exit_status {
            None => {
                failure_reason = Some(
                    "rclone ended without reporting an exit status — it was killed or crashed."
                        .to_string(),
                );
                MappingStatus::Failed
            }
            Some(status) if status.success() && !had_errors && max_errors == 0 => {
                MappingStatus::Succeeded
            }
            Some(status) => {
                // Check for 403 abuse-flagged in collected errors
                let stderr_tail = error_lines.join("\n");
                failure_reason = Some(if is_abuse_flagged(&stderr_tail) {
                    "403 abuse-flagged file — enable Acknowledge abuse on this mapping"
                        .to_string()
                } else if !error_lines.is_empty() {
                    friendly_error(&stderr_tail)
                } else {
                    format!("rclone exited with code {}", status.code().unwrap_or(-1))
                });
                MappingStatus::Failed
            }
        }
    };

    // Detailed, actionable log line for the lost-destination case. Explains why
    // the run was stopped early rather than left to re-copy the whole source.
    if let Some(msg) = &dest_lost {
        push_log(
            &mut progress.log,
            RunLogLine {
                text: format!(
                    "Stopped: {} Nothing was deleted — the copy was halted before it could \
                     re-transfer files that are already on the destination.",
                    msg
                ),
                kind: RunLogKind::Error,
            },
        );
    }

    // Detailed, actionable log line for the loop case (shown in the run log).
    if let Some(culprit) = &loop_culprit {
        push_log(
            &mut progress.log,
            RunLogLine {
                text: format!(
                    "Stopped: source contains a folder loop — “{}” is nested inside itself, so \
                     the copy would recurse forever. Fix the folder at the source (remove the \
                     duplicate/looping subfolder) or exclude it, then re-sync.",
                    culprit
                ),
                kind: RunLogKind::Error,
            },
        );
    }

    progress.status = final_status;

    if matches!(final_status, MappingStatus::Failed) {
        // The folder-loop case gets a short reason of its own; the full
        // explanation is already in the log above.
        if loop_culprit.is_some() {
            failure_reason = Some(format!(
                "Folder loop in source (“{}”) — fix or exclude it, then re-sync.",
                loop_culprit.as_deref().unwrap_or_default()
            ));
        }
        // A failed run always carries *some* reason — never a bare pointer to
        // errors the reader may not have.
        failure_reason
            .get_or_insert_with(|| "Run failed — rclone reported no detail.".to_string());
    }
    progress.error = failure_reason.clone();

    // Summary line — the closing entry in the run log.
    let summary = match final_status {
        MappingStatus::Succeeded => format!(
            "Done — {} files, {} transferred",
            progress.files_done,
            format_bytes(progress.bytes_done)
        ),
        MappingStatus::Cancelled => "Run cancelled.".to_string(),
        MappingStatus::Failed => failure_reason.unwrap_or_default(),
        _ => String::new(),
    };
    if !summary.is_empty() {
        let summary_kind = match final_status {
            MappingStatus::Succeeded => RunLogKind::Success,
            MappingStatus::Cancelled => RunLogKind::Notice,
            _ => RunLogKind::Error,
        };
        push_log(&mut progress.log, RunLogLine { text: summary, kind: summary_kind });
    }

    emit(&progress);
    progress
}

// ---------------------------------------------------------------------------
// 6. cancel
// ---------------------------------------------------------------------------

/// Request cancellation of the rclone child for `run_id`. We flip the Job's
/// `cancelled` flag IN PLACE and kill the child, leaving ownership/reaping to
/// `run_sync` (which will observe EOF, wait the child, and finalize as
/// Cancelled). If the job is already gone (run finished), this is a no-op — so
/// a late cancel can never turn a completed run into a "cancelled" one.
pub async fn cancel(jobs: Arc<Mutex<HashMap<i64, Job>>>, run_id: i64) {
    let mut guard = jobs.lock().await;
    if let Some(job) = guard.get_mut(&run_id) {
        // Flag is observed by both engines; rclone also gets a hard kill.
        job.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(child) = job.child.as_mut() {
            let _ = child.start_kill();
        }
    }
}

// ---------------------------------------------------------------------------
// 7. friendly_error
// ---------------------------------------------------------------------------

/// Map common rclone stderr snippets to user-facing messages.
/// Never leaks full stack traces.
pub fn friendly_error(stderr_tail: &str) -> String {
    let s = stderr_tail.to_lowercase();

    if s.contains("executable file not found")
        || s.contains("no such file")
        || s.contains("not found in $path")
        || s.contains("rclone: command not found")
    {
        return "rclone not found — install rclone".to_string();
    }

    if is_abuse_flagged(stderr_tail) {
        return "403 abuse-flagged file — enable Acknowledge abuse on this mapping".to_string();
    }

    if s.contains("403") || s.contains("forbidden") || s.contains("access denied") {
        return "Access denied — check your Google Drive permissions".to_string();
    }

    if s.contains("404") || s.contains("couldn't find") || s.contains("not found") {
        return "Folder not found or you don't have access".to_string();
    }

    if s.contains("401")
        || s.contains("oauth")
        || s.contains("token")
        || s.contains("auth")
        || s.contains("expired")
    {
        return "Google authorization failed — reconnect".to_string();
    }

    if s.contains("rate limit") || s.contains("429") || s.contains("user rate limit") {
        return "Google Drive rate limit hit — the next run will retry automatically".to_string();
    }

    if s.contains("timeout") || s.contains("timed out") {
        return "Connection timed out — check your network and try again".to_string();
    }

    // Fall back to the last non-empty line of the tail, trimmed.
    let meaningful = stderr_tail
        .lines()
        .rev()
        .map(|l| l.trim())
        .find(|l| !l.is_empty())
        .unwrap_or("Unknown error — check logs for details");

    // Trim to ≤ 200 chars so we never dump a stack trace into the UI.
    if meaningful.len() > 200 {
        format!("{}…", &meaningful[..197])
    } else {
        meaningful.to_string()
    }
}

// ---------------------------------------------------------------------------
// Private helpers
// ---------------------------------------------------------------------------

/// Keep the log ring at ≤ MAX_LOG_LINES by dropping oldest entries.
/// Long lines are truncated to MAX_LOG_LINE_CHARS so a hostile object name
/// can't bloat the event payload.
fn push_log(log: &mut Vec<RunLogLine>, mut line: RunLogLine) {
    if line.text.chars().count() > MAX_LOG_LINE_CHARS {
        let truncated: String = line.text.chars().take(MAX_LOG_LINE_CHARS).collect();
        line.text = format!("{truncated}…");
    }
    log.push(line);
    if log.len() > MAX_LOG_LINES {
        log.drain(0..log.len() - MAX_LOG_LINES);
    }
}

/// Classify a parsed JSON log line into a (RunLogKind, is_relevant) pair.
/// Stats-only lines are not pushed to the visible log.
fn classify_log_line(parsed: &RcloneJsonLine) -> (RunLogKind, bool) {
    // Lines whose sole purpose is carrying stats data are identified by having
    // no meaningful msg or an empty object field AND having stats present.
    // We suppress pure-stats lines from the log (they're surfaced as numbers).
    let msg = parsed.msg.trim();
    if msg.is_empty() {
        return (RunLogKind::Info, false);
    }

    // Suppress rclone's own "Transferred:", "Checks:", "Elapsed time:" stats summary
    // lines that get duplicated from the numeric stats block.
    if msg.starts_with("Transferred:")
        || msg.starts_with("Checks:")
        || msg.starts_with("Elapsed time:")
        || msg.starts_with("ETA")
    {
        return (RunLogKind::Notice, false);
    }

    let kind = match parsed.level.as_str() {
        "error" | "critical" => RunLogKind::Error,
        "warning" => RunLogKind::Error, // surface warnings prominently
        "notice" => RunLogKind::Notice,
        _ => RunLogKind::Info,
    };

    (kind, true)
}

/// Format a log line for display: "object: msg" or just "msg".
fn format_log_text(parsed: &RcloneJsonLine) -> String {
    let obj = parsed.object.trim();
    let msg = parsed.msg.trim();
    if obj.is_empty() {
        msg.to_string()
    } else {
        format!("{}: {}", obj, msg)
    }
}

/// Returns true when the stderr snippet indicates a Drive 403 abuse/malware block.
fn is_abuse_flagged(stderr: &str) -> bool {
    let s = stderr.to_lowercase();
    (s.contains("403") || s.contains("forbidden"))
        && (s.contains("abuse") || s.contains("malware") || s.contains("cannotdownloadabusivefile"))
}

/// Detect a "folder loop" in an rclone object path.
///
/// A source cycle — e.g. a Google Drive folder that is multi-parented into one
/// of its own descendants, or duplicate same-named folders that point back at
/// each other — makes rclone recurse without end, emitting paths where the same
/// directory name repeats over and over (…/A/B/A/B/A/B/…). It re-copies the same
/// files at ever-deeper paths until the OS path limit, so a single run can
/// balloon to hundreds of GB. Genuine media/asset trees don't repeat one folder
/// name this many times in a single path, so a repeat count at or above the
/// threshold is a reliable loop signal.
///
/// Returns the offending folder name so the caller can name it in the error.
///
/// The threshold is deliberately > 4 to avoid tripping on legitimately
/// self-similar trees (e.g. nested `node_modules`); loops are unbounded, so any
/// finite threshold still catches them — just a few levels deeper.
fn runaway_component(path: &str) -> Option<String> {
    const MAX_SAME_COMPONENT: usize = 5;
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for comp in path.split('/').filter(|c| !c.is_empty()) {
        let n = counts.entry(comp).or_insert(0);
        *n += 1;
        if *n >= MAX_SAME_COMPONENT {
            return Some(comp.to_string());
        }
    }
    None
}

/// Format bytes into a human-readable string (B / KiB / MiB / GiB).
fn format_bytes(bytes: i64) -> String {
    const KIB: i64 = 1024;
    const MIB: i64 = KIB * 1024;
    const GIB: i64 = MIB * 1024;
    if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{} B", bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Live: `TRAWL_DRIVE_ID=<folder id> cargo test -p trawl-core -- --ignored drive_name`
    #[test]
    #[ignore]
    fn drive_name_resolves_live() {
        let id = std::env::var("TRAWL_DRIVE_ID").expect("set TRAWL_DRIVE_ID");
        let name = resolve_source_name("gdrive", SourceKind::FolderId, Some(&id));
        assert!(!name.is_empty());
        println!("{name}");
    }

    #[test]
    fn only_shared_client_sign_ins_need_signing_in_again() {
        let j = |v: &str| serde_json::from_str::<serde_json::Value>(v).unwrap();
        assert!(uses_shared_client(&j(r#"{"type":"drive","token":"{}"}"#)));
        assert!(uses_shared_client(&j(r#"{"type":"drive","token":"{}","client_id":""}"#)));
        assert!(!uses_shared_client(&j(r#"{"type":"drive","token":"{}","client_id":"mine"}"#)));
        assert!(!uses_shared_client(&j(r#"{"type":"drive","service_account_file":"/k.json"}"#)));
        assert!(!uses_shared_client(&j(r#"{"type":"drive"}"#)));
    }

    #[test]
    fn only_unfinished_sign_ins_are_reported_unfinished() {
        let j = |v: &str| serde_json::from_str::<serde_json::Value>(v).unwrap();
        let reason = |v: &str| sign_in_reason(Some(&j(v)), false, false);
        for signed_in in [
            r#"{"type":"drive","token":"{\"access_token\":\"a\"}"}"#,
            r#"{"type":"drive","token":"{\"refresh_token\":\"r\"}"}"#,
            r#"{"type":"drive","service_account_file":"/k.json"}"#,
            r#"{"type":"drive","service_account_credentials":"{}"}"#,
            r#"{"type":"drive","env_auth":"true"}"#,
            r#"{"type":"drive","client_credentials":"true"}"#,
        ] {
            assert_eq!(reason(signed_in), None, "{signed_in}");
        }
        for unfinished in [
            r#"{"type":"drive"}"#,
            r#"{"type":"drive","scope":"drive.readonly","client_id":"id","client_secret":"s"}"#,
            r#"{"type":"drive","token":""}"#,
            r#"{"type":"drive","token":"not-json"}"#,
            r#"{"type":"drive","token":"{}"}"#,
            r#"{"type":"drive","token":"null"}"#,
            r#"{"type":"drive","env_auth":"false"}"#,
        ] {
            assert_eq!(reason(unfinished), Some(SIGN_IN_UNFINISHED), "{unfinished}");
        }
    }

    #[test]
    fn auth_env_set_sees_every_sign_in_variable() {
        let with = |set: &'static str, value: &'static str| {
            auth_env_set("gdrive", |key| (key == set).then(|| OsString::from(value)))
        };
        for name in [
            "RCLONE_CONFIG_GDRIVE_TOKEN",
            "RCLONE_CONFIG_GDRIVE_SERVICE_ACCOUNT_FILE",
            "RCLONE_CONFIG_GDRIVE_SERVICE_ACCOUNT_CREDENTIALS",
            "RCLONE_CONFIG_GDRIVE_ENV_AUTH",
            "RCLONE_CONFIG_GDRIVE_CLIENT_CREDENTIALS",
            "RCLONE_DRIVE_TOKEN",
            "RCLONE_DRIVE_SERVICE_ACCOUNT_FILE",
            "RCLONE_DRIVE_SERVICE_ACCOUNT_CREDENTIALS",
            "RCLONE_DRIVE_ENV_AUTH",
            "RCLONE_DRIVE_CLIENT_CREDENTIALS",
        ] {
            assert!(with(name, "x"), "{name}");
        }
        // Any value counts: Trawl doesn't judge it.
        assert!(with("RCLONE_DRIVE_ENV_AUTH", "false"));
        assert!(!auth_env_set("gdrive", |_| None));
        assert!(!with("RCLONE_DRIVE_TOKEN", ""));
        assert!(!with("RCLONE_CONFIG_OTHER_TOKEN", "x"));
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            // A path need not be UTF-8, and it still counts.
            assert!(auth_env_set("gdrive", |key| {
                (key == "RCLONE_DRIVE_SERVICE_ACCOUNT_FILE").then(|| OsString::from_vec(vec![0xFF]))
            }));
        }
    }

    #[test]
    fn sign_in_reason_with_trawls_own_client() {
        let j = |v: &str| serde_json::from_str::<serde_json::Value>(v).unwrap();
        let reason = |v: &str, env_set: bool| sign_in_reason(Some(&j(v)), env_set, true);
        let abandoned = r#"{"type":"drive","scope":"drive.readonly","client_id":"id","client_secret":"s"}"#;
        let shared = r#"{"type":"drive","token":"{\"access_token\":\"a\"}"}"#;
        let own = r#"{"type":"drive","token":"{\"access_token\":\"a\"}","client_id":"mine"}"#;
        let empty = r#"{"type":"drive","token":"{}"}"#;
        let service = r#"{"type":"drive","token":"{}","service_account_credentials":"{}"}"#;

        assert_eq!(sign_in_reason(None, false, true), None);
        assert_eq!(reason(abandoned, true), None);
        assert_eq!(reason(service, false), None);
        assert_eq!(reason(shared, true), None);
        assert_eq!(reason(own, false), None);
        assert_eq!(reason(empty, false), Some(SIGN_IN_UNFINISHED));
        assert_eq!(reason(shared, false), Some(RESIGN_IN));
        assert_eq!(sign_in_reason(Some(&j(shared)), false, false), None);
    }

    #[test]
    fn runaway_component_flags_a_folder_loop() {
        // The real Yosh Studios loop: Mini Poster Size ⟷ Spider Man Poster -Final.
        let looped = "Spider Man Poster/Mini Poster Size/Spider Man Poster -Final/\
                      Mini Poster Size/Spider Man Poster -Final/Mini Poster Size/\
                      Spider Man Poster -Final/Mini Poster Size/Spider Man Poster -Final/\
                      Mini Poster Size/small.3mf";
        assert_eq!(runaway_component(looped).as_deref(), Some("Mini Poster Size"));
    }

    #[test]
    fn runaway_component_ignores_normal_paths() {
        assert_eq!(
            runaway_component("Posters/Spider Man/Mini Poster Size/Final/render.png"),
            None
        );
        assert_eq!(runaway_component(""), None);
    }

    #[test]
    fn runaway_component_tolerates_a_few_repeats_below_threshold() {
        // A folder name repeating up to 4× is fine — only a runaway loop trips it.
        assert_eq!(runaway_component("a/a/a/a/leaf.txt"), None);
    }

    #[test]
    fn backup_dir_sits_beside_the_destination_never_inside_it() {
        let dest = PathBuf::from("/Volumes/stl/Yosh Studios/July Giga Tier 2026");
        let b = backup_dir_for(&dest, 42).expect("dest has a parent");
        // rclone refuses a --backup-dir that overlaps the destination, and a
        // backup inside the tree would itself get treated as syncable content.
        assert!(!b.starts_with(&dest), "backup dir must not be inside dest: {b:?}");
        assert_eq!(
            b,
            PathBuf::from(
                "/Volumes/stl/Yosh Studios/.trawl-replaced/July Giga Tier 2026/run-42"
            )
        );
        // Same volume, so rclone moves rather than re-copies.
        assert!(b.starts_with("/Volumes/stl"));
    }

    #[test]
    fn backup_dir_is_none_at_a_filesystem_root() {
        assert!(backup_dir_for(Path::new("/"), 1).is_none());
    }

    #[test]
    fn with_timeout_returns_none_when_closure_hangs() {
        let result = with_timeout(Duration::from_millis(100), || {
            std::thread::sleep(Duration::from_secs(2));
            42
        });
        assert_eq!(result, None);
    }

    #[test]
    fn with_timeout_returns_some_for_a_fast_closure() {
        let result = with_timeout(Duration::from_millis(100), || 42);
        assert_eq!(result, Some(42));
    }

    #[test]
    fn prepare_dest_bounded_creates_dir() {
        let base = std::env::temp_dir().join(format!(
            "trawl_prepare_dest_bounded_{}_{}",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let nested = base.join("a").join("b");
        let _ = std::fs::remove_dir_all(&base);

        let result = prepare_dest_bounded(&nested);
        assert!(result.is_ok(), "expected Ok, got {:?}", result);
        assert!(nested.is_dir());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn prepare_dest_bounded_rejects_unmounted_volume() {
        let dest = Path::new("/mnt/trawl_not_a_real_volume/x");
        let err = prepare_dest_bounded(dest).expect_err("an unmounted volume must not be writable");
        assert!(err.contains("isn't mounted"), "unexpected message: {err}");
        assert!(!dest.exists(), "must not create anything under an unmounted volume");
    }

    #[test]
    fn build_fs_appends_skip_shortcuts_only_when_requested() {
        // Off → no flag.
        assert_eq!(
            build_fs("gdrive", SourceKind::FolderId, Some("1abc_XYZ"), false, false).unwrap(),
            "gdrive,root_folder_id=1abc_XYZ"
        );
        // On → connection-string option appended after the fs, before the colon.
        assert_eq!(
            build_fs("gdrive", SourceKind::FolderId, Some("1abc_XYZ"), false, true).unwrap(),
            "gdrive,root_folder_id=1abc_XYZ,skip_shortcuts=true"
        );
        // Composes with acknowledge_abuse and shared_with_me.
        assert_eq!(
            build_fs("gdrive", SourceKind::SharedWithMe, None, true, true).unwrap(),
            "gdrive,shared_with_me=true,acknowledge_abuse=true,skip_shortcuts=true"
        );
    }
}
