#!/usr/bin/env node
'use strict';

const fs = require('fs');
const path = require('path');
const vm = require('vm');
const net = require('net');
const os = require('os');
const { spawn, spawnSync } = require('child_process');

const WORKDIR = __dirname;            // 源码目录：测试期间只读，绝不写入
let RUNDIR = null;                    // 临时副本：服务与写回脚本真正操作的地方
let RUNDIR2 = null;                   // 第二个临时目录，用于验证 --dir 与静态白名单
const COPY_FILES = ['pending.jsonl', 'interactions.jsonl', 'current.txt',
  'index.html', 'index-2d.html', 'serve.js', 'process-queue.js', 'preflight.js',
  'wait-job.js', 'export-md.js'];
// 多主题：主题数据在 topics/<主题>.json，活跃主题名在 current.txt
const COPY_DIRS = ['topics', 'scripts', 'exports'];

// 主题文件位置（跟着 current.txt 走），测试里到处都要用
function topicFilePath(runDir) {
  const dir = runDir || RUNDIR;
  let topic = '';
  try { topic = fs.readFileSync(path.join(dir, 'current.txt'), 'utf8').trim(); } catch (e) {}
  return topic ? path.join(dir, 'topics', topic + '.json') : path.join(dir, 'graph.json');
}
function readRunTopic(runDir) {
  return JSON.parse(fs.readFileSync(topicFilePath(runDir), 'utf8'));
}

let BASE = 'http://127.0.0.1:3220';
let TEST_PORT = 3220;

let pass = 0, fail = 0;
const failures = [];

function check(name, cond, detail) {
  if (cond) { pass++; console.log('  \u2713 ' + name); }
  else { fail++; failures.push(name); console.log('  \u2717 ' + name + (detail ? ' \u2014 ' + detail : '')); }
}

// 读文件，不存在就当空串：全新安装（还没有任何脑暴数据）也要能跑测试
function readOrEmpty(p) {
  try { return fs.readFileSync(p, 'utf8'); } catch (e) { return ''; }
}

// 把要测的文件复制到临时目录再跑，测试从此不会再清空真实数据
// 可选文件 / 目录缺失时跳过（全新安装里 topics、exports、pending.jsonl 都可能还不存在）
function copyInto(target) {
  COPY_FILES.forEach(function (f) {
    const from = path.join(WORKDIR, f);
    if (fs.existsSync(from)) fs.copyFileSync(from, path.join(target, f));
  });
  COPY_DIRS.forEach(function (d) {
    const from = path.join(WORKDIR, d);
    if (!fs.existsSync(from)) return;
    fs.mkdirSync(path.join(target, d), { recursive: true });
    fs.readdirSync(from).forEach(function (f) {
      fs.copyFileSync(path.join(from, f), path.join(target, d, f));
    });
  });
  fs.mkdirSync(path.join(target, 'vendor'), { recursive: true });
  fs.copyFileSync(path.join(WORKDIR, 'vendor', 'three.min.js'),
    path.join(target, 'vendor', 'three.min.js'));
}

function setupRunDirs() {
  RUNDIR = fs.mkdtempSync(path.join(os.tmpdir(), 'bs-test-'));
  copyInto(RUNDIR);
  RUNDIR2 = fs.mkdtempSync(path.join(os.tmpdir(), 'bs-test2-'));
  // 第二份临时目录用来验证「服务指向别的目录」这类跨目录判定，因此也要是完整可自检的
  copyInto(RUNDIR2);
}

function cleanupRunDirs() {
  [RUNDIR, RUNDIR2].forEach(function (d) {
    if (!d) return;
    try { fs.rmSync(d, { recursive: true, force: true }); } catch (e) {}
  });
}

function runQueueScript(args, stdinJson) {
  return spawnSync(process.execPath, [path.join(RUNDIR, 'process-queue.js')].concat(args), {
    input: stdinJson || undefined, encoding: 'utf8', cwd: RUNDIR
  });
}
// 跑临时目录里的其它工具脚本（export-md / wait-job）
function runScript(name, args) {
  return spawnSync(process.execPath, [path.join(RUNDIR, name)].concat(args || []),
    { encoding: 'utf8', cwd: RUNDIR, timeout: 30000 });
}
function readHeartbeat() {
  try { return JSON.parse(fs.readFileSync(path.join(RUNDIR, 'agent.heartbeat'), 'utf8')); }
  catch (e) { return null; }
}

// 环境自检脚本：只读，用 --dir/--port 控制检查对象，返回 {status, out}
function runPreflight(args) {
  const r = spawnSync(process.execPath, [path.join(RUNDIR, 'preflight.js')].concat(args),
    { encoding: 'utf8', cwd: RUNDIR });
  return { status: r.status, out: (r.stdout || '') + (r.stderr || '') };
}

async function http(method, p, body) {
  const res = await fetch(BASE + p, {
    method,
    headers: body ? { 'Content-Type': 'application/json' } : {},
    body: body ? JSON.stringify(body) : undefined
  });
  const ct = res.headers.get('content-type') || '';
  const data = ct.includes('json') ? await res.json() : await res.text();
  return { status: res.status, data, ct };
}

function findFreePort() {
  return new Promise(function (resolve, reject) {
    const srv = net.createServer();
    srv.listen(0, '127.0.0.1', function () {
      const p = srv.address().port;
      srv.close(function () { resolve(p); });
    });
    srv.on('error', reject);
  });
}

async function waitReady(base, timeoutMs) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      const r = await fetch(base + '/api/health');
      if (r.ok) return;
    } catch (e) {}
    await new Promise(function (r) { setTimeout(r, 150); });
  }
  throw new Error('服务启动超时');
}

function testPageSyntax() {
  console.log('\n[1] 脚本语法');
  const html = fs.readFileSync(path.join(WORKDIR, 'index.html'), 'utf8');
  const parts = [...html.matchAll(/<script>([\s\S]*?)<\/script>/g)];
  parts.forEach((m, i) => {
    try { new Function(m[1]); check('index.html 内联 script#' + i, true); }
    catch (e) { check('index.html 内联 script#' + i, false, e.message); }
  });
  try {
    new vm.Script(fs.readFileSync(path.join(WORKDIR, 'serve.js'), 'utf8'));
    check('serve.js 语法', true);
  } catch (e) { check('serve.js 语法', false, e.message); }
}

