//! Persistence + path-safety module for Trawl.
//!
//! All filesystem writes to the library stay inside `library_root` via
//! `resolve_dest`, which is the single critical security control.

use std::fs;
use std::io::Write as IoWrite;
use std::path::{Component, Path, PathBuf};

use uuid::Uuid;

use crate::locks;
use crate::models::{
    DirEntry, FolderNode, StorageUsage, Mapping, MappingStatus, NewMapping, OpResult, RunProgress, Settings, SourceKind,
    SourceProvider,
};

// ─── Path Safety ─────────────────────────────────────────────────────────────

/// Normalise a path *lexically* (no syscalls): collapse `.` and empty segments,
/// leave `..` in place (callers must have already rejected them).
fn lexical_normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::CurDir => {}                // drop "."
            Component::Prefix(x) => out.push(x.as_os_str()),
            Component::RootDir => out.push("/"),
            Component::Normal(n) => out.push(n),
            Component::ParentDir => {
                // Should never appear after our component scan rejects ".."
                // but be safe — pop one level rather than silently accepting.
                out.pop();
            }
        }
    }
    out
}

/// THE CRITICAL SAFETY CHECK.
///
/// Resolves `subpath` (a relative, user-supplied string) to an absolute
/// `PathBuf` that is guaranteed to be inside `library_root`.
///
/// Rejection criteria (any one is sufficient):
/// - `subpath` is an absolute path (starts with `/` or a Windows drive letter).
/// - Any path component equals `..`.
/// - Any path component contains a control character (U+0000–U+001F, U+007F).
/// - After joining and lexical normalisation, the result escapes `library_root`.
///
/// Empty `subpath` → returns `library_root` itself (the root is a valid dest).
pub fn resolve_dest(library_root: &Path, subpath: &str) -> Result<PathBuf, String> {
    // Empty means the root itself.
    if subpath.is_empty() {
        let canonical = library_root
            .canonicalize()
            .map_err(|e| format!("Cannot resolve library root: {e}"))?;
        return Ok(canonical);
    }

    // Reject absolute paths (Unix "/" prefix or Windows drive "C:\").
    if subpath.starts_with('/') || subpath.starts_with('\\') {
        return Err("Invalid destination path: must be relative".to_string());
    }
    // Windows drive letters like "C:" – only relevant on Windows but guard anyway.
    if subpath.len() >= 2 {
        let mut chars = subpath.chars();
        let first = chars.next().unwrap_or('\0');
        let second = chars.next().unwrap_or('\0');
        if second == ':' && first.is_ascii_alphabetic() {
            return Err("Invalid destination path: absolute paths are not allowed".to_string());
        }
    }

    // Component-by-component validation.
    let candidate_raw = Path::new(subpath);
    for comp in candidate_raw.components() {
        match comp {
            Component::ParentDir => {
                return Err("Invalid destination path: '..' is not allowed".to_string());
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err("Invalid destination path: must be relative".to_string());
            }
            Component::Normal(name) => {
                let s = name.to_string_lossy();
                if s.chars().any(|c| c.is_control()) {
                    return Err(
                        "Invalid destination path: control characters are not allowed".to_string(),
                    );
                }
            }
            Component::CurDir => {} // "." is harmless; lexical_normalize drops it.
        }
    }

    // Canonicalise the library root (requires it to exist — it must for writes to work).
    let root_canonical = library_root
        .canonicalize()
        .map_err(|e| format!("Cannot resolve library root: {e}"))?;

    // Join and lexically normalise (the candidate need not exist yet).
    let joined = root_canonical.join(subpath);
    let candidate = lexical_normalize(&joined);

    // Containment check: candidate must start with root_canonical.
    // We compare byte-for-byte after normalisation, and require a separator
    // (or exact equality) so "rootfoo" doesn't wrongly match root "root".
    let root_str = root_canonical.to_string_lossy();
    let cand_str = candidate.to_string_lossy();

    let inside = if cand_str == root_str {
        true
    } else {
        cand_str.starts_with(root_str.as_ref())
            && cand_str
                .as_bytes()
                .get(root_str.len())
                .copied()
                == Some(b'/')
    };

    if !inside {
        return Err("Invalid destination path: must remain inside the library root".to_string());
    }

    // Symlink-escape defense (the lexical check above is necessary but NOT
    // sufficient): a symlink that lives *inside* library_root but points
    // outside it would let `..`-free subpaths escape. Walk the deepest part of
    // `candidate` that actually exists on disk and canonicalize it — that
    // resolves every intermediate symlink. The resolved real path must STILL be
    // inside the canonical root. The not-yet-existing tail can't follow a
    // symlink (it will be created with create_dir_all as real directories).
    let existing = deepest_existing_ancestor(&candidate);
    if let Ok(real) = existing.canonicalize() {
        let real_str = real.to_string_lossy();
        let still_inside = real_str == root_str
            || (real_str.starts_with(root_str.as_ref())
                && real_str.as_bytes().get(root_str.len()).copied() == Some(b'/'));
        if !still_inside {
            return Err(
                "Invalid destination path: resolves outside the library root (symlink?)"
                    .to_string(),
            );
        }
    }

    Ok(candidate)
}

