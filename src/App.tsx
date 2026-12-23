import { useState } from "react";
import { open } from "@tauri-apps/plugin-dialog";
import { FileArchive, FolderOpen, Plus, Power, X } from "lucide-react";
import { inTauri, toErrorMessage } from "./api/downloadClient";
import { splitLinks } from "./batch";
import { useIntake } from "./hooks/useIntake";
import { AddTaskDialog } from "./components/AddTaskDialog";
import { Sidebar } from "./components/Sidebar";
import { TaskList } from "./components/TaskList";
import { ToastStack } from "./components/ToastStack";
import { useDownloads } from "./hooks/useDownloads";
import { useToasts } from "./hooks/useToasts";
import { ConflictDialog } from "./components/ConflictDialog";
import type { DownloadTask } from "./types";

function App() {
  const d = useDownloads();
  const { toasts, showError, showInfo, dismiss } = useToasts();
  const [showDialog, setShowDialog] = useState(false);
  const [url, setUrl] = useState("");
  const [destination, setDestination] = useState("");
  const [connections, setConnections] = useState(32);
  const [parsingTorrent, setParsingTorrent] = useState(false);
  const intake = useIntake(d, showError);

  async function chooseDirectory(): Promise<string | null> {
    if (!inTauri) {
      showInfo("请在 Tauri 桌面应用中选择下载目录。");
      return null;
    }
    const path = await open({ title: "选择下载目录", multiple: false, directory: true });
    if (!path) return null;
    return Array.isArray(path) ? path[0] ?? null : path;
  }

  async function pickDownloadDirectory() {
    const path = await chooseDirectory();
    if (path) setDestination(path);
  }

  async function createTask(event: React.FormEvent) {
    event.preventDefault();
    const items = splitLinks(url);
    if (!items.length) return;
    if (!inTauri) {
      showInfo("请在 Tauri 桌面应用中运行以创建真实下载任务。");
      return;
    }
    try {
      let target = destination.trim();
      if (!target && items.some(item => item.kind === "magnet")) {
        const selected = await chooseDirectory();
        if (!selected) return;
        target = selected;
        setDestination(target);
      }
      intake.submit(items, target, connections);
      setUrl("");
      setShowDialog(false);
    } catch (error) {
      showError(toErrorMessage(error));
    }
  }

  async function chooseTorrent() {
    if (!inTauri) {
      showInfo("请在 Tauri 桌面应用中选择种子文件。");
      return;
    }
    setParsingTorrent(true);
    try {
      const paths = await open({
        title: "选择种子文件（可多选）",
        multiple: true,
        directory: false,
        filters: [{ name: "BitTorrent 种子", extensions: ["torrent"] }],
      });
      if (!paths?.length) return;
      const target = await open({
        title: `选择 ${paths.length} 个种子的保存目录`,
        multiple: false,
        directory: true,
        defaultPath: destination.trim() || undefined,
      });
      if (!target) return;
      setDestination(target);
      intake.submit(paths.map((source, i) => ({ source, line: i + 1, kind: "torrent" })), target, connections);
    } catch (error) {
      showError(`种子解析失败：${toErrorMessage(error)}`);
    } finally {
      setParsingTorrent(false);
    }
  }

  async function deleteTask(task: DownloadTask) {
    const confirmed = window.confirm(`确定删除任务“${task.fileName}”吗？\n已下载的文件不会被删除。`);
    if (!confirmed) return;
    try {
      await d.remove(task.id);
    } catch (error) {
      showError(toErrorMessage(error));
    }
  }

  async function control(id: string, action: "pause" | "resume") {
    try {
      await d.control(id, action);
    } catch (error) {
      showError(toErrorMessage(error));
    }
  }

  return (
    <main className="shell">
      <Sidebar
        tasksCount={d.tasks.length}
        stats={d.stats}
        taskFilter={d.taskFilter}
        setTaskFilter={d.setTaskFilter}
        inTauri={inTauri}
        limit={d.limit}
        limitDraft={d.limitDraft}
        setLimitDraft={d.setLimitDraft}
        savingLimit={d.savingLimit}
        limitError={d.limitError}
        saveUploadLimit={d.saveUploadLimit}
        shutdownWhenDone={d.shutdownWhenDone}
        toggleShutdown={() => d.toggleShutdown().catch((e) => showError(toErrorMessage(e)))}
      />

      <section className="content">
        <header>
          <div>
            <h1>下载任务</h1>
            <p>高速、安静地完成每一次下载</p>
          </div>
          <div className="header-actions">
            <button className="secondary" onClick={pickDownloadDirectory}><FolderOpen size={19} />下载目录</button>
            <button className="secondary" onClick={chooseTorrent} disabled={parsingTorrent}><FileArchive size={19} />{parsingTorrent ? "正在添加…" : "添加种子"}</button>
            <button className="primary" onClick={() => setShowDialog(true)}><Plus size={19} />新建任务</button>
          </div>
        </header>

        {intake.pending.length > 0 && (
          <section className="intake" aria-label="任务解析" aria-live="polite">
            {intake.pending.map(job => (
              <div className="intake-row" key={job.id}>
                <span>#{job.id} · {job.kind === "torrent" ? job.source.split(/[\\/]/).pop() : `第 ${job.line} 行 · ${job.kind === "magnet" ? "磁力链接" : "普通链接"}`}</span>
                {job.error ? (
                  <>
                    <small>{job.error}</small>
                    <button onClick={() => intake.retry(job)}>重试</button>
                    <button onClick={() => intake.remove(job.id)}>移除</button>
                  </>
                ) : intake.conflict?.job.id === job.id ? "等待确认" : "排队或解析中…"}
              </div>
            ))}
          </section>
        )}
        {d.restoreError && <p role="alert" className="shutdown-notice">恢复任务失败：{d.restoreError}</p>}
        {d.firewallWarning && (
          <div className="shutdown-notice" role="alert">
            <Power size={16} />
            <span>{d.firewallWarning}</span>
            <button onClick={d.dismissFirewallWarning}><X size={15} /></button>
          </div>
        )}
        {destination && (
          <div className="destination-bar">
            <FolderOpen size={15} />
            <span>当前保存目录：{destination}</span>
          </div>
        )}
        {d.shutdownNotice && (
          <div className="shutdown-notice">
            <Power size={16} />
            <span>{d.shutdownNotice}</span>
            <button onClick={d.dismissShutdownNotice}><X size={15} /></button>
          </div>
        )}

        <TaskList
          tasks={d.visibleTasks}
          taskFilter={d.taskFilter}
          onControl={control}
          onDelete={deleteTask}
          onAddFirst={() => setShowDialog(true)}
        />
      </section>

      {showDialog && (
        <AddTaskDialog
          url={url}
          setUrl={setUrl}
          destination={destination}
          setDestination={setDestination}
          connections={connections}
          setConnections={setConnections}
          onPickDirectory={pickDownloadDirectory}
          onSubmit={createTask}
          onClose={() => setShowDialog(false)}
        />
      )}
      {intake.conflict && (
        <ConflictDialog key={intake.conflict.probe.probeId} probe={intake.conflict.probe} onResolve={intake.resolve} />
      )}
      <ToastStack toasts={toasts} onDismiss={dismiss} />
    </main>
  );
}

export default App;