async function testServer() {
  console.log('\n[2] 服务与静态资源');
  const h = await http('GET', '/api/health');
  check('GET /api/health → 200', h.status === 200);
  check('health.ok = true', h.data && h.data.ok === true);
  check('health.port = ' + TEST_PORT, h.data && h.data.port === TEST_PORT);

  const page = await http('GET', '/');
  check('GET / → 200 HTML', page.status === 200 && String(page.data).includes('<!DOCTYPE html>'));

  const three = await http('GET', '/vendor/three.min.js');
  check('GET /vendor/three.min.js → 200（>500KB）', three.status === 200 && String(three.data).length > 500000);

  const d2 = await http('GET', '/index-2d.html');
  check('GET /index-2d.html → 200', d2.status === 200);

  const nf = await http('GET', '/no-such-file.xyz');
  check('未知文件 → 404', nf.status === 404);

  const trav = await http('GET', '/%2e%2e%2fserve.js');
  check('路径遍历 → 拒绝（403/404 且不泄露源码）',
    (trav.status === 403 || trav.status === 404) && !String(trav.data).includes('handleRequest'),
    '状态 ' + trav.status);
  const trav2 = await http('GET', '/vendor/..%2f..%2fserve.js');
  check('vendor 前缀下的遍历 → 拒绝', trav2.status === 403 || trav2.status === 404, '状态 ' + trav2.status);

  const api404 = await http('GET', '/api/unknown');
  check('未知 API → 404', api404.status === 404);

  // 已移除的接口：死接口与「和写回脚本并行的 HTTP 锁」都不该再存在
  const goneLock = await http('POST', '/api/lock', { action: 'acquire' });
  check('已移除的 /api/lock → 404（锁由写回脚本独占管理）', goneLock.status === 404, '状态 ' + goneLock.status);
  const goneVer = await http('GET', '/api/version');
  check('已移除的 /api/version → 404（没有调用方的死接口）', goneVer.status === 404, '状态 ' + goneVer.status);

  // ★ 静态服务只放行页面与 vendor；此前源码、SKILL.md、current.txt、topics 真实数据都能被裸读下载
  const rawGraph = await http('GET', '/graph.json');
  check('GET /graph.json → 404（不能绕过 /api/graph 裸读）', rawGraph.status === 404, '状态 ' + rawGraph.status);
  const curTopic = readOrEmpty(path.join(RUNDIR, 'current.txt')).trim();
  const rawTopic = await http('GET', '/topics/' + encodeURIComponent(curTopic) + '.json');
  check('GET /topics/<主题>.json → 404（真实脑暴数据不可裸读）', rawTopic.status === 404, '状态 ' + rawTopic.status);
  const rawCur = await http('GET', '/current.txt');
  check('GET /current.txt → 404', rawCur.status === 404, '状态 ' + rawCur.status);
  const rawSkill = await http('GET', '/SKILL.md');
  check('GET /SKILL.md → 404', rawSkill.status === 404, '状态 ' + rawSkill.status);
  const rawServe = await http('GET', '/serve.js');
  check('GET /serve.js → 404（源码不可下载）', rawServe.status === 404, '状态 ' + rawServe.status);
  const rawQueue = await http('GET', '/pending.jsonl');
  check('GET /pending.jsonl → 404', rawQueue.status === 404, '状态 ' + rawQueue.status);
  const rawEvents = await http('GET', '/interactions.jsonl');
  check('GET /interactions.jsonl → 404', rawEvents.status === 404, '状态 ' + rawEvents.status);
  const rawLock = await http('GET', '/agent.lock');
  check('GET /agent.lock → 404', rawLock.status === 404, '状态 ' + rawLock.status);
  const gone = await http('GET', '/api/llmconfig');
  check('已移除的 /api/llmconfig → 404（不再有密钥通道）', gone.status === 404, '状态 ' + gone.status);
  const gone2 = await http('GET', '/api/version');
  check('已移除的 /api/version → 404（无调用方的死接口）', gone2.status === 404, '状态 ' + gone2.status);
}

// 工作目录里任何非白名单文件都必须拿不到（用真存在该文件的临时目录来验证，而不是靠文件不存在）
async function testStaticWhitelist() {
  console.log('\n[2b] 静态白名单（工作目录其它文件必须拿不到）');
  const FAKE_SECRET = 'sk-THIS-MUST-NEVER-BE-SERVED';
  fs.writeFileSync(path.join(RUNDIR2, 'secret-notes.json'), JSON.stringify({
    note: '放在工作目录里的任何敏感文件都不该被静态服务吐出', apiKey: FAKE_SECRET
  }, null, 2));
  const port2 = await findFreePort();
  const base2 = 'http://127.0.0.1:' + port2;
  const child = spawn(process.execPath,
    [path.join(RUNDIR, 'serve.js'), '--port', String(port2), '--dir', RUNDIR2],
    { stdio: 'ignore' });
  try {
    await waitReady(base2, 8000);
    const leak = await fetch(base2 + '/secret-notes.json');
    const leakBody = await leak.text();
    check('GET /secret-notes.json → 404', leak.status === 404, '状态 ' + leak.status);
    check('响应体不含文件内容', leakBody.indexOf(FAKE_SECRET) === -1);
    const g = await fetch(base2 + '/graph.json');
    check('GET /graph.json → 404', g.status === 404, '状态 ' + g.status);
    const page = await fetch(base2 + '/index.html');
    check('GET /index.html → 200（白名单没有误伤页面）', page.status === 200, '状态 ' + page.status);

    // 环境自检脚本：目录一致应放行，指向别的目录必须拦住（否则写回白干）
    const pfOk = runPreflight(['--dir', RUNDIR2, '--port', String(port2)]);
    check('preflight 目录一致 → exit 0', pfOk.status === 0, 'exit ' + pfOk.status + ' ' + pfOk.out.split('\n').slice(-3).join(' / '));
    check('preflight 报「工作目录与本目录一致」', pfOk.out.indexOf('工作目录与本目录一致') !== -1);

    const pfBad = runPreflight(['--dir', RUNDIR, '--port', String(port2)]);
    check('preflight 服务指向别的目录 → exit 1', pfBad.status === 1, 'exit ' + pfBad.status);
    check('preflight 明确指出「指向另一个目录」', pfBad.out.indexOf('指向另一个目录') !== -1);
    check('preflight 给出可执行的修复建议', pfBad.out.indexOf('--dir') !== -1 && pfBad.out.indexOf('用户在界面上看不到') !== -1);
  } catch (e) {
    check('[2b] 白名单测试执行', false, e.message);
  } finally {
    child.kill();
  }
}

