# Connect

在自己的电脑之间串流桌面与游戏。Windows 客户端可以发送或接收画面、声音和操作，Linux 节点负责设备准入、协助直连和必要时的中继。无需注册账号。

**仅限个人非商业自用和私下修改，禁止另行分发。** 本仓库公开源码，未提供公共节点、预设身份或通用安装包。使用前请阅读 [个人自用许可](LICENSE)。

## 从哪里开始

| 要完成的事 | 入口 |
| --- | --- |
| 第一次搭建 | [部署 Linux 节点](SERVER.md#首次部署) → [生成 Windows 身份并构建客户端](CLIENT.md#首次构建) |
| 添加或移除电脑 | Windows 管理员打开「管理设备」，核对设备编号后批准或撤销 |
| 调整节点 | Windows 管理员点击云服务器行的「节点设置」，或在 Linux 使用 [配置文件和命令行](SERVER.md#日常管理) |
| 查连接、卡顿或更新问题 | [交给本机 AI 的只读诊断命令](CLI.md) |
| 在自己的设备上更新 | [签名和发布更新](CLIENT.md#个人设备更新) |

## 连接方式

1. 各台电脑用同一个节点配置构建的客户端。首次选择数据位置，按需要修改昵称。设备私钥由各自的 Windows 用户保存。
2. 管理员核对自己另一台设备的编号并批准。昵称、电脑名可以重复，不能代替编号确认身份。
3. 选择在线设备，向对方发起串流请求。共享端确认权限后才会开始串流。局域网连接和屏幕共享分别授权。
4. 优先尝试局域网及 IPv4、IPv6 直连。网络受限时可使用 TCP 直连协助，必要时经自己的节点中继。地址转换、无线隔离、带宽与防火墙都会影响结果。设备在线不代表两端可以直连。

| 串流快捷键 | 操作 |
| --- | --- |
| `Ctrl + Enter` | 打开或收起聊天，输入后按 Enter 发送 |
| `Ctrl + Tab` | 调出画质及操作面板 |
| `Ctrl + Esc` | 提示断开，再按一次确认 |

画质可自动调整，也能指定分辨率、帧率和码率。实际编码取决于双方显卡及驱动。虚拟局域网使用 Wintun，首次使用可能需要 Windows 管理员确认。仅批准可信设备，虚拟局域网可让它们访问防火墙允许的本地服务。

## 分开保存两端源码

从完整仓库的根目录运行 PowerShell 7.4+ 命令 `.\package.ps1`，需要 Rust 和 Cargo。它会将两份自用源码及 ZIP 写入 `dist/linux-server` 与 `dist/windows-client` 对应位置，按平台整理依赖锁文件并核对归档。可用 `-Platform Linux` 或 `-Platform Windows` 只导出一端。重复导出时加 `-OutputName dist2` 保留旧文件。包中不含个人节点配置、私钥或程序，仍需执行上述部署和构建步骤。

## 工程结构

| 路径 | 内容 |
| --- | --- |
| `crates/client` | Windows 桌面程序、诊断 CLI、Win32 和 D3D11 媒体实现 |
| `crates/node` | Linux 节点、设备目录、策略、中继、更新和本地诊断 |
| `crates/link`、`crates/network` | 两端的协议、身份、更新验证与网络接口选择 |
| `crates/release` | 在 Windows 本地创建身份及签名更新 |
| `scripts` | 可复用的构建和隔离测试脚本 |

核心代码使用 Rust，Windows 原生媒体部分使用 C++ 和 HLSL。网络与媒体依赖包括 [iroh](https://github.com/n0-computer/iroh)、[rustls](https://github.com/rustls/rustls)、[FFmpeg](https://ffmpeg.org/)、[oneVPL](https://github.com/intel/libvpl)、[OpenH264](https://github.com/cisco/openh264)、[Opus](https://opus-codec.org/)、[SDL](https://github.com/libsdl-org/SDL) 和 [Wintun](https://www.wintun.net/)。第三方组件的权利和许可各自独立。构建脚本获取依赖，仓库不附带第三方运行库、驱动或媒体二进制文件。

## 隐私与许可

- 自建节点可见连接来源和设备登记信息。客户端诊断默认关闭。启用前请了解 [诊断数据范围](CLI.md)。
- `build/`、`bin/` 和 `var/` 包含本地生成的数据。请勿提交自己的节点配置、证书、密钥、日志或已绑定节点的程序。即使界面隐藏服务器地址，编译后的程序仍包含连接所需的地址及公钥。
- 只允许本人使用和私下修改，禁止另行分发源码、修改版或程序，禁止收费和商用。保留 [GitHub 服务条款 D.5](https://docs.github.com/en/site-policy/github-terms/github-terms-of-service#5-license-grant-to-other-users) 要求的站内权利，包括 Fork。可以分享原仓库链接。详细条款见 [LICENSE](LICENSE)。
