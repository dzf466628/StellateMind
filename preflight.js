#!/usr/bin/env node
'use strict';
// StellateMind · 起飞前环境自检（只读，不改任何文件）
//
// 用法: node preflight.js [--dir <工作目录>] [--port 3210]
//
// 智能体在动手前先跑这个：一次性确认「能不能读图、能不能写盘、队列里有什么活、
// 有没有别人在写、服务在不在跑、写回脚本能不能用」，并给出下一步该做什么。
//
// 退出码: 0 一切就绪 | 1 有阻塞项需要处理
const fs = require('fs');
const path = require('path');
const { spawnSync } = require('child_process');

function parseArgs(argv) {
  const opts = { dir: null, port: 3210, help: false };
  for (let i = 0; i < argv.length; i += 1) {
    const a = argv[i];
    if (a === '--dir' || a === '-d') { opts.dir = argv[i + 1] || null; i += 1; }
    else if (a === '--port' || a === '-p') { opts.port = parseInt(argv[i + 1], 10) || 3210; i += 1; }
    else if (a === '--help' || a === '-h') { opts.help = true; }
  }
  return opts;
}

const opts = parseArgs(process.argv.slice(2));
if (opts.help) {
  console.log('用法: node preflight.js [--dir <工作目录>] [--port 3210]');
  process.exit(0);
}

const dir = path.resolve(opts.dir || __dirname);
const topicsDir = path.join(dir, 'topics');
const currentFile = path.join(dir, 'current.txt');
const queuePath = path.join(dir, 'pending.jsonl');
const lockPath = path.join(dir, 'agent.lock');
const heartbeatPath = path.join(dir, 'agent.heartbeat');
const scriptPath = path.join(dir, 'process-queue.js');

const LOCK_STALE_MS = 180000;
const LOCK_ACTIVE_MS = 120000;

// 多主题：current.txt 记活跃主题，数据在 topics/<主题>.json；
// 没有 current.txt 时退回单主题 graph.json（兼容旧目录）。
let currentTopic = '';
try { currentTopic = fs.readFileSync(currentFile, 'utf8').trim(); } catch (e) { currentTopic = ''; }
const graphPath = currentTopic ? path.join(topicsDir, currentTopic + '.json') : path.join(dir, 'graph.json');

const lines = [];
const blockers = [];
const notes = [];

function say(tag, text) {
  lines.push('[' + tag + '] ' + text);
}
function blocker(text, fix) {
  say('!!', text);
  blockers.push({ text: text, fix: fix });
}
function note(text, fix) {
  say('--', text);
  if (fix) notes.push({ text: text, fix: fix });
}
function ok(text) { say('ok', text); }

// ---------- 1. 运行环境 ----------
say('ok', 'node ' + process.version + ' / 平台 ' + process.platform);
say('ok', '工作目录 ' + dir);

// ---------- 2. 工作目录可写性（最关键的一项）----------
// 整套协议建立在「能本地写文件」之上；写不了就直接判定此环境不适用，别浪费时间
let writable = false;
try {
  const probe = path.join(dir, '.preflight-' + process.pid + '.tmp');
  fs.writeFileSync(probe, 'probe', 'utf8');
  fs.unlinkSync(probe);
  writable = true;
} catch (e) { writable = false; }

if (writable) {
  ok('工作目录可写（这是整套协议的前提）');
} else {
  blocker('工作目录不可写 —— 本 skill 依赖本地写回主题文件，此环境无法驱动看板',
    '换一个 agent 会话（需要有本地文件读写工具），或把工作目录放到可写位置后重试');
}

// ---------- 3. 主题与图数据健康 ----------
let graph = null;
let queueItems = [];
let topicNames = [];
try {
  topicNames = fs.readdirSync(topicsDir).filter(function (f) { return f.endsWith('.json'); })
    .map(function (f) { return f.slice(0, -5); });
} catch (e) { topicNames = []; }

if (currentTopic) {
  ok('当前主题「' + currentTopic + '」（current.txt）· topics/ 下共 ' + topicNames.length + ' 个主题');
  if (topicNames.indexOf(currentTopic) === -1) {
    blocker('current.txt 指向的主题「' + currentTopic + '」在 topics/ 里不存在',
      '恢复该主题文件，或把 current.txt 改成现有主题（' + (topicNames.join('、') || '暂无') + '）');
  }
} else if (topicNames.length) {
  note('没有 current.txt，但有 ' + topicNames.length + ' 个主题存档 —— 界面会退回单主题模式',
    '要切到某个主题: POST /api/topic {"name":"..."}，或直接写 current.txt');
} else {
  note('没有 current.txt 也没有 topics/ 主题', '新建主题: POST /api/topic/new {"name":"主题名"}');
}

