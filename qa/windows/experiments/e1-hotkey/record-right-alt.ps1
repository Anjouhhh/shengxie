param(
    [Parameter(Mandatory)]
    [ValidateSet('Physical', 'Injected')]
    [string]$Mode
)

$ErrorActionPreference = 'Stop'
$stamp = [DateTime]::UtcNow.ToString('yyyyMMddTHHmmssfffZ')
$log = Join-Path (Get-Location) "e1-a-$Mode-$stamp.log"
$probeDir = Join-Path $PSScriptRoot 'probe'
Push-Location $probeDir
try {
    @(
        "mode=$Mode utc=$stamp repository_sha=$(git rev-parse HEAD)"
        "os=$([Environment]::OSVersion.Version) interactive=$([Environment]::UserInteractive)"
        "process_session=$([System.Diagnostics.Process]::GetCurrentProcess().SessionId)"
    ) | Tee-Object -FilePath $log
    cargo build --locked 2>&1 | Tee-Object -FilePath $log -Append
    if ($LASTEXITCODE -ne 0) { throw "Probe build failed: exit $LASTEXITCODE" }
    $probeFlag = if ($Mode -eq 'Physical') { '--observe-right-alt' } else { '--inject-right-alt' }
    & ./target/debug/shengxie-e1-probe.exe $probeFlag 2>&1 | Tee-Object -FilePath $log -Append
    $probeExit = $LASTEXITCODE
    "probe_exit=$probeExit" | Tee-Object -FilePath $log -Append
    if ($probeExit -ne 0) { throw "Probe did not pass; see $log" }
} finally {
    Pop-Location
}
