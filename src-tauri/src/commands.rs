//! IPC commands. Path input from the webview is untrusted.
//!
//! A command that takes the home lock or the engine mutex runs in
//! `tauri::async_runtime::spawn_blocking` and never holds `config::lock`
//! across an `.await`. The home lock is the easy one to miss: `load_cfg`
//! alone touches no engine, but a daemon cycle holds that lock for each
//! `Engine::sync_root`, and a blocking command waits for it on the main
//! thread, which freezes the window. Write commands emit a fresh
//! `dotlore://status` payload and send [`Cmd::Reload`]; they do not return
//! state alongside the result.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::File;
use std::io::Read;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Mutex, PoisonError};

use anyhow::{anyhow, bail, Result};
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State};

use crate::cloud::{self, Cloud, UploadState};
use crate::config::{self, Config, LockPolicy};
use crate::crypt::{self, IdentityHandle};
use crate::daemon::{Cmd, SharedEngine};
use crate::engine::{
    self, AddRootStart, ConflictView, DeletedFile, Engine, EntryKind, EntryView, HistoryVersion,
    ImportAgentsReport, InspectedEntry, PendingChange, PendingFrom, ResolutionSnapshot,
    ResolveOutcome, RestoreChoice, RestoreResult, RootStatus, Seen, SiblingView, TrackOutcome,
    TrackedFile, TrackedPlan, TrackedStats, WipeReport, MAX_PREVIEW_BYTES,
};
use crate::git;
use crate::mirror;
use crate::nofollow::{is_unsafe_open, open_child, open_dir_nofollow, read_dir_fd};
#[cfg(unix)]
use crate::nofollow::{O_NOFOLLOW, O_NONBLOCK};
use crate::project;
use crate::repo;
use crate::trash::{self, TrashProject};

#[cfg(target_os = "macos")]
use crate::login_item;
#[cfg(target_os = "linux")]
use crate::login_linux as login_item;
#[cfg(windows)]
use crate::login_win as login_item;
use crate::state::{app_notices, load_cfg, AppState, OpenView, RootRow, Session, StatusPayload};
use crate::tray::one_line;
use crate::updater;

/// Inside `~`, where iCloud Drive's Documents folder lives.
#[cfg(target_os = "macos")]
const ICLOUD: &str = "Library/Mobile Documents/com~apple~CloudDocs";
/// Inside `~`, where iCloud for Windows keeps iCloud Drive.
#[cfg(windows)]
const ICLOUD: &str = "iCloudDrive";
/// Inside `~`, where File Provider clients such as Google Drive, Dropbox and
/// OneDrive mount each account.
#[cfg(target_os = "macos")]
const CLOUD_STORAGE: &str = "Library/CloudStorage";
/// Where Google Drive for desktop mounts its drive by default on Windows.
#[cfg(windows)]
const GOOGLE_DRIVE: &str = r"G:\My Drive";

/// What a content command returns while encryption is on, Dotlore is
/// locked and the content is Secret, sticky or sealed (README design rule
/// 6). Returned as is, never through [`front_err`], so the webview can
/// match it exactly (mirrored as `LOCKED_ERROR` in `src/lib/types.ts`).
pub const LOCKED_ERROR: &str = "locked: unlock Dotlore to continue";

/// Bytes of a tracked file, or a reason the webview should not render them.
#[derive(Serialize, Clone, Debug)]
pub struct FileContent {
    pub text: Option<String>,
    pub binary: bool,
    pub too_large: bool,
    pub bytes_len: usize,
}

/// One side of an open conflict, with no blob ids or raw bytes.
#[derive(Serialize, Clone, Debug)]
pub struct SiblingDto {
    pub path: String,
    pub device_name: String,
    pub is_me: bool,
    pub text: Option<String>,
    pub bytes_len: usize,
}

/// What the webview needs to draw a resolver. The matching
/// [`ResolutionSnapshot`] stays in [`AppState::snapshots`].
#[derive(Serialize, Clone, Debug)]
pub struct ResolutionDto {
    pub slug: String,
    pub live: String,
    pub live_text: Option<String>,
    pub binary: bool,
    pub live_bytes_len: usize,
    pub siblings: Vec<SiblingDto>,
    /// Secret by the sensitive patterns, or a side's staged blob is an
    /// envelope: a lock drops this resolution from the webview.
    pub secret: bool,
}

/// Outcome of a save. The snapshot never rides along — Stale carries a
/// refreshed [`ResolutionDto`] built from the new snapshot in the registry.
#[derive(Serialize, Clone, Debug)]
#[serde(tag = "outcome", rename_all = "lowercase")]
pub enum ResolveResultDto {
    Applied,
    Stale { refreshed: ResolutionDto },
    Pending,
}

/// A cloud slug this device does not yet track.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub struct LinkableRow {
    pub slug: String,
    pub display_name: String,
    pub is_agent: bool,
}

/// One immediate child of a project folder, for the root-scoped picker.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct PickerRow {
    pub name: String,
    pub kind: String,
    pub rel: String,
    pub sensitivity: Option<project::Sensitivity>,
    /// Under the include-list and not ignored: the mirror would carry it.
    pub included: bool,
}

/// Preview of a path the user may add.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct InspectedEntryDto {
    pub kind: EntryKind,
    pub bytes: u64,
    pub folder_limit: u64,
    pub confirmation_required: bool,
    pub skipped_too_large: Vec<SkippedFileDto>,
    pub sensitivity: Option<project::Sensitivity>,
    pub secret_descendants: Vec<String>,
    pub secret_descendants_more: bool,
}

/// One file excluded from a folder measurement by the per-file limit.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct SkippedFileDto {
    pub rel: String,
    pub bytes: u64,
}

/// What [`import_installed_agents`] added, and the homes it could not.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct ImportAgentsDto {
    pub added: Vec<String>,
    pub failed: Vec<ImportAgentFailureDto>,
}

/// One catalog home [`import_installed_agents`] could not add.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct ImportAgentFailureDto {
    pub path: String,
    pub message: String,
}

/// What the UI needs to show and decide encryption (README design rule 11).
/// `outdated_devices` are names of other Macs that may not join an
/// encrypted epoch; `notice` is the re-key / downgrade notice until it is
/// dismissed.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct EncryptionStatusDto {
    pub enabled: bool,
    pub unlocked: bool,
    pub policy: LockPolicy,
    pub outdated_devices: Vec<String>,
    pub notice: Option<String>,
    pub choice: Option<String>,
    pub joining: bool,
    pub settings_merged: bool,
    pub cloud_has_peer_data: bool,
    pub epoch_id: Option<String>,
    pub enabled_by: Option<String>,
    pub key_cached: bool,
    /// A newer epoch waiting for [`approve_rekey`] or [`confirm_downgrade`].
    #[serde(rename = "pendingChange")]
    pub pending_change: Option<PendingChange>,
    /// Who the waiting epoch claims made it, and when (never trusted).
    #[serde(rename = "pendingFrom")]
    pub pending_from: Option<PendingFrom>,
}

/// Whether first-run onboarding still has to run.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct OnboardingStateDto {
    pub pending: bool,
}

/// What [`wipe_cloud_data`] re-added, and the slugs it could not.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct WipeReportDto {
    pub readded: Vec<String>,
    pub failed: Vec<WipeFailureDto>,
    /// False only when enabling encryption could not publish the key wrap.
    pub key_wrap_published: bool,
}

/// One slug [`wipe_cloud_data`] could not re-add.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct WipeFailureDto {
    pub slug: String,
    pub error: String,
}

/// Result of [`track_entry`]. Confirmation does not mutate.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum TrackResultDto {
    Done,
    ConfirmSensitive {
        paths: Vec<String>,
        more: bool,
    },
    NeedsConfirmation {
        bytes: u64,
        folder_limit: u64,
        confirmation_required: bool,
        skipped_too_large: Vec<SkippedFileDto>,
    },
}

/// One include-list catalog. Named apart from [`engine::PatternCatalog`], which
/// does not implement [`Serialize`].
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct PatternCatalogDto {
    pub id: String,
    pub label: String,
    pub lines: Vec<String>,
}

/// Resolve `rel` against a tracked root. Rejects paths (and symlinks) that
/// escape the root.
fn resolve_in_root(root: &config::Root, rel: &str) -> Result<PathBuf> {
    let real = std::fs::canonicalize(root.path.join(rel))?; // resolves symlinks
    let base = std::fs::canonicalize(&root.path)?;
    if !real.starts_with(&base) {
        bail!("path escapes the tracked root");
    }
    Ok(real)
}

/// Off the main thread, like every command that takes the home lock or the
/// engine mutex: `load_cfg` blocks on the home lock, a daemon cycle holds that
/// lock for each [`Engine::sync_root`], and a `flock` on the main thread
/// freezes the window.
///
/// `forget_status` is for the App's discovery on a fresh page and at the
/// tour's end only: these rows are all `Checking`, so the next status goes
/// out even when unchanged and replaces them. Other readers (the Sensitive
/// panel, the upgrade prompt) leave the gate alone, or each read would force
/// one extra status emit.
#[tauri::command]
pub async fn list_roots(
    state: State<'_, AppState>,
    forget_status: Option<bool>,
) -> Result<Vec<RootRow>, String> {
    if forget_status == Some(true) {
        state.status_gate.forget();
    }
    let home = state.home.clone();
    let home_dir = state.home_dir.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let cfg = load_cfg(&home)?;
        Ok(cfg
            .roots
            .iter()
            .map(|root| {
                let name = cfg.display_names.get(&root.slug).map(String::as_str);
                RootRow::from_root(root, &home_dir, name, RootStatus::Checking)
            })
            .collect())
    })
    .await
    .map_err(front_msg)?
}

/// The engine mutex is held only while [`Engine::tracked_plan`] reads the
/// inputs; the live walk and `git ls-files` run after it is released.
#[tauri::command]
pub async fn tracked_files(
    state: State<'_, AppState>,
    slug: String,
) -> Result<Vec<TrackedFile>, String> {
    let engine = state.shared_engine()?;
    tauri::async_runtime::spawn_blocking(move || {
        tracked_plan(&engine, &slug)?
            .files()
            .map_err(|e| format!("{e:#}"))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// [`tracked_files`]'s count and byte total, without the file list.
#[tauri::command]
pub async fn tracked_stats(
    state: State<'_, AppState>,
    slug: String,
) -> Result<TrackedStats, String> {
    let engine = state.shared_engine()?;
    tauri::async_runtime::spawn_blocking(move || {
        tracked_plan(&engine, &slug)?
            .stats()
            .map_err(|e| format!("{e:#}"))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// `slug`'s [`TrackedPlan`]. The engine guard drops when this returns.
fn tracked_plan(engine: &SharedEngine, slug: &str) -> Result<TrackedPlan, String> {
    engine
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .tracked_plan(slug)
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
pub async fn read_file(
    state: State<'_, AppState>,
    slug: String,
    rel: String,
) -> Result<FileContent, String> {
    let home = state.home.clone();
    let session = state.session.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let out = read_tracked_file(&home, &session.identity, &slug, &rel)?;
        note_use(&session, &home, &slug, &rel);
        Ok(out)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn conflicts(
    state: State<'_, AppState>,
    slug: String,
) -> Result<Vec<ConflictView>, String> {
    let engine = state.shared_engine()?;
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .conflicts(&slug)
            .map_err(|e| format!("{e:#}"))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn open_resolution(
    state: State<'_, AppState>,
    slug: String,
    rel: String,
) -> Result<ResolutionDto, String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    let session = state.session.clone();
    let slug_key = slug.clone();
    let rel_key = rel.clone();
    let (snap, dto) = tauri::async_runtime::spawn_blocking(move || {
        let mut e = engine.lock().unwrap_or_else(PoisonError::into_inner);
        let out = open_resolution_sync(&mut e, &session.identity, &slug, &rel)?;
        note_use(&session, &e.home, &slug, &rel);
        Ok::<_, String>(out)
    })
    .await
    .map_err(front_msg)??;
    state.open_snapshot(&slug_key, &rel_key, snap);
    Ok(dto)
}

#[tauri::command]
pub fn close_resolution(state: State<'_, AppState>, slug: String, rel: String) {
    state.close_snapshot(&slug, &rel);
}

/// `discard_siblings` is the list of sibling paths that are **deleted**,
/// not kept. Same polarity as `conflict::resolve` / `Engine::resolve_conflict`.
/// Inverting this deletes the user's file.
#[tauri::command]
pub async fn resolve_conflict(
    app: AppHandle,
    state: State<'_, AppState>,
    slug: String,
    rel: String,
    discard_siblings: Vec<String>,
    content: String,
) -> Result<ResolveResultDto, String> {
    let snap = state
        .get_snapshot(&slug, &rel)
        .ok_or_else(|| "open the conflict first".to_string())?;
    let discarded: Vec<PathBuf> = discard_siblings.into_iter().map(PathBuf::from).collect();
    apply_resolution(
        &app,
        &state,
        slug,
        rel,
        snap,
        discarded,
        content.into_bytes(),
    )
    .await
}

/// Keep one side of a binary conflict from the held snapshot — never from
/// the webview. Every sibling of that live path is discarded, same as
/// resolving a text conflict.
#[tauri::command]
pub async fn resolve_binary(
    app: AppHandle,
    state: State<'_, AppState>,
    slug: String,
    rel: String,
    keep: String,
    sibling: Option<String>,
) -> Result<ResolveResultDto, String> {
    let snap = state
        .get_snapshot(&slug, &rel)
        .ok_or_else(|| "open the conflict first".to_string())?;
    let engine = state.shared_engine().map_err(front_msg)?;
    let session = state.session.clone();
    let held = snap.clone();
    let content = tauri::async_runtime::spawn_blocking(move || {
        let mut e = engine.lock().unwrap_or_else(PoisonError::into_inner);
        binary_content(&mut e, &session.identity, &held, &keep, sibling.as_deref())
    })
    .await
    .map_err(front_msg)??;
    // Resolving a live path clears every sibling of that path; the chosen
    // content is the one survivor.
    let discarded: Vec<PathBuf> = snap.siblings.iter().map(|s| s.path.clone()).collect();
    apply_resolution(&app, &state, slug, rel, snap, discarded, content).await
}

/// Off the main thread for the same reason as [`list_roots`].
#[tauri::command]
pub async fn provider_dir(state: State<'_, AppState>) -> Result<Option<String>, String> {
    let home = state.home.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let cfg = load_cfg(&home)?;
        Ok(cfg.provider_dir.map(|p| p.to_string_lossy().into_owned()))
    })
    .await
    .map_err(front_msg)?
}

/// Whether this device's published files have reached the provider, for the
/// status line. Off the main thread for the same reason as [`list_roots`]:
/// each file costs a Foundation resource-value query.
#[tauri::command]
pub async fn cloud_upload(state: State<'_, AppState>) -> Result<UploadState, String> {
    let home = state.home.clone();
    let cache = state.uploaded.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let cfg = load_cfg(&home)?;
        let Some(provider) = cfg.provider_dir.clone() else {
            return Ok(UploadState::Unknown);
        };
        // Read-only: the joined epoch directory, or the legacy top.
        let cloud = Cloud::new_open(engine::cloud_root(&cfg, &provider));
        let slugs: Vec<String> = cfg.roots.into_iter().map(|r| r.slug).collect();
        #[cfg(target_os = "macos")]
        let probe = crate::upload_mac::is_uploaded;
        // No upload state outside macOS: every file answers "not a synced
        // item", as a non-iCloud provider does, so the status stays Unknown.
        #[cfg(not(target_os = "macos"))]
        let probe = |_: &Path| -> Option<bool> { None };
        Ok(cloud.upload_state(&slugs, &cfg.device_id, |p| {
            cached_upload_probe(&cache, p, probe)
        }))
    })
    .await
    .map_err(front_msg)?
}

/// `probe` behind the confirmed-upload cache. Only a fresh `Some(true)` is
/// kept; `Some(false)` and `None` are asked again next time. The file is
/// stat'ed before the probe, so a swap in between cannot cache the new inode
/// on the old file's answer. Without metadata there is no key: probe, keep
/// nothing.
#[cfg(unix)]
fn cached_upload_probe(
    cache: &Mutex<HashSet<(PathBuf, u64, u64)>>,
    path: &Path,
    probe: impl Fn(&Path) -> Option<bool>,
) -> Option<bool> {
    let Ok(md) = std::fs::symlink_metadata(path) else {
        return probe(path);
    };
    let key = (path.to_path_buf(), md.ino(), md.len());
    if cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .contains(&key)
    {
        return Some(true);
    }
    let answer = probe(path);
    if answer == Some(true) {
        cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key);
    }
    answer
}

/// Off unix there is no inode to key on: always probe, keep nothing.
#[cfg(not(unix))]
fn cached_upload_probe(
    _cache: &Mutex<HashSet<(PathBuf, u64, u64)>>,
    path: &Path,
    probe: impl Fn(&Path) -> Option<bool>,
) -> Option<bool> {
    probe(path)
}

/// Forget every confirmed upload: the cloud folder they lived in moved or
/// was wiped.
fn clear_upload_cache(state: &AppState) {
    state
        .uploaded
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clear();
}

/// Open the provider's `dotlore` folder in Finder, or the provider itself
/// before the first publish has created it. AppKit opens it directly: no
/// child process, so `open(1)` stays off the list of programs this app runs.
#[tauri::command]
pub async fn open_cloud_folder(state: State<'_, AppState>) -> Result<(), String> {
    let home = state.home.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let Some(provider) = load_cfg(&home)?.provider_dir else {
            return Err("No cloud folder set".to_string());
        };
        open_folder(&cloud_folder_target(&provider))
    })
    .await
    .map_err(front_msg)?
}

/// The state dir this app runs on (`DOTLORE_HOME`), for Settings to show.
#[tauri::command]
pub fn app_home(state: State<'_, AppState>) -> String {
    state.home.to_string_lossy().into_owned()
}

/// Open the state dir in Finder the same way as [`open_cloud_folder`].
#[tauri::command]
pub fn open_app_home(state: State<'_, AppState>) -> Result<(), String> {
    open_folder(&state.home)
}

/// Open `<home>/trash`, where sync keeps every live file it deleted or
/// overwrote, by root, day and time. Created first so the button works before
/// anything has been displaced.
#[tauri::command]
pub fn open_trash(state: State<'_, AppState>) -> Result<(), String> {
    let dir = state.home.join("trash");
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("Could not create {}: {e}", dir.display()))?;
    open_folder(&dir)
}

/// Everything in `<home>/trash`, compared against the live roots. Off the
/// main thread for `load_cfg`, and engine-free so it works before setup.
#[tauri::command]
pub async fn list_trash(state: State<'_, AppState>) -> Result<Vec<TrashProject>, String> {
    let home = state.home.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let cfg = load_cfg(&home)?;
        list_trash_sync(&home, &cfg.roots)
    })
    .await
    .map_err(front_msg)?
}

/// One trash copy, with the same preview rules as [`read_file`].
#[tauri::command]
pub async fn read_trash_file(
    state: State<'_, AppState>,
    slug: String,
    day: String,
    pass: String,
    rel: String,
) -> Result<FileContent, String> {
    let home = state.home.clone();
    let session = state.session.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let out = read_trash_file_sync(&home, &session.identity, &slug, &day, &pass, &rel)?;
        note_use(&session, &home, &slug, &rel);
        Ok(out)
    })
    .await
    .map_err(front_msg)?
}

/// Restore a pass, or the file or folder at `rel` in it, into its live root.
/// Status is refreshed only when a live file was written.
#[tauri::command]
pub async fn restore_trash(
    app: AppHandle,
    state: State<'_, AppState>,
    slug: String,
    day: String,
    pass: String,
    rel: Option<String>,
    choice: RestoreChoice,
) -> Result<RestoreResult, String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    let session = state.session.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        let mut e = engine.lock().unwrap_or_else(PoisonError::into_inner);
        let out = restore_trash_sync(
            &mut e,
            &session.identity,
            &slug,
            &day,
            &pass,
            rel.as_deref(),
            choice,
        )?;
        if let Some(rel) = &rel {
            note_use(&session, &e.home, &slug, rel);
        }
        Ok::<_, String>(out)
    })
    .await
    .map_err(front_msg)??;
    if matches!(&result, RestoreResult::Done { restored, .. } if !restored.is_empty()) {
        notify(&app, &state)?;
    }
    Ok(result)
}

