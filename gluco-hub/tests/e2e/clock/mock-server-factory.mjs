// SPDX-License-Identifier: AGPL-3.0-or-later

/**
 * Factory function that starts the mock server on a given port.
 * Extracted from mock-server.mjs so Playwright workers can spin up their own
 * instance without spawning a subprocess.
 *
 * Returns { server, port, control } where port is the actual bound port (which
 * may differ from the requested port if a random port was requested with 0).
 * Pass `{ auth: true }` to require the Clock View session cookie on data
 * endpoints; `control` exposes failure injection helpers for renewal tests.
 */

import http from 'node:http';
import { randomUUID } from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));

const CLOCK_HTML_PATH = path.resolve(__dirname, '../../../src/api/clock.html');

export const INGRESS_PREFIX = '/api/hassio_ingress/TESTTOKEN';

const DEFAULT_CONFIG = {
  unit: 'mgdl',
  lo: 70,
  hi: 180,
  patientLabel: null,
  pollMs: 60000,
  eink: false,
  dark: null,
  auth: false,
  sessionTtlMs: 300000,
};

function buildConfigScript(overrides = {}) {
  const cfg = { ...DEFAULT_CONFIG, ...overrides };
  const unit = JSON.stringify(cfg.unit);
  const dark = cfg.dark === null ? 'null' : cfg.dark;
  const eink = cfg.eink ? 'true' : 'false';
  const auth = cfg.auth ? 'true' : 'false';
  return `<script>window.CLOCK_CONFIG = {unit:${unit},lo:${cfg.lo},hi:${cfg.hi},patientLabel:null,pollMs:${cfg.pollMs},eink:${eink},dark:${dark},auth:${auth},sessionTtlMs:${cfg.sessionTtlMs}};</script>`;
}

function serveClockHtml(res, overrides = {}, auth = null) {
  let html;
  try {
    html = fs.readFileSync(CLOCK_HTML_PATH, 'utf8');
  } catch (err) {
    res.writeHead(500, { 'Content-Type': 'text/plain' });
    res.end(`Cannot read clock.html: ${err.message}`);
    return;
  }

  const inject = buildConfigScript({
    ...overrides,
    auth: Boolean(auth),
    sessionTtlMs: auth ? auth.sessionTtlMs : DEFAULT_CONFIG.sessionTtlMs,
  });
  const injected = html.includes('</head>')
    ? html.replace('</head>', `${inject}</head>`)
    : inject + html;

  res.writeHead(200, {
    'Content-Type': 'text/html; charset=utf-8',
    'Cache-Control': 'no-store',
  });
  res.end(injected);
}

// Shared clock so the state snapshot and newest history point carry the same
// reading timestamp, matching the real server's single-reading cache.
const MOCK_NOW = Date.now();
const STATE_TIMESTAMP = MOCK_NOW - 30_000;

function makeState() {
  return {
    value: 120,
    unit: 'mgdl',
    trend: 4,
    trend_label: 'stable',
    delta: 5,
    timestamp_ms: STATE_TIMESTAMP,
    poll_interval_ms: 60000,
    zone: 'in_range',
    patient_label: null,
    lo: 70,
    hi: 180,
  };
}

function makeHistory() {
  const base = [80, 85, 90, 95, 100, 105, 110, 115, 118, 120,
                122, 125, 120, 115, 110, 118, 122, 124, 120, 120];
  return base.map((mgdl, i) => ({
    ts: STATE_TIMESTAMP - (base.length - 1 - i) * 5 * 60 * 1000,
    mgdl,
  }));
}