function testGraphData() {
  console.log('\n[3] 图数据完整性');
  const g = readRunTopic();
  check('topic 非空', typeof g.topic === 'string' && g.topic.length > 0);
  check('nodes 为非空数组', Array.isArray(g.nodes) && g.nodes.length > 0);

  const ids = new Set(g.nodes.map(n => n.id));
  check('节点 id 无重复', ids.size === g.nodes.length);
  check('有且仅有一个根节点', g.nodes.filter(n => !n.parent).length === 1);

  const orphans = g.nodes.filter(n => n.parent && !ids.has(n.parent));
  check('无孤儿节点（parent 引用有效）', orphans.length === 0, orphans.map(o => o.id).join(','));

  let cycle = false;
  g.nodes.forEach(n => {
    const seen = new Set();
    let cur = n;
    while (cur && cur.parent) {
      if (seen.has(cur.id)) { cycle = true; break; }
      seen.add(cur.id);
      cur = g.nodes.find(m => m.id === cur.parent);
    }
  });
  check('无循环引用', !cycle);
  check('所有节点有 label', g.nodes.every(n => typeof n.label === 'string' && n.label.length > 0));
  check('diverge 语义有效', ['conservative', 'balanced', 'divergent'].includes(g.diverge));
  check('divergeLevel 为数值', typeof g.divergeLevel === 'number');
}

