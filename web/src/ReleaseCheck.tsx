import type { PlatformInfo, ReleaseCheck } from "./protocol.ts";

/** Include freshness in the sidebar subscription even when the version is unchanged. */
export function releaseBadge(p: Pick<PlatformInfo, "releaseCheck" | "update"> | undefined) {
  const c = p?.releaseCheck;
  const release = c ? (c.comparison === "newer" ? c.latestStable : null) : p?.update;
  if (!release) return null;
  const stale = c?.freshness === "stale";
  return { version: release.version, url: c?.history ? "#/platform/updates" : release.url, local: !!c?.history, stale, title: c?.error?.message ?? (stale ? "Last successful check is more than a day old." : c?.history ? "Review application releases and notes" : "A newer stable release, on GitHub") };
}

export function UpdateBadge({ badge, onReview }: { badge: ReturnType<typeof releaseBadge>; onReview?: () => void }) {
  if (!badge) return null;
  return <a className="badge update" href={badge.url} target={badge.local ? undefined : "_blank"} rel={badge.local ? undefined : "noreferrer"} title={badge.title} onClick={badge.local && onReview ? (e) => {
    if (e.button === 0 && !e.metaKey && !e.ctrlKey && !e.shiftKey && !e.altKey) { e.preventDefault(); onReview(); }
  } : undefined}>
    v{badge.version} available{badge.stale ? " · stale" : ""}
  </a>;
}

export function ReleaseCheckDetails({ check: c, automatic, nowS, canRefresh, onRefresh }: {
  check: ReleaseCheck; automatic: boolean; nowS: number; canRefresh: boolean; onRefresh: () => void;
}) {
  const at = (t: number | null) => t === null ? "Never" : new Date(t * 1000).toLocaleString();
  const paused = c.retryAfter !== null && c.retryAfter > nowS;
  const comparison = {
    newer: "A newer stable release is available.", matching: "The declared version matches the latest stable release.",
    ahead: "The declared version is ahead of the latest stable release.", unknown: "Version comparison unknown.", noStable: "No eligible stable release found.",
  }[c.comparison];
  return <div className="small">
    <p><b>Application releases</b> · {c.checking ? "Checking…" : c.freshness === "never" ? "Not checked successfully" : c.freshness === "stale" ? "Stale result" : "Fresh result"}</p>
    <p>{automatic ? "Automatic checks: once a day." : "Automatic checks off."} {c.lastSuccessAt !== null && comparison}</p>
    {c.latestStable && <p>Last known stable: <a href={c.latestStable.url} target="_blank" rel="noreferrer">v{c.latestStable.version}</a></p>}
    <p>Last attempted check: {at(c.lastAttemptAt)}<br />Last successful check: {at(c.lastSuccessAt)}</p>
    {c.error && <p role="status">Check failed: {c.error.message}</p>}
    {paused && <p>Retry no earlier than {at(c.retryAfter)}.</p>}
    {canRefresh && <button type="button" disabled={c.checking || paused} onClick={onRefresh}>{c.checking ? "Checking…" : "Check now"}</button>}
    <p className="muted">Declared version: {c.runningVersion}{c.runningPrerelease ? " (prerelease)" : ""}. Version comparison does not establish official package provenance.</p>
  </div>;
}
