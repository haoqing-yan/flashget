import { Download, Plus } from "lucide-react";
import type { DownloadTask } from "../types";
import type { TaskFilter } from "../hooks/useDownloads";
import { TaskRow } from "./TaskRow";

interface TaskListProps {
  tasks: DownloadTask[];
  taskFilter: TaskFilter;
  onControl: (id: string, action: "pause" | "resume") => void;
  onDelete: (task: DownloadTask) => void;
  onAddFirst: () => void;
}

export function TaskList({ tasks, taskFilter, onControl, onDelete, onAddFirst }: TaskListProps) {
  if (tasks.length === 0) {
    return (
      <div className="empty">
        <div className="empty-icon"><Download size={38} /></div>
        <h2>{taskFilter === "completed" ? "还没有已完成任务" : taskFilter === "active" ? "当前没有正在下载的任务" : "还没有下载任务"}</h2>
        <p>{taskFilter === "all" ? "粘贴一个 HTTP/HTTPS 链接，或添加种子开始下载" : "可以切换到“全部任务”查看其他任务"}</p>
        {taskFilter === "all" && <button className="primary" onClick={onAddFirst}><Plus size={19} />添加第一个任务</button>}
      </div>
    );
  }

  return (
    <div className="task-list">
      {tasks.map((task) => (
        <TaskRow key={task.id} task={task} onControl={onControl} onDelete={onDelete} />
      ))}
    </div>
  );
}
