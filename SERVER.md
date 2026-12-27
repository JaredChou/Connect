# 在 Ubuntu 上搭自己的 Connect 节点

**适用对象**　有一台 Windows 管理电脑和一台可登录的 Ubuntu 24.04 x86-64 服务器。这里用编译好的程序，不需要 Docker、Rust、域名或网站证书。第一次配置好后，其他电脑只需 Windows 包和同一份 `client.json`。

如果只是加入已有节点，请直接看 [Windows 使用指南](CLIENT.md)。

## 先选服务器

- 公网部署需要一个稳定、两端能访问的**公网 IPv4**。家庭两端不需要公网地址。云服务器有独立公网地址但系统里显示私网地址也可以，前提是云平台把下面两个协议的同一端口映射进来。
- 只协调直连可从 1 核、1 GB 内存、10 GB 系统盘、5 Mbps 出口起步。若需中继一路 20–25 Mbps 视频，建议 2 核、2 GB 内存、20 GB 系统盘，进出各能稳定跑 50 Mbps。两路同时中继建议各 80–100 Mbps。节点不需要显卡。
- 优先选两台电脑访问都稳定的地区。峰值带宽和晚高峰持续速度有区别。中继 20 Mbps 一小时约收、发各 9 GB，另有协议和声音开销。购买前确认流量包和计费方向。

| 在云平台的安全组或防火墙添加 | 来源或去向 | 用途 |
| --- | --- | --- |
| 入站 TCP 4433 | 两台电脑的出口地址。若经常变化，可只把这个服务端口对公网开放 | 设备目录、协调、更新、备用中继 |
| 入站 UDP 4433 | 同上 | QUIC 地址发现，辅助直连 |
| 入站 TCP 22 或云商指定的 SSH 端口 | 管理电脑的公网出口地址 | 登录服务器、复制文件 |
| 出站 TCP 443 和正常 DNS 查询 | 允许访问发行站点和域名解析服务 | 官方更新和客户端缓存 |

Windows 端通常不需要在路由器上手动开入站端口。云安全组和服务器系统防火墙是两层，改一个不会自动改另一个。不要关闭整机防火墙。

## 首次部署

以下用 `192.0.2.10` 和 `ubuntu` 示范。**前者是文档保留地址，必须换成服务器的公网 IPv4。后者要换成你的普通登录用户名。** 命令分 Windows 和 Linux 两种环境，在提示的位置操作。不要把密码或私钥粘贴进命令、聊天或 GitHub。

### 1　Windows 管理电脑准备节点包和管理员公钥

