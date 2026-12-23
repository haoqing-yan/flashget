import { useCallback, useEffect, useMemo, useState } from "react";
import { downloadClient, inTauri, toErrorMessage } from "../api/downloadClient";
import type { DownloadTask, ProgressPayload, TaskStatus } from "../types";

export type TaskFilter = "all" | "active" | "completed";

export interface DownloadStats {
  active: number;
  completed: number;
  speed: number;
  upload: number;
}

function mergeTask(current: DownloadTask[], payload: ProgressPayload): DownloadTask[] {
  if (current.some((task) => task.id === payload.id)) {
    return current.map((task) => (task.id === payload.id ? payload : task));
  }
  // A small transfer can finish before createDownload returns over IPC.
  return payload.bt
    ? [payload, ...current.filter((task) => task.bt?.infoHash !== payload.bt?.infoHash)]
    : [payload, ...current];
}

export function useDownloads() {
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
    downloadClient.getShutdownWhenDone().then(setShutdownWhenDone).catch((error) => console.warn(toErrorMessage(error)));

    let stopProgress: (() => void) | undefined;
    let stopShutdown: (() => void) | undefined;
    let stopShutdownError: (() => void) | undefined;
    let stopFirewall: (() => void) | undefined;

    downloadClient.onProgress((payload: ProgressPayload) => {
      if (disposed) return;
      setTasks((current) => mergeTask(current, payload));
    }).then((stop) => {
      stopProgress = stop;
      if (disposed) return stop();
      return downloadClient.listTasks().then((saved) => {
        if (!disposed) {
          setTasks((current) => [
            ...current,
            ...saved.filter((task) => !current.some((c) => c.id === task.id)),
          ]);
        }
      });
    }).catch((error) => {
      if (!disposed) setRestoreError(toErrorMessage(error));
    });

    downloadClient.onShutdownScheduled((seconds) => {
      setShutdownNotice(`所有任务已完成，将在 ${seconds} 秒后关闭计算机。关闭下方开关可取消。`);
    }).then((stop) => { stopShutdown = stop; });
    downloadClient.onShutdownError((message) => {
      setShutdownNotice(message);
    }).then((stop) => { stopShutdownError = stop; });
    downloadClient.onFirewallWarning((message) => {
      setFirewallWarning(message);
    }).then((stop) => { stopFirewall = stop; });

    return () => {
      disposed = true;
      stopProgress?.();
      stopShutdown?.();
      stopShutdownError?.();
      stopFirewall?.();
    };
  }, []);

  const stats = useMemo<DownloadStats>(() => {
    const active = tasks.filter((task) => task.status !== "completed");
    return {
      active: active.length,
      completed: tasks.filter((task) => task.status === "completed").length,
      speed: active.reduce((sum, task) => sum + task.speed, 0),
      upload: tasks.reduce((sum, task) => sum + (task.bt?.uploadSpeed ?? 0), 0),
    };
  }, [tasks]);

  const visibleTasks = useMemo(() => {
    if (taskFilter === "active") return tasks.filter((task) => task.status !== "completed");
    if (taskFilter === "completed") return tasks.filter((task) => task.status === "completed");
    return tasks;
  }, [taskFilter, tasks]);

  const createHttpTask = useCallback(
    async (probeId: string, connections: number, fileNameOverride: string | null = null) => {
      const task = await downloadClient.createDownload({
        probeId,
        connections,
        fileNameOverride,
      });
      setTasks((current) => current.some((item) => item.id === task.id) ? current : [task, ...current]);
      return task;
    },
    [],
  );

  const createBtTask = useCallback(
    async (path: string, destination: string) => {
      const task = await downloadClient.createTorrentDownload({ path, destination });
      setTasks((current) =>
        current.some((item) => item.id === task.id)
          ? current
          : [task, ...current.filter((item) => item.bt?.infoHash !== task.bt?.infoHash)],
      );
      return task;
    },
    [],
  );

  const createMagnetTask = useCallback(
    async (magnet: string, destination: string) => {
      const task = await downloadClient.createMagnetDownload({ magnet, destination });
      setTasks((current) =>
        current.some((item) => item.id === task.id)
          ? current
          : [task, ...current.filter((item) => item.bt?.infoHash !== task.bt?.infoHash)],
      );
      return task;
    },
    [],
  );

  const control = useCallback(
    async (id: string, action: "pause" | "resume") => {
      await (action === "pause" ? downloadClient.pause(id) : downloadClient.resume(id));
      const status: TaskStatus = action === "pause" ? "paused" : "downloading";
      setTasks((current) =>
        current.map((task) =>
          task.id === id ? { ...task, status, speed: 0, etaSeconds: null } : task,
        ),
      );
    },
    [],
  );

  const remove = useCallback(async (id: string) => {
    await downloadClient.remove(id);
    setTasks((current) => current.filter((task) => task.id !== id));
  }, []);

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

  return {
    tasks,
    visibleTasks,
    stats,
    taskFilter,
    setTaskFilter,
    shutdownWhenDone,
    shutdownNotice,
    dismissShutdownNotice: () => setShutdownNotice(""),
    firewallWarning,
    dismissFirewallWarning: () => setFirewallWarning(""),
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
