import { Download, Pause, Play, RotateCcw, Trash2 } from "lucide-react";
import { completionTime, formatBytes, formatEta, statusText } from "../format";
import type { DownloadTask } from "../types";

interface TaskRowProps {
  task: DownloadTask;
  onControl: (id: string, action: "pause" | "resume") => void;
  onDelete: (task: DownloadTask) => void;
}

export function TaskRow({ task, onControl, onDelete }: TaskRowProps) {
  const progress = task.total ? Math.min(100, (task.downloaded / task.total) * 100) : 0;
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
          onClick={() => onControl(task.id, active ? "pause" : "resume")}>
          {active ? <Pause size={18} /> : task.status === "failed" ? <RotateCcw size={18} /> : <Play size={18} />}
        </button>
        <button className="icon-button delete-button" title="删除任务" onClick={() => onDelete(task)}>
          <Trash2 size={17} />
        </button>
      </div>
    </article>
  );
}
