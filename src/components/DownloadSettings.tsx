import { useState } from 'react';
import { FolderOpen, X } from 'lucide-react';
import { toErrorMessage } from '../api/downloadClient';
import { useDialogA11y } from '../hooks/useDialogA11y';
import type { Preferences } from '../tasks';

interface Props {
  value: Preferences;
  choose: () => Promise<string | null>;
  save: (next: Preferences) => Promise<void>;
  close: () => void;
}

export function DownloadSettings({value, choose, save, close}: Props) {
  const [dir, setDir] = useState(value.destination);
  const [max, setMax] = useState(String(value.max));
  const [kib, setKib] = useState(String(value.kib));
  const [connections, setConnections] = useState(value.connections);
  const [error, setError] = useState('');
  const [saving, setSaving] = useState(false);
  const ref = useDialogA11y<HTMLFormElement>(close, saving);
  async function submit(e: React.FormEvent) {
    e.preventDefault();
    if (saving) return;
    if (Number(kib) !== 0 && Number(kib) < 16) { setError('下载限速不能低于 16 KiB/s，填 0 可取消限速'); return; }
    setSaving(true);
    try { await save({ destination: dir.trim(), max: Number(max), kib: Number(kib), connections }); }
    catch (e) { setError(toErrorMessage(e)); setSaving(false); }
  }
  return <div className="backdrop" onMouseDown={() => !saving && close()}>
    <form ref={ref} role="dialog" aria-modal="true" aria-label="下载设置" className="dialog settings" onSubmit={submit} onMouseDown={e => e.stopPropagation()}>
      <div className="dialog-head"><div><h2>下载设置</h2><p>设置保存在本机，重启后继续使用</p></div>
        <button type="button" className="icon-button" aria-label="关闭" disabled={saving} onClick={close}><X size={18}/></button></div>
      <label>默认保存目录<div className="input-icon directory-input"><FolderOpen size={18}/>
        <input value={dir} placeholder="系统下载目录" onChange={e => setDir(e.target.value)}/>
        <button type="button" onClick={async () => { try { const path = await choose(); if (path) setDir(path); } catch (e) { setError(toErrorMessage(e)); } }}>选择</button>
      </div></label>
      <label>HTTP 默认连接数 · {connections}<input type="range" min="1" max="32" value={connections} onChange={e => setConnections(Number(e.target.value))}/></label>
      <div className="setting-grid">
        <label>同时下载任务数<input type="number" min="0" max="64" required value={max} onChange={e => setMax(e.target.value)}/></label>
        <label>总下载上限 · KiB/s<input type="number" min="0" max="4194303" required value={kib} onChange={e => setKib(e.target.value)}/></label>
      </div>
      <p className="settings-help">HTTP 与 BT 共用上限。填 0 不限制，限速最低 16 KiB/s。调低任务数不会中断正在下载的任务。</p>
      {error && <span role="alert" className="error">{error}</span>}
      <div className="dialog-actions"><button type="button" disabled={saving} className="secondary" onClick={close}>取消</button><button disabled={saving} className="primary">{saving ? '保存中…' : '保存设置'}</button></div>
    </form>
  </div>;
}
