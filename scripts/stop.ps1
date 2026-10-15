param([int]$Port = 3210)
# Stop the StellateMind local server.
$c = Get-NetTCPConnection -LocalPort $Port -State Listen -ErrorAction SilentlyContinue
if ($c) {
  $c | ForEach-Object { Stop-Process -Id $_.OwningProcess -Force -ErrorAction SilentlyContinue }
  Write-Host "Stopped server on port $Port"
} else {
  Write-Host "No server listening on port $Port"
}
