import { AlertCircle, CheckCircle2, Info, X } from "lucide-react";
import type { Toast } from "../hooks/useToasts";

interface ToastStackProps {
  toasts: Toast[];
  onDismiss: (id: number) => void;
}

const icons = {
  error: AlertCircle,
  success: CheckCircle2,
  info: Info,
};

export function ToastStack({ toasts, onDismiss }: ToastStackProps) {
  if (toasts.length === 0) return null;
  return (
    <div className="toast-stack" role="status" aria-live="polite">
      {toasts.map((toast) => {
        const Icon = icons[toast.tone];
        return (
          <div key={toast.id} role={toast.tone === "error" ? "alert" : "status"} className={`toast toast-${toast.tone}`}>
            <Icon size={18} />
            <span>{toast.message}</span>
            <button
              type="button"
              className="toast-close"
              onClick={() => onDismiss(toast.id)}
              aria-label="关闭提示"
            >
              <X size={15} />
            </button>
          </div>
        );
      })}
    </div>
  );
}
