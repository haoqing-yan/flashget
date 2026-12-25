import { CheckCircle2, CircleAlert, Clock3, Gauge, HardDriveDownload, PauseCircle, Power, ScanLine } from "lucide-react";
import appIcon from "../assets/app-icon.png";
import { formatBytes } from "../format";
import type { DownloadStats, TaskFilter } from "../tasks";

const categories = [
  ['all','全部任务',HardDriveDownload], ['downloading','正在下载',Gauge],
  ['queued','排队中',Clock3], ['checking','正在校验',ScanLine], ['paused','已暂停',PauseCircle],
  ['failed','下载失败',CircleAlert], ['completed','已完成',CheckCircle2],
] as const;

interface SidebarProps {
  tasksCount: number;
  stats: DownloadStats;
  taskFilter: TaskFilter;
  setTaskFilter: (filter: TaskFilter) => void;
  inTauri: boolean;
  limit: number | null;
  limitDraft: string;
  setLimitDraft: (value: string) => void;
  savingLimit: boolean;
  limitError: string;
  saveUploadLimit: (draft: string) => void;
  shutdownWhenDone: boolean;
  toggleShutdown: () => void;
}

export function Sidebar({
  tasksCount,
  stats,
  taskFilter,
  setTaskFilter,
  inTauri,
  limit,
  limitDraft,
  setLimitDraft,
  savingLimit,
  limitError,
  saveUploadLimit,
  shutdownWhenDone,
  toggleShutdown,
}: SidebarProps) {
  function handleSubmit(event: React.FormEvent) {
    event.preventDefault();
    saveUploadLimit(limitDraft);
  }

  return (
    <aside className="sidebar">
      <div className="brand">
        <div className="brand-mark">
          <img src={appIcon} alt="闪载 Logo" />
        </div>
        <div><strong>闪载</strong><span>FlashGet</span></div>
      </div>
      <nav>
        {categories.map(([key, label, Icon]) => (
          <button key={key} aria-pressed={taskFilter === key} className={`nav-item ${taskFilter === key ? 'active' : ''}`} onClick={() => setTaskFilter(key)}>
            <Icon size={18} />{label}<span>{key === 'all' ? tasksCount : stats[key]}</span>
          </button>
        ))}
      </nav>
      <div className="sidebar-foot">
        <p>当前总速度</p>
        <strong>{formatBytes(stats.speed)}/s</strong>
        <form className="bt-limit" onSubmit={handleSubmit}>
          <span>BT 上传　{formatBytes(stats.upload)}/s</span>
          <label htmlFor="bt-cap">上传上限 · KiB/s</label>
          <div>
            <input id="bt-cap" type="number" min="0" step="1" max="4194303" value={limitDraft}
              disabled={!inTauri || savingLimit || (limit === null && !limitError)}
              onChange={(e) => setLimitDraft(e.target.value)} required />
            <button disabled={!inTauri || savingLimit || (limit !== null && Number(limitDraft) === limit)}>
              {savingLimit ? "保存中" : "应用"}
            </button>
          </div>
          <span>{!inTauri ? "仅桌面端可用" : limit === null ? "尚未读取配置" : limit ? `当前 ${limit} KiB/s` : "当前不限速"} · 0 不限速</span>
          {limitError && <span role="alert">{limitError}</span>}
        </form>
        <button className={`shutdown-toggle ${shutdownWhenDone ? "enabled" : ""}`} onClick={toggleShutdown}>
          <Power size={15} />
          <span>全部完成后关机</span>
          <i />
        </button>
      </div>
    </aside>
  );
}
