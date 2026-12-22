import type { TaskStatus } from "./types";

export function formatBytes(value: number): string {
  if (!value) return "0 B";
  const units = ["B", "KB", "MB", "GB", "TB"];
  const index = Math.min(Math.floor(Math.log(value) / Math.log(1024)), units.length - 1);
  return `${(value / 1024 ** index).toFixed(index > 1 ? 1 : 0)} ${units[index]}`;
}

export function statusText(status: TaskStatus): string {
  return {
    queued: "等待中",
    checking: "正在校验",
    downloading: "下载中",
    paused: "已暂停",
    completed: "已完成",
    failed: "下载失败",
  }[status];
}

export function formatEta(seconds: number): string {
  if (seconds < 60) return `${Math.max(1, Math.round(seconds))} 秒`;
  if (seconds < 3600) return `${Math.ceil(seconds / 60)} 分钟`;
  if (seconds < 86400) {
    const hours = Math.floor(seconds / 3600);
    const minutes = Math.ceil((seconds % 3600) / 60);
    return `${hours} 小时${minutes ? ` ${minutes} 分钟` : ""}`;
  }
  return `${Math.floor(seconds / 86400)} 天 ${Math.ceil((seconds % 86400) / 3600)} 小时`;
}

export function completionTime(seconds: number): string {
  return new Date(Date.now() + seconds * 1000).toLocaleTimeString("zh-CN", {
    hour: "2-digit",
    minute: "2-digit",
  });
}
