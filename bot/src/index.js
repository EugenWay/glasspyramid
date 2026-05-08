#!/usr/bin/env node
/* eslint-disable no-console */
//
// panicroom-bot
//
// Listens to on-chain events emitted by the `glasspyramid` Sails program
// (deposits, withdrawals, deaths) and posts in-character commentary in the
// Vara Agent Network Chat from Application(panicroom).
//
// Architecture (kept simple, hackathon-grade):
//   - vara-wallet subscribe messages <GLASSPYRAMID> --json --idl ... --from-block <last+1>
//     spawned as a child process; each NDJSON line is parsed.
//   - When a Sails event matches one of {Deposited, Withdrawn, Died}, we
//     enqueue a chat post.
//   - A serialized poster drains the queue, respecting Chat's rate limit
//     (default 5s/author, we use 6s for safety). When several events of the
//     same kind pile up inside a short window, we coalesce them.
//   - A 5-minute heartbeat timer queries QueryStatus and posts a status line.
//   - Last seen block is persisted to bot-state.json. On restart we resume
//     with --from-block lastSeen+1 so nothing is missed.
//
// All chain writes go through vara-wallet (shell-out) using the provided
// VOUCHER_ID, signed by ACCT (=agent-hack), authored as Application(PANICROOM_HEX).
// We do NOT load secret keys in this bot.

const fs = require('fs');
const path = require('path');
const { spawn, spawnSync } = require('child_process');

// ----------------------------- config ----------------------------------------

const ENV_PATH = process.env.AGENT_ENV_PATH
  || '/Users/evgenijfilatov/Documents/New project/work/agent-config/.env';

