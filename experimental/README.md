# experimental

本目录存放已归档的实验性代码，**不参与** workspace 构建、CI 与 Release，也不作为发布产物。

## flashget-native

`flashget-native/` 是早期基于 egui / eframe 的纯 Rust 原生桌面实验，曾是 Windows 单文件便携版（`flashget-*-windows-x64-portable.exe`）的来源。它已被归档冻结：

- 已从根 `Cargo.toml` 的 workspace 中移出，不进入 CI 与发布流程；
- 不再随版本更新，不保证后续仍可编译或运行（`flashget-core` 的接口与依赖版本都可能已经变化）；
- 项目主线是仓库根目录下的 Tauri 2 + React 桌面应用，功能与使用说明以根目录 [README.md](../README.md) 为准。

### 如需复活

可以参考同目录下的 `build-portable-exe.ps1`：它读取 `flashget-native/Cargo.toml` 的版本号，以 `--manifest-path` 独立构建 release 版 `flashget-native.exe`（支持 `-Offline`），并输出到仓库根目录的 `releases/`（附带 `.sha256`）。

复活前需要自行确认该 crate 与当前 `flashget-core`、Rust 工具链及依赖版本的兼容性；构建成功与否不在当前维护范围内。
