# LumaPlay — 局域网浏览器串流游戏启动器

用 Rust 编写的 Windows 11 游戏启动器：在 Windows 上管理并启动游戏，把画面通过局域网串流到 **Mac / 手机 / 平板 / 其他电脑的浏览器**，无需在客户端安装任何软件；浏览器中支持 **键盘、鼠标和手柄** 输入，手机 / 平板触控设备还提供**虚拟手柄、触控板鼠标与软键盘**，并支持把游戏添加到启动器。

> 主机端：Windows 11（仅主机端需要运行 LumaPlay）  
> 客户端：Mac / Windows / Linux / iPhone / Android / iPad 上的现代浏览器（推荐 Chrome / Edge；macOS / iOS Safari 亦可）  
> 网络：同一局域网（LAN）直连，不经过云端

---

## 功能特性

- **原生 Windows 启动器（egui / eframe）**
  - 游戏库：添加 `.exe`、`.bat`、`.cmd`、`.com`、`.lnk` 快捷方式或 `.url` 网络快捷方式（按钮选择或直接拖放文件到窗口）。
  - 自动提取 exe 图标作为封面；支持导入自定义封面（居中裁切为 16:10 / 960×600）、更换封面、恢复默认封面，可在 Windows 启动器、浏览器 Host Hub 或 API 中完成。
  - 编辑游戏名称、路径、启动参数、工作目录、是否自动切换采集窗口、是否以管理员权限启动，并为单个游戏保存画质配置（帧率 / 分辨率 / 画质 / 自动码率）；一键启动 / 停止，记录游玩次数与上次游玩时间，启动时临时应用该游戏配置，退出后自动恢复全局设置。
  - 启动游戏后自动把采集目标切换到游戏窗口，退出后自动切回主显示器。
  - **客户端断开自动暂停游戏**：最后一个控制端（非观战）浏览器断开后，主动挂起正在运行的游戏进程（连同子进程，通过 `NtSuspendProcess`），避免玩家掉线期间游戏继续运行；控制端重新连接时自动恢复，手动暂停（API / 原生界面）则保持暂停，可在原生启动器英雄卡片或浏览器 Hub 游戏卡片点「继续」恢复。观战端断连不影响游戏；若控制端仍在（例如只断开一台设备）不暂停；通过「设置 → 客户端断开连接时自动暂停正在运行的游戏」可关闭（默认开启，关闭时立即恢复由断连触发的暂停）。只读观战重连不会解除手动暂停；启动器退出前会自动恢复被暂停的游戏，避免残留冻结进程。以管理员身份运行的游戏需要以管理员身份运行 LumaPlay 才能挂起（否则会在界面提示失败原因）。
  - 「串流与连接」页：二维码 + 6 位配对码、局域网地址一键复制、显示器 / 窗口采集目标切换、手柄后端状态与映射说明（含 P1–P4 独立槽位状态卡片：占用 / 空闲、活跃 / 待命、包数、虚拟手柄标记与错误提示）、实时画质统计；「配对与连接」卡片内嵌在线客户端状态与最近 5 条断开记录，并提供「查看全部状态与记录」入口。
  - 「连接记录」页（宿主机侧完整视图，独立导航项）：顶部 6 个汇总指标（在线设备、近 10 分钟断开 / 异常 / 自动重连、历史会话、累计异常）；「实时连接状态」逐台展示 IP、键鼠控制 / 只读观战、输入通道正常 / 回退主通道、输入中断与 10 分钟内重连次数、User-Agent、会话编号、连接时间与已连接时长、最近活动、已发字节 / 帧数、输入包、关键帧请求、实时遥测（RTT、FPS、码率、解码模式、队列、自动码率、重新同步状态）、输入通道连接 / 中断次数与最近中断原因、上一次断开时客户端上报的观察，并可逐台「强制断开」或「断开全部设备」；「连接历史」读取 `data/connection_history.json` 全部记录（最多 200 条），可按「全部 / 异常断开 / 自动重连 / 正常结束」筛选（带数量）、分页「加载更多」，每条展示断开原因中文标签与色条、IP、User-Agent、在线时长、精确到秒的本地断开时间、标签页标识、观战 / 重连 / 输入中断标签、输入连接与输入包、WS 关闭码、断开时遥测快照、客户端观察与服务端错误细节；支持两步确认「清空记录」。
  - 「设置」页：帧率（15–120）、串流分辨率（原始 / 720p / 1080p / 1440p / 自定义宽度）、H.264 画质 / 码率（40–95，映射为约 1.5–60 Mbps 码率目标）、自动码率（ABR）开关、H.264 硬件编码器（自动 / NVIDIA NVENC / AMD AMF / Media Foundation）、是否采集鼠标指针、启动游戏时最小化启动器、自动切换采集、客户端断开时自动暂停游戏、手柄模式、端口等。
- **浏览器串流（无需客户端）**
  - 浏览器打开 `http://<Windows 局域网 IP>:<端口>/?key=<配对码>`，或输入 6 位配对码即可连接。
  - 采用 **H.264 视频编码 + fMP4 + 浏览器 WebCodecs（MSE 自动回退）** 的低延迟串流：主机端直接驱动 Media Foundation H.264 编码器 MFT（NV12 输入、优先 High profile + CABAC、CBR 1 秒 VBV、低延迟 slice 编码、无 B 帧、2 秒 GOP），自建 fMP4 封装器把每个访问单元打成独立的 `moof` + `mdat`，通过 WebSocket 以 `LMI1`（初始化段 `ftyp` + `moov`）和 `LMF1`（单帧视频分片）二进制消息推送；Windows Graphics Capture 回调线程只做帧回读，专用高优先级编码线程完成缩放、NV12 转换与 H.264 编码并广播给所有客户端。新加入的客户端会立即收到初始化段和当前 GOP 缓存以快速出画；客户端按 `stream_id` / 序号去重，网络拥塞丢帧后自动从 GOP 缓存重新同步。浏览器优先用 `WebCodecs VideoDecoder`（`optimizeForLatency` + 硬件解码优先）直接解析单帧分片并把 `VideoFrame` 画到 canvas，跳过 MSE 缓冲管线；解码队列积压时消耗 `avcC` 重新配置解码器并向主机发送 `keyframe` 请求立即插入 IDR（实测约 20 ms）。**原生硬件编码（可选，默认自动）**：运行时动态加载 `nvEncodeAPI64.dll` 或 `amfrt64.dll`，通过 D3D11 `VideoProcessorBlt` 把 WGC 采集的 BGRA 帧直接转成池化 NV12 纹理并零拷贝送入 NVENC / AMF 原生 SDK（不经过 CPU 回读）；「自动」按采集显卡 PCI 厂商 ID 选择（NVIDIA→NVENC，AMD→AMF），不可用、初始化失败或编码失败时自动回退 Media Foundation（并标记本会话不再尝试，下一帧无缝重建 MFT 与新初始化段），也可在启动器设置或浏览器「画质」面板手动指定编码器并实时切换。旧版启动器/浏览器配置缺少该字段时默认走「自动」。浏览器不支持 WebCodecs 或配置失败时自动回退 MSE `MediaSource` + `SourceBuffer` 追直播边缘。默认配置为 1920px 宽 / H.264 画质 85 / 60 FPS（码率目标约 14 Mbps）。**色彩管理**：主机 GPU shader 与 CPU 回退统一按 **BT.709 limited range（Y 16–235）** 转换；编码输出类型与 `ICodecAPI` 显式声明 BT.709 primaries / transfer / matrix 与 16–235 range，并在封装阶段把 SPS VUI 改写为 `video_signal_type_present=1, video_full_range_flag=0, colour_description_present=1, primaries/transfer/matrix=1`，同时在 fMP4 `avc1` 内写入 `colr (nclx)` box（BT.709 / limited），避免 Safari / AVFoundation 或其他硬件解码器因缺少色彩元数据猜测 full range 而导致画面发白。
  - 支持画面缩放适配、全屏、鼠标锁定 / 桌面鼠标两种模式、画质面板实时调整（最高 120 FPS / 分辨率 / H.264 画质 / 自动码率 ABR / 硬件编码器（自动 / NVENC / AMF / MFT）/ 鼠标灵敏度）；提供「流畅 / 均衡 / 清晰 / 电竞 120」四档预设。
  - **自动码率（ABR）**：浏览器通过反馈通道上报实际 FPS、目标 FPS、实时码率、RTT 与自动码率开关；主机在解码队列堆积、FPS 饥饿或网络拥塞时按比例下调编码码率与自适应缩放（最小 50%，带冷却与防抖），链路恢复空闲后逐步回升至当前画质目标码率，可在「画质」中随时关闭改为固定码率。帧率上限支持 15–120 FPS（实际帧率仍受显示器刷新率、源窗口合成帧率与浏览器解码能力限制）。
  - **主机系统声音回传（WASAPI 进程级 Loopback 分轨 → 浏览器 WebAudio）**：主机通过 `ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK)` 枚举默认渲染端点上的音频会话，按**进程树**分别采集每个正在输出声音的程序（最多 16 路音源，400 ms 自动刷新，父子进程剪枝去重）。进程回环发生在 Windows 端点静音 / 音量处理**之前**，因此**即使电脑端静音或系统音量为 0，浏览器仍能听到声音**，且与电脑端音量互不影响。每路音源单独转为 48 kHz 立体声 16-bit PCM（`s16le`），由 10 ms 混音线程按各音源 0–200% 增益 / 独立静音求和后经 WebSocket `LMA1` 推送（每包 480 帧 / 1920 字节，约 50 包/秒，1.54 Mbps）；旧版 Windows 或进程回环不可用时自动回退到默认端点共享模式回环，多声道 5.1 / 7.1 下混为立体声。浏览器优先用 WebAudio `AudioWorklet` 自适应抖动缓冲播放（预缓冲 30 ms、目标 +20 ms 上限裁剪、抖动时目标 +10 ms 最高 90 ms、15 秒稳定后每次回落 5 ms）；**AudioWorklet 不可用时（例如 `http://192.168.x.x` 局域网非安全上下文或旧版 Safari / iOS）自动回退到 `ScriptProcessorNode` 兼容播放器**（预缓冲 40 ms、上限 140 ms）。连接/点击时提前创建并解锁 `AudioContext`（兼容移动端自动播放策略与 Safari `interrupted`），握手后直接复用。音频输出经 `GainNode` 接到扬声器，底部控制栏 **浏览器独立音量滑块（0–100%）** 只调节本设备浏览器增益，不改变 Windows 主机音量；「音频开 / 已静音」开关与音量相互独立。**「声道」面板**可查看主机音频模式、Windows 默认输出是否静音、每个进程的 PID / 采集状态 / 峰值电平，并单独调节该进程的音量（0–200%）、静音或一键重置（`/api/audio`）。主机无可用音频端点时静默降级，不影响画面与控制。**Opus 音频编码（LMA2）**：主机用纯 Rust `opus1`（libopus 1.6 移植）把每 10 ms 立体声混音块编码为 96 kbps VBR Opus 包（实测 108–192 字节/包，约 120 字节，较 1920 字节 PCM 缩小约 16 倍），仅向通过 `{"type":"audio_codec","codec":"opus"}` 协商的浏览器发送；浏览器在安全上下文（HTTPS / localhost）用 WebCodecs `AudioDecoder` 解码，在 `http://<局域网 IP>` 非安全上下文自动加载内嵌的 `opus-decoder` WASM libopus 解码器（`web/vendor/opus-decoder.min.js`，MIT）——因此 Mac / Windows / 手机浏览器经局域网 HTTP 访问也能使用 Opus；解码器不可用或出错时逐连接回退到 `LMA1` PCM，`?audio=pcm` 可强制 PCM 回归对比。**网络唤醒（Wake-on-LAN）**：Hub「主机托管」内置 WoL 面板，列出本机网卡 MAC / IPv4 / 子网广播地址，可向目标电脑发送魔术包（默认 3 包、UDP 9、支持 SecureOn 4/6 字节密码）；同时提供 `GET/POST /api/wol` 与 `LumaPlay --wol <MAC> [--wol-broadcast …] [--wol-port …] [--wol-password …]`、`--wol-list` 命令行用法。
  - HUD 显示端到端延迟（主机采集回读 + 编码 + 网络 + 浏览器解码上屏，使用 `ping/pong` 服务端时间戳做时钟对齐）、真实上屏 FPS 与实时码率；`window.__lumaMetrics().audio` 提供音频缓冲深度（`bufferMs`）、目标缓冲（`targetMs`）、欠载次数与已播放帧数等诊断数据。
  - **连接可靠性、心跳与自动重连**：主 WebSocket 每 5 秒由主机发送协议级 Ping（浏览器网络栈自动回 Pong，后台标签页也不受 JS 定时器节流影响），25 秒无任何响应判为半开连接并回收；每次发送有 10 秒硬超时，避免 Wi-Fi 停滞时写任务永久卡住；专用输入 WebSocket 同样有心跳 + 5 秒 JSON keepalive。浏览器端监测「最后一次收到主机数据」的时长，超过 7 秒即判定假死并本地重建连接（不等待操作系统 TCP 超时），输入通道 12 秒无 keepalive 也立即降级到主连接并重连。重连采用 450 ms 起步、上限 5 秒的退避，最长重试约 2 分钟（短时 Wi-Fi 漫游不再直接掉回配对页）；每次异常断开会把浏览器观察到的关闭码 / 无数据时长暂存，并在下一次连接成功时上报给主机写入该会话的历史记录。关键帧请求在 400 ms 窗口内合并，防止拥塞时每一帧都变成 IDR 加剧卡顿；认证限流不再连带拒绝同一 IP 上携带正确配对码的设备。
  - 断线自动重连；WebCodecs 不可用时自动回退 MSE；浏览器完全不支持 H.264 解码时给出明确提示。
  - **移动端浏览器（手机 / 平板）**：
    - 自动识别触控设备（`(pointer: coarse) & (hover: none)`、iPadOS 桌面模式或移动 UA + 触控点；也可用 `?touch=1` / `?touch=0` 强制开关）：配对页把连接面板置顶、触控目标 ≥44px、输入框 16px+ 防 iOS 自动缩放、适配刘海 / 安全区，横竖屏与窄屏均无横向溢出。
    - 串流页 HUD 精简为连接状态、延迟 / FPS / 码率、菜单、全屏与断开；桌面底部控制栏改为 HUD 菜单按钮展开的底部 sheet（触控模式切换、音频、画质、说明、控制开关）。设置与操作说明也以底部 sheet 呈现。
    - **虚拟 Xbox 手柄**（默认触控模式）：左 / 右摇杆、ABXY、十字键、LB / RB、LT / RT、Back / Start，Pointer Events + `setPointerCapture` 支持多指同时操作（例如左摇杆 + A 键）；输出复用标准 `gamepad` 状态与 LUI1 二进制通道，主机侧仍走 ViGEm 虚拟手柄或键鼠映射。
    - **触控板鼠标**：单指滑动相对移动、轻点左键、双指轻点右键、双指滑动滚轮；工具栏提供按住左键 / 右键、`Esc` 与软键盘按钮。
    - **手机软键盘**：点击「键盘」聚焦隐藏输入框，按前后文本 diff 把字母、数字、空格、回车、Tab、常用符号（含 Shift 组合）转成扫描码发送，支持退格；软键盘输入与硬件键盘互不冲突。
    - 触控设备不请求 Pointer Lock；iPhone Safari 不支持页面全屏时提示横屏或「添加到主屏幕」，首选横屏游玩。
    - **触控控件调校**：Host Hub 新增「触控控件调校」，可调虚拟手柄 / 触控板控件大小（80%–110%）与整层不透明度（40%–100%），通过 CSS 变量 `--touch-scale` / `--touch-opacity` 即时生效并保存到 `localStorage`（`lumaplay.touchScale.v1` / `lumaplay.touchOpacity.v1`）；缩小或半透明后按键更不容易遮挡画面，默认 100% 保持原布局。
    - **PWA / 主屏幕应用**：提供 `manifest.webmanifest`、192 / 512 图标、Apple Touch Icon 与 Service Worker（`sw.js`，导航请求忽略 `?key=`、`/api/` 永不缓存，静态外壳 stale-while-revalidate）。通过 HTTPS 或 localhost 访问时自动注册 Service Worker，可「添加到主屏幕」独立全屏启动；通过普通 `http://局域网 IP` 访问时安全降级为普通网页（浏览器限制 Service Worker / Wake Lock）。串流期间在支持 Wake Lock 的浏览器上请求保持屏幕常亮。
