# LumaPlay — 局域网浏览器串流游戏启动器

用 Rust 编写的 Windows 11 游戏启动器：在 Windows 上管理并启动游戏，把画面通过局域网串流到 **Mac / 平板 / 其他电脑的浏览器**，无需在客户端安装任何软件；浏览器中支持 **键盘、鼠标和手柄** 输入，并支持把游戏添加到启动器。

> 主机端：Windows 11（仅主机端需要运行 LumaPlay）  
> 客户端：Mac / Windows / Linux / iPad 上的现代浏览器（推荐 Chrome / Edge；macOS Safari 亦可）  
> 网络：同一局域网（LAN）直连，不经过云端

---

## 功能特性

- **原生 Windows 启动器（egui / eframe）**
  - 游戏库：添加 `.exe`、`.bat`、`.cmd`、`.com`、`.lnk` 快捷方式或 `.url` 网络快捷方式（按钮选择或直接拖放文件到窗口）。
  - 自动提取 exe 图标作为封面；支持导入自定义封面（居中裁切为 16:10 / 960×600）、更换封面、恢复默认封面。
  - 编辑游戏名称、路径、启动参数、工作目录、是否自动切换采集窗口；一键启动 / 停止，记录游玩次数与上次游玩时间。
  - 启动游戏后自动把采集目标切换到游戏窗口，退出后自动切回主显示器。
  - 「串流与连接」页：二维码 + 6 位配对码、局域网地址一键复制、显示器 / 窗口采集目标切换、手柄后端状态与映射说明、实时画质统计。
  - 「设置」页：帧率（15–60）、串流分辨率（原始 / 720p / 1080p / 1440p / 自定义宽度）、H.264 画质 / 码率（40–95，映射为 1.5–60 Mbps 码率目标）、是否采集鼠标指针、启动游戏时最小化启动器、自动切换采集、手柄模式、端口等。
- **浏览器串流（无需客户端）**
  - 浏览器打开 `http://<Windows 局域网 IP>:<端口>/?key=<配对码>`，或输入 6 位配对码即可连接。
  - 采用 **H.264 视频编码 + fMP4 + 浏览器 WebCodecs（MSE 自动回退）** 的低延迟串流：主机端直接驱动 Media Foundation H.264 编码器 MFT（NV12 输入、CBR、低延迟 slice 编码、无 B 帧、1 秒 GOP），自建 fMP4 封装器把每个访问单元打成独立的 `moof` + `mdat`，通过 WebSocket 以 `LMI1`（初始化段 `ftyp` + `moov`）和 `LMF1`（单帧视频分片）二进制消息推送；Windows Graphics Capture 回调线程只做帧回读，专用高优先级编码线程完成缩放、NV12 转换与 H.264 编码并广播给所有客户端。新加入的客户端会立即收到初始化段和当前 GOP 缓存以快速出画；客户端按 `stream_id` / 序号去重，网络拥塞丢帧后自动从 GOP 缓存重新同步。浏览器优先用 `WebCodecs VideoDecoder`（`optimizeForLatency` + 硬件解码优先）直接解析单帧分片并把 `VideoFrame` 画到 canvas，跳过 MSE 缓冲管线；解码队列积压时消耗 `avcC` 重新配置解码器并向主机发送 `keyframe` 请求立即插入 IDR（实测约 20 ms）。浏览器不支持 WebCodecs 或配置失败时自动回退 MSE `MediaSource` + `SourceBuffer` 追直播边缘。默认配置为 1920px 宽 / H.264 画质 85 / 60 FPS（码率目标约 14 Mbps）。
  - 支持画面缩放适配、全屏、鼠标锁定 / 桌面鼠标两种模式、画质面板实时调整（帧率 / 分辨率 / H.264 画质 / 鼠标灵敏度）。
  - HUD 显示端到端延迟（主机采集回读 + 编码 + 网络 + 浏览器解码上屏，使用 `ping/pong` 服务端时间戳做时钟对齐）、真实上屏 FPS 与实时码率。
  - 断线自动重连；WebCodecs 不可用时自动回退 MSE；浏览器完全不支持 H.264 解码时给出明确提示。
