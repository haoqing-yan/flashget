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