try {
  graph = JSON.parse(fs.readFileSync(graphPath, 'utf8'));
} catch (e) {
  if (fs.existsSync(graphPath)) {
    blocker('主题文件读取失败: ' + graphPath + ' —— ' + e.message, '文件损坏可从备份恢复');
  } else if (currentTopic) {
    blocker('找不到主题文件: ' + graphPath, '确认 --dir 与 current.txt 指向一致');
  }
}

try {
  queueItems = fs.readFileSync(queuePath, 'utf8').split('\n').filter(Boolean).map(function (l) {
    try { return JSON.parse(l); } catch (e) { return null; }
  }).filter(Boolean);
} catch (e) { queueItems = []; }

if (graph) {
  if (!Array.isArray(graph.nodes) || !graph.nodes.length) {
    blocker('主题文件里 nodes 不是非空数组', '检查文件结构，或从备份恢复');
  } else {
    const ids = {};
    graph.nodes.forEach(function (n) { if (n && n.id) ids[n.id] = true; });
    const roots = graph.nodes.filter(function (n) { return n && !n.parent; });
    const orphans = graph.nodes.filter(function (n) { return n && n.parent && !ids[n.parent]; });
    const noLabel = graph.nodes.filter(function (n) { return n && !String(n.label || '').trim(); });
    const favs = graph.nodes.filter(function (n) { return n && n.favorite; });
    ok('主题数据可读：' + graph.nodes.length + ' 节点 · 主题「' + (graph.topic || '未命名') + '」· 收藏 ' + favs.length);

    if (roots.length !== 1) {
      blocker('根节点有 ' + roots.length + ' 个（应为 1）：' + roots.map(function (n) { return n.id; }).join(', ')
        + ' —— 前端只认第一个，树结构会错乱',
        '把多余根节点的 parent 指回 root（或删掉），再重跑本检查');
    } else { ok('根节点唯一: ' + roots[0].id); }

    if (orphans.length) {
      blocker('有 ' + orphans.length + ' 个孤儿节点（parent 不存在）: '
        + orphans.slice(0, 5).map(function (n) { return n.id; }).join(', '),
        '修正这些节点的 parent，或删除');
    }
    if (noLabel.length) {
      blocker('有 ' + noLabel.length + ' 个节点缺 label: '
        + noLabel.slice(0, 5).map(function (n) { return n.id; }).join(', '),
        '补上 label 或删除这些节点');
    }
  }
}

// ---------- 4. 队列 ----------
const noIdItems = queueItems.filter(function (i) { return !i.id; });
if (!queueItems.length) {
  ok('队列为空，当前没有待生成的请求');
} else {
  ok('队列 ' + queueItems.length + ' 条待处理：');
  queueItems.slice(0, 10).forEach(function (i, n) {
    lines.push('     ' + (n + 1) + '. id=' + (i.id || '(无 id，历史数据)')
      + ' type=' + i.type + ' 目标=' + (i.nodeId || i.topic || '?')
      + (i.label ? ' 「' + i.label + '」' : '')
      + (i.divergeLevel != null ? ' 发散度=' + i.divergeLevel : ''));
  });
  if (queueItems.length > 10) lines.push('     … 其余 ' + (queueItems.length - 10) + ' 条');
  if (noIdItems.length) {
    note('有 ' + noIdItems.length + ' 条请求没有 id（无法幂等出队，只能按 type+目标匹配）',
      '正常写回即可，脚本会自动退化为精确匹配');
  }
}

// ---------- 5. pending 标记与队列是否自洽（卡死流光自检）----------
if (graph && Array.isArray(graph.nodes)) {
  const queuedTargets = {};
  queueItems.forEach(function (i) { if (i.nodeId) queuedTargets[i.nodeId] = true; });
  const stuck = graph.nodes.filter(function (n) { return n && n.pending && !queuedTargets[n.id]; });
  if (stuck.length) {
    note('有 ' + stuck.length + ' 个节点标着 pending 但队列里没有对应请求（界面会一直显示生成中）: '
      + stuck.slice(0, 5).map(function (n) { return n.id; }).join(', '),
      '给这些节点发一次 patch 清除 pending，或重新入队再生成');
  } else if (graph.nodes.some(function (n) { return n && n.pending; })) {
    ok('pending 标记与队列一致（等待中的节点确实有对应请求）');
  }
}

// ---------- 6. 写入锁 ----------
let lockAge = null;
try { lockAge = Date.now() - fs.statSync(lockPath).mtimeMs; } catch (e) { lockAge = null; }
if (lockAge === null) {
  ok('没有写入锁，可以安全写回');
} else if (lockAge < LOCK_ACTIVE_MS) {
  blocker('有写入者持锁（' + Math.round(lockAge / 1000) + ' 秒前，在 '
    + (LOCK_ACTIVE_MS / 1000) + ' 秒有效窗内）—— 现在写回会被拒绝（退出码 3）',
    '等对方结束，或确认它已死再删除 agent.lock');
} else if (lockAge < LOCK_STALE_MS) {
  note('锁处于模糊区（' + Math.round(lockAge / 1000) + ' 秒前，介于 '
    + (LOCK_ACTIVE_MS / 1000) + '-' + (LOCK_STALE_MS / 1000) + ' 秒）：脚本仍会拒绝，但它多半已死',
    '再等一会儿，或删除 agent.lock 后重试');
} else {
  note('锁已陈旧（' + Math.round(lockAge / 1000) + ' 秒前，超过 '
    + (LOCK_STALE_MS / 1000) + ' 秒），持有者大概率已死',
    '删除 agent.lock 后再写回（脚本也会自动接管陈旧锁）');
}

