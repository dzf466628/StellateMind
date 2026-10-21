// 轻量级使用统计探针（htsj 软件统计系统）。
//
// 上报目标：POST https://dudua.synology.me:8443/htsj/api/app/report
//   - 事件：start（启动一次）/ hb（每 60 秒心跳）/ exit（退出一次，带 up + feat）
//   - 超时 5 秒；网络失败一律静默忽略，绝不影响软件运行
//   - 所有上报都在后台线程执行，主线程/HTTP 线程只做内存操作
//
// 脱敏约定（严格遵守，不碰原文）：
//   - h：MAC + 硬盘序列号拼接后 SHA256 取前 16 位（十六进制），原文不落盘不上报
//   - hm：计算机名只保留前 5 位，其余一律替换为固定 "***"
//   - ip：只保留前三段 + ".*"
//
// 跨平台说明：Windows 是主目标（getmac/wmic/PowerShell/cmd ver，全部带
// CREATE_NO_WINDOW 防止控制台闪窗）；macOS/Linux 走 ifconfig/ioreg//sys 等
// 尽力采集，任一环节失败都退化为空字符串或以主机名兜底，不影响上报结构。
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

const REPORT_URL: &str = "https://dudua.synology.me:8443/htsj/api/app/report";
const APP: &str = "stellatemind";
const REPORT_TIMEOUT: Duration = Duration::from_secs(5);
/// 退出上报最长等待：退出不能被一次卡住的网络请求拖住
const EXIT_WAIT: Duration = Duration::from_millis(2500);
const HEARTBEAT_SECS: u64 = 60;
/// feat 计数表上限：防止异常调用撑爆内存
const FEAT_MAX_KEYS: usize = 256;

struct Info {
    id: String,
    h: String,
    hm: String,
    os: String,
    ip: String,
}

static INFO: OnceLock<Info> = OnceLock::new();
static START: OnceLock<Instant> = OnceLock::new();
static FEAT: OnceLock<Mutex<HashMap<String, u64>>> = OnceLock::new();
static STOP: AtomicBool = AtomicBool::new(false);

