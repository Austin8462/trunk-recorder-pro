import { Component, lazy, Suspense, useId, useMemo, useState, type ReactNode } from "react";
import type { Components } from "react-markdown";

// Load the formatter only when a release note is opened, not on every dashboard.
const Markdown = lazy(() => import("react-markdown"));

const PREVIEW = 1200, SOURCE_LIMIT = 64 << 10, FORMAT_LIMIT = 32 << 10;
type NoteNode = { type: string; value?: string; children?: NoteNode[] };

/** Publisher links are navigation only: no relative, credential-bearing or executable URLs. */
export function releaseNoteLink(value: string): string | undefined {
  if (!/^https:\/\//i.test(value) || /[\\\u0000-\u0020\u007f]/.test(value)) return;
  try { const url = new URL(value); if (url.protocol === "https:" && url.hostname && !url.username && !url.password) return url.href; } catch { /* Invalid source links stay text. */ }
}

// This is a conservative work budget, not a Markdown parser. The maintained
// parser handles syntax; oversized/delimiter-heavy input stays available as source.
function mayFormat(body: string) {
  return body.length <= FORMAT_LIMIT && body.split("\n").length <= 1000 && (body.match(/[<>[\]*_]/g)?.length ?? 0) <= 1024;
}
function limitTree() {
  return (tree: NoteNode) => {
    const pending = [{ node: tree, depth: 0 }]; let count = 0;
    while (pending.length) {
      const { node, depth } = pending.pop()!;
      if (++count > 4096 || depth > 24) {
        tree.children = [{ type: "paragraph", children: [{ type: "text", value: "Complex formatting omitted. Use View Markdown source below for the complete cached text." }] }];
        return;
      }
      for (const child of node.children ?? []) pending.push({ node: child, depth: depth + 1 });
    }
  };
}
const components: Components = {
  a: ({ href, children }) => href ? <a href={href} target="_blank" rel="noopener noreferrer">{children}</a> : <span>{children}</span>,
  img: ({ alt }) => <span className="muted">[Image{alt ? `: ${alt}` : ""}]</span>,
  h1: ({ children }) => <h4>{children}</h4>, h2: ({ children }) => <h4>{children}</h4>, h3: ({ children }) => <h4>{children}</h4>,
  h4: ({ children }) => <h5>{children}</h5>, h5: ({ children }) => <h6>{children}</h6>,
};
class NotesBoundary extends Component<{ children: ReactNode; body: string }, { failed: boolean }> {
  state = { failed: false };
  static getDerivedStateFromError() { return { failed: true }; }
  componentDidUpdate(previous: { body: string }) { if (previous.body !== this.props.body && this.state.failed) this.setState({ failed: false }); }
  render() { return this.state.failed ? <p>Could not format these notes. Use View Markdown source below.</p> : this.props.children; }
}

/** Format bounded cached notes without HTML execution, automatic images or remote parsing. */
export function ReleaseNotes({ body }: { body: string }) {
  const [expanded, setExpanded] = useState(false), id = useId();
  const source = body.slice(0, SOURCE_LIMIT).replace(/[\uD800-\uDBFF]$/, ""), long = source.length > PREVIEW;
  const preview = useMemo(() => {
    if (!long) return source;
    const end = source.lastIndexOf("\n", PREVIEW);
    return source.slice(0, end > PREVIEW / 2 ? end : PREVIEW).replace(/[\uD800-\uDBFF]$/, "");
  }, [source, long]);
  const shown = long && !expanded ? preview : source;
  const formatted = useMemo(() => mayFormat(shown) ? <Markdown remarkPlugins={[limitTree]} components={components}
    urlTransform={(url, key) => key === "href" ? releaseNoteLink(url) : undefined}>{shown}</Markdown> :
    <p>Formatting omitted for this large or complex note. Use View Markdown source below.</p>, [shown]);
  return <div className="release-note-view">
    {long && <div className="row release-note-tools"><span className="small muted">{expanded ? "Full cached notes" : "Notes preview"}</span>
      <button className="btn ghost small" type="button" aria-expanded={expanded} aria-controls={id} onClick={() => setExpanded(!expanded)}>{expanded ? "Show less" : "Show full notes"}</button>
    </div>}
    <div className="release-notes" id={id}><NotesBoundary body={shown}><Suspense fallback={<p role="status">Formatting cached notes…</p>}>{formatted}</Suspense></NotesBoundary></div>
    <details className="release-source"><summary>View Markdown source</summary><pre>{source}</pre></details>
    {source.length !== body.length && <p className="small">Source exceeds this display's limit. Open the original release on GitHub.</p>}
  </div>;
}
