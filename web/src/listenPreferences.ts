import { useEffect, useRef, useSyncExternalStore, type RefObject } from "react";
import { readListenStorage, writeListenStorage } from "./listenStorage.ts";

export interface ListenPreferences {
  onlySelected: boolean;
  onlySignals: boolean;
  tab: "calls" | "talkgroups";
  callsSearch: string;
  talkgroupsSearch: string;
}
const PREFS = "trp.listen.preferences";
const VIEW = "trp.listen.view";
const SCROLL = "trp.listen.scroll";

/** Older, malformed or absent preferences keep the existing defaults. */
export function readListenPreferences(local: unknown, session: unknown): ListenPreferences {
  const a = local as Partial<ListenPreferences> | null, b = session as Partial<ListenPreferences> | null;
  const search = (x: unknown) => typeof x === "string" ? x.slice(0, 1000) : "";
  return {
    onlySelected: typeof a?.onlySelected === "boolean" ? a.onlySelected : true,
    onlySignals: typeof a?.onlySignals === "boolean" ? a.onlySignals : false,
    tab: b?.tab === "talkgroups" ? "talkgroups" : "calls",
    callsSearch: search(b?.callsSearch), talkgroupsSearch: search(b?.talkgroupsSearch),
  };
}

let state = readListenPreferences(readListenStorage("localStorage", PREFS), readListenStorage("sessionStorage", VIEW));
const listeners = new Set<() => void>();
export const listenPreferences = () => state;
export function rememberListenPreferences(patch: Partial<ListenPreferences>): void {
  state = { ...state, ...patch };
  if (patch.onlySelected !== undefined || patch.onlySignals !== undefined) {
    writeListenStorage("localStorage", PREFS, { onlySelected: state.onlySelected, onlySignals: state.onlySignals });
  }
  if (patch.tab !== undefined || patch.callsSearch !== undefined || patch.talkgroupsSearch !== undefined) {
    writeListenStorage("sessionStorage", VIEW, { tab: state.tab, callsSearch: state.callsSearch, talkgroupsSearch: state.talkgroupsSearch });
  }
  for (const l of listeners) l();
}
export function useListenPreferences(): ListenPreferences {
  return useSyncExternalStore((l) => { listeners.add(l); return () => listeners.delete(l); }, listenPreferences, listenPreferences);
}

const rawScroll = readListenStorage("sessionStorage", SCROLL) as Record<string, unknown> | null;
const position = (v: unknown) => typeof v === "number" && Number.isFinite(v) && v >= 0 && v <= 10_000_000 ? v : 0;
const scroll = { calls: position(rawScroll?.calls), talkgroups: position(rawScroll?.talkgroups) };

/** Restore only once rows exist; keep each tab's list position independently.
 * A changed/shorter catalog can only restore as far as its current rows allow. */
export function useListenScroll(kind: "calls" | "talkgroups", rows: number, ref?: RefObject<HTMLElement>): void {
  const target = useRef(scroll[kind]);
  const restored = useRef(false);
  useEffect(() => {
    if (restored.current || !rows) return;
    const el = ref?.current;
    if (ref && !el) return;
    if (el) el.scrollTop = target.current;
    else window.scrollTo({ top: target.current });
    restored.current = true;
  }, [rows, ref]);
  useEffect(() => {
    const el = ref?.current;
    if (ref && !el) return;
    const owner = el ?? window;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const save = () => {
      if (restored.current) writeListenStorage("sessionStorage", SCROLL, scroll);
    };
    const changed = () => {
      if (!restored.current) return;
      // Capture the event's position now: routing resets window scroll before
      // effect cleanup, so reading the DOM at cleanup would overwrite it with 0.
      scroll[kind] = position(el ? el.scrollTop : window.scrollY);
      if (timer) clearTimeout(timer);
      timer = setTimeout(save, 120);
    };
    owner.addEventListener("scroll", changed, { passive: true });
    return () => { if (timer) clearTimeout(timer); save(); owner.removeEventListener("scroll", changed); };
  }, [kind, ref, rows > 0]);
}
