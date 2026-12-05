// Listen's browser conveniences share bounded reads and tolerate blocked or
// full storage. They never store recorder configuration or credentials.
export function readListenStorage(area: "localStorage" | "sessionStorage", key: string): unknown {
  try {
    const raw = globalThis[area].getItem(key);
    return raw && raw.length <= 1_000_000 ? JSON.parse(raw) : null;
  } catch { return null; }
}

export function writeListenStorage(area: "localStorage" | "sessionStorage", key: string, value: unknown): boolean {
  try {
    const raw = JSON.stringify(value);
    if (raw.length > 1_000_000) return false;
    globalThis[area].setItem(key, raw);
    return true;
  } catch { return false; }
}