- **输入注入**
  - 键盘：浏览器 `KeyboardEvent.code` 映射为 Windows PS/2 Set 1 扫描码，经 Win32 `SendInput` 注入（`KEYEVENTF_SCANCODE`），兼容 RawInput 游戏。
  - 鼠标：锁定模式发送相对位移（适合 3D / FPS），桌面模式发送绝对位置（像远程桌面一样点击 Windows 界面）；支持左中右键、滚轮、侧键；窗口失焦或断开时自动释放所有按键。
  - 手柄：浏览器通过 Web Gamepad API 读取标准映射手柄（Xbox / PlayStation / Switch Pro 等），每帧上报到主机：
    - 主机已安装 **ViGEmBus** 驱动时：创建原生 Xbox 360 虚拟手柄（XInput），游戏直接识别为手柄。
    - 未安装驱动时：自动降级为**键鼠映射**（左摇杆 WASD、右摇杆鼠标、LT/RT 鼠标左右键、A/B/X/Y 空格/Ctrl/R/E、LB/RB Q/F、十字键方向键、Start/Back Esc/Tab、L3/R3/Guide Shift/C/Enter）。
- **安全**
  - 每次启动随机生成 6 位配对码，可通过界面刷新；API 与 WebSocket 均需配对码（`?key=` 或 `X-Luma-Key` 请求头）。
  - 同一 IP 连续失败 12 次后限流；可一键断开所有已连接客户端（强制关闭其 WebSocket）。
  - 数据默认只保存在本机 `data/` 目录。

---

## 截图与界面

原生启动器包含三个页面：

| 页面 | 内容 |
| --- | --- |
| 游戏库 | 游戏 Hero 详情卡（封面、名称、路径、参数、游玩统计、启动/停止/修改/换封面/打开目录/移除）+ 全部游戏网格 |
| 串流与连接 | 左列：配对二维码、6 位配对码、主机地址与 URL 列表、手柄与输入状态；右列：采集开关、采集目标（显示器 / 窗口列表）、串流小贴士 |
| 设置 | 串流画质、启动与设备、网络与数据，修改后「保存并应用」 |

浏览器端包含连接页（配对码输入 + 功能说明）与串流页（画面、HUD、底部控制条、画质/操作说明侧栏、重连遮罩）。

---

## 快速开始（使用发布版）

1. 在 Windows 11 上运行 `LumaPlay.exe`（发布版位于 `target\release\LumaPlay.exe`）。
2. 首次运行会在程序所在目录创建 `data\`（游戏库 `games.json`、设置 `settings.json`、封面 `covers\`）。
3. 若 Windows 防火墙弹出提示，勾选 **专用网络** 并允许访问；否则 Mac 浏览器无法连上主机。
4. 在启动器「游戏库」点击 **＋ 添加游戏**，选择游戏 exe 或快捷方式（也可以直接把文件拖进窗口）。
5. 在启动器「串流与连接」页面查看 6 位配对码和局域网地址（例如 `http://192.168.1.20:8765/?key=ABC123`）。
6. 在 Mac 浏览器中：
   - 用摄像头扫描二维码；或
   - 打开 `http://<Windows IP>:8765/`，输入 6 位配对码；或
   - 直接打开带 `?key=` 的完整地址。
7. 连接成功后即可看到 Windows 桌面画面：
   - 在 Windows 启动器的「串流与连接」页选择要串流的显示器或窗口（或调用 `POST /api/target`）。
   - 在启动器「游戏库」点击 **启动**（或调用 `POST /api/games/{id}/launch`）；LumaPlay 会自动把采集目标切到游戏窗口，退出后切回主显示器。
   - 点击画面开始控制（鼠标锁定模式），或切到「桌面鼠标」像远程桌面一样操作；按 `Esc` 释放鼠标。
   - 接上手柄后按任意键，页面底部会显示「手柄 · Xbox 虚拟手柄」或「手柄 · 键鼠映射」。

