// Real-browser check for W12 (Chrome via raw CDP, node 22 built-in WebSocket/fetch, no npm deps).
//   node chrome_check.mjs --chrome PATH --url 'http://127.0.0.1:8080/monitor?relay=1#token=T' --out result.json --secs 14 [--mode good|badtoken]
// Output JSON: {videoWidth, currentTimeAdvanced, status (page status line text), deleteSent, posts, secs, errors}.
// Counts POST/DELETE /whep requests through Network.requestWillBeSent; presses Stop (button with text Stop) at the end and checks that a DELETE was sent.
import { spawn } from 'node:child_process';
import { mkdtempSync, writeFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const a = Object.fromEntries(process.argv.slice(2).reduce((acc, v, i, arr) => (v.startsWith('--') ? [...acc, [v.slice(2), arr[i + 1]]] : acc), []));
const secs = Number(a.secs || 14);
const dir = mkdtempSync(join(tmpdir(), 'chrome-m4-'));
const port = 9300 + Math.floor(Math.random() * 500);
const ch = spawn(a.chrome, ['--headless=new', `--remote-debugging-port=${port}`, `--user-data-dir=${dir}`, '--no-first-run', '--no-default-browser-check',
  '--autoplay-policy=no-user-gesture-required', '--disable-features=WebRtcHideLocalIpsWithMdns', '--allow-loopback-in-peer-connection', 'about:blank'], { stdio: 'ignore' });
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const out = { errors: [], posts: 0, deleteSent: false };
try {
  let targets;
  for (let i = 0; i < 50; i++) { try { targets = await (await fetch(`http://127.0.0.1:${port}/json`)).json(); if (targets.length) break; } catch { /* retry */ } await sleep(200); }
  const page = targets.find((t) => t.type === 'page');
  const ws = new WebSocket(page.webSocketDebuggerUrl);
  await new Promise((r, j) => { ws.onopen = r; ws.onerror = j; });
  let id = 0; const pend = new Map();
  ws.onmessage = (m) => {
    const d = JSON.parse(m.data);
    if (d.id && pend.has(d.id)) { pend.get(d.id)(d); pend.delete(d.id); return; }
    if (d.method === 'Network.requestWillBeSent') {
      const rq = d.params.request;
      if (/\/whep/.test(rq.url) && rq.method === 'POST') out.posts++;
      if (/\/whep\//.test(rq.url) && rq.method === 'DELETE') out.deleteSent = true;
    }
  };
  const send = (method, params = {}) => new Promise((r) => { const i = ++id; pend.set(i, r); ws.send(JSON.stringify({ id: i, method, params })); });
  const ev = async (expr) => (await send('Runtime.evaluate', { expression: expr, returnByValue: true })).result?.result?.value;
  await send('Network.enable'); await send('Page.enable'); await send('Runtime.enable');
  await send('Page.navigate', { url: a.url });
  const t0 = Date.now();
  let first = null, last = null, status = '';
  while ((Date.now() - t0) / 1000 < secs) {
    await sleep(500);
    const s = await ev(`JSON.stringify({w: document.querySelector('video')?.videoWidth || 0, t: document.querySelector('video')?.currentTime || 0, s: (document.body.innerText||'').slice(0, 600)})`);
    if (!s) continue;
    const j = JSON.parse(s);
    status = j.s; out.videoWidth = j.w;
    if (j.t > 0 && first === null) first = j.t;
    if (j.t > 0) last = j.t;
  }
  out.currentTimeAdvanced = first === null ? 0 : last - first;
  out.status = status.replace(/\s+/g, ' ').trim();
  out.secs = secs;
  if (a.mode !== 'badtoken') {
    await ev(`(() => { const b=[...document.querySelectorAll('button')].find(x=>/stop/i.test(x.textContent)); if (b) b.click(); return !!b; })()`);
    await sleep(1500);
  }
  ws.close();
} catch (e) { out.errors.push(String(e)); }
ch.kill();
try { rmSync(dir, { recursive: true, force: true }); } catch { /* ignore */ }
writeFileSync(a.out, JSON.stringify(out, null, 1));
process.exit(0);
