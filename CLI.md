# 让本机 AI 检查 Connect

`connectctl.exe` 是给 Windows 用户和本地 AI 使用的**只读诊断工具**。它不会替你操作桌面、批准设备、重启节点或修改设置。只需运行一个文件，不需要额外安装 Python、Rust、AI 插件或驱动。

## 安装与第一次运行

1. 下载 [Windows 包](https://github.com/JaredChou/Connect/releases/latest/download/Connect-Windows-x64.zip)，右键「全部解压」。把 `Connect.exe` 和 `connectctl.exe` 留在同一文件夹。已装公开版且这两个文件都在，直接用现有的。
2. 按 [客户端指南](CLIENT.md) 放好 `client.json`，双击 `Connect.exe` 核对指纹。后续检查不用启动图形客户端。要排查卡顿，请先在「设置 → 诊断」按需开启记录，然后复现一次。若你只想离线检查，请注意该节点配置是否启用了诊断上传。
3. 在这个文件夹的资源管理器地址栏输入 `powershell` 并回车。不要以管理员身份运行。先看帮助，再做离线检查。

```powershell
.\connectctl.exe help
.\connectctl.exe doctor --offline
$LASTEXITCODE
```

返回的一行 JSON 是给程序读取的摘要。最后一行数字是退出码。0 表示检查完成。若尚未配置节点，3 和 `profile_missing` 是预期结果。需要检查到节点的连接时另运行 `.\connectctl.exe ping`。本机能访问节点不等于两台电脑能直连。

## 直接发给本地 AI

用能访问本机文件夹并能运行命令的 AI 打开解压目录，发出下面这段话。只有网页聊天权限的 AI 不能直接操作电脑，可自行运行上述命令，把输出的单行 JSON 发给它。

> 请用当前文件夹里的 Connect 只读诊断工具排查最近一次串流。先运行 `.\connectctl.exe doctor --offline`。只看这条命令返回的 JSON。若没有日志，告诉我如何在设置里启用并复现。若需要联网，征得我同意再调用一次 `.\connectctl.exe ping`。分开说明节点可达性、设备间的实际线路、视频码率和排队、编码及解码时间。用人话给出最有用的一条建议，并说明哪些还不能确定。不要读取原始日志、client.json 或凭据，不要更改配置、操作桌面或重启服务。

## 命令速查

在 PowerShell 中，表里每条命令前都要加 `.\connectctl.exe `。

| 命令 | 用途 | 联系节点 |
| --- | --- | --- |
| `help` | 中文帮助 | 否 |
| `status` | 检查同目录主程序、数据目录、设置文件是否存在，显示节点配置状态和功能标志 | 否 |
| `stats` | 包含本机检查，汇总最近一次串流尝试 | 否 |
| `doctor --offline` | 与 `stats` 相同，适合本地 AI 先行诊断 | 否 |
| `ping` | 检查到配套节点的系统路由、TCP、TLS 1.3 和 HTTP 响应 | 是 |
| `doctor` | 同时提供本机检查、串流摘要和节点探测 | 是 |

### 提供给本地 AI 的操作说明

1. 从 `doctor --offline` 开始。除帮助外，命令向标准输出写入单行 JSON。读取 `schema`、`exit`、`local_error` 和所需字段。当前 `schema` 为 1。未提供的字段和 `null` 都表示无对应数据。
2. 需要验证节点时，在用户同意联网诊断的范围内运行一次 `ping`。将结果与本地记录分开解释。请勿持续轮询。
3. 报告最可能的原因、支持判断的数字和还不能确认的部分。保留证书验证，不要要求用户提供私钥、完整配置或原始日志。

| 退出码 | 含义与下一步 |
| --- | --- |
| 0 | 检查已完成。仍需读取 `stats.state` 判断有无串流样本。 |
| 2 | 参数不受支持。使用 `help` 查看命令。 |
| 3 | 本机检查未完成。根据 `local_error` 检查主程序位置、数据目录或日志可读性。 |
| 4 | TCP 建连失败。检查节点是否运行、路由与端口放行情况。 |
| 5 | TLS 验证或协商失败。检查系统时间、客户端和节点是否使用同一份有效证书。 |
| 6 | 节点未按时返回有效的 HTTP 200 响应。检查节点健康状态。 |
| 7 | 工具自身无法完成诊断。核对本机配套构建。 |

遇到退出码 3，先看 `local_error` 或 `node.error`。`profile_missing` 表示找不到配置。`profile_untrusted` 需要先打开主程序核对。`profile_changed` 需要恢复原文件或由用户核对新指纹，AI 不应自行信任新配置。`profile_unreadable` 和 `profile_invalid` 分别表示无法安全读取、内容格式不正确。只诊断单台电脑时无需服务器登录密码。

若 `doctor` 有多项失败，退出码优先报告本机问题，同时检查 `node.error`。PowerShell 可直接读取结果。

```powershell
$result = .\connectctl.exe doctor --offline | ConvertFrom-Json
$result.stats
```

### 怎样看数据

- `client.profile` 反映当前确认的节点配置里的发现、报告、会合服务选项。节点当前策略可能已更改。`client.adjacent` 仅表示同目录下找到了主程序文件。
- `stats.state` 为 `no_logs` 时没有可用日志，`no_session` 表示未找到串流记录，`recorded` 表示有记录。最近一次尝试可能没有连上。先看 `ready_seen`、`end`、`samples`，缺少结束标记时无法判断双方现在是否在线。
- `direct` 列出各探测阶段最近的结果。`routes` 按路径统计视频采样次数，`last_route` 是最后一次采样的路径。例如 `relay` 表示中继，`udp_v6` 表示 IPv6 直连，`tcp` 表示 TCP 直连。仅从一次探测失败无法确定运营商是否限速。
- `last_format` 是最后记录的分辨率、目标帧率和编码格式。`p50` 是中位数，`p95` 反映较高的取值。比较 `kbps_p50`、`kbps_p95` 与 `target_kbps_p50` 时要考虑画面变化。静止桌面通常只需要很少的数据。1,000 kbps 等于 1 Mbps。`wire_kbps_p50` 来自传输层计数，与视频内容码率的统计范围不同。
- `encode_us_p95`、`decode_us_p95` 分别汇总有记录的编码、解码耗时，单位为微秒。只处理正值。一个采样窗口内可能有多帧，这里取各窗口平均耗时的高分位值。
- `rtt_ms_p95` 是串流往返延迟的高分位值，`queue_ms_p95` 反映排队压力。`stalls` 是样本内记录的阻塞次数。比较 `fps_p50` 与 `present_fps_p50` 可辅助判断显示是否跟上。`peak_loss_permille` 是可用样本报告的最高丢包千分比。纯 TCP 路径缺少这项测量，独立传输通道也可能报告占位值 0。
- `node.route_found` 表示 Windows 找到了通往节点的路由。`tcp_ms`、`tls_ms`、`ping_ms` 分别计量建连、握手、请求到响应头的耗时。这些值仅针对节点。设备间能否直连、UDP 是否可用、串流带宽和操控延迟都需要单独判断。

### 隐私与范围

工具通过当前用户的目录定位记录或主程序旁的 `ConnectOpenData` 查找公开版数据。读取节点配置及其确认状态、目录定位信息、文件属性和有限的诊断记录。它不会读取设置文件正文、启动客户端、登录、发送日志、审批设备、执行远程操作或更改设置。数据目录须位于本地固定磁盘或可移动磁盘，不支持网络共享、目录链接和硬链接日志。

统计最多读取近七天内的四个 v2 日志，每个上限 512 KiB。只处理完整且符合客户端既有格式的记录。输出省略昵称、设备标识、地址、路径、时间戳、聊天记录及原始日志。

联网探测只连接已确认配置中的节点，使用系统路由。校验证书有效期、地址和固定证书后发送一次 `GET /ping`，不跟随重定向。节点可以看到网络连接的来源地址。TCP、TLS 和 HTTP 的超时分别为 3、3、2 秒。

### Linux 管理端

Linux 节点包内置管理命令，不用把 Windows 的 exe 传过去。登录后运行 `cd ~/Connect`，用 `bash start.sh status` 检查进程、`bash start.sh version` 查看版本、`bash start.sh policy` 查看策略。开启本地诊断后可执行 `bash start.sh devices` 和 `bash start.sh diagnose 2 3`，数字替换为设备列表中的编号。后者会主动请求两端做连通测试，需得到用户同意。不要把设备列表、完整诊断内容或 SSH 凭据发往外部。更改策略和更新服务的命令见 [节点指南](SERVER.md)。

### 开发者复测

准备好与主程序相同的 Windows 构建环境和节点配置后，在仓库根目录执行下列命令。测试使用临时样本和本机临时 TLS 服务。

```powershell
cargo test --locked -p connect-client --bin connectctl
cargo build --locked --release -p connect-client --bin Connect --bin connectctl
```