function testLayoutProjection() {
  console.log('\n[4] 聚焦布局投影（逐节点模拟）');
  let THREE;
  try { THREE = require(path.join(WORKDIR, 'vendor', 'three.min.js')); }
  catch (e) { check('加载 three.min.js', false, e.message); return; }
  check('加载 three.min.js', true);

  const g = readRunTopic();
  const PHI_MIN = 0.06, PHI_MAX = Math.PI - 0.06;
  const PARENT_ANG = Math.PI * 0.75;
  const R1 = 195, R2 = 355, R3 = 520;
  const CONE = 0.66;
  const GOLDEN = Math.PI * (3 - Math.sqrt(5));

  function buildIndex(nodes) {
    const byId = {}, children = {}, branchIndex = {};
    let root = null, order = 0;
    nodes.forEach(n => { byId[n.id] = n; children[n.id] = []; });
    nodes.forEach(n => { if (n.parent && children[n.parent]) children[n.parent].push(n); });
    nodes.forEach(n => { if (!n.parent && !root) root = n; });
    if (root) children[root.id].forEach(n => { branchIndex[n.id] = order++; });
    return { byId, children, root, branchIndex };
  }
  function visibleNodes(idx) {
    const out = [];
    (function walk(node, depth) {
      if (!node) return;
      node._depth = depth;
      out.push(node);
      (idx.children[node.id] || []).forEach(k => walk(k, depth + 1));
    })(idx.root, 0);
    return out;
  }
  function ringRadius(depth, count) {
    return Math.max(depth * 175, count * 100 / (2 * Math.PI), 145);
  }
  function layout3D(vis, idx) {
    if (!vis.length) return;
    const root = vis[0];
    root._x = 0; root._y = 0; root._z = 0;
    root._dir = new THREE.Vector3(0, 0, 1);
    const kidsOf = id => vis.filter(n => n.parent === id);
    function place(parent, depth) {
      const kids = kidsOf(parent.id);
      const n = kids.length;
      if (!n) return;
      const R = depth === 2 ? R2 : (depth === 3 ? R3 : R3 + 160);
      const c = parent._dir.clone().normalize();
      const helper = Math.abs(c.x) < 0.9 ? new THREE.Vector3(1, 0, 0) : new THREE.Vector3(0, 1, 0);
      const u = new THREE.Vector3().crossVectors(c, helper).normalize();
      const v = new THREE.Vector3().crossVectors(c, u).normalize();
      kids.forEach((node, i) => {
        const t = n === 1 ? 0 : (i + 0.5) / n;
        const theta = CONE * Math.sqrt(t);
        const phi = GOLDEN * i + depth * 0.85;
        const dir = new THREE.Vector3()
          .addScaledVector(c, Math.cos(theta))
          .addScaledVector(u, Math.sin(theta) * Math.cos(phi))
          .addScaledVector(v, Math.sin(theta) * Math.sin(phi))
          .normalize();
        node._dir = dir;
        node._x = dir.x * R; node._y = dir.y * R; node._z = dir.z * R;
        place(node, depth + 1);
      });
    }
    const lvl1 = kidsOf(root.id);
    const n1 = lvl1.length;
    lvl1.forEach((node, i) => {
      const y = n1 === 1 ? 0 : 1 - (i / (n1 - 1)) * 2;
      const rad = Math.sqrt(Math.max(0, 1 - y * y));
      const th = GOLDEN * i;
      const dir = new THREE.Vector3(Math.cos(th) * rad, y * 0.72, Math.sin(th) * rad).normalize();
      node._dir = dir;
      node._x = dir.x * R1; node._y = dir.y * R1; node._z = dir.z * R1;
      place(node, 2);
    });
  }
  function relayoutSubtree(vis, focusedId) {
    const focus = vis.find(n => n.id === focusedId);
    if (!focus) return;
    const byParent = {};
    vis.forEach(n => {
      if (!n.parent) return;
      (byParent[n.parent] = byParent[n.parent] || []).push(n);
    });
    const fx = focus._x, fy = focus._y, fz = focus._z;
    const dlen = Math.hypot(fx, fy, fz);
    let nx = 0, ny = 0, nz = 1;
    if (dlen > 1) { nx = fx / dlen; ny = fy / dlen; nz = fz / dlen; }
    let camPhi = Math.acos(Math.max(-1, Math.min(1, ny)));
    camPhi = Math.max(PHI_MIN, Math.min(PHI_MAX, camPhi));
    const camTheta = Math.atan2(nz, nx);
    const camSin = Math.sin(camPhi);
    const ax = camSin * Math.cos(camTheta);
    const ay = Math.cos(camPhi);
    const az = camSin * Math.sin(camTheta);
    const fwdX = -ax, fwdY = -ay, fwdZ = -az;
    let rx = -fwdZ, ry = 0, rz = fwdX;
    const rlen = Math.hypot(rx, ry, rz);
    if (rlen < 0.001) { rx = 1; ry = 0; rz = 0; } else { rx /= rlen; ry /= rlen; rz /= rlen; }
    const ux = ry * fwdZ - rz * fwdY, uy = rz * fwdX - rx * fwdZ, uz = rx * fwdY - ry * fwdX;

    function ringRadiusLocal(depth, count) { return ringRadius(depth, count); }
    let maxRing = 0;
    (function scan(id, depth) {
      const kids = byParent[id] || [];
      if (!kids.length) return;
      const rr = ringRadiusLocal(depth, kids.length);
      if (rr > maxRing) maxRing = rr;
      kids.forEach(k => scan(k.id, depth + 1));
    })(focus.id, 1);

    if (focus.parent) {
      const pnode = vis.find(n => n.id === focus.parent);
      if (pnode) {
        const pr = Math.max(maxRing + 85, 250);
        const pca = Math.cos(PARENT_ANG), psa = Math.sin(PARENT_ANG);
        pnode._x = fx + pr * (pca * rx + psa * ux);
        pnode._y = fy + pr * (pca * ry + psa * uy);
        pnode._z = fz + pr * (pca * rz + psa * uz);
      }
    }
    const kidsCount = (byParent[focus.id] || []).length;
    if (kidsCount > 0) {
      const slots = kidsCount + (focus.parent ? 1 : 0);
      const step = Math.PI * 2 / slots;
      function place(parent, a0, a1, depth) {
        const kids = byParent[parent.id];
        if (!kids || !kids.length) return;
        const n = kids.length;
        const st = (a1 - a0) / n;
        const r = ringRadiusLocal(depth, n);
        kids.forEach((k, i) => {
          const mid = a0 + (i + 0.5) * st;
          const ca = Math.cos(mid), sa = Math.sin(mid);
          k._x = fx + r * (ca * rx + sa * ux);
          k._y = fy + r * (ca * ry + sa * uy);
          k._z = fz + r * (ca * rz + sa * uz);
          place(k, a0 + i * st, a0 + (i + 1) * st, depth + 1);
        });
      }
      place(focus, PARENT_ANG + step / 2, PARENT_ANG + Math.PI * 2 - step / 2, 1);
    }
  }
  function collectTargets(gg, focusId) {
    const byParent = {};
    let self = null;
    gg.nodes.forEach(n => {
      if (n.id === focusId) self = n;
      if (!n.parent) return;
      (byParent[n.parent] = byParent[n.parent] || []).push(n);
    });
    if (!self) return [];
    const out = [self];
    if (self.parent) gg.nodes.forEach(n => { if (n.id === self.parent) out.push(n); });
    (function walk(id) {
      (byParent[id] || []).forEach(n => { out.push(n); walk(n.id); });
    })(focusId);
    return out;
  }

  function simulateFocus(focusId) {
    const idx = buildIndex(g.nodes);
    const vis = visibleNodes(idx);
    layout3D(vis, idx);
    relayoutSubtree(vis, focusId);
    const focus = vis.find(n => n.id === focusId);
    if (!focus) return null;
    const len = Math.hypot(focus._x, focus._y, focus._z);
    let ax, ay, az, camR;
    if (len < 1) { ax = 0; ay = 0; az = 1; camR = 900; }
    else {
      let phi = Math.acos(Math.max(-1, Math.min(1, focus._y / len)));
      phi = Math.max(PHI_MIN, Math.min(PHI_MAX, phi));
      const theta = Math.atan2(focus._z / len, focus._x / len);
      ax = Math.sin(phi) * Math.cos(theta);
      ay = Math.cos(phi);
      az = Math.sin(phi) * Math.sin(theta);
      const vTan = Math.tan(24 * Math.PI / 180);
      const halfTan = vTan * 0.75;
      let needR = 0;
      collectTargets(g, focusId).forEach(t => {
        const along = t._x * ax + t._y * ay + t._z * az;
        const px = t._x - along * ax, py = t._y - along * ay, pz = t._z - along * az;
        const perp = Math.hypot(px, py, pz);
        const need = along + perp / halfTan;
        if (need > needR) needR = need;
      });
      camR = Math.max(430, Math.min(needR, 3200));
    }
    const cam = new THREE.PerspectiveCamera(48, 1.6, 1, 6000);
    cam.position.set(ax * camR, ay * camR, az * camR);
    cam.lookAt(0, 0, 0);
    cam.updateMatrixWorld();
    cam.matrixWorldInverse.copy(cam.matrixWorld).invert();
    const project = v => v.clone().project(cam);

    const fP = project(new THREE.Vector3(focus._x, focus._y, focus._z));
    const centered = Math.abs(fP.x) < 0.08 && Math.abs(fP.y) < 0.08;

    const parentNode = focus.parent ? vis.find(n => n.id === focus.parent) : null;
    let parentOK = true;
    if (parentNode) {
      const pP = project(new THREE.Vector3(parentNode._x, parentNode._y, parentNode._z));
      parentOK = Math.abs(pP.x) < 1 && Math.abs(pP.y) < 1 && pP.y > fP.y;
    }

    const kids = vis.filter(n => n.parent === focusId);
    let noOverlap = true;
    if (kids.length > 1) {
      const ps = kids.map(k => project(new THREE.Vector3(k._x, k._y, k._z)));
      let minD = Infinity;
      for (let i = 0; i < ps.length; i++)
        for (let j = i + 1; j < ps.length; j++) {
          const d = Math.hypot(ps[i].x - ps[j].x, ps[i].y - ps[j].y);
          if (d < minD) minD = d;
        }
      noOverlap = minD > 0.1;
    }
    return { centered, parentOK, noOverlap };
  }

  let total = 0, bad = 0;
  const badList = [];
  g.nodes.forEach(n => {
    const r = simulateFocus(n.id);
    if (!r) return;
    total++;
    if (!(r.centered && r.parentOK && r.noOverlap)) {
      bad++;
      badList.push(n.label + '(居中:' + r.centered + ' 父:' + r.parentOK + ' 无重叠:' + r.noOverlap + ')');
    }
  });
  check('全部 ' + total + ' 个节点聚焦投影正常（居中/父可见/子不重叠）', bad === 0,
    bad ? bad + ' 个异常 → ' + badList.slice(0, 3).join(' | ') : '');
}

