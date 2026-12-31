import { memo } from "react";
import { ArrowUpToLine, ClipboardCopy, Copy, Download, FileCheck, FolderOpen, Pause, Play, RotateCcw, ScrollText, Trash2 } from "lucide-react";
import { canControl, diagnosis } from '../tasks';
import { completionTime, formatBytes, formatEta, statusText } from "../format";
import type { DownloadTask } from "../types";

export type TaskAction = 'open' | 'folder' | 'copy' | 'prioritize' | 'copyError' | 'log';

interface TaskRowProps {
  task: DownloadTask;
  busy: boolean;
  onAction: (task: DownloadTask, action: TaskAction) => void;
  onControl: (id: string, action: "pause" | "resume") => void;
  onDelete: (task: DownloadTask) => void;
}

export const TaskRow = memo(function TaskRow({ task, busy, onAction, onControl, onDelete }: TaskRowProps) {
  const progress = task.total ? Math.min(100, (task.downloaded / task.total) * 100) : 0;
  const active = canControl(task, 'pause');
  const hint = diagnosis(task);
  const retrying = task.status === 'failed';
  const resumeLabel = active ? '暂停' : retrying ? '重试' : '继续';

  return (
    <article className="task">
      <div className={`file-icon ${task.status}`}><Download size={22} aria-hidden="true" /></div>
      <div className="task-main">
        <div className="task-title">
          <strong title={task.fileName}>{task.fileName}</strong>
          {task.status === 'queued' && <button disabled={busy} className="prioritize" onClick={() => onAction(task, 'prioritize')}><ArrowUpToLine size={13}/>优先下载</button>}
          <span className={task.status}>{statusText(task.status)}</span>
        </div>
        <div className="progress" role="progressbar" aria-label={`${task.fileName} 下载进度`}
          aria-valuemin={0} aria-valuemax={100} aria-valuenow={Number(progress.toFixed(1))} aria-valuetext={`${progress.toFixed(1)}%`}>
          <i style={{ width: `${progress}%` }} />
        </div>
        <div className="task-meta">
          <span>{task.status === "checking" && "已扫描 "}{formatBytes(task.downloaded)} / {formatBytes(task.total)}</span>
          <span>{progress.toFixed(1)}%</span>
          {task.bt?.restored && <span>已恢复</span>}
          {task.status === "downloading" && <span className="speed">{formatBytes(task.speed)}/s</span>}
          {task.status === "downloading" && task.etaSeconds != null && (
            <span className="eta">预计 {completionTime(task.completionAt ?? Date.now() + task.etaSeconds * 1000)} 完成 · 剩余 {formatEta(task.etaSeconds)}</span>
          )}
          {task.error && <span className="error" title={task.error}>{task.error}</span>}
        </div>
        {hint && <p className="bt-hint">{hint}</p>}
        {task.bt && (
          <details className="bt-detail">
            <summary>Peer 诊断　在线 {task.peersConnected} · 传输中 {task.bt.active} · 上传 {formatBytes(task.bt.uploadSpeed)}/s</summary>
            <div>
              <span>已发现 {task.peersSeen}</span>
              <span>自动重连 {task.bt.reconnects} 次</span>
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
        {task.status === 'completed' && <button className="icon-button" title="打开文件" aria-label="打开文件" onClick={() => onAction(task, 'open')}><FileCheck size={17}/></button>}
        {(active || canControl(task, 'resume')) && <button className="icon-button" title={resumeLabel} aria-label={retrying ? '重试任务' : `${resumeLabel}任务`}
          disabled={busy} onClick={() => onControl(task.id, active ? 'pause' : 'resume')}>
          {active ? <Pause size={17}/> : retrying ? <RotateCcw size={17}/> : <Play size={17}/>}
        </button>}
        {retrying && (
          <>
            <button className="icon-button" title="复制错误" aria-label="复制错误信息" onClick={() => onAction(task, 'copyError')}><ClipboardCopy size={16}/></button>
            <button className="icon-button" title="打开日志" aria-label="打开日志" onClick={() => onAction(task, 'log')}><ScrollText size={17}/></button>
          </>
        )}
        <button className="icon-button" title="打开保存目录" aria-label="打开保存目录" onClick={() => onAction(task, 'folder')}><FolderOpen size={17}/></button>
        <button className="icon-button" title={task.bt ? '复制磁力链接' : '复制下载链接'} aria-label={task.bt ? '复制磁力链接' : '复制下载链接'} onClick={() => onAction(task, 'copy')}><Copy size={16}/></button>
        <button className="icon-button delete-button" disabled={busy} title="删除任务" aria-label="删除任务" onClick={() => onDelete(task)}>
          <Trash2 size={17} />
        </button>
      </div>
    </article>
  );
});
