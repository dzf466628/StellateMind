# Register a Windows scheduled task that starts the StellateMind server at logon
# and restarts it on failure. Run once in PowerShell:
#   powershell -ExecutionPolicy Bypass -File scripts\install-autostart.ps1
$Skill = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$TaskName = 'StellateMind'

$node = (Get-Command node -ErrorAction Stop).Source
$action = New-ScheduledTaskAction -Execute $node `
  -Argument "serve.js --port 3210 --dir `"$Skill`"" -WorkingDirectory $Skill
$trigger = New-ScheduledTaskTrigger -AtLogOn
$settings = New-ScheduledTaskSettingsSet `
  -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -StartWhenAvailable `
  -RestartCount 3 -RestartInterval (New-TimeSpan -Minutes 1)

Register-ScheduledTask -TaskName $TaskName -Action $action -Trigger $trigger `
  -Settings $settings -Description 'StellateMind board local server (auto-start at logon)' -Force

Write-Host "Registered scheduled task '$TaskName'. It starts the server at logon."
Write-Host "To remove:  Unregister-ScheduledTask -TaskName '$TaskName' -Confirm:`$false"
