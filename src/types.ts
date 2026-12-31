export type TaskStatus =
  | "queued"
  | "checking"
  | "downloading"
  | "paused"
  | "completed"
  | "failed";

export interface BtStats {
  infoHash: string;
  restored: boolean;
  idleSeconds: number;
  reconnects: number;
  joined: number;
  left: number;
  active: number;
  uploadSpeed: number;
  timeouts: [number, number] | null;
}

export interface DownloadTask {
  bt: BtStats | null;
  id: string;
  url: string;
  fileName: string;
  destination: string;
  downloaded: number;
  total: number;
  speed: number;
  etaSeconds: number | null;
  peersConnected: number;
  peersSeen: number;
  status: TaskStatus;
  error?: string;
  error_kind?: string;
  /** Unix milliseconds, assigned by the backend; used for stable ordering. */
  created_at?: number;
  /** camelCase alias emitted by serde(rename_all = "camelCase"). */
  createdAt?: number;
  /** Frontend-only fixed completion timestamp derived from the smoothed ETA. */
  completionAt?: number | null;
}

export type ProgressPayload = DownloadTask;

export interface TargetProbe {
  probeId: string;
  fileName: string;
  exists: boolean;
  suggestedName: string;
  /** Optional HEAD content-length exposed by the backend for pre-check display. */
  totalSize?: number | null;
  size?: number | null;
}

export interface TorrentFile {
  path: string;
  length: number;
}

export interface TorrentMetadata {
  name: string;
  infoHash: string;
  totalSize: number;
  pieceLength: number;
  pieceCount: number;
  trackers: string[];
  files: TorrentFile[];
  sourcePath: string;
}