- **主机中心（浏览器内 Host Hub，底部「主机」按钮）**
  - **游戏库**：在浏览器中查看主机游戏列表与封面、添加游戏（输入 Windows 本地 `.exe` / 快捷方式路径与可选名称）、启动 / 停止；运行中的游戏暂停时卡片显示「已暂停」并提供「继续」按钮。每张卡片新增「配置」按钮打开游戏编辑器：可修改显示名称、启动参数、工作目录、是否自动切换窗口、是否以管理员身份启动（UAC 提权），以及单游戏 `profile`（帧率 15–120、分辨率上限含「原始分辨率」、H.264 画质 40–95、自动码率 ABR 开 / 关 / 跟随全局）；启动该游戏时临时生效，退出后恢复全局配置。编辑器内可直接「上传封面」或「恢复默认封面」：上传支持 PNG / JPEG / WebP（≤10 MB），主机端居中裁切为 16:10 的 960×600 JPEG 落盘 `data/covers/cover_{id}.jpg`，卡片封面 URL 自动附加版本戳避免浏览器缓存旧图。
  - **采集目标**：列出主机显示器和可见窗口（含进程名与分辨率），点击即可切换采集目标或切回当前窗口，无需回到 Windows 桌面。
  - **录制与即时回放**：主机后台录制器持续保留最近 30 秒 H.264 码流环形缓冲（从最近关键帧起），点击「开始录制 / 停止并保存」生成 fMP4 文件，或一键「保存最近 30 秒」生成回放；列表支持浏览器内播放与删除；`GET /api/recordings/{name}` 支持标准 HTTP Range（`bytes=a-b`、`bytes=a-`、`bytes=-n`），返回 `206 Partial Content` + `Content-Range` / `Content-Length`，非法或越界范围返回 `416` + `Content-Range: bytes */总长`，方便浏览器 `<video>` 拖动进度与分段缓冲。录制/回放文件保存在 `data/recordings/`（仅视频轨，无音频；只在有浏览器连接、采集产生帧时写入）。
  - **主机托管**：串流期间保持主机唤醒（阻止息屏/睡眠）、一键关闭主机显示器（移动鼠标或按任意键唤醒）、查看/切换当前用户的开机自启（写入 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`）。
  - **连接与安全**：查看在线浏览器（IP、User-Agent、连接时长、是否观战、实时 RTT / FPS / 码率 / 已发送帧数与字节数、近 10 分钟重连次数、独立输入通道在线 / 回退状态），单独断开某个客户端或断开全部；下方「连接记录」保留最近 50 条会话（持久化到 `data/connection_history.json`，最多 200 条），显示每条会话的在线时长、断开原因（浏览器正常关闭、主机移出、连接突然丢失、读取/写入错误、发送阻塞超时、心跳超时、握手失败等）、服务端错误细节、断开时的遥测数据，以及浏览器在下一次重连时上报的客户端侧关闭码 / 断前无数据时长 / 后台或离线状态；支持一键清空记录。原生启动器新增独立「连接记录」页，宿主机可直接查看全部连接历史（筛选 / 分页 / 两步确认清空）与逐台实时连接状态（遥测、输入通道、强制断开）；「配对与连接」卡片同步展示在线客户端预览、最近断开记录与「查看全部状态与记录」入口。一键轮换 6 位配对码并生成新链接（旧配对码立即失效，新链接自动写入当前页面地址与本地存储）。**只读观战**：在分享地址末尾加 `&spectate=1`，观战端只接收画面、声音与状态，不能发送键鼠、手柄、配置或关键帧请求。
  - **文本与剪贴板**：向主机输入任意 Unicode 文本（中文、换行、Tab 等经 `KEYEVENTF_UNICODE` / 扫描码注入，移动端也可用 Hub 文本框发送中文）；读取主机剪贴板文本或把文本写入主机剪贴板。
  - **手柄调校与震动（P1–P4 多手柄独立控制）**：浏览器端可调摇杆死区（0–0.4）、灵敏度（0.4–2.5×）、反转 Y 轴，开关手柄震动反馈并持久化到 `localStorage`；Hub 新增槽位选择器（自动 / P1–P4）与 P1–P4 实时槽位网格，显示占用者、活跃状态与包数。每个浏览器标签页的每个物理手柄（以及移动端虚拟触控手柄）会自动申请最低空闲槽位（也可指定 P1–P4），主机按客户端会话记录归属并拒绝冒用其他玩家槽位的输入包；同一浏览器插入第二只手柄会自动占用下一空闲槽位，手柄拔出或页面关闭时自动释放对应槽位，不影响其他玩家。主机通过 ViGEm 的 XInput 震动通知接收游戏发往各虚拟手柄的左右马达强度，经 WebSocket `rumble` 消息（含 `slot`）转发，浏览器仅驱动对应槽位的手柄震动（旧主机的无 `slot` 消息仍广播到所有手柄；移动端无真实手柄时用 `navigator.vibrate` 短促提示）。
- **输入注入**
  - 低延迟传输：键盘、鼠标与手柄优先走独立 WebSocket `/api/input` 的 `LUI1` 紧凑二进制批量帧，与视频/音频连接隔离；输入通道不可用时自动回退主连接 JSON。主机端整批合并为一次 `SendInput`。
  - 键盘：浏览器 `KeyboardEvent.code` 映射为 Windows PS/2 Set 1 扫描码，经 Win32 `SendInput` 注入（`KEYEVENTF_SCANCODE`），兼容 RawInput 游戏。
  - 鼠标：锁定模式发送相对位移（适合 3D / FPS），桌面模式发送绝对位置（像远程桌面一样点击 Windows 界面）；支持左中右键、滚轮、侧键；Chromium 优先使用 `pointerrawupdate` 逐样本采集并以 2 ms 周期合并发送；窗口失焦或断开时自动释放所有按键。
  - 手柄：浏览器通过 Web Gamepad API 读取标准映射手柄（Xbox / PlayStation / Switch Pro 等），动画帧 + 4 ms 高速轮询，变化即发、静止 50 ms 保活；**支持 P1–P4 多手柄本地多人**（跨多个浏览器或同一浏览器接多只手柄，自动分配槽位，状态见 `/api/status` 的 `gamepad_slots`）：
    - 主机已安装 **ViGEmBus** 驱动时：为 P1–P4 各创建一个独立原生 Xbox 360 虚拟手柄（XInput），首次收到该槽位输入时插入，游戏可直接识别为 1–4 号手柄，各自独立震动反馈。
    - 未安装驱动时：自动降级为**键鼠映射**（左摇杆 WASD、右摇杆鼠标、LT/RT 鼠标左右键、A/B/X/Y 空格/Ctrl/R/E、LB/RB Q/F、十字键方向键、Start/Back Esc/Tab、L3/R3/Guide Shift/C/Enter）；**仅 P1 映射键鼠**，P2–P4 仍接收并计数/展示槽位状态，安装 ViGEmBus 后即可四人独立游玩。
    - **震动回传**：ViGEm 虚拟 Xbox 360 手柄收到游戏震动指令后，主机把 `large_motor/small_motor` 归一化为 0–1 并经主串流 WebSocket 推送 `{type:"rumble",slot,left,right}`，浏览器按 `slot` 路由到对应手柄（45 ms 节流，或移动端短震）。输入文本也可通过 `LUI1` 标签 `0x09`（长度前缀 UTF-8）或 JSON `{type:"text",text}` 注入。
- **安全**
  - 每次启动随机生成 6 位配对码，可在界面或浏览器 Hub 中轮换；API 与 WebSocket 均需配对码（`?key=` 或 `X-Luma-Key` 请求头）。
  - 同一 IP 连续失败 12 次后限流；可一键断开所有已连接客户端，也可在 Hub 查看在线客户端并单独踢出（被踢客户端收到关闭码 `4001` 与原因 `kicked`）；只读观战客户端无法注入任何输入或修改配置。
  - 数据默认只保存在本机 `data/` 目录（录制文件位于 `data/recordings/`）；剪贴板、文本注入与开机自启仅在配对码认证后开放。

---

## 截图与界面

原生启动器包含四个页面：

| 页面 | 内容 |
| --- | --- |
| 游戏库 | 游戏 Hero 详情卡（封面、名称、路径、参数、游玩统计、启动/停止/修改/换封面/打开目录/移除）+ 全部游戏网格 |
| 串流与连接 | 左列：配对二维码、6 位配对码、主机地址与 URL 列表、在线客户端预览 / 最近断开记录、手柄与输入状态；右列：采集开关、采集目标（显示器 / 窗口列表）、串流小贴士 |
| 连接记录 | 宿主机侧连接状态与历史：汇总指标、实时在线客户端详情（遥测 / 输入通道 / 强制断开 / 断开全部）、可筛选分页的连接历史（断开原因、遥测快照、客户端上报、清空记录） |
| 设置 | 串流画质、启动与设备、网络与数据，修改后「保存并应用」 |

原生界面截图：`target/ui-shots/host-connections.png`（连接记录页，含实时客户端与历史列表）、`target/ui-shots/host-stream.png`（串流与连接页）。

浏览器端包含连接页（配对码输入 + 功能说明；移动端优先展示配对面板）与串流页（画面、HUD、底部控制条、画质面板、操作说明、主机中心 Hub 侧栏 / 移动端底部 sheet、重连遮罩）；触控设备会自动切换为移动 HUD、底部菜单 sheet、虚拟手柄或触控板与软键盘；打开任意面板时会临时隐藏触控控件，避免误触。

---

## 快速开始（使用发布版）

1. 在 Windows 11 上运行 `LumaPlay.exe`（发布版位于 `target\release\LumaPlay.exe`）。
2. 首次运行会在程序所在目录创建 `data\`（游戏库 `games.json`、设置 `settings.json`、封面 `covers\`）。
3. 若 Windows 防火墙弹出提示，勾选 **专用网络** 并允许访问；否则 Mac 浏览器无法连上主机。
4. 在启动器「游戏库」点击 **＋ 添加游戏**，选择游戏 exe 或快捷方式（也可以直接把文件拖进窗口）。
5. 在启动器「串流与连接」页面查看 6 位配对码和局域网地址（例如 `http://192.168.1.20:8765/?key=ABC123`）。
6. 在 Mac / 手机 / 平板浏览器中：
   - 用摄像头扫描二维码（手机可直接在相机 / 浏览器扫码打开）；或
   - 打开 `http://<Windows IP>:8765/`，输入 6 位配对码；或
   - 直接打开带 `?key=` 的完整地址。
