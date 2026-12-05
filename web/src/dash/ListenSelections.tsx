// Named listening selections use the scanner's own selection machinery.
import { useMemo, useState } from "react";
import { confirmed } from "../asking.ts";
import { applyPreset, createPreset, deletePreset, renamePreset, undoSelection, updatePreset, useListen } from "../listen.ts";
import { presetModified } from "../listenPresets.ts";

export function ListenSelections({ known, connected }: { known: string[]; connected: boolean }) {
  const l = useListen((x) => ({ presets: x.presets, active: x.activePreset, undo: x.undo, sel: x.sel, warning: x.storageWarning }));
  const [mode, setMode] = useState<"save" | "manage" | null>(null);
  const [id, setId] = useState("");
  const [name, setName] = useState("");
  const [error, setError] = useState<string | null>(null);
  const knownSet = useMemo(() => new Set(known), [known]);
  const active = l.presets.find((p) => p.id === l.active);
  const modified = active && presetModified(l.sel, active);
  const open = (next: "save" | "manage") => {
    const p = active ?? l.presets[0];
    setMode(next); setId(p?.id ?? ""); setName(next === "manage" ? (p?.name ?? "") : ""); setError(null);
  };
  const finish = (problem: string | null) => { setError(problem); if (!problem) setMode(null); };
  return <div className="listen-selections">
    <div className="row">
      <h2>Saved selections</h2><span className="spacer" />
      <button className="btn ghost small" onClick={() => open("save")} disabled={!connected || !known.length}>Save selection…</button>
      {l.presets.length > 0 && <button className="btn ghost small" onClick={() => open("manage")}>Manage…</button>}
    </div>
    {l.presets.length > 0 && <div className="filter-row">{l.presets.map((p) => <button key={p.id} className={`btn ghost small${l.active === p.id ? " on" : ""}`} aria-pressed={l.active === p.id} onClick={() => applyPreset(p.id)}>{p.name}</button>)}</div>}
    <div className="row small muted">
      {active ? <span>{active.name} · {modified ? "Modified" : "Saved"}</span> : <span>{l.presets.length ? "Custom selection" : "Save the systems and talkgroups you have selected"}</span>}
      <span className="spacer" />
      {modified && <button className="btn ghost small" onClick={() => finish(updatePreset(known))} disabled={!connected}>Update saved</button>}
      {l.undo && <button className="btn ghost small" onClick={undoSelection}>Undo selection</button>}
    </div>
    {active && active.keys.some((k) => !knownSet.has(k)) && <p className="small muted">{active.keys.filter((k) => !knownSet.has(k)).length} saved talkgroups are not currently listed; their choices are kept.</p>}
    {(l.sel.hold || Object.keys(l.sel.avoid).length > 0) && <p className="small muted">Applying a selection releases Hold. Avoided talkgroups stay avoided.</p>}
    {l.warning && <p className="small warn-text" role="status">Browser storage is unavailable or full. Changes are used in this tab but may not survive refresh.</p>}
    {mode && <form className="listen-selection-editor" onSubmit={(e) => { e.preventDefault(); finish(mode === "save" ? createPreset(name, known) : renamePreset(id, name)); }}>
      {mode === "manage" && <label>Saved selection<select value={id} onChange={(e) => { setId(e.target.value); setName(l.presets.find((p) => p.id === e.target.value)?.name ?? ""); setError(null); }}>{l.presets.map((p) => <option key={p.id} value={p.id}>{p.name}</option>)}</select></label>}
      <label>Selection name<input value={name} maxLength={64} required onChange={(e) => setName(e.target.value)} autoFocus /></label>
      <p className="small muted">Exact talkgroups · saved in this browser · new talkgroups are added manually</p>
      <div className="row">
        <button type="submit" className="btn ghost small">{mode === "save" ? "Save selection" : "Rename"}</button>
        {mode === "manage" && <button type="button" className="btn ghost small danger" onClick={async () => {
          const p = l.presets.find((p) => p.id === id);
          if (p && await confirmed({ title: `Delete “${p.name}”?`, question: "Your current listening selection stays.", action: "Delete" })) { deletePreset(id); setMode(null); setError(null); }
        }}>Delete</button>}
        <button type="button" className="btn ghost small" onClick={() => { setMode(null); setError(null); }}>Cancel</button>
      </div>
    </form>}
    {error && <p className="small warn-text" role="alert">{error}</p>}
  </div>;
}
