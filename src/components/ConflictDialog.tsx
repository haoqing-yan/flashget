import { useState } from "react";
import { AlertTriangle } from "lucide-react";
import { useDialogA11y } from "../hooks/useDialogA11y";
import type { TargetProbe } from "../types";

export type ConflictChoice = "overwrite" | "rename" | "cancel";

interface ConflictDialogProps {
  probe: TargetProbe;
  onResolve: (choice: ConflictChoice, name: string) => void;
}

export function ConflictDialog({ probe, onResolve }: ConflictDialogProps) {
  const [name, setName] = useState(probe.suggestedName);
  const ref = useDialogA11y(() => onResolve("cancel", name));

  return (
    <div className="backdrop">
      <div ref={ref} role="dialog" aria-modal="true" aria-labelledby="conflict-title" className="dialog conflict-dialog">
        <div className="dialog-head">
          <div>
            <h2 id="conflict-title">文件已存在</h2>
            <p>保存目录中已有同名文件，请选择如何处理</p>
          </div>
          <AlertTriangle size={22} aria-hidden="true" />
        </div>
        <p className="conflict-name">{probe.fileName}</p>
        <label>重命名<div className="input-icon directory-input"><input autoFocus value={name} onChange={(event) => setName(event.target.value)} /></div></label>
        <div className="dialog-actions">
          <button type="button" className="secondary" onClick={() => onResolve("cancel", name)}>取消</button>
          <button type="button" className="secondary" onClick={() => onResolve("rename", name)} disabled={!name.trim() || name === probe.fileName}>重命名下载</button>
          <button type="button" className="primary" onClick={() => onResolve("overwrite", probe.fileName)}>覆盖</button>
        </div>
      </div>
    </div>
  );
}
