import { useEffect, useMemo, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { open } from "@tauri-apps/plugin-dialog";
import appIcon from "./assets/app-icon.png";
import {
  CheckCircle2,
  Download,
  FolderOpen,
  FileArchive,
  Gauge,
  HardDriveDownload,
  Pause,
  Play,
  Plus,
  Power,
  RotateCcw,
  Trash2,
  X
} from "lucide-react";
import type { DownloadTask, ProgressPayload, TaskStatus, TorrentMetadata } from "./types";

const inTauri = "__TAURI_INTERNALS__" in window;
type TaskFilter = "all" | "active" | "completed";

function formatBytes(value: number) {
  if (!value) return "0 B";
  const units = ["B", "KB", "MB", "GB", "TB"];
  const index = Math.min(Math.floor(Math.log(value) / Math.log(1024)), units.length - 1);
  return `${(value / 1024 ** index).toFixed(index > 1 ? 1 : 0)} ${units[index]}`;
}

function statusText(status: TaskStatus) {
  return {
    queued: "等待中",
    checking: "正在校验",
    downloading: "下载中",
    paused: "已暂停",
    completed: "已完成",
    failed: "下载失败"
  }[status];
}

function formatEta(seconds: number) {
  if (seconds < 60) return `${Math.max(1, Math.round(seconds))} 秒`;
  if (seconds < 3600) return `${Math.ceil(seconds / 60)} 分钟`;
  if (seconds < 86400) {
    const hours = Math.floor(seconds / 3600);
    const minutes = Math.ceil((seconds % 3600) / 60);
    return `${hours} 小时${minutes ? ` ${minutes} 分钟` : ""}`;
  }
  return `${Math.floor(seconds / 86400)} 天 ${Math.ceil((seconds % 86400) / 3600)} 小时`;
}

function completionTime(seconds: number) {
  return new Date(Date.now() + seconds * 1000).toLocaleTimeString("zh-CN", {
    hour: "2-digit",
    minute: "2-digit"
  });
}

function App() {
  const [tasks, setTasks] = useState<DownloadTask[]>([]);
  const [showDialog, setShowDialog] = useState(false);
  const [url, setUrl] = useState("");
  const [destination, setDestination] = useState("");
  const [connections, setConnections] = useState(32);
  const [parsingTorrent, setParsingTorrent] = useState(false);
  const [taskFilter, setTaskFilter] = useState<TaskFilter>("all");
  const [shutdownWhenDone, setShutdownWhenDone] = useState(false);
  const [shutdownNotice, setShutdownNotice] = useState("");
  const [restoreError, setRestoreError] = useState("");
  const [limit, setLimit] = useState<number | null>(null);
  const [draft, setDraft] = useState("");
  const [saving, setSaving] = useState(false);
  const [limitError, setLimitError] = useState("");

  async function saveUploadLimit(event: React.FormEvent) {
    event.preventDefault();
    const kib = Number(draft);
    if (!draft.trim() || !Number.isInteger(kib) || (kib !== 0 && (kib < 16 || kib > 4194303))) {
      setLimitError("请输入 16–4194303 的整数，或填 0 取消限速");
      return;
    }
    setSaving(true);
    try {
      await invoke("set_bt_upload_limit", { kib });
      setLimit(kib);
      setLimitError("");
    } catch (error) {
      setLimitError(String(error));
    } finally {
      setSaving(false);
    }
  }

  useEffect(() => {
    if (!inTauri) return;
    let disposed = false;
    invoke<number>("get_bt_upload_limit").then((value) => {
      if (!disposed) { setLimit(value); setDraft(String(value)); }
    }).catch((err) => { if (!disposed) setLimitError(String(err)); });
    invoke<boolean>("get_shutdown_when_done").then(setShutdownWhenDone).catch(console.error);
    const progressListener = listen<ProgressPayload>("download-progress", ({ payload }) => {
      if (disposed) return;
      setTasks((current) => {
        if (current.some((task) => task.id === payload.id)) {
          return current.map((task) => task.id === payload.id ? payload : task);
        }
        return payload.bt ? [payload, ...current.filter((t) => t.bt?.infoHash !== payload.bt?.infoHash)] : current;
      });
    });
    progressListener.then(() => invoke<DownloadTask[]>("list_tasks")).then((saved) => {
      if (!disposed) setTasks((current) => [...current, ...saved.filter((t) => !current.some((c) => c.id === t.id))]);
    }).catch((err) => { if (!disposed) setRestoreError(String(err)); });
    const shutdownListener = listen<number>("shutdown-scheduled", ({ payload }) => {
      setShutdownNotice(`所有任务已完成，将在 ${payload} 秒后关闭计算机。关闭下方开关可取消。`);
    });
    const shutdownErrorListener = listen<string>("shutdown-error", ({ payload }) => {
      setShutdownNotice(payload);
    });
    return () => {
      disposed = true;
      progressListener.then((fn) => fn());
      shutdownListener.then((fn) => fn());
      shutdownErrorListener.then((fn) => fn());
    };
  }, []);

  const stats = useMemo(() => {
    const active = tasks.filter((task) => task.status !== "completed");
    return {
      active: active.length,
      completed: tasks.filter((task) => task.status === "completed").length,
      speed: active.reduce((sum, task) => sum + task.speed, 0),
      upload: tasks.reduce((sum, task) => sum + (task.bt?.uploadSpeed ?? 0), 0),
    };
  }, [tasks]);

  const visibleTasks = useMemo(() => {
    if (taskFilter === "active") {
      return tasks.filter((task) => task.status !== "completed");
    }
    if (taskFilter === "completed") {
      return tasks.filter((task) => task.status === "completed");
    }
    return tasks;
  }, [taskFilter, tasks]);

  async function createTask(event: React.FormEvent) {
    event.preventDefault();
    if (!url.trim()) return;
    if (!inTauri) {
      alert("请在 Tauri 桌面应用中运行以创建真实下载任务。");
      return;
    }
    try {
      const task = await invoke<DownloadTask>("create_download", {
        url: url.trim(),
        destination: destination.trim() || null,
        connections
      });
      setTasks((current) => [task, ...current]);
      setUrl("");
      setShowDialog(false);
    } catch (error) {
      alert(String(error));
    }
  }

  async function control(id: string, action: "pause" | "resume") {
    try {
      await invoke(action === "pause" ? "pause_download" : "resume_download", { id });
      setTasks((current) =>
        current.map((task) =>
          task.id === id
            ? { ...task, status: action === "pause" ? "paused" : "downloading", speed: 0, etaSeconds: null }
            : task
        )
      );
    } catch (error) {
      alert(String(error));
    }
  }

  async function chooseDownloadDirectory() {
    if (!inTauri) {
      alert("请在 Tauri 桌面应用中选择下载目录。");
      return;
    }
    const path = await open({
      title: "选择下载目录",
      multiple: false,
      directory: true
    });
    if (path) setDestination(path);
  }

  async function chooseTorrent() {
    if (!inTauri) {
      alert("请在 Tauri 桌面应用中选择种子文件。");
      return;
    }
    const path = await open({
      title: "选择种子文件",
      multiple: false,
      directory: false,
      filters: [{ name: "BitTorrent 种子", extensions: ["torrent"] }]
    });
    if (!path) return;
    setParsingTorrent(true);
    try {
      const metadata = await invoke<TorrentMetadata>("parse_torrent", { path });
      const selectedDirectory = await open({
        title: `选择“${metadata.name}”的保存目录`,
        multiple: false,
        directory: true,
        defaultPath: destination.trim() || undefined
      });
      if (!selectedDirectory) return;
      const torrentDestination = Array.isArray(selectedDirectory)
        ? selectedDirectory[0]
        : selectedDirectory;
      if (!torrentDestination) return;
      setDestination(torrentDestination);
      const task = await invoke<DownloadTask>("create_torrent_download", {
        path,
        destination: torrentDestination
      });
      setTasks((current) => current.some((item) => item.id === task.id)
        ? current : [task, ...current.filter((item) => item.bt?.infoHash !== task.bt?.infoHash)]);
    } catch (error) {
      alert(`种子解析失败：${String(error)}`);
    } finally {
      setParsingTorrent(false);
    }
  }

  async function deleteTask(task: DownloadTask) {
    const confirmed = window.confirm(`确定删除任务“${task.fileName}”吗？\n已下载的文件不会被删除。`);
    if (!confirmed) return;
    try {
      await invoke("delete_download", { id: task.id });
      setTasks((current) => current.filter((item) => item.id !== task.id));
    } catch (error) {
      alert(String(error));
    }
  }

  async function toggleShutdownWhenDone() {
    const enabled = !shutdownWhenDone;
    try {
      await invoke("set_shutdown_when_done", { enabled });
      setShutdownWhenDone(enabled);
      if (!enabled) setShutdownNotice("");
    } catch (error) {
      alert(String(error));
    }
  }

  return (
    <main className="shell">
      <aside className="sidebar">
        <div className="brand">
          <div className="brand-mark">
            <img src={appIcon} alt="闪载 Logo" />
          </div>
          <div><strong>闪载</strong><span>FlashGet</span></div>
        </div>
        <nav>
          <button className={`nav-item ${taskFilter === "all" ? "active" : ""}`} onClick={() => setTaskFilter("all")}><HardDriveDownload size={19} />全部任务<span>{tasks.length}</span></button>
          <button className={`nav-item ${taskFilter === "active" ? "active" : ""}`} onClick={() => setTaskFilter("active")}><Gauge size={19} />正在下载<span>{stats.active}</span></button>
          <button className={`nav-item ${taskFilter === "completed" ? "active" : ""}`} onClick={() => setTaskFilter("completed")}><CheckCircle2 size={19} />已完成<span>{stats.completed}</span></button>
        </nav>
        <div className="sidebar-foot">
          <p>当前总速度</p>
          <strong>{formatBytes(stats.speed)}/s</strong>
          <form className="bt-limit" onSubmit={saveUploadLimit}>
            <span>BT 上传　{formatBytes(stats.upload)}/s</span>
            <label htmlFor="bt-cap">上传上限 · KiB/s</label>
            <div>
              <input id="bt-cap" type="number" min="0" step="1" max="4194303" value={draft}
                disabled={!inTauri || saving || (limit === null && !limitError)}
                onChange={(e) => setDraft(e.target.value)} required />
              <button disabled={!inTauri || saving || (limit !== null && Number(draft) === limit)}>
                {saving ? "保存中" : "应用"}
              </button>
            </div>
            <span>{!inTauri ? "仅桌面端可用" : limit === null ? "尚未读取配置" : limit ? `当前 ${limit} KiB/s` : "当前不限速"} · 0 不限速</span>
            {limitError && <span role="alert">{limitError}</span>}
          </form>
          <button className={`shutdown-toggle ${shutdownWhenDone ? "enabled" : ""}`} onClick={toggleShutdownWhenDone}>
            <Power size={15} />
            <span>全部完成后关机</span>
            <i />
          </button>
        </div>
      </aside>

      <section className="content">
        <header>
          <div>
            <h1>下载任务</h1>
            <p>高速、安静地完成每一次下载</p>
          </div>
          <div className="header-actions">
            <button className="secondary" onClick={chooseDownloadDirectory}><FolderOpen size={19} />下载目录</button>
            <button className="secondary" onClick={chooseTorrent} disabled={parsingTorrent}><FileArchive size={19} />{parsingTorrent ? "正在添加…" : "添加种子"}</button>
            <button className="primary" onClick={() => setShowDialog(true)}><Plus size={19} />新建任务</button>
          </div>
        </header>

        {restoreError && <p role="alert" className="shutdown-notice">恢复任务失败：{restoreError}</p>}
        {destination && (
          <div className="destination-bar">
            <FolderOpen size={15} />
            <span>当前保存目录：{destination}</span>
          </div>
        )}
        {shutdownNotice && (
          <div className="shutdown-notice">
            <Power size={16} />
            <span>{shutdownNotice}</span>
            <button onClick={() => setShutdownNotice("")}><X size={15} /></button>
          </div>
        )}

        {visibleTasks.length === 0 ? (
          <div className="empty">
            <div className="empty-icon"><Download size={38} /></div>
            <h2>{taskFilter === "completed" ? "还没有已完成任务" : taskFilter === "active" ? "当前没有正在下载的任务" : "还没有下载任务"}</h2>
            <p>{taskFilter === "all" ? "粘贴一个 HTTP/HTTPS 链接，或添加种子开始下载" : "可以切换到“全部任务”查看其他任务"}</p>
            {taskFilter === "all" && <button className="primary" onClick={() => setShowDialog(true)}><Plus size={19} />添加第一个任务</button>}
          </div>
        ) : (
          <div className="task-list">
            {visibleTasks.map((task) => {
              const progress = task.total ? Math.min(100, task.downloaded / task.total * 100) : 0;
              const active = task.status === "downloading" || task.status === "checking";
              return (
                <article className="task" key={task.id}>
                  <div className={`file-icon ${task.status}`}><Download size={22} /></div>
                  <div className="task-main">
                    <div className="task-title">
                      <strong>{task.fileName}</strong>
                      <span className={task.status}>{statusText(task.status)}</span>
                    </div>
                    <div className="progress"><i style={{ width: `${progress}%` }} /></div>
                    <div className="task-meta">
                      <span>{task.status === "checking" && "已扫描 "}{formatBytes(task.downloaded)} / {formatBytes(task.total)}</span>
                      <span>{progress.toFixed(1)}%</span>
                      {task.bt?.restored && <span>已恢复</span>}
                      {task.status === "downloading" && <span className="speed">{formatBytes(task.speed)}/s</span>}
                      {task.status === "downloading" && task.etaSeconds != null && (
                        <span className="eta">预计 {completionTime(task.etaSeconds)} 完成 · 剩余 {formatEta(task.etaSeconds)}</span>
                      )}
                      {task.error && <span className="error" title={task.error}>{task.error}</span>}
                    </div>
                    {task.bt && (
                      <details className="bt-detail">
                        <summary>Peer 诊断　在线 {task.peersConnected} · 传输中 {task.bt.active} · 上传 {formatBytes(task.bt.uploadSpeed)}/s</summary>
                        <div>
                          <span>已发现 {task.peersSeen}</span>
                          <span>累计连上 {task.bt.joined}</span>
                          <span>断开 {task.bt.left}</span>
                          <span>建连超时 {task.bt.timeouts?.[0] ?? "不可用"}</span>
                          <span>读写超时 {task.bt.timeouts?.[1] ?? "不可用"}</span>
                        </div>
                        <p>每秒采样，连入与断开为观察值。传输中指本次采样收到新数据的节点。</p>
                        <p>{task.destination}</p>
                      </details>
                    )}
                  </div>
                  <div className="task-actions">
                    <button className="icon-button" title={active ? "暂停" : "继续"}
                      disabled={task.status === "completed" || task.status === "checking"}
                      onClick={() => control(task.id, active ? "pause" : "resume")}>
                      {active ? <Pause size={18} /> : task.status === "failed" ? <RotateCcw size={18} /> : <Play size={18} />}
                    </button>
                    <button className="icon-button delete-button" title="删除任务" onClick={() => deleteTask(task)}>
                      <Trash2 size={17} />
                    </button>
                  </div>
                </article>
              );
            })}
          </div>
        )}
      </section>

      {showDialog && (
        <div className="backdrop" onMouseDown={() => setShowDialog(false)}>
          <form className="dialog" onSubmit={createTask} onMouseDown={(event) => event.stopPropagation()}>
            <div className="dialog-head"><div><h2>新建下载任务</h2><p>支持 HTTP/HTTPS 与断点续传</p></div><button type="button" className="icon-button" onClick={() => setShowDialog(false)}><X size={19} /></button></div>
            <label>下载链接<textarea autoFocus value={url} onChange={(event) => setUrl(event.target.value)} placeholder="https://example.com/file.zip" required /></label>
            <label>保存目录（留空使用系统下载目录）<div className="input-icon directory-input"><FolderOpen size={18} /><input value={destination} onChange={(event) => setDestination(event.target.value)} placeholder="默认下载目录" /><button type="button" onClick={chooseDownloadDirectory}>选择</button></div></label>
            <label>并发连接数 <strong>{connections}</strong><input type="range" min="1" max="32" value={connections} onChange={(event) => setConnections(Number(event.target.value))} /></label>
            <div className="dialog-actions"><button type="button" className="secondary" onClick={() => setShowDialog(false)}>取消</button><button className="primary" type="submit"><Download size={18} />立即下载</button></div>
          </form>
        </div>
      )}

    </main>
  );
}

export default App;
