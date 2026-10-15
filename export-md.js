#!/usr/bin/env node
'use strict';

// 导出当前主题为 Markdown（大纲 + 使用说明）
// 用法: node export-md.js [--topic <name>] [--out <file>]

const fs = require('fs');
const path = require('path');

const args = process.argv.slice(2);
let dir = __dirname;
let topic = null;
let out = null;
for (let i = 0; i < args.length; i += 1) {
  if (args[i] === '--dir') dir = args[i += 1];
  else if (args[i] === '--topic' || args[i] === '-t') topic = args[i += 1];
  else if (args[i] === '--out' || args[i] === '-o') out = args[i += 1];
}
if (!topic) {
  try { topic = fs.readFileSync(path.join(dir, 'current.txt'), 'utf8').trim(); } catch (e) { topic = ''; }
}
const graphPath = topic ? path.join(dir, 'topics', topic + '.json') : path.join(dir, 'graph.json');
if (!fs.existsSync(graphPath)) {
  console.error('主题文件不存在: ' + graphPath);
  process.exit(1);
}
const g = JSON.parse(fs.readFileSync(graphPath, 'utf8'));
const nodes = Array.isArray(g.nodes) ? g.nodes : [];

const childrenOf = {};
let root = null;
nodes.forEach(function (n) {
  if (n.parent === null || n.parent === undefined) root = n;
  else {
    (childrenOf[n.parent] = childrenOf[n.parent] || []).push(n);
  }
});

function line(label, detail, depth) {
  const indent = new Array(depth).fill('  ').join('');
  const head = depth === 0 ? '- **' + label + '**' : '- ' + label;
  return indent + head + (detail ? '：' + detail : '');
}
function walk(id, depth, outLines) {
  (childrenOf[id] || []).forEach(function (n) {
    outLines.push(line(n.label, n.detail || '', depth));
    walk(n.id, depth + 1, outLines);
  });
}

const outline = [];
if (root) walk(root.id, 0, outline);
else walk(null, 0, outline);

const now = new Date();
const divergeText = (typeof g.divergeLevel === 'number')
  ? g.divergeLevel + '/100'
  : (g.diverge || 'balanced');

const md = [];
md.push('# ' + (g.topic || topic || '头脑风暴'));
md.push('');
md.push('> 头脑风暴导出 · ' + now.toISOString() + ' · 发散度 ' + divergeText + ' · 共 '
  + nodes.length + ' 个节点');
md.push('');
md.push('## 大纲');
md.push('');
if (outline.length) md.push(outline.join('\n'));
else md.push('（暂无分支）');
md.push('');
md.push('## 使用说明（网页工具）');
md.push('');
md.push([
  '- 启动服务：在本 skill 目录运行 `node serve.js`，浏览器打开终端提示的地址（默认 http://127.0.0.1:3210）。',
  '- 左键点击节点：聚焦该节点邻域、子树重新排布；点空白处或面包屑返回全局。',
  '- 右键节点：可让 AI 展开分支、加入批量预选、点赞收藏、编辑文字、删除或收起子分支。',
  '- 批量展开：右键逐个「加入批量预选」，在顶部批量栏点「全部展开」，AI 会依次生成。',
  '- 思维发散度：顶部滑块调节（收敛 / 平衡 / 发散），影响 AI 联想风格。',
  '- 多主题：每个主题在 `topics/` 下独立存档；新建或切换主题由对话中的 AI 引导完成。',
  '- 状态灯：右上角显示 AI 在线 / 生成中 / 离线，以及队列待处理数量。',
  '- 重新导出：运行 `node export-md.js` 即可刷新本文件。'
].join('\n'));
md.push('');
md.push('');

const safeName = (g.topic || topic || 'brainstorm').replace(/[\\/:*?"<>|]+/g, '_').trim() || 'brainstorm';
const outPath = out || path.join(dir, 'exports', safeName + '.md');
fs.mkdirSync(path.dirname(outPath), { recursive: true });
fs.writeFileSync(outPath, md.join('\n'), 'utf8');
console.log('已导出: ' + outPath + '（' + outline.length + ' 行大纲）');
