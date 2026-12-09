$ErrorActionPreference = 'Stop'

$exePath = (Resolve-Path 'src-tauri/target/release/trawl.exe').Path
$existing = Get-Process -Name trawl -ErrorAction SilentlyContinue
foreach ($process in $existing) {
    Stop-Process -Id $process.Id -Force
}
Start-Sleep -Milliseconds 800

$startInfo = [Diagnostics.ProcessStartInfo]::new($exePath)
$startInfo.WorkingDirectory = Split-Path $exePath
$startInfo.UseShellExecute = $false
$startInfo.Environment.Add('WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS', '--remote-debugging-port=9227 --remote-allow-origins=*')
$appProcess = [Diagnostics.Process]::Start($startInfo)

for ($attempt = 0; $attempt -lt 40; $attempt += 1) {
    Start-Sleep -Milliseconds 500
    try {
        $targets = Invoke-RestMethod 'http://127.0.0.1:9227/json/list' -TimeoutSec 2
        Write-Output "PID=$($appProcess.Id)"
        $targets | Select-Object title, type, url, webSocketDebuggerUrl | ConvertTo-Json -Depth 4
        exit 0
    } catch {
    }
}

Write-Output "CDP endpoint unavailable; PID=$($appProcess.Id)"
exit 1