/// The versions of `rel` in this Mac's staging history, newest first.
#[tauri::command]
pub async fn file_history(
    state: State<'_, AppState>,
    slug: String,
    rel: String,
) -> Result<Vec<HistoryVersion>, String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    tauri::async_runtime::spawn_blocking(move || {
        file_history_sync(
            &mut engine.lock().unwrap_or_else(PoisonError::into_inner),
            &slug,
            &rel,
        )
    })
    .await
    .map_err(front_msg)?
}

/// Tracked files absent from the project, with the version that deleted them.
#[tauri::command]
pub async fn deleted_files(
    state: State<'_, AppState>,
    slug: String,
) -> Result<Vec<DeletedFile>, String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    tauri::async_runtime::spawn_blocking(move || {
        deleted_files_sync(
            &mut engine.lock().unwrap_or_else(PoisonError::into_inner),
            &slug,
        )
    })
    .await
    .map_err(front_msg)?
}

/// One history version, with the same preview rules as [`read_file`].
#[tauri::command]
pub async fn read_history_file(
    state: State<'_, AppState>,
    slug: String,
    rel: String,
    commit: String,
) -> Result<FileContent, String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    let session = state.session.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut e = engine.lock().unwrap_or_else(PoisonError::into_inner);
        let out = read_history_file_sync(&mut e, &session.identity, &slug, &rel, &commit)?;
        note_use(&session, &e.home, &slug, &rel);
        Ok(out)
    })
    .await
    .map_err(front_msg)?
}

/// Restore the version of `rel` at `commit` into its live root. Status is
/// refreshed only when a live file was written.
#[tauri::command]
pub async fn restore_history(
    app: AppHandle,
    state: State<'_, AppState>,
    slug: String,
    rel: String,
    commit: String,
    choice: RestoreChoice,
) -> Result<RestoreResult, String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    let session = state.session.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        let mut e = engine.lock().unwrap_or_else(PoisonError::into_inner);
        let out = restore_history_sync(&mut e, &session.identity, &slug, &rel, &commit, choice)?;
        note_use(&session, &e.home, &slug, &rel);
        Ok::<_, String>(out)
    })
    .await
    .map_err(front_msg)??;
    if matches!(&result, RestoreResult::Done { restored, .. } if !restored.is_empty()) {
        notify(&app, &state)?;
    }
    Ok(result)
}

/// Delete a pass, or the file or folder at `rel` in it. `trash::delete`
/// takes the home lock itself, so neither it nor the engine is held here.
#[tauri::command]
pub async fn delete_trash(
    state: State<'_, AppState>,
    slug: String,
    day: String,
    pass: String,
    rel: Option<String>,
) -> Result<(), String> {
    let home = state.home.clone();
    tauri::async_runtime::spawn_blocking(move || {
        delete_trash_sync(&home, &slug, &day, &pass, rel.as_deref())
    })
    .await
    .map_err(front_msg)?
}

/// Remove everything under `<home>/trash`; `trash::empty` takes the home lock.
#[tauri::command]
pub async fn empty_trash(state: State<'_, AppState>) -> Result<(), String> {
    let home = state.home.clone();
    tauri::async_runtime::spawn_blocking(move || trash::empty(&home).map_err(front_err))
        .await
        .map_err(front_msg)?
}

/// Delete every dated pass before `before` (`YYYY-MM-DD`);
/// `trash::delete_older_than` takes the home lock itself.
#[tauri::command]
pub async fn delete_trash_older_than(
    state: State<'_, AppState>,
    before: String,
) -> Result<usize, String> {
    let home = state.home.clone();
    tauri::async_runtime::spawn_blocking(move || delete_trash_older_than_sync(&home, &before))
        .await
        .map_err(front_msg)?
}

fn cloud_folder_target(provider: &Path) -> PathBuf {
    let dotlore = engine::cloud_folder(provider);
    if dotlore.is_dir() {
        dotlore
    } else {
        provider.to_path_buf()
    }
}

#[cfg(target_os = "macos")]
fn open_folder(dir: &Path) -> Result<(), String> {
    use objc2_app_kit::NSWorkspace;
    use objc2_foundation::{NSString, NSURL};

    let url = NSURL::fileURLWithPath_isDirectory(&NSString::from_str(&dir.to_string_lossy()), true);
    if NSWorkspace::sharedWorkspace().openURL(&url) {
        Ok(())
    } else {
        Err(format!("Could not open {}", dir.display()))
    }
}

/// The opener plugin. No child process on Windows, where a folder goes to
/// `SHOpenFolderAndSelectItems`, with `ShellExecuteExW` as the fallback.
/// Linux has no in-process call for this: the plugin runs `xdg-open`.
/// Only a directory: the shell would open (or run) a file.
#[cfg(not(target_os = "macos"))]
fn open_folder(dir: &Path) -> Result<(), String> {
    if !dir.is_dir() {
        return Err(format!("{} is not a folder", dir.display()));
    }
    tauri_plugin_opener::open_path(dir, None::<&str>)
        .map_err(|e| format!("Could not open {}: {e}", dir.display()))
}

/// `async` so the main thread never waits on it: [`git::which_git`] spawns
/// `git --version`. No `spawn_blocking` and no `Result` — a child process is
/// milliseconds, not the open-ended wait the home lock can be, and there is
/// no join error to report through a bare `bool`.
#[tauri::command(async)]
pub fn git_missing() -> bool {
    git::which_git().is_none()
}

#[tauri::command]
pub fn sync_now(state: State<'_, AppState>) -> Result<(), String> {
    state.send(Cmd::SyncNow)
}

#[tauri::command]
pub async fn set_provider(
    app: AppHandle,
    state: State<'_, AppState>,
    dir: String,
) -> Result<(), String> {
    let home = state.home.clone();
    let home_dir = state.home_dir.clone();
    // The session's handle, so the engines built here keep or drop its key.
    let identity = state.session.identity.clone();
    // Engine mutex first when a runtime exists, then the home lock inside
    // `configure_provider` — the order a daemon cycle takes them in.
    let existing = state
        .engine
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let switched = tauri::async_runtime::spawn_blocking(move || {
        let _serialized = existing
            .as_ref()
            .map(|e| e.lock().unwrap_or_else(PoisonError::into_inner));
        engine::configure_provider_with(&home, &home_dir, Path::new(&dir), identity)
            .map_err(front_err)
    })
    .await;
    // Even on error: a failed move may have changed the provider already.
    clear_upload_cache(&state);
    switched.map_err(front_msg)??;

    // First run has no engine: `Engine::new` bails without a provider, so
    // setup's `start_runtime` was a no-op. Reload alone would go nowhere.
    state.start_runtime(&app);
    notify(&app, &state)
}

#[tauri::command]
pub async fn add_root(
    app: AppHandle,
    state: State<'_, AppState>,
    path: String,
    slug: Option<String>,
) -> Result<String, String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    let engine_for_begin = engine.clone();
    let started = tauri::async_runtime::spawn_blocking(move || {
        engine_for_begin
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .begin_add_root(Path::new(&path), slug.as_deref())
            .map_err(front_err)
    })
    .await
    .map_err(front_msg)??;

    let slug = match started {
        AddRootStart::Done(report) => report.slug,
        AddRootStart::Seed(seed) => {
            // Pattern walk and the first copy stay off the engine mutex, on a
            // utility-priority thread, so the window can keep using other
            // projects while this folder is copied.
            let slug_for_cancel = seed.slug.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            if let Err(err) = std::thread::Builder::new()
                .name("dotlore-seed".into())
                .spawn(move || {
                    background_disk();
                    let materialized = seed.materialize().map_err(front_err);
                    let _ = tx.send((seed, materialized));
                })
            {
                cancel_add(&engine, &slug_for_cancel).await;
                return Err(front_msg(err));
            }
            let seeded = tauri::async_runtime::spawn_blocking(move || rx.recv()).await;
            let (seed, materialized) = match seeded {
                Ok(Ok(pair)) => pair,
                Ok(Err(err)) => {
                    cancel_add(&engine, &slug_for_cancel).await;
                    return Err(front_msg(err));
                }
                Err(err) => {
                    cancel_add(&engine, &slug_for_cancel).await;
                    return Err(front_msg(err));
                }
            };
            if let Err(err) = materialized {
                cancel_add(&engine, &seed.slug).await;
                return Err(err);
            }
            let engine_for_finish = engine.clone();
            let slug_for_finish = seed.slug.clone();
            let finished = tauri::async_runtime::spawn_blocking(move || {
                let mut guard = engine_for_finish
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let slug = seed.slug.clone();
                match guard.complete_add_root(&seed) {
                    Ok(()) => Ok(slug),
                    Err(err) => {
                        guard.cancel_add_root(&slug);
                        Err(front_err(err))
                    }
                }
            })
            .await;
            match finished {
                Ok(result) => result?,
                Err(err) => {
                    cancel_add(&engine, &slug_for_finish).await;
                    return Err(front_msg(err));
                }
            }
        }
    };
    notify(&app, &state)?;
    Ok(slug)
}

async fn cancel_add(engine: &SharedEngine, slug: &str) {
    let engine = engine.clone();
    let slug = slug.to_string();
    let _ = tauri::async_runtime::spawn_blocking(move || {
        engine
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .cancel_add_root(&slug);
    })
    .await;
}

#[tauri::command]
pub async fn import_installed_agents(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<ImportAgentsDto, String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    let home = state.home.clone();
    let report =
        tauri::async_runtime::spawn_blocking(move || import_installed_agents_sync(&home, &engine))
            .await
            .map_err(front_msg)??;
    notify(&app, &state)?;
    Ok(report)
}

#[tauri::command]
pub async fn link_root(
    app: AppHandle,
    state: State<'_, AppState>,
    slug: String,
    path: String,
) -> Result<(), String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .link_root(&slug, Path::new(&path))
            .map_err(front_err)
    })
    .await
    .map_err(front_msg)??;
    notify(&app, &state)
}

/// Point a project whose folder is missing at the folder it moved to.
#[tauri::command]
pub async fn relocate_root(
    app: AppHandle,
    state: State<'_, AppState>,
    slug: String,
    path: String,
) -> Result<(), String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .relocate_root(&slug, Path::new(&path))
            .map_err(front_err)
    })
    .await
    .map_err(front_msg)??;
    notify(&app, &state)
}

/// `None` or a blank name clears the override; the engine checks the rest.
#[tauri::command]
pub async fn set_root_name(
    app: AppHandle,
    state: State<'_, AppState>,
    slug: String,
    name: Option<String>,
) -> Result<(), String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .set_root_name(&slug, name.as_deref())
            .map_err(front_err)
    })
    .await
    .map_err(front_msg)??;
    notify(&app, &state)
}

#[tauri::command]
pub async fn remove_root(
    app: AppHandle,
    state: State<'_, AppState>,
    slug: String,
) -> Result<(), String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove_root(&slug)
            .map_err(front_err)
    })
    .await
    .map_err(front_msg)??;
    notify(&app, &state)
}

#[tauri::command]
pub async fn forget_root(
    app: AppHandle,
    state: State<'_, AppState>,
    slug: String,
) -> Result<(), String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .forget_root(&slug)
            .map_err(front_err)
    })
    .await
    .map_err(front_msg)??;
    notify(&app, &state)
}

/// Wipe the cloud copy. `encrypt` turns encryption on (or sets a new
/// password) with `password`; otherwise the new epoch is plain. `seen` is
/// what a choice dialog showed (compare-and-set, see
/// [`Engine::wipe_cloud_data_with`]).
#[tauri::command]
pub async fn wipe_cloud_data(
    app: AppHandle,
    state: State<'_, AppState>,
    encrypt: bool,
    password: Option<String>,
    seen: Option<Seen>,
) -> Result<WipeReportDto, String> {
    let password = password.map(zeroize::Zeroizing::new);
    let engine = state.shared_engine().map_err(front_msg)?;
    let report = tauri::async_runtime::spawn_blocking(move || {
        let mut e = engine.lock().unwrap_or_else(PoisonError::into_inner);
        let res = if encrypt {
            match password.as_deref() {
                Some(password) => e.enable_encryption(password, seen),
                None => Err(anyhow!("encrypting needs a password")),
            }
        } else {
            e.wipe_cloud_data_with(cloud::EPOCH_FORMAT, None, seen, |_| Ok(()), |_| Ok(()))
        };
        res.map_err(front_err)
    })
    .await;
    // Even on error: a wipe that failed partway has still deleted files.
    clear_upload_cache(&state);
    let report = report.map_err(front_msg)??;
    // Enabling installed a key; a plain wipe dropped it.
    state.session.sync(&app);
    notify(&app, &state)?;
    Ok(wipe_report_dto(report))
}

/// Encryption state for the UI; see [`EncryptionStatusDto`].
#[tauri::command]
pub async fn encryption_status(state: State<'_, AppState>) -> Result<EncryptionStatusDto, String> {
    #[cfg(feature = "bench-counters")]
    eprintln!("dotlore-bench: encryption_status");
    let engine = state.shared_engine().map_err(front_msg)?;
    let identity = state.session.identity.clone();
    tauri::async_runtime::spawn_blocking(move || {
        encryption_status_sync(
            &mut engine.lock().unwrap_or_else(PoisonError::into_inner),
            &identity,
        )
    })
    .await
    .map_err(front_msg)?
}

/// Unlock with `password`. Slow (Argon2), so off the main thread; never
/// takes the engine mutex. The password is never logged.
#[tauri::command]
pub async fn unlock(app: AppHandle, password: String) -> Result<(), String> {
    let password = zeroize::Zeroizing::new(password);
    tauri::async_runtime::spawn_blocking(move || app.state::<AppState>().unlock(&app, &password))
        .await
        .map_err(front_msg)?
}

/// Approve another Mac's re-key (R1) with the new `password`: the engine
/// trusts the new key, rejoins and installs it. Slow (Argon2), so off the
/// main thread. A wrong password changes nothing. Never logged.
#[tauri::command]
pub async fn approve_rekey(
    app: AppHandle,
    state: State<'_, AppState>,
    password: String,
) -> Result<(), String> {
    let password = zeroize::Zeroizing::new(password);
    let engine = state.shared_engine().map_err(front_msg)?;
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .approve_rekey(&password)
            .map_err(front_err)
    })
    .await
    .map_err(front_msg)??;
    // The engine installed the new key.
    state.session.sync(&app);
    notify(&app, &state)
}

/// Accept another Mac's switch to a plain epoch (R1) and rejoin it.
#[tauri::command]
pub async fn confirm_downgrade(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .confirm_downgrade()
            .map_err(front_err)
    })
    .await
    .map_err(front_msg)??;
    state.session.sync(&app);
    notify(&app, &state)
}

/// Forget the key now.
#[tauri::command]
pub fn lock(app: AppHandle, state: State<'_, AppState>) {
    state.lock(&app);
}

/// Wrap the joined epoch's key under `new`, checked with `old`. Slow
/// (Argon2), so off the main thread. Passwords are never logged.
#[tauri::command]
pub async fn change_password(
    state: State<'_, AppState>,
    old: String,
    new: String,
) -> Result<(), String> {
    let (old, new) = (zeroize::Zeroizing::new(old), zeroize::Zeroizing::new(new));
    let engine = state.shared_engine().map_err(front_msg)?;
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .change_password(&old, &new)
            .map_err(front_err)
    })
    .await
    .map_err(front_msg)?
}

/// Clear the re-key / downgrade notice. Engine-free.
#[tauri::command]
pub async fn dismiss_encryption_notice(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let home = state.home.clone();
    tauri::async_runtime::spawn_blocking(move || dismiss_encryption_notice_sync(&home))
        .await
        .map_err(front_msg)??;
    state.session.sync(&app);
    Ok(())
}

/// Save this Mac's lock policy and apply it to the session. A changed
/// policy restarts the idle clock, so switching to an idle delay never
/// locks at once.
#[tauri::command]
pub async fn set_lock_policy(state: State<'_, AppState>, policy: LockPolicy) -> Result<(), String> {
    let policy = policy.validated().map_err(front_err)?;
    let home = state.home.clone();
    tauri::async_runtime::spawn_blocking(move || set_lock_policy_sync(&home, policy))
        .await
        .map_err(front_msg)??;
    if state.session.policy() != policy {
        state.session.touch();
        state.session.set_policy(policy);
        // A dead screen-lock observer would leave `on_screen_lock` doing
        // nothing for the rest of the run: lock now and say so.
        #[cfg(windows)]
        crate::session_win::policy_changed();
        #[cfg(target_os = "linux")]
        crate::session_linux::policy_changed();
    }
    Ok(())
}

/// Record the synced encryption choice without a wipe (`plain` on a plain
/// cloud). Refused while encryption is on: turning it off is a wipe. `seen`
/// is what the dialog showed (compare-and-set, see
/// [`Engine::set_encryption_choice`]).
#[tauri::command]
pub async fn set_encryption_choice(
    app: AppHandle,
    state: State<'_, AppState>,
    choice: String,
    seen: Option<Seen>,
) -> Result<(), String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .set_encryption_choice(&choice, seen)
            .map_err(front_err)
    })
    .await
    .map_err(front_msg)??;
    notify(&app, &state)
}

/// Whether onboarding still has to run. Engine-free: it runs at first
/// launch, before any provider exists.
#[tauri::command]
pub async fn onboarding_state(state: State<'_, AppState>) -> Result<OnboardingStateDto, String> {
    let home = state.home.clone();
    tauri::async_runtime::spawn_blocking(move || onboarding_state_sync(&home))
        .await
        .map_err(front_msg)?
}

/// Mark onboarding as finished (or skipped). Engine-free.
#[tauri::command]
pub async fn finish_onboarding(state: State<'_, AppState>) -> Result<(), String> {
    let home = state.home.clone();
    tauri::async_runtime::spawn_blocking(move || finish_onboarding_sync(&home))
        .await
        .map_err(front_msg)?
}

#[tauri::command]
pub async fn recover_root(
    app: AppHandle,
    state: State<'_, AppState>,
    slug: String,
) -> Result<(), String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .recover_root(&slug)
            .map_err(front_err)
    })
    .await
    .map_err(front_msg)??;
    notify(&app, &state)
}

#[tauri::command]
pub async fn list_linkable(state: State<'_, AppState>) -> Result<Vec<LinkableRow>, String> {
    let engine = match state.shared_engine() {
        Ok(engine) => engine,
        Err(message) => {
            // The engine stays unset until a provider folder exists. That
            // empty cloud list is onboarding, not a failure. A configured
            // provider whose runtime never started is still an error.
            let home = state.home.clone();
            let configured = tauri::async_runtime::spawn_blocking(move || {
                load_cfg(&home).map(|cfg| cfg.provider_dir.is_some())
            })
            .await
            .map_err(front_msg)?;
            return list_linkable_unstarted(configured?, message);
        }
    };
    tauri::async_runtime::spawn_blocking(move || {
        let e = engine.lock().unwrap_or_else(PoisonError::into_inner);
        list_linkable_sync(&e)
    })
    .await
    .map_err(front_msg)?
}

#[tauri::command]
pub async fn list_entries(
    state: State<'_, AppState>,
    slug: String,
) -> Result<Vec<EntryView>, String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .list_entries(&slug)
            .map_err(front_err)
    })
    .await
    .map_err(front_msg)?
}

#[tauri::command]
pub async fn list_entry_children(
    state: State<'_, AppState>,
    slug: String,
    rel: String,
) -> Result<Vec<PickerRow>, String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    tauri::async_runtime::spawn_blocking(move || {
        let e = engine.lock().unwrap_or_else(PoisonError::into_inner);
        list_entry_children_sync(&e, &slug, &rel)
    })
    .await
    .map_err(front_msg)?
}

#[tauri::command]
pub async fn inspect_entry(
    state: State<'_, AppState>,
    slug: String,
    rel: String,
) -> Result<InspectedEntryDto, String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    tauri::async_runtime::spawn_blocking(move || {
        let mut e = engine.lock().unwrap_or_else(PoisonError::into_inner);
        inspect_entry_sync(&mut e, &slug, &rel)
    })
    .await
    .map_err(front_msg)?
}

#[tauri::command]
pub async fn track_entry(
    app: AppHandle,
    state: State<'_, AppState>,
    slug: String,
    rel: String,
    confirmed_folder_bytes: Option<u64>,
    confirmed_sensitive: Option<bool>,
) -> Result<TrackResultDto, String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    let result = tauri::async_runtime::spawn_blocking(move || {
        let mut e = engine.lock().unwrap_or_else(PoisonError::into_inner);
        track_entry_sync(
            &mut e,
            &slug,
            &rel,
            confirmed_folder_bytes,
            confirmed_sensitive.unwrap_or(false),
        )
    })
    .await
    .map_err(front_msg)??;
    if matches!(result, TrackResultDto::Done) {
        notify(&app, &state)?;
    }
    Ok(result)
}

