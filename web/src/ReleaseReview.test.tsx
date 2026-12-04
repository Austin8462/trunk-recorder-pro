import "./testEnv.ts";
import assert from "node:assert/strict";
import { test } from "node:test";
import { renderToString } from "react-dom/server";
import type { ReleaseCheck, ReleaseEntry, ReleaseHistoryPage, ReleaseNote } from "./protocol.ts";
import { ReleaseLocalFacts, ReleaseReviewScope, ReleaseReviewModel, ReleaseRow, ReviewList, type ReviewState } from "./ReleaseReview.tsx";

const entry = (id: number): ReleaseEntry => ({ id, tag: `v1.0.${id}`, version: `1.0.${id}`, url: `https://github.com/TrunkRecorder/trunk-recorder-pro/releases/tag/v1.0.${id}`, publishedAt: 1000,
  title: "Publisher's release title", titleTruncated: false, notesTruncated: false });
const check: ReleaseCheck = { runningVersion: "1.0.0", runningPrerelease: false, checking: false, lastAttemptAt: 1000, lastSuccessAt: 1000, freshness: "fresh", latestStable: entry(3), comparison: "newer", error: null, retryAfter: null,
  history: { snapshotId: "one", releaseCount: 3, stableVersionCount: 3 } };
const page = (snapshotId = "one", entries = [entry(1)], nextCursor: string | null = "one.1"): ReleaseHistoryPage => ({ snapshotId, check: { ...check, history: { ...check.history!, snapshotId } }, scope: "intervening", entries, nextCursor, releaseCount: 3, stableVersionCount: 3 });
const result = (p: ReleaseHistoryPage) => ({ type: "releaseHistoryResult" as const, id: 1, error: null, page: p });
const note = (snapshotId = "one", releaseId = 1, body = "Source notes"): ReleaseNote => ({ snapshotId, releaseId, body, notesTruncated: false, url: entry(releaseId).url });
const text = (html: string) => html.replace(/<!-- -->/g, "").replace(/<[^>]+>/g, " ").replace(/\s+/g, " ");

test("review uses cache-only requests and preserves a pinned view when paging or notes discover a replacement", async () => {
  const calls: unknown[] = [];
  const model = new ReleaseReviewModel(async (s, cursor) => {
    calls.push([s, cursor]);
    return cursor ? { type: "releaseHistoryResult", id: 2, page: null, error: "snapshotChanged" } : result(page());
  }, async (s, id) => { calls.push([s, id]); return { type: "releaseNotesResult", id: 3, note: null, error: "snapshotChanged" }; });
  await model.reload();
  const original = model.snapshot().entries;
  await model.more();
  assert.equal(model.snapshot().entries, original);
  assert.equal(model.snapshot().changed, true);
  assert.match(model.snapshot().error!, /snapshot changed/);
  await model.expand(1);
  assert.match(model.snapshot().notes[1].error!, /snapshot changed/);
  assert.deepEqual(calls, [[undefined, undefined], ["one", "one.1"], ["one", 1]]);
});

test("review appends only the same snapshot, coalesces UI requests and caches expanded notes", async () => {
  let historyCalls = 0, noteCalls = 0;
  const model = new ReleaseReviewModel(async (_s, cursor) => { historyCalls++; return result(cursor ? page("one", [entry(2), entry(3)], null) : page()); }, async (s, id) => { noteCalls++; return { type: "releaseNotesResult", id: 1, note: note(s, id), error: null }; });
  await model.reload();
  await Promise.all([model.more(), model.more()]);
  assert.deepEqual(model.snapshot().entries.map((e) => e.id), [1, 2, 3]);
  assert.equal(historyCalls, 2);
  await Promise.all([model.expand(1), model.expand(1)]); await model.expand(1);
  assert.equal(noteCalls, 1);
  assert.equal(model.snapshot().notes[1].note!.body, "Source notes");
  await model.more(); assert.equal(historyCalls, 2, "end of UI pagination does not fetch again");
});

test("late replies after reconnect/reload cannot replace the view or attach notes from an earlier snapshot", async () => {
  let resolveHistory!: (p: ReturnType<typeof result>) => void;
  let resolveNote!: (p: { type: "releaseNotesResult"; id: number; note: ReleaseNote; error: null }) => void;
  let calls = 0;
  const model = new ReleaseReviewModel(async () => ++calls === 1 ? result(page()) : calls === 2 ? new Promise((r) => { resolveHistory = r; }) : result(page("two", [entry(3)], null)),
    () => new Promise((r) => { resolveNote = r; }));
  await model.reload();
  const notes = model.expand(1);
  const old = model.reload();
  model.disconnect(); await model.reload();
  resolveHistory(result(page("old"))); resolveNote({ type: "releaseNotesResult", id: 1, error: null, note: note() });
  await Promise.all([old, notes]);
  assert.equal(model.snapshot().page!.snapshotId, "two");
  assert.deepEqual(model.snapshot().entries.map((e) => e.id), [3]);
  assert.deepEqual(model.snapshot().notes, {});
});

test("review refuses a mismatched success page and reports timeouts without calling them the end of history", async () => {
  let calls = 0;
  const model = new ReleaseReviewModel(async () => ++calls === 1 ? result(page()) : result(page("wrong", [entry(99)], null)));
  await model.reload(); await model.more();
  assert.equal(model.snapshot().changed, true);
  assert.deepEqual(model.snapshot().entries.map((e) => e.id), [1]);
  const failed = new ReleaseReviewModel(async () => ({ type: "error", message: "no answer" }));
  await failed.reload();
  assert.match(failed.snapshot().error!, /Could not read cached releases/);
  assert.equal(failed.snapshot().page, null);
});

