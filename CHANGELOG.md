# 更新记录

## 1.1.4 — 2026-12-19（Asia/Shanghai）

### 简体中文

- AirPlay 2 断网后可自动重连原播放组合，最多 5 次，可手动取消。全部尝试失败后提示检查音响和网络。
- 诊断日志可按有记录的日期导出，也可一次导出全部留存日志。中文报告使用北京时间，英文报告使用 UTC。
- 诊断报告自动隐藏设备名称、网络地址、凭据和播放内容等隐私信息，保留排障所需的时间、延迟和错误信息，原始日志不变。

### English

- AirPlay 2 can retry the original speaker group up to five times after a network interruption. Retries can be canceled; if all attempts fail, the app prompts you to check your speakers and network.
- Export diagnostic logs for a date with recorded entries or export all retained logs. Chinese reports use Beijing time; English reports use UTC.
- Diagnostic reports automatically redact private details such as device names, network addresses, credentials, and playback content. Timestamps, latency, and error details remain available for troubleshooting, and the original logs stay unchanged.

## 1.1.3 — 2026-12-05（Asia/Shanghai）

### 简体中文

- 修复将音量调到 1% 或勾选「实时音量调整」时，音响声音可能突然变大的问题。
- 修复切换电脑默认播放设备时，可能误把新设备音量同步到音响的问题，并优化本机自动静音与恢复。
- 修复未输入密码或配对码直接点连接时，一直卡在连接中的问题。
- 支持通过音响或 Siri 反向控制电脑音乐播放（暂停、继续、切歌）。
- 优化设置中的「检查设备网络」检测与提示。
- 应用内更新确认弹窗新增「安装完成后删除安装包」选项（仅独立安装版）。
- 减少后台日志体积与播放时的不必要磁盘写入。

### English

- Fixed an issue where setting volume to 1% or enabling Real-time volume could cause a sudden loud volume spike.
- Fixed switching Windows default playback devices accidentally sending the new device's volume to speakers, and improved local mute/restore.
- Fixed empty password or PIN prompts getting stuck while connecting.
- Added reverse media control from speakers or Siri (play, pause, next/previous track).
- Improved the "Check receiver network" check in Settings.
- Added an option to delete the downloaded installer after updating (standalone installer).
- Reduced background log size and unnecessary disk writes during playback.

## 1.1.2 — 2026-12-02（Asia/Shanghai）

- 新增 Apple TV（含 tvOS 26）交互式屏幕 PIN 配对与 Ed25519 长期凭据持久化，支持 HomePod / Apple TV AirPlay 访问密码认证、DPAPI 记住密码、立体声对合并弹窗及「设置 → 诊断与网络 → 网络与防火墙 → 清除配对与密码…」。
- 修复长时运行或空闲恢复后播放持续出现杂音的问题：升级 Windows `WASAPI` Loopback 采集为 `100 ms` 周期对齐缓冲、MMCSS `"Pro Audio"` 线程优先级与每次唤醒循环排空全部积压包，规范处理静音标志与设备失效重连；新增空闲恢复 2 包预缓冲，修复欠载计数与日志盲区。
- 支持多台独立音响（含多台 HomePod）追加勾选合并会话同步播放，不再断开已连接音响。
- 优化固定延迟挡位锁定与自动挡自适应缓冲（结合 `RTT` 与 `RTX` 双向平滑调节，上限 `500 ms`，严重断流恢复后自动快速重建会话），修复 UI 延迟平滑数值偶发卡住的问题。
- 精准区分网络断开与外部设备接管（断开前探测可达性），并优化心跳与断网检测超时，大幅缩短断网提示耗时。
- MSI 安装包精简至约 49.5 MB，仅保留中英文语言资源，并移除非必需的运行时组件。

## 1.1.1 — 2026-11-27（Asia/Shanghai）

