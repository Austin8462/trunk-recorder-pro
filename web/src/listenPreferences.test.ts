import assert from "node:assert/strict";
import { test } from "node:test";
import { listenPreferences, readListenPreferences, rememberListenPreferences } from "./listenPreferences.ts";
import { readListenStorage } from "./listenStorage.ts";

test("Listen preferences validate stored values and separate browser preferences from per-tab views", () => {
  assert.deepEqual(readListenPreferences(null, null), { onlySelected: true, onlySignals: false, tab: "calls", callsSearch: "", talkgroupsSearch: "" });
  assert.deepEqual(readListenPreferences({ onlySelected: false, onlySignals: true }, { tab: "talkgroups", callsSearch: "EMS", talkgroupsSearch: "Fire" }), { onlySelected: false, onlySignals: true, tab: "talkgroups", callsSearch: "EMS", talkgroupsSearch: "Fire" });
  const invalid = readListenPreferences({ onlySelected: "false", onlySignals: 1 }, { tab: "other", callsSearch: 9, talkgroupsSearch: "a".repeat(5000) });
  assert.equal(invalid.onlySelected, true);
  assert.equal(invalid.tab, "calls");
  assert.equal(invalid.callsSearch, "");
  assert.equal(invalid.talkgroupsSearch.length, 1000);
});

test("search changes do not overwrite another tab's checkbox defaults; blocked/corrupt storage remains usable", () => {
  const g = globalThis as unknown as Record<string, unknown>;
  const oldLocal = g.localStorage, oldSession = g.sessionStorage;
  const local = new Map<string, string>(), session = new Map<string, string>();
  const storage = (m: Map<string, string>) => ({ getItem: (k: string) => m.get(k) ?? null, setItem: (k: string, v: string) => { m.set(k, v); } });
  g.localStorage = storage(local); g.sessionStorage = storage(session);
  try {
    rememberListenPreferences({ onlySelected: false });
    const kept = local.get("trp.listen.preferences");
    rememberListenPreferences({ callsSearch: "EMS", tab: "talkgroups" });
    assert.equal(local.get("trp.listen.preferences"), kept);
    assert.equal(JSON.parse(session.get("trp.listen.view")!).callsSearch, "EMS");
    assert.equal(JSON.parse(session.get("trp.listen.view")!).onlySelected, undefined);
    g.localStorage = { getItem() { throw Error("blocked"); }, setItem() { throw Error("blocked"); } };
    rememberListenPreferences({ onlySelected: true });
    assert.equal(listenPreferences().onlySelected, true);
    assert.equal(readListenStorage("localStorage", "x"), null);
    session.set("bad", "{");
    assert.equal(readListenStorage("sessionStorage", "bad"), null);
    session.set("large", '"' + "x".repeat(1_000_000) + '"');
    assert.equal(readListenStorage("sessionStorage", "large"), null);
  } finally { g.localStorage = oldLocal; g.sessionStorage = oldSession; }
});