### 命令行参数

```
LumaPlay [选项]

选项:
  --headless, --no-gui     仅启动后台串流服务（无桌面窗口）
  -p, --port <端口>        指定 HTTP/WebSocket 端口（默认读取设置，首次为 8765）
  --data-dir <目录>        指定数据目录（游戏库、设置、封面；默认在程序旁的 data 目录）
  -h, --help               显示此帮助
  -V, --version            显示版本
```

环境变量：

| 变量 | 说明 |
| --- | --- |
| `LUMAPLAY_DATA_DIR` | 等同于 `--data-dir` |
| `RUST_LOG` | 日志过滤，如 `lumaplay=debug` |
| `LUMAPLAY_DRY_RUN_INPUT=1` | 测试用：不真正注入键鼠，只统计输入事件 |

> 串流编码使用 Windows 自带的 Media Foundation H.264 编码器（`H264 Encoder MFT`），无需额外安装编码器或驱动；旧的 `LUMAPLAY_TILES` 分片 JPEG 参数已不再使用。

`--headless` 模式会在控制台打印配对码、所有局域网访问 URL 与数据目录，适合服务器 / 无人值守场景，也可通过 REST API 管理游戏库与采集目标。

---

## 手柄：原生 Xbox 360 虚拟手柄（可选）

默认「自动」模式会优先尝试创建虚拟 Xbox 360 手柄，需要 Windows 安装 **ViGEmBus** 驱动：

1. 打开 <https://github.com/nefarius/ViGEmBus/releases/latest> 下载并安装 ViGEmBus。
2. 重启 LumaPlay，或在启动器「设置」页点击 **保存并应用** 重新检测驱动；「串流与连接」页与浏览器「操作说明」中会显示当前后端为 `Xbox 360 虚拟手柄（ViGEm）`。
3. 未安装 ViGEmBus 时自动降级为「键鼠映射」模式，游戏仍可游玩；也可在设置中手动选择「键鼠映射」或「关闭」，保存后立即生效。

> 手柄需要浏览器页面处于前台并已获得焦点；macOS 上推荐用 Chrome / Edge，Safari 需在系统设置中允许浏览器读取游戏控制器，并且部分版本需要先按一下手柄按键才会暴露设备。

---

## 从源码构建

前置条件（Windows 11）：

- Rust 工具链（stable，`x86_64-pc-windows-msvc`）与 MSVC C++ 生成工具（Visual Studio Build Tools，含 Windows SDK）
- Node.js（仅运行端到端测试脚本时需要，运行程序本身不需要）

```powershell
cd D:\work\stream-with-browser
cargo build --release
# 生成：target\release\LumaPlay.exe
```

调试构建：

```powershell
cargo build
.\target\debug\LumaPlay.exe
```

说明：

- `.cargo/config.toml` 配置了 `rsproxy.cn` 稀疏镜像；如在其他网络环境，可删除或改为官方源。
- 仓库没有预置应用图标文件：启动器窗口图标在运行时由代码绘制（紫底播放三角），exe 的图标提取用于游戏卡片封面。
- `Cargo.toml` 的 release 配置开启了 `opt-level=3`、`lto="thin"`、`codegen-units=1`、`strip=true`、`panic="abort"`。

### 项目结构

