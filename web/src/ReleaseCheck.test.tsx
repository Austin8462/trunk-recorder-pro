import "./testEnv.ts";
import assert from "node:assert/strict";
import { test } from "node:test";
import { renderToString } from "react-dom/server";
import type { PlatformInfo, ReleaseCheck } from "./protocol.ts";
import { releaseBadge, releaseCheckNotice, ReleaseCheckDetails, UpdateBadge } from "./ReleaseCheck.tsx";

const stable = { id: 2, tag: "v0.6.2", version: "0.6.2", url: "https://github.com/TrunkRecorder/trunk-recorder-pro/releases/tag/v0.6.2", publishedAt: 1 };
const check = (patch: Partial<ReleaseCheck> = {}): ReleaseCheck => ({ runningVersion: "0.5.3", runningPrerelease: false, checking: false, lastAttemptAt: 900, lastSuccessAt: 900,
  freshness: "fresh", latestStable: stable, comparison: "newer", error: null, retryAfter: null, ...patch });
const platform = (c: ReleaseCheck) => ({ releaseCheck: c } as PlatformInfo);
const text = (s: string) => s.replace(/<!-- -->/g, "").replace(/<[^>]+>/g, " ").replace(/\s+/g, " ");

test("sidebar: failure changes the badge even when the release version is unchanged", () => {
  const fresh = releaseBadge(platform(check()));
  const stale = releaseBadge(platform(check({ freshness: "stale", error: { kind: "network", message: "Offline" } })));
  assert.equal(fresh!.version, stale!.version);
  assert.notDeepEqual(fresh, stale);
  assert.match(text(renderToString(<UpdateBadge badge={stale} />)), /v0.6.2 available · stale/);
  assert.match(renderToString(<UpdateBadge badge={stale} />), /title="Offline"/);
  assert.doesNotMatch(text(renderToString(<UpdateBadge badge={fresh} />)), /stale/);
  assert.equal(releaseBadge(platform(check({ comparison: "matching" }))), null);
  assert.equal(releaseBadge(platform(check({ comparison: "ahead" }))), null);
  assert.equal(releaseBadge(platform(check({ comparison: "unknown" }))), null);
  assert.equal(releaseBadge(undefined), null, "the browser recorder has no native release badge");
  assert.equal(releaseBadge({ update: stable })?.version, "0.6.2", "older recorder fallback");
});

test("release status: errors, timestamps, stale age and explicit refresh with automatic checks off", () => {
  let requests = 0;
  const props = { check: check({ freshness: "stale", lastAttemptAt: 1000, error: { kind: "incomplete", message: "Incomplete release history" } }), automatic: false, nowS: 1000, canRefresh: true, onRefresh: () => requests++ };
  const html = renderToString(<ReleaseCheckDetails {...props} />);
  for (const value of ["Stale result", "Automatic checks off", "Last known stable", "Last attempted check:", "Last successful check:", "Check failed: Incomplete release history", "Check now", "Check details"]) assert.ok(text(html).includes(value), value);
  assert.doesNotMatch(html, /disabled/);
  // Inspect the actual action, not a separate copy of its handler.
  const node = ReleaseCheckDetails(props);
  const button = node.props.children.find((n: any) => n?.type === "button");
  button.props.onClick();
  assert.equal(requests, 1);
  assert.match(text(html), /does not establish official package provenance/);
  assert.match(text(renderToString(<ReleaseCheckDetails {...props} check={check({ freshness: "stale" })} />)), /Stale result/, "age expiry without an error");
});

test("release status: active checks and server cooldowns disable refresh; listen users cannot refresh", () => {
  const props = { check: check(), automatic: true, nowS: 1000, canRefresh: true, onRefresh: () => {} };
  assert.match(renderToString(<ReleaseCheckDetails {...props} check={check({ checking: true })} />), /disabled/);
  assert.match(renderToString(<ReleaseCheckDetails {...props} check={check({ retryAfter: 1100, error: { kind: "rateLimited", message: "Rate limited" } })} />), /Retry no earlier than/);
  assert.match(renderToString(<ReleaseCheckDetails {...props} check={check({ retryAfter: 1100 })} />), /disabled/);
  assert.doesNotMatch(renderToString(<ReleaseCheckDetails {...props} check={check({ retryAfter: 1000 })} />), /disabled/);
  assert.doesNotMatch(renderToString(<ReleaseCheckDetails {...props} canRefresh={false} />), /<button/);
  const never = check({ lastAttemptAt: null, lastSuccessAt: null, latestStable: null, freshness: "never", comparison: "unknown" });
  assert.match(text(renderToString(<ReleaseCheckDetails {...props} check={never} />)), /Not checked successfully.*Last attempted check: Never.*Last successful check: Never/);
});


test("capable native badge opens Updates; older checkers retain the external GitHub link", () => {
  const rich = releaseBadge(platform(check({ history: { snapshotId: "one", releaseCount: 1, stableVersionCount: 1 } })))!;
  assert.equal(rich.url, "#/platform/updates");
  const html = renderToString(<UpdateBadge badge={rich} />);
  assert.match(html, /href="#\/platform\/updates"/); assert.doesNotMatch(html, /target="_blank"/);
  assert.equal(releaseBadge(platform(check()))!.url, stable.url);
  let reviews = 0, prevented = 0;
  const node = UpdateBadge({ badge: rich, onReview: () => reviews++ })!;
  node.props.onClick({ button: 0, preventDefault: () => prevented++ });
  node.props.onClick({ button: 0, ctrlKey: true, preventDefault: () => prevented++ });
  assert.equal(reviews, 1); assert.equal(prevented, 1, "ordinary navigation uses the app router; modified clicks keep link behavior");
});

test("release start acknowledgements cannot remain a false live progress indicator", () => {
  assert.equal(releaseCheckNotice("Checking for a stable application release…"), "Release check requested. See Platform → Updates for the result.");
  assert.equal(releaseCheckNotice("Rate limit reached; try later."), "Rate limit reached; try later.");
  assert.equal(releaseCheckNotice("Another operation completed."), "Another operation completed.");
  assert.equal(releaseCheckNotice(null), null);
});
