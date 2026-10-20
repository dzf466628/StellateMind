# StellateMind 发版脚本：构建 → Inno Setup 打包（与 SpriteSheetTool 同款链路）
#
# 用法：
#   powershell -ExecutionPolicy Bypass -File scripts\release.ps1
#
# 产物：dist-upload\StellateMind-v<版本>.exe（Inno Setup 直接产出正式命名，
#       简体中文安装向导，输出即发布名，无需改名）
# 发布动作：把该文件上传到 NAS 更新目录即可，客户端启动时会自动解析最高版本：
#   https://dudua.synology.me:8443/download/StellateMind/
# （版本号以 src-tauri\tauri.conf.json 的 version 为准，发版前记得同步
#   Cargo.toml 的 version，两者必须一致——客户端用 Cargo 版本做更新比较。）
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot

$confPath = Join-Path $root "src-tauri\tauri.conf.json"
$conf = Get-Content $confPath -Raw | ConvertFrom-Json
$version = $conf.version
Write-Host "== StellateMind v$version 发版构建 =="

# ---- 定位 Inno Setup 编译器（与 SpriteSheetTool\build_windows.ps1 相同候选） ----
$isccCandidates = @(
    (Join-Path $env:LOCALAPPDATA "Programs\Inno Setup 6\ISCC.exe"),
    (Join-Path $env:ProgramFiles "Inno Setup 6\ISCC.exe"),
    (Join-Path ${env:ProgramFiles(x86)} "Inno Setup 6\ISCC.exe")
)
$isccCommand = Get-Command iscc.exe -ErrorAction SilentlyContinue
if ($isccCommand) { $isccCandidates += $isccCommand.Source }
$iscc = $isccCandidates | Where-Object { $_ -and (Test-Path $_) } | Select-Object -First 1
if (-not $iscc) { throw "未找到 Inno Setup 6 的 ISCC.exe，请先安装 Inno Setup 6。" }

# ---- [1/3] 构建 Tauri 主程序（cargo 直接构建：build.rs 会把 index.html/vendor 刷进 desktop-dist） ----
Push-Location $root
try {
    $ErrorActionPreference = "Continue"
    cmd /c "cargo build --release --manifest-path src-tauri\Cargo.toml 2>&1"
    $ErrorActionPreference = "Stop"
    if ($LASTEXITCODE -ne 0) { throw "构建失败（exit $LASTEXITCODE）" }
} finally {
    Pop-Location
}
$appExe = Join-Path $root "src-tauri\target\release\stellate-mind.exe"
if (-not (Test-Path $appExe)) { throw "未找到主程序: $appExe" }

# ---- [2/3] 产物复制到根目录（主工程 README 的分发约定） ----
Copy-Item -LiteralPath $appExe -Destination (Join-Path $root "StellateMind.exe") -Force

# ---- [3/3] Inno Setup 打包：中文向导，直接输出 StellateMind-v<版本>.exe ----
New-Item -ItemType Directory -Force -Path (Join-Path $root "dist-upload") | Out-Null
$installerPath = Join-Path $root "dist-upload\StellateMind-v$version.exe"
if (Test-Path $installerPath) { Remove-Item -LiteralPath $installerPath -Force }
& $iscc "/DMyAppVersion=$version" (Join-Path $root "installer.iss")
if ($LASTEXITCODE -ne 0 -or -not (Test-Path $installerPath)) {
    throw "Inno Setup 编译失败或未产出 $installerPath"
}

Write-Host ""
Write-Host "安装包已生成: $installerPath"
Write-Host "发布：上传到 https://dudua.synology.me:8443/download/StellateMind/ 即完成发版。"
Write-Host "已装客户端会在下次启动时提示新版本；确认升级后自动下载、静默安装并重启。"
