import { useState } from "react";
import { open } from "@tauri-apps/plugin-dialog";
import { FileArchive, FolderOpen, Plus, Power, X } from "lucide-react";
import { downloadClient, inTauri, toErrorMessage } from "./api/downloadClient";
import { AddTaskDialog } from "./components/AddTaskDialog";
import { Sidebar } from "./components/Sidebar";
import { TaskList } from "./components/TaskList";
import { ToastStack } from "./components/ToastStack";
import { useDownloads } from "./hooks/useDownloads";
import { useToasts } from "./hooks/useToasts";
import { ConflictDialog, type ConflictChoice } from "./components/ConflictDialog";
import type { DownloadTask, TargetProbe } from "./types";

function App() {
  const d = useDownloads();
  const { toasts, showError, showInfo, dismiss } = useToasts();
  const [showDialog, setShowDialog] = useState(false);
  const [url, setUrl] = useState("");
  const [destination, setDestination] = useState("");
  const [connections, setConnections] = useState(32);
  const [parsingTorrent, setParsingTorrent] = useState(false);
  const [conflict, setConflict] = useState<TargetProbe | null>(null);
  const [pendingUrl, setPendingUrl] = useState("");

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
    const input = url.trim();
    if (!input) return;
    if (!inTauri) {
      showInfo("请在 Tauri 桌面应用中运行以创建真实下载任务。");
      return;
    }
    try {
      if (input.startsWith("magnet:")) {
        const selected = await open({
          title: "选择磁力链接的保存目录",
          multiple: false,
          directory: true,
          defaultPath: destination.trim() || undefined,
        });
        if (!selected) return;
        const target = Array.isArray(selected) ? selected[0] : selected;
        if (!target) return;
        setDestination(target);
        await d.createMagnetTask(input, target);
      } else {
        const probe = await downloadClient.probeTarget(input, destination.trim() || null);
        if (probe.exists) {
          setPendingUrl(input);
          setConflict(probe);
          setShowDialog(false);
          return;
        }
        await d.createHttpTask(input, destination, connections);
      }
      setUrl("");
      setShowDialog(false);
    } catch (error) {
      showError(toErrorMessage(error));
    }
  }

  async function resolveConflict(choice: ConflictChoice, name: string) {
    setConflict(null);
    if (choice === "cancel") return;
    try {
      await d.createHttpTask(
        pendingUrl,
        destination,
        connections,
        choice === "rename" ? name : null,
      );
      setUrl("");
      setPendingUrl("");
    } catch (error) {
      showError(toErrorMessage(error));
    }
  }

  async function chooseTorrent() {
    if (!inTauri) {
      showInfo("请在 Tauri 桌面应用中选择种子文件。");
      return;
    }
    const path = await open({
      title: "选择种子文件",
      multiple: false,
      directory: false,
      filters: [{ name: "BitTorrent 种子", extensions: ["torrent"] }],
    });
    if (!path) return;
    setParsingTorrent(true);
    try {
      const metadata = await downloadClient.parseTorrent(path);
      const selectedDirectory = await open({
        title: `选择“${metadata.name}”的保存目录`,
        multiple: false,
        directory: true,
        defaultPath: destination.trim() || undefined,
      });
      if (!selectedDirectory) return;
      const torrentDestination = Array.isArray(selectedDirectory)
        ? selectedDirectory[0]
        : selectedDirectory;
      if (!torrentDestination) return;
      setDestination(torrentDestination);
      await d.createBtTask(path, torrentDestination);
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

        {d.restoreError && <p role="alert" className="shutdown-notice">恢复任务失败：{d.restoreError}</p>}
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
      {conflict && (
        <ConflictDialog probe={conflict} onResolve={resolveConflict} />
      )}
      <ToastStack toasts={toasts} onDismiss={dismiss} />
    </main>
  );
}

export default App;
