import type { DownloadTask, ProgressPayload, TaskStatus } from "./types";

const NO_TOMBSTONES: ReadonlySet<string> = new Set();

/** Stable creation-time order matching the backend, with id as a tiebreaker. */
export function sortTasks(tasks: readonly DownloadTask[]): DownloadTask[] {
  const created = (task: DownloadTask) => task.created_at ?? task.createdAt ?? 0;
  return [...tasks].sort((a, b) => created(a) - created(b) || a.id.localeCompare(b.id));
}

/** Merge a single progress event; tombstoned (deleted) ids never resurrect. */
export function mergeTask(
  current: readonly DownloadTask[],
  payload: ProgressPayload,
  tombstones: ReadonlySet<string> = NO_TOMBSTONES,
): DownloadTask[] {
  if (tombstones.has(payload.id)) return [...current];
  if (current.some((task) => task.id === payload.id)) {
    return current.map((task) => (task.id === payload.id ? payload : task));
  }
  // A small transfer can finish before createDownload returns over IPC.
  return payload.bt
    ? [payload, ...current.filter((task) => task.bt?.infoHash !== payload.bt?.infoHash)]
    : [payload, ...current];
}

/** Merge a batch of progress events in arrival order, keeping untouched rows referentially stable. */
export function mergeProgressBatch(
  current: readonly DownloadTask[],
  payloads: readonly ProgressPayload[],
  tombstones: ReadonlySet<string> = NO_TOMBSTONES,
): DownloadTask[] {
  let result: DownloadTask[] = [...current];
  for (const payload of payloads) {
    if (tombstones.has(payload.id)) continue;
    result = mergeTask(result, payload, tombstones);
  }
  return result;
}

/**
 * Pure progress reducer: filters tombstones, merges events, smooths speed with
 * EWMA + a 4s window, and anchors completionAt to a fixed timestamp.
 * Unchanged tasks keep their object identity so React.memo(TaskRow) can skip them.
 */
export function applyProgressEvents(
  current: readonly DownloadTask[],
  payloads: readonly ProgressPayload[],
  tombstones: ReadonlySet<string>,
  speedStates: ReadonlyMap<string, SpeedState>,
  now: number,
): { tasks: DownloadTask[]; speedStates: Map<string, SpeedState> } {
  const grouped = new Map<string, ProgressPayload[]>();
  for (const payload of payloads) {
    if (tombstones.has(payload.id)) continue;
    const list = grouped.get(payload.id);
    if (list) list.push(payload);
    else grouped.set(payload.id, [payload]);
  }
  if (grouped.size === 0) return { tasks: sortTasks(current), speedStates: new Map(speedStates) };

  let merged: DownloadTask[] = [...current];
  for (const list of grouped.values()) {
    merged = mergeTask(merged, list[list.length - 1], tombstones);
  }

  const nextStates = new Map(speedStates);
  const decorated = merged.map((task) => {
    const list = grouped.get(task.id);
    if (!list) return task;
    if (task.status !== 'downloading') {
      nextStates.delete(task.id);
      const last = list[list.length - 1];
      return { ...task, speed: 0, etaSeconds: null, completionAt: null, downloaded: last.downloaded };
    }
    let state: SpeedState | undefined = nextStates.get(task.id);
    const step = list.length > 1 ? Math.max(1, Math.round(250 / list.length)) : 0;
    list.forEach((payload, index) => {
      const at = now - (list.length - 1 - index) * step;
      state = updateSpeedState(state, payload.downloaded, at, payload.speed, {
        remaining: Math.max(0, payload.total - payload.downloaded),
      });
    });
    nextStates.set(task.id, state ?? createSpeedState(task.downloaded, now));
    const final = state!;
    return {
      ...task,
      speed: Math.round(final.ewma),
      etaSeconds: final.etaSeconds,
      completionAt: final.completionAt,
    };
  });
  return { tasks: sortTasks(decorated), speedStates: nextStates };
}

export function formatBytes(value: number): string {
  if (!value) return "0 B";
  const units = ["B", "KB", "MB", "GB", "TB"];
  const index = Math.min(Math.floor(Math.log(value) / Math.log(1024)), units.length - 1);
  return `${(value / 1024 ** index).toFixed(index > 1 ? 1 : 0)} ${units[index]}`;
}

export function statusText(status: TaskStatus): string {
  return {
    queued: "等待中",
    checking: "正在校验",
    downloading: "下载中",
    paused: "已暂停",
    completed: "已完成",
    failed: "下载失败",
  }[status];
}