#[tauri::command]
pub async fn untrack_entry(
    app: AppHandle,
    state: State<'_, AppState>,
    slug: String,
    rel: String,
) -> Result<Vec<EntryView>, String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    let remaining = tauri::async_runtime::spawn_blocking(move || {
        let mut e = engine.lock().unwrap_or_else(PoisonError::into_inner);
        untrack_entry_sync(&mut e, &slug, &rel)
    })
    .await
    .map_err(front_msg)??;
    notify(&app, &state)?;
    Ok(remaining)
}

#[tauri::command]
pub async fn default_patterns(state: State<'_, AppState>) -> Result<Vec<String>, String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .default_patterns()
    })
    .await
    .map_err(front_msg)
}

#[tauri::command]
pub async fn set_default_patterns(
    app: AppHandle,
    state: State<'_, AppState>,
    patterns: Vec<String>,
) -> Result<(), String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .set_default_patterns(patterns)
            .map_err(front_err)
    })
    .await
    .map_err(front_msg)??;
    notify(&app, &state)
}

#[tauri::command]
pub async fn sensitive_patterns(state: State<'_, AppState>) -> Result<Vec<String>, String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .sensitive_patterns()
    })
    .await
    .map_err(front_msg)
}

/// The builtin `SECRET_PATTERNS`, Secret whatever the custom list says.
#[tauri::command]
pub fn builtin_sensitive_patterns() -> Vec<String> {
    project::SECRET_PATTERNS
        .iter()
        .map(|p| p.to_string())
        .collect()
}

/// Which secret list matches `rel` in `slug`: the builtin floor (fixed, so
/// the tree never offers Unmark for it) and the stored list. `builtin_only`
/// answers the builtin floor alone (`custom` false) without the engine
/// lock, so a context menu never waits for a sync cycle.
#[tauri::command]
pub async fn sensitive_match(
    state: State<'_, AppState>,
    slug: String,
    rel: String,
    builtin_only: Option<bool>,
) -> Result<project::SensitiveMatch, String> {
    if builtin_only == Some(true) {
        return builtin_match(&slug, &rel);
    }
    let engine = state.shared_engine().map_err(front_msg)?;
    tauri::async_runtime::spawn_blocking(move || {
        sensitive_match_in(
            &engine.lock().unwrap_or_else(PoisonError::into_inner),
            &slug,
            &rel,
        )
    })
    .await
    .map_err(front_msg)?
}

/// [`sensitive_match`] on a locked engine. `rel` is untrusted: anything but
/// a plain relative path is refused before it reaches the matcher, which
/// panics on a rooted path.
fn sensitive_match_in(
    engine: &Engine,
    slug: &str,
    rel: &str,
) -> Result<project::SensitiveMatch, String> {
    if rel.is_empty() || !picker_rel_ok(rel) {
        return Err(front_msg(format!("unsafe path {rel}")));
    }
    if !engine.cfg.roots.iter().any(|r| r.slug == slug) {
        return Err(front_msg(format!("unknown root {slug}")));
    }
    Ok(engine.sensitive_matcher().matched_by(Path::new(rel)))
}

/// [`sensitive_match`]'s builtin-only answer, from the static builtin
/// matcher. With no engine to name its roots, `slug` is checked for form
/// only; `rel` as in [`sensitive_match_in`].
fn builtin_match(slug: &str, rel: &str) -> Result<project::SensitiveMatch, String> {
    if rel.is_empty() || !picker_rel_ok(rel) {
        return Err(front_msg(format!("unsafe path {rel}")));
    }
    if !crate::repo::valid_slug(slug) {
        return Err(front_msg(format!("unknown root {slug}")));
    }
    Ok(project::SensitiveMatcher::default_secret().matched_by(Path::new(rel)))
}

#[tauri::command]
pub async fn set_sensitive_patterns(
    app: AppHandle,
    state: State<'_, AppState>,
    patterns: Vec<String>,
) -> Result<(), String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .set_sensitive_patterns(patterns)
            .map_err(front_err)
    })
    .await
    .map_err(front_msg)??;
    notify(&app, &state)
}

#[tauri::command]
pub async fn pattern_catalogs(
    state: State<'_, AppState>,
) -> Result<Vec<PatternCatalogDto>, String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pattern_catalogs()
            .into_iter()
            .map(|catalog| PatternCatalogDto {
                id: catalog.id,
                label: catalog.label,
                lines: catalog.lines,
            })
            .collect()
    })
    .await
    .map_err(front_msg)
}

#[tauri::command]
pub async fn set_pattern_catalog(
    app: AppHandle,
    state: State<'_, AppState>,
    catalog: String,
    patterns: Vec<String>,
) -> Result<(), String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .set_pattern_catalog(&catalog, patterns)
            .map_err(front_err)
    })
    .await
    .map_err(front_msg)??;
    notify(&app, &state)
}

#[tauri::command]
pub async fn default_ignore(state: State<'_, AppState>) -> Result<String, String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .default_ignore()
    })
    .await
    .map_err(front_msg)
}

#[tauri::command]
pub async fn set_default_ignore(
    app: AppHandle,
    state: State<'_, AppState>,
    ignore: String,
) -> Result<(), String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .set_default_ignore(ignore)
            .map_err(front_err)
    })
    .await
    .map_err(front_msg)??;
    notify(&app, &state)
}

/// Apply the global never-list to every registered root, one engine lock per
/// root so a daemon cycle or another command waits for one root at most.
#[tauri::command]
pub async fn apply_default_ignore(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    tauri::async_runtime::spawn_blocking(move || {
        let slugs = engine
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .root_slugs()
            .map_err(front_err)?;
        for slug in slugs {
            engine
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .apply_default_ignore(&slug)
                .map_err(front_err)?;
        }
        Ok::<(), String>(())
    })
    .await
    .map_err(front_msg)??;
    notify(&app, &state)
}

#[tauri::command]
pub async fn project_ignore(state: State<'_, AppState>, slug: String) -> Result<String, String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .project_ignore(&slug)
            .map_err(front_err)
    })
    .await
    .map_err(front_msg)?
}

#[tauri::command]
pub async fn set_project_ignore(
    app: AppHandle,
    state: State<'_, AppState>,
    slug: String,
    ignore: String,
) -> Result<(), String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .set_project_ignore(&slug, ignore)
            .map_err(front_err)
    })
    .await
    .map_err(front_msg)??;
    notify(&app, &state)
}

/// Track new pattern matches in every registered root, one engine lock per
/// root like [`apply_default_ignore`].
#[tauri::command]
pub async fn apply_default_patterns(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    tauri::async_runtime::spawn_blocking(move || {
        let slugs = engine
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .root_slugs()
            .map_err(front_err)?;
        for slug in slugs {
            engine
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .apply_default_patterns(&slug)
                .map_err(front_err)?;
        }
        Ok::<(), String>(())
    })
    .await
    .map_err(front_msg)??;
    notify(&app, &state)
}

/// One device from the cloud folder, for the Settings device list.
#[derive(Serialize, Clone, Debug)]
pub struct DeviceRow {
    pub id: String,
    pub name: String,
    pub projects: usize,
    pub last_seen: Option<u64>,
    pub is_me: bool,
}

#[tauri::command]
pub async fn device_name(state: State<'_, AppState>) -> Result<String, String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .device_name()
    })
    .await
    .map_err(front_msg)
}

#[tauri::command]
pub async fn set_device_name(
    app: AppHandle,
    state: State<'_, AppState>,
    name: String,
) -> Result<String, String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    let stored = tauri::async_runtime::spawn_blocking(move || {
        engine
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .set_device_name(&name)
            .map_err(front_err)
    })
    .await
    .map_err(front_msg)??;
    notify(&app, &state)?;
    Ok(stored)
}

#[tauri::command]
pub async fn list_devices(state: State<'_, AppState>) -> Result<Vec<DeviceRow>, String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    tauri::async_runtime::spawn_blocking(move || {
        let mut e = engine.lock().unwrap_or_else(PoisonError::into_inner);
        let me = e.device_id();
        Ok(e.devices()
            .map_err(front_err)?
            .into_iter()
            .map(|d| DeviceRow {
                is_me: d.id == me,
                id: d.id,
                name: d.name,
                projects: d.projects,
                last_seen: d.last_seen,
            })
            .collect())
    })
    .await
    .map_err(front_msg)?
}

#[tauri::command]
pub async fn max_file_mb(state: State<'_, AppState>) -> Result<u64, String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .max_file_mb()
    })
    .await
    .map_err(front_msg)
}

#[tauri::command]
pub async fn set_max_file_mb(
    app: AppHandle,
    state: State<'_, AppState>,
    mb: u64,
) -> Result<(), String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .set_max_file_mb(mb)
            .map_err(front_err)
    })
    .await
    .map_err(front_msg)??;
    notify(&app, &state)
}

#[tauri::command]
pub async fn trash_max_mb(state: State<'_, AppState>) -> Result<u64, String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .trash_max_mb()
    })
    .await
    .map_err(front_msg)
}

/// The engine prunes the trash under the home lock it takes itself.
#[tauri::command]
pub async fn set_trash_max_mb(state: State<'_, AppState>, mb: u64) -> Result<(), String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .set_trash_max_mb(mb)
            .map_err(front_err)
    })
    .await
    .map_err(front_msg)?
}

#[tauri::command]
pub async fn max_seed_folder_mb(state: State<'_, AppState>) -> Result<u64, String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .max_seed_folder_mb()
    })
    .await
    .map_err(front_msg)
}

#[tauri::command]
pub async fn set_max_seed_folder_mb(
    app: AppHandle,
    state: State<'_, AppState>,
    mb: u64,
) -> Result<(), String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    tauri::async_runtime::spawn_blocking(move || {
        engine
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .set_max_seed_folder_mb(mb)
            .map_err(front_err)
    })
    .await
    .map_err(front_msg)??;
    notify(&app, &state)
}

#[tauri::command]
pub fn list_cloud_mounts(state: State<'_, AppState>) -> Vec<String> {
    cloud_storage_mounts(&state.home_dir)
        .into_iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect()
}

#[cfg(target_os = "macos")]
#[tauri::command]
pub fn icloud_dir(state: State<'_, AppState>) -> String {
    state.home_dir.join(ICLOUD).to_string_lossy().into_owned()
}

/// `~\iCloudDrive` when iCloud for Windows made it, else `""`: there is no
/// iCloud Drive to suggest.
#[cfg(windows)]
#[tauri::command]
pub fn icloud_dir(state: State<'_, AppState>) -> String {
    let dir = state.home_dir.join(ICLOUD);
    if dir.is_dir() {
        dir.to_string_lossy().into_owned()
    } else {
        String::new()
    }
}

/// Always `""`: iCloud has no Linux client, so there is nothing to suggest.
#[cfg(target_os = "linux")]
#[tauri::command]
pub fn icloud_dir() -> String {
    String::new()
}

/// `login_item` is the LaunchAgent on macOS, the `Run` registry value on
/// Windows (`login_win`) and the XDG autostart entry on Linux
/// (`login_linux`).
#[tauri::command]
pub fn login_item_enabled(state: State<'_, AppState>) -> bool {
    login_item::is_enabled(&state.home_dir)
}

/// Off the main thread: `launchctl` can take a while.
#[tauri::command]
pub async fn set_login_item(state: State<'_, AppState>, on: bool) -> Result<(), String> {
    let home_dir = state.home_dir.clone();
    tauri::async_runtime::spawn_blocking(move || login_item::set(&home_dir, on).map_err(front_err))
        .await
        .map_err(front_msg)?
}

/// True once after the tray's Settings row built the window.
#[tauri::command]
pub fn take_open_settings(state: State<'_, AppState>) -> bool {
    state.open_settings.swap(false, Ordering::SeqCst)
}

/// True once after the tray's "Unlock…" row built the window.
#[tauri::command]
pub fn take_open_unlock(state: State<'_, AppState>) -> bool {
    state.open_unlock.swap(false, Ordering::SeqCst)
}

/// The view, once, after a tray status row built the window.
#[tauri::command]
pub fn take_open_view(state: State<'_, AppState>) -> Option<OpenView> {
    state
        .open_view
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
}

/// The version the last update check found, if any.
#[tauri::command]
pub fn update_available(app: AppHandle) -> Option<String> {
    updater::available_version(&app)
}

/// The title-bar badge: the same prompt the menu-bar row opens.
#[tauri::command]
pub fn prompt_update(app: AppHandle) {
    updater::prompt_available(&app);
}

/// Run `Engine::resolve_conflict` on a blocking thread, then map
/// [`ResolveOutcome`]. Errors leave the snapshot (and the draft) in place.
async fn apply_resolution(
    app: &AppHandle,
    state: &AppState,
    slug: String,
    rel: String,
    snap: ResolutionSnapshot,
    discard_siblings: Vec<PathBuf>,
    content: Vec<u8>,
) -> Result<ResolveResultDto, String> {
    let engine = state.shared_engine().map_err(front_msg)?;
    let session = state.session.clone();
    let slug_key = slug.clone();
    let rel_key = rel.clone();
    let (result, fresh) = tauri::async_runtime::spawn_blocking(move || {
        let mut e = engine.lock().unwrap_or_else(PoisonError::into_inner);
        let identity = &session.identity;
        let outcome =
            apply_resolution_sync(&mut e, identity, &slug, &snap, &discard_siblings, &content)?;
        note_use(&session, &e.home, &slug, &rel);
        Ok::<_, String>(match outcome {
            ResolveOutcome::Applied(_) => (ResolveResultDto::Applied, None),
            ResolveOutcome::Stale(fresh) => {
                let gate = Gate::load(&e.home, identity, &slug)?;
                let secret = resolution_secret(&mut e, &gate, &fresh)?;
                let refreshed = resolution_dto(&fresh, e.cfg.id8(), &gate, secret)?;
                (ResolveResultDto::Stale { refreshed }, Some(*fresh))
            }
            ResolveOutcome::Pending => (ResolveResultDto::Pending, None),
        })
    })
    .await
    .map_err(front_msg)??;

    if let Some(fresh) = fresh {
        state.replace_snapshot(&slug_key, &rel_key, fresh);
    }
    if let ResolveResultDto::Applied = result {
        state.close_snapshot(&slug_key, &rel_key);
        notify(app, state)?;
    }
    Ok(result)
}

/// Bytes of the chosen side, taken from the held snapshot. A side it holds
/// by size only ([`SiblingView::too_large`]) is read whole from its pinned
/// blob.
fn binary_content(
    engine: &mut Engine,
    identity: &IdentityHandle,
    snap: &ResolutionSnapshot,
    keep: &str,
    sibling: Option<&str>,
) -> Result<Vec<u8>, String> {
    let (rel, blob, bytes, too_large) = match (keep, sibling) {
        ("live", None) => (
            &snap.live,
            &snap.live_blob,
            &snap.live_bytes,
            snap.live_too_large,
        ),
        ("live", Some(_)) => return Err(front_msg("sibling only applies with keep other")),
        ("other", s) => {
            let side = pick_other(snap, s)?;
            (&side.path, &side.blob, &side.bytes, side.too_large)
        }
        (other, _) => {
            return Err(front_msg(format!(
                "keep must be live or other, not {other}"
            )))
        }
    };
    if too_large.is_none() {
        return Ok(bytes.clone());
    }
    let gate = Gate::load(&engine.home, identity, &snap.slug)?;
    engine
        .conflict_blob(&snap.slug, rel, blob)
        .map_err(|e| gate.content_err(e))
}

fn pick_other<'a>(
    snap: &'a ResolutionSnapshot,
    sibling: Option<&str>,
) -> Result<&'a SiblingView, String> {
    match (sibling, snap.siblings.as_slice()) {
        (None, []) => Err(front_msg(format!(
            "{} has no conflicting sibling",
            snap.live.display()
        ))),
        (None, [one]) => Ok(one),
        (None, several) => Err(front_msg(format!(
            "keep other is ambiguous, pass sibling: {}",
            several
                .iter()
                .map(|s| s.path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ))),
        (Some(p), _) => snap
            .siblings
            .iter()
            .find(|s| s.path == Path::new(p))
            .ok_or_else(|| front_msg(format!("{p} is not a sibling of {}", snap.live.display()))),
    }
}

/// Emit the current config as status and ask the daemon to reload.
fn notify(app: &AppHandle, state: &AppState) -> Result<(), String> {
    let _ = app.emit("dotlore://status", status_payload(state));
    // Sent around the gate: the reload's payload must replace these rows
    // even when it equals the last cycle's.
    state.status_gate.forget();
    state.send(Cmd::Reload).map_err(front_msg)
}

fn status_payload(state: &AppState) -> StatusPayload {
    match load_cfg(&state.home) {
        Ok(cfg) => StatusPayload {
            roots: cfg
                .roots
                .iter()
                .map(|root| {
                    let name = cfg.display_names.get(&root.slug).map(String::as_str);
                    RootRow::from_root(root, &state.home_dir, name, RootStatus::Checking)
                })
                .collect(),
            error: None,
            notices: app_notices(),
        },
        Err(e) => StatusPayload {
            roots: Vec::new(),
            error: Some(one_line(&e)),
            notices: app_notices(),
        },
    }
}

/// Every cloud account mount under `~/Library/CloudStorage`, hidden entries skipped.
#[cfg(target_os = "macos")]
fn cloud_storage_mounts(home_dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(home_dir.join(CLOUD_STORAGE))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir() && !name_of(p).starts_with('.'))
        .collect();
    out.sort();
    out
}

/// The cloud folders a Windows PC has: see [`windows_cloud_folders`].
#[cfg(windows)]
fn cloud_storage_mounts(home_dir: &Path) -> Vec<PathBuf> {
    windows_cloud_folders(home_dir, Path::new(GOOGLE_DRIVE))
}

/// The existing folders among `~\OneDrive*` (`OneDrive`, `OneDrive - Contoso`,
/// sorted), `~\Dropbox` and `google_drive`. iCloud Drive is not here: it has
/// its own option ([`icloud_dir`]).
#[cfg(any(windows, test))]
fn windows_cloud_folders(home_dir: &Path, google_drive: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(home_dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| name_of(p).starts_with("OneDrive") && p.is_dir())
        .collect();
    out.sort();
    out.extend(
        [home_dir.join("Dropbox"), google_drive.to_path_buf()]
            .into_iter()
            .filter(|p| p.is_dir()),
    );
    out
}

/// The cloud folders a Linux computer has: see [`linux_cloud_folders`].
#[cfg(target_os = "linux")]
fn cloud_storage_mounts(home_dir: &Path) -> Vec<PathBuf> {
    linux_cloud_folders(home_dir)
}

/// The existing folders among `~/OneDrive*` (sorted) and the default folders
/// of the sync clients that keep real local files. Virtual mounts (GNOME's
/// Google Drive, pCloud) are left out: most have neither hard links nor
/// a no-replace rename, and publishing a bundle needs one of them.
#[cfg(any(target_os = "linux", test))]
fn linux_cloud_folders(home_dir: &Path) -> Vec<PathBuf> {
    const CLIENTS: [&str; 10] = [
        "Dropbox",
        "Google Drive",
        "Nextcloud",
        "ownCloud",
        "MEGA",
        "Seafile",
        "SynologyDrive",
        "kDrive",
        "Tresorit",
        "Sync",
    ];
    let mut out: Vec<PathBuf> = std::fs::read_dir(home_dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| name_of(p).starts_with("OneDrive") && p.is_dir())
        .collect();
    out.sort();
    out.extend(
        CLIENTS
            .iter()
            .map(|name| home_dir.join(name))
            .filter(|p| p.is_dir()),
    );
    out
}

fn name_of(p: &Path) -> String {
    p.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_string()
}

fn front_err(e: anyhow::Error) -> String {
    one_line(&format!("{e:#}"))
}

fn import_agents_dto(report: ImportAgentsReport) -> ImportAgentsDto {
    ImportAgentsDto {
        added: report.added,
        failed: report
            .failed
            .into_iter()
            .map(|(path, message)| ImportAgentFailureDto {
                path: path.to_string_lossy().into_owned(),
                message,
            })
            .collect(),
    }
}

fn wipe_report_dto(report: WipeReport) -> WipeReportDto {
    WipeReportDto {
        readded: report.readded,
        failed: report
            .failed
            .into_iter()
            .map(|(slug, error)| WipeFailureDto { slug, error })
            .collect(),
        key_wrap_published: report.key_wrap_published,
    }
}

fn front_msg(e: impl std::fmt::Display) -> String {
    one_line(&e.to_string())
}