async function testApiRoundtrip() {
  console.log('\n[5] 交互 API 往返');
  const before = (await http('GET', '/api/graph')).data;
  const target = before.graph.nodes.find(n => !n.favorite);

  const p1 = await http('POST', '/api/graph/patch', { nodeId: target.id, patch: { favorite: true } });
  check('patch 设置收藏 → 200', p1.status === 200 && p1.data.ok);
  const after = (await http('GET', '/api/graph')).data.graph.nodes.find(n => n.id === target.id);
  check('收藏状态持久化', after && after.favorite === true);
  await http('POST', '/api/graph/patch', { nodeId: target.id, patch: { favorite: false } });
  const restored = (await http('GET', '/api/graph')).data.graph.nodes.find(n => n.id === target.id);
  check('收藏恢复原状', restored && restored.favorite === false);

  const badPatch = await http('POST', '/api/graph/patch', { patch: { favorite: true } });
  check('缺 nodeId → 400', badPatch.status === 400);

  // ★ 不再静默 upsert：写错 nodeId 曾经会凭空造节点（parent 默认 null → 第二个根）
  const ghost = await http('POST', '/api/graph/patch', { nodeId: '__no_such_node__', patch: { label: '幽灵节点' } });
  check('patch 不存在的节点（未带 create）→ 404', ghost.status === 404, '状态 ' + ghost.status);
  check('被拒绝的 patch 没有写入任何节点',
    !(await http('GET', '/api/graph')).data.graph.nodes.some(n => n.id === '__no_such_node__'));

  const created = await http('POST', '/api/graph/patch',
    { nodeId: '__tmp_child__', patch: { create: true, parent: target.id, label: '临时子节点' } });
  check('patch create=true 正常建节点 → 200', created.status === 200 && created.data.ok, '状态 ' + created.status);
  const secondRoot = await http('POST', '/api/graph/patch',
    { nodeId: '__tmp_root__', patch: { create: true, parent: null, label: '第二个根' } });
  check('patch create=true 造第二个根 → 409', secondRoot.status === 409, '状态 ' + secondRoot.status);
  const orphan = await http('POST', '/api/graph/patch',
    { nodeId: '__tmp_orphan__', patch: { create: true, parent: '__nope__', label: '野孩子' } });
  check('patch create=true 且 parent 不存在 → 400', orphan.status === 400, '状态 ' + orphan.status);
  const noLabel = await http('POST', '/api/graph/patch', { nodeId: '__tmp_child__', patch: { label: '   ' } });
  check('patch 空 label → 400', noLabel.status === 400, '状态 ' + noLabel.status);
  const longLabel = await http('POST', '/api/graph/patch',
    { nodeId: '__tmp_child__', patch: { label: 'x'.repeat(80) } });
  const longStored = ((await http('GET', '/api/graph')).data.graph.nodes.find(n => n.id === '__tmp_child__') || {}).label;
  check('超长 label 被截断到 40 字', longLabel.status === 200 && longStored && longStored.length === 40,
    '实际长度 ' + (longStored ? longStored.length : 'null'));
  await http('POST', '/api/graph/delete', { nodeId: '__tmp_child__' });
  check('临时节点已清理', !(await http('GET', '/api/graph')).data.graph.nodes.some(n => n.id === '__tmp_child__'));

  const q1 = await http('POST', '/api/queue', { type: '__test__', nodeId: 'x' });
  check('queue 追加', q1.data.ok);
  check('队列项带唯一 id（写回方靠它幂等出队）',
    !!(q1.data.item && /^q_/.test(q1.data.item.id)), 'item.id=' + (q1.data.item && q1.data.item.id));
  const q2 = await http('GET', '/api/queue');
  check('queue 读取到测试项', q2.data.items.some(i => i.type === '__test__'));
  await http('POST', '/api/queue/clear');
  check('queue 清空', (await http('GET', '/api/queue')).data.items.length === 0);

  const origLevel = (await http('GET', '/api/graph')).data.graph.divergeLevel;
  const m1 = await http('POST', '/api/meta', { divergeLevel: 77 });
  check('meta 更新 divergeLevel', m1.data.ok);
  check('meta 持久化 = 77', (await http('GET', '/api/graph')).data.graph.divergeLevel === 77);
  await http('POST', '/api/meta', { divergeLevel: origLevel });
  check('meta 恢复原值', (await http('GET', '/api/graph')).data.graph.divergeLevel === origLevel);

  const m2 = await http('POST', '/api/meta', { nodes: [] });
  const nodeCount = (await http('GET', '/api/graph')).data.graph.nodes.length;
  check('meta 无法覆盖 nodes（保护生效）', m2.data.ok && nodeCount === before.graph.nodes.length);
}