7. 连接成功后即可看到 Windows 桌面画面：
   - 在 Windows 启动器的「串流与连接」页选择要串流的显示器或窗口（或调用 `POST /api/target`）。
   - 在启动器「游戏库」点击 **启动**（或调用 `POST /api/games/{id}/launch`）；LumaPlay 会自动把采集目标切到游戏窗口，退出后切回主显示器。
   - 桌面浏览器：点击画面开始控制（鼠标锁定模式），或切到「桌面鼠标」像远程桌面一样操作；按 `Esc` 释放鼠标。首次点击同时会解锁浏览器音频，底部显示「音频开」（也可点音频按钮切换静音），音频按钮旁的滑块可单独调节本机浏览器音量（不改变 Windows 主机音量）；底部「声道」面板可查看各进程音轨并分别调音量 / 静音——即使电脑端静音，浏览器仍可独立收听。
   - 手机 / 平板：点击画面即启用触控（无需锁定鼠标），默认显示**虚拟手柄**；点 HUD 右上角菜单按钮可切换为**触控板**、调整画质 / 音频或查看说明。横屏游玩体验更佳。
   - 接上手柄后按任意键，页面底部会显示「手柄 · P1 · Xbox 虚拟手柄」或「手柄 · P1 · 键鼠映射」（槽位分配完成前显示「分配槽位…」）；多只手柄会自动占用 P1–P4，也可在 Host Hub「手柄调校与震动」中选择偏好槽位。
   - 底部「主机」按钮（移动端在菜单 sheet 中）打开 Host Hub：可添加/启动游戏、切换采集目标、开始录制或保存最近 30 秒回放、保持主机唤醒 / 关闭显示器 / 开机自启、查看并踢出在线客户端 / 轮换配对码、发送中文文本 / 读写主机剪贴板、调校手柄死区与震动。

### 命令行参数

```
LumaPlay [选项]

选项:
  --headless, --no-gui     仅启动后台串流服务（无桌面窗口）
  -p, --port <端口>        指定 HTTP/WebSocket 端口（默认读取设置，首次为 8765）
  --data-dir <目录>        指定数据目录（游戏库、设置、封面；默认在程序旁的 data 目录）
  --wol <MAC>              发送网络唤醒魔术包后退出（如 AA:BB:CC:DD:EE:FF）
  --wol-broadcast <IPv4>   配合 --wol 指定广播地址（默认 255.255.255.255）
  --wol-port <端口>        配合 --wol 指定 UDP 端口（默认 9）
  --wol-password <密码>    配合 --wol 附加 4/6 字节 SecureOn 密码（十六进制）
  --wol-list               列出本机网卡的 MAC、IPv4 与子网广播地址
  -h, --help               显示此帮助
  -V, --version            显示版本
```

网络唤醒示例（从另一台设备/脚本唤醒本机，MAC 可用 `--wol-list` 查询）：

```powershell
LumaPlay.exe --wol-list
LumaPlay.exe --wol AA:BB:CC:DD:EE:FF --wol-broadcast 192.168.1.255 --wol-port 9
```

环境变量：

| 变量 | 说明 |
| --- | --- |
| `LUMAPLAY_DATA_DIR` | 等同于 `--data-dir` |
| `RUST_LOG` | 日志过滤，如 `lumaplay=debug` |
| `LUMAPLAY_DRY_RUN_INPUT=1` | 测试用：不真正注入键鼠，只统计输入事件 |

> 串流编码默认支持可选的 NVIDIA NVENC / AMD AMF 原生 SDK 零拷贝硬件编码（运行时动态加载 `nvEncodeAPI64.dll` / `amfrt64.dll`，D3D11 纹理输入），不可用或失败时自动回退 Windows 自带的 Media Foundation H.264 编码器（`H264 Encoder MFT`），无需额外安装编码器；旧的 `LUMAPLAY_TILES` 分片 JPEG 参数已不再使用。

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
- 仓库自带应用图标：`assets/icon.ico`（9 档尺寸）由 `build.rs` 调用 Windows SDK `rc.exe` 嵌入 `LumaPlay.exe` 资源；窗口/任务栏图标、侧栏品牌标识与空状态图标统一读取 `assets/icon-256.png`（母版 `assets/icon.png` 1024×1024）。
- `Cargo.toml` 的 release 配置开启了 `opt-level=3`、`lto="thin"`、`codegen-units=1`、`strip=true`、`panic="abort"`。

### 项目结构

```
src/
  main.rs      入口、命令行参数、日志、启动 HTTP 服务 / 原生 GUI
  gui.rs       egui/eframe 原生启动器（游戏库、串流与连接、连接记录、设置、模态框、拖放、toast）
  app.rs       AppState：配对码与鉴权限流、游戏库状态、串流设置、启动/停止游戏与窗口跟踪
  server.rs    Axum HTTP + WebSocket 服务（内嵌前端资源、REST API、LMI1/LMF1 视频推流、LMA1 PCM / LMA2 Opus 按连接协商音频推流、GOP 重同步、/api/input 独立低延迟输入通道、/api/wol 网络唤醒、观战/单客户端踢出、录制文件下载、PWA 静态资源）
  recorder.rs  后台录制器：30 秒 H.264 环形缓冲、fMP4 文件录制（init + moof/mdat）、即时回放保存、列表/删除与状态广播
  audio.rs     WASAPI 进程级 Loopback 分轨采集（ActivateAudioInterfaceAsync + 进程树）、10 ms 混音与每进程增益 / 静音、5.1/7.1 下混、opus1 Opus 96 kbps 编码（LMA2）、默认端点回退与 /api/audio 控制
  wol.rs       网络唤醒：MAC / SecureOn 解析、魔术包（6×0xFF + 16×MAC + 可选密码）、UDP 发送、GetAdaptersInfo 本机网卡与子网广播枚举、CLI/API 共用逻辑
  capture.rs   Windows Graphics Capture 采集、WGC 回调与编码解耦、GPU NV12 转换调度（零拷贝纹理池 / 回读）、原生 NVENC/AMF 与 MFT 编码器调度、回退、H.264 视频帧编码与 GOP 缓存
  gpu_convert.rs D3D11 全屏三角形 pixel shader 缩放 + BGRA/RGBA→NV12（BT.709 limited range）回读路径；D3D11 VideoProcessor 直接输出池化 NV12 纹理（零 CPU 回读、供 NVENC/AMF 零拷贝编码）
  hw_encode.rs 原生硬件 H.264 编码器封装：运行时加载 nvEncodeAPI64.dll（rusty_nvenc）/ amfrt64.dll（amffi），NVENC D3D11 纹理输入、AMF DX11 NV12 surface，Annex B→AVCC + BT.709 SPS 规范化与 fMP4 初始化段
  h264.rs      Media Foundation H.264 编码器封装（IMFTransform / ICodecAPI、BT.709 色彩属性、SPS VUI 改写、输入/输出 sample 复用）、NV12 CPU BT.709 转换回退、fMP4（ftyp/moov/moof/mdat + avc1 colr）封装与码率模型
  input.rs     LUI1 二进制输入协议编解码（含文本标签 0x09、多手柄槽位标签 0x0a）、P1–P4 手柄槽位归属与生命周期管理、Win32 批量 SendInput 键鼠/Unicode 注入、多虚拟 Xbox 360 手柄后端（ViGEm，每槽一个）或键鼠映射（仅 P1）、按槽位路由震动通知订阅
  keymap.rs    KeyboardEvent.code → Windows 扫描码映射
  library.rs   游戏库与设置的读写、封面导入/裁切、路径规范化、单游戏配置补丁
  winutil.rs   窗口/显示器枚举、普通与管理员（UAC）启动进程、前台窗口、图标提取、剪贴板、保持唤醒、关闭显示器、开机自启等 Win32 辅助
  models.rs    数据结构与默认设置（120 FPS、自动码率、H.264 编码器偏好、GameProfile、管理员启动）
  protocol.rs  主机 ↔ 浏览器 JSON 消息（hello/status/config/rumble/recording 等）
web/
  index.html   浏览器端页面（连接页 + 串流页 + 主机中心 Hub 面板）
  app.js       浏览器端逻辑（WS、WebCodecs 低延迟播放 + MSE 回退、AudioWorklet + ScriptProcessor 播放 PCM / Opus 自适应抖动缓冲（WebCodecs AudioDecoder + WASM libopus 双解码器）、GainNode 浏览器独立音量、端到端延迟统计、独立二进制输入通道 / pointerrawupdate / 4 ms 多手柄轮询与 P1–P4 槽位申请 / 释放 / 震动路由、移动端触控识别 / 虚拟手柄 / 触控板 / 软键盘、Hub 游戏库/目标/录制/托管/网络唤醒/观战/文本剪贴板/手柄调校与槽位状态、Wake Lock、PWA 注册）
  style.css    浏览器端样式（含连接页与串流页移动端响应式、安全区、虚拟手柄 / 触控板布局、Hub 面板与移动端底部 sheet）
  vendor/opus-decoder.min.js  opus-decoder v0.7.12（MIT，内嵌 WASM libopus），用于局域网 HTTP 非安全上下文解码 LMA2；见 vendor/opus-decoder.NOTICE.txt
  manifest.webmanifest / sw.js / icon-192.png / icon-512.png / apple-touch-icon.png  PWA 清单、Service Worker 与图标
  favicon.svg  站点图标
scripts/
  e2e-api.mjs      REST + WebSocket + 启动/自动切换窗口 + 录制回放/观战/文本剪贴板/配对轮换 + 连接历史/重连/客户端上报 + 多手柄 P1–P4 槽位分配/冲突/冒用防护/断连释放端到端测试
  e2e-stability.mjs 连接稳定性专项：半开连接心跳超时回收、15 次快速重连、历史落盘、异常后恢复（约 35 秒）
  e2e-browser.mjs  Edge/Chrome CDP 浏览器端到端测试（真实键鼠事件 + 虚拟手柄 + Hub 面板）
  e2e-mobile.mjs   Edge CDP 移动端仿真 E2E（390×844 竖屏 / 844×390 横屏触控、虚拟手柄、触控板、软键盘、底部 sheet、Hub）
```

