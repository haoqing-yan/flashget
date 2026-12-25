import { useState } from "react";
import { open } from "@tauri-apps/plugin-dialog";
import { FileArchive, FolderOpen, Plus, Power, X } from "lucide-react";
import { downloadClient, inTauri, toErrorMessage } from "./api/downloadClient";
import { canControl, loadPreferences, prefsKey, runBatch, sourceLink, type Control, type Preferences } from './tasks';
import { Settings2, Search, Pause, Play } from 'lucide-react';
import { DownloadSettings } from './components/DownloadSettings';
import { splitLinks } from "./batch";
import { useIntake } from "./hooks/useIntake";
import { AddTaskDialog } from "./components/AddTaskDialog";
import { Sidebar } from "./components/Sidebar";
import { TaskList } from "./components/TaskList";
import { ToastStack } from "./components/ToastStack";
import { useDownloads } from "./hooks/useDownloads";
import { useToasts } from "./hooks/useToasts";
import { ConflictDialog } from "./components/ConflictDialog";
import { TorrentFilesDialog } from "./components/TorrentFilesDialog";
import type { DownloadTask } from "./types";

function App() {
  const [initial] = useState(loadPreferences);
  const [prefs, setPrefs] = useState(initial);
  const [settings, setSettings] = useState(false);
  const [batch, setBatch] = useState<Control | null>(null);
  const d = useDownloads(initial);
  const { toasts, showError, showInfo, dismiss } = useToasts();
  const [showDialog, setShowDialog] = useState(false);
  const [url, setUrl] = useState("");
  const [destination, setDestination] = useState(initial.destination);
  const [connections, setConnections] = useState(initial.connections);

  function remember(next: Preferences) {
    setPrefs(next);
    setDestination(next.destination);
    setConnections(next.connections);
    try { localStorage.setItem(prefsKey, JSON.stringify(next)); }
    catch { showError('设置已应用，但无法保存到本机'); }
  }

  async function applySettings(next: Preferences) {
    if (inTauri) await downloadClient.configure(next.max, next.kib);
    remember(next);
    setSettings(false);
  }

  async function runVisible(action: Control) {
    setBatch(action);
    try {
      const { succeeded, failed } = await runBatch(d.visibleTasks, action, d.control);
      if (failed) showError(`已处理 ${succeeded} 项，${failed} 项操作失败`);
      else showInfo(`已${action === 'pause' ? '暂停' : '提交继续或重试'} ${succeeded} 项任务`);
    } finally { setBatch(null); }
  }

  async function quickAction(task: DownloadTask, action: 'open' | 'folder' | 'copy' | 'prioritize') {
    try {
      if (action === 'copy') {
        await navigator.clipboard.writeText(sourceLink(task));
        showInfo(task.bt ? '已复制磁力链接' : '已复制下载链接');
      } else if (action === 'prioritize') {
        await downloadClient.prioritize(task.id);
        showInfo('已安排在下一个空闲名额下载');
      } else await downloadClient.openTarget(task.id, action === 'folder');
    } catch (error) { showError(toErrorMessage(error)); }
  }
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
    if (path) {
      if (showDialog) setDestination(path);
      else remember({ ...prefs, destination: path });
    }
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
      remember({ ...prefs, destination: target, connections });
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
      remember({ ...prefs, destination: target });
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
            <p>{prefs.max ? `最多同时下载 ${prefs.max} 项` : '并发任务不限'} · {prefs.kib ? `总限速 ${prefs.kib} KiB/s` : '下载不限速'}</p>
          </div>
          <div className="header-actions">
            <button className="secondary" disabled={!d.ready} onClick={() => setSettings(true)}><Settings2 size={18}/>下载设置</button>
            <button className="secondary" onClick={chooseTorrent} disabled={!d.ready || parsingTorrent}><FileArchive size={19} />{parsingTorrent ? "正在添加…" : "添加种子"}</button>
            <button className="primary" disabled={!d.ready} onClick={() => setShowDialog(true)}><Plus size={19} />新建任务</button>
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
                ) : intake.conflict?.job.id === job.id || intake.choice?.job.id === job.id ? "等待确认" : "排队或解析中…"}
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

        <div className="task-tools">
          <label className="search-box"><Search size={17}/><input type="search" aria-label="搜索任务" placeholder="搜索名称、链接或目录" value={d.query} onChange={e => d.setQuery(e.target.value)}/><small>{d.visibleTasks.length} 项</small></label>
          <button className="secondary" disabled={!!batch || !d.visibleTasks.some(t => canControl(t, 'pause'))} onClick={() => runVisible('pause')}><Pause size={15}/>{batch === 'pause' ? '暂停中…' : '暂停当前列表'}</button>
          <button className="secondary" disabled={!!batch || !d.visibleTasks.some(t => canControl(t, 'resume'))} onClick={() => runVisible('resume')}><Play size={15}/>{batch === 'resume' ? '处理中…' : '继续 / 重试列表'}</button>
        </div>
        {!d.ready ? <p role="status">正在恢复下载任务…</p> : <TaskList
          query={d.query}
          busy={!!batch}
          onAction={quickAction}
          tasks={d.visibleTasks}
          taskFilter={d.taskFilter}
          onControl={control}
          onDelete={deleteTask}
          onAddFirst={() => setShowDialog(true)}
        />}
      </section>

      {settings && <DownloadSettings value={prefs} choose={chooseDirectory} save={applySettings} close={() => setSettings(false)}/>}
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
          onClose={() => { setDestination(prefs.destination); setConnections(prefs.connections); setShowDialog(false); }}
        />
      )}
      {intake.conflict && (
        <ConflictDialog key={intake.conflict.probe.probeId} probe={intake.conflict.probe} onResolve={intake.resolve} />
      )}
      {intake.choice && (
        <TorrentFilesDialog key={intake.choice.job.id} name={intake.choice.name} files={intake.choice.files} onPick={intake.pickFiles} />
      )}
      <ToastStack toasts={toasts} onDismiss={dismiss} />
    </main>
  );
}

export default App;
