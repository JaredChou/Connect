#requires -Version 7.4
[CmdletBinding()]
param([ValidateSet('Linux','Windows','All')][string]$Platform = 'All',
      [ValidatePattern('^[A-Za-z0-9_-]+$')][string]$OutputName = 'dist')
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$root = $PSScriptRoot
if ($OutputName -in 'build','bin','target','scripts','crates','var') { throw 'Reserved output name' }
$shared = @('LICENSE','Cargo.lock','README.md','CLIENT.md','SERVER.md','CLI.md','BUILD.md','THIRD-PARTY.md',
    'docs/images/stream-controls.png','docs/images/stream-quick.png','docs/images/stream-bubbles.png',
    'docs/images/first-run.png','docs/images/approve-device.png','docs/images/choose-role.png','docs/images/node-settings.png',
    '.gitignore','.gitattributes')
$tracked = @{}
if (Test-Path -LiteralPath (Join-Path $root '.git')) {
    $index=git -C $root ls-files
    if ($LASTEXITCODE) { throw 'Cannot read source index' }
    foreach ($entry in $index) { $tracked[$entry]=$true }
}
$out = Join-Path $root $OutputName
if (Test-Path -LiteralPath $out) {
    if ((Get-Item -Force -LiteralPath $out).LinkType) { throw 'Output directory must not be a link' }
} else { [void][IO.Directory]::CreateDirectory($out) }

function Export-Project([string]$name, [string[]]$crates, [string[]]$files, [string]$main) {
    $files += $shared
    $dest = Join-Path $out $name
    $zip = "$dest.zip"
    if ((Test-Path -LiteralPath $dest) -or (Test-Path -LiteralPath $zip)) {
        throw "Output exists: $name. Choose a new -OutputName to preserve previous builds."
    }
    [void][IO.Directory]::CreateDirectory($dest)
    $members = ($crates | ForEach-Object { '"crates/' + $_ + '"' }) -join ', '
    $workspaceFile=Get-Item -LiteralPath (Join-Path $root 'Cargo.toml')
    if ($workspaceFile.LinkType) { throw 'Unexpected linked workspace manifest' }
    $manifest = [IO.File]::ReadAllText($workspaceFile.FullName)
    $manifest = $manifest -replace '(?m)^members = .*$', "members = [$members]"
    $manifest = $manifest -replace '(?m)^default-members = .*$', ('default-members = ["crates/' + $main + '", "crates/link"]')
    if ($main -eq 'node') {
        $manifest = $manifest -replace '(?m)^iroh = .*\r?\n', ''
    }
    [IO.File]::WriteAllText((Join-Path $dest 'Cargo.toml'), $manifest)
    foreach ($crate in $crates) {
        $base = Join-Path $root "crates/$crate"
        if ((Get-Item -LiteralPath $base).LinkType) { throw "Unexpected link: $base" }
        foreach ($file in (Get-ChildItem -File -Recurse -LiteralPath $base)) {
            $rel = [IO.Path]::GetRelativePath($base, $file.FullName).Replace('\','/')
            if ($rel -notmatch '^(Cargo\.toml|build\.rs|node\.example\.json|(tests|src|checks)/[a-zA-Z0-9_./-]+\.rs|native/[a-zA-Z0-9_-]+\.(cpp|hpp|hlsl)|assets/connect\.(manifest|rc))$') { continue }
            if ($file.LinkType) { throw "Unexpected link: $rel" }
            $relative = "crates/$crate/$rel"
            if ($tracked.Count -and !$tracked.ContainsKey($relative)) { continue }
            $files += $relative
        }
    }
    foreach ($rel in $files) {
        $path = Join-Path $dest $rel
        [void][IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($path))
        $source = Get-Item -Force -LiteralPath (Join-Path $root $rel)
        if ($source.LinkType) { throw "Unexpected link: $rel" }
        [IO.File]::Copy($source.FullName, $path)
    }
    # Cargo removes unused workspace members from the lockfile. Preserve resolved versions.
    $target=if ($main -eq 'client') { 'x86_64-pc-windows-msvc' } else { 'x86_64-unknown-linux-gnu' }
    $toml=Join-Path $dest 'Cargo.toml'
    cargo tree --manifest-path $toml --depth 0 --target $target -p connect-link | Out-Null
    if ($LASTEXITCODE) { throw 'Failed to resolve export dependencies' }
    cargo metadata --manifest-path $toml --locked --format-version 1 --filter-platform $target | Out-Null
    if ($LASTEXITCODE) { throw 'Invalid exported Cargo.lock' }
    [IO.Compression.ZipFile]::CreateFromDirectory($dest, $zip, [IO.Compression.CompressionLevel]::Optimal, $true)
    $archive = [IO.Compression.ZipFile]::OpenRead($zip)
    try {
        if ($archive.Entries.Count -ne $files.Count + 1) { throw 'Invalid archive entry count' }
        foreach ($item in $archive.Entries) {
            if ($item.FullName -match '(^|/)(\.\.|tls\.key|owner\.pub|updates\.pub|client\.json|var|target|build)(/|$)') { throw 'Unexpected archive content' }
            $stream = $item.Open()
            try { $hash = [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($stream)) } finally { $stream.Dispose() }
            if ($hash -ne (Get-FileHash -LiteralPath (Join-Path $out $item.FullName)).Hash) { throw "Archive mismatch: $($item.FullName)" }
        }
        Write-Host "$name : $($archive.Entries.Count) files verified, SHA256 $((Get-FileHash -LiteralPath $zip).Hash)"
    } finally { $archive.Dispose() }
}

if ($Platform -ne 'Windows') {
    Export-Project 'linux-server' @('link','network','node') @('start.sh') 'node'
}
if ($Platform -ne 'Linux') {
    $windows=@('build-client.ps1','scripts/compiler.ps1','scripts/build-media.ps1',
        'scripts/configure-media.sh','scripts/env.ps1','scripts/icon.rs',
        'scripts/network-dependency.ps1','scripts/static-crt.cmake','scripts/verify-rules.py')
    Export-Project 'windows-client' @('link','network','client','release') $windows 'client'
}
