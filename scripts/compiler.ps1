. "$PSScriptRoot\env.ps1"
$vswhere = 'C:\Program Files (x86)\Microsoft Visual Studio\Installer\vswhere.exe'
$vsdir = & $vswhere -products * -latest -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
if (!$vsdir) { throw 'MSVC x64 missing' }
$before = Get-Location
& (Join-Path $vsdir 'Common7\Tools\Launch-VsDevShell.ps1') -Arch amd64 -HostArch amd64 -SkipAutomaticLocation
Set-Location -LiteralPath $before.Path
$env:VSLANG="1033"
