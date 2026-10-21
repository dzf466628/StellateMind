// 版本号 +1：tauri.conf.json / Cargo.toml / installer.iss 三处同步。
// 打包前跑一次：node scripts/bump-version.mjs
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const conf = path.join(root, 'src-tauri/tauri.conf.json');
const cargo = path.join(root, 'src-tauri/Cargo.toml');
const iss = path.join(root, 'installer.iss');

let confText = fs.readFileSync(conf, 'utf8');
const m = confText.match(/"version":\s*"(\d+)\.(\d+)\.(\d+)"/);
if (!m) { console.error('未在 tauri.conf.json 找到版本号'); process.exit(1); }
const newVer = `${m[1]}.${m[2]}.${Number(m[3]) + 1}`;

fs.writeFileSync(conf, confText.replace(/"version":\s*"[\d.]+"/, `"version": "${newVer}"`));
fs.writeFileSync(cargo, fs.readFileSync(cargo, 'utf8').replace(/^version = "[\d.]+"/m, `version = "${newVer}"`));
fs.writeFileSync(iss, fs.readFileSync(iss, 'utf8').replace(/#define MyAppVersion "[\d.]+"/, `#define MyAppVersion "${newVer}"`));
console.log(`版本已升到 ${newVer}（三处已同步）`);
