$ErrorActionPreference = 'Stop'
$workspace = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))
Set-Location -LiteralPath $workspace
if (!$env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR = Join-Path $workspace 'build\target' }
$env:CMAKE_POLICY_VERSION_MINIMUM='3.5'
$env:CARGO_NET_RETRY='4'
$env:CARGO_PROFILE_DEV_DEBUG='0'
if (!$env:CARGO_BUILD_JOBS) { $env:CARGO_BUILD_JOBS='8' }
$env:TEMP=Join-Path $workspace 'build\tmp'
$env:TMP=$env:TEMP
New-Item -ItemType Directory -Path $env:TEMP -Force | Out-Null
