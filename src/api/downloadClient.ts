import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import type {
  DownloadTask,
  ProgressPayload,
  TargetProbe,
  TorrentMetadata,
} from "../types";

export const inTauri = "__TAURI_INTERNALS__" in window;

/**
 * Tauri commands reject with a plain string from Rust's `Err(String)`, but a
 * plugin or transport failure can surface an Error or a structured object.
 * Normalize once here so every call site shows a readable message.
 */
export function toErrorMessage(error: unknown): string {
  if (typeof error === "string") return error;
  if (error instanceof Error) return error.message || error.name;
  if (error && typeof error === "object" && "message" in error) {
    const message = (error as { message?: unknown }).message;
    if (typeof message === "string") return message;
  }
  return String(error);
}

export interface DownloadClient {
  listTasks(): Promise<DownloadTask[]>;
  configure(max: number, kib: number): Promise<void>;
  prioritize(id: string): Promise<void>;
  openTarget(id: string, folder: boolean): Promise<void>;
  openLogFile(): Promise<void>;
  createDownload(args: {
    probeId: string;
    connections: number;
    fileNameOverride: string | null;
  }): Promise<DownloadTask>;
  probeTarget(url: string, destination: string | null): Promise<TargetProbe>;
  createTorrentDownload(args: {
    path: string;
    destination: string;
    /** Indices into `parseTorrent().files`; null or omitted = every file. */
    onlyFiles?: number[] | null;
  }): Promise<DownloadTask>;
  createMagnetDownload(args: {
    magnet: string;
    destination: string;
  }): Promise<DownloadTask>;
  parseTorrent(path: string): Promise<TorrentMetadata>;
  pause(id: string): Promise<void>;
  resume(id: string): Promise<void>;
  remove(id: string): Promise<void>;
  getUploadLimit(): Promise<number>;
  setUploadLimit(kib: number): Promise<void>;
  getShutdownWhenDone(): Promise<boolean>;
  setShutdownWhenDone(enabled: boolean): Promise<void>;
  onProgress(handler: (payload: ProgressPayload) => void): Promise<UnlistenFn>;
  onShutdownScheduled(handler: (seconds: number) => void): Promise<UnlistenFn>;
  onShutdownError(handler: (message: string) => void): Promise<UnlistenFn>;
  onFirewallWarning(handler: (message: string) => void): Promise<UnlistenFn>;
  onLaunchArgs(handler: (args: string[]) => void): Promise<UnlistenFn>;
}

export const downloadClient: DownloadClient = {
  listTasks: () => invoke<DownloadTask[]>("list_tasks"),
  configure: (max, kib) => invoke("configure_downloads", { max, kib }),
  prioritize: id => invoke("prioritize_download", { id }),
  openTarget: (id, folder) => invoke("open_task_target", { id, folder }),
  openLogFile: () => invoke("open_log_file"),
  createDownload: (args) => invoke<DownloadTask>("create_download", args),
  probeTarget: (url, destination) =>
    invoke<TargetProbe>("probe_target", { url, destination }),
  createTorrentDownload: (args) =>
    invoke<DownloadTask>("create_torrent_download", args),
  createMagnetDownload: (args) =>
    invoke<DownloadTask>("create_magnet_download", args),
  parseTorrent: (path) => invoke<TorrentMetadata>("parse_torrent", { path }),
  pause: (id) => invoke("pause_download", { id }),
  resume: (id) => invoke("resume_download", { id }),
  remove: (id) => invoke("delete_download", { id }),
  getUploadLimit: () => invoke<number>("get_bt_upload_limit"),
  setUploadLimit: (kib) => invoke("set_bt_upload_limit", { kib }),
  getShutdownWhenDone: () => invoke<boolean>("get_shutdown_when_done"),
  setShutdownWhenDone: (enabled) =>
    invoke("set_shutdown_when_done", { enabled }),
  onProgress: (handler) =>
    listen<ProgressPayload>("download-progress", ({ payload }) =>
      handler(payload),
    ),
  onShutdownScheduled: (handler) =>
    listen<number>("shutdown-scheduled", ({ payload }) => handler(payload)),
  onShutdownError: (handler) =>
    listen<string>("shutdown-error", ({ payload }) => handler(payload)),
  onFirewallWarning: (handler) =>
    listen<string>("firewall-warning", ({ payload }) => handler(payload)),
  onLaunchArgs: (handler) =>
    listen<string[]>("launch-args", ({ payload }) => handler(payload)),
};