### 架构与协议概要

- **视频**：`windows-capture` 捕获显示器或窗口 →
  - **零客户端时跳过回读/编码**：WGC 回调在 `active_clients == 0` 时不做 staging 回读、不做颜色转换，仅让 worker 更新采集状态，空闲 CPU/GPU 占用几乎为零；首个客户端连接后创建新的编码会话与 IDR 关键帧。
  - **GPU 缩放 + NV12 转换（MFT 回退路径 / 非原生编码器）**：在 WGC 回调线程用 D3D11 全屏三角形 pixel shader（`SV_VertexID`，无顶点缓冲）把 WGC 纹理 `CopyResource` 到可采样纹理后，分两个 pass 输出 `R8_UNORM` Y 平面和 `R8G8_UNORM` UV 平面（BT.709 limited range，线性采样缩放），再 `CopyResource` 到持久 staging 纹理并只回读 1080p NV12（约 3 MB，相比 4K RGBA 约 33 MB 降低一个数量级），结果直接作为 NV12 交给编码 worker（不再在 CPU 上缩放/转色）。若 GPU 转换初始化或执行失败，会记录警告并自动永久回退到 CPU 路径（同样使用 BT.709 limited range 系数）。
  - **CPU 回退路径**：从持久复用的 D3D11 staging 纹理回读 RGBA，交给独立 `luma-frame-worker` 编码线程（只保留最新待编码帧，旧缓冲回收复用），用持久 Rayon 线程池并行双线性缩放（RGBA→RGB）与并行 NV12 转换。
  - **H.264 编码（Media Foundation 回退路径）**：直接驱动 Media Foundation `H.264 Encoder MFT`（`IMFTransform` + `ICodecAPI`：优先 High profile、CABAC、CBR 1 秒 VBV 缓冲、2 秒 GOP、BPictureCount=0、`AVLowLatencyMode`；运行中可按拥塞反馈实时调整码率，这些属性必须在 `SetOutputType` 之前设置，否则编码器会回到多帧流水线并引入约 18 帧延迟），**复用输入 NV12 sample/buffer 与输出 sample/buffer**，避免每帧多次分配多 MB 缓冲；输出 AVCC 访问单元。当前选择同步 inbox 编码器（`MFT_ENUM_FLAG_SYNCMFT`），硬件 MFT（NVIDIA/AMD）为异步 MFT 且需要 D3D11 device-manager + NV12 纹理输入管线，尚未接入，代码中保留硬件候选探测/回退注释。**色彩元数据**：输出/输入媒体类型与 `CODECAPI_AVEncVideoOutputColor*` 声明 BT.709 primaries / transfer / matrix 与 limited 16–235 range；封装前对 SPS RBSP 做位级解析/重写（保持 profile、分辨率与时序 VUI 不变，只替换 `video_signal_type` 区块，必要时补齐 VUI 并重新做防竞争字节转义，改写幂等），保证 `avcC` 内 SPS 与带内 SPS 的 VUI 都明确写有 `video_signal_type_present_flag=1`、`video_full_range_flag=0`、`colour_description_present_flag=1`、`primaries=transfer=matrix=1`；同时在 `avc1` sample entry 追加 `colr (nclx)` box（1/1/1，full_range=0），兼容只读取 MP4 样本描述或只解析 SPS 的不同解码器。
  - **fMP4 与传输**：自建 fMP4 封装器生成 `ftyp` + `moov`（`avc1` + `avcC`）初始化段和逐帧 `moof` + `mdat` 分片（`tfhd` 使用 default-base-is-moof，`tfdt` v1，`trun` 的 `data_offset` 相对 `moof` 起点指向 `mdat` 负载）。主机按 `stream_id` 管理编码会话（分辨率 / 帧率 / 码率或采集目标变化时重建编码器并递增 `stream_id`），在 `CaptureShared` 中维护当前初始化段与最近 GOP 缓存（最多 240 帧），客户端入场或广播积压（`Lagged`）时补发初始化段与完整 GOP 实现快速重同步。WebSocket 二进制消息：`LMI1` 初始化消息 = 16 字节小端头（魔数 `LMI1`、`stream_id` u32、宽 u16、高 u16、FPS u16、码率 kbps u16）+ `ftyp` + `moov`；`LMF1` 帧消息 = 24 字节小端头（魔数 `LMF1`、`stream_id` u32、`seq` u32、`ts_ms` u64、`flags` u32，bit0=关键帧）+ `moof` + `mdat`。服务端监听连接启用 `TCP_NODELAY`，按客户端 `stream_id` / `seq` 去重。
  - **浏览器端（低延迟双路径）**：优先启用 **WebCodecs**：从初始化段取出 `avcC` 记录，`new VideoDecoder({ optimizeForLatency: true, hardwareAcceleration: 'prefer-hardware' })` 配置 `avc1.PPCCLL`；每个 `LMF1` 分片在浏览器内解析 `moof/traf/tfdt/trun` 得到 AVCC 样本与解码时间，用 `EncodedVideoChunk` 直接送解码器，输出 `VideoFrame` 立即 `drawImage` 到 2D canvas（`alpha:false, desynchronized:true`，隐藏 `<video>`），完全绕开 MSE 的追加缓冲与播放器管线。解码队列达到阈值时关闭并重建解码器、发送 `{type:"keyframe"}` 请求主机立刻产生 IDR，丢弃旧参考帧并在关键帧到达后无花屏恢复。若 WebCodecs 不可用、`avcC` 缺失或首次配置失败则自动回退 MSE（也可用 `?mse=1` 强制 MSE 对比测试）：用 `MediaSource` + `SourceBuffer` 追加初始化段和逐帧分片，持续追到直播边缘并回收旧缓冲。HUD 的“延迟”用 `LMF1` 的 `ts_ms`、浏览器上屏时间与 `pong.server_time` 估算的主机-浏览器时钟偏移计算端到端延迟（含采集回读与编码耗时），FPS 在 WebCodecs 下统计实际绘制帧数、MSE 下使用 `requestVideoFrameCallback`。
  - **主机按需关键帧**：WebSocket 文本消息 `{type:"keyframe"}` 触发 `CaptureShared::request_keyframe()`，编码 worker 在下一帧调用 `ICodecAPI::CODECAPI_AVEncVideoForceKeyFrame` 立即输出 IDR（实测请求到收到 IDR 约 22 ms），供浏览器解码器重建、窗口切回或网络抖动后快速恢复，无需等待完整 GOP 周期（2 秒）。
  - **原生硬件编码（可选，默认 `auto`）**：不手写 SDK FFI，复用 `rusty_nvenc 0.8`（纯 Rust、运行时 `LoadLibrary` `nvEncodeAPI64.dll`，`Encoder::with_d3d11` + 直接 `send_texture`）与 `amffi 0.1`（运行时加载 `amfrt64.dll`，`AMFContext1::init_dx11` + `AMF_VIDEO_ENCODER_VCE_AVC` + AMF 自有 DX11 NV12 surface）。`gpu_convert.rs` 的 `GpuNv12Converter` 在 `new` 时用 `rusty_nvenc::D3d11Device::from_raw` 启用 D3D11 多线程保护并读取采集适配器 PCI VendorId；默认 `auto` 依据 VendorId 选择 NVENC（NVIDIA 0x10DE）或 AMF（AMD 0x1002）。零拷贝路径：WGC BGRA 纹理 → `CopyResource` 到自有纹理 → `ID3D11VideoProcessor`（输入 BGRA / 输出 NV12，BT.709 limited）`VideoProcessorBlt` 写入池化 NV12 纹理（`D3D11_USAGE_DEFAULT`、`RENDER_TARGET|SHADER_RESOURCE`，空闲池 ≤ 8，`GpuNv12Frame` 析构自动归还）→ 回调线程只转交带纹理的 `PendingFrame`，编码线程直接交给 NVENC/AMF，全程无 CPU 回读；AMF 因要求共享表面，由 `CopyResource` 拷入 AMF 自有 DX11 surface（仍无回读）。NVENC 配置 `P3 + UltraLowLatency + H264High + CBR + 无 B 帧 + zero_reorder_delay/output_delay=0 + 2 秒 GOP`；AMF 配置 `UltraLowLatency + High + CBR + B_PIC_PATTERN=0 + LowLatencyInternal + 2 秒 IDR 周期`。两个 SDK 输出的 Annex B 经 `BitstreamNormalizer` 拆 NAL：SPS 走 `h264::ensure_bt709_vui_sps` 规范化后缓存，每个 IDR 前置 SPS+PPS，非关键帧剥离参数集，忽略 AUD，无参数集前不发包；初始化段与 `colr (nclx)` 复用 `h264::build_init_segment`。回退：原生初始化/编码失败时 worker 记录警告、置 `native_unavailable` 并跳过当帧，回调下一帧自动改走 GPU 缩放回读 + MFT，worker 重建 MFT 编码器并发布新的 `stream_id` 初始化段；设置/浏览器切回 `mft` 也即时生效。`/api/status` 的 `capture` 新增 `encoder_backend`（`nvenc`/`amf`/`mft`）、`encoder_preference`、`zero_copy`，`convert` 新增取值 `gpu-zero-copy`（其余为 `gpu` 回读 / `cpu`）。
  - **实测（NVENC 零拷贝冒烟测试，`cargo test --offline nvenc_zero_copy_smoke -- --ignored --nocapture`，RTX 3060 Laptop）**：`adapter vendor=0x10DE`、`supports_native=true`；合成 1280×720 BGRA 纹理经 `VideoProcessorBlt` 输出池化 NV12 纹理直接送入 NVENC，连续 90 帧全部出包（90 包、548,607 B、首帧 IDR、`codec=avc1.640020`、初始化段 682 B 且含 `colr` / `nclx`），同一转换器缩放到 960×540 正常，AMF 在该 NVIDIA 适配器上返回 `AMFQueryVersion 失败: Fail`（按设计走回退，不崩溃）。
  - **实测（Release，RTX 3060 Laptop / Ryzen 9 5900HX，3840×2160 → 1920×1080@60，默认画质 85/14.25 Mbps，动态画面）**：输出约 59.9 FPS、约 5.4 Mbps（简单动画）到更高（复杂游戏随画面变化逼近码率上限）；主机 `readback_ms`（GPU 缩放+Nv12 回读）约 2 ms、`encode_ms` 约 5 ms，相比优化前的 `readback_ms≈17 ms`、`encode_ms≈12 ms` 下降约 65%；`/api/status` 的 `capture` 新增 `encoder`（MFT 名称）与 `convert`（`gpu`/`cpu`）。**WebCodecs 对比 MSE（同机 localhost + Edge 132 headless `--use-angle=d3d11`，7 秒动态动画，时钟同源）**：WebCodecs 路径“主机发布→浏览器上屏”中位约 0.7 ms，端到端（含回读 + 编码）中位约 7.9 ms、稳态 57–60 FPS；MSE 回退路径上屏中位约 107 ms、端到端中位约 113 ms，**浏览器端延迟降低约一个数量级**；按需 `keyframe` 请求到收到 IDR 实测约 22 ms；动态画面 HUD 实测 `encode_ms≈5 ms`、`readback_ms≈1.8 ms`。WGC 回调线程与编码线程设置为高优先级（`THREAD_PRIORITY_HIGHEST`）；实际帧率与带宽随画面动态程度、源窗口合成帧率、网络与浏览器解码能力变化。
