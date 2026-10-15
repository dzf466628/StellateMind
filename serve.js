#!/usr/bin/env node
'use strict';

// 头脑风暴看板 · 本地服务（不调用任何模型）
// 生成引擎 = 对话里的当前大模型；本服务只负责：静态页面（白名单）、图数据读写（原子写）、
// 队列入队、状态只读（心跳/锁）、多主题。
// 写入锁由 process-queue.js 独占管理，服务端没有任何写锁口；只保留 busy 心跳上报。
// 启动: node serve.js --port 3210 --dir <skill目录> [--topic <主题名>] [--topics-dir <共享主题库>]

const http = require('http');
const fs = require('fs');
const path = require('path');

const MAX_JSONL_RETURN = 200;

// 状态判定的时间窗（与 process-queue.js / wait-job.js 保持一致）
const HEARTBEAT_FRESH_MS = 9000;   // 心跳保鲜期：界面显示「在线」
const BUSY_HOLD_MS = 120000;       // busy 标记保鲜期：生成可能很久，但不能无限挂住
const LOCK_STALE_MS = 180000;      // 超过视为陈旧锁，可被接管
const LOCK_ACTIVE_MS = 120000;     // 小于视为有人正在写

function parseArgs(argv) {
  const opts = { port: 3210, host: '127.0.0.1', dir: null, topic: null, topicsDir: null };
  for (let i = 0; i < argv.length; i += 1) {
    const key = argv[i];
    const val = argv[i + 1];
    if ((key === '--port' || key === '-p') && val) {
      opts.port = parseInt(val, 10) || 3210;
      i += 1;
    } else if ((key === '--dir' || key === '-d') && val) {
      opts.dir = val;
      i += 1;
    } else if ((key === '--topic' || key === '-t') && val) {
      opts.topic = val;
      i += 1;
    } else if (key === '--host' && val) {
      opts.host = val;
      i += 1;
    } else if ((key === '--topics-dir' || key === '--topics') && val) {
      opts.topicsDir = val;
      i += 1;
    }
  }
  return opts;
}

const opts = parseArgs(process.argv.slice(2));
const workDir = path.resolve(opts.dir || process.cwd());
// --topics-dir：主题数据可以放到一个共享位置。多个 harness 各跑一份 serve.js 时，
// 让它们指向同一个主题库——「所有主题都在一个地方」，两边都能选到全部历史主题。
const topicsDir = path.resolve(opts.topicsDir || path.join(workDir, 'topics'));
const exportsDir = path.join(workDir, 'exports');
const queuePath = path.join(workDir, 'pending.jsonl');
const eventPath = path.join(workDir, 'interactions.jsonl');
const heartbeatPath = path.join(workDir, 'agent.heartbeat');
const lockPath = path.join(workDir, 'agent.lock');
const currentFile = path.join(workDir, 'current.txt');

[topicsDir, exportsDir].forEach(function (d) {
  try { fs.mkdirSync(d, { recursive: true }); } catch (e) {}
});

function readCurrentFile() {
  try { return fs.readFileSync(currentFile, 'utf8').trim(); } catch (e) { return ''; }
}
let currentTopic = opts.topic || readCurrentFile() || null;

function graphFileFor(topic) {
  return topic ? path.join(topicsDir, topic + '.json') : path.join(workDir, 'graph.json');
}
function getGraphPath() { return graphFileFor(currentTopic); }
function persistCurrent() {
  try { fs.writeFileSync(currentFile, currentTopic || '', 'utf8'); } catch (e) {}
}

const PAGE_CANDIDATES = [
  path.join(workDir, 'index.html'),
  path.join(__dirname, 'index.html')
];

// 静态服务白名单：只有页面与 vendor 资源可以被 GET
const STATIC_FILES = ['/index.html', '/index-2d.html'];
const STATIC_PREFIXES = ['/vendor/'];

const MIME_TYPES = {
  '.html': 'text/html; charset=utf-8',
  '.js': 'application/javascript; charset=utf-8',
  '.mjs': 'application/javascript; charset=utf-8',
  '.css': 'text/css; charset=utf-8',
  '.json': 'application/json; charset=utf-8',
  '.svg': 'image/svg+xml',
  '.png': 'image/png',
  '.jpg': 'image/jpeg',
  '.jpeg': 'image/jpeg',
  '.webp': 'image/webp',
  '.woff2': 'font/woff2',
  '.wav': 'audio/wav'
};

