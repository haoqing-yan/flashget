import type { DownloadTask, TaskStatus } from './types';

export type TaskFilter = 'all' | TaskStatus;
export type Control = 'pause' | 'resume';
export type DownloadStats = Record<TaskStatus, number> & {speed: number; upload: number};

export function summarize(tasks: DownloadTask[]): DownloadStats {
  const stats = { downloading: 0, queued: 0, checking: 0, paused: 0, failed: 0, completed: 0, speed: 0, upload: 0 };
  for (const task of tasks) {
    stats[task.status]++;
    if (task.status === 'downloading') stats.speed += task.speed;
    stats.upload += task.bt?.uploadSpeed ?? 0;
  }
  return stats;
}

export function filterTasks(tasks: DownloadTask[], filter: TaskFilter, query: string, ready = true) {
  if (!ready) return [];
  const key = query.trim().toLowerCase();
  return tasks.filter(t => (filter === 'all' || t.status === filter) && (!key ||
    [t.fileName, t.url, t.destination, t.bt?.infoHash].some(s => s?.toLowerCase().includes(key))));
}

export function canControl(task: DownloadTask, action: Control) {
  return action === 'pause' ? task.status === 'downloading' || task.status === 'queued'
    : task.status === 'paused' || task.status === 'failed';
}

export async function runBatch(tasks: DownloadTask[], action: Control, control: (id: string, action: Control) => Promise<void>) {
  const result = { succeeded: 0, failed: 0 };
  // Pause queued work first, so a freed slot won't start a task we intend to pause.
  const targets = tasks.filter(t => canControl(t, action));
  if (action === 'pause') targets.sort((a,b) => Number(b.status === 'queued') - Number(a.status === 'queued'));
  for (const task of targets) {
    try { await control(task.id, action); result.succeeded++; }
    catch { result.failed++; }
  }
  return result;
}

export function sourceLink(task: DownloadTask) {
  return task.bt && !/^magnet:/i.test(task.url) ? `magnet:?xt=urn:btih:${task.bt.infoHash}` : task.url;
}

export function diagnosis(task: DownloadTask) {
  if (!task.bt || task.status !== 'downloading' || task.bt.idleSeconds < 30) return '';
  if (!task.peersConnected) return '暂未连上节点，持续断连会自动重试。请检查网络、防火墙和资源做种情况。';
  return '已连接节点，但最近没有收到数据。可能缺少可用分片，建议稍后再试。';
}

export const prefsKey = 'flashget.preferences.v1';
export function readPrefs(raw: string | null) {
  const defaults = { destination: '', connections: 32, max: 0, kib: 0 };
  try {
    const p = JSON.parse(raw ?? '{}');
    return {
      destination: typeof p.destination === 'string' ? p.destination : '',
      connections: Number.isInteger(p.connections) && p.connections >= 1 && p.connections <= 32 ? p.connections : 32,
      max: Number.isInteger(p.max) && p.max >= 0 && p.max <= 64 ? p.max : 0,
      kib: Number.isInteger(p.kib) && p.kib >= 16 && p.kib <= 4194303 ? p.kib : 0,
    };
  } catch { return defaults; }
}
export type Preferences = ReturnType<typeof readPrefs>;
export function loadPreferences(): Preferences {
  try { return readPrefs(localStorage.getItem(prefsKey)); }
  catch { return readPrefs(null); }
}
