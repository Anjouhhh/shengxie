#Requires -Version 7.0
param(
    [Parameter(Mandatory)]
    [ValidateSet('Operator', 'Injected')]
    [string]$Mode
)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false
$stamp = [DateTime]::UtcNow.ToString('yyyyMMddTHHmmssfffZ')
$log = Join-Path (Get-Location) "e1-a-$Mode-$stamp.log"
$probeDir = Join-Path $PSScriptRoot 'probe'
Push-Location $probeDir
try {
    $build = Get-ItemProperty -LiteralPath "HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion"
    $dirty = [bool](git status --porcelain --untracked-files=no)
    @(
        "mode=$Mode utc=$stamp repository_sha=$(git rev-parse HEAD)"
        "windows_build=$($build.CurrentBuildNumber).$($build.UBR) dirty_tracked=$dirty interactive=$([Environment]::UserInteractive)"
        "process_session=$([System.Diagnostics.Process]::GetCurrentProcess().SessionId) session_type=$env:SESSIONNAME"
    ) | Tee-Object -FilePath $log
    cargo build --locked 2>&1 | Tee-Object -FilePath $log -Append
    if ($LASTEXITCODE -ne 0) { throw "Probe build failed: exit $LASTEXITCODE" }
    Write-Host 'Focus the blank scratch window now; probe starts in 5 seconds.'
    Start-Sleep -Seconds 5
    $probeFlag = if ($Mode -eq 'Operator') { '--observe-right-alt' } else { '--inject-right-alt' }
    & ./target/debug/shengxie-e1-probe.exe $probeFlag 2>&1 | Tee-Object -FilePath $log -Append
    $probeExit = $LASTEXITCODE
    "probe_exit=$probeExit" | Tee-Object -FilePath $log -Append
    if ($probeExit -ne 0) { throw "Probe did not pass; see $log" }
} finally {
    Pop-Location
}