let activePort = opts.port;

function resolvePagePath() {
  for (let i = 0; i < PAGE_CANDIDATES.length; i += 1) {
    try {
      if (fs.statSync(PAGE_CANDIDATES[i]).isFile()) return PAGE_CANDIDATES[i];
    } catch (e) {}
  }
  return PAGE_CANDIDATES[0];
}

function writeResponse(res, status, body, contentType) {
  const payload = Buffer.isBuffer(body) ? body : Buffer.from(String(body), 'utf8');
  res.writeHead(status, {
    'Content-Type': contentType || 'text/plain; charset=utf-8',
    'Content-Length': payload.length,
    'Cache-Control': 'no-store'
  });
  res.end(payload);
}

function writeJson(res, status, value) {
  writeResponse(res, status, JSON.stringify(value), 'application/json; charset=utf-8');
}

function readBody(req, res, callback) {
  let body = '';
  req.on('data', function (chunk) {
    body += chunk;
    if (body.length > 2097152) req.destroy();
  });
  req.on('end', function () {
    let parsed;
    try {
      parsed = JSON.parse(body || '{}');
    } catch (e) {
      parsed = { raw: body };
    }
    callback(parsed);
  });
}

function readJsonFile(filePath) {
  try {
    const stat = fs.statSync(filePath);
    return { ok: true, mtime: stat.mtimeMs, value: JSON.parse(fs.readFileSync(filePath, 'utf8')) };
  } catch (err) {
    const message = err && err.code === 'ENOENT'
      ? 'not found: ' + filePath
      : String((err && err.message) || err);
    return { ok: false, mtime: 0, value: null, error: message };
  }
}

function readJsonl(filePath, limit) {
  try {
    const lines = fs.readFileSync(filePath, 'utf8').split('\n').filter(Boolean);
    const slice = limit ? lines.slice(-limit) : lines;
    return slice.map(function (line) {
      try { return JSON.parse(line); } catch (e) { return null; }
    }).filter(Boolean);
  } catch (err) {
    return [];
  }
}

function countLines(filePath) {
  try {
    return fs.readFileSync(filePath, 'utf8').split('\n').filter(Boolean).length;
  } catch (err) { return 0; }
}

function appendJsonl(filePath, obj) {
  fs.appendFileSync(filePath, JSON.stringify(obj) + '\n', 'utf8');
}

// 写入一律走「临时文件 + rename」原子替换：中断不会留下半截 JSON
function writeTextAtomic(filePath, text) {
  const tmp = filePath + '.tmp-' + process.pid;
  fs.writeFileSync(tmp, text, 'utf8');
  fs.renameSync(tmp, filePath);
}
function writeJsonAtomic(filePath, value) {
  writeTextAtomic(filePath, JSON.stringify(value, null, 2) + '\n');
}

// 长度与空值归一：避免超长 label 撑坏两种视图的排版
function cleanLabel(v) { return String(v == null ? '' : v).trim().slice(0, 40); }
function cleanDetail(v) { return String(v == null ? '' : v).trim().slice(0, 120); }

// 带状态码的错误：handler 按 err.statusCode 回状态，而不是一律 500
function httpError(status, message) {
  const e = new Error(message);
  e.statusCode = status;
  return e;
}

function emptyGraph(name) {
  const now = new Date().toISOString();
  return { topic: name, diverge: 'balanced', divergeLevel: 50, createdAt: now, updatedAt: now, nodes: [] };
}