/// True when `p` is a filesystem mount point — i.e. it sits on a different
/// device than its parent. Unmounting frequently leaves an empty
/// `/Volumes/<name>` directory behind on the boot disk; that leftover shares the
/// root device, so this correctly reports it as *not* mounted.
#[cfg(unix)]
fn is_mount_point(p: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;

    let Ok(meta) = fs::metadata(p) else {
        return false;
    };
    match p.parent() {
        // A different device than the parent == a mount lives here.
        Some(parent) => match fs::metadata(parent) {
            Ok(parent_meta) => meta.dev() != parent_meta.dev(),
            // Parent unreadable but `p` stats fine — treat `p` as a mount root
            // rather than blocking a destination we can actually reach.
            Err(_) => true,
        },
        None => true, // "/" is always a mount point
    }
}

#[cfg(not(unix))]
fn is_mount_point(p: &Path) -> bool {
    // On Windows a volume is a drive letter or UNC root; there is no leftover
    // mount-point directory to mistake for a live volume, so existence is the
    // only signal available.
    p.exists()
}

/// The volume root a destination lives on, when it is an explicitly mounted
/// volume: `/Volumes/<name>` on macOS; `/mnt/<name>`, `/media/<name>`,
/// `/media/<user>/<name>` or `/run/media/<user>/<name>` on Linux. `None` for
/// paths on the boot volume, which is always mounted by definition.
fn mounted_volume_root(dest_abs: &Path) -> Option<PathBuf> {
    let user = std::env::var("USER").ok();
    volume_root_for_user(dest_abs, user.as_deref())
}

fn volume_root_for_user(dest_abs: &Path, user: Option<&str>) -> Option<PathBuf> {
    // `/media` holds either `<name>` (a manual mount) or `<user>/<name>`
    // (udisks on Debian-likes), so the user segment decides the depth.
    let in_user_media = user.is_some_and(|u| dest_abs.starts_with(Path::new("/media").join(u)));
    let (base, depth) = if dest_abs.starts_with("/Volumes") {
        ("/Volumes", 1)
    } else if dest_abs.starts_with("/mnt") {
        ("/mnt", 1)
    } else if dest_abs.starts_with("/run/media") {
        ("/run/media", 2)
    } else if dest_abs.starts_with("/media") {
        ("/media", if in_user_media { 2 } else { 1 })
    } else {
        return None;
    };
    let rest: Vec<_> = dest_abs.strip_prefix(base).ok()?.components().take(depth).collect();
    if rest.len() < depth {
        return None;
    }
    let mut root = PathBuf::from(base);
    root.extend(rest);
    Some(root)
}

/// Verify a destination is reachable BEFORE trying to create it, and again
/// periodically while a run is in flight (see `rclone::run_sync`).
///
/// `exists()` alone is NOT a sufficient test for a mounted volume. macOS often
/// leaves an empty `/Volumes/<name>` directory behind after an unclean unmount
/// (a dropped SMB/network share, a yanked drive). That leftover is a plain
/// directory on the *boot disk*, so `create_dir_all` + rclone happily write the
/// entire library onto the internal drive instead of the external one — and
/// rclone, seeing an empty destination, re-queues every file in the source.
/// Comparing devices with the parent distinguishes a live mount from the husk.
pub fn check_dest_available(dest_abs: &Path) -> Result<(), String> {
    if let Some(vol) = mounted_volume_root(dest_abs) {
        if !is_mount_point(&vol) {
            let name = vol
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| vol.display().to_string());
            return Err(format!(
                "Destination unavailable — the volume \u{201c}{name}\u{201d} isn't mounted. Connect it and sync again."
            ));
        }
        return Ok(());
    }

    if dest_abs.exists() {
        return Ok(());
    }
    if deepest_existing_ancestor(dest_abs) == Path::new("/") {
        return Err(format!(
            "Destination unavailable — can't create \u{201c}{}\u{201d}.",
            dest_abs.display()
        ));
    }
    Ok(())
}

/// Walk up from `path` until a component that exists on disk is found.
/// Returns that existing ancestor (at minimum the path's root). Used so we can
/// canonicalize the real, on-disk portion of a not-yet-created destination.
fn deepest_existing_ancestor(path: &Path) -> PathBuf {
    let mut p = path.to_path_buf();
    loop {
        if p.exists() {
            return p;
        }
        match p.parent() {
            Some(parent) => p = parent.to_path_buf(),
            None => return p,
        }
    }
}

// ─── Folder Listing ──────────────────────────────────────────────────────────