1. 下载 [Windows 免安装包](https://github.com/JaredChou/Connect/releases/latest/download/Connect-Windows-x64.zip)，全部解压。双击里面的 `Connect.exe`，首次询问是否生成管理员公钥时选「是」。程序旁会多出 `owner.pub`。
2. 下载 [Linux 节点包](https://github.com/JaredChou/Connect/releases/latest/download/Connect-Linux-x86_64.tar.gz)，放在 `owner.pub` 旁。不要在 Windows 解压 Linux 包。打开 [最新发行页](https://github.com/JaredChou/Connect/releases/latest) 找到 Linux 包的 SHA-256 校验值。首次搭建不需要下载 `Connect-Update.zip`。
3. 在这个文件夹的地址栏输入 `powershell` 并回车。检查包的摘要和公钥长度。发行页列出的 Linux 文件摘要应与本地算出的摘要一致，字母大小写无关。公钥应为 32 字节。

```powershell
Get-FileHash .\Connect-Linux-x86_64.tar.gz -Algorithm SHA256
(Get-Item .\owner.pub).Length
Get-Command ssh, scp
```

找不到 `ssh` 或 `scp` 时，在 Windows 的「可选功能」中安装 **OpenSSH 客户端**，重新打开 PowerShell。可参考 [微软 OpenSSH 说明](https://learn.microsoft.com/zh-cn/windows-server/administration/openssh/openssh-overview)。

### 2　Windows 登录并传文件

在上面的 PowerShell 窗口执行。修改引号里的地址和用户名。供应商使用非默认端口时，将 22 换成实际端口。`ssh` 用小写 `-p`，`scp` 用大写 `-P`。

```powershell
$server = 'ubuntu@192.0.2.10'
$port = 22
ssh -p $port $server
```

第一次连接时，将显示的主机密钥指纹同云平台控制台提供的指纹核对。可在已验证的云平台网页终端用 `ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub` 查看 ED25519 指纹。类型和指纹一致才输入 `yes`。输密码时不显示字符属正常。若使用密钥登录，在 ssh 和 scp 两种命令中都加入 `-i "你的密钥文件路径"`。

进入 Linux 后执行以下三行。应看到 `x86_64` 和自己的普通用户名，随后回到 Windows。若是 `aarch64`，这份二进制包不适用。

```bash
uname -m
whoami
exit
```

<details>
<summary>面板只给了 root 登录，怎么办？</summary>

节点更新只支持普通用户管理的目录。可用云平台控制台创建普通账号，或先用 root 在 Linux 运行 `adduser connectuser`，按提示设置该用户的密码。若云服务器只允许 SSH 密钥，用管理电脑已有的 **公钥** 配置新账号。不要复制任何私钥到云服。使用已有 OpenSSH 的 Windows 管理电脑也可执行 `ssh-keygen -t ed25519 -f "$HOME\.ssh\connect_admin"` 生成一对新密钥，注意不要覆盖已有密钥。只把 `connect_admin.pub` 上传到服务器。

例如已通过 root 的可信 SFTP 上传了公钥到 `/root/connect_admin.pub`，针对刚新建的账号执行以下命令。

```bash
install -d -m 700 -o connectuser -g connectuser /home/connectuser/.ssh
install -m 600 -o connectuser -g connectuser /root/connect_admin.pub /home/connectuser/.ssh/authorized_keys
```

原来的管理终端保留。另开 PowerShell 用 `ssh -i "$HOME\.ssh\connect_admin" connectuser@192.0.2.10` 测试登录，成功后再退出原终端。后面把 `$server` 改为新账号，每次 ssh 和 scp 补上同一 `-i` 参数。需要调整系统防火墙时使用原来的系统管理员账号。

</details>

回到刚才的 Windows PowerShell，再执行下列两行。第一行把两个文件传到普通用户的家目录，第二行进入服务器。

```powershell
scp -P $port .\Connect-Linux-x86_64.tar.gz .\owner.pub "${server}:"
ssh -p $port $server
```

### 3　Linux 解压、初始化、启动

只在**第一次部署**时执行。以下命令要求家目录里还没有 `Connect`。如果已经有旧目录，先看 [更新节点](#更新节点)，不要直接覆盖。

```bash
cd ~
umask 077
sha256sum Connect-Linux-x86_64.tar.gz
```

两次算出的摘要相同才继续。**执行下一组命令前，先把最后一行的示例地址换成服务器的公网 IPv4。**如果目录已经存在、校验失败或缺少命令，请先停下排查。Ubuntu 最小系统缺工具时，可请系统管理员安装 `tar gzip coreutils util-linux ca-certificates`。

```bash
test ! -e Connect && tar -xzf Connect-Linux-x86_64.tar.gz
cd ~/Connect
chmod 700 . bin bin/connect-node start.sh
bash start.sh version
bash start.sh init 192.0.2.10
```

初始化会按这个地址创建证书。看到 `LOCKED` 是预期结果，表示还没有管理员，当前不接受任何设备。第一次初始化后再执行以下命令。

```bash
install -m 600 ~/owner.pub var/config/owner.pub
bash start.sh check
bash start.sh start
bash start.sh status
bash start.sh export
sha256sum var/config/client.json
```

应看到 `ready PID`、`running PID` 及健康检查成功。记下最后一行摘要的前 16 位，稍后在客户端核对。`start` 在后台运行，退出 SSH 后仍可工作。它不会自行注册为开机服务，云主机重启后需要重新执行 `cd ~/Connect && bash start.sh start`。

**系统防火墙**　用有管理权限的账号执行 `sudo ufw status`。若 UFW 已启用，确保自己的 SSH 端口和来源规则保持有效，再运行以下命令。若未启用，不要在远程会话中未经核对就启用，以免把自己锁在外面。[Ubuntu 防火墙文档](https://ubuntu.com/server/docs/how-to/security/firewalls/)

```bash
sudo ufw allow 4433/tcp
sudo ufw allow 4433/udp
sudo ufw status
```

如果两端出口固定，可按来源地址进一步限制这两条规则。安全组也要匹配。脚本不会修改防火墙、SSH 或云面板。

### 4　Windows 取回节点配置

在 SSH 窗口输入 `exit` 回到原 PowerShell。确认仍在 `Connect.exe` 所在文件夹。若另开了窗口，需先重新设置 `$server` 和 `$port`。以下命令用于首次配置。

```powershell
scp -P $port "${server}:Connect/var/config/client.json" .\client.json
Get-FileHash .\client.json -Algorithm SHA256
.\connectctl.exe doctor --offline
```

首次尚未确认时，出现 `profile_untrusted` 正常。把文件摘要与上一步比对。双击 `Connect.exe`，确认指纹和数据位置。接着在 PowerShell 执行 `.\connectctl.exe ping`，成功时 JSON 中 `exit` 为 0。若 Linux 本机健康而 Windows 超时，检查安全组、系统防火墙和地址。这个命令不能代替两台电脑间的直连测试。

在其他自己的 Windows 电脑上按 [批准并连接](CLIENT.md#批准并连接) 操作。它们使用相同的 `client.json`，各自生成不同身份。配置里含服务器地址和证书，请私下保存。

## 日常管理

管理员在 Windows 首页点「节点设置」，也可以从「设置 → 通用」进入。可控制新设备申请、中继、TCP 直连协助和接收诊断。已有设备在「管理设备」内逐个撤销。关闭申请不会清除已批准设备，关闭中继仅影响新建中继。

![管理电脑上的节点设置示例](docs/images/node-settings.png)

Linux 登录后先执行 `cd ~/Connect`。以下各行按需单独执行。

| 命令 | 用途 |
| --- | --- |
| `bash start.sh status` | 确认进程和本机 TLS 健康响应 |
| `bash start.sh policy` | 查看四项在线策略 |
| `bash start.sh policy allow_join off` | 关闭新申请，改回 `on` 可重新开放 |
| `bash start.sh policy relay on` | 允许中继 |
| `bash start.sh policy rendezvous on` | 开启 TCP 会合服务 |
| `bash start.sh policy reports off` | 停止接收新的诊断 |
| `bash start.sh logs` | 看最近输出，Ctrl + C 退出查看 |
| `bash start.sh check` | 校验配置、证书和登记数据 |
| `bash start.sh reload` | 重新加载四项在线策略 |
| `bash start.sh stop` / `bash start.sh start` / `bash start.sh restart` | 停止、启动或主动重启节点服务 |
| `bash start.sh run` | 前台运行，供外部进程管理器使用。该模式不自动替换服务。 |

### 配置文件

默认文件 `var/config/node.json`，参见 [完整示例](https://github.com/JaredChou/Connect/blob/main/crates/node/node.example.json)。先备份再编辑。不要在 Windows 同时保存设置。

```bash
cd ~/Connect
cp -p var/config/node.json "var/config/node.json.$(date +%Y%m%d-%H%M%S).bak"
nano var/config/node.json
```

在 nano 中按 Ctrl + O 后回车保存，Ctrl + X 退出。保持双引号及逗号位置正确。先执行 `bash start.sh check`，通过后再应用。

- `allow_join`、`relay`、`rendezvous`、`reports` 可用 `reload` 生效。`policy` 命令保存后自动请求重载。其他更改需要手动执行 `bash start.sh restart`，请先确认没有正在使用的中继。
- `public_ip` 是客户端连接的地址，`listen_ip` 是服务器绑定的本地地址，`port` 默认 4433。公网地址与证书绑定，不能只改一个字段。更换公网地址请在独立目录重新配置并核对新证书。改端口需重配防火墙。
- `quic_discovery` 启用地址发现，`diagnostics` 控制仅本机可访问的诊断接口。`max_connections` 取值 32–4096，表示连接数，不等于同时串流人数。
- 地址、端口、证书、公钥和客户端能力变化后需重新 `export` 并分发新的配置。若旧配置关闭了 `reports` 或 `rendezvous`，只在节点打开开关还不够。替换后在每台电脑上执行 `.\Connect.exe --trust-node`，逐台核对新指纹。

### 提高中继带宽

`relay_bytes_per_second` 按每个中继客户端每秒字节数设置。默认 `4000000` 约 32 Mbps。要为 40 Mbps 视频留余量，先确认两端和服务器都够用，再把该项改为 `8000000`，约 64 Mbps。`relay_burst_bytes` 控制瞬时突发，默认 512000。保留其他字段，校验后手动重启。提高上限不会增加云商分配的带宽，也不会强制静止桌面发满码率。

## 更新节点

普通用户用 `bash start.sh start` 运行公网节点后，默认自动检查 GitHub Releases。检测到新版本会下载并核对签名和摘要，**等待管理者确认**。普通成员不能批准重启。不确认就继续运行原版。选择下面一种方式即可。

- **Windows 管理电脑**　首页「节点更新」→「查看更新」→「确认更新并重启」。先结束中继串流。有未保存的节点设置时请先保存或取消。
- **Linux 管理终端**　`bash start.sh version` 看本机版本。`bash start.sh update-check` 检查并准备新版，不重启。`bash start.sh update` 在交互终端显示确认，只有 90 秒内输入大写 `YES` 才会替换。直接回车取消。

只替换 `bin/connect-node`。服务短暂离线，不重启 Linux 系统。启动前检查版本和配置，启动后检查健康响应，失败会尝试恢复旧程序。重连后可用 `bash start.sh status` 和 `bash start.sh version` 核实。自动检查需目录、脚本、二进制归普通运行用户所有，不能对其他用户开放写权限。用 `CONNECT_AUTO_UPDATE=0 bash start.sh start` 可在本次启动关闭节点及客户端缓存的后台查询。

**手动更新完整包**　v0.1.0 的 Linux 节点需要先这样更新一次，之后能直接读取合并更新包。下载新 Linux 包，上传到家目录。执行 `cd ~ && sha256sum Connect-Linux-x86_64.tar.gz`，核对对应发行页上的 SHA-256。确认一致后，再按下面的命令停服并保留旧目录。`Connect.previous` 必须尚不存在。

```bash
cd ~
test ! -e Connect.previous &&
  bash Connect/start.sh stop &&
  mv -T Connect Connect.previous &&
  tar -xzf Connect-Linux-x86_64.tar.gz &&
  cp -a Connect.previous/var Connect/var &&
  cd Connect &&
  bash start.sh check &&
  bash start.sh start &&
  bash start.sh status
```

以上适用于默认 `var` 位置。备份含私钥，不可对外提供。若新版异常，请先停止新版，在原来的 `~/Connect.previous` 中检查配置并启动旧版，避免两个进程争用同一端口。使用自定义目录时请保持环境变量一致。

**离线升级**　从 v0.1.1 起，也可以将官方 `Connect-Update.zip` 传到家目录。按以下命令先校验再确认。和联网更新一样，只有在提示时输入 `YES` 才会重启节点服务。操作前先确认没有正在走中继的串流。

```bash
cd ~/Connect
bash start.sh update-check ~/Connect-Update.zip
bash start.sh update ~/Connect-Update.zip
```

## 缓存与镜像

公开发行版默认保留 `node.json` 的 `"updates": false`。这个字段开启的是**自己编译、自己签名**的私有更新通道，公开版不会接受该公钥。普通安装不需要生成 `updates.pub`。

- 管理脚本运行的公网节点会定期下载一份经验证的 Windows 压缩包，缓存到 `var/data/windows-cache`。只有获准的客户端能取包。用 `CONNECT_CLIENT_CACHE=0 bash start.sh start` 仅停客户端自动缓存。
- 服务器访问不了 GitHub 时，可在 Windows 下载 [Connect-Update.zip](https://github.com/JaredChou/Connect/releases/latest/download/Connect-Update.zip)，用 `scp -P $port .\Connect-Update.zip "${server}:"` 上传。登录服务器，执行 `cd ~/Connect`，再执行 `bash start.sh cache-client ~/Connect-Update.zip`。看到 `Verified Windows release cached.` 即已完成 Windows 缓存，无需重启。
- 可为自建 HTTPS 备用站设置 `CONNECT_UPDATE_MIRROR`。例如启动前执行 `export CONNECT_UPDATE_MIRROR=https://mirror.example.org/connect`，把示例换成自己的地址。Windows 可在当前 PowerShell 里执行 `$env:CONNECT_UPDATE_MIRROR='https://mirror.example.org/connect'` 后从该窗口启动客户端。GitHub 获取失败才尝试备用地址。没有可用镜像就不设置。
- 备用站沿用 [GitHub Release 下载链接](https://docs.github.com/en/repositories/releasing-projects-on-github/linking-to-releases) 的布局。每版只需放一份 `download/v0.1.3/Connect-Update.zip`，把版本号换成实际值。然后让 `latest/download/Connect-Update.zip` 指向最新版。要求 HTTPS、同源、无账号或查询参数，建议支持 HTTP Range。仅供本人私下使用，不能对公众再分发。

## 排查与备份

`diagnostics` 设为 `true` 并重启后，在 Linux 运行 `bash start.sh devices`，获取设备的数字编号，再运行 `bash start.sh diagnose 2 3`，替换最后两个数字。两台都需在线。观察 `checks[].status` 和 `result`。节点可达、设备间直连、中继交换、虚拟地址响应分别判定。每台设备有 15 秒冷却。此接口只在 Linux 本机开放，不增加公网管理端口。Windows 端可用 [connectctl](CLI.md)。

默认配置在 `var/config`，数据在 `var/data`，运行文件在 `var/run`。备份配置和数据时先停服务，保留 `node.der` 与 `tls.key` 配对文件、`owner.pub` 和 `members.json`。`CONNECT_HOME` 可改私有数据根目录，所有命令必须使用相同环境。首次以管理员身份运行后会固定管理员公钥。只有公钥无法恢复丢失的 Windows 管理身份。请勿把身份、配置、诊断归档和私钥放入公开仓库或共享网盘。
