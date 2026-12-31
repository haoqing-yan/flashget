# 闪载（FlashGet）

闪载是一款使用 Rust、Tauri 2 和 React 构建的轻量跨平台下载器，支持 HTTP/HTTPS 多连接下载和 BitTorrent 种子下载。

[下载最新版](https://github.com/haoqing-yan/flashget/releases/latest) · [查看构建状态](https://github.com/haoqing-yan/flashget/actions/workflows/release.yml)

## 主要功能

- HTTP/HTTPS Range 分片下载，默认启用最多 32 个自适应并发连接，并通过动态小分片工作池减少慢连接拖尾
- `.torrent` 文件与磁力链接（`magnet:`）下载，支持 Tracker、公共 Tracker 补充、DHT、Peer 和 UPnP
- "新建任务"支持一次粘贴多行链接（HTTP 与磁力混合），"添加种子"支持一次多选多个文件；逐条独立解析，单条失败不影响其他
- 添加种子后确认保存目录，并自动创建种子名称文件夹
- 本地多文件种子（`.torrent`）可选择只下载其中部分文件，默认全选、至少保留一个；单文件种子不弹出选择框
- 任务列表重启后自动恢复：HTTP 任务按分片进度续传，BT 任务复用校验状态
- 同名文件冲突时提示选择覆盖、重命名或取消，避免静默覆盖已有数据
- 实时显示下载进度、实际速度、Peer 数量和预计完成时间
- 暂停、继续、失败重试和断点续传
- 点击“全部任务”“正在下载”“已完成”切换任务列表
- 删除任务时保留已经下载的文件
- 可选“全部完成后关机”，任务全部成功完成后等待 30 秒再关机
- 持久化 BT 校验结果，避免每次启动都进行完整校验
- BT 下载每 3 分钟刷新 Tracker Peer，并同时使用 DHT、PEX、UPnP 和公共 Tracker 补充连接
- Windows 正式版启动时不显示终端窗口

## 下载安装

在 [GitHub Releases](https://github.com/haoqing-yan/flashget/releases) 下载对应安装包：

- macOS Apple Silicon（M1/M2/M3/M4）：下载 `.dmg`
- Windows x64：下载 `-setup.exe`

当前自动发布 macOS Apple Silicon 和 Windows x64 安装包。Linux 下载核心可编译运行，但暂未提供预构建安装包。

> 当前安装包未进行商业代码签名。macOS 或 Windows 首次启动时可能显示安全提醒，请仅从本仓库 Release 页面下载安装。

## 使用方法

### 下载 HTTP/HTTPS 文件

1. 点击“新建任务”。
2. 填写 HTTP 或 HTTPS 下载链接。
3. 选择保存目录和并发连接数。
4. 点击“立即下载”。

目标服务器需要提供 `Content-Length` 并支持 HTTP Range。如果服务器不支持 Range，多连接分片下载将无法使用。

### 下载种子

1. 点击“添加种子”并选择 `.torrent` 文件。
2. 闪载解析种子后会要求确认保存目录。
3. 确认目录后立即开始校验和下载。

也可以在"新建任务"里直接粘贴 `magnet:` 磁力链接（一次最多粘贴多行，逐条独立解析），确认保存目录后开始下载。磁力链接需要从 DHT/Tracker 获取元数据，首次添加可能比本地种子文件稍慢；同时解析的任务最多 4 个，超出的自动排队。

首次导入已有文件时必须进行完整分片校验以保证数据正确。校验结果会保存在应用配置目录中；再次启动或重新添加相同任务时将优先使用快速恢复记录。

BitTorrent 的实际速度取决于可连接 Peer 数量、做种方上传速度、网络 NAT 状态和磁盘性能，宽带带宽本身不能保证达到满速。

### BT 下载慢时的自查

1. **看防火墙提示**：Windows 防火墙未放行闪载时，界面顶部会显示提示条。入站被拦会让速度明显变慢——请允许本程序或重新运行安装程序（安装时会自动添加规则）。
2. **看日志中的 `bt_status`**：每个活跃 BT 任务每 30 秒记录一条 `peers_connected / peers_seen / speed_kib / downloaded / total`。
   - `peers_connected` 很低（0–2）：Peer 发现困难，多数与网络环境（NAT、防火墙）或资源做种人数有关；
   - `peers_connected` 高但 `speed_kib` 低：有可用 Peer 但吞吐受限，属于引擎或对端限速问题，可带日志反馈。
3. **对比其他客户端**：同一资源在 qBittorrent 等客户端同样慢，则是资源热度问题。

### 完成后关机

打开左侧的“全部完成后关机”开关。所有任务都成功完成后，闪载会显示 30 秒提示并关闭计算机；在倒计时内关闭开关即可取消。存在失败或未完成任务时不会触发关机。

## 日志与诊断

应用会把运行日志记录到配置目录下的 `flashget.log`（Windows 为 `%APPDATA%\flashget`，macOS 为 `~/Library/Application Support/flashget`）。日志仅记录 INFO 及以上级别，超过 5 MB 时会在下次启动轮转为 `flashget.log.old`，不会无限增长。

下载失败、任务记录保存失败、BT 会话异常、关机失败等都会带任务 ID 和错误分类写入日志。界面上的错误提示与日志内容一一对应；如果某个任务失败，可查看日志定位具体原因。BT 任务另有周期性 `bt_status` 诊断日志（见上文）。

## 本地开发

需要 Node.js、Rust，以及对应平台的 [Tauri 系统依赖](https://v2.tauri.app/start/prerequisites/)。

```bash
npm install
npm run tauri dev
```

生产构建：

```bash
npm run build
npm run tauri build
```

代码检查与测试（均在仓库根目录执行）：

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test -p flashget-core
npm test
npm run build
```

## 项目结构

```text
src/                           # React 前端
├── api/downloadClient.ts      # 所有 invoke/listen 的唯一落点 + 错误归一化
├── batch.ts                   # 多行链接解析与跨批次并发 intake
├── hooks/useDownloads.ts      # 任务状态、事件订阅与控制逻辑
├── hooks/useIntake.ts         # 批量任务创建、失败重试与冲突队列
├── hooks/useToasts.ts         # 统一错误/提示呈现
├── components/                # Sidebar / TaskList / TaskRow / AddTaskDialog / ConflictDialog / TorrentFilesDialog / DownloadSettings / ToastStack
├── App.tsx                    # 界面组装层
├── format.ts                  # 字节/时间/状态格式化
├── tasks.ts                   # 任务过滤、汇总与批量控制等纯函数
└── types.ts                   # 前后端共享类型契约

crates/flashget-core/src/      # 下载核心库（与 UI 无关的领域逻辑）
├── lib.rs                     # 模块声明与对外导出
├── app_state.rs               # AppState / Manager = TaskStore + HttpSession + BtSession + Shutdown + Scheduler
├── events.rs                  # EventSink 事件契约（进度、关机、防火墙告警）
├── error.rs                   # AppError 分类错误与 source chain
├── tasks/                     # Task 生命周期、状态契约、模型、持久化、调度
├── engines/                   # HTTP 分片下载、BT 会话与进度、指标
└── system/                    # BT 会话配置、关机调度、日志、防火墙自检、共享配置目录

src-tauri/src/                 # Tauri 2 薄壳
├── main.rs                    # 桌面端入口
├── lib.rs                     # Tauri 启动、插件、命令注册与 TauriEventSink（核心事件 → 前端事件）
└── commands/                  # 薄 adapter：Tauri 命令 → flashget-core

experimental/flashget-native/  # 已归档冻结的 egui 原生实验，不在 workspace、CI 与发布流程内
```

## 当前限制

- 暂不支持浏览器扩展接管下载
- HTTP 下载暂不支持无 Range 服务器的单流降级

请只下载和分享你有权使用的内容。
