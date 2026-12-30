import { Channel, invoke } from "@tauri-apps/api/core";

export type ScannerEngineKind = "ntfs_mft" | "parallel_walker";
export type ScanModePreference = "auto" | "turbo_mft" | "walker";
export type SortColumn = "allocated" | "logical" | "name" | "files" | "modified";

export interface DriveInfo {
  root: string;
  label: string;
  fs_name: string;
  drive_type: string;
  total_bytes: number;
  free_bytes: number;
  used_bytes: number;
  is_ntfs: boolean;
  is_ssd: boolean | null;
}

export interface SystemOverview {
  is_elevated: boolean;
  drives: DriveInfo[];
}

export interface SnapshotSummary {
  snapshot_id: number;
  root_path: string;
  engine: ScannerEngineKind;
  total_nodes: number;
  total_files: number;
  total_dirs: number;
  logical_bytes: number;
  allocated_bytes: number;
  scan_duration_ms: number;
  error_count: number;
  /** Why the fast NTFS scan was tried but not used. */
  fallback_reason: string | null;
}

export interface ScanErrorPayload {
  code: string;
  message?: unknown;
}

export function formatScanError(err: ScanErrorPayload): string {
  if (err.message === undefined || err.message === null) return err.code;
  if (typeof err.message === "string") return `${err.code}: ${err.message}`;
  return `${err.code}: ${JSON.stringify(err.message)}`;
}

/** Rejected Tauri commands carry a serialized ScanError object, not an Error. */
export function describeError(err: unknown): string {
  if (typeof err === "object" && err !== null && "code" in err) {
    return formatScanError(err as ScanErrorPayload);
  }
  return String(err);
}

export type ScanProgressEvent =
  | { kind: "started"; generation: number; root_path: string }
  | {
      kind: "progress";
      generation: number;
      files_scanned: number;
      dirs_scanned: number;
      logical_bytes: number;
      allocated_bytes: number;
      error_count: number;
      elapsed_ms: number;
    }
  | { kind: "done"; summary: SnapshotSummary }
  | { kind: "cancelled"; generation: number }
  | { kind: "failed"; generation: number; error: ScanErrorPayload };

/** Mirrors `NODE_FLAG_ACCESS_DENIED` in src-tauri/src/arena/mod.rs. */
export const NODE_FLAG_ACCESS_DENIED = 1 << 5;

export interface NodeRowDto {
  node_id: number;
  parent_id: number;
  name: string;
  is_dir: boolean;
  has_children: boolean;
  logical_bytes: number;
  allocated_bytes: number;
  percent_of_parent: number;
  file_count: number;
  dir_count: number;
  mtime: number;
  flags: number;
  extension: string;
}

export async function getSystemOverview(): Promise<SystemOverview> {
  return invoke<SystemOverview>("get_system_overview");
}

export async function relaunchAsAdmin(): Promise<void> {
  return invoke<void>("relaunch_as_admin");
}

export async function startScan(
  path: string,
  mode: ScanModePreference,
  onEvent: (ev: ScanProgressEvent) => void,
): Promise<number> {
  const channel = new Channel<ScanProgressEvent>();
  channel.onmessage = onEvent;
  return invoke<number>("start_scan", { path, mode, onEvent: channel });
}

export async function cancelScan(): Promise<void> {
  return invoke<void>("cancel_scan");
}

export interface ChildrenPage {
  total: number;
  rows: NodeRowDto[];
}

export async function getChildren(
  snapshotId: number,
  parentId: number,
  sortBy: SortColumn,
  descending: boolean,
  offset: number,
  limit: number,
): Promise<ChildrenPage> {
  return invoke<ChildrenPage>("get_children", {
    snapshotId,
    parentId,
    sortBy,
    descending,
    offset,
    limit,
  });
}

export interface PathStep {
  node_id: number;
  parent_id: number;
  index: number;
}

/** Steps from the root down to the node, with positions for the given sort order. */
export async function locateNode(
  snapshotId: number,
  nodeId: number,
  sortBy: SortColumn,
  descending: boolean,
): Promise<PathStep[]> {
  return invoke<PathStep[]>("locate_node", { snapshotId, nodeId, sortBy, descending });
}

/** A row shown outside the tree, with the folder it is in. */
export interface LocatedRow extends NodeRowDto {
  folder: string;
}

export interface SearchResult {
  total: number;
  elapsed_us: number;
  hits: LocatedRow[];
}

export async function searchNames(
  snapshotId: number,
  text: string,
  limit: number,
): Promise<SearchResult> {
  return invoke<SearchResult>("search_names", { snapshotId, text, limit });
}

/** Square RGBA pixels, or an empty buffer when Windows has no icon. */
export async function getFileIcon(extension: string, isDir: boolean): Promise<ArrayBuffer> {
  return invoke<ArrayBuffer>("get_file_icon", { extension, isDir });
}

