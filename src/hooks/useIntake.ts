import { useRef, useState } from "react";
import { downloadClient, toErrorMessage } from "../api/downloadClient";
import { createIntake, type SourceItem } from "../batch";
import type { TargetProbe } from "../types";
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

export function useIntake(actions: Actions, showError: (message: string) => void) {
  const [enqueue] = useState(createIntake);
  const nextId = useRef(0);
  const [pending, setPending] = useState<Job[]>([]);
  const [conflicts, setConflicts] = useState<Conflict[]>([]);
  const conflict = conflicts[0];

  function remove(id: number) {
    setPending(list => list.filter(job => job.id !== id));
  }

  async function start(job: Job, notify: boolean) {
    const { source, kind, destination, connections } = job;
    try {
      await enqueue(kind, async () => {
        if (kind === "magnet") {
          await actions.createMagnetTask(source, destination);
        } else if (kind === "torrent") {
          await actions.createBtTask(source, destination);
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

  function submit(items: SourceItem[], destination: string, connections: number) {
    const jobs = items.map(item => ({ ...item, id: ++nextId.current, destination, connections }));
    setPending(list => [...list, ...jobs]);
    for (const job of jobs) void start(job, jobs.length === 1);
  }

  function resolve(choice: "cancel" | "rename" | "overwrite", name: string) {
    if (!conflict) return;
    setConflicts(queue => queue.filter(entry => entry !== conflict));
    conflict.decide(choice === "cancel" ? null : { name: choice === "rename" ? name : null });
  }

  function retry(job: Job) {
    const retrying = { ...job, error: undefined };
    setPending(list => list.map(item => item.id === job.id ? retrying : item));
    void start(retrying, true);
  }

  return { submit, pending, retry, remove, conflict, resolve };
}
