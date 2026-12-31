// SPDX-License-Identifier: AGPL-3.0-or-later

/**
 * Deterministic Node.js unit + syntax tests for the inline script in
 * clock.html. No browser or dependencies required.
 *
 * Runs via:
 *   node clock.unit.test.mjs
 */

import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import vm from 'node:vm';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const HTML_PATH = path.resolve(__dirname, '../../../src/api/clock.html');
const html = fs.readFileSync(HTML_PATH, 'utf8');

const scripts = [...html.matchAll(/<script\b[^>]*>([\s\S]*?)<\/script\b[^>]*>/gi)].map((m) => m[1]);
const appScript = scripts.find((s) => s.includes('function classifyZone'));
assert(appScript, 'clock.html application script not found');

let passed = 0;
let failed = 0;

function runCase(label, fn) {
  try {
    fn();
    console.log(`  PASS  ${label}`);
    passed++;
  } catch (err) {
    console.error(`  FAIL  ${label}`);
    console.error(`        ${err.message}`);
    failed++;
  }
}

function extractFunction(name) {
  const start = appScript.indexOf(`function ${name}(`);
  assert.notEqual(start, -1, `function ${name} not found in clock.html`);
  const open = appScript.indexOf('{', start);
  let depth = 0;
  for (let i = open; i < appScript.length; i++) {
    if (appScript[i] === '{') depth++;
    else if (appScript[i] === '}') {
      depth--;
      if (depth === 0) return appScript.slice(start, i + 1);
    }
  }
  throw new Error(`unterminated function ${name}`);
}

function instantiate(name, sandbox) {
  const context = vm.createContext(sandbox);
  const fn = vm.runInContext(`(${extractFunction(name)})`, context);
  return { context, fn };
}

// --- Syntax check: the full inline application script must parse cleanly ---
runCase('clock.html inline script parses as valid JavaScript', () => {
  new vm.Script(appScript, { filename: 'clock.html' });
});

// --- classifyZone(): uses CFG.lo / CFG.hi with fixed 54 / 250 urgent bounds ---
runCase('classifyZone respects custom lo/hi thresholds', () => {
  const { fn: classifyZone } = instantiate('classifyZone', { CFG: { lo: 130, hi: 220 } });
  assert.equal(classifyZone(53.9), 'hypo');
  assert.equal(classifyZone(54.0), 'low');
  assert.equal(classifyZone(129.9), 'low');
  assert.equal(classifyZone(130.0), 'inrange');
  assert.equal(classifyZone(220.0), 'inrange');
  assert.equal(classifyZone(220.1), 'high');
  assert.equal(classifyZone(250.0), 'high');
  assert.equal(classifyZone(250.1), 'veryhigh');
});

runCase('classifyZone defaults keep 70/180 boundaries', () => {
  const { fn: classifyZone } = instantiate('classifyZone', { CFG: { lo: 70, hi: 180 } });
  assert.equal(classifyZone(69.9), 'low');
  assert.equal(classifyZone(70.0), 'inrange');
  assert.equal(classifyZone(180.0), 'inrange');
  assert.equal(classifyZone(180.1), 'high');
});

// --- pushHistory(): dedupes ts <= last and enforces HISTORY_MAX ---
runCase('pushHistory rejects duplicate/older timestamps and keeps the cap', () => {
  const { context, fn: pushHistory } = instantiate('pushHistory', {
    history: [],
    HISTORY_MAX: 3,
  });
  pushHistory(1000, 100);
  pushHistory(1000, 105); // duplicate timestamp
  pushHistory(999, 90); // older timestamp
  pushHistory(2000, 110);
  pushHistory(3000, 120);
  pushHistory(4000, 130);

  const points = Array.from(context.history, (p) => ({ ts: p.ts, mgdl: p.mgdl }));
  assert.deepEqual(points, [
    { ts: 2000, mgdl: 110 },
    { ts: 3000, mgdl: 120 },
    { ts: 4000, mgdl: 130 },
  ]);
});

// --- mergeHistory(): merges history+state sorted, deduped, live value wins ---
runCase('mergeHistory merges history and state timestamps without duplicates', () => {
  const { context, fn: mergeHistory } = instantiate('mergeHistory', {
    history: [{ ts: 2000, mgdl: 212 }],
    HISTORY_MAX: 10,
  });
  mergeHistory([
    { ts: 1000, mgdl: 100 },
    { ts: 2000, mgdl: 200 },
    { ts: 1500, mgdl: 150 },
    { ts: 3000, mgdl: 130 },
  ]);

  const points = Array.from(context.history, (p) => ({ ts: p.ts, mgdl: p.mgdl }));
  assert.deepEqual(points, [
    { ts: 1000, mgdl: 100 },
    { ts: 1500, mgdl: 150 },
    { ts: 2000, mgdl: 212 },
    { ts: 3000, mgdl: 130 },
  ]);
});

console.log('');
console.log(`clock unit tests: ${passed} passed, ${failed} failed`);

if (failed > 0) {
  process.exit(1);
}