function startSseStream(res, control = null, autoEvents = true) {
  res.writeHead(200, {
    'Content-Type': 'text/event-stream',
    'Cache-Control': 'no-store',
    'X-Accel-Buffering': 'no',
    'Connection': 'keep-alive',
  });

  if (control) control.sseClients.add(res);

  const send = (event, data) => {
    if (!res.writableEnded) {
      res.write(`event: ${event}\ndata: ${JSON.stringify(data)}\n\n`);
    }
  };

  // Immediate keepalive comment so the browser knows the stream is open
  res.write(': keepalive\n\n');

  // First SSE reading: hypo (45 mg/dL, SingleDown)
  const t1 = autoEvents ? setTimeout(() => {
    send('reading', {
      value: 45,
      unit: 'mgdl',
      trend: 2,
      trend_label: 'falling',
      delta: -10,
      timestamp_ms: Date.now(),
      zone: 'hypo',
    });
  }, 600) : null;

  // Second SSE reading: high (210 mg/dL, FortyFiveUp)
  const t2 = autoEvents ? setTimeout(() => {
    send('reading', {
      value: 210,
      unit: 'mgdl',
      trend: 5,
      trend_label: 'rising',
      delta: 15,
      timestamp_ms: Date.now(),
      zone: 'high',
    });
  }, 1800) : null;

  const ka = setInterval(() => {
    if (!res.writableEnded) res.write(': keepalive\n\n');
  }, 15_000);

  res.on('close', () => {
    if (t1) clearTimeout(t1);
    if (t2) clearTimeout(t2);
    clearInterval(ka);
    if (control) control.sseClients.delete(res);
  });
}

function parseQueryOverrides(searchString) {
  const params = new URLSearchParams(searchString);
  const overrides = {};
  if (params.has('lo')) overrides.lo = Number(params.get('lo'));
  if (params.has('hi')) overrides.hi = Number(params.get('hi'));
  if (params.has('eink')) overrides.eink = true;
  if (params.has('unit')) overrides.unit = params.get('unit');
  return overrides;
}

function getCookie(header, name) {
  if (!header) return null;
  for (const part of header.split(';')) {
    const idx = part.indexOf('=');
    if (idx === -1) continue;
    if (part.slice(0, idx).trim() === name) return part.slice(idx + 1).trim();
  }
  return null;
}

function sessionCookie(session) {
  return `gluco_clock=${session}; Path=/; HttpOnly; SameSite=Strict; Max-Age=300`;
}

function unauthorizedJson(res) {
  res.writeHead(401, { 'Content-Type': 'application/json', 'Cache-Control': 'no-store' });
  res.end(JSON.stringify({ error_code: 'AUTH001', message: 'missing or invalid token' }));
}

function isAuthorized(req, auth) {
  if (!auth) return true;
  if (req.headers.authorization === `Bearer ${auth.bearer}`) return true;
  const cookie = getCookie(req.headers.cookie, 'gluco_clock');
  return Boolean(cookie && auth.sessions.has(cookie));
}

function createAuth(options) {
  if (!options.auth) return null;
  const cfg = typeof options.auth === 'object' ? options.auth : {};
  return {
    bearer: cfg.bearer || 'TESTTOKEN',
    sessionTtlMs: cfg.sessionTtlMs || DEFAULT_CONFIG.sessionTtlMs,
    sessions: new Set(),
  };
}

function createControl() {
  return {
    failRenewalStatus: 502,
    failRenewalRemaining: 0,
    sseClients: new Set(),
    dropSse() {
      for (const res of this.sseClients) {
        if (!res.writableEnded) res.destroy();
      }
      this.sseClients.clear();
    },
    emitReading(data) {
      for (const res of this.sseClients) {
        if (!res.writableEnded) {
          res.write(`event: reading\ndata: ${JSON.stringify(data)}\n\n`);
        }
      }
    },
  };
}

function validateThresholds(overrides) {
  const lo = 'lo' in overrides ? overrides.lo : DEFAULT_CONFIG.lo;
  const hi = 'hi' in overrides ? overrides.hi : DEFAULT_CONFIG.hi;
  if (!Number.isFinite(lo) || lo < 20 || lo > 600) {
    return `invalid lo: ${lo} is outside the medical glucose range [20, 600] mg/dL`;
  }
  if (!Number.isFinite(hi) || hi < 20 || hi > 600) {
    return `invalid hi: ${hi} is outside the medical glucose range [20, 600] mg/dL`;
  }
  if (lo >= hi) {
    return `invalid thresholds: lo (${lo}) must be less than hi (${hi})`;
  }
  return null;
}

