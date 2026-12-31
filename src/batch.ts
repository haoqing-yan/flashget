export type SourceKind = "magnet" | "http" | "torrent";
export interface SourceItem {
  source: string;
  line: number;
  kind: SourceKind;
}

export function splitLinks(text: string): SourceItem[] {
  const seen = new Set<string>();
  const items: SourceItem[] = [];
  text.split(/\r\n?|\n/).forEach((line, index) => {
    const source = line.trim().replace(/^magnet:/i, "magnet:");
    if (!source || seen.has(source)) return;
    seen.add(source);
    items.push({ source, line: index + 1, kind: source.startsWith("magnet:") ? "magnet" : "http" });
  });
  return items;
}

/** Turn a dropped file path or `file://` URI into a backend-compatible local path. */
export function normalizeFilePath(raw: string): string | null {
  let value = raw.trim();
  if (/^file:\/\//i.test(value)) {
    try {
      value = decodeURIComponent(new URL(value).pathname);
    } catch {
      value = decodeURIComponent(value.replace(/^file:\/\//i, ""));
    }
    // Windows file URLs start with /C:/...
    if (/^\/[A-Za-z]:\//.test(value)) value = value.slice(1);
  }
  value = value.replace(/\\/g, "/");
  return value || null;
}

export function isTorrentFileRef(raw: string): boolean {
  const value = raw.trim();
  return /\.torrent$/i.test(value) &&
    (/^file:\/\//i.test(value) || /^(?:[a-z]:[\\/]|\\\\|\/)/i.test(value));
}

/**
 * Parse a window drop into the same `SourceItem[]` used by batch intake.
 * Dropped `.torrent` files / `file://` URIs become torrent jobs; HTTP and
 * magnet links in the dropped text become normal intake jobs.
 */
export function parseDropInput(text: string, filePaths: readonly string[] = []): SourceItem[] {
  const seen = new Set<string>();
  const items: SourceItem[] = [];
  const add = (source: string, kind: SourceKind) => {
    if (!source || seen.has(source)) return;
    seen.add(source);
    items.push({ source, line: items.length + 1, kind });
  };
  for (const ref of filePaths) {
    if (!/\.torrent$/i.test(ref)) continue;
    const path = normalizeFilePath(ref);
    if (path) add(path, "torrent");
  }
  for (const line of text.split(/\r\n?|\n/)) {
    const trimmed = line.trim();
    if (!trimmed || seen.has(trimmed)) continue;
    if (isTorrentFileRef(trimmed)) {
      const path = normalizeFilePath(trimmed);
      if (path) add(path, "torrent");
    }
  }
  for (const item of splitLinks(text)) {
    if (isTorrentFileRef(item.source)) continue;
    if (item.kind === "http" && !/^https?:\/\//i.test(item.source)) continue;
    add(item.source, item.kind);
  }
  return items;
}

function lane() {
  const waiting: Array<() => void> = [];
  let available = 4;
  return async (work: () => Promise<void>) => {
    if (available > 0) available--;
    else await new Promise<void>(resolve => waiting.push(resolve));
    try {
      await work();
    } finally {
      const next = waiting.shift();
      if (next) next();
      else available++;
    }
  };
}

// The backend owns magnet admission, including shutdown protection while queued.
export function createIntake() {
  const lanes = { http: lane(), torrent: lane() };
  return (kind: SourceKind, work: () => Promise<void>) =>
    kind === "magnet" ? work() : lanes[kind](work);
}
