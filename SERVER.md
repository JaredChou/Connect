# 在 Linux 上自建节点

使用自己的 Linux 账号运行服务。以下命令从仓库根目录执行，适用于 Ubuntu 24.04 x86-64。第一次需要下载并编译 Rust 依赖，后续直接运行 `bin/connect-node`。不依赖 Docker。

## 首次部署

1. 准备 Git、Bash、C/C++ 构建工具、`flock`、`pkg-config` 和当前稳定版 Rust。Ubuntu 可先运行下列命令，Rust 按 [官方安装说明](https://rustup.rs/) 配置。编译和运行节点都使用普通用户。

   ```bash
   sudo apt update
   sudo apt install -y git build-essential pkg-config util-linux ca-certificates
   rustc --version
   cargo --version
   git clone https://github.com/JaredChou/Connect.git
   cd Connect
   bash start.sh build
   ```

   内存紧张的机器可以用 `CARGO_BUILD_JOBS=1 bash start.sh build`。不要把同一个 `var/` 用于两个节点。

2. 首次初始化时填写这台节点对客户端可达的 IPv4。以下地址是文档示例，必须替换。

   ```bash
   bash start.sh init 192.0.2.10
   ```

   此时只生成配置和 TLS 身份。提示 `LOCKED` 表示尚未提供管理员公钥，节点会拒绝所有设备。只想在 Linux 本机试跑，可在单独的空目录副本执行 `bash start.sh start`，默认只监听回环。首次生成的证书绑定地址，正式使用请从独立目录重新初始化。

3. 在自己的 Windows 管理电脑执行 [首次构建](CLIENT.md#首次构建) 的 `Init` 步骤。通过已核实主机身份的 SSH/SFTP 将 `owner.pub` 放到节点 `var/config/`。若准备使用个人更新，再放入同一次生成的 `updates.pub`。二者是不同的 32 字节文件，保持原样。不要复制 Windows 凭据或私钥。

4. 默认 TCP 和 UDP 使用同一个端口 `4433`。TCP 承载目录、更新、直连协助和备用中继，UDP 用于 QUIC 地址发现。云平台安全组与主机防火墙都需允许所选端口。脚本不会改变 SSH、系统防火墙或云面板。需要修改端口、允许更新或允许编译带诊断上传能力的客户端，先编辑 `var/config/node.json`。

   ```bash
   bash start.sh check
   bash start.sh start
   bash start.sh status
   bash start.sh export
   ```

5. 把生成的 `var/config/client.json` 通过同一可信通道传回 Windows 的 `build/site/client.json`。它含地址、证书和公钥，用于固定客户端信任的节点。检查来源，防止被替换。按 [Windows 构建说明](CLIENT.md) 完成客户端。该文件不包含节点私钥。

## 日常管理

| 在仓库根目录执行 | 用途 |
| --- | --- |
| `bash start.sh status` | 检查进程和本机 TLS 健康响应 |
| `bash start.sh policy` | 查看配置文件中的四个可在线调整的选项 |
| `bash start.sh policy allow_join off` | 关闭新设备申请，保留现有准入 |
| `bash start.sh policy relay on` | 允许建立新的中继连接 |
| `bash start.sh policy rendezvous on` | 开启 TCP 直连协助 |
| `bash start.sh policy reports off` | 停止接收新的连接诊断 |
| `bash start.sh check` | 校验配置、证书和登记数据 |
| `bash start.sh reload` | 校验文件并请求运行中的节点重新加载四项策略 |
| `bash start.sh notify` | 重新读取策略并通知在线客户端检查节点更新包 |
| `bash start.sh logs` | 显示最近的节点输出，按 Ctrl+C 退出查看 |
| `bash start.sh stop`、`bash start.sh restart` | 停止或重启脚本管理的进程 |
| `bash start.sh run` | 在前台运行，适合交由外部进程管理器管理 |
| `bash start.sh test` | 执行节点与协议测试 |

Windows 管理员也能从首页节点行或「设置 → 通用」进入节点设置。管理员保存会写入同一份 JSON。若另一端已修改，先读回最新内容再决定是否保存。关闭中继只限制新中继连接，关闭设备申请不会撤销旧设备。申请仍需管理员逐台批准。

### 直接编辑配置

配置示例见 [node.example.json](crates/node/node.example.json)。实际使用 `var/config/node.json`。编辑前保留私有备份，不要同时在 Windows 和编辑器里修改。保存后先执行 `bash start.sh check`。

- `allow_join`、`relay`、`rendezvous`、`reports` 可用 `reload` 生效。命令行 `policy` 修改后会自动请求重载。可从 Windows 重新打开节点设置核实实时值。
- `public_ip` 为客户端连接地址，`listen_ip` 为本机绑定地址，`port` 为监听端口。变更地址需要配套证书。地址、端口、证书或公钥变化要重新导出配置并构建客户端。
- `quic_discovery` 控制地址发现，变更后应重新导出和构建。`diagnostics` 控制 Linux 本机的诊断接口。`updates` 控制签名更新，开启前放好 `updates.pub`。
- `max_connections` 控制并发连接上限，范围为 32 至 4096。`relay_bytes_per_second` 是每个中继客户端的接收速率上限，单位为字节每秒。`relay_burst_bytes` 控制短时突发额度。实际吞吐还受两端及节点线路限制。
- 四个在线选项以外的更改需要重启。若同时更改了其他配置，直接使用 `restart`。在外部进程管理器下，使用其重载或重启命令，重载信号为 SIGHUP。

### 本地排查两台设备

把 `diagnostics` 调为 `true` 并重启。该功能只通过运行用户的私有 Unix 套接字工作，不开放公网管理端口。

```bash
bash start.sh devices
bash start.sh diagnose 2 3
```

从第一条命令取得两台已准入设备的 `device` 数字编号，替换示例中的 2 和 3。检查返回的 `checks[].status` 和 `result`。节点可达、直连回包、中继交换、虚拟地址响应是不同结果。设备离线时无法验证两端直连。同一设备探测有 15 秒冷却。退出码 2 表示参数有误，3 表示诊断未启用或节点不可用，4 表示通信失败，5 表示设备未知或正在冷却。

## 数据与恢复

默认目录为 `var/config`、`var/data`、`var/run`。可用 `CONNECT_HOME` 一起改到专用目录，所有管理命令使用同一环境。建议目录权限 700，私钥和备份仅限运行用户读取。证书 `node.der` 与 `tls.key` 要成对保管。首次带管理员身份运行后，节点会固定管理员公钥。管理员公钥丢失或不一致时应从可信备份恢复。

设备记录在 `var/data/members.json`，诊断归档在 `var/data/reports/`，更新包在 `var/data/release/`。保留整个私有数据目录和对应 Windows 身份，避免把它们放进公共仓库或公共下载站。管理员私钥遗失时，仅有公钥无法恢复管理员身份。
