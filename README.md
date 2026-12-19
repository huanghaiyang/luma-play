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
  - 「设置」页：帧率（15–60）、串流分辨率（原始 / 720p / 1080p / 1440p / 自定义宽度）、JPEG 画质（40–95）、是否采集鼠标指针、启动游戏时最小化启动器、自动切换采集、手柄模式、端口等。
- **浏览器串流（无需客户端）**
  - 浏览器打开 `http://<Windows 局域网 IP>:<端口>/?key=<配对码>`，或输入 6 位配对码即可连接。
  - 画面采用「只保留最新帧」的低延迟模型：WebSocket 二进制帧（`LMF2` 帧头 + 多条横向分片 JPEG），Windows Graphics Capture 回调线程只做帧回读并立即交给专用编码线程；主机端使用持久 D3D11 staging 纹理、Rayon 线程池并行缩放与分片 JPEG 编码（默认 12 分片，16 像素对齐），浏览器端使用两个常驻 Web Worker 并行构造 Blob 并解码分片（`createImageBitmap`），解码后的 `ImageBitmap` 零拷贝传回主线程绘制，主线程不再承担解码与 Blob 拷贝工作；Worker 不可用或失败时自动回退主线程解码。客户端较慢时自动丢弃旧帧，不积压延迟。默认配置为 1920px 宽 / JPEG 画质 85 / 60 FPS。
  - 支持画面缩放适配、全屏、鼠标锁定 / 桌面鼠标两种模式、画质面板实时调整（帧率 / 分辨率 / JPEG 质量 / 鼠标灵敏度）。
  - 断线自动重连。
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
| `LUMAPLAY_TILES` | 可选：串流横向分片数（1–12，默认 12）。分片越多主机单帧编码越快、帧率越高；浏览器端性能较弱时可改为 8 或 6 以降低每帧解码开销 |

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
  server.rs    Axum HTTP + WebSocket 服务（内嵌前端资源、REST API、WS 帧推送、断开客户端）
  capture.rs   Windows Graphics Capture 采集、WGC 回调与编码解耦、持久 D3D11 staging 回读、Rayon 并行缩放与分片 JPEG 编码（只保留最新帧）
  input.rs     Win32 SendInput 键鼠注入、手柄后端（ViGEm 或键鼠映射）
  keymap.rs    KeyboardEvent.code → Windows 扫描码映射
  library.rs   游戏库与设置的读写、封面导入/裁切、路径规范化
  winutil.rs   窗口/显示器枚举、启动进程、前台窗口、图标提取等 Win32 辅助
  models.rs    数据结构与默认设置
  protocol.rs  主机 ↔ 浏览器 JSON 消息（hello/status/config/stats 等）
web/
  index.html   浏览器端页面（连接页 + 串流页）
  app.js       浏览器端逻辑（WS、二进制帧解码、键鼠/手柄采集、HUD、面板）
  style.css    浏览器端样式
  favicon.svg  站点图标
scripts/
  e2e-api.mjs      REST + WebSocket + 启动/自动切换窗口端到端测试
  e2e-browser.mjs  Edge/Chrome CDP 浏览器端到端测试（真实键鼠事件 + 虚拟手柄）
