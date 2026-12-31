import { useCallback, useMemo, useRef, useState } from "react";
import { downloadClient, toErrorMessage } from "../api/downloadClient";
import { createIntake, type SourceItem } from "../batch";
import type { TargetProbe, TorrentFile } from "../types";
import type { useDownloads } from "./useDownloads";

type Actions = Pick<ReturnType<typeof useDownloads>, "createMagnetTask" | "createHttpTask" | "createBtTask">;
type Decision = { name: string | null } | null;
interface Job extends SourceItem {
  id: number;
  destination: string;
  connections: number;
  error?: string;
}
interface Conflict {
  job: Job;
  probe: TargetProbe;
  decide: (decision: Decision) => void;
}
export interface FileChoice {
  job: Job;
  name: string;
  files: TorrentFile[];
  decide: (picked: number[] | null) => void;
}

export function useIntake(actions: Actions, showError: (message: string) => void) {
  const [enqueue] = useState(createIntake);
  const nextId = useRef(0);
  const [pending, setPending] = useState<Job[]>([]);
  const [conflicts, setConflicts] = useState<Conflict[]>([]);
  const conflict = conflicts[0];
  const [choices, setChoices] = useState<FileChoice[]>([]);
  const choice = choices[0];

  const remove = useCallback((id: number) => {
    setPending(list => list.filter(job => job.id !== id));
  }, []);

  async function start(job: Job, notify: boolean) {
    const { source, kind, destination, connections } = job;
    try {
      await enqueue(kind, async () => {
        if (kind === "magnet") {
          await actions.createMagnetTask(source, destination);
        } else if (kind === "torrent") {
          // Only multi-file torrents are worth a dialog; a single file has
          // nothing to pick and must not add a click to the flow.
          const meta = await downloadClient.parseTorrent(source);
          let onlyFiles: number[] | null = null;
          if (meta.files.length > 1) {
            const picked = await new Promise<number[] | null>(decide => {
              setChoices(queue => [...queue, { job, name: meta.name, files: meta.files, decide }]);
            });
            if (!picked) return;
            onlyFiles = picked;
          }
          await actions.createBtTask(source, destination, onlyFiles);
        } else {
          const probe = await downloadClient.probeTarget(source, destination || null);
          let rename: string | null = null;
          if (probe.exists) {
            const choice = await new Promise<Decision>(decide => {
              setConflicts(queue => [...queue, { job, probe, decide }]);
            });
            if (!choice) return;
            rename = choice.name;
          }
          await actions.createHttpTask(probe.probeId, connections, rename);
        }
      });
      remove(job.id);
    } catch (error) {
      const message = toErrorMessage(error) || "添加失败";
      setPending(list => list.map(item => item.id === job.id ? { ...item, error: message } : item));
      if (notify) showError(message);
    }
  }

  const submit = useCallback((items: SourceItem[], destination: string, connections: number) => {
    const jobs = items.map(item => ({ ...item, id: ++nextId.current, destination, connections }));
    setPending(list => [...list, ...jobs]);
    for (const job of jobs) void start(job, jobs.length === 1);
  }, [enqueue, actions, remove]);

  const resolve = useCallback((choice: "cancel" | "rename" | "overwrite", name: string) => {
    if (!conflict) return;
    setConflicts(queue => queue.filter(entry => entry !== conflict));
    conflict.decide(choice === "cancel" ? null : { name: choice === "rename" ? name : null });
  }, [conflict]);

  const pickFiles = useCallback((picked: number[] | null) => {
    if (!choice) return;
    setChoices(queue => queue.filter(entry => entry !== choice));
    choice.decide(picked);
  }, [choice]);

  const retry = useCallback((job: Job) => {
    const retrying = { ...job, error: undefined };
    setPending(list => list.map(item => item.id === job.id ? retrying : item));
    void start(retrying, true);
  }, [enqueue, actions, remove]);

  return useMemo(
    () => ({ submit, pending, retry, remove, conflict, resolve, choice, pickFiles }),
    [submit, pending, retry, remove, conflict, resolve, choice, pickFiles],
  );
}