```
src/
  main.rs      入口、命令行参数、日志、启动 HTTP 服务 / 原生 GUI
  gui.rs       egui/eframe 原生启动器（游戏库、串流与连接、设置、模态框、拖放、toast）
  app.rs       AppState：配对码与鉴权限流、游戏库状态、串流设置、启动/停止游戏与窗口跟踪
  server.rs    Axum HTTP + WebSocket 服务（内嵌前端资源、REST API、LMI1/LMF1 推流、GOP 重同步、断开客户端）
  capture.rs   Windows Graphics Capture 采集、WGC 回调与编码解耦、GPU NV12 转换调度、CPU 回退路径、H.264 视频帧编码与 GOP 缓存
  gpu_convert.rs D3D11 全屏三角形 pixel shader 缩放 + BGRA/RGBA→NV12（BT.601 limited range），仅回读 1080p NV12（约 3 MB）
  h264.rs      Media Foundation H.264 编码器封装（IMFTransform / ICodecAPI、输入/输出 sample 复用）、NV12 CPU 转换回退、fMP4（ftyp/moov/moof/mdat）封装与码率模型
  input.rs     Win32 SendInput 键鼠注入、手柄后端（ViGEm 或键鼠映射）
  keymap.rs    KeyboardEvent.code → Windows 扫描码映射
  library.rs   游戏库与设置的读写、封面导入/裁切、路径规范化
  winutil.rs   窗口/显示器枚举、启动进程、前台窗口、图标提取等 Win32 辅助
  models.rs    数据结构与默认设置
  protocol.rs  主机 ↔ 浏览器 JSON 消息（hello/status/config/stats 等）
web/
  index.html   浏览器端页面（连接页 + 串流页）
  app.js       浏览器端逻辑（WS、WebCodecs 低延迟播放 + MSE 回退、端到端延迟统计、键鼠/手柄采集、HUD、面板）
  style.css    浏览器端样式
  favicon.svg  站点图标
scripts/
  e2e-api.mjs      REST + WebSocket + 启动/自动切换窗口端到端测试
  e2e-browser.mjs  Edge/Chrome CDP 浏览器端到端测试（真实键鼠事件 + 虚拟手柄）
```

### 架构与协议概要