export interface NodeInfo {
  node_id: number;
  name: string;
  path: string;
  is_dir: boolean;
  logical_bytes: number;
  allocated_bytes: number;
  /** From the scan root down to and including this node. */
  ancestors: { node_id: number; name: string }[];
}

export async function getNodeInfo(snapshotId: number, nodeId: number): Promise<NodeInfo> {
  return invoke<NodeInfo>("get_node_info", { snapshotId, nodeId });
}

/** Binary boxes; decode with decodeTreemap. */
export async function getTreemap(
  snapshotId: number,
  nodeId: number,
  width: number,
  height: number,
): Promise<ArrayBuffer> {
  return invoke<ArrayBuffer>("get_treemap", { snapshotId, nodeId, width, height });
}

export interface ExtensionStat {
  ext_id: number;
  extension: string;
  file_count: number;
  logical_bytes: number;
  allocated_bytes: number;
}

export interface DevCache extends LocatedRow {
  kind: string;
}

export interface Insights {
  top_files: LocatedRow[];
  /** Largest first; may be shorter than extension_total. */
  extensions: ExtensionStat[];
  extension_total: number;
  dev_caches: DevCache[];
}

/** The item to act on, wherever it was clicked. */
export interface ItemRef {
  id: number;
  name: string;
  isDir: boolean;
}

export async function showInExplorer(snapshotId: number, nodeId: number): Promise<void> {
  return invoke<void>("show_in_explorer", { snapshotId, nodeId });
}

export async function openTerminal(snapshotId: number, nodeId: number): Promise<void> {
  return invoke<void>("open_terminal", { snapshotId, nodeId });
}

export async function showProperties(snapshotId: number, nodeId: number): Promise<void> {
  return invoke<void>("show_properties", { snapshotId, nodeId });
}

export interface DeleteCheck {
  node_id: number;
  path: string;
  is_dir: boolean;
  allocated_bytes: number;
  file_count: number;
  /** Set when the item must not be deleted. */
  blocked: string | null;
  in_onedrive: boolean;
}

/** One entry per outermost item, largest first. */
export async function checkDelete(snapshotId: number, nodeIds: number[]): Promise<DeleteCheck[]> {
  return invoke<DeleteCheck[]>("check_delete", { snapshotId, nodeIds });
}

export interface DeleteResult {
  deleted: number;
  /** How many of the deleted items are not in the Recycle Bin but gone for good. */
  erased: number;
  kept: number;
  message: string | null;
  summary: SnapshotSummary;
}

export async function recycleNodes(snapshotId: number, nodeIds: number[]): Promise<DeleteResult> {
  return invoke<DeleteResult>("recycle_nodes", { snapshotId, nodeIds });
}

export interface UnreadableFolders {
  total: number;
  rows: LocatedRow[];
}

export async function getUnreadable(snapshotId: number): Promise<UnreadableFolders> {
  return invoke<UnreadableFolders>("get_unreadable", { snapshotId });
}

export interface ChangeStatus {
  tracking: boolean;
  /** Folders that changed on disk since the scan or the last update. */
  pending: number;
  /** Too much changed to keep track; only a new scan is exact. */
  overflowed: boolean;
}

export async function getChangeStatus(snapshotId: number): Promise<ChangeStatus> {
  return invoke<ChangeStatus>("get_change_status", { snapshotId });
}

/** Resolves to null when nothing was different. */
export async function applyChanges(snapshotId: number): Promise<SnapshotSummary | null> {
  return invoke<SnapshotSummary | null>("apply_changes", { snapshotId });
}

export interface SavedScan {
  saved_at: number;
  root_path: string;
  engine: ScannerEngineKind;
  allocated_bytes: number;
  file_count: number;
  folder_count: number;
  error_count: number;
}

export interface FolderChange {
  kind: "added" | "removed" | "changed";
  path: string;
  node_id: number | null;
  before_bytes: number;
  after_bytes: number;
  delta_bytes: number;
}

export interface Comparison {
  before: SavedScan;
  after_bytes: number;
  delta_bytes: number;
  total_changes: number;
  changes: FolderChange[];
}

export async function saveScan(snapshotId: number): Promise<SavedScan> {
  return invoke<SavedScan>("save_scan", { snapshotId });
}

export async function listSavedScans(snapshotId: number): Promise<SavedScan[]> {
  return invoke<SavedScan[]>("list_saved_scans", { snapshotId });
}

export async function deleteSavedScan(savedAt: number): Promise<void> {
  return invoke<void>("delete_saved_scan", { savedAt });
}

export async function compareSavedScan(snapshotId: number, savedAt: number): Promise<Comparison> {
  return invoke<Comparison>("compare_saved_scan", { snapshotId, savedAt });
}

export async function getInsights(snapshotId: number): Promise<Insights> {
  return invoke<Insights>("get_insights", { snapshotId });
}