- **音频**：
  - **主机采集（进程级 WASAPI 回环分轨）**：`src/audio.rs` 在启动后通过 `ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK)` + `IActivateAudioInterfaceCompletionHandler` 激活进程回环，参数用 `CoTaskMemAlloc` 分配到 COM 堆（系统会接管释放）；每 400 ms 通过 `IAudioSessionManager2` 枚举默认渲染端点上的音频会话，用 Toolhelp32 进程快照剪枝出最小根进程集合（父子进程只采根，避免重复），每路音源一个线程以 `INCLUDE_TARGET_PROCESS_TREE` 共享模式采集，固定 PCM 48 kHz / 2ch / 16-bit，事件驱动读取并丢弃全零 / `SILENT` 包。源 4 秒无新包自动重建；启动 20 秒内连续 3 次激活失败且无任何源成功时整体回退到旧的默认端点共享回环实现（5.1 / 7.1 下混逻辑保留）。**关键修复**：旧实现捕获的是默认端点静音 / 音量处理后的混音，主机 `mute=1` 或音量 0 时浏览器只能收到全零 PCM；进程回环在端点处理之前采集，因此主机静音时仍输出非静音 PCM，并天然支持按进程分轨。10 ms 混音线程按各 stem 的 `gain`（0–2.0）/ `muted` 求和并 clamp 为 `i16`，输出每包 480 帧（1920 字节）；仅在有音源时持续广播（包括静音帧以保持播放连续性）。同时通过 `IAudioEndpointVolume` 只读展示默认端点的 `muted/volume`。控制按 exe 名小写缓存，进程重启后仍保留；单路峰值 `peak` 与 `packets/bytes` 供 UI 电平显示。
  - **音频协议**：连接建立后服务端立即发送 `{"type":"audio_config","sample_rate":48000,"channels":2,"format":"s16le","codec":"pcm","opus_available":true,"opus_frame_ms":10,"opus_bitrate_kbps":96}`（旧字段保持兼容），随后默认每个音频包是一条二进制消息：4 字节魔数 `LMA1`（小端 `0x31414d4c`）+ 交错的立体声 `i16le` PCM（每包 480 帧 / 960 采样 / 1920 字节，约 50 包/秒）。客户端发送 `{"type":"audio_codec","codec":"opus"}` 后，服务端为该连接切换为 `LMA2`（小端 `0x32414d4c`）+ 单个 10 ms 立体声 Opus 包（无容器头，每帧独立可解码），并立即回发 `audio_config`（`codec:"opus"`, `format:"opus"`）；切回 `pcm` 后恢复 `LMA1`。协议切换按连接生效，同一主机可同时向 Opus 与 PCM 客户端推送；进程回环不可用或编码器初始化失败时服务端自动强制 `pcm` 并在 `audio_config` 中给出 `opus_available:false`。`hello` / `status` / `stats` JSON 也带 `audio: {available, mode, process_loopback, host_endpoint:{muted,volume}, opus_available, opus:{...}, sources:[{pid,name,gain,muted,alive,packets,bytes,peak,age_ms}], ...}` 便于诊断；`mode` 为 `starting` / `process` / `endpoint`。
  - **浏览器播放（AudioWorklet 自适应抖动缓冲 + ScriptProcessor 回退）**：`web/app.js` 在点击连接 / 串流画面任意位置按下指针或按键时同步调用 `prewarmAudio()`，创建 48 kHz `AudioContext({latencyHint:"interactive"})` 并播放 1 帧静音 buffer + `resume()` 解锁（适配 iOS Safari / Chrome 自动播放策略与 Safari `interrupted` 状态）；收到 `audio_config` 后若预热上下文采样率匹配则直接复用，否则创建同采样率的新 `AudioContext` 并在下一次用户手势时恢复，再建立一个 `GainNode`（本地音量）连接 `destination`。安全上下文（HTTPS / `localhost`）优先把内联 `AudioWorkletProcessor` 通过 Blob URL 加载为 `luma-pcm-player` 节点；**通过 `http://<局域网 IP>` 访问时 `AudioWorkletNode` 不存在（非安全上下文限制），或者 `addModule` 失败 / 旧浏览器不支持时，自动回退到 `ScriptProcessorNode(1024, 1, 2)` + `ConstantSourceNode` 静音驱动**，在 JS 侧复用同一套自适应抖动缓冲逻辑（默认预缓冲 40 ms、裁剪上限 140 ms）。每条 `LMA1` 包转成 `Float32Array` 后送入当前播放器。Worklet 先等缓冲达到 `targetMs`（默认 30 ms）才开始出声，播放中若积压超过「目标 + 20 ms」则丢弃最旧分块；中途饥饿时暂停并等待重新预缓冲，若下一个包在 120 ms 内到达判定为网络抖动，将目标缓冲 +10 ms（上限 90 ms），连续 15 秒稳定后每次 -5 ms 回落到 25 ms 下限；长时间静音后恢复不算欠载、不抬高延迟。**浏览器端独立音量**：底部「音频」按钮旁的 0–100% 滑块只改变本地 `GainNode.gain`（静音时增益平滑归 0，取消静音恢复原值），音量与静音状态持久化到 `localStorage`（`lumaplay.audioVolume.v1` / `lumaplay.audioMuted.v1`），完全不影响 Windows 主机系统音量；移动端菜单 sheet 中同样显示该滑块。**「声道」面板**：底部 `声道` 按钮打开进程分轨面板，每秒刷新 `/api/audio`，显示主机采集模式、Windows 默认输出是否静音 / 音量、各进程 `PID / 采集中 / 重连中 / 峰值电平`，每行提供静音切换与 0–200% 音量滑杆（160 ms 防抖 `POST /api/audio`）、底部提供刷新与一键重置；切回其他面板或断开连接时自动停止轮询。主机无音频端点或浏览器缺少 WebAudio 时静默降级，不影响画面与控制。
  - **浏览器端 Opus 解码（WebCodecs / WASM 双路径 + PCM 回退）**：收到 `audio_config` 且 `opus_available:true` 时，浏览器在完成 AudioContext / 播放节点初始化后自动请求 `audio_codec: opus`（`?audio=pcm` 强制 PCM；`?audio=opus` 优先 Opus）。安全上下文（HTTPS / `localhost`）优先使用 WebCodecs `AudioDecoder`：`configure({codec:"opus", sampleRate, numberOfChannels, description: 19 字节 OpusHead})`，每个 `LMA2` 包装成 `EncodedAudioChunk({type:"key", timestamp 每包 +10000 µs, duration:10000})`，`AudioData.copyTo(..., {format:"f32-planar"})` 取出左右声道后交织成 Float32 送入现有 `AudioWorklet` / `ScriptProcessor` 自适应抖动缓冲——复用原有的缓冲、欠载、独立音量与静音逻辑。**非安全上下文**（`http://192.168.x.x` 等，无 `AudioDecoder`）自动懒加载 `/assets/opus-decoder.min.js`（内嵌 WASM libopus，约 88 KB，仅首次需要时下载并由 Service Worker 缓存），`decodeFrame(packet)` 返回 `channelData` Float32Array 直接交织播放；`window.__lumaMetrics().audio` 增加 `codec / opusAvailable / opusRequested / opusChunks / opusBytes / opusDecodedFrames / opusErrors / opusFallback / opusDecoderQueue / opusDecoderKind ("webcodecs"|"wasm")`。解码器初始化失败、`error` 回调、或收到 `codec:"pcm"` 时立即销毁解码器并通过 `audio_codec: pcm` 切回 `LMA1`，不会出现无声；`handleAudioFrame` 在 Opus 模式下忽略切换前在途的 PCM 包。带宽：Opus 96 kbps VBR 实测 10 ms 包约 108–192 字节（均值约 110–146 字节，约 0.9–1.2 Mbps 含切换余量），相比 PCM 1.54 Mbps 约省 25–40% 或更多（静音/简单音源更省）。
  - **实测（默认输出端点 `mute=1` / 音量 0.0 场景）**：主机 `/api/audio` 报告 `mode=process, process_loopback=true, host_endpoint={muted:true,volume:0}`；独立进程播放 440 Hz 后自动出现 `sources:[{name:"audio_probe.exe",alive:true,packets:69,bytes:132480,peak:0.481}]`；观战 WebSocket 4 秒内收到 399 个 `LMA1` 包（每包 480 帧，约 50 包/0.5s），`nonZero≈98%`、`maxRms≈0.246`、`maxPeak≈0.487`——证明主机静音时仍有非静音 PCM 送达浏览器。headed Edge 132（不开启自动播放豁免、不注入假音频）打开真实主机页面：点击前 `contextState=suspended`、`packets=0`，真实鼠标点击后转为 `running`，收包 1100 个 / 528000 帧，`GainNode` 前分析节点测得 `rms≈0.23–0.24 / max≈0.48`（期间主机默认输出始终静音）；打开「声道」面板成功显示主机模式、主机静音提示与 `已采集` 进程行（名称 / PID / 静音 / 100%）。说明：headless Edge 的音频图分析恒为 0，不能用它验证真实出声；e2e-browser 里的音频检查只验证初始化与帧数增长。
  - **实测（Opus 96 kbps）**：主机侧独立 WS 探针在播放 440 Hz 音调时：初始 `audio_config` 含 `opus_available:true, frame_ms:10, kbps:96`，发送 `audio_codec:opus` 后 0.01 s 内收到 `codec:"opus"` 配置，1.8 s 收到 180 个 `LMA2` 包（共 21,685 字节，均值 120.5 字节，包长 108–192 字节，TOC config 30 = CELT FB 10 ms stereo）；切回 `pcm` 立即恢复 `LMA1`（0.5 s 收到 504 包）。真实 headed Edge 132 播放同一音源：`localhost`（安全上下文）`opusDecoderKind=webcodecs`、`opusChunks=34`、`decodedFrames=16320`、`errors=0`、`pcmPackets=0`、`AudioContext=running`、输出前分析节点 `tapRms=0.3758 / tapPeak=0.6085`；局域网 `http://192.168.1.115`（非安全上下文）`opusDecoderKind=wasm`、`opusChunks=83`、`decodedFrames=30720`、`errors=0`、`pcmPackets=0`、`tapRms=0.383 / tapPeak=0.5891`——两条路径均确认有真实音频输出且无 PCM 回退；同次验证 Hub「网络唤醒」面板：1 个本机网卡行、点击填入 `192.168.1.255`、发送 3×106 字节 SecureOn 魔术包成功并刷新上次唤醒记录。
