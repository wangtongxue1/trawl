# Chrome 风格重做真机验证报告（2026-12-09）

## 结论

本轮已把 fa72615 的静态预览修复落到真实运行时路径，重新构建了 `src-tauri/target/release/trawl.exe`，并用新 exe 的 WebView2 CDP 端点完成四条目标路径的真机点击/输入验证。用户仍需看到新 exe 才能感知变化：本机原 `trawl.exe` 时间为 2026/12/8 14:24:03，本轮重建后为 2026/12/9 13:11:10；根目录 `修复版-trawl.exe` 未覆盖。

## 根因

1. **上一轮没有更新用户实际运行的二进制。** fa72615 提交的是 `dist` 与 Rust 源码，并生成了 `evidence/ui-regression-*.png` 静态预览截图；`src-tauri/target/release/trawl.exe` 仍停留在 2026/12/8 14:24:03。用户继续打开旧 exe，当然“和之前一样”。
2. **上一轮证据不是真机。** `evidence/ui-regression-preview.html` 是用 Chrome headless 加载的复现页，`evidence/ui-regression-hotfix-2026-12-09.md` 也明确写“未启动完整 GUI 做真实点击回放”。静态截图只能证明样式意图，不能证明 WebView2 浮层调用链。
3. **书签菜单浮层生命周期仍有真实缺陷。** 书签栏“其他标签”确实通过 `showFolderMenu → openBmFolderPop → openCtxMenuAt → open_ctxmenu` 走原生浮层，但子文件夹点击后会创建新的 `ctx` 浮层；Rust 的 `Transient` 关闭语义会把同类型旧层及后代一起清掉，导致“只打开当前一层”和子层动作存在被竞态关闭的风险。
4. **关闭命令不够精确。** 上一轮把 chrome 端 `closeContextMenuOnly()` 改成无参数 `close_overlay()`，实际语义变成“关闭栈顶”，不是“只关书签菜单”；`ctxmenu.html` 的 Esc 也固定关 `ctx` 类型，和书签菜单新层类型不一致。
5. **搜索建议仍可能产生空白大框。** `open_quickbar_inner` 把初始高度下限设为 120px，而 `resize_overlay` 的内容高度下限是 56px，内容少时初始窗口仍可先出现一段空白。
6. **确认框样式未全量同步。** fa72615 只改了 `dist/tablist.html`；书签管理面板实际由 `dist/overlay.html` 渲染，其确认框仍是深色小弹窗，导致用户看到的叠层与预览不一致。

## 本轮实际改动

| 文件 | 改动 |
| --- | --- |
| `src-tauri/src/lib.rs` | 新增 `bookmark-menu` 浮层生命周期：打开前清掉其它浮层，单击菜单项/子菜单只清理该书签菜单链；`ctxmenu_pick` 同时兼容 `bookmark-menu` 与 `ctx`；书签菜单宽度上限放宽到 320px；地址栏建议初始最小高度从 120px 降到 56px。 |
| `dist/ctxmenu.html` | 书签菜单图标增加圆圈色标，分隔线与文件夹图标细化；`isBookmarkMenu` 固定识别书签模式，Esc 按真实浮层类型关闭。 |
| `dist/renderer.js` | `closeContextMenuOnly()` 改为关闭栈顶浮层，避免只关 `ctx` 而漏掉书签菜单层。 |
| `dist/quickbar.html` | 建议列表增加 omnibox 风格半透明圆角卡片、分类标签配色。 |
| `dist/overlay.html` | 书签管理面板的确认框同步为浅色主题、380px 居中卡片、灰遮罩。 |
| `evidence/chrome-style-cdp-launch.ps1` | 以带 WebView2 调试端口的方式启动新构建 exe。 |
| `evidence/chrome-style-cdp.mjs` | 通过 CDP 枚举真机浮层、执行 DOM 操作、读取布局并截图。 |
| 本报告及 `evidence/chrome-style-real-*.png` | 真机验证截图与过程记录。 |

未改动：`package.json` 与 `src-tauri/tauri.conf.json` 版本仍为 `0.11.4`，按“暂时不推送、不发版”要求处理；根目录 `修复版-trawl.exe` 未覆盖；原有未跟踪文件未删除。

## Chrome 对照点

