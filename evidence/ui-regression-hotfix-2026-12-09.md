# UI 回归热修复报告（2026-12-09）

## 结论

已基于 `v0.11.2` 的 `ec1c360` 在当前工作树完成本地热修复并提交，未推送、未开 PR、未覆盖旧安装包。修复目标是恢复 Chrome 风格的浮层层级：书签栏文件夹菜单重新成为锚定按钮下方的小型下拉菜单，标签管理面板不与菜单或确认框叠加，只有确认框显示灰遮罩。

## 提交

- 提交：`823f98edcb1c545f1e4c91bc5c6319d889d01e29`（短哈希 `823f98e`）
- 提交说明：`fix: restore chrome-style overlay layering`
- 基线：`ec1c3603a838f83f15e82f74369e3f6c7d8ed52a`（`main` / `v0.11.2`，已发布但 Release 为 draft）
- 状态：本地 `main` 领先 `origin/main` 1 个提交；未执行 `git push`。

## 改动文件

| 文件 | 修复内容 |
| --- | --- |
| `src-tauri/src/lib.rs` | `OverlayLifetime` 增加 `closes_existing`；模态浮层打开时先关闭全部现有浮层；`ctx` 书签菜单宽度限制为 200–280px、高度上限 480px；`resize_overlay` 高度上限 480px；窗口 resize 时避免无意义的 `set_bounds`；移除预热浮层隐藏分支，避免关闭后残留。 |
| `dist/ctxmenu.html` | 书签菜单不再铺满整个浮层 webview；恢复圆角、边框、阴影和内部滚动，最大高度 480px。 |
| `dist/renderer.js` | 新增 `closeTopOverlay()`；Esc/外部点击按最上层语义关闭；菜单打开时阻止确认框背景叠加；确认框打开前关闭触发它的菜单；书签菜单锚定宽度调整为 240px。 |
| `dist/dialog-host.js` | 修复对话框栈的 keydown 监听生命周期：嵌套对话框关闭后只保留最上层的键盘陷阱；顺手修正 `danger` 选项缩进。 |
| `dist/tablist.html` | 确认框改为 360px 居中卡片，改用主题变量，避免深色硬编码和过大尺寸。 |
| `evidence/ui-regression-preview.html` | 修复前/修复后/确认框的可视化复现页面。 |
| `evidence/cdp-shot.mjs`、`evidence/cdp-eval.mjs` | 通过本地 CDP 驱动预览页面并执行截图脚本。 |
| `evidence/ui-regression-before.png`、`evidence/ui-regression-after.png`、`evidence/ui-regression-dialog-after.png` | 修复前后及确认框截图。 |

## 根因与修复说明

1. `ctxmenu.html` 的书签模式曾把菜单容器设为 `100vw/100vh`、移除边框和阴影，导致“其他标签”表现为巨型白色列表。`create_popup` 又只按内容行数估算高度，旧逻辑上限 520px 且宽度未夹紧，容易覆盖内容区。
2. `OverlayRegistry` 重构后，模态浮层（如标签管理面板）与 `ctx` 瞬时菜单可同时存在于栈中，且打开新浮层只关闭同 kind 的旧浮层，导致面板与菜单互相叠加。现在模态/瞬时浮层打开时先清空现有浮层栈，确保同一时刻只保留一个清晰层级。
3. 确认框由 `DialogHost` 管理，但触发菜单仍留在背景；现在 `askBox()` 在打开确认框前只关闭触发它的 `ctx` 菜单，确认框成为唯一带灰遮罩的层。
4. `DialogHost` 每次打开都重复注册同一个 `trap` 监听，关闭任一层就移除监听，嵌套场景下会把其余层的键盘语义一起清掉。现在仅在栈为空时移除，且 `closeTopOverlay()` 保证 Esc 只关闭当前最上层。
5. 预热浮层在过去以 `hide()` 关闭，重新打开可能复用旧容器和旧尺寸；现在关闭时统一销毁，尺寸与位置由注册表和 `constrain_popup_rect` 重新计算。

