param(
  [int]$Port = 3210,
  [string]$Topic = "",
  [switch]$Force
)
# Start (or restart) the StellateMind local server in the background.
$Skill = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path

$existing = Get-NetTCPConnection -LocalPort $Port -State Listen -ErrorAction SilentlyContinue
if ($existing) {
  if ($Force) {
    $existing | ForEach-Object { Stop-Process -Id $_.OwningProcess -Force -ErrorAction SilentlyContinue }
    Start-Sleep -Milliseconds 700
  } else {
    Write-Host "Already running: http://127.0.0.1:$Port (PID $($existing.OwningProcess -join ','))"
    return
  }
}

$argList = @('serve.js','--port',"$Port",'--dir',("`"$Skill`""))
if ($Topic) { $argList += @('--topic',("`"$Topic`"")) }
Start-Process node -ArgumentList $argList -WorkingDirectory $Skill -WindowStyle Hidden | Out-Null

for ($i = 0; $i -lt 25; $i++) {
  Start-Sleep -Milliseconds 400
  try {
    $h = Invoke-RestMethod "http://127.0.0.1:$Port/api/health" -TimeoutSec 1
    Write-Host "READY http://127.0.0.1:$Port  topic='$($h.current)'  nodes=$($h.nodeCount)  queue=$($h.queueCount)"
    return
  } catch {}
}
Write-Host "FAILED to start. Run manually:  node serve.js --port $Port --dir `"$Skill`""
