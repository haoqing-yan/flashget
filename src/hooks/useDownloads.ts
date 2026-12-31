import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { downloadClient, inTauri, toErrorMessage } from "../api/downloadClient";
import { applyProgressEvents, sortTasks, type SpeedState } from "../format";
import type { DownloadTask, ProgressPayload } from "../types";
import { filterTasks, summarize, type Preferences, type TaskFilter } from "../tasks";

const PROGRESS_INTERVAL_MS = 500; // ≤ 2 progress flushes per second

export function useDownloads(initial: Preferences, onError?: (message: string) => void) {
  const [query, setQuery] = useState("");
  const [ready, setReady] = useState(!inTauri);
  const [tasks, setTasks] = useState<DownloadTask[]>([]);
  const [taskFilter, setTaskFilter] = useState<TaskFilter>("all");
  const [shutdownWhenDone, setShutdownWhenDone] = useState(false);
  const [shutdownNotice, setShutdownNotice] = useState("");
  const [restoreError, setRestoreError] = useState("");
  const [firewallWarning, setFirewallWarning] = useState("");
  const [limit, setLimit] = useState<number | null>(null);
  const [limitDraft, setLimitDraft] = useState("");
  const [savingLimit, setSavingLimit] = useState(false);
  const [limitError, setLimitError] = useState("");

  const tasksRef = useRef<DownloadTask[]>([]);
  const tombstonesRef = useRef<Set<string>>(new Set());
  const speedStatesRef = useRef<Map<string, SpeedState>>(new Map());

  const commitTasks = useCallback((next: readonly DownloadTask[]) => {
    const sorted = sortTasks(next);
    tasksRef.current = sorted;
    setTasks(sorted);
  }, []);

  useEffect(() => {
    if (!inTauri) return;
    let disposed = false;

    downloadClient.getUploadLimit().then((value) => {
      if (!disposed) {
        setLimit(value);
        setLimitDraft(String(value));
      }
    }).catch((error) => {
      if (!disposed) setLimitError(toErrorMessage(error));
    });
    downloadClient.getShutdownWhenDone()
      .then((enabled) => { if (!disposed) setShutdownWhenDone(enabled); })
      .catch((error) => {
        if (!disposed) onError?.(`读取关机设置失败：${toErrorMessage(error)}`);
      });

    let stopProgress: (() => void) | undefined;
    let stopShutdown: (() => void) | undefined;
    let stopShutdownError: (() => void) | undefined;
    let stopFirewall: (() => void) | undefined;

    // Coalesce bursts of progress events into at most 2 state updates per second.
    const pending = new Map<string, ProgressPayload>();
    let flushTimer: ReturnType<typeof setTimeout> | null = null;
    let lastFlush = 0;
    const flush = () => {
      flushTimer = null;
      if (disposed || pending.size === 0) return;
      const batch = [...pending.values()];
      pending.clear();
      lastFlush = Date.now();
      const result = applyProgressEvents(
        tasksRef.current,
        batch,
        tombstonesRef.current,
        speedStatesRef.current,
        lastFlush,
      );
      speedStatesRef.current = result.speedStates;
      commitTasks(result.tasks);
    };

    downloadClient.onProgress((payload: ProgressPayload) => {
      if (disposed || tombstonesRef.current.has(payload.id)) return;
      pending.set(payload.id, payload);
      if (flushTimer != null) return;
      const delay = Math.max(0, PROGRESS_INTERVAL_MS - (Date.now() - lastFlush));
      flushTimer = setTimeout(flush, delay);
    }).then((stop) => {
      if (disposed) { stop(); return; }
      stopProgress = stop;
      return downloadClient.configure(initial.max, initial.kib).then(() => {
        if (disposed) return [];
        return downloadClient.listTasks();
      }).then((saved) => {
        if (!disposed) {
          const existing = new Set(tasksRef.current.map((task) => task.id));
          commitTasks([
            ...tasksRef.current,
            ...saved.filter((task) => !existing.has(task.id) && !tombstonesRef.current.has(task.id)),
          ]);
        }
      });
    }).catch((error) => {
      if (!disposed) setRestoreError(toErrorMessage(error));
    }).finally(() => { if (!disposed) setReady(true); });

    downloadClient.onShutdownScheduled((seconds) => {
      if (!disposed) setShutdownNotice(`所有任务已完成，将在 ${seconds} 秒后关闭计算机。关闭下方开关可取消。`);
    }).then((stop) => {
      if (disposed) stop();
      else stopShutdown = stop;
    });
    downloadClient.onShutdownError((message) => {
      if (!disposed) setShutdownNotice(message);
    }).then((stop) => {
      if (disposed) stop();
      else stopShutdownError = stop;
    });
    downloadClient.onFirewallWarning((message) => {
      if (!disposed) setFirewallWarning(message);
    }).then((stop) => {
      if (disposed) stop();
      else stopFirewall = stop;
    });

    return () => {
      disposed = true;
      if (flushTimer != null) clearTimeout(flushTimer);
      pending.clear();
      stopProgress?.();
      stopShutdown?.();
      stopShutdownError?.();
      stopFirewall?.();
    };
  }, [initial, onError, commitTasks]);

  const stats = useMemo(() => summarize(tasks), [tasks]);
  const visibleTasks = useMemo(
    () => sortTasks(filterTasks(tasks, taskFilter, query, ready)),
    [taskFilter, tasks, query, ready],
  );

  const createHttpTask = useCallback(
    async (probeId: string, connections: number, fileNameOverride: string | null = null) => {
      const task = await downloadClient.createDownload({
        probeId,
        connections,
        fileNameOverride,
      });
      if (!tombstonesRef.current.has(task.id)) {
        commitTasks(tasksRef.current.some((item) => item.id === task.id) ? tasksRef.current : [task, ...tasksRef.current]);
      }
      return task;
    },
    [commitTasks],
  );

  const createBtTask = useCallback(
    async (path: string, destination: string, onlyFiles?: number[] | null) => {
      const task = await downloadClient.createTorrentDownload({ path, destination, onlyFiles });
      if (!tombstonesRef.current.has(task.id)) {
        commitTasks(tasksRef.current.some((item) => item.id === task.id)
          ? tasksRef.current
          : [task, ...tasksRef.current.filter((item) => item.bt?.infoHash !== task.bt?.infoHash)]);
      }
      return task;
    },
    [commitTasks],
  );

  const createMagnetTask = useCallback(
    async (magnet: string, destination: string) => {
      const task = await downloadClient.createMagnetDownload({ magnet, destination });
      if (!tombstonesRef.current.has(task.id)) {
        commitTasks(tasksRef.current.some((item) => item.id === task.id)
          ? tasksRef.current
          : [task, ...tasksRef.current.filter((item) => item.bt?.infoHash !== task.bt?.infoHash)]);
      }
      return task;
    },
    [commitTasks],
  );

  const control = useCallback(
    async (id: string, action: "pause" | "resume") => {
      await (action === "pause" ? downloadClient.pause(id) : downloadClient.resume(id));
      // Only backend events know whether resume was admitted or queued.
    },
    [],
  );

  const remove = useCallback(async (id: string) => {
    const previous = tasksRef.current;
    tombstonesRef.current.add(id); // Block late progress events immediately.
    speedStatesRef.current.delete(id);
    commitTasks(previous.filter((task) => task.id !== id));
    try {
      await downloadClient.remove(id);
    } catch (error) {
      tombstonesRef.current.delete(id);
      commitTasks(previous);
      throw error;
    }
  }, [commitTasks]);

  const saveUploadLimit = useCallback(async (draft: string) => {
    const kib = Number(draft);
    if (!draft.trim() || !Number.isInteger(kib) || (kib !== 0 && (kib < 16 || kib > 4194303))) {
      setLimitError("请输入 16–4194303 的整数，或填 0 取消限速");
      return;
    }
    setSavingLimit(true);
    try {
      await downloadClient.setUploadLimit(kib);
      setLimit(kib);
      setLimitError("");
    } catch (error) {
      setLimitError(toErrorMessage(error));
    } finally {
      setSavingLimit(false);
    }
  }, []);

  const toggleShutdown = useCallback(async () => {
    const enabled = !shutdownWhenDone;
    await downloadClient.setShutdownWhenDone(enabled);
    setShutdownWhenDone(enabled);
    if (!enabled) setShutdownNotice("");
  }, [shutdownWhenDone]);

  const dismissShutdownNotice = useCallback(() => setShutdownNotice(""), []);
  const dismissFirewallWarning = useCallback(() => setFirewallWarning(""), []);

  return {
    ready, query, setQuery,
    tasks,
    visibleTasks,
    stats,
    taskFilter,
    setTaskFilter,
    shutdownWhenDone,
    shutdownNotice,
    dismissShutdownNotice,
    firewallWarning,
    dismissFirewallWarning,
    restoreError,
    limit,
    limitDraft,
    setLimitDraft,
    savingLimit,
    limitError,
    saveUploadLimit,
    createHttpTask,
    createBtTask,
    createMagnetTask,
    control,
    remove,
    toggleShutdown,
  };
}
