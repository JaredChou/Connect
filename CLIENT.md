# Windows 客户端

面向 Windows 10 / 11 x64。`Connect.exe` 为免安装程序，同一次构建的 `connectctl.exe` 是可选的只读诊断工具。一个客户端既可以共享也可以接收。每个节点使用自己的配置和身份，源码中不预置服务器。

## 首次构建

### 1. 准备管理电脑

安装当前稳定版 [Rust MSVC x64](https://rustup.rs/)、[Visual Studio 2022 Build Tools](https://visualstudio.microsoft.com/downloads/) 的「使用 C++ 的桌面开发」和 Windows SDK、Git for Windows、PowerShell 7、CMake、Ninja。媒体编译还需要 Bash 中可用的 `pkgconf` 和 NASM。使用常规的 x64 PowerShell，检查 `cargo`、`git`、`cmake`、`ninja`、`nasm` 已在 PATH。

```powershell
git clone https://github.com/JaredChou/Connect.git
Set-Location Connect
.\build-client.ps1 -Action Init
```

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

- 将 `bin/1/Connect.exe` 放到自己的电脑上有写权限的目录。保留文件名。如果需要本机 AI 帮忙排查，将同目录 `connectctl.exe` 一起放过去，见 [命令说明](CLI.md)。
- 首次打开时选择数据位置，程序优先选择非系统固定磁盘，数据保存在 `ConnectOpenData`。仅有系统盘时可以自己选目录。不要让不同用户共用数据目录。
- 管理员在「管理设备」核对编号、昵称和电脑名后批准设备。设备名称可改，撤销时请核对编号。仅对可信设备开放虚拟局域网。电脑最小化后保持在线，需要停止连接时退出程序。
- 共享前检查声音、键盘、鼠标和手柄权限。标准手柄回传需要主机有受支持的虚拟手柄驱动，虚拟网卡功能可能触发 UAC。驱动不由构建脚本安装。
- 客户端默认不记录诊断。若构建配置中的 `reports` 为假，即使本机开启记录也只保存在本机。只有配置允许、用户开启、节点接收且设备获准时才自动上传连接诊断。若首次导出时关闭了此能力，要启用上传需重新导出并构建。节点控制接收的开关不会替用户开启记录。

### 网络与手柄

只有登录目录、建立连接、处理更新和允许的诊断需要访问自己的节点。媒体会优先选择可用的直连路径。网卡偏好受操作系统路由及 VPN 策略限制。连接建立时可以尝试临时端口映射，路由器可能拒绝。关闭局域网或限制会话权限前，请留意仍在使用这些连接的程序。

游戏原生震动与附加震动分开处理。增强输入为可选的本机适配器，不附带厂商软件。未设置 `CONNECT_HAPTICS_PORT` 时不会连接适配器。仅将这个变量设为可信本机服务的 TCP 端口（1024 至 65535）。该接口只连接 IPv4 回环，按四字节大端长度读取 UTF-8 JSON，每条上限 256 KiB。示例为 1000 Hz 采样的握把波形，扳机通道独立且只交给支持的设备。

```json
{"type":"diagnostics.wave.snapshot","payload":{"motorSampleRateHz":1000,"waves":{"gripLeftOut":[0.0,0.12,0.0],"gripRightOut":[0.0,0.08,0.0]}}}
```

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