- **输入低延迟管线（键盘 / 鼠标 / 手柄）**：
  - **独立输入通道**：浏览器在主串流 WebSocket 之外再建立一条专用 WebSocket `/api/input?key=<配对码>&client=<会话编号>&tab=<标签页编号>`（同样走配对码鉴权、`TCP_NODELAY`、单帧上限 64 KB）。键盘、鼠标、手柄二进制包不再与 H.264 视频帧、WASAPI 音频共用同一条连接，不会排在视频发送缓冲之后；即使视频端拥塞，输入读取也不会被阻塞。服务端每 5 秒在该连接发送协议 Ping + `{"type":"input_keepalive"}` JSON（局域网路由器/Wi-Fi 省电不会因空闲踢掉控制通道，浏览器也能据此发现半开输入连接并在 12 秒内降级到主连接后重连）。输入通道异常断开时服务端释放所有按住的键鼠并计入 `input_drops`；**旧输入连接在半开状态下延迟关闭时（编号不是当前活动连接）不会误释放新连接按住的按键**。浏览器自动降级为主 WebSocket 上的 JSON 输入并按 150 ms → 2 s 退避重连。
  - **LUI1 紧凑二进制协议**：每次 WebSocket 二进制消息 = 4 字节魔数 `LUI1` + 一条或多条记录：键盘 `tag 0x01 + flags + len + KeyboardEvent.code`（约 11 字节，替代约 70 字节 JSON）、相对鼠标 `0x02 + dx f32 + dy f32`（13 字节）、绝对鼠标 `0x03 + x u16 + y u16`（9 字节）、鼠标按键 `0x04 + button + action`（7 字节）、滚轮 `0x05 + dx i16 + dy i16`（9 字节）、旧单人手柄 `0x06 + flags + 4×i16 摇杆 + 2×u16 扳机 + 17×u8 按键`（35 字节，隐含 P1，保留兼容）、`0x07 focus`、`0x08 release_all`、`0x09 text`、多手柄槽位记录 `0x0a + slot(1..=4) + flags + 同上 29 字节连接负载`（32 字节，断开仅 3 字节 `[0x0a, slot, 0]`）。同一 JS 任务内产生的多条记录（例如 keydown + mousedown）在微任务中合并成一条 WebSocket 帧，不额外增加定时延迟；主机解码后以一次 `SendInput` 原子注入整批键鼠事件（E2E 验证 7 个键鼠事件仅 1 次 `SendInput`），手柄事件按槽位分发到各自虚拟手柄。主 WebSocket 也接受 `LUI1`；旧 JSON 输入路径保持兼容。
  - **浏览器采集优化**：Chromium 优先监听 `pointerrawupdate` 获取逐样本鼠标位移（`mousemove` 作为 Safari/合成事件回退并做 80 ms 去重）；鼠标移动合并周期由 4 ms 缩短到 2 ms；手柄在动画帧之外增加 4 ms 高速轮询定时器，状态变化立即发送、静止时每 50 ms 保活一次，避免等待下一渲染帧；手柄摇杆/扳机/按键分别按 i16/u16/u8 量化，精度约 0.003%/0.4%。
  - **移动端触控输入**：触控设备不依赖 Pointer Lock，虚拟手柄直接写入同一份 `gamepad` 状态并走 LUI1 二进制通道（虚拟手柄活跃时物理手柄轮询让位，松手发送中性快照保活）；触控板相对位移与滚轮合并进鼠标发送周期，轻点 / 双指轻点的鼠标按下与抬起在同一微任务合并为单条 LUI1 帧；软键盘按字符映射生成 `Shift` + 扫描码并在同一任务合并发送。`window.__lumaMetrics().touch` 暴露 `ui / mode / dockOpen / virtualPadPackets / trackpadMoves / trackpadClicks / softKeys` 等诊断字段。
  - **主机注入优化**：同一输入批次只查询一次目标窗口几何信息；连续键盘/鼠标事件累积到 `Vec<INPUT>` 后一次 `SendInput` 提交（游戏手柄键鼠映射的按键释放/按下/扳机/右摇杆也合并为一次）；窗口前台切换重试做 250 ms 节流（`AttachThreadInput` 不会在 60–250 Hz 输入流中反复触发）。`GET /api/status` 的 `input_metrics` 新增 `input_packets`、`binary_packets`、`input_events`、`sendinput_batches`，浏览器 `__lumaMetrics().input` 新增 `transport`（`binary`/`json`）、`binaryPackets`、`binaryRecords`、`jsonPackets`、`gamepadPackets`、`rawPointerEvents`。
- **控制消息（WebSocket 文本 JSON）**：`hello` / `status` / `capture_state` / `config` / `audio_config` / `stats` / `pong`（含 `server_time` 用于客户端时钟对齐）/ `rumble`（`slot` + `left` / `right` 0–1 按槽位回传震动）/ `gamepad_slot` / `gamepad_released` / `recording`（录制状态实时推送）/ `notice` / `error`；客户端发送 `input`（`keyboard` / `mouse` / `gamepad(slot)` / `focus`）、`gamepad_claim`（`{pad, slot|null, label}` 申请或切换槽位）、`gamepad_release`（释放槽位）、`text`（Unicode 文本）、`ping`、`config`、`keyframe`（按需 IDR）、`release_all`、`audio_codec`（`{"codec":"opus"|"pcm"}`，按连接切换主机音频编码；观战连接同样可用）等。输入优先走 `/api/input` 的 `LUI1` 二进制帧（文本标签 `0x09` + u16 长度 + UTF-8，多手柄槽位记录 `0x0a`），JSON 仅作为回退。WebSocket `/api/ws?key=...&spectate=1` 为只读观战模式，服务端忽略其输入、配置与关键帧请求。
- **REST API**（除静态资源与 `/api/connect` 外均需 `?key=<配对码>` 或 `X-Luma-Key` 请求头；除 `/api/connect` 外成功响应均带 `"ok": true`）：
  - `GET /api/connect`、`GET /api/status`（含 `running`、`gamepad_slots: [{slot,name,occupied,client_id,pad_index,label,claimed_at_ms,attached,active,packets,last_packet_age_ms,error}]`、`gamepad.max_slots=4` 与 `pause: {paused, reason, since_ms, game_id, pids, error}`，`reason` 为 `client_disconnect` 或 `manual`）
  - `GET/POST /api/games`、`PATCH/DELETE /api/games/{id}`、`POST /api/games/{id}/launch`、`POST /api/games/{id}/stop`、`POST /api/games/{id}/pause`（手动暂停并挂起游戏进程）、`POST /api/games/{id}/resume`（恢复被暂停的游戏；无运行中游戏时 `pause` 返回 400）、`GET /api/games/{id}/cover`（返回已保存的封面图）、`POST /api/games/{id}/cover`（请求体为原始图片二进制，≤10 MB，裁切保存为 960×600 JPEG）、`DELETE /api/games/{id}/cover`（恢复默认封面并删除自定义封面文件）；`PATCH` 支持 `name` / `args` / `cwd` / `auto_capture` / `run_as_admin` / `profile`（`fps` / `max_width` / `quality` / `auto_bitrate`，均可为 `null` 表示跟随全局）
  - `POST /api/target`、`GET /api/targets`（当前目标 + 显示器与可见窗口列表）、`POST /api/config`（含 `fps` 最高 120、`auto_bitrate` 与 `encoder`: `auto` / `nvenc` / `amf` / `mft`，切换后立即重建编码器并发布新初始化段）、`POST /api/capture`
  - `GET /api/clients` 返回 `{ok, clients, history, summary}`：`clients` 为在线客户端（`id/session_id/ip/user_agent/connected_at_ms/duration_ms/spectate/reconnect_count/last_activity_ms/idle_ms/input_connected/input_connects/input_drops/input_last_drop/frames_sent/bytes_sent/input_packets/metrics{...}`）；`history` 为最近 50 条已结束会话（`end_reason/end_detail/ws_close_code/duration_ms/frames_sent/bytes_sent/input_* /metrics/client_report/...`，按时间倒序）；`summary` 为 `{online, history_total, recent_window_ms, recent_disconnects, recent_reconnects, recent_abnormal, abnormal_total}`（近 10 分钟窗口）。`POST /api/clients/history/clear` 清空历史；`POST /api/clients/{id}/disconnect`（单独踢出，未知 / 已断开返回 404）、`POST /api/clients/disconnect`（断开全部）、`POST /api/pairing/rotate`（轮换配对码，返回新 `key` / `url` / `urls`，旧码立即失效）
  - `GET /api/host/startup`、`POST /api/host/startup`（`{enabled}` 切换开机自启）、`POST /api/host/monitor-off`（关闭显示器）
  - `GET /api/audio` 返回进程音频分轨状态 `{ok, available, mode, process_loopback, sample_rate, channels, format, packets, bytes, host_endpoint:{muted,volume}, opus_available, opus:{available,bitrate_kbps:96,frame_ms:10,packets,bytes}, sources:[{pid,name,gain,muted,alive,packets,bytes,peak,age_ms}]}`；`POST /api/audio` 调整单个进程分轨：`{"pid":N,"gain":0.5,"muted":true}`（或 `{"name":"game.exe",...}`，`gain` 范围 0–2.0）或 `{"reset":true}` 一键重置全部；参数缺失或进程不存在返回 400
  - `GET /api/wol` 返回 `{ok, default_port:9, default_broadcast:"255.255.255.255", default_repeat:3, adapters:[{name,description,mac,ipv4[],broadcast[],gateway[]}], last, hint}`（`GetAdaptersInfo` 枚举本机 IPv4 网卡与由 IP + 掩码计算的子网广播地址）；`POST /api/wol` 发送魔术包：`{"mac":"AA:BB:CC:DD:EE:FF","broadcast":"192.168.1.255","port":9,"password":"A1B2C3D4（可选 4/6 字节 SecureOn）","repeat":3（1–10）}`，成功返回 `{ok, mac, broadcast, port, packet_bytes, packets_sent, secure_on, last}`，非法 MAC / 广播地址 / 密码 / 端口 / 重复次数返回 400
  - `GET /api/recording`（录制/环形缓冲状态 + 文件列表）、`POST /api/recording/start`、`POST /api/recording/stop`、`POST /api/recording/replay`（保存最近 30 秒）、`GET /api/recordings`、`GET /api/recordings/{name}`（`video/mp4`，文件名白名单校验，支持 `Range` 返回 206 / 416）、`DELETE /api/recordings/{name}`
  - `GET /api/clipboard`、`POST /api/clipboard`（`{text}`）、`POST /api/text`（`{text}`，Unicode 文本注入）