export function formatEta(seconds: number): string {
  if (seconds < 60) return `${Math.max(1, Math.round(seconds))} 秒`;
  if (seconds < 3600) return `${Math.ceil(seconds / 60)} 分钟`;
  if (seconds < 86400) {
    const hours = Math.floor(seconds / 3600);
    const minutes = Math.ceil((seconds % 3600) / 60);
    return `${hours} 小时${minutes ? ` ${minutes} 分钟` : ""}`;
  }
  return `${Math.floor(seconds / 86400)} 天 ${Math.ceil((seconds % 86400) / 3600)} 小时`;
}

/** Format a fixed completion timestamp so repeated renders never drift. */
export function completionTime(fixedAt: number): string {
  return new Date(fixedAt).toLocaleTimeString("zh-CN", {
    hour: "2-digit",
    minute: "2-digit",
  });
}

/** Exponentially weighted moving average of instantaneous speed (bytes/s). */
export function smoothSpeed(previous: number | null, instant: number, alpha = 0.3): number {
  const value = Number.isFinite(instant) && instant > 0 ? instant : 0;
  if (previous == null || !Number.isFinite(previous)) return value;
  return alpha * value + (1 - alpha) * previous;
}

export interface SpeedSample {
  at: number;
  delta: number;
}

export interface SpeedState {
  ewma: number;
  lastAt: number;
  lastDownloaded: number;
  samples: SpeedSample[];
  etaSeconds: number | null;
  completionAt: number | null;
  computedAt: number;
}

export interface SpeedOptions {
  alpha?: number;
  windowMs?: number;
  minWindowMs?: number;
  remaining?: number;
}

export function createSpeedState(downloaded = 0, at = 0): SpeedState {
  return {
    ewma: 0,
    lastAt: at,
    lastDownloaded: downloaded,
    samples: [],
    etaSeconds: null,
    completionAt: null,
    computedAt: 0,
  };
}

/** Average bytes/s over the recent 3–5s window, ignoring stale samples. */
export function speedFromWindow(state: SpeedState, at: number, windowMs = 4000): number {
  const fresh = state.samples.filter(sample => at - sample.at <= windowMs);
  if (fresh.length < 2) return 0;
  const interval = (fresh[1].at - fresh[0].at) / 1000;
  const span = Math.max(0.001, (at - fresh[0].at) / 1000 + interval);
  const bytes = fresh.reduce((sum, sample) => sum + sample.delta, 0);
  return bytes / span;
}

export function etaFromSpeed(remaining: number, speed: number): number | null {
  if (!(remaining > 0) || !(speed > 0.5)) return null;
  return remaining / speed;
}

/**
 * Feed one progress sample into the EWMA + sliding-window tracker.
 * The completion timestamp is only recomputed when the ETA shifts by more
 * than a few seconds, so the displayed time does not jitter on every event.
 */
export function updateSpeedState(
  state: SpeedState | undefined,
  downloaded: number,
  at: number,
  reportedSpeed = 0,
  options: SpeedOptions = {},
): SpeedState {
  const alpha = options.alpha ?? 0.3;
  const windowMs = options.windowMs ?? 4000;
  const minWindowMs = options.minWindowMs ?? 2500;
  const current = state ?? createSpeedState(downloaded, at);
  const hasSample = state !== undefined;
  const elapsedMs = hasSample ? Math.max(0, at - current.lastAt) : 0;
  const delta = hasSample ? Math.max(0, downloaded - current.lastDownloaded) : 0;
  const instant = hasSample && elapsedMs > 0 ? delta / (elapsedMs / 1000) : reportedSpeed;
  const ewma = hasSample ? smoothSpeed(current.ewma, instant, alpha) : instant;
  const samples = elapsedMs > 0
    ? [...current.samples, { at, delta }].filter(sample => at - sample.at <= windowMs)
    : current.samples;
  const next: SpeedState = {
    ewma,
    lastAt: at,
    lastDownloaded: downloaded,
    samples,
    etaSeconds: current.etaSeconds,
    completionAt: current.completionAt,
    computedAt: current.computedAt,
  };

  const spanMs = samples.length >= 2 ? samples[samples.length - 1].at - samples[0].at : 0;
  const windowSpeed = spanMs >= minWindowMs ? speedFromWindow(next, at, windowMs) : 0;
  const etaSpeed = windowSpeed > 0.5 ? windowSpeed : ewma;
  const remaining = Math.max(0, options.remaining ?? 0);
  const rawEta = etaFromSpeed(remaining, etaSpeed);
  if (rawEta == null) {
    next.etaSeconds = null;
    next.completionAt = null;
    return next;
  }
  const drift = next.etaSeconds == null || next.completionAt == null
    ? Infinity
    : Math.abs(rawEta - next.etaSeconds);
  if (drift > 3 || at - next.computedAt > 5000) {
    next.completionAt = at + rawEta * 1000;
    next.computedAt = at;
  }
  next.etaSeconds = next.completionAt == null
    ? rawEta
    : Math.max(0, (next.completionAt - at) / 1000);
  return next;
}
