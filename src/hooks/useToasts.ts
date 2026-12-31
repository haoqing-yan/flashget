import { useCallback, useEffect, useRef, useState } from "react";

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
  const timers = useRef<Set<ReturnType<typeof setTimeout>>>(new Set());
  const recent = useRef<Map<string, number>>(new Map());

  useEffect(() => () => {
    for (const timer of timers.current) clearTimeout(timer);
    timers.current.clear();
    recent.current.clear();
  }, []);

  const dismiss = useCallback((id: number) => {
    setToasts((current) => current.filter((toast) => toast.id !== id));
  }, []);

  const show = useCallback(
    (message: string, tone: ToastTone) => {
      if (!message) return;
      const key = `${tone}:${message}`;
      const now = Date.now();
      // Suppress duplicate toasts while an identical message is still visible.
      if ((recent.current.get(key) ?? 0) > now) return;
      if (recent.current.size > 50) {
        for (const [entry, until] of recent.current) if (until <= now) recent.current.delete(entry);
      }
      recent.current.set(key, now + AUTO_DISMISS_MS);
      const id = nextId.current++;
      setToasts((current) =>
        current.some((toast) => toast.message === message && toast.tone === tone)
          ? current
          : [...current, { id, message, tone }],
      );
      const timer = setTimeout(() => {
        timers.current.delete(timer);
        dismiss(id);
      }, AUTO_DISMISS_MS);
      timers.current.add(timer);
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
