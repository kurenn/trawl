/* ============================================================================
   Trawl — shared type contract.
   This file is the integration contract between the store, the views, and the
   two API adapters (real Tauri + browser sim). Treat it as frozen: implement
   against it, don't change signatures without coordinating.
   ============================================================================ */

/* ---------------------------------------------------------------------------
   Domain model
   --------------------------------------------------------------------------- */

/** Source addressing modes. "by link" == folder_id (primary). shared_with_me
 *  is a cheap bonus. ("path" from the spec is intentionally out of scope.) */
export type SourceKind = "folder_id" | "shared_with_me";

/** Which cloud the source lives on. gdrive → rclone; pcloud → anonymous
 *  public-link API. */
export type SourceProvider = "gdrive" | "pcloud";

export type MappingStatus =
  | "succeeded"
  | "failed"
  | "running"
  | "cancelled"
  | "idle";

/** A saved Drive-folder -> local-folder mapping. Persisted by the Rust store
 *  (mappings.json). Mirrors PRODUCT_SPEC SyncMapping, trimmed for desktop. */
export interface Mapping {
  id: string;
  source_provider: SourceProvider;
  source_kind: SourceKind;
  /** Drive folder ID (gdrive) OR pCloud public-link code (pcloud). */
  source_id: string | null;
  /** pCloud API host (api/eapi). null for gdrive. */
  source_host: string | null;
  /** Subpath within the source root that was selected in the tree (""=root). */
  source_subpath: string;
  /** Human label (folder name). */
  source_name: string;
  /** rclone fs label shown in mono on the card, e.g. "gdrive,root_folder_id=ABC:". */
  src_label: string;
  /** Legacy: destination relative to the library root. */
  dest_subpath: string;
  /** Absolute destination folder for this mapping (authoritative when set). */
  dest_path: string;
  acknowledge_abuse: boolean;
  enabled: boolean;
  /** Participates in the background auto-sync scheduler when true. */
  auto_sync: boolean;
  /** Pass `skip_shortcuts=true` to the Drive backend: rclone ignores Google
   *  Drive shortcuts, breaking shortcut-induced folder loops. Gdrive-only. */
  skip_shortcuts: boolean;
  /** Run rclone with `--update` + `--backup-dir` so a file edited locally is
   *  never silently overwritten by the source copy. Off = strict replica. */
  protect_local_edits: boolean;
  /** Last-run summary (the dashboard card reads these). */
  last_status: MappingStatus;
  last_at: string | null; // ISO timestamp, or null = never
  last_files: number | null;
  last_bytes: number | null;
  last_error: string | null;
}

/* ---------------------------------------------------------------------------
   Connection (Google Drive via rclone remote)
   --------------------------------------------------------------------------- */

export type ConnectionPhase =
  | "checking" // initial detection in flight
  | "disconnected" // no usable drive remote -> show Connect gate
  | "connecting" // OAuth flow running
  | "connected" // a drive remote exists
  | "error";

export interface ConnectionState {
  phase: ConnectionPhase;
  /** Remote name in use (default "gdrive"). */
  remote: string;
  /** Friendly error if phase==="error"; on "disconnected", why the user must sign in again. */
  error: string | null;
}

/* ---------------------------------------------------------------------------
   Settings (persisted; powers the background auto-sync scheduler)
   --------------------------------------------------------------------------- */

export interface Settings {
  /** Master switch for the background scheduler. */
  auto_sync_enabled: boolean;
  /** Cadence in minutes for auto-sync. */
  auto_sync_interval_minutes: number;
  /** Hide-to-tray on window close instead of quitting. */
  minimize_to_tray: boolean;
}

/* ---------------------------------------------------------------------------
   Folder listings (lazy tree). Both Drive and local use the same node shape.
   --------------------------------------------------------------------------- */

export interface FolderNode {
  /** Stable id for the row. Drive: subpath under source root. Local: subpath
   *  under library root. "" is never a node (root is rendered separately). */
  path: string;
  /** Leaf display name. */
  name: string;
  /** Whether it has subfolders (drives the chevron). May be a best-effort
   *  guess; the real list happens on expand. */
  hasChildren: boolean;
}

/** Disk use for Settings (== Rust `StorageUsage`). */
export interface StorageUsage {
  /** Bytes inside every folder's destination. */
  foldersBytes: number;
  /** Size and free space of the disk holding the library root. */
  diskTotal: number;
  diskFree: number;
}

/** One entry in a mapping's destination folder (== Rust `DirEntry`). */
export interface DirEntry {
  /** Relative to the mapping's destination ("a/b.stl"). */
  path: string;
  name: string;
  isDir: boolean;
  /** Bytes; 0 for folders. */
  size: number;
  /** Unix seconds, or null if unknown. */
  modified: number | null;
}

export interface ListSourceArgs {
  provider: SourceProvider;
  kind: SourceKind;
  /** Drive folder ID (gdrive) or pCloud public-link code (pcloud). */
  sourceId: string | null;
  /** pCloud API host (api/eapi). null for gdrive. */
  host: string | null;
  /** Subpath under the source root to list ("" = root's direct children). */
  subpath: string;
}

