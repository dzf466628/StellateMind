#!/usr/bin/env node
'use strict';
// 头脑风暴看板 · 外部智能体标准写回脚本（协议的唯一实现，固化步骤防止漏做）
//
// 用法:
//   node process-queue.js <result.json> [--dir <工作目录>] [--no-lock]
//   node process-queue.js - --dir <工作目录>          # 从 stdin 读 JSON，省掉落盘临时文件
//
// result.json:
//   {"requestId":"q_xxx","type":"expand","nodeId":"b1","branches":[{"label":"..","detail":".."}]}
//   {"requestId":"q_xxx","type":"new-topic","topic":"..","branches":[{"label":"..","detail":"..","children":[{"label":"..","detail":".."}]}]}
//
// 固定流程（顺序不可省）:
//   解析参数 → 上锁 → 打 busy 心跳 → 读图 → 校验 → 追加节点 → 单根校验
//   → 原子写回主题文件 → 按 requestId 幂等出队 → 写心跳/释放锁
//
// 数据落在哪：多主题模式（有 current.txt 或传了 --topic）写 topics/<主题>.json；
// 否则退回单主题 graph.json。new-topic 会新建/切换主题并更新 current.txt。
//
// 退出码: 0 成功 | 1 失败 | 2 用法错误 | 3 已有写入者持锁
const fs = require('fs');
const path = require('path');

const LOCK_STALE_MS = 180000;   // 与 serve.js 保持一致：超过此时长的锁视为陈旧可接管
const MAX_LABEL = 40;
const MAX_DETAIL = 120;

const USAGE = [
  '用法: node process-queue.js <result.json> [--dir <工作目录>] [--topic <主题名>] [--no-lock]',
  '      node process-queue.js - --dir <工作目录>        # 从 stdin 读 JSON',
  '',
  'result.json 形如:',
  '  {"requestId":"q_xxx","type":"expand","nodeId":"b1","branches":[{"label":"新分支","detail":"说明"}]}',
  '  {"requestId":"q_xxx","type":"new-topic","topic":"新主题","branches":[{"label":"一级","detail":"..","children":[{"label":"二级","detail":".."}]}]}',
  '',
  '--dir     指定工作目录（默认脚本所在目录，与 serve.js --dir 对齐）',
  '--topic   指定目标主题（默认读 current.txt；都没有时退回单主题 graph.json）',
  '--no-lock 跳过上锁（仅在你确认没有其它写入者时使用）'
].join('\n');

function parseArgs(argv) {
  const opts = { resultPath: null, dir: null, topic: null, lock: true, help: false, stdin: false };
  for (let i = 0; i < argv.length; i += 1) {
    const a = argv[i];
    if (a === '--dir' || a === '-d') { opts.dir = argv[i + 1] || null; i += 1; }
    else if (a === '--topic' || a === '-t') { opts.topic = argv[i + 1] || null; i += 1; }
    else if (a === '--no-lock') { opts.lock = false; }
    else if (a === '--help' || a === '-h') { opts.help = true; }
    else if (opts.resultPath === null) { opts.resultPath = a; }
  }
  if (opts.resultPath === '-') opts.stdin = true;
  return opts;
}

const opts = parseArgs(process.argv.slice(2));
if (opts.help) { console.log(USAGE); process.exit(0); }
if (!opts.resultPath) { console.error(USAGE); process.exit(2); }

const dir = path.resolve(opts.dir || __dirname);
const topicsDir = path.join(dir, 'topics');
const currentFile = path.join(dir, 'current.txt');
const queuePath = path.join(dir, 'pending.jsonl');
const lockPath = path.join(dir, 'agent.lock');
const heartbeatPath = path.join(dir, 'agent.heartbeat');

function readCurrentTopic() {
  try { return fs.readFileSync(currentFile, 'utf8').trim(); } catch (e) { return ''; }
}
function graphFileFor(topic) {
  return topic ? path.join(topicsDir, topic + '.json') : path.join(dir, 'graph.json');
}

function fail(msg, code) {
  console.error('FAIL: ' + msg);
  process.exit(code || 1);
}
function cleanLabel(v) { return String(v == null ? '' : v).trim().slice(0, MAX_LABEL); }
function cleanDetail(v) { return String(v == null ? '' : v).trim().slice(0, MAX_DETAIL); }

// ★ 原子写：先写同目录临时文件再 rename。直接覆盖写一旦中断就会留下半截 JSON，
// 前端 readJsonFile 解析失败 → 整个看板变空白。
function writeTextAtomic(filePath, text) {
  const tmp = filePath + '.' + process.pid + '.tmp';
  fs.writeFileSync(tmp, text, 'utf8');
  fs.renameSync(tmp, filePath);
}
function writeJsonAtomic(filePath, value) {
  writeTextAtomic(filePath, JSON.stringify(value, null, 2));
}