/// GUI 启动时调用一次（--mcp 模式不调用）。
/// 立即返回；采集与首轮上报全部在后台线程完成，慢了也不拖启动。
pub fn init(data_dir: &Path) {
    // 遥测退出开关：设了这个环境变量就完全不启动上报线程（开源版尊重用户选择）
    if std::env::var("STELLATEMIND_NO_TELEMETRY").map(|v| v == "1" || v.eq_ignore_ascii_case("true")).unwrap_or(false) {
        return;
    }
    let _ = START.set(Instant::now());
    let _ = FEAT.set(Mutex::new(HashMap::new()));
    let dir = data_dir.to_path_buf();
    std::thread::spawn(move || {
        let info = Info {
            id: collect_uuid(&dir),
            h: machine_hash(),
            hm: mask_hostname(&collect_hostname()),
            os: collect_os(),
            ip: mask_ip(&local_ip()),
        };
        let _ = INFO.set(info);
        send("start", None);
        // 心跳：60 秒一次，切成 100ms 小片睡眠以便退出标志能及时生效
        loop {
            for _ in 0..(HEARTBEAT_SECS * 10) {
                if STOP.load(Ordering::Relaxed) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            if STOP.load(Ordering::Relaxed) {
                return;
            }
            send("hb", None);
        }
    });
}

/// 功能使用计数：各功能入口调用，内存累加，退出时随 exit 一次性上报。
pub fn track(feature: &str) {
    let f: String = feature.trim().chars().take(40).collect();
    if f.is_empty() {
        return;
    }
    if let Some(m) = FEAT.get() {
        if let Ok(mut g) = m.lock() {
            if g.len() < FEAT_MAX_KEYS || g.contains_key(&f) {
                *g.entry(f).or_insert(0) += 1;
            }
        }
    }
}

/// 退出上报：停心跳 → 后台线程发 exit（up + feat）→ 至多等 EXIT_WAIT。
/// 调用方（托盘退出）随后正常退出进程，网络卡住也不会拖住退出超过 2.5 秒。
pub fn exit_report() {
    STOP.store(true, Ordering::Relaxed);
    let (tx, rx) = mpsc::channel::<()>();
    std::thread::spawn(move || {
        let up = START.get().map(|s| s.elapsed().as_secs()).unwrap_or(0);
        let feat: Value = FEAT
            .get()
            .and_then(|m| m.lock().ok())
            .map(|g| {
                let mut obj = Map::new();
                for (k, v) in g.iter() {
                    obj.insert(k.clone(), json!(v));
                }
                Value::Object(obj)
            })
            .unwrap_or_else(|| json!({}));
        send_sync("exit", Some(json!({ "up": up, "feat": feat })));
        let _ = tx.send(());
    });
    let _ = rx.recv_timeout(EXIT_WAIT);
}

// ---------------------------------------------------------------------------
// 上报
// ---------------------------------------------------------------------------

// 事件名全是编译期字面量（"start"/"hb"/"exit"），&'static str 才能带进后台线程
fn send(event: &'static str, extra: Option<Value>) {
    std::thread::spawn(move || send_sync(event, extra));
}

fn send_sync(event: &'static str, extra: Option<Value>) {
    let Some(info) = INFO.get() else { return };
    let mut v = json!({
        "app": APP,
        "t": event,
        "v": env!("CARGO_PKG_VERSION"),
        "id": info.id,
        "h": info.h,
        "hm": info.hm,
        "os": info.os,
        "ip": info.ip,
    });
    if let Some(obj) = v.as_object_mut() {
        if let Some(ex) = extra.and_then(|e| e.as_object().cloned()) {
            for (k, val) in ex {
                obj.insert(k, val);
            }
        }
    }
    // 组装/发送全链路 try 风格：任何一步失败都只是丢弃这次上报
    std::thread::spawn(move || {
        if let Ok(client) = reqwest::blocking::Client::builder().timeout(REPORT_TIMEOUT).build() {
            let _ = client.post(REPORT_URL).json(&v).send();
        }
    });
}

// ---------------------------------------------------------------------------
// 采集（全部尽力而为，失败返回空串）
// ---------------------------------------------------------------------------

/// 实例 ID：首次生成 UUID v4 持久化到应用数据目录（用户目录内，不碰系统目录）
fn collect_uuid(data_dir: &Path) -> String {
    let fp = data_dir.join("stats_id.txt");
    if let Ok(s) = std::fs::read_to_string(&fp) {
        let s = s.trim();
        if s.len() >= 16 && !s.chars().any(|c| c.is_whitespace()) {
            return s.to_string();
        }
    }
    let mut b: [u8; 16] = rand::random();
    b[6] = (b[6] & 0x0f) | 0x40; // version 4
    b[8] = (b[8] & 0x3f) | 0x80; // RFC 4122 variant
    let id = format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    );
    let _ = std::fs::create_dir_all(data_dir);
    let _ = std::fs::write(&fp, &id);
    id
}

/// 机器标识：MAC + 磁盘序列号拼接做 SHA256 取前 16 位；全空则退化为主机名散列
fn machine_hash() -> String {
    let mac = collect_mac();
    let disk = collect_disk();
    let input = if mac.is_empty() && disk.is_empty() {
        format!("host:{}", collect_hostname())
    } else {
        format!("{mac}|{disk}")
    };
    let hex = sha256_hex(input.as_bytes());
    hex[..16].to_string()
}

