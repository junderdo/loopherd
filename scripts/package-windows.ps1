# Packages a Windows build of loopherd into <Out>\loopherd-x86_64-pc-windows-msvc.zip,
# the zip a release publishes and install.ps1 unpacks.
param(
    [Parameter(Mandatory)][string]$Exe,
    [Parameter(Mandatory)][string]$Out
)
Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$repo = Split-Path -Parent $PSScriptRoot
$stage = Join-Path ([IO.Path]::GetTempPath()) "loopherd-stage-$([Guid]::NewGuid().ToString('N'))"
New-Item -ItemType Directory -Force -Path $Out, (Join-Path $stage "scripts"), (Join-Path $stage "herdr-plugin-windows") | Out-Null
try {
    Copy-Item -LiteralPath $Exe -Destination (Join-Path $stage "loopherd.exe")
    # What install.ps1 runs under Git Bash for the splash and the offers.
    Copy-Item -Path (Join-Path $repo "scripts\install-extras"), (Join-Path $repo "scripts\install-*.bash") -Destination (Join-Path $stage "scripts")
    Copy-Item -Recurse -LiteralPath (Join-Path $repo "agents") -Destination $stage
    Copy-Item -LiteralPath (Join-Path $repo "herdr-plugin-windows\herdr-plugin.toml") -Destination (Join-Path $stage "herdr-plugin-windows")
    Compress-Archive -Path (Join-Path $stage "*") -DestinationPath (Join-Path $Out "loopherd-x86_64-pc-windows-msvc.zip") -Force
    & (Join-Path $stage "loopherd.exe") --version
    if ($LASTEXITCODE -ne 0) { throw "the packaged loopherd.exe doesn't run" }
} finally {
    Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue
}
