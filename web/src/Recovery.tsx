// Wait for an authoritative greeting without starting recording or audio.
// An unavailable backend does not establish that it is booting.
import { useEffect, useState } from "react";
import { retryConnection, useSelect } from "./controller.ts";

export function Recovery() {
  const s = useSelect((x) => ({ connection: x.connection, since: x.disconnectedAt, quit: x.quit }));
  const [now, setNow] = useState(Date.now);
  useEffect(() => {
    const timer = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(timer);
  }, []);
  const seconds = Math.max(0, Math.floor((now - (s.since ?? now)) / 1000));
  const syncing = s.connection === "syncing";
  const title = s.quit ? "Trunk Recorder Pro has quit" : syncing ? "Updating dashboard…" : seconds >= 60 ? "Still waiting for recorder…" : "Waiting for recorder…";
  if (!s.quit && s.since !== null && now - s.since < 400) return <div className="app recovery-pending" role="status">Connecting to the recorder…</div>;
  return <div className="app">
    <main className="quit-screen recovery-screen">
      {s.quit ? <span className="logo" aria-hidden="true" /> : <div className="recovery-wave" aria-hidden="true">{[14, 26, 38, 50, 38, 26, 14].map((h, i) => <span key={i} style={{ height: h, animationDelay: `${i * 0.1}s` }} />)}</div>}
      <h1 role="status">{title}</h1>
      <p className="muted">{s.quit ? "Recording stopped; calls in progress were saved." : syncing ? "Connected. Receiving the recorder's current state." : "Your dashboard will return automatically when the recorder is available."}</p>
      <p className="muted small">{s.quit ? "Automatic reconnection paused" : `${seconds} s · ${syncing ? "updating" : "retrying automatically"}`}</p>
      <button className="btn ghost" onClick={retryConnection}>{s.quit ? "Reconnect" : "Retry now"}</button>
      {!s.quit && <p className="muted small">Audio stays off after reconnecting</p>}
    </main>
  </div>;
}
