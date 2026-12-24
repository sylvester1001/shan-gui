# 更新日志

本文件记录 ShanGui 的所有重要变更。

格式基于 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/)，版本号遵循 [语义化版本](https://semver.org/lang/zh-CN/)。

## [Unreleased]

## [0.1.2] - 2026-12-24

### 新增

- 设置窗口「关于」栏左侧显示应用图标。

### 变更

- 适当增加设置窗口「关于」标题与下方内容之间的间距。

## [0.1.1] - 2026-12-24

### 变更

- 统一 EXE、安装程序、设置窗口和托盘的应用图标，改为 Apple 连续曲率圆角（squircle）风格的山鬼图标。

## [0.1.0] - 2026-12-24

首个预发布版本。

### 新增

- Windows 11 任务栏替代：接管原生任务栏，支持固定应用、窗口列表、拖动排序、开始菜单与右键菜单、Jump List、窗口预览和提示气泡。
- Liquid Glass 玻璃效果，支持多种主题与点击动效。
- 标准任务栏与 Dock 两种模式，Dock 支持图标悬停放大。
- 托盘图标接管与溢出面板、系统状态控件（网络、音量、输入法、时钟）。
- 多显示器支持、全屏时自动隐藏。
- 设置窗口：主题、模式、任务栏选项、开机自启、「关于」等。
- 系统托盘图标、单实例运行、开机自启。
- 提权辅助进程（broker），用于处理以管理员身份运行的窗口。
- Windows Inno Setup 安装程序（简体中文界面）。
- 多尺寸 EXE 图标、日志文件与崩溃时恢复原生任务栏的保护。

[Unreleased]: https://github.com/sylvester1001/shan-gui/compare/v0.1.2...HEAD
[0.1.2]: https://github.com/sylvester1001/shan-gui/compare/v0.1.1...v0.1.2
[0.1.1]: https://github.com/sylvester1001/shan-gui/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/sylvester1001/shan-gui/releases/tag/v0.1.0