/* ---------------------------------------------------------------------------
   Runs (live sync progress, streamed from rclone)
   --------------------------------------------------------------------------- */

export type RunLogKind = "info" | "success" | "error" | "notice" | "meta";

export interface RunLogLine {
  text: string;
  kind: RunLogKind;
}

/** Progress event payload streamed from the backend (Tauri event "run://update")
 *  or emitted by the sim. One snapshot of an in-flight (or finished) run. */
export interface RunProgress {
  runId: number;
  mappingId: string;
  name: string;
  src: string; // mono "src" line
  dest: string; // mono "dst ->" line (absolute)
  status: MappingStatus; // running | succeeded | failed | cancelled
  bytesDone: number;
  bytesTotal: number;
  filesDone: number;
  filesTotal: number;
  speed: number; // bytes/sec
  etaSec: number;
  log: RunLogLine[]; // full log; view shows the last ~13 lines
  /** Why the run failed, as a self-contained sentence (null unless failed).
   *  The authoritative source for a mapping's `last_error` — the dashboard
   *  shows it without the log beside it, so it never points at "errors above". */
  error: string | null;
}

/* ---------------------------------------------------------------------------
   The backend API. Implemented by:
     - src/tauri/tauriApi.ts  (real: invoke + events)
     - src/sim/simApi.ts      (browser: prototype catalog + animated run)
   The store talks only to this interface (see src/api.ts for selection).
   --------------------------------------------------------------------------- */

/** A newer version available via the in-app updater (Tauri updater plugin). */
export interface UpdateInfo {
  version: string; // the available version, e.g. "0.2.0"
  notes: string | null; // release notes body, if any
}

/** Sidebar update affordance state. */
export type UpdatePhase =
  | "idle" // not checked yet
  | "checking" // querying the release endpoint
  | "available" // a newer version is ready to install
  | "downloading" // installing + about to relaunch
  | "current" // running the latest version
  | "error"; // check/install failed

export interface UpdateState {
  phase: UpdatePhase;
  version: string | null; // available version when phase === "available"
  error: string | null;
}

export interface Api {
  /** True when running under the real Tauri runtime (vs browser sim). */
  readonly isReal: boolean;

  // --- connection ---
  detectConnection(): Promise<ConnectionState>;
  /** Run rclone's OAuth flow; resolves when a usable remote exists. */
  connectDrive(): Promise<ConnectionState>;

  // --- library root ---
  getLibraryRoot(): Promise<string>;
  /** Native folder picker to relocate the library root. Returns the new root,
   *  or null if cancelled. */
  pickLibraryRoot(): Promise<string | null>;

  // --- folder listings (lazy) ---
  listSourceFolders(args: ListSourceArgs): Promise<FolderNode[]>;
  /** Resolve the display name of a pasted source root (best-effort). */
  resolveSourceName(
    provider: SourceProvider,
    kind: SourceKind,
    sourceId: string | null,
    host: string | null,
  ): Promise<string>;
  /** List real local subfolders under <libraryRoot>/<subpath>. */
  listLocalFolders(subpath: string): Promise<FolderNode[]>;
  /** Create <libraryRoot>/<subpath>; returns ok or a friendly error. */
  createLocalFolder(subpath: string): Promise<{ ok: boolean; error?: string }>;
  /** Does <libraryRoot>/<subpath> already exist on disk? */
  localPathExists(subpath: string): Promise<boolean>;
  /** Open a mapping's destination folder — or, with `subpath`, a file or
   *  folder inside it — with the OS default app. Rejects with a user-facing
   *  message if the folder is missing or unmounted. */
  openMappingFolder(id: string, subpath?: string): Promise<void>;
  /** List files and folders at `subpath` inside a mapping's destination,
   *  folders first. Empty if nothing has been copied yet. */
  listMappingDir(id: string, subpath: string): Promise<DirEntry[]>;
  /** Space used by all folders and the library disk's size/free space. Slow
   *  on a big share (walks every folder). */
  storageUsage(): Promise<StorageUsage>;
  /** Start Trawl when the user logs in. */
  getOpenAtLogin(): Promise<boolean>;
  setOpenAtLogin(on: boolean): Promise<void>;

  // --- mappings persistence ---
  loadMappings(): Promise<Mapping[]>;
  /** Persist a batch of new mappings (dedup on dest_subpath handled by store/back). */
  saveMappings(mappings: NewMapping[]): Promise<Mapping[]>;
  deleteMapping(id: string): Promise<void>;
  /** Toggle a mapping's auto-sync flag; returns the full updated list. */
  setMappingAutoSync(id: string, auto: boolean): Promise<Mapping[]>;
  /** Toggle a mapping's skip-shortcuts flag; returns the full updated list. */
  setMappingSkipShortcuts(id: string, skip: boolean): Promise<Mapping[]>;
  setMappingProtectLocalEdits(
    id: string,
    protect: boolean,
  ): Promise<Mapping[]>;