function handleClockRequest(relPath, req, res, queryOverrides = {}, ctx = {}) {
  const { params, auth, control, autoEvents } = ctx;
  const clean = relPath.split('?')[0];

  if (clean === '/clock' || clean === '/clock/' || clean === '/clock/state') {
    const thresholdError = validateThresholds(queryOverrides);
    if (thresholdError) {
      res.writeHead(400, { 'Content-Type': 'application/json', 'Cache-Control': 'no-store' });
      res.end(JSON.stringify({ error: thresholdError }));
      return;
    }
  }

  if (clean === '/clock' || clean === '/clock/') {
    serveClockHtml(res, queryOverrides, auth);
  } else if (clean === '/clock/session') {
    if (!auth) {
      res.writeHead(303, {
        Location: '../clock',
        'Cache-Control': 'no-store',
        'Referrer-Policy': 'no-referrer',
      });
      res.end();
      return;
    }
    if (control && control.failRenewalRemaining > 0) {
      control.failRenewalRemaining -= 1;
      res.writeHead(control.failRenewalStatus || 502, {
        'Content-Type': 'text/plain',
        'Cache-Control': 'no-store',
      });
      res.end('transient upstream error');
      return;
    }
    const token = params ? params.get('token') : null;
    if (token !== null) {
      if (token !== auth.bearer) {
        unauthorizedJson(res);
        return;
      }
      const session = randomUUID();
      auth.sessions.add(session);
      res.writeHead(303, {
        Location: '../clock',
        'Set-Cookie': sessionCookie(session),
        'Cache-Control': 'no-store',
        'Referrer-Policy': 'no-referrer',
      });
      res.end();
      return;
    }
    const cookie = getCookie(req.headers.cookie, 'gluco_clock');
    if (cookie && auth.sessions.has(cookie)) {
      const session = randomUUID();
      auth.sessions.add(session);
      res.writeHead(204, {
        'Set-Cookie': sessionCookie(session),
        'Cache-Control': 'no-store',
        'Referrer-Policy': 'no-referrer',
      });
      res.end();
      return;
    }
    unauthorizedJson(res);
  } else if (clean === '/clock/state' || clean === '/clock/history' || clean === '/clock/events') {
    if (!isAuthorized(req, auth)) {
      unauthorizedJson(res);
      return;
    }
    if (clean === '/clock/state') {
      res.writeHead(200, { 'Content-Type': 'application/json', 'Cache-Control': 'no-store' });
      res.end(JSON.stringify(makeState()));
    } else if (clean === '/clock/events') {
      startSseStream(res, control, autoEvents);
    } else {
      res.writeHead(200, { 'Content-Type': 'application/json', 'Cache-Control': 'no-store' });
      res.end(JSON.stringify(makeHistory()));
    }
  } else {
    res.writeHead(404, { 'Content-Type': 'text/plain' });
    res.end(`Not found: ${clean}`);
  }
}

/**
 * Start the mock server.
 * @param {number} port - Port to listen on (use 0 for random).
 * @param {{ auth?: boolean | { bearer?: string, sessionTtlMs?: number } }} [options]
 * @returns {Promise<{server: http.Server, port: number, control: object}>}
 */
export function createMockServer(port = 0, options = {}) {
  return new Promise((resolve, reject) => {
    const auth = createAuth(options);
    const control = createControl();
    const autoEvents = options.autoEvents !== false;
    const server = http.createServer((req, res) => {
      const urlObj = new URL(req.url, `http://localhost`);
      const pathname = urlObj.pathname;
      const queryOverrides = parseQueryOverrides(urlObj.search.slice(1));
      const ctx = { params: urlObj.searchParams, auth, control, autoEvents };

      if (pathname.startsWith(INGRESS_PREFIX)) {
        const relPath = pathname.slice(INGRESS_PREFIX.length) || '/';
        handleClockRequest(relPath, req, res, queryOverrides, ctx);
      } else {
        handleClockRequest(pathname, req, res, queryOverrides, ctx);
      }
    });

    server.on('error', reject);

    server.listen(port, '127.0.0.1', () => {
      const addr = server.address();
      resolve({ server, port: addr.port, control });
    });
  });
}
