param([int]$Port = 3210)
# One-click recovery: ensure server is up, clear a stale lock, report agent status.
$Skill = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path

# 1) Ensure the server process is running.
$c = Get-NetTCPConnection -LocalPort $Port -State Listen -ErrorAction SilentlyContinue
if (-not $c) {
  Write-Host "Server not running, starting..."
  Start-Process node -ArgumentList @('serve.js','--port',"$Port",'--dir',("`"$Skill`"")) `
    -WorkingDirectory $Skill -WindowStyle Hidden | Out-Null
  for ($i = 0; $i -lt 25; $i++) {
    Start-Sleep -Milliseconds 400
    try { Invoke-RestMethod "http://127.0.0.1:$Port/api/health" -TimeoutSec 1 | Out-Null; break } catch {}
  }
} else {
  Write-Host "Server is up (PID $($c.OwningProcess -join ','))"
}

# 2) Remove a stale lock older than 3 minutes.
$lock = Join-Path $Skill 'agent.lock'
if (Test-Path $lock) {
  $ageMin = ((Get-Date) - (Get-Item $lock).LastWriteTime).TotalMinutes
  if ($ageMin -gt 3) {
    Remove-Item $lock -Force
    Write-Host "Removed stale lock (age $([math]::Round($ageMin,1)) min)"
  } else {
    Write-Host "Lock is fresh (age $([math]::Round($ageMin,1)) min) -> AI is generating"
  }
}

# 3) Report agent status.
try {
  $s = Invoke-RestMethod "http://127.0.0.1:$Port/api/agent-status"
  $hb = if ($null -ne $s.heartbeatAgeMs) { "$([math]::Round($s.heartbeatAgeMs/1000,1))s" } else { 'never' }
  Write-Host ("status={0}  queue={1}  heartbeat_age={2}" -f $s.status, $s.queueLength, $hb)
  if ($s.status -eq 'offline') {
    Write-Host ">> Resident worker is OFFLINE. Ask the AI in chat to start the resident loop (the watchdog cron also restarts it)."
  }
} catch {
  Write-Host "Server still unreachable on port $Port"
}