## 验证结果

| 验证项 | 结果 |
| --- | --- |
| JS 语法检查：`node --check dist/renderer.js` | 通过 |
| JS 语法检查：`node --check dist/dialog-host.js` | 通过 |
| HTML 内联脚本检查：`ctxmenu.html` / `tablist.html` / `index.html` | 通过（分别 2 / 3 / 4 个内联脚本） |
| CDP 辅助脚本语法检查：`cdp-shot.mjs` / `cdp-eval.mjs` | 通过 |
| `cargo check --manifest-path src-tauri/Cargo.toml --all-targets` | 通过（首次发现 `tauri::Rect` 不支持 `PartialEq`，已改为比较 `position` 与 `size` 后复跑通过） |
| `cargo test --manifest-path src-tauri/Cargo.toml --release` | 通过；24 个测试全部通过，0 失败 |
| `git diff --cached --check` | 通过 |

截图路径：

- `evidence/ui-regression-before.png`：模拟用户反馈中的巨型白色菜单覆盖标签管理面板。
- `evidence/ui-regression-after.png`：修复后书签菜单锚定在书签按钮下方，约 240px 宽、最高 480px，带圆角/阴影/分隔线/hover/滚动条，标签面板不再叠在下面。
- `evidence/ui-regression-dialog-after.png`：确认框 360px 居中，仅它显示灰遮罩；背景面板无菜单叠加。

截图方式：使用本机 Chrome 138 headless + CDP 加载 `evidence/ui-regression-preview.html` 后截图。该页面按实际 CSS/交互语义复现了浮层关系，不等同于 Tauri/WebView2 实机运行截图；本轮未启动完整 GUI 做真实点击回放。

## 未解决项

- 未做 Tauri/WebView2 真实 GUI 的端到端手工回归；截图为 CDP 静态复现，仅用于验证尺寸、层级、遮罩和视觉结构。
- 未发布新版安装包，也未把 draft Release 转为正式发布；`v0.11.2` 的公开发布状态仍需单独处理。
- 工作区中存在本次热修复前已存在的未跟踪文件（如 `chrome-audit-evidence.txt`、旧 evidence 脚本和 `修复版-trawl.exe`），未纳入本次提交，也未删除或覆盖。

## 发版结果（2026-12-09 最终）

- `v0.11.4` 已在本地提交：`849cfcb chore: release v0.11.4`；其前两个修复提交为 `fa72615 fix: restore chrome-style overlay layering` 和 `05621e0 fix: fit address bar suggestions to content`。
- 远端 `main` 先通过 GitHub API 更新到 `849cfcbc1ba06b8509de942034e62a8e11e381e4`（当时 `git` 直连 `github.com` 被连接重置），随后用 `HTTP/1.1` 推送文档提交，最终远端 `main` 与本地同为 `dbbeb9a6954cd349ad1b346cb873ae1f7f2bcc7a`；远端 tag `v0.11.4` 仍指向 `849cfcbc1ba06b8509de942034e62a8e11e381e4`。
- Release workflow `Release Trawl` 运行 `48199631188` 已成功完成：Windows 与 macOS 两个 job 均通过。
- `v0.11.4` 已从 draft 发布为 public Release：`https://github.com/wangtongxue1/trawl/releases/tag/v0.11.4`，`draft=false`、`prerelease=false`。
- 公开 releases API 可见 4 个产物：`Trawl_0.11.4_x64-setup.exe`、`Trawl-0.11.4-windows-x64-portable.zip`、`Trawl_0.11.4_x64.dmg`、`Trawl_0.11.4_aarch64.dmg`。
- 旧版本 `v0.11.2`、`v0.11.3` 的 draft Release 未改动；旧安装包未覆盖；未创建 PR。
- 发版排查期间曾临时修改系统 `hosts` 文件以测试 GitHub IP，已恢复原内容并删除临时备份，最终系统文件无残留修改。
