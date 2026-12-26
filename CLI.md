# Windows 本机诊断

把同一次构建的 `connectctl.exe` 和 `Connect.exe` 放在同一文件夹。无需管理员权限，无需启动图形客户端。在这个文件夹打开 PowerShell，先执行离线检查。

```powershell
.\connectctl.exe doctor --offline
```

| 命令 | 用途 | 联系节点 |
| --- | --- | --- |
| `help` | 中文帮助 | 否 |
| `status` | 检查同目录主程序、数据目录、设置文件是否存在，显示编译时功能标志 | 否 |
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

若 `doctor` 有多项失败，退出码优先报告本机问题，同时检查 `node.error`。PowerShell 可直接读取结果。

```powershell
$result = .\connectctl.exe doctor --offline | ConvertFrom-Json
$result.stats
```

### 怎样看数据

- `client.profile` 反映工具构建时的发现、报告、会合服务选项。节点当前策略可能已更改。`client.adjacent` 仅表示同目录下找到了主程序文件。
- `stats.state` 为 `no_logs` 时没有可用日志，`no_session` 表示未找到串流记录，`recorded` 表示有记录。最近一次尝试可能没有连上。先看 `ready_seen`、`end`、`samples`，缺少结束标记时无法判断双方现在是否在线。
- `direct` 列出各探测阶段最近的结果。`routes` 按路径统计视频采样次数，`last_route` 是最后一次采样的路径。例如 `relay` 表示中继，`udp_v6` 表示 IPv6 直连，`tcp` 表示 TCP 直连。仅从一次探测失败无法确定运营商是否限速。
- `last_format` 是最后记录的分辨率、目标帧率和编码格式。`p50` 是中位数，`p95` 反映较高的取值。比较 `kbps_p50`、`kbps_p95` 与 `target_kbps_p50` 时要考虑画面变化。静止桌面通常只需要很少的数据。1,000 kbps 等于 1 Mbps。`wire_kbps_p50` 来自传输层计数，与视频内容码率的统计范围不同。
- `encode_us_p95`、`decode_us_p95` 分别汇总有记录的编码、解码耗时，单位为微秒。只处理正值。一个采样窗口内可能有多帧，这里取各窗口平均耗时的高分位值。
- `rtt_ms_p95` 是串流往返延迟的高分位值，`queue_ms_p95` 反映排队压力。`stalls` 是样本内记录的阻塞次数。比较 `fps_p50` 与 `present_fps_p50` 可辅助判断显示是否跟上。`peak_loss_permille` 是可用样本报告的最高丢包千分比。纯 TCP 路径缺少这项测量，独立传输通道也可能报告占位值 0。
- `node.route_found` 表示 Windows 找到了通往节点的路由。`tcp_ms`、`tls_ms`、`ping_ms` 分别计量建连、握手、请求到响应头的耗时。这些值仅针对节点。设备间能否直连、UDP 是否可用、串流带宽和操控延迟都需要单独判断。

### 隐私与范围

工具通过当前用户的目录定位记录或主程序旁的 `ConnectOpenData` 查找公开版数据。只读取目录定位信息、文件属性和有限的诊断记录。它不会读取设置文件正文、启动客户端、登录、发送日志、审批设备、执行远程操作或更改设置。数据目录须位于本地固定磁盘或可移动磁盘，不支持网络共享、目录链接和硬链接日志。

统计最多读取近七天内的四个 v2 日志，每个上限 512 KiB。只处理完整且符合客户端既有格式的记录。输出省略昵称、设备标识、地址、路径、时间戳、聊天记录及原始日志。

联网探测只连接编译时指定的节点，使用系统路由。校验证书有效期、地址和固定证书后发送一次 `GET /ping`，不跟随重定向。节点可以看到网络连接的来源地址。TCP、TLS 和 HTTP 的超时分别为 3、3、2 秒。

### 开发者复测

准备好与主程序相同的 Windows 构建环境和节点配置后，在仓库根目录执行下列命令。测试使用临时样本和本机临时 TLS 服务。

```powershell
cargo test --locked -p connect-client --bin connectctl
cargo build --locked --release -p connect-client --bin Connect --bin connectctl
```