/// Lists immediate subdirectories of `library_root/subpath`, skipping dotfiles
/// (names starting with ".").  Names starting with "_" (e.g. "_Archive") are
/// kept.  Returns an empty Vec if the directory doesn't exist yet.
pub fn list_local_folders(
    library_root: &Path,
    subpath: &str,
) -> Result<Vec<FolderNode>, String> {
    let dir = resolve_dest(library_root, subpath)?;

    if !dir.exists() {
        return Ok(Vec::new());
    }

    let entries = fs::read_dir(&dir)
        .map_err(|e| format!("Cannot read directory: {e}"))?;

    let mut nodes: Vec<FolderNode> = Vec::new();

    for entry in entries.flatten() {
        let ft = match entry.file_type() {
            Ok(ft) => ft,
            Err(_) => continue,
        };
        if !ft.is_dir() {
            continue;
        }

        let name_os = entry.file_name();
        let name = name_os.to_string_lossy();

        // Skip dotfiles.
        if name.starts_with('.') {
            continue;
        }

        // Build the relative path for this node.
        let node_path = if subpath.is_empty() {
            name.to_string()
        } else {
            format!("{}/{}", subpath.trim_end_matches('/'), name)
        };

        // has_children: true if the subdir contains at least one directory.
        let has_children = fs::read_dir(entry.path())
            .map(|mut rd| {
                rd.any(|e| {
                    e.ok()
                        .and_then(|e| e.file_type().ok())
                        .map(|ft| ft.is_dir())
                        .unwrap_or(false)
                })
            })
            .unwrap_or(false);

        nodes.push(FolderNode {
            path: node_path,
            name: name.to_string(),
            has_children,
        });
    }

    // Sort case-insensitively.
    nodes.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));

    Ok(nodes)
}

/// Total bytes of the files under `root`. Symlinks aren't followed; unreadable
/// entries are skipped. Walks the whole tree, so it's slow on a large network
/// share — call it off the main thread.
pub fn dir_size(root: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else { continue }; // doesn't follow symlinks
            if meta.is_dir() {
                stack.push(entry.path());
            } else if meta.is_file() {
                total += meta.len();
            }
        }
    }
    total
}

/// Bytes used by the given destinations (a destination nested inside another
/// is counted once) and the size/free space of the disk holding `library_root`.
pub fn storage_usage(library_root: &Path, dests: &[PathBuf]) -> Result<StorageUsage, String> {
    let folders_bytes = dests
        .iter()
        .filter(|d| !dests.iter().any(|o| o != *d && d.starts_with(o)))
        .map(|d| dir_size(d))
        .sum();
    let disk_total = fs4::total_space(library_root).map_err(|e| format!("Can't read disk size: {e}"))?;
    let disk_free =
        fs4::available_space(library_root).map_err(|e| format!("Can't read free space: {e}"))?;
    Ok(StorageUsage { folders_bytes, disk_total, disk_free })
}

/// Lists files and folders in `base/subpath` (a mapping's destination), folders
/// first, then case-insensitively by name. Dotfiles are skipped. `subpath` is
/// validated by `resolve_dest`, so it can't escape `base`. A missing directory
/// lists as empty (nothing copied yet).
pub fn list_dir(base: &Path, subpath: &str) -> Result<Vec<DirEntry>, String> {
    let dir = resolve_dest(base, subpath)?;
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let entries = fs::read_dir(&dir).map_err(|e| format!("Cannot read folder: {e}"))?;
    let prefix = subpath.trim_matches('/');
    let mut out: Vec<DirEntry> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                return None;
            }
            // Follows symlinks, so a link to a folder browses like a folder.
            let meta = fs::metadata(entry.path()).ok()?;
            let modified = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs());
            Some(DirEntry {
                path: if prefix.is_empty() { name.clone() } else { format!("{prefix}/{name}") },
                is_dir: meta.is_dir(),
                size: if meta.is_dir() { 0 } else { meta.len() },
                modified,
                name,
            })
        })
        .collect();
    out.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    Ok(out)
}

// ─── Folder Creation ─────────────────────────────────────────────────────────

/// Creates a folder (and all missing ancestors) at `library_root/subpath`.
pub fn create_local_folder(library_root: &Path, subpath: &str) -> OpResult {
    match resolve_dest(library_root, subpath) {
        Err(e) => OpResult {
            ok: false,
            error: Some(e),
        },
        Ok(path) => match fs::create_dir_all(&path) {
            Ok(_) => OpResult { ok: true, error: None },
            Err(e) => OpResult {
                ok: false,
                error: Some(format!("Could not create folder: {e}")),
            },
        },
    }
}

// ─── Path Existence ──────────────────────────────────────────────────────────

/// Returns `true` if the resolved path exists; `false` on any error or
/// containment failure.
pub fn local_path_exists(library_root: &Path, subpath: &str) -> bool {
    resolve_dest(library_root, subpath)
        .map(|p| p.exists())
        .unwrap_or(false)
}

// ─── Atomic Write Helper ─────────────────────────────────────────────────────

