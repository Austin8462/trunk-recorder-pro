import type { Selection } from "./listen.ts";

export interface ListenPreset { id: string; name: string; keys: string[] }
export interface KeptPresets { version: 1; presets: ListenPreset[]; activePreset: string | null }
export const PRESET_MAX = 32;
export const PRESET_KEYS_MAX = 20_000;
export const systemOfKey = (key: string) => key.slice(0, key.lastIndexOf(":"));
const validKey = (key: unknown): key is string => {
  if (typeof key !== "string" || key.length > 256) return false;
  const at = key.lastIndexOf(":"), id = key.slice(at + 1);
  return at > 0 && /^\d+$/.test(id) && Number.isSafeInteger(Number(id)) && Number(id) <= 0xffffffff;
};
export const uniqueKeys = (keys: string[]) => [...new Set(keys)].sort();

const exactSets = new WeakMap<string[], Set<string>>();
function inExactSelection(keys: string[] | undefined, key: string): boolean {
  if (!keys) return true;
  // Selection arrays are replaced, never edited in place, by the scanner.
  let set = exactSets.get(keys);
  if (!set) { set = new Set(keys); exactSets.set(keys, set); }
  return set.has(key);
}

/** The base checkbox selection; Hold and Avoid are temporary playback overrides. */
export function talkgroupOn(sel: Selection, key: string): boolean {
  return !sel.offSystems.includes(systemOfKey(key)) && !sel.offTalkgroups.includes(key) && inExactSelection(sel.onlyTalkgroups, key);
}

/** Preserve exact choices that are temporarily absent from the catalog. */
export function selectionKeys(sel: Selection, known: string[]): string[] {
  const offSystems = new Set(sel.offSystems), offTalkgroups = new Set(sel.offTalkgroups);
  const only = sel.onlyTalkgroups ? new Set(sel.onlyTalkgroups) : null;
  return uniqueKeys([...known, ...(sel.onlyTalkgroups ?? [])].filter((k) => !offSystems.has(systemOfKey(k)) && !offTalkgroups.has(k) && (!only || only.has(k))));
}

export const selectionForPreset = (sel: Selection, preset: ListenPreset): Selection => ({
  ...sel, offSystems: [], offTalkgroups: [], onlyTalkgroups: [...preset.keys], hold: null,
});
export const presetModified = (sel: Selection, preset: ListenPreset): boolean => {
  if (!sel.onlyTalkgroups) return true; // An open selection also admits future talkgroups.
  const keys = selectionKeys(sel, []);
  const saved = new Set(preset.keys);
  return keys.length !== preset.keys.length || keys.some((k) => !saved.has(k));
};

export function readPresets(value: unknown): KeptPresets {
  const v = value as Partial<KeptPresets> | null;
  const empty: KeptPresets = { version: 1, presets: [], activePreset: null };
  if (!v || v.version !== 1 || !Array.isArray(v.presets)) return empty;
  const presets: ListenPreset[] = [];
  for (const p of v.presets.slice(0, PRESET_MAX)) {
    if (!p || typeof p.id !== "string" || !p.id || p.id.length > 128 || typeof p.name !== "string" || !p.name.trim() || p.name.length > 64 || !Array.isArray(p.keys) || p.keys.length > PRESET_KEYS_MAX) continue;
    if (p.keys.some((k) => !validKey(k)) || presets.some((x) => x.id === p.id || x.name.toLowerCase() === p.name.trim().toLowerCase())) continue;
    presets.push({ id: p.id, name: p.name.trim(), keys: uniqueKeys(p.keys) });
  }
  return { version: 1, presets, activePreset: presets.some((p) => p.id === v.activePreset) ? v.activePreset! : null };
}

export function presetNameProblem(name: string, presets: ListenPreset[], except?: string): string | null {
  if (!name.trim() || name.trim().length > 64) return "Use a name between 1 and 64 characters.";
  return presets.some((p) => p.id !== except && p.name.toLowerCase() === name.trim().toLowerCase()) ? "That name already exists. Update it or choose another name." : null;
}