- **视频**：`windows-capture` 捕获显示器或窗口 →
  - **零客户端时跳过回读/编码**：WGC 回调在 `active_clients == 0` 时不做 staging 回读、不做颜色转换，仅让 worker 更新采集状态，空闲 CPU/GPU 占用几乎为零；首个客户端连接后创建新的编码会话与 IDR 关键帧。
  - **GPU 缩放 + NV12 转换（默认路径）**：在 WGC 回调线程用 D3D11 全屏三角形 pixel shader（`SV_VertexID`，无顶点缓冲）把 WGC 纹理 `CopyResource` 到可采样纹理后，分两个 pass 输出 `R8_UNORM` Y 平面和 `R8G8_UNORM` UV 平面（BT.601 limited range，线性采样缩放），再 `CopyResource` 到持久 staging 纹理并只回读 1080p NV12（约 3 MB，相比 4K RGBA 约 33 MB 降低一个数量级），结果直接作为 NV12 交给编码 worker（不再在 CPU 上缩放/转色）。若 GPU 转换初始化或执行失败，会记录警告并自动永久回退到 CPU 路径。
  - **CPU 回退路径**：从持久复用的 D3D11 staging 纹理回读 RGBA，交给独立 `luma-frame-worker` 编码线程（只保留最新待编码帧，旧缓冲回收复用），用持久 Rayon 线程池并行双线性缩放（RGBA→RGB）与并行 NV12 转换。
  - **H.264 编码**：直接驱动 Media Foundation `H.264 Encoder MFT`（`IMFTransform` + `ICodecAPI`：CBR、目标码率、1 秒 GOP、BPictureCount=0、`AVLowLatencyMode` slice 编码；这些属性必须在 `SetOutputType` 之前设置，否则编码器会回到多帧流水线并引入约 18 帧延迟），**复用输入 NV12 sample/buffer 与输出 sample/buffer**，避免每帧多次分配多 MB 缓冲；输出 AVCC 访问单元。当前选择同步 inbox 编码器（`MFT_ENUM_FLAG_SYNCMFT`），硬件 MFT（NVIDIA/AMD）为异步 MFT 且需要 D3D11 device-manager + NV12 纹理输入管线，尚未接入，代码中保留硬件候选探测/回退注释。
  - **fMP4 与传输**：自建 fMP4 封装器生成 `ftyp` + `moov`（`avc1` + `avcC`）初始化段和逐帧 `moof` + `mdat` 分片（`tfhd` 使用 default-base-is-moof，`tfdt` v1，`trun` 的 `data_offset` 相对 `moof` 起点指向 `mdat` 负载）。主机按 `stream_id` 管理编码会话（分辨率 / 帧率 / 码率或采集目标变化时重建编码器并递增 `stream_id`），在 `CaptureShared` 中维护当前初始化段与最近 GOP 缓存（最多 600 帧），客户端入场或广播积压（`Lagged`）时补发初始化段与完整 GOP 实现快速重同步。WebSocket 二进制消息：`LMI1` 初始化消息 = 16 字节小端头（魔数 `LMI1`、`stream_id` u32、宽 u16、高 u16、FPS u16、码率 kbps u16）+ `ftyp` + `moov`；`LMF1` 帧消息 = 24 字节小端头（魔数 `LMF1`、`stream_id` u32、`seq` u32、`ts_ms` u64、`flags` u32，bit0=关键帧）+ `moof` + `mdat`。服务端监听连接启用 `TCP_NODELAY`，按客户端 `stream_id` / `seq` 去重。
  - **浏览器端（低延迟双路径）**：优先启用 **WebCodecs**：从初始化段取出 `avcC` 记录，`new VideoDecoder({ optimizeForLatency: true, hardwareAcceleration: 'prefer-hardware' })` 配置 `avc1.PPCCLL`；每个 `LMF1` 分片在浏览器内解析 `moof/traf/tfdt/trun` 得到 AVCC 样本与解码时间，用 `EncodedVideoChunk` 直接送解码器，输出 `VideoFrame` 立即 `drawImage` 到 2D canvas（`alpha:false, desynchronized:true`，隐藏 `<video>`），完全绕开 MSE 的追加缓冲与播放器管线。解码队列达到阈值时关闭并重建解码器、发送 `{type:"keyframe"}` 请求主机立刻产生 IDR，丢弃旧参考帧并在关键帧到达后无花屏恢复。若 WebCodecs 不可用、`avcC` 缺失或首次配置失败则自动回退 MSE（也可用 `?mse=1` 强制 MSE 对比测试）：用 `MediaSource` + `SourceBuffer` 追加初始化段和逐帧分片，持续追到直播边缘并回收旧缓冲。HUD 的“延迟”用 `LMF1` 的 `ts_ms`、浏览器上屏时间与 `pong.server_time` 估算的主机-浏览器时钟偏移计算端到端延迟（含采集回读与编码耗时），FPS 在 WebCodecs 下统计实际绘制帧数、MSE 下使用 `requestVideoFrameCallback`。
  - **主机按需关键帧**：WebSocket 文本消息 `{type:"keyframe"}` 触发 `CaptureShared::request_keyframe()`，编码 worker 在下一帧调用 `ICodecAPI::CODECAPI_AVEncVideoForceKeyFrame` 立即输出 IDR（实测请求到收到 IDR 约 22 ms），供浏览器解码器重建、窗口切回或网络抖动后快速恢复而无需等待 1 秒 GOP。
  - **实测（Release，RTX 3060 Laptop / Ryzen 9 5900HX，3840×2160 → 1920×1080@60，默认画质 85/14.25 Mbps，动态画面）**：输出约 59.9 FPS、约 5.4 Mbps（简单动画）到更高（复杂游戏随画面变化逼近码率上限）；主机 `readback_ms`（GPU 缩放+Nv12 回读）约 2 ms、`encode_ms` 约 5 ms，相比优化前的 `readback_ms≈17 ms`、`encode_ms≈12 ms` 下降约 65%；`/api/status` 的 `capture` 新增 `encoder`（MFT 名称）与 `convert`（`gpu`/`cpu`）。**WebCodecs 对比 MSE（同机 localhost + Edge 132 headless `--use-angle=d3d11`，7 秒动态动画，时钟同源）**：WebCodecs 路径“主机发布→浏览器上屏”中位约 0.7 ms，端到端（含回读 + 编码）中位约 7.9 ms、稳态 57–60 FPS；MSE 回退路径上屏中位约 107 ms、端到端中位约 113 ms，**浏览器端延迟降低约一个数量级**；按需 `keyframe` 请求到收到 IDR 实测约 22 ms；动态画面 HUD 实测 `encode_ms≈5 ms`、`readback_ms≈1.8 ms`。WGC 回调线程与编码线程设置为高优先级（`THREAD_PRIORITY_HIGHEST`）；实际帧率与带宽随画面动态程度、源窗口合成帧率、网络与浏览器解码能力变化。