/// Writes `data` to a temp file in the same directory as `dest`, then renames
/// into place.  The rename is atomic on POSIX; on Windows it is best-effort.
pub fn atomic_write(dest: &Path, data: &[u8]) -> Result<(), String> {
    let dir = dest.parent().ok_or("Mappings file has no parent directory")?;

    // Ensure the parent directory exists.
    fs::create_dir_all(dir).map_err(|e| format!("Cannot create config dir: {e}"))?;

    // Temp file in the same directory so the rename stays on one filesystem.
    let tmp_path = dir.join(format!(
        ".trawl-mappings-{}.tmp",
        Uuid::new_v4()
    ));

    let mut tmp = fs::File::create(&tmp_path)
        .map_err(|e| format!("Cannot create temp file: {e}"))?;
    tmp.write_all(data)
        .map_err(|e| format!("Cannot write temp file: {e}"))?;
    tmp.flush()
        .map_err(|e| format!("Cannot flush temp file: {e}"))?;
    drop(tmp);

    fs::rename(&tmp_path, dest)
        .map_err(|e| {
            let _ = fs::remove_file(&tmp_path);
            format!("Cannot rename temp file: {e}")
        })?;

    Ok(())
}

// ─── Persistence ─────────────────────────────────────────────────────────────

/// Reads and deserialises the mappings JSON file.
/// Returns an empty Vec if the file is missing or contains invalid JSON.
pub fn load_mappings(file: &Path) -> Vec<Mapping> {
    match fs::read_to_string(file) {
        Err(_) => Vec::new(),
        Ok(contents) => serde_json::from_str(&contents).unwrap_or_default(),
    }
}

/// One-time migration: freeze every legacy mapping (empty `dest_path`) to its
/// CURRENT resolved absolute path, so it stops tracking the mutable global
/// library root. Called once at startup. After this, no mapping silently moves
/// when the root (or another mapping's destination) changes.
pub fn migrate_legacy_dests(file: &Path, library_root: &Path) {
    // Phase 1: resolve every legacy mapping's destination WITHOUT holding the
    // lock. `resolve_dest` canonicalizes the library root, which can be slow
    // (or hang, on a flaky network mount) — doing that while holding the
    // mappings lock would block every other write in the app for as long as
    // it takes.
    let snapshot = load_mappings(file);
    let resolved: Vec<(String, PathBuf)> = snapshot
        .iter()
        .filter(|m| m.dest_path.trim().is_empty())
        .filter_map(|m| resolve_dest(library_root, &m.dest_subpath).ok().map(|abs| (m.id.clone(), abs)))
        .collect();
    if resolved.is_empty() {
        return;
    }

    // Phase 2: take the lock, reload fresh (another writer may have run
    // in between), and apply a resolved path only to ids whose `dest_path`
    // is STILL empty.
    let _lock = match locks::lock_mappings(file) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[migrate_legacy_dests] couldn't acquire mappings lock, skipping: {e}");
            return;
        }
    };
    let mut mappings = load_mappings(file);
    let mut changed = false;
    for (id, abs) in &resolved {
        if let Some(m) = mappings.iter_mut().find(|m| &m.id == id) {
            if m.dest_path.trim().is_empty() {
                m.dest_path = abs.display().to_string();
                changed = true;
            }
        }
    }
    if changed {
        let _ = write_mappings(file, &mappings);
    }
}

/// The absolute destination folder for a mapping. Prefers the per-mapping
/// absolute `dest_path`; falls back to the legacy (global-root + dest_subpath)
/// for mappings created before per-mapping destinations existed.
pub fn effective_dest(
    library_root: &Path,
    dest_path: &str,
    dest_subpath: &str,
) -> Result<PathBuf, String> {
    if !dest_path.trim().is_empty() {
        let p = PathBuf::from(dest_path);
        if !p.is_absolute() {
            return Err("Destination path must be absolute".to_string());
        }
        Ok(p)
    } else {
        resolve_dest(library_root, dest_subpath)
    }
}

/// The destination component used for dedup identity (absolute when set).
fn dest_key<'a>(dest_path: &'a str, dest_subpath: &'a str) -> &'a str {
    if dest_path.trim().is_empty() {
        dest_subpath
    } else {
        dest_path
    }
}

/// Stable identity for dedup: a mapping is a true duplicate only when its
/// provider, source, source subpath, AND destination all match.
fn mapping_identity(
    provider: SourceProvider,
    source_id: Option<&str>,
    source_subpath: &str,
    dest: &str,
) -> String {
    format!(
        "{:?}\u{1f}{}\u{1f}{}\u{1f}{}",
        provider,
        source_id.unwrap_or(""),
        source_subpath,
        dest
    )
}

fn write_mappings(file: &Path, mappings: &[Mapping]) -> Result<(), String> {
    let json = serde_json::to_vec_pretty(mappings)
        .map_err(|e| format!("Serialisation error: {e}"))?;
    atomic_write(file, &json)
}

