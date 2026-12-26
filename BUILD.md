# 从源码构建 Connect

直接使用程序请看 [Windows 使用指南](CLIENT.md) 和 [Linux 部署指南](SERVER.md)。下面仅供自行编译和修改时使用。

## Windows 环境

安装当前稳定版 [Rust MSVC x64](https://rustup.rs/)、[Visual Studio 2022 Build Tools](https://visualstudio.microsoft.com/downloads/) 的「使用 C++ 的桌面开发」和 Windows SDK、Git for Windows、PowerShell 7、CMake、Ninja。媒体编译还需要 Bash 中可用的 `pkgconf` 和 NASM。使用常规的 x64 PowerShell，检查 `cargo`、`git`、`cmake`、`ninja`、`nasm` 已在 PATH。

```powershell
git clone https://github.com/JaredChou/Connect.git
Set-Location Connect
.\build-client.ps1 -Action Build -Build 2 -Portable
```

使用 `-Portable` 可确保客户端不嵌入本机节点，产物在 `bin/2`。首次构建会校验 Wintun SDK 和媒体源码，编译 FFmpeg、oneVPL 和 Rust 依赖。把节点的 `client.json` 放到程序旁启动。通用构建使用原项目的更新公钥，本人长期修改使用下面的独立构建，以免更新覆盖自己的改动。

## Linux 源码构建

Ubuntu 24.04 上用普通用户执行。先装 [稳定版 Rust](https://rustup.rs/)，再执行以下命令。已装好工具可跳过 apt 两行。

```bash
sudo apt update
sudo apt install -y git build-essential pkg-config util-linux ca-certificates
git clone https://github.com/JaredChou/Connect.git
cd Connect
bash start.sh build
bash start.sh test
```

内存有限时可以使用 `CARGO_BUILD_JOBS=1 bash start.sh build`。首次启动按 [节点配置](SERVER.md) 执行。修改版节点建议使用 `CONNECT_AUTO_UPDATE=0 bash start.sh start`，不要用官方二进制覆盖修改版。

## 替换与重新链接 FFmpeg

在与发行包相同的标签下载完整 Connect 源码。对应 FFmpeg 9.1 原始包在 [Releases](https://github.com/JaredChou/Connect/releases) 的 `Connect-Update.zip` 内，文件名为 `ffmpeg-9.1.tar.xz`。把文件改名为 `ffmpeg.tar.xz`，放在新工作目录的 `build/media/`。使用未修改的源码时，校验值应与 `scripts/build-media.ps1` 一致。要在本人电脑上试用修改过的 FFmpeg，可以从这份源码修改、重新打包，保持归档内的一层顶级目录。用 `Get-FileHash .\build\media\ffmpeg.tar.xz` 计算自己修改后的 SHA-256，只在本地脚本中替换对应 FFmpeg 那一项的预期值。保留其他包的校验和原有配置选项。

在干净的构建目录运行 `.\build-client.ps1 -Action Build -Build 2 -Portable`。它调用 `scripts/build-media.ps1` 和 `scripts/configure-media.sh`，把生成的静态库重新链接进 `Connect.exe`。已构建的目录会复用缓存，修改后请用新的源码副本构建。参见 [第三方许可](THIRD-PARTY.md)。

## 自己管理更新密钥的独立构建

### 1. 生成身份

以下方式把私有节点配置嵌入程序。请勿提交或对外提供构建结果。在管理电脑、同一 Windows 用户下执行 `.\build-client.ps1 -Action Init`。

这一步在当前 Windows 用户的凭据管理器内生成或复用设备身份和独立的更新签名身份。仅导出两个公钥到 `build/site/`。管理员电脑的身份应长期保留。其他设备直接使用本人构建的客户端，无需运行 `Init`。不要让多台电脑共用同一份 Windows 凭据。

### 2. 绑定节点

按 [Linux 首次部署](SERVER.md#首次部署) 放好 `owner.pub` 和可选的 `updates.pub`。如果节点在未绑定时已启动，先执行 `bash start.sh restart`。执行 `bash start.sh export`，将 `var/config/client.json` 通过可信通道传回本机 `build/site/client.json`。

可以在此文件调整 `label` 和 `region`，用于设备页显示节点名和地区。每项最多 24 个字符，可使用汉字、字母、数字、空格、短横线或下划线。不要自行替换证书、公钥或地址。也可将环境变量 `CONNECT_PROFILE` 设为此文件的绝对路径。

### 3. 编译和启动

```powershell
.\build-client.ps1 -Action Build -Build 1
.\bin\1\Connect.exe
```

首次构建会下载并校验 Wintun SDK 和所需媒体源码，编译 FFmpeg、oneVPL 和 Rust 依赖。后续构建复用本机缓存。若下载出错，确认可以访问对应的官方站点。不要跳过校验或在脚本中换成来源未知的 DLL。

## 个人设备更新

节点配置目录内需有 `updates.pub`，并在 `node.json` 启用 `updates` 后重启。旧客户端必须在构建时已嵌入同一把更新公钥。未嵌入该公钥的客户端需先在本人电脑上手动替换一次。构建号使用递增的正整数。

```powershell
.\build-client.ps1 -Action Sign -Build 2 -Version '0.1.2'
```

在自己的节点 `var/data/release/` 创建受保护的更新目录。通过可信通道上传 `bin/2/` 下的 `Connect.exe`、`Connect.xz`、`Connect.xz.json`，最后放好 `Connect.json`。建议先用临时文件名上传，完整后再改名，避免客户端遇到半个包。运行 `bash start.sh notify`。客户端校验版本、签名及文件内容后才会替换程序。此机制只更新 `Connect.exe`。命令行工具要使用新版本时，从同一次构建单独复制。

签名检查用于自己的更新通道，Windows 不会因此显示受信任的软件发行者。签名私钥只保存在构建电脑上，不要上传到 Linux 或 GitHub。

## 验证

```powershell
.\build-client.ps1 -Action Test
```

该命令构建测试所需的另一套媒体库，默认跳过需要真人操作、特殊硬件或额外环境的测试。完整仓库还可在首次测试成功后运行本机隔离联测，需 Python 3.11+ 和 `cryptography`。以下命令在当前 PowerShell 中执行。

```powershell
. .\scripts\env.ps1
python -B scripts/isolated-tests.py
```

联测使用临时证书、回环端口和临时身份，覆盖目录、诊断、管理、会话和传输。它不能代替跨运营商网络、具体显卡与手柄的实机验证。请勿对真实电脑批量运行全部被标为忽略的测试，其中有些需要人工确认声音、输入或设备效果。

### 可选规则验证

在 PATH 中准备好 Verus 及其匹配的 Rust 工具链。使用刚构建成功且未被其他构建覆盖的程序，在仓库根目录执行以下命令，构建号需与程序一致。

    python -B scripts/verify-rules.py --binary bin/1/Connect.exe --build 1

对已生成的签名更新包可以追加 --packed 以检查 XZ 内容。脚本检查编译输入、构建标记和规则文件，针对其中的纯判断函数验证后置条件及结果唯一性。它不证明整个程序、操作系统、网络或驱动无故障，不能替代签名验证。

## 分开保存源码

完整仓库中用 PowerShell 7.4+ 执行 `.\package.ps1`。需要 Rust 和 Cargo。按平台整理依赖锁文件并核对 ZIP 后，产物写入 `dist/linux-server` 和 `dist/windows-client`。可选 `-Platform Linux` 或 `-Platform Windows`。再次导出用不同的 `-OutputName`。导出目录不含节点配置、私钥或二进制程序。跨端联测与许可清单生成需要完整仓库。