- **采集目标**：在 GUI 或 API 中切换显示器 / 窗口；启动游戏后后台线程跟踪新窗口并自动切换采集，游戏退出后切回主显示器。
- **输入注入**：键盘使用扫描码；鼠标支持绝对（桌面）/相对（锁定）移动；所有键鼠输入按批次合并为单次 `SendInput`；手柄在主机端通过 `vigem-client` 驱动虚拟 Xbox 360 手柄，或转换为键盘鼠标事件。

---

## 测试

```powershell
# 单元测试（Media Foundation H.264 编码与 fMP4 封装、NV12 转换、视频帧编码链路、WASAPI PCM 格式转换 / 进程分轨混音 / 增益静音控制 / 进程树剪枝、Opus 10 ms 编码与配置 JSON、网络唤醒 MAC / 魔术包 / 广播端口 / UDP 发包 / 网卡枚举、图标提取、采集缩放、键码映射、封面裁切等，当前 54 项）
cargo test

# REST + WS + 启动游戏 / 自动切换窗口 / 断开自动暂停游戏 E2E（需要先启动一个 headless 主机）
$env:LUMAPLAY_DRY_RUN_INPUT = "1"
.\target\debug\LumaPlay.exe --headless --port 18765 --data-dir .\target\e2e-data
# 从控制台输出获取配对码，另开终端：
node scripts/e2e-api.mjs --url http://127.0.0.1:18765 --key <配对码> --data-dir target\e2e-data --fixture-dir target\e2e-fixtures

# 连接稳定性专项（约 35 秒：半开连接 25 秒心跳超时回收、15 次快速重连、历史落盘、异常后恢复）
node scripts/e2e-stability.mjs --url http://127.0.0.1:18765 --key <配对码> --data-dir target\e2e-data

# 浏览器 E2E（自动启动本机 Edge headless，通过 CDP 注入真实键鼠事件与虚拟手柄；默认验证 WebCodecs 路径、AudioWorklet 音频初始化、浏览器独立音量滑块 / GainNode / 静音开关、独立二进制输入通道、主机中心 Hub 面板 / 实时客户端状态 / 连接记录与手柄调校、进程音频「声道」面板；当前 33 项）
node scripts/e2e-browser.mjs --url "http://127.0.0.1:18765/?key=<配对码>" --shot target\web-stream.png --panel-shot target\web-panel.png --hub-shot target\web-hub.png
# 模拟局域网 HTTP（非安全上下文）：隐藏 AudioWorkletNode，验证 ScriptProcessor 回退仍能初始化和播放 PCM
node scripts/e2e-browser.mjs --audio-fallback --debug-port 9334 --url "http://127.0.0.1:18765/?key=<配对码>" --shot target\web-stream-fallback.png
# 强制 MSE 回退路径回归（在 URL 后附加 &mse=1）
node scripts/e2e-browser.mjs --url "http://127.0.0.1:18765/?key=<配对码>&mse=1" --shot target\web-stream-mse.png --panel-shot target\web-panel-mse.png

# 移动端浏览器 E2E（Edge CDP 移动仿真：390×844 竖屏 + 844×390 横屏触控；含 Hub 底部 sheet；当前 41 项）
node scripts/e2e-mobile.mjs --url "http://127.0.0.1:18765/?key=<配对码>" --shot target\mobile-gamepad.png --connect-shot target\mobile-connect.png --dock-shot target\mobile-dock.png --trackpad-shot target\mobile-trackpad.png --panel-shot target\mobile-panel.png --portrait-shot target\mobile-portrait.png --hub-shot target\mobile-hub.png
```

- 当前测试基线：`cargo test` **54 项**单元测试全部通过（另含 1 项 `#[ignore]` 真机 NVENC 零拷贝冒烟测试 `gpu_convert::tests::nvenc_zero_copy_smoke`，在 RTX 3060 Laptop 上实测通过：1280×720 BGRA→VideoProcessor→NV12 纹理→NVENC 连续 90 帧全部出包、首帧 IDR、`avc1.640020`、初始化段 682 B 含 `colr/nclx`、缩放 960×540 正常；AMF 在 NVIDIA 适配器上返回 `AMFQueryVersion 失败: Fail` 而不崩溃）（LUI1 二进制编解码与文本标签、多手柄槽位 0x0a 解码与非法槽位拒绝、槽位自动分配 / 切换 / 释放 / 满员 / 防冒用 / 断连只释放本客户端、单批 `SendInput`、手柄键鼠映射批处理与畸形包安全测试、H.264 SPS VUI 改写与 `colr` 封装、5.1 / 7.1 下混与声道映射、音频分轨混音（增益 / 静音 / clamp）、进程树剪枝保留根音频进程、分轨控制更新、**Opus 编码器 10 ms 立体声输出紧凑可解码包、Opus 配置切换 JSON 保留 PCM 字段、网络唤醒 MAC / SecureOn / 魔术包布局 / 广播与端口默认值 / UDP loopback 收发 / 网卡枚举**、**H.264 原生硬件编码接口测试（NVENC 参考帧 / BT.709 VUI 规范化 / Annex B→AVCC 归一化 / 自动与强制编码器选择 / 配置补丁解析 / 旧设置默认 auto）**、游戏配置 / `auto_bitrate` 与管理员启动字段补丁、`Settings` 旧文件 `pause_on_disconnect` 默认补全与往返、进程树枚举与子进程挂起/恢复、封面上传解码裁切 960×600 与非法图片拒绝、HTTP Range 解析 206/416 边界、图标提取、原生连接记录页的本地时间 / 异常分类 / 筛选 / 遥测 / 暂停原因与客户端报告摘要等）；`scripts/e2e-api.mjs`（含 120 FPS / ABR 配置、采集目标列表、单游戏 profile / 封面上传与恢复默认、录制 / 回放 fMP4 落盘与下载、Range 206 分段 / 后缀 / 416 拒绝、文本注入、剪贴板往返、观战隔离、单客户端踢出与历史原因、`hello.client_id`、在线遥测与独立输入通道、旧输入连接延迟关闭不误释放、6 秒心跳保活、同标签页重连计数、客户端断开上报关联历史、裸 TCP 异常断开分类、10 次快速重连不泄漏、清空历史、限流下正确配对码仍可连接、**音频分轨 API：鉴权、状态字段、非法请求 400、未知 PID 400、reset、音源字段、单进程增益 50% + 静音往返与 reset 恢复**、**Opus 音频协商：audio_config opus 字段、audio_codec:opus 切换与格式确认、LMA2 包体积与 LMA1 停止、切回 PCM**、**网络唤醒 API：鉴权 401、默认值与网卡结构、非法 MAC / 广播 / SecureOn / repeat 400、UDP 接收魔术包与 last 记录**、配对码轮换、PWA 资源、多手柄 P1–P4、最后控制端断开自动暂停 / 重连恢复 / 手动暂停等）；`scripts/e2e-browser.mjs` **33 项**（桌面串流、AudioWorklet 与 `--audio-fallback` 两种音频路径、浏览器音量和静音开关、二进制输入通道、Hub 面板加载与手柄调校持久化、Hub 实时输入通道 / 遥测 / 连接记录区、Hub 游戏编辑器保存单游戏 profile、通过文件输入上传封面 / 恢复默认封面、卡片版本戳封面 URL 与 profile 标签、**进程音频「声道」面板（主机模式 / 音源行、滑杆下发 50% 与主机同步、重置、关闭）**、触控调校滑杆持久化与 CSS 变量）；`scripts/e2e-mobile.mjs` **41 项**（触控自动识别、配对页移动适配、横 / 竖屏布局、虚拟手柄多点触控与主机 `gamepad_packets` / LUI1 通道、移动底部菜单与浏览器音量滑块、触控板拖拽 / 单击 / 双指右击 / 滚轮 / 按住左键 / Esc、软键盘字符 diff 与主机 `keys_injected`、设置 / 帮助 / Hub 底部 sheet 与面板打开时隐藏触控层、触控控件缩放 0.9× / 不透明度 0.6 实时生效并保持视口内、恢复默认、无 JS 错误）；`scripts/e2e-stability.mjs` **7 项**（静默半开 TCP 连接 25 秒被 `idle_timeout` 回收、15 次快速重连全部落盘且无在线泄漏、历史文件持久化含 `idle_timeout`、异常断开后新客户端仍正常串流）。

- 原生界面截图（开发辅助）：`LUMAPLAY_UI_PAGE=connections LUMAPLAY_UI_SHOT=target\ui-shots\host-connections.png`，页面可选 `library` / `stream` / `connections` / `settings`；启用 `LUMAPLAY_UI_SHOT` 时启动器会在标准输出打印 `Pairing code: ...`，便于自动化脚本在截图前接入实时客户端。
- `scripts/e2e-api.mjs` 会用系统自带的 `csc.exe` 编译一个 900×620 的 WinForms 测试窗口（`LumaPlayTestGame.exe`）用于验证启动、运行状态与自动切换采集窗口；若 `csc.exe` 不存在会自动跳过启动相关用例。
- `scripts/e2e-browser.mjs` 仅依赖 Node 22 原生 WebSocket（无 npm 依赖），使用 Edge（或 `--browser` 指定 Chrome）无头模式；WGC 在锁屏 / 无桌面会话 / 远程会话下可能拿不到帧，此时 canvas 与统计仍应正常工作（与采集相关的断言会超时）。运行浏览器 / API E2E 前请保持桌面解锁且显示器处于唤醒状态；验证真实出声与主机静音场景请使用带界面的浏览器（headless Edge 的音频图分析恒为 0）。
- `scripts/e2e-mobile.mjs` 同样仅依赖 Node 22 原生 WebSocket 与本机 Edge，通过 CDP `Emulation.setDeviceMetricsOverride` + `setTouchEmulationEnabled` 模拟安卓手机触控与移动 UA（390×844 竖屏、844×390 横屏）；真机上的 iOS Safari / Android Chrome 触控与全屏降级行为请在真实设备上验证。

---

## 常见问题与已知限制

- **客户端频繁断连 / 画面或控制突然卡住**：若游戏在断连后显示「已暂停」，这是「客户端断开时自动暂停游戏」在保护进度——重新连接控制端会自动恢复，或点「继续游戏」手动恢复；若以管理员身份运行的游戏暂停失败，请以管理员身份运行 LumaPlay。随后打开主机中心 Hub（或原生启动器「配对与连接」），查看「在线客户端」与「连接记录」判断是主连接还是输入通道中断：
  - `idle_timeout`（心跳超时（半开连接））：通常是 Mac 休眠、Wi-Fi 切换 / 漫游或路由器 NAT 超时导致 TCP 半开，主机已在新版本中 25 秒内识别并回收；
  - `connection_lost` / `read_error`：浏览器或网络路径直接断开（未发送 WebSocket Close 帧），历史里的「客户端观察」可看到关闭码（如 1006 网络异常中断）、断开前多久没收到主机数据、页面是否在后台、浏览器是否离线、Wi-Fi 制式（`effective_type`）；
  - `write_timeout` / `write_error`：主机向该客户端发送阻塞超过 10 秒或链路断开（通常是 Wi-Fi 信号弱 / 握手失败 / 客户端设备睡眠）；建议让 Mac 使用 5 GHz Wi-Fi、关闭 Wi-Fi 低功耗 / 睡眠，或改用有线网络；
  - `input_drops`：独立输入通道异常中断次数；新版本输入通道每 5 秒有心跳保活，浏览器 12 秒收不到 keepalive 会自动切回主连接并重连，不会再把按键发给死连接；
  - `client_close` / `kicked` / `kick_all`：主动关闭或主机踢出，属于正常操作。
  若浏览器端卡住超过 7 秒无任何主机数据，客户端 watchdog 会主动重建连接并按 450 ms→5 秒退避重试约 2 分钟；Host Hub「连接记录」中带「本地心跳触发重连」的记录即由此触发。仍反复出现 `read_error` / `connection_lost` 时优先排查 Wi-Fi 信号、AP 漫游、Mac 睡眠与第三方安全软件。