/// Validates and appends new mappings, then writes the updated file atomically.
///
/// Per-item dedup: skips any NewMapping whose `dest_subpath` already exists
/// among current mappings (first occurrence wins; duplicates within `news` are
/// also skipped after the first is processed).
///
/// Returns the full updated Vec on success, or an error string describing which
/// subpath failed validation and why.
pub fn save_new_mappings(
    file: &Path,
    library_root: &Path,
    news: &[NewMapping],
) -> Result<Vec<Mapping>, String> {
    // Validate ALL new subpaths before touching the file (fail-fast, atomically).
    for nm in news {
        resolve_dest(library_root, &nm.dest_subpath).map_err(|e| {
            format!("Invalid destination '{}': {}", nm.dest_subpath, e)
        })?;

        // Provider-field sanity so we never persist an unsyncable mapping.
        match nm.source_provider {
            SourceProvider::Pcloud => {
                if nm.source_id.as_deref().unwrap_or("").trim().is_empty() {
                    return Err("pCloud mapping is missing its link code".to_string());
                }
            }
            SourceProvider::Gdrive => {
                if matches!(nm.source_kind, SourceKind::FolderId)
                    && nm.source_id.as_deref().unwrap_or("").trim().is_empty()
                {
                    return Err("Drive mapping is missing its folder id".to_string());
                }
            }
        }
    }

    let _lock = locks::lock_mappings(file)?;
    let mut mappings = load_mappings(file);
    // Dedup by FULL identity (provider + source + dest), not destination alone.
    // Two different source folders may legitimately target the same destination
    // (e.g. several pCloud links left at the library root) — those are distinct
    // mappings, only an identical source→dest pair is a true duplicate.
    let mut seen: std::collections::HashSet<String> = mappings
        .iter()
        .map(|m| {
            mapping_identity(
                m.source_provider,
                m.source_id.as_deref(),
                &m.source_subpath,
                dest_key(&m.dest_path, &m.dest_subpath),
            )
        })
        .collect();

    for nm in news {
        let key = mapping_identity(
            nm.source_provider,
            nm.source_id.as_deref(),
            &nm.source_subpath,
            dest_key(&nm.dest_path, &nm.dest_subpath),
        );
        if seen.contains(&key) {
            continue; // true duplicate (same source AND dest)
        }
        seen.insert(key);

        mappings.push(Mapping {
            id: Uuid::new_v4().to_string(),
            source_provider: nm.source_provider,
            source_kind: nm.source_kind,
            source_id: nm.source_id.clone(),
            source_host: nm.source_host.clone(),
            source_subpath: nm.source_subpath.clone(),
            source_name: nm.source_name.clone(),
            src_label: nm.src_label.clone(),
            dest_subpath: nm.dest_subpath.clone(),
            dest_path: nm.dest_path.clone(),
            acknowledge_abuse: nm.acknowledge_abuse,
            skip_shortcuts: nm.skip_shortcuts,
            protect_local_edits: nm.protect_local_edits,
            enabled: true,
            auto_sync: false,
            last_status: MappingStatus::Idle,
            last_at: None,
            last_files: None,
            last_bytes: None,
            last_error: None,
        });
    }

    write_mappings(file, &mappings)?;
    Ok(mappings)
}

/// Removes the mapping with the given `id` and writes the file atomically.
pub fn delete_mapping(file: &Path, id: &str) -> Result<(), String> {
    let _lock = locks::lock_mappings(file)?;
    let mut mappings = load_mappings(file);
    mappings.retain(|m| m.id != id);
    write_mappings(file, &mappings)
}

/// Updates the run result fields of a mapping by `id` and writes atomically.
/// No-ops silently if the id is not found.
pub fn update_run_result(
    file: &Path,
    id: &str,
    status: MappingStatus,
    at: Option<String>,
    files: Option<i64>,
    bytes: Option<i64>,
    error: Option<String>,
) -> Result<(), String> {
    let _lock = locks::lock_mappings(file)?;
    let mut mappings = load_mappings(file);

    if let Some(m) = mappings.iter_mut().find(|m| m.id == id) {
        m.last_status = status;
        m.last_at = at;
        m.last_files = files;
        m.last_bytes = bytes;
        m.last_error = error;
    }

    write_mappings(file, &mappings)
}

/// Writes the final result of a run for `progress.mapping_id`, reproducing
/// exactly what the app's `trigger_sync` command writes today: `at` = now
/// (RFC3339), `files`/`bytes` = the engine's reported total when it knows one
/// (>0), else the done count (rclone doesn't always know totals up front),
/// `error` passed through unchanged.
pub fn persist_run_result(file: &Path, progress: &RunProgress) -> Result<(), String> {
    let at = Some(chrono::Utc::now().to_rfc3339());
    update_run_result(
        file,
        &progress.mapping_id,
        progress.status,
        at,
        Some(if progress.files_total > 0 {
            progress.files_total
        } else {
            progress.files_done
        }),
        Some(if progress.bytes_total > 0 {
            progress.bytes_total
        } else {
            progress.bytes_done
        }),
        progress.error.clone(),
    )
}

/// Reads the persisted library root (`<app_data_dir>/library_root.txt`, else
/// the default `~/Trawl`), WITHOUT creating any directories — unlike the
/// app's startup path, which also `create_dir_all`s it. Ported from the
/// desktop app's `AppState::new`.
pub fn read_library_root(app_data_dir: &Path) -> PathBuf {
    let lib_root_txt = app_data_dir.join("library_root.txt");
    if lib_root_txt.exists() {
        fs::read_to_string(&lib_root_txt)
            .ok()
            .map(|s| PathBuf::from(s.trim()))
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(default_library_root)
    } else {
        default_library_root()
    }
}

