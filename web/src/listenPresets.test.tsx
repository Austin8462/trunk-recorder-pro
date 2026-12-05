import "./testEnv.ts";
import assert from "node:assert/strict";
import { test } from "node:test";
import { renderToString } from "react-dom/server";
import { applyPreset, createPreset, deletePreset, readSelection, renamePreset, setAll, setTalkgroupsOn, undoSelection, updatePreset, useListen, wanted, type ListenState } from "./listen.ts";
import { presetModified, readPresets, selectionForPreset, selectionKeys } from "./listenPresets.ts";
import type { CallEntry } from "./protocol.ts";

function snapshot(): ListenState {
  let value!: ListenState;
  function Probe() { value = useListen((s) => s); return null; }
  renderToString(<Probe />);
  return value;
}
const known = ["county:101", "county:102", "transit:101"];
const call = (system: string, talkgroup: number, patches: number[] = []): CallEntry => ({ record: { short_name: system, talkgroup, patched_talkgroups: patches, encrypted: 0 } }) as unknown as CallEntry;

test("saved selections reject malformed, duplicate and oversized records", () => {
  const one = { id: "a", name: "Fire", keys: ["county:101", "county:101"] };
  const kept = readPresets({ version: 1, presets: [one, { ...one, id: "b", name: " fire " }, { id: "bad", name: "Bad", keys: ["county:NaN"] }, { id: "huge", name: "Huge", keys: Array(20_001).fill("county:101") }], activePreset: "missing" });
  assert.deepEqual(kept, { version: 1, presets: [{ id: "a", name: "Fire", keys: ["county:101"] }], activePreset: null });
  assert.deepEqual(readPresets({ version: 99, presets: [one] }).presets, []);
});

test("exact presets exclude future talkgroups and systems, support patched calls, edits, update and one-step Undo", () => {
  setAll(true, [], []);
  setTalkgroupsOn(["county:102", "transit:101"], false, known);
  assert.equal(createPreset("Fire", known), null);
  const first = snapshot().activePreset!;
  const sel = snapshot().sel;
  assert.equal(wanted(sel, call("county", 101)), true);
  assert.equal(wanted(sel, call("county", 999)), false);
  assert.equal(wanted(sel, call("new-system", 101)), false);
  assert.equal(wanted(sel, call("county", 999, [101])), true);
  assert.equal(presetModified(sel, snapshot().presets[0]), false);
  setTalkgroupsOn(["county:999"], true, [...known, "county:999"]);
  assert.equal(wanted(snapshot().sel, call("county", 999)), true);
  assert.equal(presetModified(snapshot().sel, snapshot().presets[0]), true);
  undoSelection();
  assert.equal(wanted(snapshot().sel, call("county", 999)), false);
  setTalkgroupsOn(["county:102"], true, known);
  assert.equal(updatePreset(known), null);
  applyPreset(first);
  assert.equal(wanted(snapshot().sel, call("county", 102)), true);
  assert.equal(renamePreset(first, "Dispatch"), null);
  assert.equal(snapshot().presets.find((p) => p.id === first)!.name, "Dispatch");
  assert.equal(createPreset(" dispatch ", known), "That name already exists. Update it or choose another name.");
  deletePreset(first);
  assert.equal(snapshot().activePreset, null);
  assert.equal(wanted(snapshot().sel, call("county", 101)), true, "deleting a name preserves the listening selection");
});

test("temporary overrides are not captured; exact keys absent from the catalog remain selected", () => {
  const sel = readSelection({ offSystems: [], offTalkgroups: [], onlyTalkgroups: ["county:101", "absent:7"], hold: { system: "other", talkgroup: null }, avoid: { "county:101": 0 } });
  assert.deepEqual(selectionKeys(sel, known), ["absent:7", "county:101"]);
  const applied = selectionForPreset(sel, { id: "fire", name: "Fire", keys: ["county:101"] });
  assert.equal(applied.hold, null, "applying a preset releases Hold");
  assert.deepEqual(applied.avoid, sel.avoid, "timed/permanent Avoids stay active");
  assert.equal(wanted(applied, call("county", 101)), false);
  assert.deepEqual(readSelection(JSON.parse(JSON.stringify(sel))), sel);
  const legacy = readSelection({ offSystems: [], offTalkgroups: [], hold: null, avoid: {} });
  assert.equal(wanted(legacy, call("county", 999)), true, "legacy open selections keep their behavior");
});

test("blocked storage keeps an exact saved selection usable in memory", () => {
  const g = globalThis as unknown as Record<string, unknown>, before = g.localStorage;
  g.localStorage = { setItem() { throw Error("full"); } };
  try {
    setAll(true, [], []);
    assert.equal(createPreset("Local only", known), null);
    assert.equal(snapshot().storageWarning, true);
    assert.equal(wanted(snapshot().sel, call("new", 101)), false);
  } finally { g.localStorage = before; }
});


test("selection changes preserve another tab's presets, and a later save merges the latest names", () => {
  const g = globalThis as unknown as Record<string, unknown>, beforeLocal = g.localStorage, beforeSession = g.sessionStorage;
  const kept = new Map<string, string>();
  const storage = { getItem: (k: string) => kept.get(k) ?? null, setItem: (k: string, v: string) => { kept.set(k, v); } };
  g.localStorage = storage; g.sessionStorage = storage;
  try {
    const external = { version: 1, presets: [{ id: "external", name: "Other tab", keys: ["county:102"] }] };
    kept.set("trp.listen.presets", JSON.stringify(external));
    setTalkgroupsOn(["county:101"], true, known);
    assert.deepEqual(JSON.parse(kept.get("trp.listen.presets")!), external);
    assert.equal(createPreset("This tab", known), null);
    assert.deepEqual(snapshot().presets.map((p) => p.name), ["Other tab", "This tab"]);
    assert.equal(JSON.parse(kept.get("trp.listen.presets")!).activePreset, undefined, "active preset stays per tab");
  } finally { g.localStorage = beforeLocal; g.sessionStorage = beforeSession; }
});