```

### 架构与协议概要

- **视频**：`windows-capture` 捕获显示器或窗口 → WGC 回调只从持久复用的 D3D11 staging 纹理回读帧（`CopyResource` + `Map`，避免每帧重建纹理），把 owned 像素缓冲交给独立的 `luma-frame-worker` 编码线程（只保留最新待编码帧，旧缓冲回收复用）→ 持久 Rayon 线程池（最多 12 线程）并行双线性缩放（RGBA→RGB，缓存采样表）与按 16 像素对齐的横向分片并行 `jpeg-encoder` 编码 → 仅保留最新帧并通过 WebSocket 广播给所有客户端。服务端监听连接启用 `TCP_NODELAY` 关闭 Nagle 算法。二进制帧格式：24 字节基础头（魔数 `LMF2`、序号、宽高、时间戳、分片数、保留字段）+ 每片 8 字节描述（起始 y、高度、JPEG 长度）+ 各分片完整 JPEG 数据；浏览器把分片拆给两个常驻 Web Worker 并行构造 Blob、并行 `createImageBitmap`，再把 `ImageBitmap` 零拷贝传回主线程按 y 偏移绘制到 canvas（Worker 异常时回退主线程）。WGC 采集回调线程与 `luma-frame-worker` 编码线程设置为高优先级（`THREAD_PRIORITY_HIGHEST`），降低后台 CPU 负载对帧节奏的干扰。默认 1920px / 画质 85 / 60 FPS：本机实测 1920×1246 高动态动画窗口（RTX 3060 Laptop / Ryzen 9 5900HX）主机端 WebSocket 输出约 48–59 FPS、33–43 Mbps（随系统后台负载波动，负载较低时约 58–59 FPS / 41–43 Mbps），`encode_ms` 约 11–20 ms、`readback_ms` 约 4–8 ms（旧版单线程整帧路径约 30 FPS / 18–24 Mbps）。浏览器端 A/B（Edge 132 无头、同机同源）：引入双 Worker 解码后，HUD 接收→绘制延迟均值由约 11.3 ms 降到约 7.3 ms（采样 4.6–9.0 ms），浏览器平均帧率由约 39.8 FPS 提升到约 47.1 FPS（提升约 18%，基本追平主机输出帧率）；旧版在主线程逐片 `new Blob` + `createImageBitmap` 时这部分耗时约 29 ms/帧，双 Worker 独立微基准约 13.5 ms/帧。帧率仍受源窗口合成帧率、CPU 负载与浏览器端设备性能限制；分片数可通过 `LUMAPLAY_TILES` 调整。
- **控制消息（WebSocket 文本 JSON）**：`hello` / `status` / `capture_state` / `config` / `stats` / `pong` / `notice` / `error`；客户端发送 `input`（`keyboard` / `mouse` / `gamepad` / `focus`）、`ping`、`set_config` 等。
- **REST API**（均需 `?key=<配对码>` 或 `X-Luma-Key` 请求头）：
  - `GET /api/connect`、`GET /api/status`
  - `GET/POST /api/games`、`PATCH/DELETE /api/games/{id}`、`POST /api/games/{id}/launch`、`POST /api/games/{id}/stop`
  - `POST /api/target`、`POST /api/config`、`POST /api/capture`、`POST /api/clients/disconnect`
- **采集目标**：在 GUI 或 API 中切换显示器 / 窗口；启动游戏后后台线程跟踪新窗口并自动切换采集，游戏退出后切回主显示器。
- **输入注入**：键盘使用扫描码；鼠标支持绝对（桌面）/相对（锁定）移动；手柄在主机端通过 `vigem-client` 驱动虚拟 Xbox 360 手柄，或转换为键盘鼠标事件。

---

## 测试

```powershell
# 单元测试（图标提取、采集缩放、键码映射、封面裁切等）
cargo test

# REST + WS + 启动游戏 / 自动切换窗口 E2E（需要先启动一个 headless 主机）
$env:LUMAPLAY_DRY_RUN_INPUT = "1"
.\target\debug\LumaPlay.exe --headless --port 18765 --data-dir .\target\e2e-data
# 从控制台输出获取配对码，另开终端：
node scripts/e2e-api.mjs --url http://127.0.0.1:18765 --key <配对码> --data-dir target\e2e-data --fixture-dir target\e2e-fixtures

