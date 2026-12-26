# PrismCast

面向熟人小圈子（1 对 1 ~ 1 对 5）的 **Windows 高分辨率高帧率屏幕共享软件**（Rust 薄引擎 + 全链路 GPU 零拷贝）。

目标：**2K@120fps / 4K@60fps 低延迟**，兼顾打游戏、看番与看代码；基于 **WebRTC 线协议（`str0m`）** 与 **双链级联转发**，在普通家用 50Mbps 上行宽带下也能零流量费分享给多个朋友。

> 当前状态：**Phase 1A** — GPU 全链路零拷贝闭环（`WGC / GPU Pattern → D3D11 Compute Shader → FFmpeg AMF 硬编 → d3d11va 硬解 → 原生 D3D11 Flip SwapChain`）

## 架构概览

```text
[WGC / GPU Pattern]
        │  ID3D11Texture2D (BGRA8, 显存零拷贝)
        ▼
[D3D11 Compute Shader]  (BT.709 limited range, 缩放 & HDR→SDR 预留)
        │  ID3D11Texture2D (NV12, 显存零拷贝)
        ▼
[FFmpeg av1_amf / hevc_amf]  (AV_PIX_FMT_D3D11, ULTRA_LOW_LATENCY, 无 B 帧)
        │  压缩码流 (Phase 1B 接入 str0m WebRTC RTP/TWCC/NACK)
        ▼
[FFmpeg d3d11va 硬解]
        │  ID3D11Texture2D (NV12, 显存零拷贝)
        ▼
[独立原生 HWND + D3D11 Flip SwapChain]  (ALLOW_TEARING, MaxFrameLatency=1)
```

## 50Mbps 家宽上行推荐档位（实测 ~43.6Mbps 持续上行）

| 观看人数 | 推荐拓扑 | 编码与分辨率 | 单路视频码率 | 主播总上行 |
| :--- | :--- | :--- | :--- | :--- |
| 1 对 1 | 直连 P2P | AV1 `2K@120` / `4K@60` | `30~35 Mbps` | `34~40 Mbps` |
| 1 对 2 | 星型直连 | AV1 `2K@60~120` | `16~18 Mbps` | `37~41 Mbps` |
| 1 对 3~4 | 双链级联（树深 ≤ 2） | AV1 `2K@60` / `2K@120`（番剧） | `15~17 Mbps` | `34~39 Mbps` |

> 朋友端显卡若不支持 AV1 硬解，自动协商回退 `hevc_amf`。RDNA 3 AMF 不支持 4:4:4 编码，故不提供 4:4:4 档位。

## Workspace 结构

- `crates/core` — 高精度 QPC 时钟、码率档位表、滑动窗口统计器（FPS / P50 / P95 / 码率）
- `crates/net-probe` — 物理网卡 / 公网 IPv6 / 虚拟 TUN 代理检测与 Clash/Mihomo 直连规则生成
- `crates/capture` — D3D11 上下文、WGC 抓屏、GPU 动态测试源、HLSL `BGRA→NV12` Compute Shader
- `crates/codec` — FFmpeg `AV_PIX_FMT_D3D11` 零拷贝封装（`av1_amf` / `hevc_amf` 硬编、`d3d11va` 硬解）
- `crates/render` — `winit` 原生顶层 HWND + D3D11 Flip SwapChain + `NV12→RGB` 着色器呈现
- `crates/audio` — `WASAPI Process Loopback (INCLUDE_TREE)` + Opus 契约（Phase 1B）
- `crates/transport` — `str0m` WebRTC 传输与双链级联转发契约（Phase 1B / Phase 3）
- `apps/desktop` — `prismcast.exe` CLI / 预览入口（`probe` / `loopback` / `preview`）

## 快速开始（Windows 11）

### 1. 前置工具
- Visual Studio 2022 Build Tools（C++ 桌面开发工作负载）
- Rust stable (`x86_64-pc-windows-msvc`)
- LLVM (`libclang.dll`)

### 2. 下载 FFmpeg LGPL Shared 开发库
```powershell
.\scripts\setup-ffmpeg.ps1
```
*(仅下载到本地 `third_party/ffmpeg/`，已被 `.gitignore` 忽略，不入库。)*

### 3. 加载环境变量并构建
```powershell
. .\scripts\dev-env.ps1
cargo test --workspace
cargo build --release --workspace
```

### 4. 运行诊断、压测与实时预览
```powershell
# 硬件 / AMF / d3d11va / IPv6 / 代理 TUN 诊断
.\target\release\prismcast.exe probe

# 无头全链路 GPU 零拷贝自环压测（2K@120fps AV1）
.\target\release\prismcast.exe loopback --source pattern --codec av1 --width 2560 --height 1440 --fps 120 --bitrate 30 --seconds 5

# 4K@60fps HEVC 压测
.\target\release\prismcast.exe loopback --source pattern --codec hevc --width 3840 --height 2160 --fps 60 --bitrate 35 --seconds 5

# 打开原生 D3D11 窗口实时预览 WGC 抓屏编解码画面
.\target\release\prismcast.exe preview --source wgc --codec av1 --width 2560 --height 1440 --fps 120 --bitrate 30
```

## 开源许可与合规声明

- 本项目源代码采用 [MIT License](LICENSE)。
- 本项目运行时**动态链接** BtbN 发布的 **FFmpeg LGPL Shared** 动态库，遵循 LGPL 许可要求，不在本仓库内分发任何预编译二进制 DLL。
