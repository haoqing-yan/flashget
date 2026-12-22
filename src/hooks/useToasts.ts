import { useCallback, useRef, useState } from "react";

export type ToastTone = "error" | "success" | "info";

export interface Toast {
  id: number;
  message: string;
  tone: ToastTone;
}

const AUTO_DISMISS_MS = 5000;

export function useToasts() {
  const [toasts, setToasts] = useState<Toast[]>([]);
  const nextId = useRef(1);

  const dismiss = useCallback((id: number) => {
    setToasts((current) => current.filter((toast) => toast.id !== id));
  }, []);

  const show = useCallback(
    (message: string, tone: ToastTone) => {
      if (!message) return;
      const id = nextId.current++;
      setToasts((current) => [...current, { id, message, tone }]);
      window.setTimeout(() => dismiss(id), AUTO_DISMISS_MS);
    },
    [dismiss],
  );

  const showError = useCallback(
    (message: string) => show(message, "error"),
    [show],
  );
  const showSuccess = useCallback(
    (message: string) => show(message, "success"),
    [show],
  );
  const showInfo = useCallback(
    (message: string) => show(message, "info"),
    [show],
  );

  return { toasts, showError, showSuccess, showInfo, dismiss };
}
