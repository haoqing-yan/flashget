import { useEffect, useState } from "react";
import { Download, FolderOpen, X } from "lucide-react";
import { inTauri, toErrorMessage } from "../api/downloadClient";
import { splitLinks } from "../batch";
import { formatBytes } from "../format";
import { useDialogA11y } from "../hooks/useDialogA11y";

export interface ProbePreview {
  fileName: string;
  size: number | null;
  exists: boolean;
  error?: string;
}

interface AddTaskDialogProps {
  url: string;
  setUrl: (value: string) => void;
  destination: string;
  setDestination: (value: string) => void;
  connections: number;
  setConnections: (value: number) => void;
  onPickDirectory: () => void;
  onSubmit: (event: React.FormEvent) => void;
  onClose: () => void;
  onProbe: (url: string, destination: string) => Promise<ProbePreview>;
}

export function AddTaskDialog({
  url,
  setUrl,
  destination,
  setDestination,
  connections,
  setConnections,
  onPickDirectory,
  onSubmit,
  onClose,
  onProbe,
}: AddTaskDialogProps) {
  const ref = useDialogA11y<HTMLFormElement>(onClose);
  const [preview, setPreview] = useState<ProbePreview | null>(null);
  const [probing, setProbing] = useState(false);

  useEffect(() => {
    const items = splitLinks(url);
    const single = items.length === 1 && items[0].kind === "http" ? items[0] : null;
    if (!inTauri || !single) {
      setPreview(null);
      setProbing(false);
      return;
    }
    let cancelled = false;
    setProbing(true);
    const timer = window.setTimeout(async () => {
      try {
        const result = await onProbe(single.source, destination);
        if (!cancelled) setPreview(result);
      } catch (error) {
        if (!cancelled) setPreview({ fileName: "", size: null, exists: false, error: toErrorMessage(error) });
      } finally {
        if (!cancelled) setProbing(false);
      }
    }, 350);
    return () => { cancelled = true; window.clearTimeout(timer); };
  }, [url, destination, onProbe]);

  return (
    <div className="backdrop" onMouseDown={onClose}>
      <form ref={ref} role="dialog" aria-modal="true" aria-labelledby="add-task-title" className="dialog" onSubmit={onSubmit} onMouseDown={(event) => event.stopPropagation()}>
        <div className="dialog-head"><div><h2 id="add-task-title">新建下载任务</h2><p>每行一个链接，可混合粘贴 HTTP、HTTPS 和磁力链接</p></div><button type="button" className="icon-button" aria-label="关闭" onClick={onClose}><X size={19} /></button></div>
        <label>下载链接<textarea autoFocus value={url} onChange={(event) => setUrl(event.target.value)} rows={4} placeholder={"https://example.com/file.zip\nmagnet:?xt=urn:btih:..."} required /></label>
        {(probing || preview) && (
          <p className={`probe-preview ${preview?.error ? "probe-error" : ""}`} role="status">
            {probing
              ? "正在预检目标文件…"
              : preview?.error
                ? `预检失败：${preview.error}`
                : `预检：${preview?.fileName} · ${preview?.size == null ? "大小未知" : formatBytes(preview.size)}${preview?.exists ? "（同名文件已存在）" : ""}`}
          </p>
        )}
        <label>保存目录（留空使用系统下载目录）<div className="input-icon directory-input"><FolderOpen size={18} /><input value={destination} onChange={(event) => setDestination(event.target.value)} placeholder="默认下载目录" /><button type="button" onClick={onPickDirectory}>选择</button></div></label>
        <label>并发连接数 <strong>{connections}</strong><input type="range" min="1" max="32" value={connections} onChange={(event) => setConnections(Number(event.target.value))} /></label>
        <div className="dialog-actions"><button type="button" className="secondary" onClick={onClose}>取消</button><button className="primary" type="submit"><Download size={18} />立即下载</button></div>
      </form>
    </div>
  );
}