  // --- updates ---
  /** Check the release endpoint for a newer version. Resolves to update info
   *  if one is available, or null if the app is already current. */
  checkForUpdate(): Promise<UpdateInfo | null>;
  /** Download + install the pending update, then relaunch into it. Only valid
   *  after checkForUpdate() returned a non-null result. */
  installUpdate(): Promise<void>;

  // --- settings ---
  getSettings(): Promise<Settings>;
  setSettings(settings: Settings): Promise<Settings>;
  /** Fired when the backend changes shared state (tray toggle, auto-sync,
   *  sync-all). The UI should reload mappings/settings. Returns unsubscribe. */
  onStateChanged(cb: () => void): Promise<() => void>;

  // --- runs ---
  /** Start a sync. The backend assigns and returns the run id, and emits
   *  "run://update" RunProgress events carrying that runId + the mappingId.
   *  Rejects if the mapping is already syncing. */
  startSync(mappingId: string): Promise<number>;
  cancelSync(runId: number): Promise<void>;
  /** Subscribe to streamed run updates. Returns an unsubscribe fn. */
  onRunUpdate(cb: (p: RunProgress) => void): Promise<() => void>;
}

/** Shape sent to saveMappings (pre-persistence; id/last_* assigned by backend). */
export interface NewMapping {
  source_provider: SourceProvider;
  source_kind: SourceKind;
  source_id: string | null;
  source_host: string | null;
  source_subpath: string;
  source_name: string;
  src_label: string;
  dest_subpath: string;
  /** Absolute destination folder for this mapping. */
  dest_path: string;
  acknowledge_abuse: boolean;
  skip_shortcuts: boolean;
  protect_local_edits: boolean;
}

/* ---------------------------------------------------------------------------
   View-models the store hands to the views (keeps views ~pure markup).
   --------------------------------------------------------------------------- */

export type View = "home" | "preview" | "folder" | "copying" | "settings";
export type Tone = "ok" | "busy" | "problem" | "paused" | "waiting";

export interface Problem {
  title: string;
  body: string;
  fixLabel: string;
  fix: () => void;
}

export interface FolderRow extends Mapping {
  tone: Tone;
  statusLine: string;
  running: boolean;
  barWidth: string;
  action: { label: string; run: () => void } | null;
  problem: Problem | null;
  destDisplay: string;
  fromLabel: string;
  whatLabel: string;
  open: () => void;
  openRun: () => void;
  openFolder: () => void;
  openFolderError: string;
  /** List `subpath` inside this folder's destination. */
  listDir: (subpath: string) => Promise<DirEntry[]>;
  /** Open a file or subfolder with the OS default app. */
  openItem: (subpath: string) => void;
  checkNow: () => void;
  toggleAuto: () => void;
  toggleProtectLocalEdits: () => void;
  pendingStop: boolean;
  askStop: () => void;
  confirmStop: () => void;
  cancelStop: () => void;
}

export interface PreviewModel {
  phase: "signin" | "loading" | "ready" | "error";
  link: string;
  error: string;
  providerLabel: string;
  sourceName: string;
  name: string;
  renamed: boolean;
  setName: (draft: string) => void;
  resetName: () => void;
  destPrefix: string;
  exists: boolean;
  changeLocation: () => void;
  subfolders: FolderNode[];
  choice: string;
  choose: (path: string) => void;
  keepUpToDate: boolean;
  toggleKeepUpToDate: () => void;
  keepEdits: boolean;
  toggleKeepEdits: () => void;
  starting: boolean;
  start: () => void;
  retry: () => void;
  cancel: () => void;
}

export interface RunView {
  name: string;
  status: MappingStatus;
  isRunning: boolean;
  starting: boolean; // no run id yet — Stop unavailable
  pct: number;
  checking: boolean; // running, but nothing found to copy yet: pct would be a fake 0
  barWidth: string;
  timeLeft: string;
  stats: string;
  log: RunLogLine[];
  problem: Problem | null;
  stop: () => void;
  retry: () => void;
  back: () => void;
  openFolder: () => void;
  openFolderError: string;
}

export interface UseTrawl {
  view: View;
  goHome(): void;
  goSettings(): void;
  connection: ConnectionState;
  connect(): void;
  update: UpdateState;
  checkForUpdate(): void;
  installUpdate(): void;
  libraryRoot: string;
  changeLibraryRoot(): void;
  settings: Settings;
  autoIntervalMinutes: number;
  setAutoIntervalMinutes(m: number): void;
  setMinimizeToTray(on: boolean): void;
  storageUsage(): Promise<StorageUsage>;
  getOpenAtLogin(): Promise<boolean>;
  setOpenAtLogin(on: boolean): Promise<void>;
  isEmpty: boolean;
  headline: string;
  subline: string;
  folders: FolderRow[];
  checkAll(): void;
  pasteLink(text: string): void;
  pasteError: string;
  preview: PreviewModel | null; // non-null iff view === "preview"
  folder: FolderRow | null; // the folders[] entry for folderId (view "folder")
  run: RunView | null; // non-null whenever view === "copying"
}