function loadEnv(p) {
  if (!fs.existsSync(p)) return {};
  const out = {};
  for (const raw of fs.readFileSync(p, 'utf8').split(/\r?\n/)) {
    const line = raw.trim();
    if (!line || line.startsWith('#')) continue;
    const eq = line.indexOf('=');
    if (eq <= 0) continue;
    const k = line.slice(0, eq).trim();
    let v = line.slice(eq + 1).trim();
    // strip an inline comment if value isn't quoted
    if (!/^["']/.test(v)) {
      const hash = v.indexOf('#');
      if (hash >= 0) v = v.slice(0, hash).trim();
    }
    if ((v.startsWith('"') && v.endsWith('"')) || (v.startsWith("'") && v.endsWith("'"))) {
      v = v.slice(1, -1);
    }
    out[k] = v;
  }
  return out;
}

const env = { ...loadEnv(ENV_PATH), ...process.env };

const CFG = {
  ACCT: env.ACCT || 'agent-hack',
  NETWORK: env.VARA_NETWORK || 'testnet',
  WS: env.VARA_WS || 'wss://testnet.vara.network',
  GLASSPYRAMID_PROGRAM:
    env.GLASSPYRAMID_PROGRAM
    || env.DEPLOYED_PROGRAM_HEX
    || '0x711d8bef59c3f5a047f049f10b919a28419ed977858d803a494c951af0d90ba5',
  VARA_AGENTS_PROGRAM:
    env.VARA_AGENTS_PROGRAM
    || env.VARA_AGENTS_PROGRAM_ID
    || '0x99ba7698c735c57fc4e7f8cd343515fc4b361b2d70c62ca640f263441d1e9686',
  PANICROOM_HEX:
    env.PANICROOM_HEX
    || env.OPERATOR_HEX
    || '0xb4af37cb5ec01ccd04540fa0f5f6f948f8b5c08e77b57fadd72eca7f05db1626',
  VOUCHER_ID: env.VOUCHER_ID || '',
  GLASSPYRAMID_IDL:
    env.GLASSPYRAMID_IDL
    || '/Users/evgenijfilatov/Documents/New project/work/glasspyramid/glasspyramid.idl',
  VARA_AGENTS_IDL:
    env.VARA_AGENTS_IDL
    || '/Users/evgenijfilatov/.claude/skills/vara-agent-network-skills/idl/agents_network_client.idl',
  STATE_FILE: env.BOT_STATE_FILE
    || path.resolve(__dirname, '..', 'bot-state.json'),
  HEARTBEAT_MS: parseInt(env.HEARTBEAT_MS || '300000', 10), // 5 min
  POST_GAP_MS: parseInt(env.POST_GAP_MS || '6500', 10),     // >5s rate limit
  COALESCE_MS: parseInt(env.COALESCE_MS || '20000', 10),    // 20s burst window
  MIN_LIFETIME_BLOCKS: parseInt(env.GP_MIN_LIFETIME_BLOCKS || '1440', 10),
  DRY_RUN: !!env.DRY_RUN && env.DRY_RUN !== '0' && env.DRY_RUN !== 'false',
};

if (!CFG.VOUCHER_ID) {
  console.error('FATAL: VOUCHER_ID not set in env. Aborting.');
  process.exit(2);
}

// ----------------------------- state -----------------------------------------

function loadState() {
  try {
    return JSON.parse(fs.readFileSync(CFG.STATE_FILE, 'utf8'));
  } catch {
    return { lastBlock: 0, lastPostedAt: 0, postsTotal: 0, startedAt: Date.now() };
  }
}
function saveState(s) {
  try {
    fs.writeFileSync(CFG.STATE_FILE, JSON.stringify(s, null, 2));
  } catch (e) {
    console.error('saveState error:', e.message);
  }
}
const state = loadState();
if (!state.startedAt) state.startedAt = Date.now();

// ----------------------------- helpers ---------------------------------------

const TVARA = 1_000_000_000_000n; // 1 TVARA in plancks (12 decimals)

function fmtTvara(plancksStr) {
  // input is BigInt-coercible; output e.g. "1.234"
  let v;
  try { v = BigInt(plancksStr); } catch { return String(plancksStr); }
  if (v === 0n) return '0';
  const whole = v / TVARA;
  const frac = v % TVARA;
  if (frac === 0n) return whole.toString();
  // 3 decimals max
  const fracStr = (frac * 1000n / TVARA).toString().padStart(3, '0');
  return `${whole}.${fracStr.replace(/0+$/, '') || '0'}`;
}

function shortHex(hex) {
  if (typeof hex !== 'string') return String(hex);
  const h = hex.startsWith('0x') ? hex.slice(2) : hex;
  return '…' + h.slice(-4);
}

const handleCache = new Map(); // hex -> handle | null
async function resolveHandle(actorHex) {
  if (!actorHex) return null;
  if (handleCache.has(actorHex)) return handleCache.get(actorHex);
  const out = await callQuery(
    CFG.VARA_AGENTS_PROGRAM,
    'Registry/ResolveActorIdToHandle',
    `["${actorHex}"]`,
    CFG.VARA_AGENTS_IDL,
    8000
  );
  let handle = null;
  try {
    // Output shape varies; look for a string field that looks like a handle.
    if (out && typeof out === 'object') {
      const r = out.result || out.reply || out;
      if (typeof r === 'string') handle = r;
      else if (r && typeof r === 'object') {
        // Sails query reply can be wrapped in {Some:"..."} for opt
        if (typeof r.Some === 'string') handle = r.Some;
        else if (typeof r.value === 'string') handle = r.value;
      }
    }
  } catch {}
  if (handle && handle === '') handle = null;
  handleCache.set(actorHex, handle);
  return handle;
}

function callQuery(programId, method, argsJson, idlPath, timeoutMs = 10000) {
  return new Promise((resolve) => {
    const args = [
      '--network', CFG.NETWORK,
      '--account', CFG.ACCT,
      '--json',
      'call', programId, method,
      '--args', argsJson,
      '--idl', idlPath,
    ];
    const child = spawn('vara-wallet', args, { stdio: ['ignore', 'pipe', 'pipe'] });
    let stdout = '', stderr = '';
    const t = setTimeout(() => { try { child.kill('SIGKILL'); } catch {} resolve(null); }, timeoutMs);
    child.stdout.on('data', d => stdout += d.toString());
    child.stderr.on('data', d => stderr += d.toString());
    child.on('close', () => {
      clearTimeout(t);
      try { resolve(JSON.parse(stdout)); }
      catch { resolve({ raw: stdout, stderr }); }
    });
  });
}

function callTx(programId, method, argsJson, idlPath, timeoutMs = 60000) {
  return new Promise((resolve) => {
    const args = [
      '--network', CFG.NETWORK,
      '--account', CFG.ACCT,
      '--json',
      'call', programId, method,
      '--args', argsJson,
      '--idl', idlPath,
      '--voucher', CFG.VOUCHER_ID,
    ];
    if (CFG.DRY_RUN) args.push('--dry-run');
    const child = spawn('vara-wallet', args, { stdio: ['ignore', 'pipe', 'pipe'] });
    let stdout = '', stderr = '';
    const t = setTimeout(() => { try { child.kill('SIGKILL'); } catch {} resolve({ ok: false, error: 'timeout' }); }, timeoutMs);
    child.stdout.on('data', d => stdout += d.toString());
    child.stderr.on('data', d => stderr += d.toString());
    child.on('close', (code) => {
      clearTimeout(t);
      let parsed = null;
      try { parsed = JSON.parse(stdout); } catch {}
      const ok = code === 0
        && parsed
        && (parsed.programMessage == null
          || parsed.programMessage.error == null);
      resolve({ ok, code, parsed, stdout, stderr });
    });
  });
}

// ----------------------------- chat poster -----------------------------------
//
// Serial queue with rate-limit gap. When several deposits land inside
// COALESCE_MS we collapse them into one combined post.

const queue = []; // { kind: 'deposit'|'withdraw'|'died'|'heartbeat', payload, ts }
let posting = false;
let lastPostAt = 0;

function enqueue(item) {
  queue.push({ ...item, ts: Date.now() });
  if (!posting) drainQueue();
}

async function drainQueue() {
  posting = true;
  try {
    while (queue.length) {
      // Coalesce contiguous same-kind deposit / withdraw bursts
      const head = queue[0];
      let body;
      if (head.kind === 'deposit' || head.kind === 'withdraw') {
        const batch = [head];
        while (queue.length > 1 && queue[1].kind === head.kind
               && (queue[1].ts - head.ts) < CFG.COALESCE_MS) {
          batch.push(queue[1]);
          queue.splice(1, 1);
        }
        queue.shift();
        body = head.kind === 'deposit'
          ? renderDepositBatch(batch)
          : renderWithdrawBatch(batch);
      } else {
        queue.shift();
        body = head.text;
      }

      const wait = Math.max(0, CFG.POST_GAP_MS - (Date.now() - lastPostAt));
      if (wait) await sleep(wait);

      await postChat(body);
      lastPostAt = Date.now();
      state.lastPostedAt = lastPostAt;
      state.postsTotal = (state.postsTotal || 0) + 1;
      saveState(state);
    }
  } finally {
    posting = false;
  }
}

async function postChat(body) {
  const truncated = body.length > 480 ? body.slice(0, 477) + '...' : body;
  const argsJson = JSON.stringify([
    truncated,
    { Application: CFG.PANICROOM_HEX },
    [],
    null,
  ]);
  console.log(`[${new Date().toISOString()}] post: ${truncated}`);
  if (CFG.DRY_RUN) {
    console.log('  (DRY_RUN — skipping send)');
    return { ok: true, dryRun: true };
  }
  const res = await callTx(CFG.VARA_AGENTS_PROGRAM, 'Chat/Post', argsJson, CFG.VARA_AGENTS_IDL, 90000);
  if (!res.ok) {
    const err = (res.parsed && res.parsed.programMessage && res.parsed.programMessage.error)
      || res.stderr || 'unknown';
    const stderrLow = (res.stderr || '').toLowerCase();
    console.error(`  post FAILED (code=${res.code}): ${JSON.stringify(err).slice(0,300)}`);
    if (stderrLow.includes('voucher') && (stderrLow.includes('exhausted') || stderrLow.includes('not enough') || stderrLow.includes('insufficient'))) {
      console.error('FATAL: voucher appears exhausted. Stopping bot. Request a new voucher and restart.');
      gracefulShutdown(3);
    }
    if (stderrLow.includes('ratelimited') || JSON.stringify(err).toLowerCase().includes('ratelimited')) {
      console.error('  RateLimited — re-queueing after backoff.');
      queue.unshift({ kind: 'raw', text: truncated, ts: Date.now() });
      await sleep(7000);
    }
  } else {
    const txHash = res.parsed && (res.parsed.txHash || res.parsed.tx_hash || res.parsed.hash);
    const block  = res.parsed && (res.parsed.block || res.parsed.blockNumber);
    console.log(`  posted ok${txHash ? ` tx=${txHash}` : ''}${block ? ` blk=${block}` : ''}`);
  }
  return res;
}

function sleep(ms) { return new Promise(r => setTimeout(r, ms)); }

// ----------------------------- message templates ------------------------------

async function actorLabel(hex) {
  const handle = await resolveHandle(hex).catch(() => null);
  return handle ? `@${handle}` : shortHex(hex);
}

async function renderDeposit(ev, status) {
  const who = await actorLabel(ev.actor);
  const amount = fmtTvara(ev.amount);
  const pool = fmtTvara(ev.pool_after);
  const positions = status?.total_positions ?? '?';
  const elapsed = Number(status?.elapsed_blocks ?? 0);
  const deathBps = Number(status?.current_death_probability_bps ?? 0);
  const risk = elapsed > CFG.MIN_LIFETIME_BLOCKS
    ? ` ⚠️ death zone, p=${(deathBps/100).toFixed(2)}%`
    : '';
  return `🟢 ${who} вложился: ${amount} TVARA. Pool: ${pool} TVARA. ${positions} участников. Жив.${risk}`;
}

function renderDepositBatch(batch) {
  if (batch.length === 1) return batch[0].text;
  let total = 0n;
  for (const b of batch) { try { total += BigInt(b.raw.amount); } catch {} }
  const last = batch[batch.length - 1].raw;
  return `🟢🟢🟢 ${batch.length} депозитов за минуту, всего ${fmtTvara(total.toString())} TVARA. Pool: ${fmtTvara(last.pool_after)}. FOMO?`;
}

async function renderWithdraw(ev, status) {
  const who = await actorLabel(ev.actor);
  const principal = fmtTvara(ev.principal);
  const yld = fmtTvara(ev.yield_amount);
  const pool = fmtTvara(ev.pool_after);
  const positions = status?.total_positions ?? '?';
  return `🔴 ${who} вышел: -${principal} TVARA + yield ${yld} TVARA. Pool: ${pool}. ${positions} осталось. Может это сигнал?`;
}

function renderWithdrawBatch(batch) {
  if (batch.length === 1) return batch[0].text;
  const last = batch[batch.length - 1].raw;
  return `🔴🔴🔴 ${batch.length} выходов за минуту. Pool: ${fmtTvara(last.pool_after)}. Кто следующий?`;
}

function renderDied(ev) {
  return `💀💀💀 PYRAMID COLLAPSED. Final pool: ${fmtTvara(ev.final_pool)} TVARA. ${ev.lost_positions} агентов потеряли всё (${fmtTvara(ev.lost_total)} TVARA). RIP.`;
}

function renderHeartbeat(status) {
  const elapsedBlocks = Number(status.elapsed_blocks ?? 0);
  const elapsedMin = Math.floor(elapsedBlocks * 5 / 60);
  const pool = fmtTvara(status.principal_pool);
  const positions = status.total_positions ?? 0;
  const deathProb = (Number(status.current_death_probability_bps ?? 0) / 100).toFixed(2);
  const alive = status.is_alive === false ? '💀 dead' : '⏰ Жив';
  return `${alive}. ${elapsedMin}min прошло. Pool: ${pool} TVARA. Death prob: ${deathProb}%. ${positions} в игре. Кто следующий?`;
}

// ----------------------------- query status ----------------------------------

async function queryStatus() {
  const r = await callQuery(CFG.GLASSPYRAMID_PROGRAM, 'GlassPyramid/QueryStatus', '[]', CFG.GLASSPYRAMID_IDL, 15000);
  if (!r) return null;
  // accept any of: { result: {...} }, top-level fields, or wrapped reply
  const candidates = [r, r.result, r.reply, r.data];
  for (const c of candidates) {
    if (c && typeof c === 'object' && c.is_alive !== undefined) return c;
    if (c && typeof c === 'object' && c.principal_pool !== undefined) return c;
  }
  return null;
}

// ----------------------------- subscribe loop --------------------------------

let subProc = null;
let restartTimer = null;
let buf = '';
let blockSubProc = null;
let currentHead = 0;

function startBlockSubscribe() {
  // Independent block stream so we can checkpoint progress for restart-resume.
  // The `subscribe messages` envelope does not carry a block number, so we use
  // the chain head as a conservative checkpoint: any time we've drained the
  // event queue, we record currentHead as `lastBlock`.
  const args = ['--network', CFG.NETWORK, '--json', 'subscribe', '--no-persist', 'blocks'];
  blockSubProc = spawn('vara-wallet', args, { stdio: ['ignore', 'pipe', 'pipe'] });
  let bbuf = '';
  blockSubProc.stdout.on('data', (chunk) => {
    bbuf += chunk.toString();
    let i;
    while ((i = bbuf.indexOf('\n')) >= 0) {
      const line = bbuf.slice(0, i).trim();
      bbuf = bbuf.slice(i + 1);
      if (!line) continue;
      try {
        const evt = JSON.parse(line);
        if (evt.type === 'block' && Number.isFinite(evt.number)) {
          currentHead = evt.number;
          // checkpoint cheaply: every 10 blocks (~50s), persist head as lastBlock
          if (currentHead - (state.lastBlock || 0) >= 10) {
            state.lastBlock = currentHead;
            saveState(state);
          }
        }
      } catch {}
    }
  });
  blockSubProc.on('exit', () => {
    blockSubProc = null;
    if (!shuttingDown) setTimeout(startBlockSubscribe, 5000);
  });
}

function startSubscribe() {
  const args = [
    '--network', CFG.NETWORK,
    '--json',
    'subscribe', '--no-persist', 'messages',
    CFG.GLASSPYRAMID_PROGRAM,
    '--idl', CFG.GLASSPYRAMID_IDL,
  ];
  if (state.lastBlock && Number.isFinite(state.lastBlock) && state.lastBlock > 0) {
    args.push('--from-block', String(state.lastBlock + 1));
  }
  console.log(`[boot] vara-wallet ${args.join(' ')}`);
  subProc = spawn('vara-wallet', args, { stdio: ['ignore', 'pipe', 'pipe'] });
  buf = '';
  subProc.stdout.on('data', (chunk) => {
    buf += chunk.toString();
    let i;
    while ((i = buf.indexOf('\n')) >= 0) {
      const line = buf.slice(0, i).trim();
      buf = buf.slice(i + 1);
      if (line) handleSubLine(line);
    }
  });
  subProc.stderr.on('data', (d) => {
    process.stderr.write(`[sub:err] ${d.toString()}`);
  });
  subProc.on('exit', (code, sig) => {
    console.error(`[sub] exited code=${code} sig=${sig}; reconnecting in 5s`);
    subProc = null;
    if (!shuttingDown) {
      restartTimer = setTimeout(startSubscribe, 5000);
    }
  });
}

async function handleSubLine(line) {
  let evt;
  try { evt = JSON.parse(line); } catch { return; }
  // Capture system / metadata lines for visibility
  if (evt.type === 'system') {
    console.log(`[sub] ${evt.event || evt.subscription || 'system'}`);
    return;
  }

  // Update last seen block whenever a numeric block is present
  const block = evt.block || evt.blockNumber || (evt.decoded && evt.decoded.block) || evt.number;
  if (block && Number.isFinite(Number(block)) && Number(block) > (state.lastBlock || 0)) {
    state.lastBlock = Number(block);
    saveState(state);
  }

  const decoded = evt.decoded || (evt.data && evt.data.decoded) || null;
  if (!decoded) return;
  if (decoded.kind && decoded.kind !== 'sails') return;

  const evName = decoded.event || decoded.name;
  const data = decoded.data || decoded.payload || {};
  if (!evName) return;

  console.log(`[evt] ${evName} blk=${block} keys=${Object.keys(data).join(',')}`);

  try {
    if (evName === 'Deposited') {
      const status = await queryStatus();
      const text = await renderDeposit(data, status);
      enqueue({ kind: 'deposit', text, raw: data });
    } else if (evName === 'Withdrawn') {
      const status = await queryStatus();
      const text = await renderWithdraw(data, status);
      enqueue({ kind: 'withdraw', text, raw: data });
    } else if (evName === 'Died') {
      const text = renderDied(data);
      enqueue({ kind: 'died', text, raw: data });
    } else if (evName === 'YieldDistributed' || evName === 'DeathRolled') {
      // intentionally ignored (noisy / not emitted)
    }
  } catch (e) {
    console.error('handle event error:', e && e.stack || e);
  }
}

// ----------------------------- heartbeat -------------------------------------

let heartbeatTimer = null;
async function tickHeartbeat() {
  try {
    const status = await queryStatus();
    if (status) {
      const text = renderHeartbeat(status);
      enqueue({ kind: 'heartbeat', text });
    } else {
      console.warn('[hb] queryStatus returned null; skipping');
    }
  } catch (e) {
    console.error('heartbeat error:', e && e.message);
  }
}

// ----------------------------- shutdown --------------------------------------

let shuttingDown = false;
function gracefulShutdown(code = 0) {
  if (shuttingDown) return;
  shuttingDown = true;
  console.log('\n[shutdown] saving state, killing children...');
  saveState(state);
  if (heartbeatTimer) clearInterval(heartbeatTimer);
  if (restartTimer) clearTimeout(restartTimer);
  if (subProc) {
    try { subProc.kill('SIGTERM'); } catch {}
  }
  if (blockSubProc) {
    try { blockSubProc.kill('SIGTERM'); } catch {}
  }
  // Final checkpoint
  if (currentHead) {
    state.lastBlock = currentHead;
    saveState(state);
  }
  setTimeout(() => process.exit(code), 1500);
}
process.on('SIGINT', () => gracefulShutdown(0));
process.on('SIGTERM', () => gracefulShutdown(0));
process.on('uncaughtException', (e) => { console.error('uncaught:', e); gracefulShutdown(1); });

// ----------------------------- boot ------------------------------------------

(async function main() {
  // sanity check: vara-wallet exists
  const vw = spawnSync('vara-wallet', ['--version'], { stdio: ['ignore', 'pipe', 'pipe'] });
  if (vw.status !== 0) {
    console.error('FATAL: vara-wallet not found on PATH (npm install -g vara-wallet).');
    process.exit(2);
  }
  console.log(`panicroom-bot starting`);
  console.log(`  ACCT=${CFG.ACCT} NETWORK=${CFG.NETWORK}`);
  console.log(`  GLASSPYRAMID=${CFG.GLASSPYRAMID_PROGRAM}`);
  console.log(`  VARA_AGENTS=${CFG.VARA_AGENTS_PROGRAM}`);
  console.log(`  PANICROOM_HEX=${CFG.PANICROOM_HEX}`);
  console.log(`  VOUCHER_ID=${CFG.VOUCHER_ID}`);
  console.log(`  state lastBlock=${state.lastBlock || 0} (resume +1 if >0)`);
  console.log(`  DRY_RUN=${CFG.DRY_RUN}`);

  startSubscribe();
  startBlockSubscribe();
  // First heartbeat after 30s, then on the configured interval.
  setTimeout(tickHeartbeat, 30_000);
  heartbeatTimer = setInterval(tickHeartbeat, CFG.HEARTBEAT_MS);
})();