# 浏览器 E2E（自动启动本机 Edge headless，通过 CDP 注入真实键鼠事件与虚拟手柄）
node scripts/e2e-browser.mjs --url "http://127.0.0.1:18765/?key=<配对码>" --shot target\web-stream.png --panel-shot target\web-panel.png
```

- `scripts/e2e-api.mjs` 会用系统自带的 `csc.exe` 编译一个 900×620 的 WinForms 测试窗口（`LumaPlayTestGame.exe`）用于验证启动、运行状态与自动切换采集窗口；若 `csc.exe` 不存在会自动跳过启动相关用例。
- `scripts/e2e-browser.mjs` 仅依赖 Node 22 原生 WebSocket（无 npm 依赖），使用 Edge（或 `--browser` 指定 Chrome）无头模式；在无桌面会话 / 远程会话中桌面画面可能为黑屏，此时 canvas 与统计仍应正常工作。

---

## 常见问题与已知限制

- **Mac 浏览器打不开页面**：确认 Mac 与 Windows 在同一局域网；Windows 防火墙允许 `LumaPlay.exe` 或放行 TCP 端口（默认 8765）。可在管理员 PowerShell 中执行：
  `New-NetFirewallRule -DisplayName "LumaPlay" -Direction Inbound -Protocol TCP -LocalPort 8765 -Action Allow -Profile Private`
- **画面卡顿 / 帧率低**：先在浏览器「画质」或启动器设置中切换预设（流畅 720p / 均衡 1080p / 清晰 1080p），降低 JPEG 画质或分辨率；优先使用有线网络或 5GHz Wi-Fi。主机端已默认开启 1920px / 60 FPS / 画质 85、TCP_NODELAY 与高优先级采集/编码线程；浏览器端默认使用双 Web Worker 并行解码分片；若主机 CPU 强但浏览器设备较旧，可设置环境变量 `LUMAPLAY_TILES=8`（或 6）减少分片解码开销；反之可保持默认 12 分片以吃满主机编码吞吐。
- **某些游戏黑屏或无法输入**：请把游戏设为「无边框窗口」或「窗口化全屏」；独占全屏（Exclusive Fullscreen）模式可能绕过桌面合成导致捕获黑屏。部分以管理员权限运行的游戏需要在管理员权限下运行 LumaPlay 才能注入输入。
- **手柄没有反应**：确认浏览器检测到手柄（页面底部手柄状态），并检查主机的「手柄后端」；安装 ViGEmBus 可获得原生 XInput 手柄，否则使用键鼠映射。远程桌面 / 虚拟机 / 部分浏览器后台标签页可能暂停 Gamepad API 轮询。
- **帧率上限**：默认 1920px 宽 / 60 FPS / 画质 85；主机端 WGC 回读与编码解耦（采集/编码线程最高优先级）、最多 12 线程并行缩放与 12 分片 JPEG 编码，1920px 输出实测约 48–59 FPS / 33–43 Mbps（随系统负载波动）；浏览器端使用双 Web Worker 并行解码分片，实测浏览器显示帧率提升约 18%、接收→绘制延迟均值约 7.3 ms。实际帧率还受源窗口合成帧率、Wi-Fi 带宽与浏览器端解码能力限制（可在设置中调整分辨率 / 帧率 / 画质，或用 `LUMAPLAY_TILES` 调整分片数）。
- **已知限制**：
  - 仅支持 **Windows 主机**；目前**不支持音频串流**。
  - 仅支持单一运行中游戏与单一采集目标（不支持多手柄 / 多路同时采集）。
  - 无 TLS 加密，仅面向可信局域网使用，请勿把端口暴露到公网。
  - 封面导入与编辑在原生启动器中完成；REST API 不提供封面上传。
  - 需要 Windows 10 1903+ / Windows 11 的 Windows Graphics Capture 能力。
- **数据目录**：调试构建默认 `./data`，发布构建默认在 `<exe 所在目录>/data`；可用 `--data-dir` 或 `LUMAPLAY_DATA_DIR` 覆盖。删除 `data/` 即重置全部设置与游戏库。

---

## 许可

MIT