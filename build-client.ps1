[CmdletBinding()]
param(
    [ValidateSet('Init','Build','Test','Sign')][string]$Action='Build',
    [ValidateRange(1,2147483647)][int]$Build=3,
    [string]$Version='',
    [switch]$Portable
)
$ErrorActionPreference = 'Stop'
$previous = Get-Location
$beforePortable = $env:CONNECT_PORTABLE
$savedBuildEnv = @($env:CONNECT_BUILD,$env:CMAKE_TOOLCHAIN_FILE,$env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS,$env:CARGO_TARGET_DIR,$env:TEMP,$env:TMP)
try {
    . "$PSScriptRoot\scripts\env.ps1"
    if (!(Get-Command cmake.exe -ErrorAction SilentlyContinue) -or
        !(Get-Command ninja.exe -ErrorAction SilentlyContinue)) {
        . "$PSScriptRoot\scripts\compiler.ps1"
    }
    if ($Portable) { $env:CONNECT_PORTABLE='1' }
    if ($Action -eq 'Init') {
        cargo run --locked -p connect-release -- init
        if ($LASTEXITCODE) { throw 'Failed to initialize Windows credentials' }
        return
    }
    if ($env:CONNECT_PORTABLE -eq '1') {
        $profileFile=$null
    } elseif (!$env:CONNECT_PROFILE) {
        $profileFile=Join-Path $workspace 'build\site\client.json'
    } else {
        $profileFile=$env:CONNECT_PROFILE
        if (![IO.Path]::IsPathRooted($profileFile)) { throw 'CONNECT_PROFILE must be an absolute path' }
    }
    if ($env:CONNECT_PORTABLE -ne '1' -and $env:CONNECT_PROFILE -and
        !(Test-Path -LiteralPath $profileFile -PathType Leaf)) {
        throw 'CONNECT_PROFILE must be a valid file'
    }
    if ($Action -eq 'Sign' -and (!$profileFile -or !(Test-Path -LiteralPath $profileFile -PathType Leaf))) {
        throw 'A self-signed node update requires an embedded client.json and cannot be portable'
    }
    $env:CONNECT_BUILD="$Build"
    $test=$Action -eq 'Test'
    $prefix=if ($test) {'build\media\prefix'} else {'build\static-media\prefix'}
    if (!(Test-Path -LiteralPath 'build\wintun-sdk\wintun\include\wintun.h')) {
        & "$PSScriptRoot\scripts\network-dependency.ps1"
    }
    $dll = 'build\wintun-sdk\wintun\bin\amd64\wintun.dll'
    if ((Get-FileHash -LiteralPath $dll -Algorithm SHA256).Hash -ne 'e5da8447dc2c320edc0fc52fa01885c103de8c118481f683643cacc3220dafce') {
        throw 'Wrong Wintun SDK. Re-run scripts\network-dependency.ps1'
    }
    foreach ($file in 'lib\avcodec.lib','lib\avutil.lib','lib\vpl.lib','include\libavcodec\avcodec.h') {
        if (!(Test-Path -LiteralPath (Join-Path $prefix $file))) {
            & "$PSScriptRoot\scripts\build-media.ps1" -Dynamic:$test
            break
        }
    }
    if ($test) {
        cargo test --locked -p connect-client -p connect-release --features diagnostics -- --test-threads=1
        if ($LASTEXITCODE) { throw 'Client tests failed' }
        return
    }
    $env:CMAKE_TOOLCHAIN_FILE=(Resolve-Path -LiteralPath 'scripts\static-crt.cmake').Path
    $env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS='-Ctarget-feature=+crt-static'
    cargo build --release --locked --target x86_64-pc-windows-msvc -p connect-client --bins
    if ($LASTEXITCODE) { throw 'Client build failed' }
    $release=Join-Path $env:CARGO_TARGET_DIR 'x86_64-pc-windows-msvc\release'
    $destination=Join-Path $workspace "bin\$Build"
    New-Item -ItemType Directory -Path $destination -Force | Out-Null
    foreach ($file in 'Connect.exe','connectctl.exe') {
        Copy-Item -LiteralPath (Join-Path $release $file) -Destination $destination -Force
    }
    if ($Action -eq 'Sign') {
        if (!$Version) {
            $manifest = Get-Content -Raw -LiteralPath 'Cargo.toml'
            $Version = [regex]::Match($manifest, '(?m)^version\s*=\s*"([^"]+)"').Groups[1].Value
            if (!$Version) { throw 'Workspace version missing' }
        }
        $env:CMAKE_TOOLCHAIN_FILE=$savedBuildEnv[1]
        $env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS=$savedBuildEnv[2]
        cargo run --locked -p connect-release -- sign (Join-Path $destination 'Connect.exe') $Build $Version $profileFile
        if ($LASTEXITCODE) { throw 'Update signing failed' }
    }
    Write-Output "Build $Build ready in $destination"
} finally {
    $env:CONNECT_PORTABLE=$beforePortable
    $env:CONNECT_BUILD,$env:CMAKE_TOOLCHAIN_FILE,$env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS,$env:CARGO_TARGET_DIR,$env:TEMP,$env:TMP=$savedBuildEnv
    Set-Location -LiteralPath $previous.Path
}
