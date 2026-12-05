import "./testEnv.ts";
import assert from "node:assert/strict";
import { test } from "node:test";
import { renderToString } from "react-dom/server";
import { App } from "./App.tsx";
import { LivePlayer } from "../../docs/api/client.js";
import { asking } from "./asking.ts";
import { defaultConfig } from "./config.ts";
import { currentConnection, nameUnit, quitApp, retryConnection, setListen, setView, snapshot, transport, updateConfig } from "./controller.ts";
import { setFeed, useListen } from "./listen.ts";
import type { ToRecorder } from "./protocol.ts";

function hello() {
  transport.onConnection(true);
  transport.onMessage({ type: "config", config: defaultConfig(), version: 1 });
  transport.onMessage({ type: "state", phase: "idle", error: null, ended: false, restartNeeded: false });
  transport.onMessage({ type: "hello", version: "test", platform: "test", api: 1, access: "control", surveyBands: [], capabilities: ["service"] });
}
function feed() {
  let on = true;
  function Probe() { on = useListen((s) => s.feed); return null; }
  renderToString(<Probe />);
  return on;
}

test("service shutdown recovers on hello; explicit and legacy Quit wait for manual reconnection", (t) => {
  t.mock.timers.enable({ apis: ["Date"], now: 1_000_000 });
  hello();
  setView("listen");
  setFeed(true);
  transport.onMessage({ type: "quit", reconnect: true });
  assert.equal(snapshot().quit, false);
  assert.equal(snapshot().connection, "waiting");
  assert.equal(feed(), false);
  t.mock.timers.tick(1000);
  assert.match(renderToString(<App />), /Waiting for recorder…/);
  t.mock.timers.tick(60_000);
  assert.match(renderToString(<App />), /Still waiting for recorder…/);
  transport.onConnection(true);
  assert.match(renderToString(<App />), /Updating dashboard…/);
  hello();
  assert.equal(snapshot().connection, "ready");
  assert.equal(snapshot().view, "listen");
  for (const message of [{ type: "quit" as const, reconnect: false }, { type: "quit" as const }]) {
    transport.onMessage(message);
    assert.equal(snapshot().quit, true);
    assert.match(renderToString(<App />), /Automatic reconnection paused/);
    retryConnection();
    assert.equal(snapshot().quit, false);
    hello();
  }
});

test("recovery clears pending writes and listening intent, then accepts authoritative config without replay", (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  t.mock.method(LivePlayer.prototype, "resume", () => Promise.resolve());
  const send = transport.send;
  const sent: ToRecorder[] = [];
  transport.send = (m) => void sent.push(m);
  try {
    hello();
    setListen(true);
    updateConfig((c) => { c.server.autoStart = true; });
    nameUnit("county", 7, "Unconfirmed");
    sent.length = 0;
    transport.onConnection(false);
    // A draft's unmount commit during recovery must not create a fresh timer.
    updateConfig((c) => { c.server.autoStart = true; });
    nameUnit("county", 8, "Unmounted draft");
    hello();
    t.mock.timers.tick(1000);
    assert.equal(snapshot().listen, false);
    assert.equal(snapshot().config!.server.autoStart, false);
    assert.equal(snapshot().saveStatus, "failed");
    assert.doesNotMatch(JSON.stringify(sent), /setConfig|setUnitName|"type":"start"|"type":"quit"|"on":true/);
  } finally { transport.send = send; }
});


test("old confirmation and local-file completions cannot act after reconnect", async () => {
  const send = transport.send;
  const sent: ToRecorder[] = [];
  transport.send = (m) => void sent.push(m);
  try {
    hello();
    transport.onMessage({ type: "state", phase: "running", error: null, ended: false, restartNeeded: false });
    const quit = quitApp();
    assert.ok(asking(), "Quit waits for a decision");
    const current = currentConnection();
    let finish!: () => void;
    const file = new Promise<void>((resolve) => { finish = resolve; }).then(() => {
      if (current()) nameUnit("county", 9, "Old file result");
    });
    transport.onConnection(false);
    const offline = currentConnection();
    assert.equal(asking(), null, "old confirmation was cancelled");
    hello();
    assert.equal(offline(), false, "work started offline cannot become current later");
    finish();
    await Promise.all([quit, file]);
    assert.equal(current(), false);
    assert.equal(currentConnection()(), true, "a new action may use the new connection");
    assert.ok(!sent.some((m) => m.type === "quit" || m.type === "setUnitName"));
  } finally { transport.send = send; }
});
