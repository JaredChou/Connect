param([switch]$Dynamic)
. "$PSScriptRoot\compiler.ps1"
$cache=Join-Path $workspace 'build\media'
$work=if($Dynamic){$cache}else{Join-Path $workspace 'build\static-media'}
New-Item -ItemType Directory -Force -Path $cache,$work|Out-Null
foreach($child in 'ff','include','tools','tmp','vpl','prefix\lib\pkgconfig'){
    New-Item -ItemType Directory -Force -Path (Join-Path $work $child)|Out-Null
}
function Install-ConnectMediaSource([string]$Name,[string]$Uri,[string]$Hash,[int]$Strip,[string]$To,[string]$Filter=''){
    $archive=Join-Path $cache $Name
    if(!(Test-Path -LiteralPath $archive)){
        curl.exe --fail --location --silent --show-error --proto '=https' --retry 3 --max-time 240 $Uri --output "$archive.staging"
        if($LASTEXITCODE -or (Get-FileHash -LiteralPath "$archive.staging").Hash -ne $Hash){throw "$Name download failed"}
        Move-Item -LiteralPath "$archive.staging" -Destination $archive
    }
    if((Get-FileHash -LiteralPath $archive).Hash -ne $Hash){throw "$Name bad hash"}
    $target=Join-Path $work $To
    $extra=@()
    if($Filter){$extra+=$Filter}
    tar.exe -xf $archive --strip-components $Strip -C $target @extra
    if($LASTEXITCODE){throw "$Name extraction failed"}
}
Install-ConnectMediaSource 'ffmpeg.tar.xz' 'https://ffmpeg.org/releases/ffmpeg-9.1.tar.xz' '1A4D394AE63D190A526CD052EB4415C156B5C5E2DF37EFAB41A7DE0B8FDE2433' 1 'ff'
Install-ConnectMediaSource 'intel.tar.gz' 'https://codeload.github.com/intel/libvpl/tar.gz/refs/tags/v2.17.0' '4DE3E2FAF1E8307FB282E4A43F443191810F6A6B0A484FFFA7995BA1C814C6EC' 1 'vpl'
Install-ConnectMediaSource 'nv.tar.gz' 'https://codeload.github.com/FFmpeg/nv-codec-headers/tar.gz/refs/tags/n12.2.72.0' 'DBEAEC433D93B850714760282F1D0992B1254FC3B5A6CB7D76FC1340A1E47563' 2 'include' 'nv-codec-headers-n12.2.72.0/include'
Install-ConnectMediaSource 'amf.tar.gz' 'https://github.com/GPUOpen-LibrariesAndSDKs/AMF/releases/download/v1.5.3/AMF-headers-v1.5.3.tar.gz' '0F521AD98041F8001147CDED4A660127F18B1C27A801A5CD691BDA1FA48381BE' 1 'include'
Install-ConnectMediaSource 'make.tar.zst' 'https://repo.msys2.org/msys/x86_64/make-4.4.1-3-x86_64.pkg.tar.zst' 'AF0BDBA17F06FE037F0194069ADAA31A8FE45F1A11381501896AEA1FAE37BD5D' 2 'tools' 'usr/bin/make.exe'
$crt=if($Dynamic){'MultiThreadedDLL'}else{'MultiThreaded'}
$env:CONNECT_CRT=if($Dynamic){'-MD'}else{'-MT'}
Set-Location -LiteralPath $work
cmake -S vpl -B intel-build -G Ninja -DCMAKE_BUILD_TYPE=Release -DCMAKE_POLICY_DEFAULT_CMP0091=NEW "-DCMAKE_MSVC_RUNTIME_LIBRARY=$crt" -DBUILD_SHARED_LIBS=OFF -DINSTALL_EXAMPLES=OFF -DBUILD_EXAMPLES=OFF -DBUILD_TESTS=OFF -DCMAKE_INSTALL_PREFIX="$work\prefix"
if($LASTEXITCODE){throw 'oneVPL configure failed'}
cmake --build intel-build -j 8 --target install
if($LASTEXITCODE){throw 'oneVPL build failed'}
Set-Location -LiteralPath (Join-Path $work 'ff')
$gitRoot=Split-Path -Parent (Split-Path -Parent (Get-Command git.exe).Source)
$bash=Join-Path $gitRoot 'bin\bash.exe'
if (!(Test-Path -LiteralPath $bash)) { throw 'Install Git for Windows with Bash' }
& $bash --noprofile --norc ../../../scripts/configure-media.sh
if($LASTEXITCODE){throw 'FFmpeg build failed'}
Set-Location -LiteralPath $workspace