async function testE2E() {
  console.log('\n[6] 端到端闭环（点击叶子 → 队列 → process-queue.js 写回 → 页面可见）');
  const g0 = (await http('GET', '/api/graph')).data.graph;
  const leaf = g0.nodes.find(n => !g0.nodes.some(m => m.parent === n.id) && n.parent);
  check('找到叶子节点用于测试', !!leaf, '无叶子节点');
  if (!leaf) return;

  // ① 模拟界面点击：打 pending + 入队，并记下队列项 id 作为 requestId
  await http('POST', '/api/graph/patch', { nodeId: leaf.id, patch: { pending: true } });
  const queued = await http('POST', '/api/queue',
    { type: 'expand', nodeId: leaf.id, label: leaf.label, diverge: 'balanced' });
  const requestId = queued.data.item && queued.data.item.id;
  const queue = (await http('GET', '/api/queue')).data.items;
  check('① 队列中出现带 id 的展开请求', !!requestId && queue.some(i => i.id === requestId), 'requestId=' + requestId);
  const leafPending = (await http('GET', '/api/graph')).data.graph.nodes.find(n => n.id === leaf.id) || {};
  check('①b 界面处于等待态（pending 已置位）', leafPending.pending === true);

  // ② 用真正的写回脚本处理——这是文档指定的路径，此前完全没被测试覆盖
  const resultPath = path.join(RUNDIR, 'result-e2e.json');
  fs.writeFileSync(resultPath, JSON.stringify({
    requestId: requestId,
    type: 'expand',
    nodeId: leaf.id,
    branches: [
      { label: '端到端分支A', detail: '由 process-queue.js 写入' },
      { label: '端到端分支B', detail: '第二条' }
    ]
  }));
  const r1 = runQueueScript([resultPath]);
  check('② process-queue.js 执行成功（exit 0）', r1.status === 0,
    'exit=' + r1.status + ' ' + String(r1.stderr || '').trim());

  const g1 = (await http('GET', '/api/graph')).data.graph;
  const added = g1.nodes.filter(n => n.parent === leaf.id && /^端到端分支/.test(String(n.label)));
  check('③ 新分支已写入图（2 条）', added.length === 2, '实际 ' + added.length + ' 条');
  check('③b 新分支 label 完整（无空标题节点）', added.every(n => n.label && n.label.length > 0));
  check('④ 父节点 pending 已清除（流光停止）',
    (g1.nodes.find(n => n.id === leaf.id) || {}).pending !== true);
  const qLeft = (await http('GET', '/api/queue')).data.items;
  check('⑤ 队列按 requestId 精确出队', !qLeft.some(i => i.id === requestId));
  check('⑥ 主题文件仍是合法 JSON 且只有一个根', (function () {
    try {
      const gg = readRunTopic();
      return Array.isArray(gg.nodes) && gg.nodes.filter(n => !n.parent).length === 1;
    } catch (e) { return false; }
  })());

  // ⑦ 幂等：同一个 requestId 再跑一次，绝不能重复生成
  const before = g1.nodes.length;
  const r2 = runQueueScript([resultPath]);
  const g2 = (await http('GET', '/api/graph')).data.graph;
  check('⑦ 重复执行同一 requestId 不会重复生成（幂等）',
    r2.status === 0 && g2.nodes.length === before,
    'exit=' + r2.status + ' 节点 ' + before + ' -> ' + g2.nodes.length);

  // ⑧ 锁与心跳：干完活必须宣告「我不忙了」，否则界面一直显示离线
  const hb = readHeartbeat();
  check('⑧ 写回后写了心跳且 busy=false', !!hb && hb.busy === false && (Date.now() - hb.ts) < 15000,
    hb ? ('busy=' + hb.busy + ' 年龄=' + (Date.now() - hb.ts) + 'ms') : '无心跳文件');
  check('⑨ 锁已释放（agent.lock 不存在）', !fs.existsSync(path.join(RUNDIR, 'agent.lock')));
  const st = await http('GET', '/api/agent-status');
  check('⑩ 界面不再显示离线', st.data.status !== 'offline', 'status=' + st.data.status);

  // ⑪ 校验：缺 label 的分支必须被拒绝，且不写盘
  const beforeBad = (await http('GET', '/api/graph')).data.graph.nodes.length;
  const badPath = path.join(RUNDIR, 'result-bad.json');
  fs.writeFileSync(badPath, JSON.stringify({ type: 'expand', nodeId: leaf.id, branches: [{ detail: '没有 label' }] }));
  const r3 = runQueueScript([badPath]);
  const afterBad = (await http('GET', '/api/graph')).data.graph.nodes.length;
  check('⑪ 分支缺 label → 脚本失败且图不变',
    r3.status !== 0 && afterBad === beforeBad,
    'exit=' + r3.status + ' 节点 ' + beforeBad + ' -> ' + afterBad);

  // ⑫ --dir 生效：脚本在 RUNDIR，但 --dir 指向 RUNDIR2，只能改 RUNDIR2
  const selfBefore = fs.readFileSync(topicFilePath(RUNDIR), 'utf8');
  const selfNodes = JSON.parse(selfBefore).nodes;
  const otherLeaf = selfNodes.find(n => !selfNodes.some(m => m.parent === n.id) && n.parent);
  const dirPath = path.join(RUNDIR, 'result-dir.json');
  fs.writeFileSync(dirPath, JSON.stringify(
    { type: 'expand', nodeId: otherLeaf.id, branches: [{ label: '写进另一个目录', detail: 'x' }] }));
  const r4 = runQueueScript([dirPath, '--dir', RUNDIR2]);
  const otherGrew = readRunTopic(RUNDIR2).nodes.some(n => n.label === '写进另一个目录');
  check('⑫ --dir 指向别处时只改目标目录，自身目录零改动',
    r4.status === 0 && otherGrew && fs.readFileSync(topicFilePath(RUNDIR), 'utf8') === selfBefore,
    'exit=' + r4.status + ' 目标目录已写入=' + otherGrew);

  // ⑬ 支持从 stdin 读 JSON（省掉落盘临时文件）
  const r5 = runQueueScript(['-', '--dir', RUNDIR2], JSON.stringify(
    { type: 'expand', nodeId: otherLeaf.id, branches: [{ label: '来自 stdin', detail: 'y' }] }));
  const stdinOk = readRunTopic(RUNDIR2).nodes.some(n => n.label === '来自 stdin');
  check('⑬ 支持从 stdin 读 JSON（-）', r5.status === 0 && stdinOk, 'exit=' + r5.status);

  // ⑭ 不传 requestId 且队列无匹配项时，不能误删队列里别人的请求
  await http('POST', '/api/queue', { type: 'expand', nodeId: otherLeaf.id, label: '别人的请求' });
  const qBefore = (await http('GET', '/api/queue')).data.items.length;
  const soloPath = path.join(RUNDIR, 'result-solo.json');
  fs.writeFileSync(soloPath, JSON.stringify(
    { type: 'expand', nodeId: leaf.id, branches: [{ label: '没有 requestId 的写回', detail: 'z' }] }));
  const r6 = runQueueScript([soloPath]);
  const qAfter = (await http('GET', '/api/queue')).data.items.length;
  check('⑭ 无 requestId 且队列无匹配项时不误删他人请求',
    r6.status === 0 && qAfter === qBefore, 'exit=' + r6.status + ' 队列 ' + qBefore + ' -> ' + qAfter);
}

