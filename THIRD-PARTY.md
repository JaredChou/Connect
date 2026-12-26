# 第三方组件与许可

Connect 的个人自用许可仅适用于作者享有权利的部分。第三方组件保留原有版权和许可条款。下列声明不限制用户依据这些许可已经享有的权利。

发布包的 `notices/` 内，`LICENSES.txt` 按组件列出版本、平台、版权及许可原文。用方括号里的编号在同一文件中搜索，可跳到对应的正文。相同文本只保留一份。`RUST-COPYRIGHT.html` 是所用 Rust 工具链提供的标准库版权说明。这份清单兼顾两个平台，包含参与构建的工具库。某项列入清单不代表它一定在运行。

## Windows 客户端

- 本软件使用 [FFmpeg](https://ffmpeg.org/legal.html) 9.1 的 libavcodec 和 libavutil，按 [GNU LGPL 2.1 或后续版本](https://spdx.org/licenses/LGPL-2.1-or-later.html) 提供。客户端静态链接这两个库。发布构建未启用 GPL、nonfree 或 version3 选项。LGPL 2.1 全文见 `LICENSES.txt` 中的 `COPYING.LGPLv2.1`。
- 在 [对应版本的 Releases](https://github.com/JaredChou/Connect/releases) 下载 `Connect-Update.zip` 中的 `ffmpeg-9.1.tar.xz` 和同一标签的 Connect 源码。FFmpeg 的版本、校验值及编译参数见 `scripts/build-media.ps1` 和 `scripts/configure-media.sh`。构建时只在临时副本中调整 MSVC 版本提示的匹配方式。用户可替换 FFmpeg 源码，重新编译并链接供自己使用。为调试这类修改，可以按 LGPL 第 6 条对组合程序进行必要的逆向工程。此项权利不改变其他独立组件的许可。
- This software is based in part on the work of the Independent JPEG Group.
- 硬件视频接口使用 [Intel oneVPL 2.17.0](https://github.com/intel/libvpl/blob/v2.17.0/LICENSE)、[NVIDIA 编码接口头文件](https://github.com/FFmpeg/nv-codec-headers/tree/n12.2.72.0) 与 [AMD AMF 头文件](https://github.com/GPUOpen-LibrariesAndSDKs/AMF/releases/tag/v1.5.3)。显卡驱动由用户另行安装。
- 软件编码使用 [OpenH264 的 Rust 封装](https://github.com/ralfbiedert/openh264-rs/tree/8c6f1ccd38525d00afe9321c0c5cd90576f14cba) 和随包的 Cisco 源码，按 BSD 两条款许可提供。本项目自行编译，不能按 [Cisco 官方二进制模块的专利安排](https://www.openh264.org/faq.html) 理解。第三方代码许可和视频编码专利授权是不同事项。
- 音频使用 [Opus](https://opus-codec.org/license/) 和 SpeexDSP 重采样器。手柄使用 [SDL 3](https://wiki.libsdl.org/SDL3/FAQLicensing) 及其 HIDAPI，HIDAPI 采用 BSD 选项。ViGEm 客户端接口和系统上的虚拟手柄驱动是独立组件。
- 虚拟网卡使用 [Wintun 0.14.1](https://www.wintun.net/) 官方签名的 x64 DLL，保留原始文件内容，仅使用公开 API。DLL 遵循发行包的 Prebuilt Binaries License，头文件采用 MIT 选项。WireGuard LLC 没有为本项目背书。

## 两端与 Linux 节点

两端均使用 [Rust 标准库](https://rust-lang.org/policies/licenses/)、[iroh](https://github.com/n0-computer/iroh)、[rustls](https://github.com/rustls/rustls) 等组件。iroh 所含源自 Tailscale 的部分保留其 BSD 声明。Linux x86-64 静态程序另含 [musl 1.2.5](https://git.musl-libc.org/cgit/musl/tree/COPYRIGHT?h=v1.2.5)。完整 Cargo 包版本可与同一标签的 `Cargo.lock` 对照。

## 从源码生成随包声明

在完整仓库中构建 Windows 客户端，准备 Rust 的 Linux musl 目标、两个目标的 Cargo 依赖缓存、Rust 本地版权文档和 musl 1.2.5 的 `COPYRIGHT`。用 Python 3.11 或更高版本执行下列命令，把示例路径换成本机的实际位置。

```powershell
py -3 -B scripts/third-party.py --musl-copyright "musl-1.2.5/COPYRIGHT"
```

生成器使用 `cargo metadata` 和 `cargo tree` 读取两个目标的普通依赖与构建依赖，核验 Cargo 包和媒体源码的校验值，离线生成 `build/notices`。部分多许可包没有在单个 crate 内重复附上仓库根目录的文本，清单为此保留 Apache 2.0 选项、[rustls-cert-utils 的 MIT 声明](https://github.com/MOZGIII/rustls-cert-utils/blob/master/LICENSE) 和 OpenH264 封装作者的 BSD 声明。升级依赖后应重新核对第三方条款、实际链接方式及对应源码。