| 场景 | Chrome 行为 | 本轮真机结果 |
| --- | --- | --- |
| 书签栏文件夹菜单 | 锚定按钮下方小型下拉，约 220–320px，最大高度约 480px，内部滚动，图标/名称/箭头/分隔线/hover/阴影，无整窗灰遮罩 | “其他标签”菜单实测 240×480px，57 项，标题“其他标签 62”，`scrollHeight=2015 / clientHeight=478`，圆角 16px、阴影生效；截图见 `chrome-style-real-01-bookmark-menu.png`。 |
| 地址栏建议 | omnibox 下方紧贴地址栏，卡片化、分类标签、键盘上下选择、Enter 导航、Esc 关闭、内容少自适应 | 最近访问 6 项时 258.8px；输入 `DeepSeek` 后 4 项时 194.8px；方向键后第 0 项出现 `.on` 高亮；分类标签显示“书签”。截图见 `chrome-style-real-03-suggest-filtered.png`、`chrome-style-real-04-suggest-keyboard.png`。 |
| 标签管理面板 | 独立紧凑面板，不与书签菜单/确认框叠层；打开模态前关闭其它浮层 | 真机面板标题“标签列表”，1212×632px，2 张标签卡，确认框隐藏；截图见 `chrome-style-real-05-tablist-panel.png`。再次打开书签管理面板会关闭书签菜单，截图见 `chrome-style-real-09-modal-closes-menu.png`。 |
| 新建文件夹确认框 | 只有确认框带灰遮罩，360–420px 居中 | 真机确认框 380×148.8px，遮罩 `rgba(15,22,30,0.45)`，标题“新建文件夹（在当前目录下）”；截图见 `chrome-style-real-07-new-folder-dialog.png`。取消后 `hidden=true`、`display=none`、`DialogHost.depth=0`；截图见 `chrome-style-real-08-dialog-cancel-clean.png`。 |
| 关闭语义 | Esc/点击外部/选择菜单项只关最上层 | 书签菜单 Esc 后 CDP 目标列表不再有 `ctxmenu.html`；CDP 命令因目标自身销毁而超时，这是关闭生效的证据而不是验证失败。 |

## 真机截图路径

- `evidence/chrome-style-real-00-baseline.png`：新 exe 主窗口基线。
- `evidence/chrome-style-real-01-bookmark-open.png`：点击“其他标签”后的主窗口。
- `evidence/chrome-style-real-01-bookmark-menu.png`：真机书签下拉浮层。
- `evidence/chrome-style-real-02-suggest-empty.png`：地址栏获得焦点。
- `evidence/chrome-style-real-02-suggest-card.png`：最近访问建议卡片。
- `evidence/chrome-style-real-03-suggest-filtered.png`：输入 `DeepSeek` 后的自适应建议卡片。
- `evidence/chrome-style-real-04-suggest-keyboard.png`：方向键选中高亮。
- `evidence/chrome-style-real-05-tablist-panel.png`：标签管理面板。
- `evidence/chrome-style-real-06-bookmarks-panel.png`：书签管理面板。
- `evidence/chrome-style-real-07-new-folder-dialog.png`：新建文件夹确认框。
- `evidence/chrome-style-real-08-dialog-cancel-clean.png`：取消后遮罩与对话框清理。
- `evidence/chrome-style-real-09-modal-closes-menu.png`：打开书签管理面板后书签菜单被清理。

以上全部由新构建 exe 的 WebView2 CDP 端点 `http://127.0.0.1:9227` 截图，不是 `evidence/ui-regression-preview.html` 静态复现。

## 验证命令结果

| 命令 | 结果 |
| --- | --- |
| `git diff --check` | 通过 |
| `node --check dist/renderer.js` | 通过 |
| `node --check dist/dialog-host.js` | 通过 |
| `node --check evidence/chrome-style-cdp.mjs` | 通过 |
| `cargo check --manifest-path src-tauri/Cargo.toml --all-targets` | 通过 |
| `cargo test --manifest-path src-tauri/Cargo.toml --release` | 24 个测试全部通过，0 失败 |
| `npx tauri build --no-binary-patching --ci` | 通过；生成 `src-tauri/target/release/trawl.exe` 与 `src-tauri/target/release/bundle/nsis/Trawl_0.11.4_x64-setup.exe` |
| `powershell -NoProfile -ExecutionPolicy Bypass -File evidence/chrome-style-cdp-launch.ps1` | 通过；新 exe PID 38348，CDP 返回 `index.html?v=0.11.4` |
| `node evidence/chrome-style-cdp.mjs list` | 通过；枚举到主窗口及真机浮层 target |

构建产物：

- `src-tauri/target/release/trawl.exe`：17,589,248 字节，2026/12/9 13:11:10。
- `src-tauri/target/release/bundle/nsis/Trawl_0.11.4_x64-setup.exe`：3,917,417 字节，2026/12/9 13:11:10。
- 根目录 `修复版-trawl.exe`：17,299,968 字节，2026/12/8 10:34:28，未覆盖。

## 未解决项

- 未推送、未发版，也未更新版本号；等待小C看过真机截图后再决定。
- 本机已有安装版/快捷方式若指向其它路径，仍需把新 exe 或新安装包替换到用户实际启动位置；本报告只保证仓库内 `src-tauri/target/release/trawl.exe` 是新的。
- CDP 调试端口通过启动脚本临时注入 `WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS`，不改变发布版默认参数。
- Esc 验证中 CDP `Input.dispatchKeyEvent` 因目标浮层被销毁而超时；已通过 CDP target 列表消失确认关闭生效，但没有生成“关闭后浮层本身”的截图。
