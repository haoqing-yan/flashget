import { useMemo, useState } from "react";
import { ListChecks, X } from "lucide-react";
import { formatBytes } from "../format";
import { useDialogA11y } from "../hooks/useDialogA11y";
import type { TorrentFile } from "../types";

interface TorrentFilesDialogProps {
  name: string;
  files: TorrentFile[];
  onPick: (picked: number[] | null) => void;
}

/**
 * Lets the user tick which files of a multi-file torrent to download.
 * Every file starts ticked so the common "just download it" path is one
 * click; unchecking is the exception. Returns the ticked indices, or null
 * when cancelled.
 */
export function TorrentFilesDialog({ name, files, onPick }: TorrentFilesDialogProps) {
  const ref = useDialogA11y(() => onPick(null));
  const [ticked, setTicked] = useState<ReadonlySet<number>>(
    () => new Set(files.map((_, index) => index)),
  );
  const total = useMemo(() => files.reduce((sum, file) => sum + file.length, 0), [files]);
  const pickedBytes = useMemo(
    () => files.reduce((sum, file, index) => sum + (ticked.has(index) ? file.length : 0), 0),
    [files, ticked],
  );
  const all = ticked.size === files.length;

  function toggle(index: number) {
    setTicked(current => {
      const next = new Set(current);
      if (next.has(index)) next.delete(index);
      else next.add(index);
      return next;
    });
  }

  return (
    <div className="backdrop">
      <div ref={ref} className="dialog torrent-files-dialog" role="dialog" aria-modal="true" aria-labelledby="torrent-files-title">
        <div className="dialog-head">
          <div>
            <h2 id="torrent-files-title">选择要下载的文件</h2>
            <p>{name} · 共 {files.length} 个文件</p>
          </div>
          <button type="button" className="icon-button" onClick={() => onPick(null)} aria-label="关闭"><X size={19} /></button>
        </div>
        <div className="torrent-files-toolbar">
          <button type="button" className="secondary" onClick={() => setTicked(all ? new Set() : new Set(files.map((_, index) => index)))}>
            <ListChecks size={16} />{all ? "全部不选" : "全选"}
          </button>
          <span>已选 {formatBytes(pickedBytes)} / {formatBytes(total)}</span>
        </div>
        <ul className="torrent-file-list">
          {files.map((file, index) => (
            <li key={file.path}>
              <label>
                <input type="checkbox" checked={ticked.has(index)} onChange={() => toggle(index)} />
                <span className="torrent-file-path" title={file.path}>{file.path}</span>
                <span className="torrent-file-size">{formatBytes(file.length)}</span>
              </label>
            </li>
          ))}
        </ul>
        <div className="dialog-actions">
          <button type="button" className="secondary" onClick={() => onPick(null)}>取消</button>
          <button
            type="button"
            className="primary"
            disabled={ticked.size === 0}
            onClick={() => onPick([...ticked].sort((a, b) => a - b))}
          >
            下载所选{ticked.size === 0 ? "" : `（${ticked.size} 个）`}
          </button>
        </div>
      </div>
    </div>
  );
}
