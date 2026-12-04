import { useEffect, useState, useSyncExternalStore } from "react";
import type { ReleaseCheck, ReleaseEntry, ReleaseHistoryPage, ReleaseNote, ReleaseReadError } from "./protocol.ts";
import { can, mayEdit, releaseHistory, releaseNotes, setView, transport, updateConfig, useApp, web, type ReleaseHistoryResult, type ReleaseNotesResult } from "./controller.ts";
import { BackBar, Card, Figs, Info } from "./charts.tsx";
import { Toggle } from "./inputs.tsx";
import { ReleaseCheckDetails } from "./ReleaseCheck.tsx";
import { ReleaseNotes } from "./ReleaseNotes.tsx";

type QueryError = { type: "error"; message: string };
type NoteState = { loading: boolean; note?: ReleaseNote; error?: string };
export interface ReviewState {
  viewId: number;
  page: ReleaseHistoryPage | null;
  entries: ReleaseEntry[];
  notes: Record<number, NoteState>;
  busy: boolean;
  error: string | null;
  changed: boolean;
}
const readError = (e: ReleaseReadError | null) => e === "snapshotChanged" ? "The release snapshot changed. Reload the cached view to continue." :
  e === "unavailable" ? "No complete release snapshot is available yet." : "The cached release request was not valid. Reload the view.";

/** A view pins one snapshot. Late replies, reconnects and replaced snapshots never mix rows or notes. */
export class ReleaseReviewModel {
  private state: ReviewState = { viewId: 0, page: null, entries: [], notes: {}, busy: false, error: null, changed: false };
  private epoch = 0;
  private listeners = new Set<() => void>();
  constructor(private history = releaseHistory, private notes = releaseNotes) {}
  snapshot = () => this.state;
  subscribe = (f: () => void) => { this.listeners.add(f); return () => { this.listeners.delete(f); }; };
  private set(p: Partial<ReviewState>) { this.state = { ...this.state, ...p }; this.listeners.forEach((f) => f()); }
  disconnect() { this.epoch++; this.set({ viewId: this.epoch, busy: false, notes: {}, error: "Disconnected. Reconnect to reload cached releases." }); }
  async reload() {
    const epoch = ++this.epoch;
    this.set({ viewId: epoch, busy: true, error: null, changed: false, notes: {} });
    const r: ReleaseHistoryResult | QueryError = await this.history();
    if (epoch !== this.epoch) return;
    if (r.type !== "releaseHistoryResult" || !r.page || r.error) {
      this.set({ busy: false, error: r.type === "error" ? "Could not read cached releases. Try reloading the view." : readError(r.error), changed: r.type !== "error" && r.error === "snapshotChanged" });
      return;
    }
    this.set({ page: r.page, entries: r.page.entries, notes: {}, busy: false });
  }
  async more() {
    const { page, busy, changed } = this.state;
    if (!page?.nextCursor || busy || changed) return;
    const epoch = this.epoch;
    this.set({ busy: true, error: null });
    const r = await this.history(page.snapshotId, page.nextCursor);
    if (epoch !== this.epoch) return;
    if (r.type !== "releaseHistoryResult" || !r.page || r.error || r.page.snapshotId !== page.snapshotId) {
      this.set({ busy: false, error: r.type === "error" ? "Could not read the next cached page. Try again." : readError(r.error ?? "snapshotChanged"), changed: r.type !== "error" && (r.error === "snapshotChanged" || !!r.page && r.page.snapshotId !== page.snapshotId) });
      return;
    }
    this.set({ page: { ...page, nextCursor: r.page.nextCursor }, entries: [...this.state.entries, ...r.page.entries], busy: false });
  }
  async expand(releaseId: number) {
    const { page, notes, busy } = this.state;
    if (!page || busy || notes[releaseId]?.loading || notes[releaseId]?.note) return;
    const epoch = this.epoch;
    this.set({ notes: { ...notes, [releaseId]: { loading: true } } });
    const r: ReleaseNotesResult | QueryError = await this.notes(page.snapshotId, releaseId);
    if (epoch !== this.epoch) return;
    if (r.type !== "releaseNotesResult" || !r.note || r.error || r.note.snapshotId !== page.snapshotId || r.note.releaseId !== releaseId) {
      this.set({ notes: { ...this.state.notes, [releaseId]: { loading: false, error: r.type === "error" ? "Could not read cached notes. Close and reopen to retry." : readError(r.error ?? "snapshotChanged") } },
        changed: this.state.changed || r.type !== "error" && (r.error === "snapshotChanged" || !!r.note && r.note.snapshotId !== page.snapshotId) });
      return;
    }
    this.set({ notes: { ...this.state.notes, [releaseId]: { loading: false, note: r.note } } });
  }
}

