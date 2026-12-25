import { Download, Plus } from "lucide-react";
import type { DownloadTask } from "../types";
import type { TaskFilter } from "../tasks";
import { statusText } from "../format";
import { TaskRow } from "./TaskRow";

interface TaskListProps {
  tasks: DownloadTask[];
  taskFilter: TaskFilter;
  query: string;
  busy: boolean;
  onAction: (task: DownloadTask, action: 'open' | 'folder' | 'copy' | 'prioritize') => void;
  onControl: (id: string, action: "pause" | "resume") => void;
  onDelete: (task: DownloadTask) => void;
  onAddFirst: () => void;
}

export function TaskList({ tasks, taskFilter, query, busy, onAction, onControl, onDelete, onAddFirst }: TaskListProps) {
  if (!tasks.length && query.trim()) return <div className="empty"><h2>没有匹配的任务</h2><p>换个关键词或切换分类试试</p></div>;
  if (tasks.length === 0) {
    return (
      <div className="empty">
        <div className="empty-icon"><Download size={38} /></div>
        <h2>{taskFilter === 'all' ? '还没有下载任务' : `暂无“${statusText(taskFilter)}”任务`}</h2>
        <p>{taskFilter === "all" ? "粘贴一个 HTTP/HTTPS 链接，或添加种子开始下载" : "可以切换到“全部任务”查看其他任务"}</p>
        {taskFilter === "all" && <button className="primary" onClick={onAddFirst}><Plus size={19} />添加第一个任务</button>}
      </div>
    );
  }

  return (
    <div className="task-list">
      {tasks.map((task) => (
        <TaskRow key={task.id} task={task} busy={busy} onAction={onAction} onControl={onControl} onDelete={onDelete} />
      ))}
    </div>
  );
}
