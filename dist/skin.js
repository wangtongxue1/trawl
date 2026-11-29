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

  function valid(s) { return LIST.indexOf(s) >= 0 ? s : 'grid'; }

  function read() {
    try { return valid(localStorage.getItem(KEY) || 'grid'); }
    catch (e) { return 'grid'; }
  }

  /** 应用皮肤到当前文档：只设置 data-skin，不碰 data-theme。 */
  function apply(s) {
    s = valid(s);
    var root = document.documentElement;
    if (root.dataset.skin !== s) root.dataset.skin = s;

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
    try { localStorage.setItem(KEY, s); } catch (e) {}
    return apply(s);
  }

  // 尽早应用，避免首屏闪烁（脚本在 head、theme.css 之后加载）
  apply(read());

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