- 精简应用架构为轻量化双进程（`AirStereo2.exe` + `AirStereo2.Engine.exe`），MSI 安装包体积由 74.2 MB 缩减至 51.3 MB。
- 升级音频引擎 `AirStereo2.Engine.exe`，新增 AirPlay 2 BMCA PTP 从时钟协商、8 Hz 紧耦合时钟漂移回归与自适应 PTP 播放缓冲（丢包重传时自动柔和抬升缓冲，恢复后平滑回落）。
- 新增 44.1 kHz / 48 kHz 输出采样率（支持冷启动持久化）与协议模式选择（自动推荐 / AirPlay 1 / AirPlay 2）；全新安装默认采用 ALAC 无损编码。
- 防火墙修复改用 Windows 原生 COM 接口直接更新规则，不调用外部脚本，减少安全软件误报。
- `service.log` 新增 4 MB 轮转 / 8 MB 上限；实时日志与导出报告按界面语言自动转换时区（中文 `+08:00` / 英文 `UTC`）并清理 ANSI 控制字符。
- 主弹窗播放控制区重构为双行分层徽章；设置窗口整理为 5 分类页并支持自由缩放记忆；关于与更新新增应用内 SHA-256 校验更新与「请作者喝茶」入口。
- 优化 AirPlay 1 连接不支持设备（如 HomePod）的提示响应速度（45 秒超时缩短至约 2 秒内即时提示），修复拒绝切换 PCM 编码后再次连接卡住失败及一处冷启动并发竞态。

## 1.0.9 — 2026-11-24（Asia/Shanghai）

- 新增 AirPlay 1 连接支持，兼容 AirPlay 1 / AirPlay 2 音响及 Apple 原生立体声对。
- 新增系统音量同步功能，支持将 Windows 系统音量键实时同步到 AirStereo2，并改进串流期间本机输出静音守护。
- 故障信息页新增设备网络检测、Windows 防火墙规则修复及故障诊断日志导出。
- 优化外部设备接管提示、默认音响勾选自动连接、延迟缓冲挡位（自动 / 200 / 300 / 500 ms / 自定义）、检查更新与 MSI 覆盖安装体验。

## 1.0.8 — 2026-10-15（Asia/Shanghai）

- 优化多网卡扫描逻辑，逐个可用 IPv4 网卡发送 mDNS 查询，修复仅有线连接时可能无法发现 AirPlay 音响的问题。
- 改进启动诊断文件的存储与异常记录，日志写入失败时自动回退到可写用户目录。

## 1.0.7 — 2026-10-12（Asia/Shanghai）

- 使用 WinUI 3 编译型 XAML 与 Fluent 系统材质，支持系统/浅色/深色主题、中文/英文即时切换和高 DPI 布局。
- 更新紧凑托盘音响列表、透明托盘图标、刷新旋转动效及设置导航；修复打开/关闭设置后桌面点击不收起、深色启动闪白和窗口边框问题。
- 将均衡器整合进设置，新增十段竖向峰值 EQ 及流行、低音等预设；保留旁路与左右平衡，移除左右测试音和左右校准入口。
- 在常规设置中提供 ALAC/PCM、44.1/48 kHz 与延迟选项；连接期间禁用这些选项，避免当前连接与设置不一致。
- 新增中断自动重连开关及 1–10 次上限；双独立音响掉线停止整组并按完整组合重连。
- 完善启动时自动连接上次音响、开机静默启动及开机自启；退出时关闭设置窗口，托盘停止播放不再退出软件。
- 优化手动/实时音量控件，使用矢量勾选避免 Windows 10 字体缺失，修复重复点击导致图标位置漂移。
- 复用设备列表控件，隐藏时暂停不必要的界面刷新，按页面合并日志更新，并释放设置窗口事件和材质资源。
- 将诊断日志和故障信息分为独立设置页面，保留打开故障目录；空扫描作为状态，真实网络和播放异常记录故障。
- MSI 新增简体中文安装目录向导、Restart Manager 和应用占用处理，沿用 UpgradeCode 支持从 1.0.6 升级。
- 发布 MSI、商店提交用 MSIX、对应源码和 SHA-256 校验文件。

## 1.0.6 — 2026-10-10（Asia/Shanghai）

- 更新安装器、安装窗口与应用图标，统一后续安装包的图标嵌入；应用程序、MSI 和 MSIX 内容保持兼容。