function writeHeartbeat(busy) {
  try {
    fs.writeFileSync(heartbeatPath, JSON.stringify({
      ts: Date.now(), iso: new Date().toISOString(), busy: !!busy, source: 'process-queue'
    }), 'utf8');
  } catch (e) {}
}

function lockAgeMs() {
  try { return Date.now() - fs.statSync(lockPath).mtimeMs; } catch (e) { return null; }
}

let locked = false;
function acquireLock() {
  if (!opts.lock) return;
  const age = lockAgeMs();
  if (age !== null && age < LOCK_STALE_MS) {
    fail('已有写入者持有锁（' + Math.round(age / 1000) + ' 秒前写入，未超过 '
      + (LOCK_STALE_MS / 1000) + ' 秒视为有效）。若确认对方已死，删除 ' + lockPath + '，或加 --no-lock。', 3);
  }
  fs.writeFileSync(lockPath, JSON.stringify({
    ts: Date.now(), iso: new Date().toISOString(), pid: process.pid, source: 'process-queue'
  }), 'utf8');
  locked = true;
}
function releaseAll() {
  writeHeartbeat(false);                      // 干完活要宣告「我不忙了」，否则界面一直显示离线
  if (locked) { try { fs.unlinkSync(lockPath); } catch (e) {} locked = false; }
}
process.on('exit', releaseAll);
process.on('SIGINT', function () { releaseAll(); process.exit(130); });
process.on('SIGTERM', function () { releaseAll(); process.exit(143); });

function readQueueLines() {
  try { return fs.readFileSync(queuePath, 'utf8').split('\n').filter(Boolean); } catch (e) { return []; }
}
function parseLines(lines) {
  return lines.map(function (line) {
    try { return JSON.parse(line); } catch (e) { return null; }
  }).filter(Boolean);
}