- **控制消息（WebSocket 文本 JSON）**：`hello` / `status` / `capture_state` / `config` / `stats` / `pong`（含 `server_time` 用于客户端时钟对齐）/ `notice` / `error`；客户端发送 `input`（`keyboard` / `mouse` / `gamepad` / `focus`）、`ping`、`config`、`keyframe`（按需 IDR）、`release_all` 等。
- **REST API**（均需 `?key=<配对码>` 或 `X-Luma-Key` 请求头）：
  - `GET /api/connect`、`GET /api/status`
  - `GET/POST /api/games`、`PATCH/DELETE /api/games/{id}`、`POST /api/games/{id}/launch`、`POST /api/games/{id}/stop`
  - `POST /api/target`、`POST /api/config`、`POST /api/capture`、`POST /api/clients/disconnect`
- **采集目标**：在 GUI 或 API 中切换显示器 / 窗口；启动游戏后后台线程跟踪新窗口并自动切换采集，游戏退出后切回主显示器。
- **输入注入**：键盘使用扫描码；鼠标支持绝对（桌面）/相对（锁定）移动；手柄在主机端通过 `vigem-client` 驱动虚拟 Xbox 360 手柄，或转换为键盘鼠标事件。

---

## 测试

```powershell
# 单元测试（Media Foundation H.264 编码与 fMP4 封装、NV12 转换、视频帧编码链路、图标提取、采集缩放、键码映射、封面裁切等）
cargo test

# REST + WS + 启动游戏 / 自动切换窗口 E2E（需要先启动一个 headless 主机）
$env:LUMAPLAY_DRY_RUN_INPUT = "1"
.\target\debug\LumaPlay.exe --headless --port 18765 --data-dir .\target\e2e-data
# 从控制台输出获取配对码，另开终端：
node scripts/e2e-api.mjs --url http://127.0.0.1:18765 --key <配对码> --data-dir target\e2e-data --fixture-dir target\e2e-fixtures

# 浏览器 E2E（自动启动本机 Edge headless，通过 CDP 注入真实键鼠事件与虚拟手柄；默认验证 WebCodecs 路径）
node scripts/e2e-browser.mjs --url "http://127.0.0.1:18765/?key=<配对码>" --shot target\web-stream.png --panel-shot target\web-panel.png
# 强制 MSE 回退路径回归（在 URL 后附加 &mse=1）
node scripts/e2e-browser.mjs --url "http://127.0.0.1:18765/?key=<配对码>&mse=1" --shot target\web-stream-mse.png --panel-shot target\web-panel-mse.png
```

- `scripts/e2e-api.mjs` 会用系统自带的 `csc.exe` 编译一个 900×620 的 WinForms 测试窗口（`LumaPlayTestGame.exe`）用于验证启动、运行状态与自动切换采集窗口；若 `csc.exe` 不存在会自动跳过启动相关用例。
- `scripts/e2e-browser.mjs` 仅依赖 Node 22 原生 WebSocket（无 npm 依赖），使用 Edge（或 `--browser` 指定 Chrome）无头模式；在无桌面会话 / 远程会话中桌面画面可能为黑屏，此时 canvas 与统计仍应正常工作。

---

## 常见问题与已知限制

