import "./testEnv.ts";
import assert from "node:assert/strict";
import { test } from "node:test";
import { renderToPipeableStream } from "react-dom/server";
import { PassThrough } from "node:stream";
import { ReleaseNotes, releaseNoteLink } from "./ReleaseNotes.tsx";

const render = (body: string): Promise<string> => new Promise((resolve, reject) => {
  let html = ""; const out = new PassThrough();
  out.on("data", (chunk) => { html += chunk.toString(); }); out.on("end", () => resolve(html)); out.on("error", reject);
  const stream = renderToPipeableStream(<ReleaseNotes body={body} />, { onAllReady() { stream.pipe(out); }, onError: reject });
});
const formatted = async (body: string) => (await render(body)).split('<details class="release-source">')[0];

test("notes format publisher headings, nested lists, emphasis, code and explicit HTTPS links", async () => {
  const html = await formatted('# Upgrade notes\n\n**Update plugins** before proceeding.\n\n- One\n  - Nested *detail*\n\n1. First\n2. Second\n\nUse `plugin update`.\n\n```sh\ntrunk-pro --version\n```\n\n[Source](https://github.com/TrunkRecorder/trunk-recorder-pro/releases)');
  assert.match(html, /<h4>Upgrade notes<\/h4>/); assert.match(html, /<strong>Update plugins<\/strong>/);
  assert.match(html, /<ul>[\s\S]*<ul>[\s\S]*<em>detail<\/em>/); assert.match(html, /<ol>/);
  assert.match(html, /<code>plugin update<\/code>/); assert.match(html, /<pre><code class="language-sh"/);
  assert.match(html, /href="https:\/\/github.com\/TrunkRecorder\/trunk-recorder-pro\/releases" target="_blank" rel="noopener noreferrer"/);
});

test("HTML and images stay inert; Markdown links cannot introduce executable URLs", async () => {
  const body = '<script>alert(1)</script>\n\n<img src="https://evil.example/pixel" onerror="alert(1)">\n\n![Tracking image](https://evil.example/track)\n\n[bad](javascript:alert%281%29) [encoded](jav&#x61;script:alert%281%29) [data](data:text/html,attack) [relative](//evil.example/)';
  const html = await render(body);
  assert.doesNotMatch(html, /<script|<img|<iframe|href="(?:javascript:|data:|\/\/)/);
  assert.match(html, /&lt;script&gt;/); assert.match(html.replace(/<!-- -->/g, ""), /Image: Tracking image/);
  assert.doesNotMatch(await formatted(body), /href=/);
  assert.match(html, /View Markdown source/);
  for (const url of ['javascript:alert(1)', 'JaVaScRiPt:alert(1)', 'data:text/html,x', '//evil.example', '/relative', 'https://user:pass@evil.example', 'https://good.example\n/attack', 'https:\\evil.example', 'file:///etc/passwd', 'https://']) assert.equal(releaseNoteLink(url), undefined, url);
  assert.equal(releaseNoteLink('https://example.com/path?q=one#anchor'), 'https://example.com/path?q=one#anchor');
});

test("long notes start with an accessible preview, retain the complete cached source and identify UI collapsing", async () => {
  const body = '**Important**\n\n'+('A useful published change.\n'.repeat(150))+'END-OF-CACHED-NOTES';
  const html = await render(body), preview = await formatted(body);
  assert.match(preview, /Notes preview/); assert.match(preview, /aria-expanded="false" aria-controls="[^"]+"/);
  assert.match(preview, /Show full notes/); assert.doesNotMatch(preview, /END-OF-CACHED-NOTES/);
  assert.match(html, /END-OF-CACHED-NOTES/); assert.doesNotMatch(html, /Notes shortened/);
});

test("pathological formatting and nonconforming oversized notes fall back with explicit limits", async () => {
  const deep = '> '.repeat(40)+'Depth limit';
  assert.match(await formatted(deep), /Complex formatting omitted/);
  assert.match(await formatted('['.repeat(1500)), /Formatting omitted/);
  assert.match(await render('z'.repeat(70000)), /Source exceeds this display/);
  const unicode = await render('Change 🚓 é 日本語'); assert.match(unicode, /Change 🚓 é 日本語/);
  assert.doesNotMatch(await formatted('Short **note**'), /Show full notes/);
});