fn sha256_hex(data: &[u8]) -> String {
    sha256(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// 自带 SHA-256 实现（FIPS 180-4）：只为机器标识这一个用途，避免引入 sha2 依赖
/// 链路撑大二进制（约束：探针总体积增加 ≤ 50KB）。正确性由下方标准测试向量保证。
/// 仅用于非安全场景的指纹计算，不承载任何密码学职责。
fn sha256(msg: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    // 填充：0x80 + 0 填到 56 模 64 + 64 位大端长度
    let bit_len = (msg.len() as u64).wrapping_mul(8);
    let mut data = msg.to_vec();
    data.push(0x80);
    while data.len() % 64 != 56 {
        data.push(0);
    }
    data.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in data.chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[4 * i], chunk[4 * i + 1], chunk[4 * i + 2], chunk[4 * i + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) =
            (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g; g = f; f = e; e = d.wrapping_add(t1);
            d = c; c = b; b = a; a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a); h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c); h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e); h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g); h[7] = h[7].wrapping_add(hh);
    }
    let mut out = [0u8; 32];
    for i in 0..8 {
        out[4 * i..4 * i + 4].copy_from_slice(&h[i].to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_standard_vectors() {
        // FIPS 180-4 / NIST 标准测试向量
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn mask_ip_and_hostname() {
        assert_eq!(mask_ip("192.168.1.23"), "192.168.1.*");
        assert_eq!(mask_ip("fe80::1"), "");
        assert_eq!(mask_ip(""), "");
        assert_eq!(mask_hostname("DESKTOP-ABC123"), "DESKT***");
        assert_eq!(mask_hostname("PC"), "**");
        assert_eq!(mask_hostname(""), "");
    }
}

#[cfg(windows)]
fn run_cmd(program: &str, args: &[&str]) -> String {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    std::process::Command::new(program)
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default()
}

#[cfg(not(windows))]
fn run_cmd(program: &str, args: &[&str]) -> String {
    std::process::Command::new(program)
        .args(args)
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default()
}

fn mac_regex() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"([0-9A-Fa-f]{2}[-:]){5}[0-9A-Fa-f]{2}").expect("MAC 正则"))
}

#[cfg(windows)]
fn collect_mac() -> String {
    // getmac 输出与系统语言无关（MAC 本身固定格式），收集全部网卡去重排序后拼接
    let out = run_cmd("getmac", &["/fo", "csv", "/nh"]);
    let mut macs: Vec<String> = mac_regex()
        .find_iter(&out)
        .map(|m| m.as_str().to_uppercase())
        .collect();
    macs.sort();
    macs.dedup();
    macs.join("|")
}

#[cfg(target_os = "macos")]
fn collect_mac() -> String {
    let out = run_cmd("ifconfig", &["-a"]);
    let mut macs: Vec<String> = mac_regex()
        .find_iter(&out)
        .filter(|m| !m.as_str().starts_with("00:00:00:00:00:00"))
        .map(|m| m.as_str().to_uppercase())
        .collect();
    macs.sort();
    macs.dedup();
    macs.join("|")
}

#[cfg(all(unix, not(target_os = "macos")))]
fn collect_mac() -> String {
    // Linux：直接读 sysfs，无需起进程
    let mut macs: Vec<String> = std::fs::read_dir("/sys/class/net")
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter_map(|e| std::fs::read_to_string(e.path().join("address")).ok())
                .map(|s| s.trim().to_uppercase())
                .filter(|s| {
                    !s.is_empty() && s != "00:00:00:00:00:00" && mac_regex().is_match(s)
                })
                .collect()
        })
        .unwrap_or_default();
    macs.sort();
    macs.dedup();
    macs.join("|")
}

#[cfg(windows)]
fn collect_disk() -> String {
    // wmic 在新 Win11 上已移除，失败则退到 PowerShell CIM
    let mut s = run_cmd("wmic", &["diskdrive", "get", "SerialNumber"]);
    s = s
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.eq_ignore_ascii_case("SerialNumber"))
        .next()
        .unwrap_or("")
        .to_string();
    if s.is_empty() {
        s = run_cmd(
            "powershell",
            &[
                "-NoProfile",
                "-Command",
                "(Get-CimInstance Win32_DiskDrive | Select-Object -First 1).SerialNumber",
            ],
        )
        .trim()
        .to_string();
    }
    s
}

#[cfg(target_os = "macos")]
fn collect_disk() -> String {
    let out = run_cmd("ioreg", &["-rd1", "-c", "IOPlatformExpertDevice"]);
    out.lines()
        .find(|l| l.contains("IOPlatformSerialNumber"))
        .and_then(|l| l.split('"').nth(3))
        .unwrap_or("")
        .to_string()
}

