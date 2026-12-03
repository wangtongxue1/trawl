# Trawl（元搜浏览器）

> **把浏览器做薄，把搜索做快。Less browser. More search.**

个人浏览器，**Tauri 2 + WebView2/WKWebView** 实现，覆盖 Windows、macOS、Android。
Trawl 取意「拖网」——一张网撒过所有搜索引擎，捞回全部结果再筛。

当前版本：**v0.10.9**

## 功能亮点

- **搜索优先**：新标签页即搜索，默认引擎 Bing（元宝搜索 so.qq.com 是纯 SPA，任何 URL 参数
  都无法直达结果页，故降为常用站点之一；地址栏搜索同样走 Bing 兜底）
- **两行 chrome**：标签条 + 工具栏，无边框窗口自绘窗口按钮；标签拖拽排序、固定、分组、竖排布局
- **启动即最大化**：保留系统任务栏（非真全屏）；启动过渡用主题色遮罩盖住尺寸跳变，首屏就绪后淡入
- **窗口控制**：F11 真全屏 / 退出全屏（隐藏任务栏，浏览器标准语义）；F12 开发者工具（对当前标签）
- **首页按钮**：覆盖当前标签返回首页（不新开标签）；点书签则新开标签，不覆盖当前页面
- **设置中心**（`trawl://settings`，8 个分类 + 顶部搜索）：搜索与起始页、个性化、外观、
  隐私与安全、本机密码管理、标签与快捷键、下载内容、关于 Trawl
- **「…」主菜单**（Edge 交互）：新建标签/窗口、缩放、收藏夹/历史/下载、删除浏览数据、
  截图、打印、翻译、命令面板、设置、退出
- **下载管理**：下载由后端线程全量接管（HTTP 直拉，携带当前标签会话的 Cookie / Referer），面板显示实时进度 / 百分比 / 已下载大小，
  重名文件自动 `(1)` 去重，失败自动清理残留并红字提示；完成后一键定位文件
- **关闭行为可选**：默认点 × 缩到任务栏托盘（点托盘图标恢复），可改为完全退出
- **启动更新检测**：后台检查 GitHub Releases 新版本，提示「前往下载页 / 以后再说」（当前不含应用内自动更新）；
  设置 → 关于 Trawl 可手动检查
- **扩展系统**：内置插件（页内沉浸式翻译 / 链接净化 / 关闭确认 / 阅读模式）
- **本机密码管理**（`trawl://passwords`）：Windows 用 DPAPI 加密，macOS 用系统钥匙串；
  Edge 式网页自动填充（唯一账号直接填入、多账号选择、保存/忽略/永不气泡）+ CSV 导入 + 密码检查。
  密码库页面可直接查看；**网页请求填入或保存密码时会先弹本机原生确认框**，确认后才放行对应条目
- **移动端（Android）**：单 webview 架构——`mobile.html` 主页（搜索 / 标签列表 / 书签 / 底部设置面板）+
  远程页面注入「‹ 后退 / ⌂ 主页」浮层，标签保留元信息
- **稳定性**：单实例锁、原子写配置、损坏自愈、UTF-8(BOM)/UTF-16 兼容、会话恢复

> ⚠️ **安全提示**：`trawl://passwords` 属于本机界面，打开即可查看已保存的密码；任何能操作这台电脑的人都能查看。
> 远程网页只能查询当前站点的账号元数据；要填入或保存密码必须经本机弹窗确认，且每次确认只放行一条、30 秒内有效。
> 请勿在共用电脑上保存敏感账号；不要在被诱导的确认框中点击「允许」。

## 快捷键

| 快捷键 | 功能 |
|--------|------|
| F11 | 真全屏 / 退出全屏 |
| F12 | 开发者工具（当前标签） |
| Ctrl+T / W | 新建 / 关闭标签 |
| Ctrl+Tab / Ctrl+Shift+Tab | 下一个 / 上一个标签 |
| Ctrl+L | 聚焦地址栏 |
| Ctrl+R | 刷新 |
| Alt+← / → | 后退 / 前进 |
| Ctrl+Shift+T | 恢复最近关闭的标签 |
| Ctrl+Shift+L | 标签列表 |
| Ctrl+Shift+, | 竖排 / 横排标签切换 |
| Ctrl+D | 收藏当前页 |

> macOS 上全局热键尚未实现（前端快捷键仍可使用），见平台支持表。

## 平台支持

| 平台 | 状态 | 说明 |
|------|------|------|
| Windows x64 | ✅ 完整支持 | 主力平台，全部功能可用 |
| macOS 12+（Intel / Apple Silicon） | ✅ 支持 | 本地资源协议地址按平台区分（修复启动白屏）；密码管理用钥匙串加密；开机自启写 LaunchAgents；截图、全局热键暂缺 |
| Android | ✅ 支持侧载 | 单 webview 架构，debug 签名 APK 可直接安装；硬件返回键会退出应用，密码管理/下载面板/更新检查不可用（已知限制） |
| iOS | ⏸️ 暂停 | 移动端架构已就绪，配置签名 Secrets 后可启用 |
| HarmonyOS | ❌ | Tauri 暂不支持，需独立 ArkTS 工程 |

用户数据目录（设置 / 书签 / 历史 / 下载记录 / debug.log）：

- Windows：`%USERPROFILE%\AppData\LocalLow\Trawl`（含 `webview-data` WebView2 缓存、`state.json` 会话、`debug.log`）
- macOS：`~/Library/Application Support/Trawl`
- Linux：`~/.local/share/Trawl`（遵循 XDG）