/// Drop this thread below the window so a pattern-file copy does not stall it.
///
/// Utility QoS is what `git` children spawned here inherit. The disk policy
/// applies to this thread's own reads and writes. Failures are ignored: the
/// copy still runs, only without the throttle.
fn background_disk() {
    #[cfg(target_os = "macos")]
    {
        const QOS_CLASS_UTILITY: u32 = 0x11;
        const IOPOL_TYPE_DISK: i32 = 0;
        const IOPOL_SCOPE_THREAD: i32 = 1;
        const IOPOL_UTILITY: i32 = 4;
        extern "C" {
            fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
            fn setiopolicy_np(typ: i32, scope: i32, policy: i32) -> i32;
        }
        // SAFETY: both symbols live in libSystem. 0x11 is QOS_CLASS_UTILITY
        // and (0, 1, 4) is disk / this thread / utility, from the macOS SDK.
        unsafe {
            let _ = pthread_set_qos_class_self_np(QOS_CLASS_UTILITY, 0);
            let _ = setiopolicy_np(IOPOL_TYPE_DISK, IOPOL_SCOPE_THREAD, IOPOL_UTILITY);
        }
    }
}

/// Valid UTF-8 on every side and none over the preview cap, or the whole
/// resolution is binary.
fn binary_mode(snap: &ResolutionSnapshot) -> bool {
    snap.live_too_large.is_some()
        || std::str::from_utf8(&snap.live_bytes).is_err()
        || snap
            .siblings
            .iter()
            .any(|s| s.too_large.is_some() || std::str::from_utf8(&s.bytes).is_err())
}

/// A side's size: the real one for a side held by size only.
fn side_len(bytes: &[u8], too_large: Option<u64>) -> usize {
    too_large.map_or(bytes.len(), |n| n as usize)
}

fn utf8_text(bytes: &[u8], binary: bool) -> Option<String> {
    if binary {
        return None;
    }
    String::from_utf8(bytes.to_vec()).ok()
}

fn sibling_dto(view: &SiblingView, me: &str, binary: bool) -> SiblingDto {
    SiblingDto {
        path: crate::portable::git_rel(&view.path),
        device_name: view.loser_name.clone(),
        is_me: view.loser_id8 == me,
        text: utf8_text(&view.bytes, binary),
        bytes_len: side_len(&view.bytes, view.too_large),
    }
}

/// The webview's view of a resolution. A side that is still an envelope
/// (this Mac could not open it) is never shown: [`Gate::sealed_error`].
pub(crate) fn resolution_dto(
    snap: &ResolutionSnapshot,
    me: &str,
    gate: &Gate,
    secret: bool,
) -> Result<ResolutionDto, String> {
    let sealed = crypt::is_envelope(&snap.live_bytes)
        || snap.siblings.iter().any(|s| crypt::is_envelope(&s.bytes));
    if sealed {
        return Err(gate.sealed_error(&snap.live));
    }
    let binary = binary_mode(snap);
    Ok(ResolutionDto {
        slug: snap.slug.clone(),
        live: crate::portable::git_rel(&snap.live),
        live_text: utf8_text(&snap.live_bytes, binary),
        binary,
        live_bytes_len: side_len(&snap.live_bytes, snap.live_too_large),
        siblings: snap
            .siblings
            .iter()
            .map(|s| sibling_dto(s, me, binary))
            .collect(),
        secret,
    })
}

/// Whether `snap` is Secret: by the sensitive patterns, or a side's staged
/// blob is an envelope. Reads the staged blobs, never the snapshot's bytes,
/// which were opened if the resolution was opened while unlocked. Takes the
/// home lock, so call it after the snapshot was read.
fn resolution_secret(
    engine: &mut Engine,
    gate: &Gate,
    snap: &ResolutionSnapshot,
) -> Result<bool, String> {
    if gate.codec.is_secret(&snap.live) {
        return Ok(true);
    }
    let blobs: Vec<&str> = std::iter::once(snap.live_blob.as_str())
        .chain(snap.siblings.iter().map(|s| s.blob.as_str()))
        .collect();
    engine.staged_sealed(&snap.slug, &blobs).map_err(front_err)
}

fn require_plain_rel(rel: &str) -> Result<(), String> {
    let p = Path::new(rel);
    if rel.is_empty()
        || p.is_absolute()
        || windows_path_form(rel)
        || !p.components().all(|c| matches!(c, Component::Normal(_)))
    {
        return Err(front_msg(format!("unsafe path {rel}")));
    }
    Ok(())
}

fn picker_rel_ok(rel: &str) -> bool {
    if rel.is_empty() {
        return true;
    }
    let p = Path::new(rel);
    !p.is_absolute()
        && !windows_path_form(rel)
        && p.components().all(|c| matches!(c, Component::Normal(_)))
}

/// Rels are `/`-joined by contract. On Windows `\` is a separator and `:`
/// names a drive or an NTFS alternate data stream, so a rel holding either is
/// refused, as is any part Windows reads as another name or a device: one
/// ending in a dot or a space (`notes.md.` opens `notes.md`), a reserved
/// device name (`CON`, `docs/aux.md`), every other
/// [`crate::portable::name_issue`]. All are legal in Mac names.
fn windows_path_form(rel: &str) -> bool {
    cfg!(windows)
        && (rel.contains('\\') || rel.contains(':') || crate::portable::name_issue(rel).is_some())
}

/// [`windows_path_form`] for the commands whose rel is checked further down
/// (`resolve_in_root`, the engine, `trash::item_path`), which on Windows take
/// `\` as a separator and `:` inside a name.
fn refuse_windows_path_form(rel: &str) -> Result<(), String> {
    if windows_path_form(rel) {
        return Err(front_msg(format!("unsafe path {rel}")));
    }
    Ok(())
}

fn skipped_dto(rows: &[(PathBuf, u64)]) -> Vec<SkippedFileDto> {
    rows.iter()
        .map(|(p, n)| SkippedFileDto {
            rel: crate::portable::git_rel(p),
            bytes: *n,
        })
        .collect()
}

fn inspected_dto(info: &InspectedEntry) -> InspectedEntryDto {
    InspectedEntryDto {
        kind: info.kind,
        bytes: info.bytes,
        folder_limit: info.folder_limit,
        confirmation_required: info.confirmation_required,
        skipped_too_large: skipped_dto(&info.skipped_too_large),
        sensitivity: info.sensitivity,
        secret_descendants: info.secret_descendants.clone(),
        secret_descendants_more: info.secret_descendants_more,
    }
}

fn track_entry_sync(
    engine: &mut Engine,
    slug: &str,
    rel: &str,
    confirmed_folder_bytes: Option<u64>,
    confirmed_sensitive: bool,
) -> Result<TrackResultDto, String> {
    require_plain_rel(rel)?;
    match engine
        .track_entry_with_sensitive_confirmation(
            slug,
            Path::new(rel),
            confirmed_folder_bytes,
            confirmed_sensitive,
        )
        .map_err(front_err)?
    {
        TrackOutcome::Done(_) => Ok(TrackResultDto::Done),
        TrackOutcome::ConfirmSensitive { paths, more } => {
            Ok(TrackResultDto::ConfirmSensitive { paths, more })
        }
        TrackOutcome::NeedsConfirmation(info) => Ok(TrackResultDto::NeedsConfirmation {
            bytes: info.bytes,
            folder_limit: info.folder_limit,
            confirmation_required: info.confirmation_required,
            skipped_too_large: skipped_dto(&info.skipped_too_large),
        }),
    }
}

fn inspect_entry_sync(
    engine: &mut Engine,
    slug: &str,
    rel: &str,
) -> Result<InspectedEntryDto, String> {
    require_plain_rel(rel)?;
    engine
        .inspect_entry(slug, Path::new(rel))
        .map(|info| inspected_dto(&info))
        .map_err(front_err)
}

fn untrack_entry_sync(
    engine: &mut Engine,
    slug: &str,
    rel: &str,
) -> Result<Vec<EntryView>, String> {
    require_plain_rel(rel)?;
    engine
        .untrack_entry(slug, Path::new(rel))
        .map_err(front_err)?;
    engine.list_entries(slug).map_err(front_err)
}

fn list_trash_sync(home: &Path, roots: &[config::Root]) -> Result<Vec<TrashProject>, String> {
    trash::list(home, roots, MAX_PREVIEW_BYTES).map_err(front_err)
}

fn read_trash_file_sync(
    home: &Path,
    identity: &IdentityHandle,
    slug: &str,
    day: &str,
    pass: &str,
    rel: &str,
) -> Result<FileContent, String> {
    refuse_windows_path_form(rel)?;
    let path = trash::item_path(home, slug, day, pass, rel).map_err(front_err)?;
    let meta = std::fs::symlink_metadata(&path).map_err(front_msg)?;
    if !meta.is_file() {
        return Err(front_msg(format!("not a file: {rel}")));
    }
    let gate = Gate::load(home, identity, slug)?;
    let sealed = starts_sealed(&path);
    gate.check(Path::new(rel), sealed)?;
    if !sealed {
        return preview(&path);
    }
    // A copy kept sealed (Dotlore was locked then): its plaintext.
    if meta.len() > MAX_PREVIEW_BYTES.saturating_add(ENVELOPE_OVERHEAD) {
        return Ok(preview_bytes(meta.len(), None));
    }
    let bytes = std::fs::read(&path).map_err(front_msg)?;
    let plain = gate.open(Path::new(rel), bytes)?;
    let len = plain.len() as u64;
    Ok(preview_bytes(
        len,
        (len <= MAX_PREVIEW_BYTES).then_some(plain),
    ))
}

fn restore_trash_sync(
    engine: &mut Engine,
    identity: &IdentityHandle,
    slug: &str,
    day: &str,
    pass: &str,
    rel: Option<&str>,
    choice: RestoreChoice,
) -> Result<RestoreResult, String> {
    rel.map_or(Ok(()), refuse_windows_path_form)?;
    let gate = Gate::load(&engine.home, identity, slug)?;
    if gate.locked() {
        let pass_dir = trash::pass_dir(&engine.home, slug, day, pass).map_err(front_err)?;
        if let Some(rel) = rel {
            trash::item_path(&engine.home, slug, day, pass, rel).map_err(front_err)?;
        }
        for file in trash::files_under(&pass_dir, rel).map_err(front_err)? {
            gate.check(Path::new(&file), starts_sealed(&pass_dir.join(&file)))?;
        }
    }
    engine
        .restore_from_trash(slug, day, pass, rel, choice)
        .map_err(|e| gate.content_err(e))
}

/// Webview ids for the history commands, checked before the engine sees
/// them; the engine checks them again.
fn require_history_ids(slug: &str, rel: &str, commit: Option<&str>) -> Result<(), String> {
    if !repo::valid_slug(slug) {
        return Err(front_msg(format!("invalid slug {slug:?}")));
    }
    require_plain_rel(rel)?;
    match commit {
        Some(c) if !repo::is_commit_id(c) => Err(front_msg(format!("invalid commit id {c:?}"))),
        _ => Ok(()),
    }
}

fn file_history_sync(
    engine: &mut Engine,
    slug: &str,
    rel: &str,
) -> Result<Vec<HistoryVersion>, String> {
    require_history_ids(slug, rel, None)?;
    engine.file_history(slug, rel).map_err(front_err)
}

fn deleted_files_sync(engine: &mut Engine, slug: &str) -> Result<Vec<DeletedFile>, String> {
    if !repo::valid_slug(slug) {
        return Err(front_msg(format!("invalid slug {slug:?}")));
    }
    engine.deleted_files(slug).map_err(front_err)
}

/// Unlocked, a sealed version reads as its plaintext (the engine opens it).
fn read_history_file_sync(
    engine: &mut Engine,
    identity: &IdentityHandle,
    slug: &str,
    rel: &str,
    commit: &str,
) -> Result<FileContent, String> {
    require_history_ids(slug, rel, Some(commit))?;
    let gate = Gate::load(&engine.home, identity, slug)?;
    gate.check(Path::new(rel), false)?;
    let file = engine
        .read_history_file(slug, rel, commit, MAX_PREVIEW_BYTES)
        .map_err(|e| gate.content_err(e))?;
    Ok(preview_bytes(file.bytes_len, file.bytes))
}

fn restore_history_sync(
    engine: &mut Engine,
    identity: &IdentityHandle,
    slug: &str,
    rel: &str,
    commit: &str,
    choice: RestoreChoice,
) -> Result<RestoreResult, String> {
    require_history_ids(slug, rel, Some(commit))?;
    let gate = Gate::load(&engine.home, identity, slug)?;
    gate.check(Path::new(rel), false)?;
    engine
        .restore_from_history(slug, rel, commit, choice)
        .map_err(|e| gate.content_err(e))
}

/// Open the resolution of `rel` and its webview view. Locked, a Secret
/// path or a side this Mac cannot open is refused.
fn open_resolution_sync(
    engine: &mut Engine,
    identity: &IdentityHandle,
    slug: &str,
    rel: &str,
) -> Result<(ResolutionSnapshot, ResolutionDto), String> {
    refuse_windows_path_form(rel)?;
    let gate = Gate::load(&engine.home, identity, slug)?;
    gate.check(Path::new(rel), false)?;
    let snap = engine
        .open_resolution(slug, Path::new(rel))
        .map_err(front_err)?;
    let secret = resolution_secret(engine, &gate, &snap)?;
    let dto = resolution_dto(&snap, engine.cfg.id8(), &gate, secret)?;
    Ok((snap, dto))
}

/// Save a resolution (`resolve_conflict` and `resolve_binary`). Locked, it
/// is refused when a side's staged blob is an envelope: the check reads the
/// staged blobs, never the snapshot's bytes, which were opened if the
/// resolution was opened while unlocked.
fn apply_resolution_sync(
    engine: &mut Engine,
    identity: &IdentityHandle,
    slug: &str,
    snap: &ResolutionSnapshot,
    discard_siblings: &[PathBuf],
    content: &[u8],
) -> Result<ResolveOutcome, String> {
    let gate = Gate::load(&engine.home, identity, slug)?;
    if gate.locked() {
        let blobs: Vec<&str> = std::iter::once(snap.live_blob.as_str())
            .chain(snap.siblings.iter().map(|s| s.blob.as_str()))
            .collect();
        if engine.staged_sealed(slug, &blobs).map_err(front_err)? {
            return Err(LOCKED_ERROR.to_string());
        }
    }
    engine
        .resolve_conflict(slug, snap, discard_siblings, content)
        .map_err(|e| gate.content_err(e))
}

/// Install the joined epoch's key into `identity`. Slow (Argon2). A
/// password under [`engine::MIN_PASSWORD_CHARS`] is refused before it.
pub(crate) fn unlock_sync(
    home: &Path,
    identity: &IdentityHandle,
    password: &str,
) -> Result<(), String> {
    if password.chars().count() < engine::MIN_PASSWORD_CHARS {
        return Err(front_msg(format!(
            "the password has at least {} characters",
            engine::MIN_PASSWORD_CHARS
        )));
    }
    engine::unlock_identity(home, identity, password).map_err(front_err)
}

fn encryption_status_sync(
    engine: &mut Engine,
    identity: &IdentityHandle,
) -> Result<EncryptionStatusDto, String> {
    let info = engine.encryption_status().map_err(front_err)?;
    let unlocked = identity
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .is_some();
    Ok(EncryptionStatusDto {
        enabled: info.enabled,
        unlocked,
        policy: engine.cfg.lock_policy,
        outdated_devices: info.outdated_devices,
        notice: info.notice,
        choice: info.choice,
        joining: info.joining,
        settings_merged: info.settings_merged,
        cloud_has_peer_data: info.cloud_has_peer_data,
        epoch_id: info.epoch_id,
        enabled_by: info.enabled_by,
        key_cached: info.key_cached,
        pending_change: info.pending_change,
        pending_from: info.pending_from,
    })
}

fn set_lock_policy_sync(home: &Path, policy: LockPolicy) -> Result<(), String> {
    let _guard = config::lock(home).map_err(front_err)?;
    let mut cfg = Config::load(home).map_err(front_err)?;
    if cfg.lock_policy != policy {
        cfg.lock_policy = policy;
        cfg.save(home).map_err(front_err)?;
    }
    Ok(())
}

fn dismiss_encryption_notice_sync(home: &Path) -> Result<(), String> {
    let _guard = config::lock(home).map_err(front_err)?;
    let mut cfg = Config::load(home).map_err(front_err)?;
    if cfg.encryption_notice.take().is_some() {
        cfg.save(home).map_err(front_err)?;
    }
    Ok(())
}

fn onboarding_state_sync(home: &Path) -> Result<OnboardingStateDto, String> {
    Ok(OnboardingStateDto {
        pending: load_cfg(home)?.onboarding_pending(),
    })
}

fn finish_onboarding_sync(home: &Path) -> Result<(), String> {
    let _guard = config::lock(home).map_err(front_err)?;
    let mut cfg = Config::load(home).map_err(front_err)?;
    if cfg.onboarding_done != Some(true) {
        cfg.onboarding_done = Some(true);
        cfg.save(home).map_err(front_err)?;
    }
    Ok(())
}

/// [`Engine::import_installed_agents`], except while onboarding is pending:
/// then nothing is added, so no agent folder is published before the
/// encryption choice (README design rule 11).
fn import_installed_agents_sync(
    home: &Path,
    engine: &SharedEngine,
) -> Result<ImportAgentsDto, String> {
    if load_cfg(home)?.onboarding_pending() {
        return Ok(ImportAgentsDto {
            added: Vec::new(),
            failed: Vec::new(),
        });
    }
    let report = engine
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .import_installed_agents()
        .map_err(front_err)?;
    Ok(import_agents_dto(report))
}

fn delete_trash_sync(
    home: &Path,
    slug: &str,
    day: &str,
    pass: &str,
    rel: Option<&str>,
) -> Result<(), String> {
    rel.map_or(Ok(()), refuse_windows_path_form)?;
    trash::delete(home, slug, day, pass, rel).map_err(front_err)
}

fn delete_trash_older_than_sync(home: &Path, before: &str) -> Result<usize, String> {
    trash::delete_older_than(home, before).map_err(front_err)
}

fn list_linkable_unstarted(
    provider_configured: bool,
    runtime_error: String,
) -> Result<Vec<LinkableRow>, String> {
    if provider_configured {
        Err(runtime_error)
    } else {
        Ok(Vec::new())
    }
}

fn list_linkable_sync(engine: &Engine) -> Result<Vec<LinkableRow>, String> {
    let tracked: Vec<&str> = engine.cfg.roots.iter().map(|r| r.slug.as_str()).collect();
    Ok(engine
        .cloud
        .list_slugs()
        .into_iter()
        .filter(|info| !tracked.contains(&info.slug.as_str()))
        .filter(|info| !engine.cfg.dismissed_slugs.contains(&info.slug))
        .map(|info| {
            // A synced name wins over the manifest's creation-time name; an
            // agent keeps its own.
            let display_name = match engine.cfg.display_names.get(&info.slug) {
                Some(name) if !info.is_agent => name.clone(),
                _ => info.display_name,
            };
            LinkableRow {
                slug: info.slug,
                display_name,
                is_agent: info.is_agent,
            }
        })
        .collect())
}

fn list_entry_children_sync(
    engine: &Engine,
    slug: &str,
    rel: &str,
) -> Result<Vec<PickerRow>, String> {
    let root = engine
        .cfg
        .roots
        .iter()
        .find(|r| r.slug == slug)
        .ok_or_else(|| front_msg(format!("unknown root {slug}")))?;
    let (entries, ignore) = engine.include_filter(slug).map_err(front_err)?;
    let ignore = crate::mirror::build_ignore(&root.path, &ignore).map_err(front_err)?;
    let guard = engine.reinclude_guard(slug).map_err(front_err)?;
    list_children_in(
        &root.path,
        rel,
        &engine.sensitive_matcher(),
        &entries,
        &ignore,
        guard.as_ref(),
    )
}

fn skip_picker_name(name: &str) -> bool {
    name == ".DS_Store" || project::staging_private(name)
}

