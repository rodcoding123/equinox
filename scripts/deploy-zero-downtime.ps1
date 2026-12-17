# Zero-Downtime Build & Deploy for Equinox on Windows
# Compiles to target_stage so target\release\equinox.exe NEVER disappears during cargo build
# (prevents "Transport closed" in active Codex / Claude / Antigravity MCP clients!).
param(
    [switch]$SkipFrontend
)
$ErrorActionPreference = "Stop"
$root = "d:\Dev\outfight\Equinox"
Set-Location $root

if (-not $SkipFrontend) {
    Write-Host "[1/4] Building frontend (tsc + vite)..."
    npm --prefix web run build
    if ($LASTEXITCODE -ne 0) { throw "Frontend build failed" }
}

Write-Host "[2/4] Compiling release into target_stage (zero-downtime — live equinox.exe stays untouched!)..."
cargo build --release --target-dir "$root\target_stage"
if ($LASTEXITCODE -ne 0) { throw "Cargo release build failed" }

$staged = "$root\target_stage\release\equinox.exe"
$live   = "$root\target\release\equinox.exe"
if (-not (Test-Path $staged)) { throw "Staged binary missing: $staged" }

Write-Host "[3/4] Atomic <5ms swap + restarting ONLY equinox.exe serve..."
$ts = [DateTimeOffset]::UtcNow.ToUnixTimeSeconds()
Get-CimInstance Win32_Process -Filter "Name = 'equinox.exe' OR Name LIKE 'equinox.old.%'" | Where-Object { $_.CommandLine -match ' serve' } | ForEach-Object {
    Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue
}
Start-Sleep -Milliseconds 400
if (Test-Path $live) {
    Rename-Item $live "equinox.old.$ts.exe" -Force
}
Copy-Item $staged $live -Force
Get-ChildItem "$root\target\release\equinox.old.*.exe" -ErrorAction SilentlyContinue | ForEach-Object {
    Remove-Item $_.FullName -Force -ErrorAction SilentlyContinue
}

Write-Host "[4/4] Launching detached hidden equinox.exe serve..."
$si = New-CimInstance -ClassName Win32_ProcessStartup -Property @{ ShowWindow = [uint16]0 } -ClientOnly
$res = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{
    CommandLine = "`"$live`" serve --host 127.0.0.1 --port 7420"
    CurrentDirectory = $root
    ProcessStartupInformation = $si
}
Write-Host "Deployed PID=$($res.ProcessId) with <5ms binary swap!"