export function ReleaseRow({ entry: e, selected, state, onExpand, disabled = false }: { entry: ReleaseEntry; selected: boolean; state?: NoteState; onExpand: () => void; disabled?: boolean }) {
  return <details className={`release-row${selected ? " release-target" : ""}`} onToggle={(event) => { if (event.currentTarget.open) { if (disabled) event.currentTarget.open = false; else onExpand(); } }}>
    <summary aria-disabled={disabled || undefined}>
      <span className="release-version">v{e.version}{selected && <span className="chip">Latest stable</span>}</span>
      <span className="release-title">{e.title || e.tag}{e.titleTruncated && <span className="muted"> · title shortened</span>}</span>
      <time dateTime={new Date(e.publishedAt * 1000).toISOString()}>{new Date(e.publishedAt * 1000).toLocaleDateString()}</time>
    </summary>
    <div className="release-body">
      {e.tag !== `v${e.version}` && <p className="small muted">Published tag: {e.tag}</p>}
      {!state || state.loading ? <p role="status">Reading cached notes…</p> : state.error ? <p role="status">{state.error}</p> : state.note && <>
        {state.note.body ? <ReleaseNotes body={state.note.body} /> : <p className="muted">No release notes published.</p>}
      </>}
      {(e.notesTruncated || state?.note?.notesTruncated) && <p className="small">Notes shortened in this view. Read the full source on GitHub.</p>}
      <a href={e.url} target="_blank" rel="noreferrer">Open release on GitHub</a>
    </div>
  </details>;
}

export function ReviewList({ state, onMore, onExpand, readable = true }: { state: ReviewState; onMore: () => void; onExpand: (id: number) => void; readable?: boolean }) {
  const p = state.page;
  if (!p) return <p className="empty">{state.busy ? "Reading cached releases…" : "No complete release catalogue to review."}</p>;
  const heading = p.scope === "intervening" ? `Changes across ${p.stableVersionCount} stable version${p.stableVersionCount === 1 ? "" : "s"}` : p.scope === "matching" ? "Published release" : p.check.comparison === "unknown" ? "Version range unknown" : "Stable release catalogue";
  return <section aria-label="Published release information">
    <div className="row"><h2 className="section-title">{heading}</h2><span className="chip">Complete scan</span>
      <Info>All pages in this bounded scan succeeded. GitHub's list is not transactional; removed historical releases cannot be recovered. Notes may be shortened separately.</Info>
    </div>
    <p className="small muted">Displayed {state.entries.length} of {p.releaseCount} published entries{p.releaseCount !== p.stableVersionCount ? ` · ${p.stableVersionCount} distinct stable versions` : ""}</p>
    {p.scope === "catalogue" && <p className="small">{p.check.comparison === "ahead" ? "Declared version is ahead of stable. No downgrade is suggested." : "Showing published stable releases without an intervening version range."}</p>}
    {state.entries.length === 0 && <p className="empty">No eligible stable releases found.</p>}
    <div className="release-list">{state.entries.map((e) => <ReleaseRow key={`${state.viewId}/${p.snapshotId}/${e.id}`} disabled={state.busy || !readable} entry={e} selected={e.id === p.check.latestStable?.id} state={state.notes[e.id]} onExpand={() => onExpand(e.id)} />)}</div>
    {p.nextCursor && <button className="btn ghost" type="button" disabled={state.busy || state.changed} onClick={onMore}>{state.busy ? "Reading…" : "Show remaining releases"}</button>}
  </section>;
}

/** Public facts already in the heartbeat; rendering this performs no local inventory. */
export function ReleaseLocalFacts({ check, os, arch }: { check?: ReleaseCheck; os?: string; arch?: string }) {
  return <Card title="This recorder">
    <Figs items={[{ k: "Running · declared", v: check?.runningVersion ?? "Unknown" }, { k: "OS", v: os ?? "Unknown" }, { k: "Architecture", v: arch ?? "Unknown" },
      { k: "Package provenance", v: "Not established" }, { k: "Local compatibility", v: "Not assessed" }]} />
    <p className="small muted">Published release notes do not establish compatibility of installed plugins, database or configuration.</p>
  </Card>;
}