fn list_children_in(
    root: &Path,
    rel: &str,
    matcher: &project::SensitiveMatcher,
    entries: &project::EntryList,
    ignore: &ignore::gitignore::Gitignore,
    guard: Option<&crate::mirror::ReincludeGuard>,
) -> Result<Vec<PickerRow>, String> {
    if !picker_rel_ok(rel) {
        return Err(front_msg(format!("unsafe path {rel}")));
    }
    let rel_path = Path::new(rel);
    let target = if rel.is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel_path)
    };
    listing_replace_hook(&target);
    let dir = match open_dir_nofollow(root, rel_path) {
        Ok(d) => d,
        Err(e) if is_unsafe_open(&e) => return Err(front_msg(format!("unsafe path {rel}"))),
        Err(e) => return Err(front_msg(e)),
    };
    let names = {
        let clone = dir.try_clone().map_err(front_msg)?;
        match read_dir_fd(clone) {
            Ok(n) => n,
            Err(e) if is_unsafe_open(&e) => {
                return Err(front_msg(format!("unsafe path {rel}")));
            }
            Err(e) => return Err(front_msg(e)),
        }
    };
    // The capture walk prunes each ignored folder on the way down, so nothing
    // under one is covered, whatever a `!` line says about the child.
    let in_ignored_dir = rel_path
        .ancestors()
        .filter(|d| !d.as_os_str().is_empty())
        .any(|d| ignore.matched_path_or_any_parents(d, true).is_ignore());
    let mut out = Vec::new();
    for name in names {
        let Some(name_str) = name.to_str().map(str::to_string) else {
            continue;
        };
        if skip_picker_name(&name_str) {
            continue;
        }
        let Some(kind) = child_kind(&dir, &name) else {
            continue;
        };
        let child_rel = if rel.is_empty() {
            name_str.clone()
        } else {
            format!("{rel}/{name_str}")
        };
        let child = Path::new(&child_rel);
        // The guard is per-file, like the capture it mirrors, so folders
        // keep their entry/ignore answer.
        let included = entries.contains_rel(child)
            && !in_ignored_dir
            && !ignore
                .matched_path_or_any_parents(child, kind == "directory")
                .is_ignore()
            && !(kind == "file" && guard.is_some_and(|g| g.blocks(child)));
        out.push(PickerRow {
            included,
            sensitivity: if kind == "file" {
                matcher.classify(Path::new(&child_rel))
            } else {
                None
            },
            name: name_str,
            kind,
            rel: child_rel,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

fn child_kind(dir: &File, name: &OsStr) -> Option<String> {
    let file = open_child(dir, name, false).ok()?;
    let md = file.metadata().ok()?;
    if md.is_dir() {
        Some("directory".into())
    } else if md.is_file() {
        Some("file".into())
    } else {
        None
    }
}

#[cfg(test)]
thread_local! {
    static LISTING_REPLACE_AT: std::cell::RefCell<Option<Box<dyn Fn(&Path)>>> =
        const { std::cell::RefCell::new(None) };
}

fn listing_replace_hook(path: &Path) {
    #[cfg(test)]
    LISTING_REPLACE_AT.with(|c| {
        if let Some(f) = c.borrow().as_ref() {
            f(path);
        }
    });
    let _ = path;
}

#[cfg(all(test, unix))]
fn with_listing_replace<T>(hook: impl Fn(&Path) + 'static, f: impl FnOnce() -> T) -> T {
    LISTING_REPLACE_AT.with(|c| *c.borrow_mut() = Some(Box::new(hook)));
    let out = f();
    LISTING_REPLACE_AT.with(|c| *c.borrow_mut() = None);
    out
}

/// A live file is plaintext; locked, a Secret or sticky one is refused.
fn read_tracked_file(
    home: &Path,
    identity: &IdentityHandle,
    slug: &str,
    rel: &str,
) -> Result<FileContent, String> {
    let cfg = load_cfg(home)?;
    let root = cfg
        .roots
        .iter()
        .find(|r| r.slug == slug)
        .ok_or_else(|| format!("unknown root {slug}"))?;
    refuse_windows_path_form(rel)?;
    let path = resolve_in_root(root, rel).map_err(|e| format!("{e:#}"))?;
    let base = std::fs::canonicalize(&root.path).map_err(front_msg)?;
    let inner = path.strip_prefix(&base).map_err(front_msg)?;
    let gate = Gate::new(&cfg, home, identity, slug);
    let staged = home.join("repos").join(slug).join(inner);
    gate.check(inner, starts_sealed(&staged))?;
    preview(&path)
}

/// The envelope header and tag: how much longer a sealed file is than its
/// plaintext.
const ENVELOPE_OVERHEAD: u64 = (crypt::HEADER_LEN + engine::POLY1305_TAG_LEN) as u64;

/// Whether the regular file at `path` starts with the envelope magic.
/// Reads only the magic's length; never follows a symlink.
#[cfg(unix)]
fn starts_sealed(path: &Path) -> bool {
    let mut head = [0u8; crypt::MAGIC.len()];
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW)
        .open(path)
        .and_then(|mut f| f.read_exact(&mut head))
        .is_ok_and(|()| crypt::is_envelope(&head))
}

/// Windows: the reparse point itself is opened, never its target. Fails
/// closed: any reparse point (a link, a junction, a cloud placeholder) and
/// any open or read error other than a missing path or a file too short for
/// the magic count as sealed, so the caller treats the path as locked.
#[cfg(windows)]
fn starts_sealed(path: &Path) -> bool {
    use std::io::ErrorKind;
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    let mut head = [0u8; crypt::MAGIC.len()];
    let sealed = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .and_then(|mut f| {
            if f.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Ok(true);
            }
            f.read_exact(&mut head)?;
            Ok(crypt::is_envelope(&head))
        });
    match sealed {
        Ok(sealed) => sealed,
        Err(e) => !matches!(e.kind(), ErrorKind::NotFound | ErrorKind::UnexpectedEof),
    }
}

/// The unlock gate of one project (README design rule 6): only while
/// encryption is on, and only for a Secret path (by the user's sensitive
/// patterns, `.restored` copies included) or sealed content.
pub(crate) struct Gate {
    on: bool,
    codec: mirror::Codec,
}

impl Gate {
    /// From a fresh config, read under the home lock.
    fn load(home: &Path, identity: &IdentityHandle, slug: &str) -> Result<Gate, String> {
        if !repo::valid_slug(slug) {
            return Err(front_msg(format!("invalid slug {slug:?}")));
        }
        Ok(Gate::new(&load_cfg(home)?, home, identity, slug))
    }

    fn new(cfg: &Config, home: &Path, identity: &IdentityHandle, slug: &str) -> Gate {
        Gate {
            on: engine::encryption_on(cfg),
            // Only `is_secret` and `open` are used: no recipient, and the
            // staging path's codec cache is never read.
            codec: mirror::Codec::new(
                None,
                identity.clone(),
                engine::sensitive_matcher_of(cfg),
                &home.join("repos").join(slug),
            ),
        }
    }

    fn unlocked(&self) -> bool {
        self.codec
            .identity
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    /// Encryption is on and no key is loaded.
    fn locked(&self) -> bool {
        self.on && !self.unlocked()
    }

    /// [`LOCKED_ERROR`] when locked and `rel` is Secret or `sealed`.
    fn check(&self, rel: &Path, sealed: bool) -> Result<(), String> {
        if self.locked() && (sealed || self.codec.is_secret(rel)) {
            return Err(LOCKED_ERROR.to_string());
        }
        Ok(())
    }

    /// `bytes` as plaintext: an envelope is opened, or refused.
    fn open(&self, rel: &Path, bytes: Vec<u8>) -> Result<Vec<u8>, String> {
        if !crypt::is_envelope(&bytes) {
            return Ok(bytes);
        }
        match self.codec.open(rel, &bytes).map_err(front_err)? {
            Some(plain) => Ok(plain),
            None => Err(self.sealed_error(rel)),
        }
    }

    /// Why an envelope at `rel` cannot be shown: [`LOCKED_ERROR`] while
    /// encryption is on and locked, else it is sealed to a key this Mac
    /// does not hold.
    fn sealed_error(&self, rel: &Path) -> String {
        if self.locked() {
            return LOCKED_ERROR.to_string();
        }
        #[cfg(target_os = "macos")]
        const THIS_DEVICE: &str = "this Mac";
        #[cfg(windows)]
        const THIS_DEVICE: &str = "this PC";
        #[cfg(target_os = "linux")]
        const THIS_DEVICE: &str = "this computer";
        front_msg(format!(
            "{} is encrypted with a key {THIS_DEVICE} does not hold",
            rel.display()
        ))
    }

    /// An engine error: one about envelopes this Mac cannot open
    /// ([`mirror::Locked`]) becomes [`Gate::sealed_error`].
    fn content_err(&self, e: anyhow::Error) -> String {
        match e.downcast_ref::<mirror::Locked>() {
            Some(locked) => {
                let rel = locked.paths.first().cloned().unwrap_or_default();
                self.sealed_error(&rel)
            }
            None => front_err(e),
        }
    }
}

/// Record a user action that needed the unlock (for the idle lock): one on
/// a Secret path while encryption is on and the key is loaded.
fn note_use(session: &Session, home: &Path, slug: &str, rel: &str) {
    if !session.unlocked() {
        return;
    }
    if let Ok(gate) = Gate::load(home, &session.identity, slug) {
        if gate.on && gate.codec.is_secret(Path::new(rel)) {
            session.touch();
        }
    }
}

/// The webview's view of a file: at most [`MAX_PREVIEW_BYTES`], text only
/// when it is valid UTF-8. Only a regular file is read: the open cannot
/// block on a FIFO, and its handle is checked before any read.
fn preview(path: &Path) -> Result<FileContent, String> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(O_NONBLOCK);
    let mut file = opts.open(path).map_err(|e| e.to_string())?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err(front_msg("not a regular file"));
    }
    if meta.len() > MAX_PREVIEW_BYTES {
        return Ok(preview_bytes(meta.len(), None));
    }
    #[cfg(unix)]
    crate::nofollow::set_blocking(&file).map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    Ok(preview_bytes(bytes.len() as u64, Some(bytes)))
}