fn default_library_root() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("/"))
        .join("Trawl")
}

// ─── Settings Persistence ────────────────────────────────────────────────────

/// Reads and deserialises the settings JSON file.
/// Returns `Settings::default()` if the file is missing or contains invalid JSON.
/// Never panics.
pub fn load_settings(file: &Path) -> Settings {
    match fs::read_to_string(file) {
        Err(_) => Settings::default(),
        Ok(contents) => serde_json::from_str(&contents).unwrap_or_default(),
    }
}

/// Serialises `settings` to pretty JSON and writes atomically (temp + rename).
/// Maps IO/serde errors to a `String`.
pub fn save_settings(file: &Path, settings: &Settings) -> Result<(), String> {
    let json = serde_json::to_vec_pretty(settings)
        .map_err(|e| format!("Serialisation error: {e}"))?;
    atomic_write(file, &json)
}

/// Finds the mapping with the given `id`, flips its `auto_sync` flag to `auto`,
/// writes the full list atomically, and returns the updated Vec.
/// If the `id` is not found the list is written unchanged and returned as-is.
pub fn set_mapping_auto_sync(
    file: &Path,
    id: &str,
    auto: bool,
) -> Result<Vec<Mapping>, String> {
    let _lock = locks::lock_mappings(file)?;
    let mut mappings = load_mappings(file);

    if let Some(m) = mappings.iter_mut().find(|m| m.id == id) {
        m.auto_sync = auto;
    }

    write_mappings(file, &mappings)?;
    Ok(mappings)
}

/// Finds the mapping with the given `id`, sets its `skip_shortcuts` flag,
/// writes the full list atomically, and returns the updated Vec.
/// If the `id` is not found the list is written unchanged and returned as-is.
pub fn set_mapping_skip_shortcuts(
    file: &Path,
    id: &str,
    skip: bool,
) -> Result<Vec<Mapping>, String> {
    let _lock = locks::lock_mappings(file)?;
    let mut mappings = load_mappings(file);

    if let Some(m) = mappings.iter_mut().find(|m| m.id == id) {
        m.skip_shortcuts = skip;
    }

    write_mappings(file, &mappings)?;
    Ok(mappings)
}

/// Finds the mapping with the given `id`, sets its `protect_local_edits` flag,
/// writes the full list atomically, and returns the updated Vec.
/// If the `id` is not found the list is written unchanged and returned as-is.
pub fn set_mapping_protect_local_edits(
    file: &Path,
    id: &str,
    protect: bool,
) -> Result<Vec<Mapping>, String> {
    let _lock = locks::lock_mappings(file)?;
    let mut mappings = load_mappings(file);

    if let Some(m) = mappings.iter_mut().find(|m| m.id == id) {
        m.protect_local_edits = protect;
    }

    write_mappings(file, &mappings)?;
    Ok(mappings)
}