export function ReleaseReviewScope() {
  return <p className="release-scope small"><span className="chip">Release review only</span> Application installation is not available yet.</p>;
}

export function ReleaseUpdates() {
  const s = useApp();
  const c = s.host?.platform.releaseCheck;
  const supported = !web && can("host") && !!c?.history;
  const [model] = useState(() => new ReleaseReviewModel());
  const state = useSyncExternalStore(model.subscribe, model.snapshot, model.snapshot);
  useEffect(() => {
    if (!supported || !s.connected) return;
    void model.reload();
    return () => model.disconnect();
  }, [model, supported, s.connected]);
  useEffect(() => {
    if (supported && s.connected && c?.history?.snapshotId && !model.snapshot().page && !model.snapshot().busy) void model.reload();
  }, [model, supported, s.connected, c?.history?.snapshotId]);
  const review = s.path[1] === "review";
  const pinned = state.page;
  const newer = !!pinned && c?.history?.snapshotId !== pinned.snapshotId;
  const check = pinned ? newer ? { ...pinned.check, freshness: "stale" as const } : c ?? pinned.check : c;
  const automatic = s.config?.monitor?.checkUpdates ?? false;
  if (web || !can("host")) return <Card title="Application updates"><p>{web ? "The browser recorder is updated by its hosting provider. Native release review is unavailable here." : "Native release information is unavailable from this recorder."}</p><a href="https://github.com/TrunkRecorder/trunk-recorder-pro/releases" target="_blank" rel="noreferrer">View releases on GitHub</a></Card>;
  return <div className="release-review">
    {review && <BackBar to="Back to updates" onBack={() => setView("platform", "updates")} />}
    <Card title={review ? "Review changes" : "Application updates"}>
      <ReleaseReviewScope />
      <Figs items={[{ k: "Running · declared", v: check?.runningVersion ?? s.version ?? "Unknown" }, { k: "Latest stable", v: check?.latestStable ? `v${check.latestStable.version}` : check?.comparison === "noStable" || check?.history?.releaseCount === 0 ? "None" : "Unknown" }, { k: "Channel", v: "Stable" }]} />
      {check ? <ReleaseCheckDetails check={{ ...check, checking: c?.checking ?? check.checking, retryAfter: c?.retryAfter ?? check.retryAfter }} automatic={automatic} nowS={s.host?.t ?? 0} canRefresh={mayEdit() && s.connected} onRefresh={() => transport.send({ type: "checkUpdate" })} /> :
        <p className="muted">This recorder does not report detailed release checks. <a href="https://github.com/TrunkRecorder/trunk-recorder-pro/releases" target="_blank" rel="noreferrer">View releases on GitHub</a></p>}
      {c && mayEdit() && s.config?.monitor && <Toggle label="Automatically check for updates" hint="GitHub, once a day" checked={automatic} onChange={(on) => updateConfig((x) => { if (x.monitor) x.monitor.checkUpdates = on; })} />}
      <div className="row">
        {!review && supported && !!pinned?.releaseCount && <button className="btn" onClick={() => setView("platform", "updates", "review")}>Review changes</button>}
        {supported && <button className="btn ghost" disabled={state.busy || !s.connected} onClick={() => void model.reload()}>Reload cached view</button>}
        {check?.latestStable && <a href={check.latestStable.url} target="_blank" rel="noreferrer">Open release on GitHub</a>}
      </div>
      {newer && <p role="status" className="small">The recorder reports a different snapshot. This view keeps its original information until you reload it.</p>}
      {pinned?.check.lastSuccessAt != null && <p className="small muted">View checked: {new Date(pinned.check.lastSuccessAt * 1000).toLocaleString()}</p>}
      {state.error && <p role="status">{state.error}</p>}
      {!supported && c && <p className="muted">Cached release review is not supported by this recorder. Use the GitHub release link.</p>}
    </Card>
    {supported && <ReviewList state={state} readable={s.connected} onMore={() => { if (s.connected) void model.more(); }} onExpand={(id) => { if (s.connected) void model.expand(id); }} />}
    {review && <ReleaseLocalFacts check={check} os={s.host?.platform.os} arch={s.host?.platform.arch} />}
  </div>;
}