test("published notes retain inert HTML and complete source, with absence and truncation independent of complete scanning", () => {
  const body = '<script>alert(1)</script>\n![remote](https://evil.example/image)\n<a href="javascript:alert(1)">link</a>';
  const html = renderToString(<ReleaseRow entry={{ ...entry(1), title: "<img src=x>", notesTruncated: true }} selected state={{ loading: false, note: note("one", 1, body) }} onExpand={() => {}} />);
  assert.match(html, /&lt;script&gt;/); assert.match(html, /&lt;img src=x&gt;/);
  assert.doesNotMatch(html, /<script|<img|href="javascript:|src="https:\/\/evil/);
  assert.match(text(html), /Notes shortened.*Open release on GitHub/);
  assert.match(text(renderToString(<ReleaseRow entry={entry(1)} selected={false} state={{ loading: false, note: note("one", 1, "") }} onExpand={() => {}} />)), /No release notes published/);
  let expanded = 0;
  const row = ReleaseRow({ entry: entry(1), selected: false, onExpand: () => expanded++ });
  row.props.onToggle({ currentTarget: { open: true } }); row.props.onToggle({ currentTarget: { open: false } });
  assert.equal(expanded, 1);
});

test("review distinguishes note entries, distinct versions, incomplete first checks and unknown/ahead ranges", () => {
  const state: ReviewState = { viewId: 0, page: { ...page(), releaseCount: 4, stableVersionCount: 3 }, entries: [entry(1)], notes: {}, busy: false, changed: false, error: null };
  let html = text(renderToString(<ReviewList state={state} onMore={() => {}} onExpand={() => {}} />));
  assert.match(html, /Changes across 3 stable versions.*Complete scan.*Displayed 1 of 4 published entries.*3 distinct stable versions/);
  assert.doesNotMatch(html, /releases will be installed|Install now|Download only|Continue/);
  html = text(renderToString(<ReviewList state={{ ...state, page: { ...page(), scope: "catalogue", check: { ...check, comparison: "unknown" } } }} onMore={() => {}} onExpand={() => {}} />));
  assert.match(html, /Version range unknown/);
  html = text(renderToString(<ReviewList state={{ ...state, page: { ...page(), scope: "catalogue", check: { ...check, comparison: "ahead" } } }} onMore={() => {}} onExpand={() => {}} />));
  assert.match(html, /No downgrade is suggested/);
  html = text(renderToString(<ReviewList state={{ ...state, page: null }} onMore={() => {}} onExpand={() => {}} />));
  assert.match(html, /No complete release catalogue/); assert.doesNotMatch(html, /Complete scan/);
});

test("local facts do not turn publisher warnings or a declared version into a compatibility/provenance guarantee", () => {
  const html = text(renderToString(<ReleaseLocalFacts check={check} os="Linux" arch="aarch64" />));
  assert.match(html, /Running · declared.*1.0.0.*Linux.*aarch64.*Package provenance.*Not established.*Local compatibility.*Not assessed/);
  assert.doesNotMatch(html, /compatible|passed|verified|migration ready|Install now/i);
});


test("same-snapshot reload resets expanded rows and refetches notes without an indefinitely open loading row", async () => {
  let resolve!: (p: ReturnType<typeof result>) => void;
  let calls = 0, noteCalls = 0;
  const model = new ReleaseReviewModel(async () => ++calls === 2 ? new Promise((r) => { resolve = r; }) : result(page()),
    async (s, id) => { noteCalls++; return { type: "releaseNotesResult", id: 1, note: note(s, id), error: null }; });
  const row = () => ReviewList({ state: model.snapshot(), onMore() {}, onExpand() {} }).props.children.find((x: any) => x?.props?.className === "release-list").props.children[0];
  await model.reload(); await model.expand(1);
  const before = row().key;
  const pending = model.reload();
  assert.notEqual(row().key, before, "reloading remounts native details so open state cannot outlive cleared notes");
  assert.deepEqual(model.snapshot().notes, {});
  await model.expand(1); assert.equal(noteCalls, 1, "old-view notes cannot start during a reload");
  let expanded = 0;
  const blocked = ReleaseRow({ entry: entry(1), selected: false, disabled: row().props.disabled, onExpand: () => expanded++ });
  const target = { open: true }; blocked.props.onToggle({ currentTarget: target });
  assert.equal(target.open, false); assert.equal(expanded, 0);
  resolve(result(page())); await pending;
  assert.equal(row().props.disabled, false);
  await model.expand(1); assert.equal(noteCalls, 2);
  const connected = row().key; model.disconnect();
  assert.notEqual(row().key, connected, "disconnect also closes details before discarding their notes");
  const offline = ReviewList({ state: model.snapshot(), readable: false, onMore() {}, onExpand() {} });
  assert.match(renderToString(offline), /aria-disabled="true"/);
});

test("review explicitly identifies the current read-only capability without an install control", () => {
  const html = renderToString(<ReleaseReviewScope />);
  assert.match(text(html), /Release review only.*Application installation is not available yet/);
  assert.doesNotMatch(html, /<button/);
});
