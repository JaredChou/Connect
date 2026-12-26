. "$PSScriptRoot\env.ps1"
$archive = Join-Path $env:TEMP 'wintun-0.14.1.zip'
$destination = Join-Path $workspace 'build\wintun-sdk'
$hash='07c256185d6ee3652e09fa55c0b673e2624b565e02c4b9091c79ca7d2f24ef51'
try {
    Invoke-WebRequest -Uri 'https://www.wintun.net/builds/wintun-0.14.1.zip' -OutFile $archive -TimeoutSec 60
    if ((Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash -ne $hash) { throw 'Wintun SDK checksum mismatch' }
    Expand-Archive -LiteralPath $archive -DestinationPath $destination -Force
    $lib = Join-Path $destination 'wintun\bin\amd64\wintun.dll'
    $signature = Get-AuthenticodeSignature -LiteralPath $lib
    if ($signature.Status -ne 'Valid' -or $signature.SignerCertificate.Subject -notmatch 'WireGuard') { throw 'Untrusted Wintun signer' }
    Get-FileHash -LiteralPath $lib | Select-Object Hash
} finally {
    if (Test-Path -LiteralPath $archive) { Remove-Item -LiteralPath $archive }
}