- 新增实时音量调整开关：关闭时拖动后点击 ✓ 应用，开启时拖动即自动应用；默认保留手动模式。
- 新增跟随系统、浅色和深色外观，统一卡片式设置、原生下拉框、按钮和轻量动效。
- 更新应用图标和透明背景托盘图标，优化刷新按钮、均衡器对齐、紧凑布局与大字体显示。
- 修复下拉框悬停后蓝条累积的问题，改进缓冲绘制并保留原生选择与键盘操作。
- 简化独立音响列表提示；扫描无结果作为状态显示，网络不可用、连接失败和播放中断仍记录故障。
- 优化辅助控制连接关闭的提示分类，保留诊断日志，避免将单独的控制通道关闭误判为播放故障。
- 修复 ALAC magic cookie 缓冲区容量未初始化导致的编码器初始化失败。
- 保留单设备、自选双设备、原生立体声对，以及 EQ、平衡、测试音和延迟设置。

## 1.0.5 — 2026-10-07（Asia/Shanghai）

### 音频链路
- 默认媒体编码切换为原生 ALAC，保留 `--pcm` 实验性回退，并记录当前编码、采样率、声道、帧长和 magic cookie 大小。
- 静音期间继续发媒体包并推进 RTP 时间线，默认使用 `repeat-last`；连续确认源静音 90 分钟后才优雅断开。
- 修复无音频源时采集饥饿导致的发送落后、跳帧和静音期意外停发。

### 使用与诊断
- 新增串流期间静音本机输出和启动时自动连接开关。
- 诊断日志在用户滚动、鼠标滚轮或中键操作时暂停跟随，停止操作 10 秒后自动跳到最新日志。
## 1.0.4 — 2026-10-05（Asia/Shanghai）

### 修复与改进
- 为音频采集与重采样缓冲设置明确上限，限制异常大块输入引发的内存膨胀。
- 滚动日志截断时清理撤销历史，避免诊断窗口在后台保留大量已丢弃文本。
- 修复托盘窗口首次打开后点击桌面空白处无法自动收回的问题。
- 保留设置与均衡器窗口的失焦保护，收回托盘窗口不影响当前播放。
- EXE、MSI、MSIX、安装界面与应用版本统一为 1.0.4，MSIX 继续使用原有商店身份。

## 1.0.3 — 2026-10-02（Asia/Shanghai）

### 修复
- 修复高 DPI 和大字体设置窗口的控件压缩、重叠、裁切与低对比度问题。
- 设置页面根据当前 DPI 与字体动态布局，支持纵向滚动并在切页时回到顶部。
- 修复重复打开设置造成页面高度持续增长的问题。
- 播放期间延迟设置保持可读并拒绝修改，不再依赖系统禁用控件颜色。

### 保留
- 单设备完整立体声、双独立设备 L/R、原生立体声对、EQ、平衡、测试音、音量、故障记录与手动检查更新。
- 安装器记忆上次安装路径，内置 .NET Core / Desktop 10.0.12 运行时。

## 1.0.2 — 2026-10-02（Asia/Shanghai）

### 修复
- 主动停止播放时先标记会话关闭，再执行 TEARDOWN，避免正常断开被记录成“连接或同步警告”。
- 原生立体声对停止时先统一标记两个成员，避免一只关闭引发另一只误报。
- 意外事件通道断开记录具体音响名称、地址和端口。
- 故障页改为打开实际 Diagnostics 文件夹，不再弹出保存文件对话框；目录不存在时自动创建，不可写时回退到用户目录。

### 保留
- 单设备完整立体声、双设备 L/R、原生立体声对、EQ、平衡、测试音、延迟和检查更新。

## 1.0.1 — 2026-10-01（UTC）

### 新增
- 设置 → 常规：基于 Flourishze/AirStereo 正式 Releases 的手动检查更新。
- 数字版本比较、来源链接校验、异步请求与超时、网络错误提示。
- 统一应用程序集、设置页、安装向导和卸载注册版本为 1.0.1。

### 修复与整合
- 无故障记录时禁用导出，空导出请求直接返回，避免打开空报告的保存对话框。
- 勾选音响后不再由勾选事件触发弹窗高度收缩。
- 整合托盘勾选列表、深色设置/均衡器、开机自启、故障查看与导出。
- 保留单设备、双独立设备 L/R、原生立体声对及已有音频处理链。
- 随安装包附带 .NET Core / Desktop 10.0.12，启动器优先使用安装目录内运行时。

### 验证
- 覆盖设备路由、设置、故障记录、更新检查和高 DPI UI 回归场景。