// ---------- 7. 心跳（界面当前显示什么）----------
// 与 serve.js /api/agent-status 一致：busy 在 120 秒内都算「生成中」，
// 非 busy 心跳只在 9 秒内算「在线」。
try {
  const hb = JSON.parse(fs.readFileSync(heartbeatPath, 'utf8'));
  const age = hb.ts ? Date.now() - hb.ts : null;
  let shown = '离线';
  if (age !== null && hb.busy && age < 120000) shown = '生成中';
  else if (age !== null && age < 9000) shown = '在线';
  ok('心跳：界面此刻显示「' + shown + '」'
    + (age !== null ? '（' + Math.round(age / 1000) + ' 秒前）' : '(无记录)'));
} catch (e) {
  note('无心跳文件，界面显示「离线」', '写回后脚本会自动写心跳，无需处理');
}

// ---------- 8. 写回脚本可用 ----------
if (!fs.existsSync(scriptPath)) {
  blocker('找不到 process-queue.js（写回协议的唯一实现）', '确认 --dir 指向 StellateMind 目录');
} else {
  const r = spawnSync(process.execPath, [scriptPath, '--help'], { encoding: 'utf8', stdio: 'pipe' });
  if (r.status === 0) ok('process-queue.js 可用');
  else blocker('process-queue.js 执行异常（exit=' + r.status + '）', '检查 node 环境与文件完整性');
}

// ---------- 9. 服务是否在跑（只影响人能否看到界面）----------
// ★ 必须核对服务的工作目录：如果 3210 上跑的是另一个副本，你写本目录用户根本看不到，
//   会白干一整轮。这一项比「服务是否在跑」重要得多。
// 用 realpath 归一后再比：目录可能是指向同一份数据的符号链接 / junction
// （比如技能目录指向桌面主线），字面路径不同但其实是同一个地方，不能误报。
function sameDir(a, b) {
  function norm(p) {
    let full = path.resolve(p);
    try { full = fs.realpathSync(full); } catch (e) { /* 目录不存在就按字面比 */ }
    return process.platform === 'win32' ? full.toLowerCase() : full;
  }
  return norm(a) === norm(b);
}

async function checkServer() {
  const url = 'http://127.0.0.1:' + opts.port;
  try {
    const ctl = new AbortController();
    const t = setTimeout(function () { ctl.abort(); }, 1200);
    const res = await fetch(url + '/api/health', { signal: ctl.signal });
    clearTimeout(t);
    const j = await res.json();
    if (!j || !j.ok) {
      note('端口 ' + opts.port + ' 有响应但不是 StellateMind 服务', '换端口确认，或在 --port 指定正确端口');
    } else if (sameDir(j.workDir, dir)) {
      ok('服务在跑 ' + url + '，且工作目录与本目录一致');
    } else {
      blocker('端口 ' + opts.port + ' 上跑的服务指向另一个目录：' + j.workDir
        + ' —— 你写本目录（' + dir + '）用户在界面上看不到',
        '先确认目标：要写正在被服务的那个目录，就用 --dir "' + j.workDir
        + '" 重跑本检查；要写本目录，先停掉那个服务再 node serve.js --dir "' + dir + '"');
    }
  } catch (e) {
    note('服务未在 ' + opts.port + ' 端口运行 —— 用户此刻看不到界面（不影响写回）',
      '需要界面时启动: node serve.js --dir "' + dir + '"（端口被占用会自动 +1）');
  }
}

checkServer().then(function () {
  console.log('StellateMind preflight · ' + dir);
  console.log(lines.join('\n'));
  console.log('');
  if (blockers.length) {
    console.log('结论: 有 ' + blockers.length + ' 项阻塞，先处理再动手');
    blockers.forEach(function (b, i) {
      console.log('  ' + (i + 1) + '. ' + b.text);
      console.log('     → ' + b.fix);
    });
    process.exit(1);
  }
  console.log('结论: 环境就绪，可以' + (queueItems.length ? '消费队列（' + queueItems.length + ' 条）' : '开始工作'));
  if (notes.length) {
    console.log('提示（不阻塞）:');
    notes.forEach(function (n) {
      console.log('  · ' + n.text);
      console.log('    → ' + n.fix);
    });
  }
  process.exit(0);
});