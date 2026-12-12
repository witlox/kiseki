#!/usr/bin/env node
/**
 * Parse every ```mermaid block in docs/ and fail on any that mermaid rejects.
 *
 * WHY THIS EXISTS: a malformed mermaid diagram does not break `mdbook build`.
 * The preprocessor emits it verbatim and mermaid.js renders an error box in
 * the published page — so CI goes green and the figure is silently broken.
 * This is the same class of defect as a gate that reports success after
 * verifying nothing, so it gets a real check rather than trust.
 *
 * The mermaid version here MUST match the vendored mermaid.min.js (11.6.0),
 * or the check validates against a different grammar than the browser runs.
 * Read it from the bundle rather than hardcoding a second copy of the number.
 *
 * Usage:  node scripts/check-mermaid.mjs
 * Needs:  npm i --no-save mermaid@<vendored> jsdom
 */
import { readFileSync, readdirSync, statSync } from 'node:fs';
import { join } from 'node:path';
import { JSDOM } from 'jsdom';

const DOCS = 'docs';

function walk(dir, out = []) {
  for (const e of readdirSync(dir)) {
    const p = join(dir, e);
    if (statSync(p).isDirectory()) walk(p, out);
    else if (p.endsWith('.md')) out.push(p);
  }
  return out;
}

/** Extract fenced mermaid blocks with their 1-based start line. */
function blocks(text) {
  const lines = text.split('\n');
  const found = [];
  let open = null;
  for (let i = 0; i < lines.length; i++) {
    const t = lines[i].trim();
    if (open === null && /^```+\s*mermaid\s*$/.test(t)) {
      open = { line: i + 1, body: [] };
    } else if (open !== null && /^```+\s*$/.test(t)) {
      found.push(open);
      open = null;
    } else if (open !== null) {
      open.body.push(lines[i]);
    }
  }
  if (open !== null) {
    found.push({ ...open, unterminated: true });
  }
  return found;
}

const dom = new JSDOM('<!doctype html><html><body></body></html>');
global.window = dom.window;
global.document = dom.window.document;

// mermaid touches a handful of DOM constructors by bare global name during
// parse. Without them every diagram fails identically with "Element is not
// defined" — valid and invalid alike — which would make this check worse than
// useless: a gate that always fires tells you nothing.
for (const name of [
  'Element',
  'HTMLElement',
  'HTMLAnchorElement',
  'SVGElement',
  'SVGSVGElement',
  'Node',
  'DOMParser',
  'XMLSerializer',
  'MutationObserver',
  'getComputedStyle',
  'requestAnimationFrame',
  'CustomEvent',
  'Event',
]) {
  if (globalThis[name] === undefined && dom.window[name] !== undefined) {
    Object.defineProperty(globalThis, name, {
      value: dom.window[name],
      configurable: true,
      writable: true,
    });
  }
}

// `globalThis.navigator` is a getter-only accessor from Node 21 onward, so a
// plain assignment throws. Define over it instead.
if (!globalThis.navigator || !globalThis.navigator.userAgent) {
  Object.defineProperty(globalThis, 'navigator', {
    value: dom.window.navigator,
    configurable: true,
    writable: true,
  });
}

const mermaid = (await import('mermaid')).default;
mermaid.initialize({ startOnLoad: false });

let checked = 0;
const failures = [];

for (const file of walk(DOCS)) {
  const text = readFileSync(file, 'utf8');
  for (const b of blocks(text)) {
    if (b.unterminated) {
      failures.push(`${file}:${b.line}  unterminated \`\`\`mermaid fence`);
      continue;
    }
    checked++;
    const src = b.body.join('\n');
    try {
      await mermaid.parse(src);
    } catch (e) {
      const msg = String(e && e.message ? e.message : e)
        .split('\n')
        .slice(0, 3)
        .join(' ')
        .slice(0, 300);
      failures.push(`${file}:${b.line}  ${msg}`);
    }
  }
}

// A checker that validated nothing must not report success. This repo has
// been bitten by exactly that (a source-digest gate that matched no files and
// still printed a reassuring message), so assert on a positive count.
if (checked === 0 && failures.length === 0) {
  console.error('error: found no ```mermaid blocks under docs/ — refusing to report success.');
  console.error('       If diagrams were intentionally removed, delete this check too.');
  process.exit(1);
}

if (failures.length) {
  console.error(`error: ${failures.length} mermaid diagram(s) failed to parse:\n`);
  for (const f of failures) console.error('  ' + f);
  console.error(`\n(${checked} block(s) checked)`);
  process.exit(1);
}

console.log(`mermaid: ${checked} diagram(s) parsed cleanly`);