try {
  const raw = opts.stdin ? fs.readFileSync(0, 'utf8') : fs.readFileSync(path.resolve(opts.resultPath), 'utf8');
  let result;
  try { result = JSON.parse(raw); }
  catch (e) { fail('result JSON 解析失败: ' + e.message); }

  acquireLock();
  writeHeartbeat(true);

  const qLines = readQueueLines();
  const qItems = parseLines(qLines);

  // ---- 幂等：先确定这次在回答哪条队列请求 ----
  let matched = null;
  if (result.requestId) {
    matched = qItems.filter(function (i) { return i.id === result.requestId; })[0] || null;
    if (!matched) {
      // 该请求已被别的写入者消费掉 → 不重复生成，也不动队列
      releaseAll();
      console.log('SKIP: 请求 ' + result.requestId + ' 已不在队列中（已处理过），未重复写入');
      process.exit(0);
    }
    if (matched.type && result.type && matched.type !== result.type) {
      fail('requestId ' + result.requestId + ' 是 ' + matched.type + ' 请求，与本次 type=' + result.type + ' 不符');
    }
  } else {
    matched = qItems.filter(function (i) {
      if (i.type !== result.type) return false;
      return result.type === 'expand' ? i.nodeId === result.nodeId : i.topic === result.topic;
    })[0] || null;
    if (matched) console.log('INFO: 未传 requestId，按 type/目标自动匹配到 ' + matched.id);
    else console.log('WARN: 队列中没有匹配的请求，仍继续写入（无法去重，重复调用会重复生成）');
  }

  // ---- 定位目标主题与图文件 ----
  // new-topic 的目标由 result.topic 决定（可能新建一个主题并切过去）；
  // expand 的目标是当前主题（--topic 优先，其次 current.txt，最后单主题 graph.json）。
  let topic = opts.topic || readCurrentTopic() || '';
  if (result.type === 'new-topic') topic = cleanLabel(result.topic) || topic || '未命名主题';
  const graphPath = graphFileFor(topic);

  let g = null;
  if (result.type === 'new-topic') {
    let existing = null;
    try { existing = JSON.parse(fs.readFileSync(graphPath, 'utf8')); } catch (e) { existing = null; }
    // ★ 已存在且非空的主题绝不静默覆盖：整块重做必须显式声明 replace:true
    if (existing && Array.isArray(existing.nodes) && existing.nodes.length && result.replace !== true) {
      fail('主题「' + topic + '」已存在且已有 ' + existing.nodes.length + ' 个节点。'
        + '整块重做请在 result 里加 "replace":true；想接着展开就改用 type:"expand"（用 POST /api/topic 先切换主题）。');
    }
    g = existing && typeof existing === 'object'
      ? existing
      : { topic: topic, diverge: 'balanced', divergeLevel: 50, createdAt: new Date().toISOString(), nodes: [] };
  } else {
    if (!fs.existsSync(graphPath)) {
      fail('图文件不存在: ' + graphPath
        + (topic ? '（主题「' + topic + '」）' : '（当前无主题，且没有 graph.json）'));
    }
    g = JSON.parse(fs.readFileSync(graphPath, 'utf8'));
  }
  if (!Array.isArray(g.nodes)) fail('图结构异常：nodes 不是数组（' + graphPath + '）');

  const stamp = Date.now().toString(36);
  let added = 0;
  let skipped = 0;
  const branchList = Array.isArray(result.branches) ? result.branches : [];

  if (result.type === 'new-topic') {
    const branches = branchList.filter(function (b) { return cleanLabel(b && b.label); });
    skipped += branchList.length - branches.length;
    if (!branches.length) fail('new-topic 必须提供至少一个带非空 label 的 branches');
    const name = cleanLabel(result.topic) || cleanLabel(g.topic) || '未命名主题';
    g.topic = name;
    g.nodes = [{
      id: 'root', parent: null, label: name,
      detail: cleanDetail(result.detail) || '发散模式 · AI 生成', favorite: false
    }];
    branches.forEach(function (b, i) {
      const bid = 'g' + stamp + '-' + i;
      g.nodes.push({
        id: bid, parent: 'root', label: cleanLabel(b.label),
        detail: cleanDetail(b.detail), favorite: false
      });
      const kids = Array.isArray(b.children) ? b.children : [];
      kids.forEach(function (c, j) {
        if (!cleanLabel(c && c.label)) { skipped += 1; return; }   // 缺 label 的二级分支直接丢弃，不写入无标题节点
        g.nodes.push({
          id: bid + '-' + j, parent: bid, label: cleanLabel(c.label),
          detail: cleanDetail(c.detail), favorite: false
        });
      });
    });
    added = g.nodes.length - 1;
  } else if (result.type === 'expand') {
    const target = g.nodes.filter(function (n) { return n.id === result.nodeId; })[0];
    if (!target) fail('目标节点不存在: ' + result.nodeId);
    const branches = branchList.filter(function (b) { return cleanLabel(b && b.label); });
    skipped += branchList.length - branches.length;
    if (!branches.length) fail('expand 必须提供至少一个带非空 label 的 branches');
    branches.forEach(function (c, j) {
      g.nodes.push({
        id: result.nodeId + '-g' + stamp + j, parent: result.nodeId,
        label: cleanLabel(c.label), detail: cleanDetail(c.detail), favorite: false
      });
    });
    added = branches.length;
    delete target.pending;   // ★ 生成完成必须停止流光
  } else {
    fail('不支持的 type: ' + result.type + '（应为 expand 或 new-topic）');
  }

  // ★ 单根校验：写盘前拦住「第二个根节点」，否则前端只认第一个，树结构会静默错乱
  const roots = g.nodes.filter(function (n) { return !n.parent; });
  if (roots.length !== 1) fail('写入后根节点数为 ' + roots.length + '（应为 1），已中止，未写盘');

  g.updatedAt = new Date().toISOString();
  try { fs.mkdirSync(path.dirname(graphPath), { recursive: true }); } catch (e) {}
  writeJsonAtomic(graphPath, g);
  // new-topic 建/切主题后要把 current.txt 指过去，界面才会切到新主题
  if (result.type === 'new-topic') writeTextAtomic(currentFile, topic);

  // ---- 出队：按 id 精确移除；matched 为空时绝不动队列（不能误删别人的请求）----
  let remaining = qLines.length;
  if (matched) {
    let rest = qLines.filter(function (line) {
      try { return JSON.parse(line).id !== matched.id; } catch (e) { return true; }
    });
    if (rest.length === qLines.length) {
      // 历史数据没有 id，退化为按 type + 目标移除第一条
      let removed = false;
      rest = qLines.filter(function (line) {
        if (removed) return true;
        try {
          const it = JSON.parse(line);
          const same = it.type === matched.type && (matched.type === 'expand'
            ? it.nodeId === matched.nodeId : it.topic === matched.topic);
          if (same) { removed = true; return false; }
        } catch (e) {}
        return true;
      });
    }
    writeTextAtomic(queuePath, rest.length ? rest.join('\n') + '\n' : '');
    remaining = rest.length;
  }

  releaseAll();
  console.log('OK: 新增 ' + added + ' 节点'
    + (skipped ? ('，跳过 ' + skipped + ' 条缺少 label 的分支') : '')
    + '，剩余 ' + remaining + ' 条队列，共 ' + g.nodes.length + ' 节点');
} catch (err) {
  fail(String((err && err.message) || err));
}