// [8] 多主题 / 导出 / 值守 / 写回守卫
async function testTopicsAndTools() {
  console.log('\n[8] 多主题 · 导出 · 值守 · 写回守卫');

  const originalTopic = fs.readFileSync(path.join(RUNDIR, 'current.txt'), 'utf8').trim();
  const before = readRunTopic();

  // ---- 主题列表 ----
  const list = await http('GET', '/api/topics');
  check('GET /api/topics → 200 且 current 与 current.txt 一致',
    list.status === 200 && list.data.ok && list.data.current === originalTopic,
    'current=' + (list.data && list.data.current));
  const entry = (list.data.topics || []).filter(function (t) { return t.name === originalTopic; })[0];
  check('主题列表里当前主题的节点数正确',
    !!entry && entry.nodeCount === before.nodes.length, entry ? 'nodeCount=' + entry.nodeCount : '未找到');

  // ---- 新建主题 ----
  const NEW = '回归测试新主题';
  const created = await http('POST', '/api/topic/new', { name: NEW });
  check('POST /api/topic/new → 200 并切换过去',
    created.status === 200 && fs.readFileSync(path.join(RUNDIR, 'current.txt'), 'utf8').trim() === NEW,
    '状态 ' + created.status);
  const dup = await http('POST', '/api/topic/new', { name: NEW });
  check('重复新建同名主题 → 409', dup.status === 409, '状态 ' + dup.status);
  check('新主题文件已创建且节点为空', readRunTopic().nodes.length === 0);

  // ---- patch 守卫（空主题最容易造出第二个根）----
  const p404 = await http('POST', '/api/graph/patch', { nodeId: 'zz1', patch: { label: '没带 create' } });
  check('不存在的节点且未带 create → 404（不再静默 upsert）', p404.status === 404, '状态 ' + p404.status);
  const pRoot = await http('POST', '/api/graph/patch', { nodeId: 'root', patch: { create: true, label: NEW } });
  check('空主题建首个根节点 → 200', pRoot.status === 200, '状态 ' + pRoot.status);
  const p2 = await http('POST', '/api/graph/patch', { nodeId: 'zz2', patch: { create: true, label: '第二个根' } });
  check('再建第二个根 → 409（前端只认第一个根）', p2.status === 409, '状态 ' + p2.status);
  const pEmpty = await http('POST', '/api/graph/patch',
    { nodeId: 'zz3', patch: { create: true, parent: 'root', label: '   ' } });
  check('label 为空 → 400', pEmpty.status === 400, '状态 ' + pEmpty.status);
  const pMiss = await http('POST', '/api/graph/patch',
    { nodeId: 'zz3', patch: { create: true, parent: '不存在的父节点', label: '孤儿' } });
  check('父节点不存在 → 400', pMiss.status === 400, '状态 ' + pMiss.status);
  const pOk = await http('POST', '/api/graph/patch',
    { nodeId: 'zz3', patch: { create: true, parent: 'root', label: '合法子节点' } });
  check('合法子节点 → 200 且挂在 root 下',
    pOk.status === 200 && readRunTopic().nodes.some(function (n) { return n.id === 'zz3' && n.parent === 'root'; }),
    '状态 ' + pOk.status);
  await http('POST', '/api/graph/patch',
    { nodeId: 'zz4', patch: { create: true, parent: 'root', label: new Array(81).join('x') } });
  const zz4 = readRunTopic().nodes.filter(function (n) { return n.id === 'zz4'; })[0];
  check('超长 label 被截断到 40 字', !!zz4 && zz4.label.length === 40, zz4 ? '长度 ' + zz4.label.length : '未写入');

  // ---- 导出 Markdown ----
  const exp = runScript('export-md.js', []);
  const expFile = path.join(RUNDIR, 'exports', NEW + '.md');
  const expText = fs.existsSync(expFile) ? fs.readFileSync(expFile, 'utf8') : '';
  check('export-md.js 导出成功（exit 0）', exp.status === 0,
    'exit ' + exp.status + ' ' + String(exp.stderr || '').slice(0, 80));
  check('导出文件含主题标题与大纲节点',
    expText.indexOf('# ' + NEW) !== -1 && expText.indexOf('合法子节点') !== -1);

  // ---- 值守探测 ----
  await http('POST', '/api/queue/clear');
  const idle = runScript('wait-job.js', ['--max-wait', '1']);
  check('队列空时 wait-job 打印 IDLE', /(^|\n)IDLE/.test(String(idle.stdout || '')),
    JSON.stringify(String(idle.stdout || '').slice(0, 60)));
  check('等待期间心跳 busy=false', !!readHeartbeat() && readHeartbeat().busy === false);
  await http('POST', '/api/queue', { type: 'expand', nodeId: 'root', label: '值守探测用' });
  const job = runScript('wait-job.js', ['--max-wait', '3']);
  check('队列有活时 wait-job 打印 JOB + 任务 JSON',
    /(^|\n)JOB/.test(String(job.stdout || '')) && String(job.stdout || '').indexOf('"type":"expand"') !== -1);
  check('交接时把心跳置为 busy（界面显示生成中）', !!readHeartbeat() && readHeartbeat().busy === true);

  // ---- new-topic 覆盖守卫 ----
  const guard = path.join(RUNDIR, 'result-guard.json');
  fs.writeFileSync(guard, JSON.stringify({ type: 'new-topic', topic: NEW, branches: [{ label: '覆盖尝试' }] }));
  const g1 = runQueueScript([guard]);
  check('向非空主题整块重写但未声明 replace → 拒绝（exit 1）',
    g1.status === 1 && String(g1.stderr || '').indexOf('replace') !== -1, 'exit ' + g1.status);
  check('拒绝后主题数据毫发无损', readRunTopic().nodes.some(function (n) { return n.id === 'zz3'; }));
  fs.writeFileSync(guard, JSON.stringify({
    type: 'new-topic', topic: NEW, replace: true,
    branches: [{ label: '重做一级', children: [{ label: '重做二级' }] }]
  }));
  const g2 = runQueueScript([guard]);
  const after = readRunTopic();
  check('显式 replace:true 才允许重做（exit 0，替换为 3 节点单根）',
    g2.status === 0 && after.nodes.length === 3 && after.nodes.filter(function (n) { return !n.parent; }).length === 1,
    'exit ' + g2.status + ' 节点=' + after.nodes.length);

  // ---- --topic 定向写回 ----
  const back = await http('POST', '/api/topic', { name: originalTopic });
  check('切换回原主题成功',
    back.status === 200 && fs.readFileSync(path.join(RUNDIR, 'current.txt'), 'utf8').trim() === originalTopic);
  const newGraph = JSON.parse(fs.readFileSync(path.join(RUNDIR, 'topics', NEW + '.json'), 'utf8'));
  const newLeaf = newGraph.nodes.filter(function (n) {
    return n.parent && !newGraph.nodes.some(function (m) { return m.parent === n.id; });
  })[0];
  const rTopic = path.join(RUNDIR, 'result-topic.json');
  fs.writeFileSync(rTopic, JSON.stringify(
    { type: 'expand', nodeId: newLeaf.id, branches: [{ label: '定向写入新主题' }] }));
  const r7 = runQueueScript([rTopic, '--topic', NEW]);
  const newAfter = JSON.parse(fs.readFileSync(path.join(RUNDIR, 'topics', NEW + '.json'), 'utf8'));
  check('--topic 定向写回指定主题且不动当前主题',
    r7.status === 0
    && newAfter.nodes.some(function (n) { return n.label === '定向写入新主题'; })
    && !readRunTopic().nodes.some(function (n) { return n.label === '定向写入新主题'; }),
    'exit ' + r7.status);
}