/// [`preview`] of bytes already read: `None` when they were over the cap.
fn preview_bytes(len: u64, bytes: Option<Vec<u8>>) -> FileContent {
    let bytes_len = usize::try_from(len).unwrap_or(usize::MAX);
    let Some(bytes) = bytes else {
        return FileContent {
            text: None,
            binary: false,
            too_large: true,
            bytes_len,
        };
    };
    // Core has no `mirror::lossy_to_string`; valid UTF-8 is taken as-is.
    match String::from_utf8(bytes) {
        Ok(text) => FileContent {
            text: Some(text),
            binary: false,
            too_large: false,
            bytes_len,
        },
        Err(_) => FileContent {
            text: None,
            binary: true,
            too_large: false,
            bytes_len,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    use std::sync::Arc;

    use crate::cloud::{CloudTop, Epoch, EpochRead, Manifest};
    use crate::config::Config;
    use crate::crypt::{IdentityHandle, KdfParams};
    use crate::engine::{Engine, Seen};
    use crate::settings;
    use crate::trash::TrashStatus;
    use tempfile::TempDir;

    #[cfg(target_os = "macos")]
    #[test]
    fn cloud_storage_mounts_lists_every_visible_dir_sorted() {
        let home = TempDir::new().unwrap();
        let cs = home.path().join(CLOUD_STORAGE);
        for name in [
            "OneDrive-Personal",
            "GoogleDrive-a@b.com",
            "Dropbox",
            ".hidden",
        ] {
            fs::create_dir_all(cs.join(name)).unwrap();
        }
        fs::write(cs.join("stray.txt"), b"x").unwrap();
        assert_eq!(
            cloud_storage_mounts(home.path()),
            vec![
                cs.join("Dropbox"),
                cs.join("GoogleDrive-a@b.com"),
                cs.join("OneDrive-Personal"),
            ]
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn cloud_storage_mounts_is_empty_without_cloud_storage() {
        let home = TempDir::new().unwrap();
        assert!(cloud_storage_mounts(home.path()).is_empty());
    }

    #[test]
    fn windows_cloud_folders_lists_existing_onedrive_dropbox_and_google_drive() {
        let home = TempDir::new().unwrap();
        let h = home.path();
        for name in ["OneDrive - Contoso", "OneDrive", "Dropbox", "Documents"] {
            fs::create_dir_all(h.join(name)).unwrap();
        }
        fs::write(h.join("OneDrive.txt"), b"x").unwrap();
        let google = TempDir::new().unwrap();
        assert_eq!(
            windows_cloud_folders(h, google.path()),
            vec![
                h.join("OneDrive"),
                h.join("OneDrive - Contoso"),
                h.join("Dropbox"),
                google.path().to_path_buf(),
            ]
        );
        assert!(windows_cloud_folders(google.path(), &h.join("missing")).is_empty());
    }

    #[test]
    fn linux_cloud_folders_lists_existing_onedrive_then_known_clients() {
        let home = TempDir::new().unwrap();
        let h = home.path();
        for name in [
            "Sync",
            "Nextcloud",
            "OneDrive - Contoso",
            "OneDrive",
            "Google Drive",
            "Dropbox",
            "Documents",
            "pCloudDrive",
        ] {
            fs::create_dir_all(h.join(name)).unwrap();
        }
        fs::write(h.join("OneDrive.txt"), b"x").unwrap();
        fs::write(h.join("MEGA"), b"x").unwrap();
        assert_eq!(
            linux_cloud_folders(h),
            vec![
                h.join("OneDrive"),
                h.join("OneDrive - Contoso"),
                h.join("Dropbox"),
                h.join("Google Drive"),
                h.join("Nextcloud"),
                h.join("Sync"),
            ]
        );
        assert!(linux_cloud_folders(&h.join("missing")).is_empty());
    }

    #[test]
    fn cloud_folder_target_opens_the_dotlore_folder_inside_the_provider() {
        let provider = TempDir::new().unwrap();
        let dotlore = provider.path().join("dotlore");
        fs::create_dir(&dotlore).unwrap();
        assert_eq!(
            cloud_folder_target(provider.path()),
            crate::portable::canonicalize(&dotlore).unwrap()
        );
    }

    #[test]
    fn cloud_folder_target_falls_back_to_the_provider_before_the_first_publish() {
        let provider = TempDir::new().unwrap();
        assert_eq!(cloud_folder_target(provider.path()), provider.path());
    }

    #[cfg(unix)]
    fn dir_root(path: PathBuf) -> config::Root {
        config::Root {
            slug: "test".into(),
            path,
            initializing: false,
        }
    }

    struct Fx {
        _home: TempDir,
        root: TempDir,
        _provider: TempDir,
        engine: Engine,
        slug: String,
    }

    fn fixture() -> Fx {
        let home = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let provider = TempDir::new().unwrap();
        let cfg = Config {
            device_id: "a".repeat(32),
            device_name: "Mac A Pro".into(),
            provider_dir: Some(provider.path().to_path_buf()),
            roots: Vec::new(),
            default_patterns: Some(vec!["CLAUDE.md".into()]),
            default_ignore: None,
            ..Default::default()
        };
        cfg.save(home.path()).unwrap();
        let mut engine = Engine::new(home.path(), home.path(), cfg).unwrap();
        fs::write(root.path().join("CLAUDE.md"), b"one\n").unwrap();
        let slug = engine.add_root(root.path(), Some("proj")).unwrap().slug;
        Fx {
            _home: home,
            root,
            _provider: provider,
            engine,
            slug,
        }
    }

    fn write(fx: &Fx, rel: &str, body: &[u8]) {
        let p = fx.root.path().join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(p, body).unwrap();
    }

    fn fill(fx: &Fx, rel: &str, n: usize) {
        write(fx, rel, &vec![b'x'; n]);
    }

    #[cfg(unix)]
    #[test]
    fn resolve_in_root_rejects_paths_escaping_the_root() {
        let tmp = TempDir::new().unwrap();
        let root_dir = tmp.path().join("root");
        fs::create_dir(&root_dir).unwrap();
        fs::write(root_dir.join("inside.txt"), "ok").unwrap();

        let secret = tmp.path().join("secret");
        fs::write(&secret, "nope").unwrap();

        let link = root_dir.join("escape");
        symlink(&secret, &link).unwrap();

        let root = dir_root(root_dir);
        assert!(
            resolve_in_root(&root, "../secret").is_err(),
            "../secret must not escape the tracked root"
        );
        assert!(
            resolve_in_root(&root, "escape").is_err(),
            "a symlink pointing outside the root must be rejected"
        );
    }

    #[test]
    fn track_entry_rejects_a_path_outside_the_project() {
        let mut fx = fixture();
        let before = fx.engine.list_entries(&fx.slug).unwrap();
        assert!(
            track_entry_sync(&mut fx.engine, &fx.slug, "../secret", None, false).is_err(),
            "a relative escape must be rejected"
        );
        assert!(
            track_entry_sync(&mut fx.engine, &fx.slug, "/tmp/secret", None, false).is_err(),
            "an absolute path must be rejected"
        );
        assert_eq!(
            fx.engine.list_entries(&fx.slug).unwrap(),
            before,
            "a rejected track must not mutate the include-list"
        );
    }

    #[test]
    fn track_entry_rejects_a_file_over_the_max_file_size() {
        let mut fx = fixture();
        fx.engine.set_max_file_mb(1).unwrap();
        fill(&fx, "huge.bin", 1024 * 1024 + 1);
        let before = fx.engine.list_entries(&fx.slug).unwrap();
        let err = track_entry_sync(&mut fx.engine, &fx.slug, "huge.bin", None, false)
            .expect_err("over-limit file must be rejected");
        assert!(
            err.contains("bytes") || err.contains("limit") || err.contains("huge.bin"),
            "error should name the limit: {err}"
        );
        assert_eq!(
            fx.engine.list_entries(&fx.slug).unwrap(),
            before,
            "rejecting an over-limit file must not add it"
        );
    }

    #[test]
    fn track_entry_asks_to_confirm_a_secret_file_without_mutating() {
        let mut fx = fixture();
        write(&fx, ".env.production", b"TOKEN=1\n");
        let picker = list_entry_children_sync(&fx.engine, &fx.slug, "").unwrap();
        let row = picker
            .iter()
            .find(|row| row.rel == ".env.production")
            .unwrap();
        assert_eq!(row.sensitivity, Some(project::Sensitivity::Secret));
        let inspected = inspect_entry_sync(&mut fx.engine, &fx.slug, ".env.production").unwrap();
        assert_eq!(inspected.sensitivity, Some(project::Sensitivity::Secret));
        let before = fx.engine.list_entries(&fx.slug).unwrap();
        let result =
            track_entry_sync(&mut fx.engine, &fx.slug, ".env.production", None, false).unwrap();
        assert_eq!(
            result,
            TrackResultDto::ConfirmSensitive {
                paths: vec![".env.production".into()],
                more: false,
            }
        );
        assert_eq!(fx.engine.list_entries(&fx.slug).unwrap(), before);
    }

    #[test]
    fn list_entry_children_marks_what_a_tracked_folder_covers() {
        let mut fx = fixture();
        write(&fx, "docs/a.md", b"a\n");
        write(&fx, "docs/sub/x.md", b"x\n");
        write(&fx, "docs/__pycache__/y.pyc", b"y\n");
        write(&fx, "other/z.md", b"z\n");
        fs::create_dir_all(fx.root.path().join("docs/new")).unwrap();
        fx.engine
            .track_entry(&fx.slug, Path::new("docs"), None)
            .unwrap();
        fx.engine
            .untrack_entry(&fx.slug, Path::new("docs/sub"))
            .unwrap();

        let included = |rel: &str| {
            let parent = Path::new(rel).parent().unwrap().to_str().unwrap();
            list_entry_children_sync(&fx.engine, &fx.slug, parent)
                .unwrap()
                .into_iter()
                .find(|row| row.rel == rel)
                .unwrap()
                .included
        };
        assert!(included("docs"));
        assert!(included("docs/a.md"));
        assert!(
            included("docs/new"),
            "an empty folder under docs/ is covered"
        );
        assert!(!included("docs/sub"), "a punched hole is not covered");
        assert!(
            !included("docs/__pycache__"),
            "an ignored folder is not covered"
        );
        assert!(!included("other"));
    }

    #[test]
    fn a_guarded_sensitive_file_is_not_covered() {
        let td = TempDir::new().unwrap();
        let root = td.path();
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::write(root.join("docs/keep.log"), b"k\n").unwrap();
        fs::write(root.join("docs/credentials.log"), b"c\n").unwrap();
        let mut file = project::ProjectFile::default();
        file.entries.insert(
            "docs/".into(),
            project::EntryRecord {
                gen: 1,
                state: project::State::Tracked,
            },
        );
        let matcher = project::SensitiveMatcher::default_secret();
        let guard = crate::mirror::ReincludeGuard::new(root, "*.log\n", matcher.clone()).unwrap();
        let ignore = crate::mirror::build_ignore(root, "*.log\n!*.log\n").unwrap();
        let rows = list_children_in(
            root,
            "docs",
            &matcher,
            &file.tracked(),
            &ignore,
            Some(&guard),
        )
        .unwrap();
        let included = |rel: &str| rows.iter().find(|row| row.rel == rel).unwrap().included;
        assert!(included("docs/keep.log"));
        assert!(
            !included("docs/credentials.log"),
            "a re-included secret the capture guard blocks is not covered"
        );
    }

    #[test]
    fn a_file_under_an_ignored_folder_is_not_covered() {
        let td = TempDir::new().unwrap();
        let root = td.path();
        fs::create_dir_all(root.join("plans")).unwrap();
        fs::write(root.join("plans/notes.md"), b"n\n").unwrap();
        let mut file = project::ProjectFile::default();
        file.entries.insert(
            "plans/".into(),
            project::EntryRecord {
                gen: 1,
                state: project::State::Tracked,
            },
        );
        let matcher = project::SensitiveMatcher::default_secret();
        let included = |ignore_text: &str| {
            let ignore = crate::mirror::build_ignore(root, ignore_text).unwrap();
            list_children_in(root, "plans", &matcher, &file.tracked(), &ignore, None)
                .unwrap()
                .into_iter()
                .find(|row| row.rel == "plans/notes.md")
                .unwrap()
                .included
        };
        assert!(
            !included("/plans/\n!/plans/notes.md\n"),
            "the capture walk never enters an ignored folder"
        );
        assert!(included("/plans/\n!/plans/\n"));
    }

    #[test]
    fn list_entry_children_uses_the_custom_sensitive_patterns() {
        let mut fx = fixture();
        write(&fx, "x.secret", b"k\n");
        write(&fx, ".env", b"TOKEN=1\n");
        fx.engine
            .set_sensitive_patterns(vec!["*.secret".into()])
            .unwrap();
        let picker = list_entry_children_sync(&fx.engine, &fx.slug, "").unwrap();
        let sensitivity = |rel: &str| {
            picker
                .iter()
                .find(|row| row.rel == rel)
                .unwrap()
                .sensitivity
        };
        assert_eq!(sensitivity("x.secret"), Some(project::Sensitivity::Secret));
        assert_eq!(sensitivity(".env"), Some(project::Sensitivity::Secret));
    }

    #[test]
    fn folder_preview_and_track_list_secret_descendants_with_a_cap() {
        let mut fx = fixture();
        for n in 0..21 {
            write(&fx, &format!("notes/credentials-{n:02}.json"), b"{}\n");
        }
        write(&fx, "notes/plain.md", b"ok\n");

        let picker = list_entry_children_sync(&fx.engine, &fx.slug, "").unwrap();
        let folder = picker.iter().find(|row| row.rel == "notes").unwrap();
        let row_json = serde_json::to_value(folder).unwrap();
        assert!(
            row_json.get("secret_descendants").is_none(),
            "listing a folder must defer the descendant scan"
        );

        let inspected = inspect_entry_sync(&mut fx.engine, &fx.slug, "notes").unwrap();
        assert_eq!(inspected.secret_descendants.len(), 20);
        assert!(inspected.secret_descendants_more);
        let before = fx.engine.list_entries(&fx.slug).unwrap();
        let result = track_entry_sync(&mut fx.engine, &fx.slug, "notes", None, false).unwrap();
        match result {
            TrackResultDto::ConfirmSensitive { paths, more } => {
                assert_eq!(paths.len(), 20);
                assert!(
                    more,
                    "the confirmation must disclose additional secret files"
                );
                assert!(paths
                    .iter()
                    .all(|path| path.starts_with("notes/credentials-")));
            }
            other => panic!("expected secret confirmation, got {other:?}"),
        }
        assert_eq!(fx.engine.list_entries(&fx.slug).unwrap(), before);
        assert_eq!(
            track_entry_sync(&mut fx.engine, &fx.slug, "notes", None, true).unwrap(),
            TrackResultDto::Done
        );
        assert!(fx
            .engine
            .list_entries(&fx.slug)
            .unwrap()
            .iter()
            .any(|entry| entry.key == "notes/"));
    }

    #[test]
    fn oversized_secret_descendant_still_requires_confirmation() {
        let mut fx = fixture();
        fx.engine.set_max_file_mb(1).unwrap();
        fill(&fx, "notes/credentials.json", 1024 * 1024 + 1);
        let before = fx.engine.list_entries(&fx.slug).unwrap();

        let result = track_entry_sync(&mut fx.engine, &fx.slug, "notes", None, false).unwrap();
        assert_eq!(
            result,
            TrackResultDto::ConfirmSensitive {
                paths: vec!["notes/credentials.json".into()],
                more: false,
            }
        );
        assert_eq!(fx.engine.list_entries(&fx.slug).unwrap(), before);
    }

    #[test]
    fn folder_track_finds_a_deeply_nested_secret() {
        let mut fx = fixture();
        write(&fx, "notes/deep/er/credentials.json", b"{}\n");
        write(&fx, "notes/deep/er/plain.md", b"ok\n");
        let before = fx.engine.list_entries(&fx.slug).unwrap();

        let result = track_entry_sync(&mut fx.engine, &fx.slug, "notes", None, false).unwrap();
        assert_eq!(
            result,
            TrackResultDto::ConfirmSensitive {
                paths: vec!["notes/deep/er/credentials.json".into()],
                more: false,
            }
        );
        assert_eq!(fx.engine.list_entries(&fx.slug).unwrap(), before);
    }

    #[test]
    fn confirmed_sensitive_track_adds_the_file() {
        let mut fx = fixture();
        write(&fx, "certs/server.pem", b"certificate\n");
        assert_eq!(
            track_entry_sync(&mut fx.engine, &fx.slug, "certs/server.pem", None, true).unwrap(),
            TrackResultDto::Done
        );
        assert!(fx
            .engine
            .list_entries(&fx.slug)
            .unwrap()
            .iter()
            .any(|entry| entry.key == "certs/server.pem"));
    }

    #[test]
    fn token_hint_and_plain_file_track_without_secret_confirmation() {
        let mut fx = fixture();
        write(&fx, ".mcp.json", b"{}\n");
        write(&fx, "plain.txt", b"ok\n");
        let picker = list_entry_children_sync(&fx.engine, &fx.slug, "").unwrap();
        assert_eq!(
            picker
                .iter()
                .find(|row| row.rel == ".mcp.json")
                .unwrap()
                .sensitivity,
            Some(project::Sensitivity::TokenHint)
        );
        for rel in [".mcp.json", "plain.txt"] {
            assert_eq!(
                track_entry_sync(&mut fx.engine, &fx.slug, rel, None, false).unwrap(),
                TrackResultDto::Done,
                "{rel}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn entry_picker_cannot_list_above_root_or_follow_symlinks() {
        let fx = fixture();
        let outside = fx.root.path().parent().unwrap().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("secret.txt"), "nope").unwrap();
        write(&fx, "sub/ok.txt", b"ok\n");
        symlink(&outside, fx.root.path().join("link")).unwrap();

        assert!(
            list_entry_children_sync(&fx.engine, &fx.slug, "..").is_err(),
            "`..` must not list above the project root"
        );
        assert!(
            list_entry_children_sync(&fx.engine, &fx.slug, "/").is_err(),
            "an absolute path must be rejected"
        );
        assert!(
            list_entry_children_sync(&fx.engine, &fx.slug, "../outside").is_err(),
            "a traversal must be rejected"
        );
        assert!(
            list_entry_children_sync(&fx.engine, &fx.slug, "link").is_err(),
            "listing through a symlink must be rejected"
        );

        let kids = list_entry_children_sync(&fx.engine, &fx.slug, "").unwrap();
        assert!(
            !kids
                .iter()
                .any(|k| k.name == ".." || k.name == "." || k.rel.contains("..")),
            "root listing must not return navigable ancestors: {kids:?}"
        );
        assert!(
            !kids.iter().any(|k| k.name == "link"),
            "a symlink child must not be returned as a candidate: {kids:?}"
        );
        assert!(
            kids.iter()
                .any(|k| k.name == "sub" && k.kind == "directory" && k.rel == "sub"),
            "the real subdirectory must be listed: {kids:?}"
        );

        let listed = with_listing_replace(
            {
                let outside = outside.clone();
                move |p| {
                    if p.file_name().and_then(|n| n.to_str()) == Some("sub") {
                        let _ = fs::remove_dir_all(p);
                        let _ = symlink(&outside, p);
                    }
                }
            },
            || list_entry_children_sync(&fx.engine, &fx.slug, "sub"),
        );
        assert!(
            listed.is_err(),
            "a directory replaced by a symlink before read must not be listed: {listed:?}"
        );
        if let Ok(rows) = &listed {
            assert!(
                !rows.iter().any(|k| k.name == "secret.txt"),
                "must not leak the planted symlink target: {rows:?}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn entry_picker_rejects_windows_path_forms() {
        let mut fx = fixture();
        write(&fx, "docs/a.md", b"ok\n");
        write(&fx, "notes.md", b"ok\n");
        let keys = |engine: &mut Engine, slug: &str| -> Vec<String> {
            let rows = engine.list_entries(slug).unwrap();
            rows.into_iter().map(|e| e.key).collect()
        };
        let before = keys(&mut fx.engine, &fx.slug);

        let forms = [
            "..\\x",
            "C:x",
            "C:\\x",
            "\\\\srv\\x",
            "\\\\?\\x",
            "a\\b.md",
            "docs\\a.md",
            "notes.md:x",
            "docs/a:b.md",
            "notes.md.",
            "notes.md ",
            "docs /a.md",
            "CON",
            "docs/aux.md",
        ];
        let mut accepted = Vec::new();
        for rel in forms {
            if require_plain_rel(rel).is_ok() {
                accepted.push(format!("require_plain_rel {rel}"));
            }
            if picker_rel_ok(rel) {
                accepted.push(format!("picker_rel_ok {rel}"));
            }
            if list_entry_children_sync(&fx.engine, &fx.slug, rel).is_ok() {
                accepted.push(format!("list {rel}"));
            }
            if inspect_entry_sync(&mut fx.engine, &fx.slug, rel).is_ok() {
                accepted.push(format!("inspect {rel}"));
            }
            if track_entry_sync(&mut fx.engine, &fx.slug, rel, None, true).is_ok() {
                accepted.push(format!("track {rel}"));
            }
        }
        assert!(accepted.is_empty(), "accepted: {accepted:?}");
        assert_eq!(
            keys(&mut fx.engine, &fx.slug),
            before,
            "the include-list must not change"
        );

        assert!(require_plain_rel("docs/a.md").is_ok());
        assert!(picker_rel_ok("docs/a.md"));
        assert!(list_entry_children_sync(&fx.engine, &fx.slug, "docs").is_ok());
        assert!(inspect_entry_sync(&mut fx.engine, &fx.slug, "docs/a.md").is_ok());
        assert_eq!(
            track_entry_sync(&mut fx.engine, &fx.slug, "docs/a.md", None, true).unwrap(),
            TrackResultDto::Done
        );
    }

    /// The other IPC commands that take a root- or pass-relative rel from the
    /// webview refuse the same Windows path forms before anything is read,
    /// opened, restored or deleted.
    #[cfg(windows)]
    #[test]
    fn rel_commands_reject_windows_path_forms() {
        let mut fx = fixture();
        let off = IdentityHandle::default();
        let home = fx.engine.home.clone();
        let slug = fx.slug.clone();
        write(&fx, "docs/a.md", b"live\n");
        write(&fx, "notes.md", b"live\n");
        let item = trash_item(&fx, "120000", "docs/a.md", b"trashed\n");
        let ask = RestoreChoice::Ask;
        let (day, pass) = ("2026-10-13", "120000");

        let forms = [
            "..\\x",
            "C:x",
            "C:\\x",
            "\\\\srv\\x",
            "\\\\?\\x",
            "docs\\a.md",
            "notes.md:x",
            "docs/a.md:x",
            "notes.md.",
            "docs/a.md ",
            "docs./a.md",
            "NUL",
            "docs/com1.md",
        ];
        let mut accepted = Vec::new();
        for rel in forms {
            // Delete last: a delete that got through would remove the item
            // the other rows read.
            let rows: [(&str, Result<(), String>); 5] = [
                (
                    "read_file",
                    read_tracked_file(&home, &off, &slug, rel).map(drop),
                ),
                (
                    "open_resolution",
                    open_resolution_sync(&mut fx.engine, &off, &slug, rel).map(drop),
                ),
                (
                    "read_trash_file",
                    read_trash_file_sync(&home, &off, &slug, day, pass, rel).map(drop),
                ),
                (
                    "restore_trash",
                    restore_trash_sync(&mut fx.engine, &off, &slug, day, pass, Some(rel), ask)
                        .map(drop),
                ),
                (
                    "delete_trash",
                    delete_trash_sync(&home, &slug, day, pass, Some(rel)),
                ),
            ];
            for (command, result) in rows {
                match result {
                    Err(e) if e.contains("unsafe path") => {}
                    other => accepted.push(format!("{command} {rel}: {other:?}")),
                }
            }
        }
        assert!(accepted.is_empty(), "not refused as unsafe: {accepted:?}");
        assert_eq!(fs::read(&item).unwrap(), b"trashed\n");
        assert_eq!(
            fs::read(fx.root.path().join("docs/a.md")).unwrap(),
            b"live\n"
        );
        assert_eq!(
            fs::read(fx.root.path().join("notes.md")).unwrap(),
            b"live\n"
        );

        assert!(read_tracked_file(&home, &off, &slug, "docs/a.md").is_ok());
        assert!(read_trash_file_sync(&home, &off, &slug, day, pass, "docs/a.md").is_ok());
    }

    /// Windows: a reparse point at the staged path, or a file that cannot be
    /// opened or read, counts as sealed (locked), never as plaintext. A
    /// missing path and a file too short for the magic stay "not sealed".
    #[cfg(windows)]
    #[test]
    fn starts_sealed_fails_closed_on_reparse_points_windows() {
        use std::os::windows::fs::{symlink_dir, symlink_file};
        let td = TempDir::new().unwrap();
        let dir = td.path();
        let outside = dir.join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("plain.md"), b"live plaintext, long enough").unwrap();
        let mut envelope = crypt::MAGIC.to_vec();
        envelope.extend_from_slice(b"sealed body");
        fs::write(outside.join("sealed.md"), &envelope).unwrap();
        crate::nofollow::test_links::junction(&dir.join("junction"), &outside);
        symlink_dir(&outside, dir.join("dir-link")).unwrap();
        symlink_file(outside.join("plain.md"), dir.join("file-link")).unwrap();
        symlink_file(outside.join("sealed.md"), dir.join("sealed-link")).unwrap();
        fs::write(dir.join("short"), b"ab").unwrap();
        fs::write(dir.join("plain"), b"plain text, long enough").unwrap();
        fs::write(dir.join("sealed"), &envelope).unwrap();

        let mut wrong = Vec::new();
        for (name, want) in [
            ("junction", true),
            ("dir-link", true),
            ("file-link", true),
            ("sealed-link", true),
            ("sealed", true),
            ("plain", false),
            ("short", false),
            ("missing", false),
            ("short/below", false),
        ] {
            if starts_sealed(&dir.join(name)) != want {
                wrong.push(name);
            }
        }
        assert!(wrong.is_empty(), "wrong starts_sealed for {wrong:?}");
    }

    #[test]
    fn untrack_missing_explicit_entry_succeeds() {
        let mut fx = fixture();
        write(&fx, "gone.md", b"bye\n");
        track_entry_sync(&mut fx.engine, &fx.slug, "gone.md", None, false)
            .expect("tracking gone.md should succeed");
        fs::remove_file(fx.root.path().join("gone.md")).unwrap();

        let remaining =
            untrack_entry_sync(&mut fx.engine, &fx.slug, "gone.md").expect("missing live path");
        assert!(
            !remaining.iter().any(|e| e.key == "gone.md"),
            "tombstoned entry must leave the explicit list: {remaining:?}"
        );

        let again = untrack_entry_sync(&mut fx.engine, &fx.slug, "gone.md")
            .expect("untrack of a tombstone is idempotent");
        assert!(!again.iter().any(|e| e.key == "gone.md"));
    }

    #[test]
    fn oversized_folder_confirmation_is_revalidated() {
        let mut fx = fixture();
        fx.engine.set_max_file_mb(1).unwrap();
        fx.engine.set_max_seed_folder_mb(1).unwrap();
        fill(&fx, "notes/a.md", 400_000);
        fill(&fx, "notes/b.md", 400_000);
        fill(&fx, "notes/c.md", 400_000);

        let preview =
            inspect_entry_sync(&mut fx.engine, &fx.slug, "notes").expect("inspect notes/");
        assert!(preview.confirmation_required);
        assert!(preview.bytes > preview.folder_limit);

        fill(&fx, "notes/d.md", 400_000);
        let before = fx.engine.list_entries(&fx.slug).unwrap();
        match track_entry_sync(
            &mut fx.engine,
            &fx.slug,
            "notes",
            Some(preview.bytes),
            false,
        )
        .expect("stale confirmation is not an error")
        {
            TrackResultDto::NeedsConfirmation {
                bytes,
                confirmation_required,
                ..
            } => {
                assert!(confirmation_required);
                assert!(
                    bytes > preview.bytes,
                    "remeasured size {bytes} must exceed stale confirm {}",
                    preview.bytes
                );
            }
            TrackResultDto::Done => panic!("stale smaller byte count must not mutate"),
            TrackResultDto::ConfirmSensitive { .. } => {
                panic!("plain notes folder must not ask for sensitive confirmation")
            }
        }
        assert_eq!(
            fx.engine.list_entries(&fx.slug).unwrap(),
            before,
            "NeedsConfirmation must not add the folder"
        );
    }

    #[test]
    fn list_linkable_without_a_provider_is_empty() {
        let rows = list_linkable_unstarted(false, "no sync runtime".into())
            .expect("onboarding is an empty list");
        assert!(rows.is_empty());
    }

    #[test]
    fn list_linkable_without_a_runtime_keeps_the_error_when_a_provider_is_set() {
        let err = list_linkable_unstarted(true, "runtime down".into()).unwrap_err();
        assert_eq!(err, "runtime down");
    }

    #[test]
    fn list_linkable_skips_a_dismissed_slug() {
        let mut fx = fixture();
        fx.engine
            .cloud
            .write_manifest_once(&Manifest {
                slug: "old-notes".into(),
                display_name: "Notes".into(),
                is_agent: false,
            })
            .unwrap();
        fx.engine.remove_root("old-notes").unwrap();

        let rows = list_linkable_sync(&fx.engine).expect("list_linkable");
        assert!(!rows.iter().any(|r| r.slug == "old-notes"), "{rows:?}");
    }

    #[test]
    fn list_linkable_reports_unlinked_projects_with_display_names() {
        let mut fx = fixture();
        fx.engine
            .cloud
            .write_manifest_once(&Manifest {
                slug: "old-mac-notes".into(),
                display_name: "Notes".into(),
                is_agent: false,
            })
            .unwrap();
        fx.engine
            .cloud
            .write_manifest_once(&Manifest {
                slug: "old-site".into(),
                display_name: "site".into(),
                is_agent: false,
            })
            .unwrap();
        fx.engine
            .cloud
            .write_manifest_once(&Manifest {
                slug: "claude".into(),
                display_name: ".claude".into(),
                is_agent: true,
            })
            .unwrap();
        let names = &mut fx.engine.cfg.display_names;
        names.insert("old-site".into(), "Website".into());
        names.insert("claude".into(), "Renamed".into());

        let rows = list_linkable_sync(&fx.engine).expect("list_linkable");
        assert!(
            !rows.iter().any(|r| r.slug == fx.slug),
            "already-tracked slugs must be filtered out: {rows:?}"
        );
        let notes = rows
            .iter()
            .find(|r| r.slug == "old-mac-notes")
            .expect("unlinked project must be listed");
        assert_eq!(notes.display_name, "Notes");
        assert!(!notes.is_agent);
        let site = rows.iter().find(|r| r.slug == "old-site").unwrap();
        assert_eq!(site.display_name, "Website", "the synced name wins");
        let agent = rows
            .iter()
            .find(|r| r.slug == "claude")
            .expect("unlinked agent must be listed");
        assert_eq!(agent.display_name, ".claude");
        assert!(agent.is_agent);
    }

    fn trash_item(fx: &Fx, pass: &str, rel: &str, body: &[u8]) -> PathBuf {
        let p = fx
            .engine
            .home
            .join("trash")
            .join(&fx.slug)
            .join("2026-10-13")
            .join(pass)
            .join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, body).unwrap();
        p
    }

    #[test]
    fn read_trash_file_previews_text_binary_and_too_large() {
        let fx = fixture();
        let off = IdentityHandle::default();
        let big = MAX_PREVIEW_BYTES as usize + 1;
        trash_item(&fx, "120000", "a.md", b"hello\n");
        trash_item(&fx, "120000", "bin", b"\x00\xff\x01");
        trash_item(&fx, "120000", "big", &vec![b'x'; big]);
        let read = |rel: &str| {
            read_trash_file_sync(&fx.engine.home, &off, &fx.slug, "2026-10-13", "120000", rel)
                .unwrap()
        };

        let text = read("a.md");
        assert_eq!(text.text.as_deref(), Some("hello\n"));
        assert!(!text.binary && !text.too_large);
        assert_eq!(text.bytes_len, 6);

        let bin = read("bin");
        assert!(bin.text.is_none() && bin.binary && !bin.too_large);
        assert_eq!(bin.bytes_len, 3);

        let large = read("big");
        assert!(large.text.is_none() && !large.binary && large.too_large);
        assert_eq!(large.bytes_len, big);

        fs::create_dir_all(
            fx.engine
                .home
                .join("trash")
                .join(&fx.slug)
                .join("2026-10-13/120000/dir"),
        )
        .unwrap();
        assert!(
            read_trash_file_sync(
                &fx.engine.home,
                &off,
                &fx.slug,
                "2026-10-13",
                "120000",
                "dir"
            )
            .is_err(),
            "a folder is not previewed"
        );
    }

    /// `CLAUDE.md` synced as text, then binary, then over the preview cap:
    /// its history commits, newest first.
    fn history_versions(fx: &mut Fx) -> Vec<String> {
        let big = MAX_PREVIEW_BYTES as usize + 1;
        for body in [&b"\x00\xff\x01"[..], &vec![b'x'; big]] {
            write(fx, "CLAUDE.md", body);
            fx.engine.sync_root(&fx.slug).unwrap();
        }
        let versions = file_history_sync(&mut fx.engine, &fx.slug, "CLAUDE.md").unwrap();
        assert_eq!(versions.len(), 3, "{versions:?}");
        versions.into_iter().map(|v| v.commit).collect()
    }

    #[test]
    fn read_history_file_previews_text_binary_and_too_large() {
        let mut fx = fixture();
        let off = IdentityHandle::default();
        let commits = history_versions(&mut fx);
        let mut read = |commit: &str| {
            read_history_file_sync(&mut fx.engine, &off, &fx.slug, "CLAUDE.md", commit).unwrap()
        };

        let text = read(&commits[2]);
        assert_eq!(text.text.as_deref(), Some("one\n"));
        assert!(!text.binary && !text.too_large);
        assert_eq!(text.bytes_len, 4);

        let bin = read(&commits[1]);
        assert!(bin.text.is_none() && bin.binary && !bin.too_large);
        assert_eq!(bin.bytes_len, 3);

        let large = read(&commits[0]);
        assert!(large.text.is_none() && !large.binary && large.too_large);
        assert_eq!(large.bytes_len, MAX_PREVIEW_BYTES as usize + 1);
    }

    #[test]
    fn history_commands_reject_unsafe_ids() {
        let mut fx = fixture();
        let off = IdentityHandle::default();
        let commits = history_versions(&mut fx);
        let slug = fx.slug.clone();
        let ok = commits[2].as_str();
        let live = fx.root.path().join("CLAUDE.md");
        let before = fs::read(&live).unwrap();
        let replace = RestoreChoice::Replace;

        for (slug, rel, commit) in [
            ("..", "CLAUDE.md", ok),
            ("Bad/Slug", "CLAUDE.md", ok),
            (slug.as_str(), "../CLAUDE.md", ok),
            (slug.as_str(), "/etc/passwd", ok),
            (slug.as_str(), "", ok),
            (slug.as_str(), "CLAUDE.md", &ok[..7]),
            (slug.as_str(), "CLAUDE.md", &"z".repeat(40)),
            (slug.as_str(), "CLAUDE.md", "HEAD"),
        ] {
            let commit_ok = commit == ok;
            if commit_ok {
                assert!(file_history_sync(&mut fx.engine, slug, rel).is_err());
            }
            assert!(read_history_file_sync(&mut fx.engine, &off, slug, rel, commit).is_err());
            assert!(
                restore_history_sync(&mut fx.engine, &off, slug, rel, commit, replace).is_err()
            );
        }
        assert!(deleted_files_sync(&mut fx.engine, "..").is_err());

        assert_eq!(fs::read(&live).unwrap(), before);
        assert!(file_history_sync(&mut fx.engine, &slug, "CLAUDE.md").is_ok());
        assert!(deleted_files_sync(&mut fx.engine, &slug).is_ok());
    }

    #[test]
    fn trash_commands_reject_unsafe_ids() {
        let mut fx = fixture();
        let off = IdentityHandle::default();
        let home = fx.engine.home.clone();
        let slug = fx.slug.clone();
        let item = trash_item(&fx, "120000", "a.md", b"keep");
        let sentinel = home.join("trash").join(&slug).join("2026-10-13/x");
        fs::write(&sentinel, b"outside the pass").unwrap();
        let ask = RestoreChoice::Ask;

        for (slug, day, pass, rel) in [
            (slug.as_str(), "2026-10-13", "120000", "../x"),
            ("..", "2026-10-13", "120000", "a.md"),
            (slug.as_str(), "2026-1-3", "120000", "a.md"),
            (slug.as_str(), "2026-10-13", "14250", "a.md"),
        ] {
            assert!(read_trash_file_sync(&home, &off, slug, day, pass, rel).is_err());
            assert!(delete_trash_sync(&home, slug, day, pass, Some(rel)).is_err());
            assert!(
                restore_trash_sync(&mut fx.engine, &off, slug, day, pass, Some(rel), ask).is_err()
            );
        }
        for (slug, day, pass) in [
            ("..", "2026-10-13", "120000"),
            (slug.as_str(), "2026-1-3", "120000"),
            (slug.as_str(), "2026-10-13", "14250"),
        ] {
            assert!(delete_trash_sync(&home, slug, day, pass, None).is_err());
            assert!(restore_trash_sync(&mut fx.engine, &off, slug, day, pass, None, ask).is_err());
        }
        for before in ["undated", "..", "2026-1-3", ""] {
            assert!(delete_trash_older_than_sync(&home, before).is_err());
        }

        assert_eq!(fs::read(&item).unwrap(), b"keep");
        assert_eq!(fs::read(&sentinel).unwrap(), b"outside the pass");
        assert!(!fx.root.path().join("a.md").exists());
        assert!(!fx.root.path().join("x").exists());
    }

    #[test]
    fn delete_trash_older_than_removes_only_passes_before_the_cutoff() {
        let fx = fixture();
        let home = fx.engine.home.clone();
        let old = home
            .join("trash")
            .join(&fx.slug)
            .join("2026-01-01/120000/a.md");
        fs::create_dir_all(old.parent().unwrap()).unwrap();
        fs::write(&old, b"old").unwrap();
        let new = trash_item(&fx, "120000", "a.md", b"new");

        assert_eq!(delete_trash_older_than_sync(&home, "2026-06-01"), Ok(1));
        assert!(!old.exists());
        assert_eq!(fs::read(&new).unwrap(), b"new");
    }

    #[test]
    fn list_trash_reports_a_written_trash_item() {
        let fx = fixture();
        trash_item(&fx, "120000", "a.md", b"gone");
        let projects = list_trash_sync(&fx.engine.home, &fx.engine.cfg.roots).unwrap();
        assert_eq!(projects.len(), 1);
        let project = &projects[0];
        assert_eq!(project.slug, fx.slug);
        assert!(project.root.is_some());
        assert_eq!(project.passes.len(), 1);
        let pass = &project.passes[0];
        assert_eq!(
            (pass.day.as_str(), pass.pass.as_str()),
            ("2026-10-13", "120000")
        );
        assert_eq!(pass.files.len(), 1);
        assert_eq!(pass.files[0].rel, "a.md");
        assert_eq!(pass.files[0].status, Some(TrashStatus::NotInProject));
    }

    /// Unix only: off unix `cached_upload_probe` keeps no cache.
    #[cfg(unix)]
    #[test]
    fn upload_cache_reprobes_a_recreated_file() {
        let td = TempDir::new().unwrap();
        let bundle = td.path().join("1.bundle");
        fs::write(&bundle, b"aaaa").unwrap();
        let cache = Mutex::new(HashSet::new());
        let calls = std::cell::Cell::new(0);
        let probe = |_: &Path| {
            calls.set(calls.get() + 1);
            Some(true)
        };
        assert_eq!(cached_upload_probe(&cache, &bundle, probe), Some(true));
        assert_eq!(cached_upload_probe(&cache, &bundle, probe), Some(true));
        assert_eq!(calls.get(), 1);
        // Same path, same length, new inode: a re-created file is unconfirmed.
        let fresh = td.path().join("fresh");
        fs::write(&fresh, b"bbbb").unwrap();
        fs::rename(&fresh, &bundle).unwrap();
        assert_eq!(cached_upload_probe(&cache, &bundle, probe), Some(true));
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn upload_cache_never_keeps_a_not_uploaded_answer() {
        let td = TempDir::new().unwrap();
        let bundle = td.path().join("1.bundle");
        fs::write(&bundle, b"aaaa").unwrap();
        let cache = Mutex::new(HashSet::new());
        let calls = std::cell::Cell::new(0);
        let probe = |_: &Path| {
            calls.set(calls.get() + 1);
            Some(false)
        };
        assert_eq!(cached_upload_probe(&cache, &bundle, probe), Some(false));
        assert_eq!(cached_upload_probe(&cache, &bundle, probe), Some(false));
        assert_eq!(calls.get(), 2);
        assert!(cache.lock().unwrap().is_empty());
    }

    // --- Phase 4.1: session, unlock and content gates ------------------------
    //
    // Gated helpers take the identity handle explicitly: no Tauri `State`.
    //
    // The synced choice is read through `settings::local`, the snapshot this
    // Mac publishes, so it is checked as the synced `encryption_choice` key.

    const LOCKED: &str = "locked: unlock Dotlore to continue";
    const PASSWORD: &str = "fake test password one";
    const NEW_PASSWORD: &str = "fake test password two";
    /// Secret only by the custom pattern [`secret_fixture`] sets (not by a
    /// builtin, so the sticky test can drop it), under the tracked `sub/` so
    /// a wipe's re-seed from the patterns keeps it.
    const SECRET: &str = "sub/vault.txt";
    const TRASH_DAY: &str = "2026-10-13";
    const TRASH_PASS: &str = "120000";

    fn fake_text(tag: &str) -> String {
        format!("{{\"token\": \"fake-test-token-{tag}\"}}\n")
    }

    /// [`fixture`] plus a tracked Secret file, synced in plaintext; this Mac
    /// may join a format-2 epoch, wraps with a cheap Argon2 cost and has an
    /// identity handle of its own (`None` in it means locked).
    fn secret_fixture() -> (Fx, IdentityHandle) {
        let mut fx = fixture();
        fx.engine
            .set_sensitive_patterns(vec!["vault.txt".into()])
            .unwrap();
        fx.engine
            .set_default_patterns(vec!["CLAUDE.md".into(), "sub/".into()])
            .unwrap();
        write(&fx, SECRET, fake_text("v1").as_bytes());
        assert_eq!(
            track_entry_sync(&mut fx.engine, &fx.slug, "sub", None, true).unwrap(),
            TrackResultDto::Done
        );
        fx.engine.sync_root(&fx.slug).unwrap();
        fx.engine.set_supported_format(2);
        fx.engine.set_kdf_params(KdfParams {
            m_kib: 64,
            t: 1,
            p: 1,
        });
        let key = IdentityHandle::default();
        fx.engine.set_identity_handle(key.clone());
        (fx, key)
    }

    /// [`secret_fixture`] with encryption turned on (unlocked), then a second
    /// version of both files, since the wipe restarted the history.
    fn encrypted_fixture() -> (Fx, IdentityHandle) {
        let (mut fx, key) = secret_fixture();
        fx.engine.enable_encryption(PASSWORD, None).unwrap();
        assert!(
            key.read().unwrap().is_some(),
            "enabling left the Mac locked"
        );
        write(&fx, SECRET, fake_text("v2").as_bytes());
        write(&fx, "CLAUDE.md", b"two\n");
        fx.engine.sync_root(&fx.slug).unwrap();
        (fx, key)
    }

    fn staging_git(fx: &Fx) -> git::Git {
        git::Git::new(
            fx.engine.home.join("repos").join(&fx.slug),
            "Mac A Pro",
            &"a".repeat(32),
        )
    }

    /// The staged bytes of `rel` at `commit`.
    fn staged_at(fx: &Fx, commit: &str, rel: &str) -> Vec<u8> {
        let out = staging_git(fx)
            .run(&["show", &format!("{commit}:{rel}")])
            .unwrap();
        assert!(out.status.success(), "{rel} at {commit}");
        out.stdout
    }

    /// A conflict sibling of `CLAUDE.md` committed straight into staging.
    fn plant_sibling(fx: &Fx) {
        let git = staging_git(fx);
        let sibling = "CLAUDE.conflict-bbbbbbbb-abc1234.md";
        fs::write(
            fx.engine.home.join("repos").join(&fx.slug).join(sibling),
            b"theirs\n",
        )
        .unwrap();
        git.ok(&["add", "-A"]).unwrap();
        git.ok(&["commit", "-m", "conflict"]).unwrap();
    }

    /// Every gated command on `rel`, `(command, result)`, in an order where
    /// none disturbs the next. `snap` is a resolution of `rel` opened earlier;
    /// a resolve counts as fine only when it is applied.
    fn gated(
        fx: &mut Fx,
        key: &IdentityHandle,
        rel: &str,
        snap: &ResolutionSnapshot,
    ) -> Vec<(&'static str, Result<(), String>)> {
        let (home, slug) = (fx.engine.home.clone(), fx.slug.clone());
        let commit = file_history_sync(&mut fx.engine, &slug, rel).unwrap()[0]
            .commit
            .clone();
        trash_item(fx, TRASH_PASS, rel, b"a trashed copy\n");
        let discard: Vec<PathBuf> = snap.siblings.iter().map(|s| s.path.clone()).collect();
        let replace = RestoreChoice::Replace;
        vec![
            (
                "read_file",
                read_tracked_file(&home, key, &slug, rel).map(drop),
            ),
            (
                "open_resolution",
                open_resolution_sync(&mut fx.engine, key, &slug, rel).map(drop),
            ),
            (
                "resolve_conflict / resolve_binary",
                apply_resolution_sync(&mut fx.engine, key, &slug, snap, &discard, b"resolved\n")
                    .and_then(|out| match out {
                        ResolveOutcome::Applied(_) => Ok(()),
                        other => Err(format!("not applied: {other:?}")),
                    }),
            ),
            (
                "read_history_file",
                read_history_file_sync(&mut fx.engine, key, &slug, rel, &commit).map(drop),
            ),
            (
                "restore_history",
                restore_history_sync(&mut fx.engine, key, &slug, rel, &commit, replace).map(drop),
            ),
            (
                "read_trash_file",
                read_trash_file_sync(&home, key, &slug, TRASH_DAY, TRASH_PASS, rel).map(drop),
            ),
            (
                "restore_trash",
                restore_trash_sync(
                    &mut fx.engine,
                    key,
                    &slug,
                    TRASH_DAY,
                    TRASH_PASS,
                    Some(rel),
                    replace,
                )
                .map(drop),
            ),
        ]
    }

    /// With encryption off nothing asks for a password, Secret paths
    /// included (`docs/later/2026-09-25-resolve-refuses-without-any-password.md`).
    #[test]
    fn with_encryption_off_secret_content_needs_no_password() {
        let (mut fx, key) = secret_fixture();
        let (home, slug) = (fx.engine.home.clone(), fx.slug.clone());
        assert!(key.read().unwrap().is_none());

        let live = read_tracked_file(&home, &key, &slug, SECRET).unwrap();
        assert_eq!(live.text, Some(fake_text("v1")));
        let commit = file_history_sync(&mut fx.engine, &slug, SECRET).unwrap()[0]
            .commit
            .clone();
        let old = read_history_file_sync(&mut fx.engine, &key, &slug, SECRET, &commit).unwrap();
        assert_eq!(old.text, Some(fake_text("v1")));

        let (snap, _) = open_resolution_sync(&mut fx.engine, &key, &slug, SECRET).unwrap();
        for (cmd, res) in gated(&mut fx, &key, SECRET, &snap) {
            assert_eq!(res, Ok(()), "{cmd} on a Secret file with encryption off");
        }
    }

    /// Encryption on and locked: every content command on a Secret file
    /// returns the exact locked error and writes nothing; an ordinary file
    /// reads, restores and resolves as before.
    #[test]
    fn locked_gates_only_secret_content() {
        assert_eq!(LOCKED_ERROR, LOCKED);
        let (mut fx, key) = encrypted_fixture();
        let slug = fx.slug.clone();
        plant_sibling(&fx);
        // Opened while unlocked; resolving it after the lock is still gated.
        let (secret_snap, dto) = open_resolution_sync(&mut fx.engine, &key, &slug, SECRET).unwrap();
        assert!(dto.secret, "a Secret resolution is not marked Secret");
        fx.engine.lock();
        assert!(key.read().unwrap().is_none());

        for (cmd, res) in gated(&mut fx, &key, SECRET, &secret_snap) {
            assert_eq!(res, Err(LOCKED.to_string()), "{cmd} on a Secret file");
        }
        assert_eq!(
            fs::read_to_string(fx.root.path().join(SECRET)).unwrap(),
            fake_text("v2"),
            "a locked command wrote the Secret file"
        );

        let (snap, dto) = open_resolution_sync(&mut fx.engine, &key, &slug, "CLAUDE.md").unwrap();
        assert!(!dto.secret, "an ordinary resolution is marked Secret");
        assert_eq!(snap.siblings.len(), 1);
        for (cmd, res) in gated(&mut fx, &key, "CLAUDE.md", &snap) {
            assert_eq!(res, Ok(()), "{cmd} on an ordinary file while locked");
        }
        assert!(fx.engine.conflicts(&slug).unwrap().is_empty());

        // Sticky: no longer Secret by pattern, but its staged blob is still
        // an envelope, so the resolution stays Secret. Opened unlocked: a
        // sealed side is refused while locked. Unlocked first: a locked Mac
        // cannot drop the custom `vault.txt` line.
        unlock_sync(&fx.engine.home.clone(), &key, PASSWORD).unwrap();
        fx.engine
            .set_sensitive_patterns(vec!["*.pem".into()])
            .unwrap();
        assert_eq!(
            fx.engine.sensitive_matcher().classify(Path::new(SECRET)),
            None,
            "still Secret by pattern"
        );
        let (_, dto) = open_resolution_sync(&mut fx.engine, &key, &slug, SECRET).unwrap();
        assert!(dto.secret, "a sticky resolution is not marked Secret");
    }

    /// Windows: the live file's rel reaches the Secret patterns through a
    /// `\`-joined path. A pattern with a `/` still matches it while locked
    /// (a live-only file has no sealed staged copy, so only the pattern
    /// can gate it); a file beside it that no pattern names still reads.
    #[cfg(windows)]
    #[test]
    fn a_secret_pattern_with_a_slash_gates_a_subfolder_file_while_locked() {
        let (mut fx, key) = encrypted_fixture();
        let (home, slug) = (fx.engine.home.clone(), fx.slug.clone());
        fx.engine
            .set_sensitive_patterns(vec!["sub/deep/*.txt".into()])
            .unwrap();
        write(&fx, "sub/deep/token.txt", b"fresh\n");
        write(&fx, "sub/deep/plain.md", b"plain\n");
        fx.engine.lock();
        assert!(key.read().unwrap().is_none());

        assert_eq!(
            read_tracked_file(&home, &key, &slug, "sub/deep/token.txt").map(drop),
            Err(LOCKED.to_string())
        );
        let plain = read_tracked_file(&home, &key, &slug, "sub/deep/plain.md").unwrap();
        assert_eq!(plain.text.as_deref(), Some("plain\n"));
    }

    /// `sensitive_match` names each list that matches, from the engine's
    /// stored list, and refuses a rel that is not a plain relative path.
    #[test]
    fn sensitive_match_names_the_builtin_and_the_custom_list() {
        let mut fx = fixture();
        let slug = fx.slug.clone();
        fx.engine
            .set_sensitive_patterns(vec!["/notes/plan.md".into(), "*.key".into()])
            .unwrap();
        for (rel, builtin, custom) in [
            ("certs/server.pem", true, false),
            ("notes/plan.md", false, true),
            ("certs/server.key", true, true),
            ("CLAUDE.md", false, false),
        ] {
            assert_eq!(
                sensitive_match_in(&fx.engine, &slug, rel),
                Ok(project::SensitiveMatch { builtin, custom }),
                "{rel}"
            );
        }
        for rel in ["", "/etc/passwd", "../x.key", "a/../b.key", "./a.key"] {
            assert!(
                sensitive_match_in(&fx.engine, &slug, rel).is_err(),
                "{rel:?}"
            );
        }
        assert!(sensitive_match_in(&fx.engine, "nope", "CLAUDE.md").is_err());
        // The menu's builtin-only answer never takes the engine: the same
        // builtin column, no custom list, the same refusals.
        for (rel, builtin) in [("certs/server.pem", true), ("notes/plan.md", false)] {
            assert_eq!(
                builtin_match(&slug, rel),
                Ok(project::SensitiveMatch {
                    builtin,
                    custom: false
                }),
                "{rel}"
            );
        }
        for rel in ["", "/etc/passwd", "../x.key", "a/../b.key", "./a.key"] {
            assert!(builtin_match(&slug, rel).is_err(), "{rel:?}");
        }
        assert!(builtin_match("../nope", "CLAUDE.md").is_err());
    }

    /// A conflict side over the preview cap is held by its size only and
    /// resolves as binary; one exactly at the cap is still text.
    #[test]
    fn a_conflict_side_over_the_preview_cap_is_binary() {
        let mut fx = fixture();
        let key = IdentityHandle::default();
        let slug = fx.slug.clone();
        let cap = MAX_PREVIEW_BYTES as usize;
        let plant = |fx: &Fx, len: usize| {
            let sibling = "CLAUDE.conflict-bbbbbbbb-abc1234.md";
            let staging = fx.engine.home.join("repos").join(&fx.slug);
            fs::write(staging.join(sibling), vec![b'a'; len]).unwrap();
            let git = staging_git(fx);
            git.ok(&["add", "-A"]).unwrap();
            git.ok(&["commit", "-m", "conflict"]).unwrap();
        };

        plant(&fx, cap);
        let (_, dto) = open_resolution_sync(&mut fx.engine, &key, &slug, "CLAUDE.md").unwrap();
        assert!(!dto.binary, "a side at the cap is not text");
        assert_eq!(dto.siblings[0].bytes_len, cap);
        assert_eq!(dto.siblings[0].text.as_deref().map(str::len), Some(cap));

        // Just over the cap (read whole, then measured), and far over it
        // (never read whole).
        let mut snap = None;
        for len in [cap + 1, 2 * cap] {
            plant(&fx, len);
            let (s, dto) = open_resolution_sync(&mut fx.engine, &key, &slug, "CLAUDE.md").unwrap();
            assert!(dto.binary, "a side of {len} bytes is not binary");
            assert!(dto.live_text.is_none() && dto.siblings[0].text.is_none());
            assert_eq!(dto.siblings[0].bytes_len, len, "not the real size");
            assert_eq!(dto.live_bytes_len, b"one\n".len());
            snap = Some(s);
        }
        let snap = snap.unwrap();

        // Keeping it writes all of it, not the empty bytes the snapshot held.
        let content = binary_content(&mut fx.engine, &key, &snap, "other", None).unwrap();
        assert_eq!(content, vec![b'a'; 2 * cap]);
        let discard: Vec<PathBuf> = snap.siblings.iter().map(|s| s.path.clone()).collect();
        let out =
            apply_resolution_sync(&mut fx.engine, &key, &slug, &snap, &discard, &content).unwrap();
        assert!(matches!(out, ResolveOutcome::Applied(_)), "{out:?}");
        assert_eq!(
            fs::read(fx.root.path().join("CLAUDE.md")).unwrap(),
            vec![b'a'; 2 * cap]
        );
    }

    #[test]
    fn a_wrong_password_does_not_unlock() {
        let (fx, key) = encrypted_fixture();
        let (home, slug) = (fx.engine.home.clone(), fx.slug.clone());
        fx.engine.lock();

        assert!(unlock_sync(&home, &key, NEW_PASSWORD).is_err());
        assert!(key.read().unwrap().is_none(), "a wrong password unlocked");
        assert_eq!(
            read_tracked_file(&home, &key, &slug, SECRET).map(drop),
            Err(LOCKED.to_string())
        );

        unlock_sync(&home, &key, PASSWORD).unwrap();
        assert!(key.read().unwrap().is_some());
        let live = read_tracked_file(&home, &key, &slug, SECRET).unwrap();
        assert_eq!(live.text, Some(fake_text("v2")));
    }

    #[test]
    fn unlocked_history_of_a_secret_file_reads_as_plaintext() {
        let (mut fx, key) = encrypted_fixture();
        let (home, slug) = (fx.engine.home.clone(), fx.slug.clone());
        fx.engine.lock();
        unlock_sync(&home, &key, PASSWORD).unwrap();

        let versions = file_history_sync(&mut fx.engine, &slug, SECRET).unwrap();
        assert_eq!(versions.len(), 2, "{versions:?}");
        for (version, tag) in versions.iter().zip(["v2", "v1"]) {
            assert!(
                staged_at(&fx, &version.commit, SECRET).starts_with(crate::crypt::MAGIC),
                "{tag} is not sealed in staging"
            );
            let file = read_history_file_sync(&mut fx.engine, &key, &slug, SECRET, &version.commit)
                .unwrap();
            assert_eq!(file.text, Some(fake_text(tag)), "{tag}");
            assert!(!file.binary && !file.too_large, "{tag}");
            assert_eq!(file.bytes_len, fake_text(tag).len(), "{tag}");
        }
    }

    fn seen(epoch_id: Option<&str>, choice: Option<&str>) -> Option<Seen> {
        Some(Seen {
            epoch_id: epoch_id.map(str::to_string),
            choice: choice.map(str::to_string),
        })
    }

    /// The synced `encryption_choice` this Mac publishes, if any.
    fn choice_of(fx: &Fx) -> Option<String> {
        let cfg = Config::load(&fx.engine.home).unwrap();
        settings::local(&cfg)
            .fields
            .get("encryption_choice")
            .and_then(|f| f.value.as_str().map(str::to_string))
    }

    fn joined_of(fx: &Fx) -> Option<config::EpochRef> {
        let cfg = Config::load(&fx.engine.home).unwrap();
        cfg.joined_epoch.values().next().cloned()
    }

    fn top_of(fx: &Fx) -> CloudTop {
        CloudTop {
            base: engine::cloud_folder(fx._provider.path()),
        }
    }

    fn assert_decided<T>(res: Result<T>, what: &str) {
        match res {
            Ok(_) => panic!("{what}: the wipe was not refused"),
            Err(e) => {
                let e = format!("{e:#}");
                assert!(e.contains("already decided"), "{what}: {e}");
            }
        }
    }

    /// The choice is recorded only after a wipe joined its epoch, both
    /// paths compare the epoch and choice the user saw with the cloud
    /// (`seen`), and "Don't encrypt" on a plain cloud wipes nothing.
    #[test]
    fn the_encryption_choice_follows_the_wipe() {
        // A never-wiped cloud: "Don't encrypt" only records the choice, and
        // only while the cloud still is what the dialog showed.
        let (mut fx, _key) = secret_fixture();
        let top = top_of(&fx);
        assert_decided(
            fx.engine
                .set_encryption_choice("plain", seen(None, Some("encrypted"))),
            "plain over another choice than the one seen",
        );
        assert_decided(
            fx.engine
                .set_encryption_choice("plain", seen(Some("0000000000000000"), None)),
            "plain over another epoch than the one seen",
        );
        assert_eq!(choice_of(&fx), None);
        fx.engine
            .set_encryption_choice("plain", seen(None, None))
            .unwrap();
        assert_eq!(choice_of(&fx).as_deref(), Some("plain"));
        assert!(top.epoch_dirs().is_empty(), "recording plain wiped");
        assert!(top.base.join(&fx.slug).join("manifest.json").is_file());
        assert_decided(
            fx.engine.enable_encryption(PASSWORD, seen(None, None)),
            "the choice changed since the dialog opened",
        );
        // An `e-*` candidate (still downloading) appeared: another Mac wipes.
        let inflight = top.base.join("e-0123456789abcdef");
        fs::create_dir_all(&inflight).unwrap();
        fs::write(inflight.join(".epoch.json.icloud"), b"").unwrap();
        assert_decided(
            fx.engine
                .enable_encryption(PASSWORD, seen(None, Some("plain"))),
            "an epoch candidate on a never-wiped cloud",
        );
        assert_decided(
            fx.engine
                .set_encryption_choice("plain", seen(None, Some("plain"))),
            "plain with an epoch candidate on a never-wiped cloud",
        );
        assert!(inflight.is_dir());
        assert_eq!(joined_of(&fx), None);
        assert_eq!(choice_of(&fx).as_deref(), Some("plain"));

        let (mut fx, _key) = secret_fixture();
        let top = top_of(&fx);
        assert!(fx
            .engine
            .enable_encryption("short pw", seen(None, None))
            .is_err());
        assert!(top.epoch_dirs().is_empty(), "a short password wiped");
        // A wipe that fails before joining records nothing.
        let recovery = fx.engine.home.join("recovery");
        let _ = fs::remove_dir_all(&recovery);
        fs::write(&recovery, b"not a directory").unwrap();
        assert!(fx
            .engine
            .enable_encryption(PASSWORD, seen(None, None))
            .is_err());
        fs::remove_file(&recovery).unwrap();
        assert_eq!(joined_of(&fx), None);
        assert_eq!(choice_of(&fx), None);

        // Never-wiped cloud, nothing decided: `epoch_id: null` passes.
        fx.engine
            .enable_encryption(PASSWORD, seen(None, None))
            .unwrap();
        let e1 = joined_of(&fx).expect("the enable joined no epoch");
        assert_eq!(e1.format, 2);
        assert_eq!(choice_of(&fx).as_deref(), Some("encrypted"));
        assert!(fx.engine.set_encryption_choice("plain", None).is_err());
        assert_eq!(choice_of(&fx).as_deref(), Some("encrypted"));

        let other = "0000000000000000";
        assert_decided(
            fx.engine
                .enable_encryption(PASSWORD, seen(Some(other), Some("encrypted"))),
            "another epoch than the one seen",
        );
        assert_decided(
            fx.engine
                .enable_encryption(PASSWORD, seen(Some(&e1.id), None)),
            "another choice than the one seen",
        );
        assert_eq!(joined_of(&fx).map(|j| j.id), Some(e1.id.clone()));

        // An older valid epoch (an offline Mac recreated it) never refuses.
        top.write_epoch_once(&Epoch {
            id: "0000000000000001".into(),
            format: 1,
            created_at: e1.created_at - 3600,
            created_by: "b".repeat(32),
            recipient: None,
            slugs: Vec::new(),
        })
        .unwrap();
        assert!(matches!(
            top.read_epoch("0000000000000001"),
            EpochRead::Present(_)
        ));
        fx.engine
            .enable_encryption(NEW_PASSWORD, seen(Some(&e1.id), Some("encrypted")))
            .unwrap();
        let e2 = joined_of(&fx).unwrap();
        assert_ne!(e2.id, e1.id);
        assert_eq!(e2.format, 2);

        // A plain wipe turns encryption off and records it.
        fx.engine.wipe_cloud_data().unwrap();
        assert_eq!(joined_of(&fx).map(|j| j.format), Some(1));
        assert_eq!(choice_of(&fx).as_deref(), Some("plain"));
    }

    /// Onboarding is pending only for a config this build created, or an
    /// older one that never chose a cloud folder; while it is pending the
    /// installed-agent import publishes nothing (README design rule 11).
    #[test]
    fn onboarding_is_pending_only_for_a_fresh_config() {
        let fresh = TempDir::new().unwrap();
        assert_eq!(
            Config::load(fresh.path()).unwrap().onboarding_done,
            Some(false)
        );
        assert!(onboarding_state_sync(fresh.path()).unwrap().pending);

        let elsewhere = TempDir::new().unwrap();
        for (provider, pending) in [(Some(elsewhere.path()), false), (None, true)] {
            let home = TempDir::new().unwrap();
            let older = serde_json::json!({
                "device_id": "a".repeat(32),
                "device_name": "Mac A Pro",
                "provider_dir": provider,
                "roots": [],
            });
            fs::write(
                home.path().join("config.json"),
                serde_json::to_vec(&older).unwrap(),
            )
            .unwrap();
            assert_eq!(
                onboarding_state_sync(home.path()).unwrap().pending,
                pending,
                "an older config with provider {provider:?}"
            );
        }

        let user = TempDir::new().unwrap();
        fs::create_dir(user.path().join(".claude")).unwrap();
        let home = TempDir::new().unwrap();
        let provider = TempDir::new().unwrap();
        let cfg = Config {
            device_id: "a".repeat(32),
            device_name: "Mac A Pro".into(),
            provider_dir: Some(provider.path().to_path_buf()),
            onboarding_done: Some(false),
            ..Default::default()
        };
        cfg.save(home.path()).unwrap();
        let user_home = crate::portable::canonicalize(user.path()).unwrap();
        let shared: SharedEngine = Arc::new(Mutex::new(
            Engine::new(home.path(), &user_home, cfg).unwrap(),
        ));

        let report = import_installed_agents_sync(home.path(), &shared).unwrap();
        assert!(report.added.is_empty(), "{:?}", report.added);
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        assert!(Config::load(home.path()).unwrap().roots.is_empty());

        finish_onboarding_sync(home.path()).unwrap();
        assert_eq!(
            Config::load(home.path()).unwrap().onboarding_done,
            Some(true)
        );
        assert!(!onboarding_state_sync(home.path()).unwrap().pending);
        let report = import_installed_agents_sync(home.path(), &shared).unwrap();
        assert_eq!(report.added, vec!["home-claude".to_string()]);
    }

    /// The joined epoch's `_keys/` directory of `fx`'s cloud.
    fn keys_dir(fx: &Fx) -> PathBuf {
        let id = joined_of(fx).expect("joined").id;
        top_of(fx).epoch_dir(&id).unwrap().join("_keys")
    }

    fn key_names(fx: &Fx) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(keys_dir(fx))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// A new password wraps the same key as the next seq in `_keys/` and in
    /// the cache; afterwards only it unlocks.
    #[test]
    fn a_changed_password_unlocks_and_the_old_one_does_not() {
        let (mut fx, key) = encrypted_fixture();
        let home = fx.engine.home.clone();
        let a = "a".repeat(32);
        assert!(fx.engine.change_password(PASSWORD, "too short").is_err());
        assert!(
            fx.engine
                .change_password(NEW_PASSWORD, NEW_PASSWORD)
                .is_err(),
            "a wrong old password changed it"
        );
        fx.engine.change_password(PASSWORD, NEW_PASSWORD).unwrap();
        assert_eq!(
            key_names(&fx),
            vec![format!("000001-{a}.json"), format!("000002-{a}.json")]
        );
        let id = joined_of(&fx).unwrap().id;
        assert_eq!(config::load_cached_wrap(&home)[&id].seq, 2);

        fx.engine.lock();
        assert!(unlock_sync(&home, &key, PASSWORD).is_err());
        assert!(key.read().unwrap().is_none(), "the old password unlocked");
        unlock_sync(&home, &key, NEW_PASSWORD).unwrap();
        assert!(key.read().unwrap().is_some());
        let live = read_tracked_file(&home, &key, &fx.slug, SECRET).unwrap();
        assert_eq!(live.text, Some(fake_text("v2")));
    }

    /// With the epoch's `_keys/` gone, the cached wrap still unlocks; a
    /// stubbed wrap newer than the cached one (a password changed on
    /// another Mac) answers "still downloading" instead.
    #[test]
    fn unlock_falls_back_to_the_cached_wrap_when_keys_are_gone() {
        let (fx, key) = encrypted_fixture();
        let home = fx.engine.home.clone();
        fx.engine.lock();
        fs::remove_dir_all(keys_dir(&fx)).unwrap();

        unlock_sync(&home, &key, PASSWORD).unwrap();
        assert!(
            key.read().unwrap().is_some(),
            "the cached wrap did not unlock"
        );

        fx.engine.lock();
        fs::create_dir_all(keys_dir(&fx)).unwrap();
        let stub = format!(".000002-{}.json.icloud", "b".repeat(32));
        fs::write(keys_dir(&fx).join(stub), b"").unwrap();
        let err = unlock_sync(&home, &key, PASSWORD).unwrap_err();
        assert!(err.contains("still downloading"), "{err}");
        assert!(key.read().unwrap().is_none());
    }

    /// On a never-wiped cloud, each device of this build leaves a support
    /// marker in the top folder; only a device without one is outdated.
    #[test]
    fn outdated_devices_on_a_legacy_cloud() {
        let mut fx = fixture();
        let key = IdentityHandle::default();
        let top = Cloud::new_open(engine::cloud_folder(fx._provider.path()));
        let b = "b".repeat(32);
        top.write_device_name(&fx.slug, &b, "Mac B Air").unwrap();
        fx.engine.sync_all().unwrap();

        assert!(joined_of(&fx).is_none(), "the cloud was wiped");
        assert!(top.has_client_marker(&"a".repeat(32)), "no marker of A");
        assert!(!top.has_client_marker(&b));
        let status = encryption_status_sync(&mut fx.engine, &key).unwrap();
        assert_eq!(status.outdated_devices, vec!["Mac B Air".to_string()]);
        assert_eq!(status.notice, None);
    }

    /// The UI reads the waiting change as `pendingChange` (R1).
    #[test]
    fn pending_change_serializes_for_the_ui() {
        let mut fx = fixture();
        let mut status =
            encryption_status_sync(&mut fx.engine, &IdentityHandle::default()).unwrap();
        let json = serde_json::to_value(&status).unwrap();
        assert_eq!(json.get("pendingChange"), Some(&serde_json::Value::Null));
        assert_eq!(json.get("pendingFrom"), Some(&serde_json::Value::Null));
        status.pending_change = Some(PendingChange::Rekey);
        status.pending_from = Some(PendingFrom {
            name: Some("Mac B Air".into()),
            created_at: Some(1_700_000_000),
            claims_this_mac: false,
        });
        let json = serde_json::to_value(&status).unwrap();
        assert_eq!(json["pendingChange"], "rekey");
        assert_eq!(
            json["pendingFrom"],
            serde_json::json!({
                "name": "Mac B Air",
                "created_at": 1_700_000_000,
                "claimsThisMac": false
            })
        );
    }

    /// `settings_merged` stays false while a peer's newest settings file is
    /// only an iCloud stub, and turns true once it is read and merged.
    #[test]
    fn settings_merged_waits_for_stubbed_peer_settings() {
        let home = TempDir::new().unwrap();
        let provider = TempDir::new().unwrap();
        let cfg = Config {
            device_id: "a".repeat(32),
            device_name: "Mac A Pro".into(),
            provider_dir: Some(provider.path().to_path_buf()),
            ..Default::default()
        };
        cfg.save(home.path()).unwrap();
        let peer = Cloud::new_open(engine::cloud_folder(provider.path()));
        let b = "b".repeat(32);
        let snapshot = |gen: u64, mb: u64| {
            let mut s = settings::Snapshot::default();
            s.fields.insert(
                "max_file_mb".into(),
                settings::Field {
                    gen,
                    value: serde_json::json!(mb),
                },
            );
            s.to_bytes()
        };
        peer.publish_settings(&b, 1, &snapshot(1, 7)).unwrap();
        let stub = peer
            .base
            .join("_settings")
            .join(&b)
            .join(".000002.json.icloud");
        fs::write(&stub, b"").unwrap();
        let mut engine = Engine::new(home.path(), home.path(), cfg).unwrap();
        let key = IdentityHandle::default();

        engine.sync_all().unwrap();
        assert!(
            !encryption_status_sync(&mut engine, &key)
                .unwrap()
                .settings_merged
        );

        // iCloud finished the download.
        fs::remove_file(&stub).unwrap();
        peer.publish_settings(&b, 2, &snapshot(2, 9)).unwrap();
        engine.sync_all().unwrap();
        assert_eq!(Config::load(home.path()).unwrap().max_file_mb, Some(9));
        assert!(
            encryption_status_sync(&mut engine, &key)
                .unwrap()
                .settings_merged
        );
    }
}