- **Mac 浏览器打不开页面**：确认 Mac 与 Windows 在同一局域网；Windows 防火墙允许 `LumaPlay.exe` 或放行 TCP 端口（默认 8765）。可在管理员 PowerShell 中执行：
  `New-NetFirewallRule -DisplayName "LumaPlay" -Direction Inbound -Protocol TCP -LocalPort 8765 -Action Allow -Profile Private`
- **画面卡顿 / 帧率低**：先在浏览器「画质」或启动器设置中降低分辨率、帧率或 H.264 画质（码率目标）；优先使用有线网络或 5GHz Wi-Fi。主机端已默认开启 1920px / 60 FPS / H.264 画质 85、TCP_NODELAY 与高优先级采集/编码线程；H.264 使用 2 秒 GOP、按需 IDR 与拥塞自适应降码率，断流后会自动从最近关键帧重同步。若画面动态很大导致带宽占满，可降低 H.264 画质档位（40–95 对应约 0.045–0.130 bit/pixel/frame，1080p60 约 1.5–60 Mbps）。
- **没有声音 / 声音断续**：
  - 浏览器要求一次用户手势才能播放声音——点击画面或底部「音频」按钮，待状态变为「音频开」；若显示「已静音」再点一下即可恢复（静音状态会记住在浏览器 `localStorage`）。新版会在点击连接或画面任意位置时提前创建并解锁 `AudioContext`（兼容 Safari 的 `interrupted` 状态）；通过 `http://<局域网 IP>` 访问时自动回退 `ScriptProcessorNode` 播放，无需额外设置；底部音量滑块只影响当前浏览器（0–100%），不会改变 Windows 主机音量，刷新后仍保留。
  - **电脑端静音但浏览器想听声音**：新版默认使用 WASAPI 进程级回环，在 Windows 端点静音 / 音量处理之前采集，所以主机静音或音量为 0 时浏览器仍可听到。打开底部「声道」面板可确认 `模式：进程级音频分轨` 与各进程的实时峰值；若显示「默认输出设备回环」说明当前 Windows 不支持进程回环，已自动回退，此时受主机静音影响。
  - 确认 Windows 当前默认播放设备是正在使用的那一个（会话枚举和主机音量提示都以默认渲染端点为准）；若「声道」面板里没有任何音源，先启动游戏或播放声音，约 1 秒内会自动出现。
  - 声音卡顿一般来自 Wi-Fi 抖动：Worklet 会自适应把缓冲从 30 ms 提升到最多 90 ms（兼容播放器 40–140 ms）；频繁断续时优先使用 5 GHz Wi-Fi 或有线网络。主机端可分别调节各进程分轨音量 / 静音（0–200%），浏览器端音量滑块独立叠加，两者互不影响。
- **某些游戏黑屏或无法输入**：请把游戏设为「无边框窗口」或「窗口化全屏」；独占全屏（Exclusive Fullscreen）模式可能绕过桌面合成导致捕获黑屏。部分以管理员权限运行的游戏需要在管理员权限下运行 LumaPlay 才能注入输入。
- **手柄没有反应 / 多人无法同时玩**：确认浏览器检测到手柄（页面底部显示「手柄 · P1 · …」），并检查主机的「手柄后端」；安装 ViGEmBus 可获得最多 4 个独立原生 XInput 手柄（P1–P4），未安装时只支持 P1 键鼠映射，P2–P4 会保留槽位并计数但不会注入。每个浏览器标签页的每只物理手柄自动占用最低空闲槽位；若 P1–P4 已满，可在 Host Hub「手柄调校与震动」里指定槽位或释放其他玩家已断开的连接（断开/关闭页面会自动释放）。远程桌面 / 虚拟机 / 部分浏览器后台标签页可能暂停 Gamepad API 轮询。
- **手机 / 平板触控怎么用**：手机与 Windows 主机连接同一局域网后，用浏览器打开启动器显示的局域网地址并输入配对码；点击画面启用触控后默认显示虚拟手柄，点 HUD 右上角菜单按钮可切换到「触控板」、打开画质 / 音频设置或查看说明。手机软键盘按钮用于输入文字（如游戏内聊天 / 控制台），不占用硬件键盘；若设备被误判为桌面或想强制触控界面，可在 URL 后加 `?touch=1`（强制桌面界面用 `?touch=0`）。iPhone Safari 不支持页面全屏接口时，请横屏或通过「分享 → 添加到主屏幕」后全屏打开。
- **帧率上限**：默认 1920px 宽 / 60 FPS / H.264 画质 85；主机端 GPU shader 完成缩放与 NV12 转换（1080p 回读约 3 MB）、H.264 编码解耦并复用 sample 缓冲、使用 Media Foundation 低延迟 slice 编码与 2 秒 GOP（High profile + CABAC），默认 1080p60 码率目标约 14.25 Mbps。实际帧率还受源窗口合成帧率、画面变化频率、Wi-Fi 带宽与浏览器端 H.264 硬件/软件解码能力限制（可在设置中调整分辨率 / 帧率 / H.264 画质）。
- **已知限制**：
  - 仅支持 **Windows 主机**；音频优先使用 WASAPI 进程级回环（`VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK`，Windows 11 已验证；最多 16 路音源，400 ms 刷新，按进程树采集），在端点静音 / 音量处理前采集并混音为 48 kHz 立体声 16-bit PCM（每包 480 帧 / 10 ms，约 1.54 Mbps），默认再编码为 **96 kbps Opus（`LMA2`，10 ms/包）** 按连接协商发送；Windows 版本不支持或进程回环激活失败时自动回退默认端点共享模式回环（5.1 / 7.1 下混为立体声）。若主机没有任何默认播放设备，音频标记为不可用但不影响串流画面与输入。浏览器端需要 WebAudio（`AudioContext`）：优先 `AudioWorklet`（安全上下文），局域网 HTTP 或旧浏览器自动回退 `ScriptProcessorNode`，并需一次点击解锁自动播放；Opus 解码安全上下文用 WebCodecs `AudioDecoder`，非安全上下文用内置 WASM `opus-decoder`，两者都不可用或解码出错时自动回退 PCM。
  - **原生硬件编码（可选）**：NVENC/AMF 走原生 SDK 零拷贝（D3D11 纹理 / surface 输入），「自动」按采集适配器厂商选择并支持手动指定；本机 RTX 3060 Laptop 已通过离线合成帧冒烟测试（90 帧连续出包、BT.709 `colr/nclx` 初始化段）。AMD AMF 分支在本机（AMD 核显被禁用、仅有 NVIDIA 独显）只能验证初始化返回错误并回退，尚未在可用 AMD 显卡上做实机端到端验证；无原生编码器或指定不匹配的厂商时自动回退 Media Foundation。硬件 HEVC / AV1 与 WebRTC / WebTransport 传输尚未接入，虚拟显示器需要签名 IDD 驱动亦未内置。Media Foundation 硬件 H.264 MFT（NVENC/AMF）在本机驱动上仍会 `ProcessOutput` 返回 `0x8000FFFF`，因此 MFT 回退路径使用同步 inbox H.264 编码器。
  - 网络唤醒（WoL）需要目标电脑主板 BIOS/UEFI 开启 Wake-on-LAN（或 PCIe 唤醒）且网卡驱动允许魔术包唤醒；跨子网唤醒需路由器转发 UDP 9/7 端口或在 `--wol-broadcast` / API 中填写定向子网广播地址，Wi-Fi 网卡是否支持 WoL 取决于网卡与驱动；`--wol-list` 与 `/api/wol` 仅枚举 IPv4 网卡的子网广播地址。
  - 仅支持单一运行中游戏与单一采集目标；支持多个浏览器同时观看同一画面与只读观战。输入支持 **P1–P4 四路独立手柄槽位**（跨多个浏览器或同一浏览器多只手柄，槽位有归属校验、断连自动释放、各自独立震动），但键鼠仍由所有控制端共享；未安装 ViGEmBus 时仅 P1 走键鼠映射，安装 ViGEmBus 后最多 4 个虚拟 Xbox 360 手柄。进程音频分轨只在 `mode=process` 时可用，回退到默认端点回环时 `sources` 为空、`/api/audio` 控制返回无匹配进程。
  - 录制与回放仅包含 H.264 视频轨（无音频），且只在至少一个浏览器连接、采集持续产生帧时工作；`GET /api/recordings/{name}` 已支持 HTTP Range（206/416），可用浏览器 `<video>` 拖动进度；Range 响应目前一次性读入内存后切片返回，超长录像的流式分块读取尚未实现。
  - 移动端触控为浏览器虚拟手柄 / 触控板方案，不含原生 App；触控设备上不使用 Pointer Lock，虚拟手柄与触控板在「串流页菜单 → 触控模式」之间切换，横屏体验更佳。触控控件大小（80%–110%）与不透明度（40%–100%）可在 Host Hub「触控控件调校」中调整并保存到浏览器本地。
  - 无 TLS 加密，仅面向可信局域网使用，请勿把端口暴露到公网。PWA Service Worker 与 Wake Lock 仅在 HTTPS 或 localhost 等安全上下文生效；普通局域网 HTTP 下自动降级为普通网页。开机自启写入当前用户注册表 `HKCU\...\Run`（无需管理员权限）；管理员启动游戏会触发 Windows UAC 提示。
  - 浏览器端优先使用 WebCodecs H.264 解码（`VideoDecoder`，Chrome / Edge 94+ / Safari 16.4+ 等）；不支持时自动回退 MSE H.264（`MediaSource.isTypeSupported('video/mp4; codecs="avc1.xxyyzz"')`）。可用 `?mse=1` 强制走 MSE 做对比；老旧或缺少 H.264 解码器的浏览器会显示错误提示而不能播放。
  - 封面导入与单游戏配置也可在原生启动器或直接调用 `PATCH /api/games/{id}` / `POST /api/games/{id}/cover` 完成；浏览器 Hub 与两者能力对齐。
  - 需要 Windows 10 1903+ / Windows 11 的 Windows Graphics Capture 能力。
- **数据目录**：调试构建默认 `./data`，发布构建默认在 `<exe 所在目录>/data`；可用 `--data-dir` 或 `LUMAPLAY_DATA_DIR` 覆盖。`data/connection_history.json` 持久化最近 200 条客户端连接记录（含断开原因、遥测与客户端上报），删除该文件只会清空历史而不影响设置与游戏库；删除整个 `data/` 即重置全部设置与游戏库。

---

## 许可

MIT

第三方组件：
- `opus1`（Rust 移植的 libopus 1.6，BSD-3-Clause / libopus 许可）用于主机 Opus 编码。
- `web/vendor/opus-decoder.min.js`：`opus-decoder` v0.7.12（MIT，Copyright 2021-2026 Ethan Halsall，<https://github.com/eshaz/wasm-audio-decoders>），内嵌 WASM libopus，用于局域网非安全上下文浏览器解码 Opus；未修改原文件，来源与许可说明见 `web/vendor/opus-decoder.NOTICE.txt`。