// 收尾自检：证明测试全程没碰源码目录
function testSourceUntouched(snapshot) {
  console.log('\n[7] 数据隔离（源码目录零改动）');
  check('主题文件未被改动', readOrEmpty(topicFilePath(WORKDIR)) === snapshot.topic);
  check('pending.jsonl 未被改动', readOrEmpty(path.join(WORKDIR, 'pending.jsonl')) === snapshot.queue);
  check('interactions.jsonl 未被改动', readOrEmpty(path.join(WORKDIR, 'interactions.jsonl')) === snapshot.events);
  check('current.txt 未被改动', readOrEmpty(path.join(WORKDIR, 'current.txt')) === snapshot.current);
  check('源码目录没有残留 agent.lock', !fs.existsSync(path.join(WORKDIR, 'agent.lock')));
  check('源码目录没有残留 .tmp 中间文件',
    fs.readdirSync(WORKDIR).every(f => f.indexOf('.tmp') === -1));
}

async function main() {
  console.log('===== StellateMind · 回归测试 =====');
  // 测前给源码数据拍快照，结束时逐字节比对，证明测试没有动过真实数据
  const snapshot = {
    topic: readOrEmpty(topicFilePath(WORKDIR)),
    current: readOrEmpty(path.join(WORKDIR, 'current.txt')),
    queue: readOrEmpty(path.join(WORKDIR, 'pending.jsonl')),
    events: readOrEmpty(path.join(WORKDIR, 'interactions.jsonl'))
  };

  setupRunDirs();
  TEST_PORT = await findFreePort();
  BASE = 'http://127.0.0.1:' + TEST_PORT;
  console.log('源码目录: ' + WORKDIR + '（只读，测试不会写这里）');
  console.log('临时运行目录: ' + RUNDIR);
  console.log('服务: ' + BASE);

  const child = spawn(process.execPath,
    [path.join(RUNDIR, 'serve.js'), '--port', String(TEST_PORT), '--dir', RUNDIR],
    { stdio: 'ignore' });
  try {
    await waitReady(BASE, 8000);

    testPageSyntax();
    try { await testServer(); } catch (e) { check('[2] 服务测试执行', false, e.message); }
    try { await testStaticWhitelist(); } catch (e) { check('[2b] 白名单测试执行', false, e.message); }
    try { testGraphData(); } catch (e) { check('[3] 数据测试执行', false, e.message); }
    try { testLayoutProjection(); } catch (e) { check('[4] 布局测试执行', false, e.message); }
    try { await testApiRoundtrip(); } catch (e) { check('[5] API 测试执行', false, e.message); }
    try { await testE2E(); } catch (e) { check('[6] E2E 执行', false, e.message); }
    try { await testTopicsAndTools(); } catch (e) { check('[8] 多主题/工具测试执行', false, e.message); }
    try { testSourceUntouched(snapshot); } catch (e) { check('[7] 隔离测试执行', false, e.message); }
  } finally {
    child.kill();
    cleanupRunDirs();
  }

  console.log('\n===== 汇总 =====');
  console.log('通过 ' + pass + ' / ' + (pass + fail));
  if (fail) {
    console.log('失败项:');
    failures.forEach(f => console.log('  ✗ ' + f));
    process.exit(1);
  }
  console.log('全部通过 ✓');
}

main().catch(e => { console.error('测试执行异常:', e.message); process.exit(1); });
