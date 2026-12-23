import { Download, FolderOpen, X } from "lucide-react";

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
}: AddTaskDialogProps) {
  return (
    <div className="backdrop" onMouseDown={onClose}>
      <form className="dialog" onSubmit={onSubmit} onMouseDown={(event) => event.stopPropagation()}>
        <div className="dialog-head"><div><h2>新建下载任务</h2><p>每行一个链接，可混合粘贴 HTTP、HTTPS 和磁力链接</p></div><button type="button" className="icon-button" onClick={onClose}><X size={19} /></button></div>
        <label>下载链接<textarea autoFocus value={url} onChange={(event) => setUrl(event.target.value)} rows={4} placeholder={"https://example.com/file.zip\nmagnet:?xt=urn:btih:..."} required /></label>
        <label>保存目录（留空使用系统下载目录）<div className="input-icon directory-input"><FolderOpen size={18} /><input value={destination} onChange={(event) => setDestination(event.target.value)} placeholder="默认下载目录" /><button type="button" onClick={onPickDirectory}>选择</button></div></label>
        <label>并发连接数 <strong>{connections}</strong><input type="range" min="1" max="32" value={connections} onChange={(event) => setConnections(Number(event.target.value))} /></label>
        <div className="dialog-actions"><button type="button" className="secondary" onClick={onClose}>取消</button><button className="primary" type="submit"><Download size={18} />立即下载</button></div>
      </form>
    </div>
  );
}
