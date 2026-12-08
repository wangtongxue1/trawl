# Trawl（元搜浏览器）

> 把浏览器做薄，把搜索做快。Less browser. More search.

个人浏览器，基于 Tauri 2 + WebView2 / WKWebView，专注 **Windows / macOS** 桌面体验。当前版本 **v0.11.1**。

## 功能亮点

- **搜索优先**：新标签页即搜索，默认元宝搜索（`https://so.qq.com`），可在设置中切换引擎
- **两行界面**：标签条 + 工具栏，无边框自绘窗口；标签拖拽排序、固定、分组、竖排布局
- **窗口控制**：F11 真全屏 / 退出；F12 开发者工具；关闭窗口默认缩到托盘，可改为完全退出
- **首页按钮**：覆盖当前标签返回首页（不新开标签）；点书签新开标签，不覆盖当前页面
- **设置中心**（`trawl://settings`，8 个分类 + 顶部搜索）：搜索与起始页、个性化、外观、隐私与安全、本机密码管理、标签与快捷键、下载内容、关于
- **「…」主菜单**：新建标签/窗口、缩放、收藏夹/历史/下载、删除浏览数据、截图、打印、翻译、命令面板、设置、退出
- **下载管理**：后端线程接管，实时进度 / 速度 / 剩余时间，支持暂停 / 恢复 / 断点续传 / 取消 / 重试 / 复制链接 / 删除记录 / 完成后定位文件；下载历史重启后保留；开始、完成、失败有界面小提示和系统通知
- **下载目录**：设置中可更改默认下载位置，也可一键打开当前下载目录
- **启动更新检测**：后台检查 GitHub Releases，通过应用内横幅提示；应用内直接下载安装包并一键安装（NSIS 覆盖安装 / dmg / 便携包）
- **工具与扩展**：内置插件（页内沉浸式翻译 / 链接净化 / 关闭确认 / 阅读模式）
- **沉浸式翻译**：Azure Translator → 百度翻译 → MyMemory → B站 → Google 多通道自动降级；凭据加密存储，主菜单可弹出语言选择
- **本机密码管理**（`trawl://passwords`）：Windows DPAPI / macOS 钥匙串加密；Edge 式网页自动填充 + CSV 导入 + 密码检查；选中账号即填入，明文由后端校验站点后直接写入输入框，网页脚本无法读取；验证有效期可在设置中调整为每次验证 / 1 / 5 / 15 分钟
- **备份与恢复**：默认导出不含密码；需要包含密码时会先做本机验证，导出的密文仅同一台电脑、同一账户可恢复
- **稳定性**：单实例锁、原子写配置、损坏自愈、UTF-8(BOM)/UTF-16 兼容、会话恢复、锁 poison 自恢复
- **内置页安全策略**：内置界面启用内容安全策略（CSP），限制外部脚本与对象加载；远程网页仍使用自己的站点策略，不被浏览器界面策略误伤

> ⚠️ 安全提示：`trawl://passwords` 属于本机界面，进入站点详情、查看明文、运行密码检查前需要通过 Windows Hello / Touch ID；没有本机验证能力时会明确询问。远程网页只能查询站点匹配的账号元数据，填入/保存由后端校验站点（防止跨站窃取），明文不经过网页 JS。请勿在共用电脑保存敏感账号。

## 快捷键

| 快捷键 | 功能 |
|--------|------|
| F11 / F12 | 全屏切换 / 开发者工具 |
| Ctrl+Shift+I | 开发者工具（Chrome 习惯） |
| Ctrl+T / W | 新建 / 关闭标签 |
| Ctrl+Shift+N | 新建无痕窗口 |
| Ctrl+Tab / Ctrl+Shift+Tab | 下一个 / 上一个标签 |
| Ctrl+L / R | 聚焦地址栏 / 刷新 |
| Alt+D | 聚焦地址栏（Chrome 习惯） |
| Alt+← / → | 后退 / 前进 |
| Ctrl+Shift+T / L | 恢复关闭标签 / 标签列表 |
| Ctrl+Shift+, | 竖排 / 横排标签 |
| Ctrl+F / Ctrl+G | 页内查找 / 查找下一处 |
| Ctrl+P | 打印当前页 |
| Ctrl+J | 打开下载内容 |
| Ctrl+D | 收藏当前页 |

> macOS 全局热键暂未实现，前端快捷键可用。

## 平台支持

| 平台 | 状态 | 说明 |
|------|------|------|
| Windows x64 | ✅ 完整支持 | 主力平台 |
| macOS 12+（Intel / Apple Silicon） | ✅ 支持 | 密码用钥匙串；开机自启写 LaunchAgents；截图、全局热键暂缺 |

用户数据目录：Windows 为 `%USERPROFILE%\AppData\LocalLow\Trawl`，macOS 为 `~/Library/Application Support/Trawl`。

## 本地构建

```bash
cd src-tauri
cargo check               # 快速类型检查
cargo test                # 单元测试
cargo build               # 调试版
npx tauri build           # 发行版 + 安装包
```

## 云端构建与发版

推送 `v*` 标签（或手动 workflow_dispatch）触发 GitHub Actions，构建 Windows 和 macOS 安装包：

- Windows：`.exe`（NSIS，双击覆盖安装，无需选组件）+ 便携版 zip
- macOS：Apple Silicon `aarch64.dmg` + Intel `x64.dmg`

```bash
git push origin main
git tag v0.11.1 && git push origin v0.11.1
```

构建完成后 Release 为草稿态，检查产物后转正式。签名可选：macOS 配 `APPLE_CERTIFICATE` 等 Secrets，Windows 配 `AZURE_*` Secrets；未配置也能出包（macOS 需右键打开）。