- **Mac 浏览器打不开页面**：确认 Mac 与 Windows 在同一局域网；Windows 防火墙允许 `LumaPlay.exe` 或放行 TCP 端口（默认 8765）。可在管理员 PowerShell 中执行：
  `New-NetFirewallRule -DisplayName "LumaPlay" -Direction Inbound -Protocol TCP -LocalPort 8765 -Action Allow -Profile Private`
- **画面卡顿 / 帧率低**：先在浏览器「画质」或启动器设置中降低分辨率、帧率或 H.264 画质（码率目标）；优先使用有线网络或 5GHz Wi-Fi。主机端已默认开启 1920px / 60 FPS / H.264 画质 85、TCP_NODELAY 与高优先级采集/编码线程；H.264 使用 1 秒 GOP，断流后会自动从最近关键帧重同步。若画面动态很大导致带宽占满，可降低 H.264 画质档位（40–95 对应约 0.045–0.130 bit/pixel/frame，1080p60 约 1.5–60 Mbps）。
- **某些游戏黑屏或无法输入**：请把游戏设为「无边框窗口」或「窗口化全屏」；独占全屏（Exclusive Fullscreen）模式可能绕过桌面合成导致捕获黑屏。部分以管理员权限运行的游戏需要在管理员权限下运行 LumaPlay 才能注入输入。
- **手柄没有反应**：确认浏览器检测到手柄（页面底部手柄状态），并检查主机的「手柄后端」；安装 ViGEmBus 可获得原生 XInput 手柄，否则使用键鼠映射。远程桌面 / 虚拟机 / 部分浏览器后台标签页可能暂停 Gamepad API 轮询。
- **帧率上限**：默认 1920px 宽 / 60 FPS / H.264 画质 85；主机端 GPU shader 完成缩放与 NV12 转换（1080p 回读约 3 MB）、H.264 编码解耦并复用 sample 缓冲、使用 Media Foundation 低延迟 slice 编码与 1 秒 GOP，默认 1080p60 码率目标约 14.25 Mbps。实际帧率还受源窗口合成帧率、画面变化频率、Wi-Fi 带宽与浏览器端 H.264 硬件/软件解码能力限制（可在设置中调整分辨率 / 帧率 / H.264 画质）。
- **已知限制**：
  - 仅支持 **Windows 主机**；目前**不支持音频串流**。
  - 硬件 H.264 MFT（NVENC/AMF）：已实测枚举并激活 `NVIDIA H.264 Encoder MFT`，解锁异步属性后可完成类型协商，但在本机 RTX 3060 Laptop 驱动上即使绑定 `IMFDXGIDeviceManager` 并输入 D3D11 NV12 纹理，`ProcessOutput` 仍返回 `0x8000FFFF`；AMD MFT 激活失败。当前版本继续使用 GPU 缩放/转色（D3D11 pixel shader）+ 同步 inbox H.264 Encoder MFT，硬件编码可改为直接调用 NVENC/AMF SDK 的原生 API 实现零拷贝。
  - 仅支持单一运行中游戏与单一采集目标（不支持多手柄 / 多路同时采集）。
  - 无 TLS 加密，仅面向可信局域网使用，请勿把端口暴露到公网。
  - 浏览器端优先使用 WebCodecs H.264 解码（`VideoDecoder`，Chrome / Edge 94+ / Safari 16.4+ 等）；不支持时自动回退 MSE H.264（`MediaSource.isTypeSupported('video/mp4; codecs="avc1.xxyyzz"')`）。可用 `?mse=1` 强制走 MSE 做对比；老旧或缺少 H.264 解码器的浏览器会显示错误提示而不能播放。
  - 封面导入与编辑在原生启动器中完成；REST API 不提供封面上传。
  - 需要 Windows 10 1903+ / Windows 11 的 Windows Graphics Capture 能力。
- **数据目录**：调试构建默认 `./data`，发布构建默认在 `<exe 所在目录>/data`；可用 `--data-dir` 或 `LUMAPLAY_DATA_DIR` 覆盖。删除 `data/` 即重置全部设置与游戏库。

---

## 许可

MIT