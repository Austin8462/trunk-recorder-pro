// Page destinations keep native browser gestures and use the same encoded
// addresses as in-place routing. `npm test`.
import "./testEnv.ts";
import assert from "node:assert/strict";
import { test } from "node:test";
import type { MouseEvent } from "react";
import { renderToString } from "react-dom/server";
import { PageLink } from "./PageLink.tsx";
import { setView, snapshot, transport, viewHref } from "./controller.ts";

function click(props: Parameters<typeof PageLink>[0], overrides: Partial<MouseEvent<HTMLAnchorElement>> = {}) {
  let prevented = false;
  const e = { button: 0, ctrlKey: false, metaKey: false, shiftKey: false, altKey: false,
    get defaultPrevented() { return prevented; }, preventDefault() { prevented = true; }, ...overrides } as MouseEvent<HTMLAnchorElement>;
  PageLink(props).props.onClick(e);
  return prevented;
}

test("page links encode each path segment, retaining a real address for a new tab or copied link", () => {
  assert.equal(viewHref("plugin", "a/b #?"), "#/plugin/a%2Fb%20%23%3F");
  assert.match(renderToString(<PageLink view="radio" path={["county", "tg", 101]}>Fire</PageLink>), /href="#\/radio\/county\/tg\/101"/);
});

test("an ordinary click routes in place without sending recorder commands; modified clicks stay with the browser", () => {
  const send = transport.send;
  const sent: unknown[] = [];
  transport.send = (m) => void sent.push(m);
  try {
    for (const gesture of [{ ctrlKey: true }, { metaKey: true }, { shiftKey: true }, { altKey: true }, { button: 1 }, { button: 2 }, { defaultPrevented: true }]) {
      setView("overview");
      assert.equal(click({ view: "listen" }, gesture), false);
      assert.equal(snapshot().view, "overview", JSON.stringify(gesture));
    }
    assert.equal(click({ view: "radio", path: ["county", "tg", 101] }), true);
    assert.equal(snapshot().view, "radio");
    assert.deepEqual(snapshot().path, ["county", "tg", "101"]);
    assert.deepEqual(sent, [], "navigation does not start recording or audio");
  } finally { transport.send = send; }
});

test("a target, download or cancelled click is not intercepted", () => {
  for (const props of [{ target: "_blank" }, { target: "another-frame" }, { download: "page" }, { onClick: (e: MouseEvent<HTMLAnchorElement>) => e.preventDefault() }]) {
    setView("overview");
    click({ view: "listen", ...props });
    assert.equal(snapshot().view, "overview");
  }
  assert.equal(click({ view: "listen", target: "_self" }), true);
});