/// Drive mappings saved before the name lookup worked are labelled with the
/// UI's "Drive folder" placeholder. Give them their real name: the chosen
/// subfolder's, or `resolve(source_id)` for the shared folder itself. Only the
/// label changes; the folder on disk keeps its name. Returns true if any changed.
pub fn backfill_source_names(file: &Path, resolve: impl Fn(&str) -> String) -> bool {
    const PLACEHOLDER: &str = "Drive folder";
    // Resolve without holding the lock: each lookup is a network call.
    let names: Vec<(String, String)> = load_mappings(file)
        .iter()
        .filter(|m| m.source_provider == SourceProvider::Gdrive && m.source_name == PLACEHOLDER)
        .filter_map(|m| {
            let name = match m.source_subpath.rsplit('/').find(|s| !s.is_empty()) {
                Some(seg) => seg.to_string(),
                None => resolve(m.source_id.as_deref()?),
            };
            let name = name.trim();
            (!name.is_empty()).then(|| (m.id.clone(), name.to_string()))
        })
        .collect();
    if names.is_empty() {
        return false;
    }
    let Ok(_lock) = locks::lock_mappings(file) else { return false };
    let mut mappings = load_mappings(file);
    for m in mappings.iter_mut().filter(|m| m.source_name == PLACEHOLDER) {
        if let Some((_, name)) = names.iter().find(|(id, _)| *id == m.id) {
            m.source_name = name.clone();
        }
    }
    write_mappings(file, &mappings).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_usage_counts_nested_destinations_once() {
        let base = std::env::temp_dir().join("trawl_storage_usage_test");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("a/inner")).unwrap();
        fs::write(base.join("a/one.stl"), [0u8; 100]).unwrap();
        fs::write(base.join("a/inner/two.stl"), [0u8; 20]).unwrap();
        assert_eq!(dir_size(&base.join("a")), 120);

        let dests = vec![base.join("a"), base.join("a/inner"), base.join("missing")];
        let u = storage_usage(&base, &dests).unwrap();
        assert_eq!(u.folders_bytes, 120);
        assert!(u.disk_total >= u.disk_free && u.disk_total > 0);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn list_dir_lists_folders_first_and_stays_inside_base() {
        let base = std::env::temp_dir().join("trawl_list_dir_test");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("Zeta/inner")).unwrap();
        fs::write(base.join("alpha.stl"), b"12345").unwrap();
        fs::write(base.join(".hidden"), b"x").unwrap();
        fs::write(base.join("Zeta/inner/part.stl"), b"x").unwrap();

        let root = list_dir(&base, "").unwrap();
        let names: Vec<_> = root.iter().map(|e| (e.name.as_str(), e.is_dir)).collect();
        assert_eq!(names, vec![("Zeta", true), ("alpha.stl", false)]);
        assert_eq!(root[1].size, 5);
        assert_eq!(root[0].path, "Zeta");

        let inner = list_dir(&base, "Zeta/inner").unwrap();
        assert_eq!(inner[0].path, "Zeta/inner/part.stl");
        assert!(list_dir(&base, "missing").unwrap().is_empty());
        assert!(list_dir(&base, "..").is_err());
        assert!(list_dir(&base, "/etc").is_err());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn mounted_volume_root_extracts_the_volume() {
        assert_eq!(
            mounted_volume_root(Path::new("/Volumes/stl/Yosh Studios/July Giga Tier 2026")),
            Some(PathBuf::from("/Volumes/stl"))
        );
        // The volume root itself is still a volume root.
        assert_eq!(
            mounted_volume_root(Path::new("/Volumes/stl")),
            Some(PathBuf::from("/Volumes/stl"))
        );
    }

    #[test]
    fn mounted_volume_root_ignores_boot_disk_paths() {
        assert_eq!(mounted_volume_root(Path::new("/Users/me/Library")), None);
        // "/Volumes" with no volume name names no volume.
        assert_eq!(mounted_volume_root(Path::new("/Volumes")), None);
    }

    #[test]
    fn volume_root_covers_linux_mount_locations() {
        let root = |p: &str| volume_root_for_user(Path::new(p), Some("me"));
        assert_eq!(root("/mnt/stl/Yosh Studios"), Some(PathBuf::from("/mnt/stl")));
        assert_eq!(root("/media/stl/Yosh Studios"), Some(PathBuf::from("/media/stl")));
        assert_eq!(root("/media/me/stl/Yosh Studios"), Some(PathBuf::from("/media/me/stl")));
        assert_eq!(root("/run/media/me/stl/x"), Some(PathBuf::from("/run/media/me/stl")));
        // A base directory alone, or a user dir with no volume, names no volume.
        assert_eq!(root("/mnt"), None);
        assert_eq!(root("/run/media/me"), None);
        assert_eq!(root("/home/me/Trawl"), None);
    }

    #[test]
    fn is_mount_point_distinguishes_a_mount_from_a_plain_directory() {
        assert!(is_mount_point(Path::new("/")), "/ is always a mount point");

        // A directory we create ourselves shares its parent's device, which is
        // exactly the shape of the empty husk left behind by an unclean unmount.
        let husk = std::env::temp_dir().join("trawl_mount_probe_plain_dir");
        let _ = fs::remove_dir_all(&husk);
        fs::create_dir_all(&husk).expect("create probe dir");
        assert!(!is_mount_point(&husk));
        let _ = fs::remove_dir_all(&husk);
    }

    /// An unmounted volume must never be reported as writable.
    ///
    /// Note this covers the *absent* `/Volumes/<name>` case only. The dangerous
    /// variant — an empty leftover directory at `/Volumes/<name>` after an
    /// unclean unmount, which the old `exists()` check waved through — cannot be
    /// staged here because creating a directory under `/Volumes` needs root.
    /// `is_mount_point_distinguishes_a_mount_from_a_plain_directory` exercises
    /// the device comparison that actually rejects it.
    #[test]
    fn check_dest_available_rejects_an_unmounted_volume() {
        let err = check_dest_available(Path::new(
            "/Volumes/trawl_not_a_real_volume/Yosh Studios/July Giga Tier 2026",
        ))
        .expect_err("an unmounted volume must not be writable");
        assert!(err.contains("isn't mounted"), "unexpected message: {err}");
        assert!(
            err.contains("trawl_not_a_real_volume"),
            "the message must name the volume: {err}"
        );
    }

    #[test]
    fn check_dest_available_accepts_a_boot_disk_path() {
        let dir = std::env::temp_dir().join("trawl_dest_probe");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create probe dir");
        // Both an existing path and a not-yet-created child of it are fine.
        assert!(check_dest_available(&dir).is_ok());
        assert!(check_dest_available(&dir.join("new/nested")).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    // ─── AC5 / AC8: locking + persistence ──────────────────────────────────

    fn unique_temp_dir(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "trawl_store_test_{label}_{}_{}",
            std::process::id(),
            Uuid::new_v4()
        ))
    }

    #[test]
    fn backfill_source_names_replaces_only_the_placeholder() {
        let dir = unique_temp_dir("backfill");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("mappings.json");
        let mut root = test_mapping("root");
        root.source_name = "Drive folder".into();
        let mut sub = test_mapping("sub");
        sub.source_name = "Drive folder".into();
        sub.source_subpath = "Models/Dragons".into();
        let named = test_mapping("named");
        write_mappings(&file, &[root, sub, named]).unwrap();

        assert!(backfill_source_names(&file, |id| format!("Cloud {id}")));
        let names: Vec<String> = load_mappings(&file).into_iter().map(|m| m.source_name).collect();
        assert_eq!(names, ["Cloud folder", "Dragons", "Test"]);
        assert!(!backfill_source_names(&file, |_| unreachable!()));
        let _ = fs::remove_dir_all(&dir);
    }

    fn test_mapping(id: &str) -> Mapping {
        Mapping {
            id: id.to_string(),
            source_provider: SourceProvider::Gdrive,
            source_kind: SourceKind::FolderId,
            source_id: Some("folder".to_string()),
            source_host: None,
            source_subpath: String::new(),
            source_name: "Test".to_string(),
            src_label: "Test".to_string(),
            dest_subpath: String::new(),
            dest_path: "/tmp/dest".to_string(),
            acknowledge_abuse: false,
            enabled: true,
            auto_sync: false,
            skip_shortcuts: false,
            protect_local_edits: false,
            last_status: MappingStatus::Idle,
            last_at: None,
            last_files: None,
            last_bytes: None,
            last_error: None,
        }
    }

    #[test]
    fn mappings_write_blocks_while_file_lock_held() {
        let dir = unique_temp_dir("write_blocks");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("mappings.json");
        write_mappings(&file, &[test_mapping("m1")]).unwrap();

        // Hold the cross-process mappings lock directly, as a concurrent
        // process would.
        let held = locks::lock_mappings(&file).expect("hold lock");

        let (tx, rx) = std::sync::mpsc::channel();
        let file_clone = file.clone();
        let handle = std::thread::spawn(move || {
            let _ = update_run_result(
                &file_clone,
                "m1",
                MappingStatus::Succeeded,
                Some("2024-01-01T00:00:00Z".to_string()),
                Some(1),
                Some(2),
                None,
            );
            tx.send(()).unwrap();
        });

        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(200)).is_err(),
            "update_run_result must not complete while the mappings lock is held"
        );

        drop(held);

        rx.recv_timeout(std::time::Duration::from_millis(1000))
            .expect("update_run_result should complete once the lock is released");
        handle.join().unwrap();

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_run_results_all_persist() {
        let dir = unique_temp_dir("concurrent_results");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("mappings.json");

        let ids: Vec<String> = (0..20).map(|i| format!("m-{i}")).collect();
        let mappings: Vec<Mapping> = ids.iter().map(|id| test_mapping(id)).collect();
        write_mappings(&file, &mappings).unwrap();

        let handles: Vec<_> = ids
            .iter()
            .cloned()
            .map(|id| {
                let file = file.clone();
                std::thread::spawn(move || {
                    update_run_result(
                        &file,
                        &id,
                        MappingStatus::Succeeded,
                        Some("2024-01-01T00:00:00Z".to_string()),
                        Some(5),
                        Some(100),
                        None,
                    )
                    .unwrap();
                })
            })
            .collect();

        for h in handles {
            h.join().unwrap();
        }

        let result = load_mappings(&file);
        assert_eq!(result.len(), ids.len());
        for id in &ids {
            let m = result.iter().find(|m| &m.id == id).expect("mapping persisted");
            assert_eq!(m.last_status, MappingStatus::Succeeded);
            assert_eq!(m.last_files, Some(5));
            assert_eq!(m.last_bytes, Some(100));
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn persist_run_result_falls_back_to_done_counts() {
        let dir = unique_temp_dir("persist_fallback");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("mappings.json");
        write_mappings(&file, &[test_mapping("m1")]).unwrap();

        let progress = RunProgress {
            run_id: 1,
            mapping_id: "m1".to_string(),
            name: "Test".to_string(),
            src: "src".to_string(),
            dest: "dest".to_string(),
            status: MappingStatus::Succeeded,
            bytes_done: 42,
            bytes_total: 0, // unknown total => fall back to the done count
            files_done: 7,
            files_total: 0,
            speed: 0.0,
            eta_sec: 0.0,
            log: Vec::new(),
            error: None,
        };

        persist_run_result(&file, &progress).unwrap();

        let result = load_mappings(&file);
        let m = result.iter().find(|m| m.id == "m1").expect("mapping persisted");
        assert_eq!(m.last_status, MappingStatus::Succeeded);
        assert_eq!(m.last_files, Some(7));
        assert_eq!(m.last_bytes, Some(42));
        assert!(m.last_at.is_some());

        let _ = fs::remove_dir_all(&dir);
    }
}