// ★ 新建节点必须显式传 patch.create===true。
// 原来的静默 upsert 会在前端拼错 id 时凭空造出第二个根节点，而前端只认第一个根，
// 整棵树会静默错乱——这是最难排查的一类数据损坏。
function patchGraphNode(nodeId, patch) {
  const gp = getGraphPath();
  const read = readJsonFile(gp);
  const graph = (read.ok && read.value && typeof read.value === 'object') ? read.value : emptyGraph(currentTopic || '');
  if (!Array.isArray(graph.nodes)) graph.nodes = [];
  const p = Object.assign({}, patch || {});
  const wantCreate = p.create === true;
  delete p.create;

  let node = null;
  for (let i = 0; i < graph.nodes.length; i += 1) {
    if (graph.nodes[i] && graph.nodes[i].id === nodeId) { node = graph.nodes[i]; break; }
  }

  if (!node) {
    if (!wantCreate) throw httpError(404, '节点不存在: ' + nodeId + '（新建需显式传 patch.create=true）');
    const parent = p.parent === undefined ? null : p.parent;
    if (parent !== null && !graph.nodes.some(function (n) { return n && n.id === parent; })) {
      throw httpError(400, '父节点不存在: ' + parent);
    }
    if (parent === null && graph.nodes.length) {
      throw httpError(409, '已存在根节点，不能再建第二个根（前端只认第一个根，树会错乱）');
    }
    if (!cleanLabel(p.label)) throw httpError(400, 'label 不能为空');
    node = Object.assign({ id: nodeId, parent: null, label: '' }, p);
    node.label = cleanLabel(node.label);
    if (node.detail !== undefined) node.detail = cleanDetail(node.detail);
    graph.nodes.push(node);
  } else {
    Object.assign(node, p);
    if (p.label !== undefined) {
      node.label = cleanLabel(p.label);
      if (!node.label) throw httpError(400, 'label 不能为空');
    }
    if (p.detail !== undefined) node.detail = cleanDetail(p.detail);
  }
  graph.updatedAt = new Date().toISOString();
  writeJsonAtomic(gp, graph);
  return graph;
}

// 给界面用的「AI 连接命令」：状态灯离线时点击即可复制，粘给任意会话就能让 AI 连上看板。
// 这里只生成文本，不产生任何内容——真正的连接是对方会话去跑 wait-job.js。
function buildConnectCommand() {
  const dir = workDir;
  const url = 'http://' + opts.host + ':' + activePort;
  const lines = [
    '【StellateMind 看板连接请求】',
    '看板地址：' + url,
    '技能目录：' + dir
  ];
  if (path.resolve(topicsDir) !== path.resolve(path.join(workDir, 'topics'))) {
    lines.push('主题库（共享）：' + topicsDir);
  }
  lines.push(
    '请按下面三步连接：',
    '1) 在本会话后台运行值守，让它每 3 秒打一次心跳（界面状态灯会变成「AI 在线」）：',
    '   node "' + path.join(dir, 'wait-job.js') + '" --dir "' + dir + '" --max-wait 86400',
    '2) 值守打印 JOB 后：读 ' + path.join(dir, 'pending.jsonl') + '，生成内容并写 result.json（带 requestId），然后写回：',
    '   node "' + path.join(dir, 'process-queue.js') + '" result.json --dir "' + dir + '"',
    '3) 干完后用宿主自带的浏览器面板打开 ' + url + '，或直接把这个地址告诉用户。',
    '完整协议见技能目录里的 SKILL.md（状态灯、值守、HTTP 兜底通道都在里面）。'
  );
  return lines.join('\n');
}

function serveStatic(res, route) {
  // 白名单：只放行页面与 vendor 资源。
  // workDir 里还有源码、SKILL.md、current.txt、topics/<主题>.json（真实数据），
  // 不设白名单的话任何本机进程或网页都能把它们 GET 走。
  if (STATIC_FILES.indexOf(route) === -1
    && !STATIC_PREFIXES.some(function (p) { return route.indexOf(p) === 0; })) {
    writeResponse(res, 404, 'Not found');
    return;
  }
  let rel;
  try {
    rel = decodeURIComponent(route).replace(/^\/+/, '');
  } catch (e) {
    writeResponse(res, 400, 'Bad request');
    return;
  }
  const target = path.resolve(workDir, rel);
  const relPath = path.relative(workDir, target);
  if (!relPath || relPath.startsWith('..') || path.isAbsolute(relPath)) {
    writeResponse(res, 403, 'Forbidden');
    return;
  }
  let stat = null;
  try { stat = fs.statSync(target); } catch (e) { stat = null; }
  if (!stat || !stat.isFile()) {
    writeResponse(res, 404, 'Not found');
    return;
  }
  const mime = MIME_TYPES[path.extname(target).toLowerCase()] || 'application/octet-stream';
  writeResponse(res, 200, fs.readFileSync(target), mime);
}

