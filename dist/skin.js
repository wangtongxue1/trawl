/*!
 * Trawl Skin Engine v2.0
 * 皮肤持久化 + 跨窗口同步。纯前端，不依赖 Tauri IPC。
 *
 * 重要：皮肤只决定视觉风格（圆角 / 配色倾向 / 字体 / 光效），
 * 明暗由已有「主题」切换（data-theme）独立控制，皮肤不再锁定或改写主题。
 *
 * 存储：localStorage['trawl-skin']
 * 同步：同源 WebView 共享 localStorage，storage 事件跨窗口广播
 * 回滚：删除各页面引入本文件的 <script> 行即回到默认 grid（终端网格）
 */
(function () {
  'use strict';

  var KEY = 'trawl-skin';
  var LIST = [
    'aurora', 'fluent', 'arc', 'ink', 'grid',
    'safari', 'notion', 'linear', 'carbon', 'vscode',
    'github', 'nord', 'dracula'
  ];

  // 每套皮肤的标志强调色 [浅色值, 深色值]：皮肤统一接管背景 + 强调色 + 卡片 + 字体，
  // 让换肤在首页一眼可见（不再由独立的 data-accent 割裂控制）。
  var SKIN_ACCENT = {
    aurora:  ['#14b8a6', '#2dd4bf'],
    fluent:  ['#64748b', '#94a3b8'],
    arc:     ['#a78bfa', '#c4b5fd'],
    ink:     ['#374151', '#9ca3af'],
    grid:    ['#10b981', '#34d399'],
    safari:  ['#3b9ae1', '#60a5fa'],
    notion:  ['#a8a29e', '#d6d3d1'],
    linear:  ['#5e6ad2', '#818cf8'],
    carbon:  ['#64748b', '#94a3b8'],
    vscode:  ['#3b82f6', '#60a5fa'],
    github:  ['#57606a', '#8b949e'],
    nord:    ['#88c0d0', '#8fbcbb'],
    dracula: ['#bd93f9', '#caa9fa']
  };

  // 皮肤对应的 accent 名：写回 trawl-accent 让 applyTheme() 也读到皮肤色（双保险）
  var SKIN_ACCENT_NAME = {
    aurora: 'teal', fluent: 'blue', arc: 'purple', ink: 'green', grid: 'green',
    safari: 'blue', notion: 'lime', linear: 'indigo', carbon: 'blue',
    vscode: 'blue', github: 'blue', nord: 'teal', dracula: 'purple'
  };

  function valid(s) { return LIST.indexOf(s) >= 0 ? s : 'grid'; }

  function read() {
    try { return valid(localStorage.getItem(KEY) || 'grid'); }
    catch (e) { return 'grid'; }
  }

  /** 按当前主题把皮肤标志色写入内联变量（内联优先级高于 :root[data-accent]） */
  function syncAccent() {
    var s = valid(document.documentElement.dataset.skin || 'grid');
    var pair = SKIN_ACCENT[s] || SKIN_ACCENT.grid;
    var dark = false;
    try { dark = document.documentElement.dataset.theme === 'dark'; } catch (e) {}
    try {
      document.documentElement.style.setProperty('--accent', pair[dark ? 1 : 0]);
      document.documentElement.style.setProperty('--accent-deep', pair[dark ? 1 : 0]);
      // 同步 data-accent 属性，让依赖 [data-accent] 选择器的旧规则也一致
      var an = SKIN_ACCENT_NAME[s] || 'green';
      if (document.documentElement.dataset.accent !== an) document.documentElement.dataset.accent = an;
    } catch (e) {}
  }

  /** 应用皮肤到当前文档：设置 data-skin + 该皮肤的标志强调色，不碰 data-theme。 */
  function apply(s) {
    s = valid(s);
    var root = document.documentElement;
    if (root.dataset.skin !== s) root.dataset.skin = s;
    syncAccent();

    try {
      window.dispatchEvent(new CustomEvent('trawl-skin-applied', {
        detail: { skin: s }
      }));
    } catch (e) {}

    return s;
  }

  /** 设置皮肤：写 localStorage + 立即应用（其他窗口由 storage 事件同步） */
  function set(s) {
    s = valid(s);
    try {
      localStorage.setItem(KEY, s);
      // 强调色跟随皮肤持久化：避免 applyTheme() 从旧的 trawl-accent 读回割裂的颜色
      var an = SKIN_ACCENT_NAME[s] || 'green';
      localStorage.setItem('trawl-accent', an);
    } catch (e) {}
    return apply(s);
  }

  // 尽早应用，避免首屏闪烁（脚本在 head、theme.css 之后加载）
  apply(read());

  // 主题（明/暗）切换时重算强调色，保证深色下标志色提亮可读
  try {
    new MutationObserver(function () { syncAccent(); }).observe(document.documentElement, {
      attributes: true, attributeFilter: ['data-theme']
    });
  } catch (e) {}

  // 跨窗口同步：任一窗口改皮肤，其余窗口实时跟随
  try {
    window.addEventListener('storage', function (e) {
      if (e.key === KEY) apply(e.newValue || 'grid');
    });
  } catch (e) {}

  window.TrawlSkin = {
    get: read,
    set: set,
    apply: apply,
    list: LIST
  };
})();