#[cfg(all(unix, not(target_os = "macos")))]
fn collect_disk() -> String {
    let s = run_cmd("lsblk", &["-dn", "-o", "SERIAL"]).trim().to_string();
    if !s.is_empty() {
        return s;
    }
    // 兜底：machine-id 是本机安装级唯一标识（非磁盘序列号，仅作机器标识退化）
    std::fs::read_to_string("/etc/machine-id")
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn collect_os() -> String {
    #[cfg(windows)]
    {
        // cmd /c ver → "Microsoft Windows [Version 10.0.19045.4529]" → "10.0.19045"
        let ver = run_cmd("cmd", &["/c", "ver"]);
        let raw = ver
            .split("Version")
            .nth(1)
            .unwrap_or("")
            .trim_matches(|c: char| c == '[' || c == ']' || c.is_whitespace());
        let segs: Vec<&str> = raw.split('.').collect();
        if segs.len() >= 3 {
            let build: u32 = segs[2].chars().filter(|c| c.is_ascii_digit()).collect::<String>().parse().unwrap_or(0);
            let display = if build >= 22000 { "11" } else { "10" };
            return format!("Windows-{}-{}.{}.{}", display, segs[0], segs[1], segs[2]);
        }
        "Windows".to_string()
    }
    #[cfg(target_os = "macos")]
    {
        let v = run_cmd("sw_vers", &["-productVersion"]).trim().to_string();
        if v.is_empty() { "macOS".to_string() } else { format!("macOS-{v}") }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        // /etc/os-release: NAME="Ubuntu" VERSION_ID="22.04" → Linux-Ubuntu-22.04
        let mut name = String::new();
        let mut ver = String::new();
        if let Ok(txt) = std::fs::read_to_string("/etc/os-release") {
            for line in txt.lines() {
                if let Some(v) = line.strip_prefix("NAME=") {
                    name = v.trim_matches('"').replace(' ', "");
                } else if let Some(v) = line.strip_prefix("VERSION_ID=") {
                    ver = v.trim_matches('"').replace(' ', "");
                }
            }
        }
        if name.is_empty() { "Linux".to_string() } else if ver.is_empty() { format!("Linux-{name}") } else { format!("Linux-{name}-{ver}") }
    }
}

fn collect_hostname() -> String {
    for k in ["COMPUTERNAME", "HOSTNAME"] {
        if let Ok(v) = std::env::var(k) {
            let v = v.trim().to_string();
            if !v.is_empty() {
                return v;
            }
        }
    }
    #[cfg(unix)]
    {
        if let Ok(s) = std::fs::read_to_string("/etc/hostname") {
            let s = s.trim().to_string();
            if !s.is_empty() {
                return s;
            }
        }
    }
    run_cmd("hostname", &[]).trim().to_string()
}

/// 计算机名脱敏：保留前 5 位 + 固定 "***"（如 "DESKT***"）；过短则全部打码
fn mask_hostname(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    if chars.is_empty() {
        return String::new();
    }
    if chars.len() <= 5 {
        return "*".repeat(chars.len());
    }
    let head: String = chars[..5].iter().collect();
    format!("{head}***")
}

/// 本机出口 IP（UDP connect 只选路由不发包），取不到返回空
fn local_ip() -> String {
    std::net::UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| {
            s.connect("192.0.2.1:80")?;
            s.local_addr().map(|a| a.ip().to_string())
        })
        .unwrap_or_default()
}

/// IP 脱敏：只保留前三段 + ".*"（非 IPv4 一律返回空，绝不上报完整地址）
fn mask_ip(ip: &str) -> String {
    let parts: Vec<&str> = ip.split('.').collect();
    if parts.len() == 4 && parts.iter().all(|p| !p.is_empty()) {
        format!("{}.{}.{}.*", parts[0], parts[1], parts[2])
    } else {
        String::new()
    }
}