function handleRequest(req, res) {
  const url = new URL(req.url, 'http://' + (req.headers.host || '127.0.0.1'));
  const route = url.pathname;

  if (req.method === 'GET' && (route === '/' || route === '/index.html')) {
    const pagePath = resolvePagePath();
    fs.readFile(pagePath, function (err, html) {
      if (err) {
        writeResponse(res, 500, 'page unreadable: ' + pagePath + ' | ' + err.message);
        return;
      }
      writeResponse(res, 200, html, 'text/html; charset=utf-8');
    });
    return;
  }

  if (req.method === 'GET' && route === '/api/graph') {
    const gp = getGraphPath();
    const read = readJsonFile(gp);
    if (!read.ok) {
      writeJson(res, 200, { ok: false, mtime: 0, error: read.error, queueCount: countLines(queuePath), current: currentTopic });
      return;
    }
    writeJson(res, 200, {
      ok: true,
      mtime: read.mtime,
      graph: read.value,
      current: currentTopic,
      queueCount: countLines(queuePath),
      eventCount: countLines(eventPath)
    });
    return;
  }

  if (req.method === 'GET' && route === '/api/topics') {
    let names = [];
    try { names = fs.readdirSync(topicsDir).filter(function (f) { return f.endsWith('.json'); }).map(function (f) { return f.slice(0, -5); }); } catch (e) {}
    const list = names.map(function (n) {
      const fp = path.join(topicsDir, n + '.json');
      const r = readJsonFile(fp);
      let mtime = null;
      try { mtime = fs.statSync(fp).mtime.toISOString(); } catch (e) {}
      return {
        name: n,
        nodeCount: (r.ok && r.value && Array.isArray(r.value.nodes)) ? r.value.nodes.length : 0,
        updatedAt: (r.ok && r.value && r.value.updatedAt) || mtime,
        createdAt: (r.ok && r.value) ? (r.value.createdAt || null) : null,
        isCurrent: n === currentTopic
      };
    }).sort(function (a, b) {
      return String(b.updatedAt || '').localeCompare(String(a.updatedAt || ''));
    });
    writeJson(res, 200, { ok: true, current: currentTopic, topicsDir: topicsDir, topics: list });
    return;
  }

  if (req.method === 'POST' && route === '/api/topic') {
    readBody(req, res, function (payload) {
      const name = payload && payload.name ? String(payload.name).trim() : '';
      if (!name) { writeJson(res, 400, { ok: false, error: 'name 必填' }); return; }
      if (!fs.existsSync(path.join(topicsDir, name + '.json'))) {
        writeJson(res, 404, { ok: false, error: '主题不存在' });
        return;
      }
      currentTopic = name;
      persistCurrent();
      writeJson(res, 200, { ok: true, current: name });
    });
    return;
  }

  if (req.method === 'POST' && route === '/api/topic/new') {
    readBody(req, res, function (payload) {
      const name = payload && payload.name ? String(payload.name).trim() : '';
      if (!name) { writeJson(res, 400, { ok: false, error: 'name 必填' }); return; }
      const fp = path.join(topicsDir, name + '.json');
      if (fs.existsSync(fp)) { writeJson(res, 409, { ok: false, error: '主题已存在' }); return; }
      const graph = emptyGraph(name);
      try {
        writeJsonAtomic(fp, graph);
      } catch (err) {
        writeJson(res, 500, { ok: false, error: String((err && err.message) || err) });
        return;
      }
      currentTopic = name;
      persistCurrent();
      writeJson(res, 200, { ok: true, current: name, graph: graph });
    });
    return;
  }

  if (req.method === 'GET' && route === '/api/queue') {
    writeJson(res, 200, { ok: true, items: readJsonl(queuePath, MAX_JSONL_RETURN) });
    return;
  }

  if (req.method === 'POST' && route === '/api/queue') {
    readBody(req, res, function (payload) {
      // ★ 每条请求必须有唯一 id：写回方靠它幂等出队，重复执行不会重复生成。
      // 没有 id 时只能按 type+目标匹配，误删/重复消费的风险都上来了。
      const item = Object.assign({
        ts: new Date().toISOString(),
        id: 'q_' + Date.now().toString(36) + '_' + Math.random().toString(36).slice(2, 8)
      }, payload);
      try {
        appendJsonl(queuePath, item);
      } catch (err) {
        writeJson(res, 500, { ok: false, error: String((err && err.message) || err) });
        return;
      }
      writeJson(res, 200, { ok: true, item: item, total: countLines(queuePath) });
    });
    return;
  }

  if (req.method === 'POST' && route === '/api/queue/clear') {
    try { writeTextAtomic(queuePath, ''); } catch (err) {
      writeJson(res, 500, { ok: false, error: String((err && err.message) || err) });
      return;
    }
    writeJson(res, 200, { ok: true, total: 0 });
    return;
  }

  if (req.method === 'POST' && route === '/api/meta') {
    readBody(req, res, function (payload) {
      const gp = getGraphPath();
      const read = readJsonFile(gp);
      const graph = (read.ok && read.value && typeof read.value === 'object') ? read.value : emptyGraph(currentTopic || '');
      Object.keys(payload || {}).forEach(function (key) {
        if (key === 'nodes') return;
        graph[key] = payload[key];
      });
      graph.updatedAt = new Date().toISOString();
      try {
        writeJsonAtomic(gp, graph);
      } catch (err) {
        writeJson(res, 500, { ok: false, error: String((err && err.message) || err) });
        return;
      }
      writeJson(res, 200, { ok: true, graph: graph });
    });
    return;
  }

  if (req.method === 'POST' && route === '/api/graph/patch') {
    readBody(req, res, function (payload) {
      const nodeId = payload && payload.nodeId;
      if (!nodeId) { writeJson(res, 400, { ok: false, error: 'nodeId required' }); return; }
      try {
        const graph = patchGraphNode(String(nodeId), payload.patch || {});
        writeJson(res, 200, { ok: true, graph: graph });
      } catch (err) {
        writeJson(res, err.statusCode || 500, { ok: false, error: String((err && err.message) || err) });
      }
    });
    return;
  }

  if (req.method === 'POST' && route === '/api/graph/delete') {
    readBody(req, res, function (payload) {
      if (!payload || !payload.nodeId) { writeJson(res, 400, { ok: false, error: 'nodeId 必填' }); return; }
      if (String(payload.nodeId) === 'root') { writeJson(res, 400, { ok: false, error: '主节点不可删除' }); return; }
      const gp = getGraphPath();
      const read = readJsonFile(gp);
      if (!read.ok) { writeJson(res, 500, { ok: false, error: 'graph 读取失败' }); return; }
      const g = read.value;
      const doomed = {};
      doomed[payload.nodeId] = true;
      let changed = true;
      while (changed) {
        changed = false;
        g.nodes.forEach(function (n) {
          if (!doomed[n.id] && n.parent && doomed[n.parent]) { doomed[n.id] = true; changed = true; }
        });
      }
      const before = g.nodes.length;
      g.nodes = g.nodes.filter(function (n) { return !doomed[n.id]; });
      g.updatedAt = new Date().toISOString();
      try {
        writeJsonAtomic(gp, g);
        writeJson(res, 200, { ok: true, removed: before - g.nodes.length });
      } catch (err) {
        writeJson(res, 500, { ok: false, error: String(err.message || err) });
      }
    });
    return;
  }

  if (req.method === 'POST' && route === '/api/event') {
    readBody(req, res, function (payload) {
      const event = Object.assign({ ts: new Date().toISOString(), source: 'view' }, payload);
      try {
        appendJsonl(eventPath, event);
      } catch (err) {
        writeJson(res, 500, { ok: false, error: String((err && err.message) || err) });
        return;
      }
      writeJson(res, 200, { ok: true, event: event, eventCount: countLines(eventPath) });
    });
    return;
  }

  function readHeartbeat() {
    try {
      const j = JSON.parse(fs.readFileSync(heartbeatPath, 'utf8'));
      return { ts: j.ts || 0, busy: !!j.busy };
    } catch (e) { return { ts: 0, busy: false }; }
  }
  function readLockState(nowMs) {
    try {
      const stat = fs.statSync(lockPath);
      let info = null;
      try { info = JSON.parse(fs.readFileSync(lockPath, 'utf8')); } catch (_) {}
      return { exists: true, ageMs: nowMs - stat.mtimeMs, info: info };
    } catch (e) { return { exists: false, ageMs: null, info: null }; }
  }

  // busy 上报：生成可能持续几十秒，而 /api/agent-status 在 HEARTBEAT_FRESH_MS(9s) 内才认定
// 「在线」。所以 AI 在开始生成前打一个 busy:true，界面就会显示「生成中」，
// 最长 BUSY_HOLD_MS(120s) 后自动失效——AI 崩了也不会把状态灯永久挂住。
// 写回脚本结束时会把它复位成 busy:false。
  if (req.method === 'POST' && route === '/api/heartbeat') {
    readBody(req, res, function (payload) {
      const rec = { ts: Date.now(), iso: new Date().toISOString(), busy: !!(payload && payload.busy) };
      try {
        writeTextAtomic(heartbeatPath, JSON.stringify(rec));
      } catch (err) {
        writeJson(res, 500, { ok: false, error: String((err && err.message) || err) });
        return;
      }
      writeJson(res, 200, { ok: true, heartbeat: rec });
    });
    return;
  }

  if (req.method === 'GET' && route === '/api/agent-status') {
    const nowMs = Date.now();
    const hb = readHeartbeat();
    const last = hb.ts;
    const hbAge = last ? nowMs - last : null;
    const lock = readLockState(nowMs);
    const lockStale = lock.exists && lock.ageMs > LOCK_STALE_MS;
    const activeLock = lock.exists && !lockStale && lock.ageMs < LOCK_ACTIVE_MS;
    const qLen = countLines(queuePath);
    // 「生成中」靠两个信号：有人持着新鲜写锁，或 busy 心跳在 BUSY_HOLD_MS 内。
    // 「在线」只认 9 秒内的心跳——值守脚本每 3 秒打一次，所以它是真正的存活信号。
    const busyHeld = hb.busy && hbAge !== null && hbAge < BUSY_HOLD_MS;
    let status;
    if (activeLock || busyHeld) status = 'busy';
    else if (hbAge !== null && hbAge < HEARTBEAT_FRESH_MS) status = 'online';
    else status = 'offline';
    writeJson(res, 200, {
      ok: true,
      now: nowMs,
      lastHeartbeat: last || 0,
      heartbeatAgeMs: hbAge,
      busy: status === 'busy',
      lock: lock.exists ? { ageMs: lock.ageMs, stale: lockStale, info: lock.info } : null,
      queueLength: qLen,
      status: status,
      // 状态灯离线时，界面点击就能拿到这段去复制，粘给任意会话即可让 AI 连接
      connectCommand: buildConnectCommand()
    });
    return;
  }

  if (req.method === 'GET' && route === '/api/health') {
    const gp = getGraphPath();
    const g = readJsonFile(gp);
    writeJson(res, 200, {
      ok: true,
      port: activePort,
      workDir: workDir,
      topicsDir: topicsDir,
      graphPath: gp,
      current: currentTopic,
      queuePath: queuePath,
      eventPath: eventPath,
      graphOk: g.ok,
      nodeCount: (g.ok && g.value && Array.isArray(g.value.nodes)) ? g.value.nodes.length : 0,
      queueCount: countLines(queuePath),
      eventCount: countLines(eventPath)
    });
    return;
  }

  if (req.method === 'GET') {
    serveStatic(res, route);
    return;
  }

  writeResponse(res, 404, 'Not found');
}

const server = http.createServer(handleRequest);

function start(port, remainingRetries) {
  server.removeAllListeners('error');
  server.once('error', function (err) {
    if (err && err.code === 'EADDRINUSE' && remainingRetries > 0) {
      start(port + 1, remainingRetries - 1);
      return;
    }
    console.error('FATAL ' + ((err && err.message) || err));
    process.exit(1);
  });
  server.listen(port, opts.host, function () {
    activePort = port;
    console.log('READY http://' + opts.host + ':' + port);
    console.log('WORKDIR ' + workDir);
    console.log('TOPIC ' + (currentTopic || '(none)'));
    console.log('GRAPH ' + getGraphPath());
    console.log('QUEUE ' + queuePath);
  });
}

process.on('SIGINT', function () {
  server.close(function () { process.exit(0); });
});
process.on('SIGTERM', function () {
  server.close(function () { process.exit(0); });
});

start(opts.port, 20);