## 技术架构

```
桌面：主窗口（纯原生窗口，无系统 UI）
 ├─ "ui" webview        —— dist/index.html：标签条 + 工具栏 + 书签栏
 ├─ "tab-*" webviews    —— 每个标签页一个网页 webview，Rust 管理位置与可见性（懒创建）
 ├─ "warm-*" / "overlay-*" —— 地址栏建议、菜单等浮层（启动预热 / 按需创建）
 └─ 托盘图标            —— 关闭窗口默认驻留，左键恢复、右键菜单（打开 / 退出）

移动端：单 webview
 └─ "main" webview —— mobile.html 主页 + 导航跳转 + 注入浮层
```

### 硬约束（改代码前必读）

1. **`Window::add_child` / `Webview::close()` 只能在「创建线程」调用**——在主线程调用是
   `run_on_main_thread` 自己等自己，整个窗口假死。统一走 `spawn_create` / `close_webview_later`。
2. **不要在同一语句里重复 `lock()` 同一个 `Mutex`**（临时量存活到语句结束，会自锁）。
3. **`emit_to` 会对目标 webview 执行 `eval`**——状态推送统一走 `push_state()` 队列（节流落盘）。
4. **chrome 与页面是不同原生图层**——溢出内容区的 DOM 会被页面 webview 压住，这类 UI 必须走浮层。
5. **新建 / 显示 webview 会抢焦点**——预热浮层显示后要 `set_focus(ui)` + `emit_to("ui", "refocus")` 还焦点。
6. **标签 webview 首次加载完成前保持隐藏**（`ready_webviews`），底色用 `.background_color()` 跟主题走，
   否则会黑屏闪烁。
7. **本地资源地址必须走 `tauri_origin()`**——Windows/Android 是 `http://tauri.localhost/`，
   macOS/Linux 是 `tauri://localhost/`。硬编码前者会导致 macOS 全部本地页面加载失败
   （早期启动白屏就是这个原因），本地页面 URL 统一用 `versioned_url()` 构造。
8. **平台专属 API 必须 `#[cfg]` 门控**——Win32（热键 / DPAPI / GDI 截图）、winreg 等只在
   `#[cfg(windows)]` 内使用；非 Windows 目标提供无害降级实现。
9. **刷新/导航时隐藏页面 webview 防黑帧**——`on_page_load(Started)` 时把 http 页面从
   `ready_webviews` 移除并 hide，`Finished` 时重新 insert + show_active_tab。刷新期间露出下层
   chrome 主题底色，避免 WebView2 重载黑帧。注意标签标题由 `on_document_title_changed` 管理，
   不要按 url 是否 trawl:// 跳过（时序竞争会卡在旧标题），按标题本身判断内部页即可。
10. **浮层 HTML 背景不要用 `transparent`**——WebView2 不支持真透明，会渲染成白；配 padding 会露白边。
    浮层卡片要么铺满 webview，要么背景与卡片同色。
11. **打开内容的入口语义**——首页按钮 `navigate` 覆盖当前标签；书签栏/书签下拉 `navigate_new_tab`
    新开标签；地址栏输入 `navigate` 覆盖当前标签。别混用。

## 本地构建

```bash
cd src-tauri
cargo check               # 快速类型检查
cargo test                # 单元测试（18 个）
cargo build               # 调试版 → target/debug/trawl(.exe)
npx tauri build           # 发行版 + 安装包（target/release/bundle/）
```

Android 交叉检查（不链接、无需 NDK）：`cargo check --target aarch64-linux-android`。

## GitHub Actions 云端构建

推送 `v*` 标签（或手动 workflow_dispatch）触发完整构建（`.github/workflows/release.yml`）；
main 分支 push 只跑快速检查（`.github/workflows/ci.yml`，Windows / macOS / Linux 三平台
`cargo check` + `cargo test`），避免重复构建与产物上传竞态。

| 平台 | 产物 |
|------|------|
| Windows | `.msi` + `.exe`（NSIS，含安装器图标）+ 便携版 zip |
| macOS | Apple Silicon `aarch64.dmg` + Intel `x64.dmg` |
| Android | `aarch64` APK（debug 签名可直接侧载；配置 `ANDROID_KEYSTORE` 等 Secrets 后走正式签名） |

移动端架构说明：Tauri 移动端只有**单 webview**，桌面「主窗口 + chrome webview + 每标签一个 webview」
的 API 不可用。`lib.rs` 按 `#[cfg(mobile)]` 分出独立入口：整个应用就是一个 webview，`mobile.html`
是主页，导航时整个 webview 跳转 URL，注入脚本提供后退/主页浮层（remote 上下文经 capability
仅放行 `mob_report` / `mob_home` 命令）。

发版步骤：

```bash
git push origin main
git tag v0.10.9 && git push origin v0.10.9  # 只有 tag 会触发 Release 构建
# 构建完成后 Release 为草稿态，检查产物后在网页/API 上转正式（make_latest）
```

签名（可选，不配置也能出包）：macOS 公证配 `APPLE_CERTIFICATE` 等 Secrets（未配置时 ad-hoc 签名，
**首次打开需右键 → 打开绕过 Gatekeeper**）；Windows 配 Azure Trusted Signing 四个 `AZURE_*`
Secrets；Android 配 `ANDROID_KEYSTORE` / `ANDROID_KEY_ALIAS` / `ANDROID_KEY_PASSWORD` /
`ANDROID_KEYSTORE_PASSWORD` 后出正式签名包，否则为 debug 签名。
