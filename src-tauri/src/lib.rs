//! Trawl 元搜浏览器 —— 应用逻辑库（Windows / macOS 桌面）
//! 架构：主窗口（纯窗口，无 UI）+ "ui" webview（标签条/工具栏）+ 每个标签页一个远程 webview
//! 默认主页与搜索：元宝搜索 https://so.qq.com


//! Trawl 元搜浏览器 —— 仿 Zen / Tabbit 的个人浏览器
//! 架构：主窗口（纯窗口，无 UI）+ "ui" webview（标签条/工具栏）+ 每个标签页一个远程 webview
//! 默认主页与搜索：元宝搜索 https://so.qq.com
//! v0.4：
//!   - 热键仅在窗口聚焦时注册（不再抢占系统 Ctrl+T / Ctrl+F）
//!   - 事件只发给 "ui"，不再往每个远程页面 eval
//!   - 拦截 target=_blank / window.open，转为新标签页
//!   - 标签页懒创建（会话恢复不再一次性开满 webview）
//!   - 浮层 webview 按面板实际尺寸创建，不再整窗遮挡页面
//!   - 地址栏建议改为独立浮层（原先被页面 webview 压住不可见）
//!   - 下载记录、页内缩放、加载状态

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Mutex;
use http::header::HeaderValue;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{
    webview::{DownloadEvent, NewWindowResponse, PageLoadEvent, WebviewBuilder},
    AppHandle, Emitter, LogicalPosition, LogicalSize, Manager, RunEvent, State, Webview, WebviewUrl,
    WindowBuilder, WebviewWindowBuilder,
};
#[cfg(desktop)]
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons};

const HOME_URL: &str = "https://so.qq.com";
const STATE_FILE: &str = "state.json";
const SETTINGS_FILE: &str = "settings.json";
const BOOKMARKS_FILE: &str = "bookmarks.json";
const BOOKMARK_FOLDERS_FILE: &str = "bookmark_folders.json";
const HISTORY_FILE: &str = "history.json";
const EXTENSIONS_FILE: &str = "extensions.json";
const PASSWORDS_FILE: &str = "passwords.json";
const HISTORY_CAP: usize = 1000;
const DOWNLOAD_CAP: usize = 60;
const DEBUG_LOG_MAX: u64 = 512 * 1024;
const CHROME_LABEL: &str = "ui";

/// 关闭确认插件放行的窗口关闭（用户在确认框里点了「全部关闭」）
static CLOSE_BYPASS: AtomicBool = AtomicBool::new(false);
/// 关闭到托盘的轻提示只显示一次，避免每次关窗都打扰
static TRAY_HINT_SHOWN: AtomicBool = AtomicBool::new(false);

// ==================== 数据模型 ====================

#[derive(Clone)]
struct Tab {
    id: String,
    workspace_id: String,
    url: String,
    title: String,
    pinned: bool,
    folder_id: Option<String>,
    /// 无痕标签不写历史、不写下载记录，关闭窗口后也不进入会话恢复
    incognito: bool,
    /// 页面是否正在加载（Started=true / Finished=false）
    loading: bool,
    /// 页面缩放比例
    zoom: f64,
}

/// 下载记录（用于工具栏徽标与下载面板）
#[derive(Clone, Serialize, Deserialize)]
struct DownloadInfo {
    url: String,
    /// started | paused | done | failed
    state: String,
    path: String,
    /// 已下载字节数（后端接管下载后实时更新）
    #[serde(default)]
    received: u64,
    /// 总字节数（0 = 服务器未给出）
    #[serde(default)]
    total: u64,
    ts: u64,
    /// 下载任务唯一 id（取消/重试按 id 定位，解决同 URL 并发互相覆盖）。
    /// 老状态文件无此字段，反序列化时补空串。
    #[serde(default)]
    id: String,
    /// 失败原因分类（成功/进行中为空串）：超时 / 连接失败 / 需要登录 /
    /// 客户端错误 / 服务器错误 / 写盘失败 / 内容不完整 / 未知错误 / 已取消。
    /// 老状态文件无此字段，反序列化时补空串。
    #[serde(default)]
    error: String,
    /// 最近一次采样的下载速度（字节/秒），0 表示暂无数据
    #[serde(default)]
    speed_bps: u64,
    /// 预计剩余秒数，0 表示无法估算
    #[serde(default)]
    eta_secs: u64,
}

/// 通用右键菜单项（标签页 / 书签栏 / 工作区共用同一个浮层）
#[derive(Clone, Serialize, Deserialize)]
struct CtxMenuItem {
    label: String,
    /// 显示在右侧的快捷键提示，可为空
    #[serde(default)]
    key: String,
    /// 分隔线（此时 label/key 无意义）
    #[serde(default)]
    sep: bool,
    /// 前端回传的动作标识；点击后原样 emit 给 chrome，由 renderer.js 分发
    action: String,
    /// 是否禁用（灰显不可点）
    #[serde(default)]
    disabled: bool,
    /// 书签菜单：站点首字母色块文字（Edge 风格 favicon 位），普通菜单为空
    #[serde(default)]
    icon: String,
    /// 书签菜单：'folder'=子文件夹(带 chevron) / 'bookmark'=书签 / 空=普通菜单
    #[serde(default)]
    kind: String,
    /// 是否为此菜单的标题行（不可点击）
    #[serde(default)]
    header: bool,
}

/// 当前浮层（find / history / bookmarks / palette / downloads / quickbar）
#[derive(Clone)]
struct OverlayState {
    label: String,
    kind: String,
    x: f64,
    y: f64,
    w: f64,
    height: f64,
    generation: u64,
    focus_owner: Option<String>,
}

/// 浮层生命周期策略：同类型替换、异类型共存、父级打开时关闭子级。
#[derive(Clone, Copy)]
enum OverlayLifetime {
    Modal,
    Transient,
    Inline,
    Nested,
    BookmarkMenu,
}

impl OverlayLifetime {
    fn for_kind(kind: &str) -> Self {
        match kind {
            "find" | "site" | "history" | "bookmarks" | "palette" | "downloads" | "tablist"
            | "brandpanel" => Self::Modal,
            "ctx" => Self::Transient,
            "bookmark-menu" => Self::BookmarkMenu,
            "quickbar" | "menu" => Self::Inline,
            _ => Self::Nested,
        }
    }

    fn closes_descendants(self) -> bool {
        matches!(self, Self::Modal | Self::Transient)
    }

    fn closes_existing(self) -> bool {
        matches!(self, Self::Modal | Self::Transient | Self::BookmarkMenu)
    }
}

/// 按 kind/label 管理浮层栈、generation 和父子关系。
#[derive(Default)]
struct OverlayRegistry {
    stack: Vec<OverlayState>,
    next_generation: u64,
}

impl OverlayRegistry {
    fn by_label(&self, label: &str) -> Option<&OverlayState> {
        self.stack.iter().find(|item| item.label == label)
    }

    fn by_kind(&self, kind: &str) -> Option<&OverlayState> {
        self.stack.iter().rev().find(|item| item.kind == kind)
    }

    fn next_generation(&mut self) -> u64 {
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        self.next_generation
    }

    fn is_current(&self, label: &str, generation: u64) -> bool {
        self.by_label(label)
            .is_some_and(|item| item.generation == generation)
    }

    fn register(&mut self, item: OverlayState) {
        self.stack.retain(|existing| existing.label != item.label);
        self.stack.push(item);
    }

    fn clear(&mut self) -> Vec<OverlayState> {
        std::mem::take(&mut self.stack)
    }
}

struct Workspace {
    id: String,
    name: String,
    icon: String,
}

struct Folder {
    id: String,
    name: String,
    workspace_id: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct Bookmark {
    url: String,
    title: String,
    /// 所属文件夹路径（"/" 分隔，根书签为空串）。老数据无此字段时默认空，向后兼容
    #[serde(default)]
    folder: String,
    /// 同一文件夹内的排序序号；老数据默认 0，前端按标题兜底
    #[serde(default)]
    order: usize,
}

#[derive(Clone, Serialize, Deserialize)]
struct HistoryEntry {
    url: String,
    title: String,
    ts: u64,
}

#[derive(Clone, Serialize, Deserialize)]
struct SearchEngine {
    name: String,
    template: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Settings {
    engines: Vec<SearchEngine>,
    default_engine: String,
    theme: String,      // dark | light
    accent: String,     // purple | blue | green | orange
    newtab: String,     // internal（内页）| yuanbao（直接打开元宝搜索）
    auto_hide_sidebar: bool,
    // 竖直标签栏：false=顶部横向（夸克默认） true=左侧纵向（Tabbit 风格）
    #[serde(default)]
    vertical_tabs: bool,
    // 注意：历史版本前端写成 showBookmarkBar（少了 s），这里用 alias 兼容，避免老配置文件失效
    #[serde(default = "default_true", alias = "showBookmarkBar")]
    show_bookmarks_bar: bool,
    /// 新标签页内页是否显示时钟
    #[serde(default = "default_true")]
    show_clock: bool,
    /// 新标签页内页是否显示常用网站
    #[serde(default = "default_true")]
    show_shortcuts: bool,
    /// 界面密度：standard（标准）| compact（紧凑）
    #[serde(default = "default_density")]
    density: String,
    /// 新建标签页插入位置：end（末尾）| after（当前标签之后）
    #[serde(default = "default_new_tab_position")]
    new_tab_position: String,
    /// 一次性迁移标记：老配置首次加载时把默认引擎设为元宝搜索（之后不再覆盖用户选择）
    #[serde(default)]
    engine_migrated_v2: bool,
    /// 标签栏右侧的「标签列表」按钮是否显示
    #[serde(default = "default_true")]
    show_tablist_btn: bool,
    /// 启动行为：restore（恢复上次会话）| newtab（打开新标签页）
    #[serde(default = "default_startup")]
    startup: String,
    /// 新标签页背景：plain | gray | gradient | dark
    #[serde(default = "default_newtab_bg")]
    newtab_bg: String,
    /// 地址栏自动补全：关闭后只有输入时才给建议
    #[serde(default = "default_true")]
    autocomplete: bool,
    /// 关闭标签页后激活哪个：right（右侧）| left（左侧）| newtab（新标签页）
    #[serde(default = "default_close_behavior")]
    close_tab_behavior: String,
    /// 主页按钮打开的内页 / 网址
    #[serde(default = "default_homepage")]
    homepage: String,
    /// 界面字号百分比：90 / 100 / 110 / 120
    #[serde(default = "default_font_size")]
    font_size: i32,
    /// 减少界面动效（关闭过渡与动画）
    #[serde(default)]
    reduce_motion: bool,
    /// 高对比度：加深边框与次要文字，方便弱视用户
    #[serde(default)]
    high_contrast: bool,
    /// 开机自动启动（写 HKCU Run 项）
    #[serde(default)]
    autostart: bool,
    /// 工具栏「扩展程序」按钮是否显示
    #[serde(default = "default_true")]
    show_ext_btn: bool,
    /// 工具栏「历史记录」按钮是否显示
    #[serde(default = "default_true")]
    show_history_btn: bool,
    /// 工具栏「下载」按钮是否显示（true 时常驻，下载中有徽标）
    #[serde(default = "default_true")]
    show_dl_btn: bool,
    /// 点击关闭按钮的行为：tray（最小化到任务栏托盘，默认）| exit（完全关闭）
    #[serde(default = "default_close_action")]
    close_action: String,
    /// 已选择「以后再说」的更新版本号，避免每次启动都提醒
    #[serde(default)]
    update_skipped: String,
    /// 自定义下载目录（绝对路径）。为空表示使用系统「下载」文件夹。
    #[serde(default)]
    download_dir: String,
    /// 密码验证有效期（秒）：0=每次输入密码都要重新验证，60/300/900 等为可复用时间窗。
    #[serde(default = "default_password_verify_ttl")]
    password_verify_ttl: u64,
    /// 密码站点匹配策略：exact=精确 host；subdomains=父域含子域。
    #[serde(default = "default_password_site_match")]
    password_site_match: String,
    /// 本地站点权限规则：host -> 每个功能 allow/ask/block。
    /// 当前只做本地配置与 UI，不接管 WebView2 内核弹窗。
    #[serde(default = "default_site_permissions")]
    site_permissions: std::collections::HashMap<String, std::collections::HashMap<String, String>>,
}

fn default_site_permissions() -> std::collections::HashMap<String, std::collections::HashMap<String, String>> {
    std::collections::HashMap::new()
}

fn default_close_action() -> String { "tray".into() }

fn default_newtab_url(settings: &Settings) -> String {
    // 「新建标签页打开内容」设置统一决定兜底页：internal=内置新标签页，
    // 其余（直接打开元宝搜索）才用 HOME_URL。关掉最后一个标签也走这里，
    // 绝不能在用户没改设置时落到第三方搜索引擎页面。
    if settings.newtab == "internal" {
        "trawl://newtab".to_string()
    } else {
        HOME_URL.to_string()
    }
}

fn default_true() -> bool { true }
fn default_density() -> String { "standard".into() }
fn default_new_tab_position() -> String { "end".into() }
fn default_startup() -> String { "restore".into() }
fn default_newtab_bg() -> String { "plain".into() }
fn default_close_behavior() -> String { "right".into() }
fn default_homepage() -> String { "trawl://newtab".into() }
fn default_font_size() -> i32 { 100 }
fn default_password_verify_ttl() -> u64 { 300 }

fn default_password_site_match() -> String { "exact".to_string() }

impl Default for Settings {
    fn default() -> Self {
        Settings {
            engines: vec![
                SearchEngine { name: "元宝搜索".into(), template: "https://so.qq.com/isearch?query={query}".into() },
                SearchEngine { name: "Bing".into(), template: "https://www.bing.com/search?q={query}".into() },
                SearchEngine { name: "搜狗搜索".into(), template: "https://www.sogou.com/web?query={query}".into() },
                SearchEngine { name: "百度".into(), template: "https://www.baidu.com/s?wd={query}".into() },
                SearchEngine { name: "Google".into(), template: "https://www.google.com/search?q={query}".into() },
            ],
            default_engine: "元宝搜索".into(),
            theme: "light".into(),
            accent: "green".into(),
            newtab: "internal".into(),
            auto_hide_sidebar: false,
            vertical_tabs: false,
            show_bookmarks_bar: true,
            show_clock: true,
            show_shortcuts: true,
            density: default_density(),
            new_tab_position: default_new_tab_position(),
            engine_migrated_v2: true,
            show_tablist_btn: true,
            startup: default_startup(),
            newtab_bg: default_newtab_bg(),
            autocomplete: true,
            close_tab_behavior: default_close_behavior(),
            homepage: default_homepage(),
            font_size: default_font_size(),
            reduce_motion: false,
            high_contrast: false,
            autostart: false,
            show_ext_btn: true,
            show_history_btn: true,
            show_dl_btn: true,
            close_action: default_close_action(),
            update_skipped: String::new(),
            download_dir: String::new(),
            password_verify_ttl: default_password_verify_ttl(),
            password_site_match: default_password_site_match(),
            site_permissions: default_site_permissions(),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct ExtensionItem {
    /// 扩展标识（内置扩展用固定 id，本地扩展用目录名）
    id: String,
    name: String,
    version: String,
    desc: String,
    enabled: bool,
    /// 内置插件：随浏览器提供，不可移除
    builtin: bool,
    /// 本地未打包扩展登记的目录（内置扩展为空）
    path: String,
    /// 插件配置（扩展页「配置」面板保存的键值，如关闭确认的阈值）
    #[serde(default)]
    cfg: serde_json::Map<String, serde_json::Value>,
}

impl Default for ExtensionItem {
    fn default() -> Self {
        ExtensionItem {
            id: String::new(),
            name: String::new(),
            version: "1.0.0".into(),
            desc: String::new(),
            enabled: true,
            builtin: false,
            path: String::new(),
            cfg: Default::default(),
        }
    }
}

/// 读取某个内置插件的开关与配置
fn builtin_ext(id: &str) -> Option<ExtensionItem> {
    load_json_list::<ExtensionItem>(EXTENSIONS_FILE)
        .unwrap_or_else(default_extensions)
        .into_iter()
        .find(|x| x.id == id)
}

/// 内置插件清单：首次打开扩展页时写盘，之后以 extensions.json 为准
fn default_extensions() -> Vec<ExtensionItem> {
    vec![
        ExtensionItem {
            id: "trawl-translate".into(),
            name: "网页翻译".into(),
            version: "1.2.0".into(),
            desc: "地址栏「文A」按钮或菜单「翻译此页」一键整页翻译，支持中英日韩；目标语言与打开方式在「配置」里调整。".into(),
            enabled: true,
            builtin: true,
            path: String::new(),
            cfg: Default::default(),
        },
        ExtensionItem {
            id: "trawl-close-guard".into(),
            name: "关闭确认".into(),
            version: "1.0.1".into(),
            desc: "关闭窗口且标签数达到阈值（可在「配置」里调整）时先弹确认框，避免误关整组标签。".into(),
            enabled: true,
            builtin: true,
            path: String::new(),
            cfg: Default::default(),
        },
        ExtensionItem {
            id: "trawl-reading".into(),
            name: "阅读模式".into(),
            version: "1.0.0".into(),
            desc: "菜单「阅读模式」抽取正文、去掉广告与侧栏，适合长文阅读；再点一次退出。".into(),
            enabled: false,
            builtin: true,
            path: String::new(),
            cfg: Default::default(),
        },
        ExtensionItem {
            id: "trawl-shortlink".into(),
            name: "链接净化".into(),
            version: "1.0.3".into(),
            desc: "复制网址时自动去掉 utm、spm 等跟踪参数（可在「配置」里保留 from/ref 来源参数）。".into(),
            enabled: true,
            builtin: true,
            path: String::new(),
            cfg: Default::default(),
        },
    ]
}

#[derive(Clone, Serialize)]
#[allow(non_snake_case)]
struct TabInfo {
    id: String,
    workspaceId: String,
    url: String,
    title: String,
    pinned: bool,
    folderId: Option<String>,
    loading: bool,
    zoom: f64,
}

#[derive(Clone, Serialize)]
#[allow(non_snake_case)]
struct FolderInfo {
    id: String,
    name: String,
    workspaceId: String,
}

#[derive(Clone, Serialize)]
struct WsInfo {
    id: String,
    name: String,
    icon: String,
}

#[derive(Clone, Serialize)]
#[allow(non_snake_case)]
struct StatePayload {
    tabs: Vec<TabInfo>,
    activeTab: Option<String>,
    workspaces: Vec<WsInfo>,
    activeWorkspace: String,
    glanceOpen: bool,
    split: Option<Vec<String>>,
    splitVertical: bool,
    folders: Vec<FolderInfo>,
    bookmarks: Vec<Bookmark>,
    /// 书签文件夹路径列表（含空文件夹），"/" 分隔。前端据此画文件夹树
    bookmarkFolders: Vec<String>,
    settings: Settings,
    downloading: usize,
}

#[derive(Serialize, Deserialize)]
struct SavedTab {
    url: String,
    workspace_id: String,
    title: String,
    #[serde(default)]
    pinned: bool,
    #[serde(default)]
    folder_id: Option<String>,
    #[serde(default)]
    incognito: bool,
}

#[derive(Serialize, Deserialize)]
struct SavedFolder {
    id: String,
    name: String,
    workspace_id: String,
}

#[derive(Serialize, Deserialize)]
struct SavedState {
    workspaces: Vec<SavedWorkspace>,
    active_workspace: String,
    tabs: Vec<SavedTab>,
    #[serde(default)]
    folders: Vec<SavedFolder>,
    active_tab_index: Option<usize>,
    /// 下载历史（重启后保留已完成/失败记录；进行中的恢复为已中断）
    #[serde(default)]
    downloads: Vec<DownloadInfo>,
}

#[derive(Serialize, Deserialize)]
struct SavedWorkspace {
    id: String,
    name: String,
    icon: String,
}

struct AppState {
    tabs: Mutex<Vec<Tab>>,
    /// 无痕窗口里的标签 id；只在当前进程内有效，不写入会话
    incognito_tabs: Mutex<std::collections::HashSet<String>>,
    workspaces: Mutex<Vec<Workspace>>,
    active_tab: Mutex<Option<String>>,
    active_workspace: Mutex<String>,
    layout: Mutex<(f64, f64, f64, f64)>,
    split: Mutex<Option<(String, String)>>,
    split_vertical: Mutex<bool>, // false=左右分屏 true=上下分屏
    split_ratio: Mutex<f64>,     // 分屏比例（0.2-0.8）
    glance: Mutex<Option<String>>,
    folders: Mutex<Vec<Folder>>,
    bookmarks: Mutex<Vec<Bookmark>>,
    /// 书签文件夹路径（"/" 分隔），独立于书签存在以支持空文件夹
    bookmark_folders: Mutex<Vec<String>>,
    /// 每个标签 webview 上次设置的 bounds，避免重复 set_bounds 造成页面闪一下
    bounds_cache: Mutex<std::collections::HashMap<String, tauri::Rect>>,
    history: Mutex<Vec<HistoryEntry>>,
    downloads: Mutex<Vec<DownloadInfo>>,
    overlay: Mutex<OverlayRegistry>,
    /// 通用右键菜单（ctxmenu.html）当前要显示的项
    ctx_items: Mutex<Vec<CtxMenuItem>>,
    /// 上次落盘时间，用于把高频状态变化节流成「最多每 2 秒写一次」
    last_save: Mutex<Option<Instant>>,
    settings: Mutex<Settings>,
    /// 处于阅读模式的标签（label -> true），再点一次退出并刷新页面
    reader_tabs: Mutex<HashMap<String, bool>>,
    /// 已完成首次加载（至少触发过一次页面加载完成事件）的 webview。
    /// 新建的标签 webview 要等这个标记才显示——否则会先闪一帧
    /// WebView2 默认底色（黑屏闪烁的来源），再被页面内容覆盖。
    ready_webviews: Mutex<std::collections::HashSet<String>>,
    /// 标签 webview 的 LRU 顺序（label，队首最久未用、队尾最近使用）。
    /// 用于限制同时存活的 WebView2 渲染进程数：标签开多了会内存暴涨卡死，
    /// 超过上限时回收最久未用的非活动标签 webview（tab 数据保留，切回时懒补建）。
    webview_lru: Mutex<Vec<String>>,
    /// 当前实际处于显示状态的 webview label。show_active_tab 用它避免对
    /// 已显示/已隐藏的 webview 重复调用 show()/hide()——WebView2 子 webview
    /// 的高频 hide/show 会触发重绘与焦点抖动，表现为黑屏 + 鼠标卡顿。
    visible_webviews: Mutex<std::collections::HashSet<String>>,
    /// 下载取消令牌：下载 id -> 取消标志。download_cancel 置位，下载线程在读取循环里轮询退出
    cancel_tokens: Mutex<HashMap<String, std::sync::Arc<AtomicBool>>>,
    /// 下载暂停令牌：id -> 暂停标志。置位后下载线程在读取循环里挂起，不关闭连接。
    pause_tokens: Mutex<HashMap<String, std::sync::Arc<AtomicBool>>>,
    /// 最近关闭的普通标签 (url, title)，最多 20 条，供「重新打开已关闭标签」弹栈使用
    closed_tabs: Mutex<Vec<(String, String)>>,
    pw_sessions: Mutex<HashMap<String, (String, u64)>>,
    /// 最近一次本机身份验证通过的时间戳（秒）。保留给可选的本机验证命令使用。
    pw_verified_at: Mutex<u64>,
    /// 当前页内查找词，用于校验远程页回传的查找结果
    find_query: Mutex<String>,
}

impl Default for AppState {
    fn default() -> Self {
        AppState {
            tabs: Mutex::new(Vec::new()),
            incognito_tabs: Mutex::new(std::collections::HashSet::new()),
            workspaces: Mutex::new(Vec::new()),
            active_tab: Mutex::new(None),
            active_workspace: Mutex::new(String::new()),
            layout: Mutex::new((0.0, 0.0, 800.0, 600.0)),
            split: Mutex::new(None),
            split_vertical: Mutex::new(false),
            split_ratio: Mutex::new(0.5),
            glance: Mutex::new(None),
            folders: Mutex::new(Vec::new()),
            bookmarks: Mutex::new(Vec::new()),
            bookmark_folders: Mutex::new(Vec::new()),
            bounds_cache: Mutex::new(std::collections::HashMap::new()),
            history: Mutex::new(Vec::new()),
            downloads: Mutex::new(Vec::new()),
            overlay: Mutex::new(OverlayRegistry::default()),
            ctx_items: Mutex::new(Vec::new()),
            last_save: Mutex::new(None),
            settings: Mutex::new(Settings::default()),
            reader_tabs: Mutex::new(HashMap::new()),
            ready_webviews: Mutex::new(std::collections::HashSet::new()),
            webview_lru: Mutex::new(Vec::new()),
            visible_webviews: Mutex::new(std::collections::HashSet::new()),
            cancel_tokens: Mutex::new(HashMap::new()),
            pause_tokens: Mutex::new(HashMap::new()),
            closed_tabs: Mutex::new(Vec::new()),
            pw_sessions: Mutex::new(HashMap::new()),
            pw_verified_at: Mutex::new(0),
            find_query: Mutex::new(String::new()),
        }
    }
}

// ==================== 工具函数 ====================

fn gen_id(prefix: &str) -> String {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{}-{}-{:x}", prefix, ts, std::process::id())
}

fn now_ts() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn pw_password_fingerprint(password: &str) -> String {
    let digest = sha256_digest(password.as_bytes());
    let mut fingerprint = String::with_capacity(digest.len() * 2);
    for byte in digest.iter() {
        let hex = b"0123456789abcdef";
        fingerprint.push(hex[(byte >> 4) as usize] as char);
        fingerprint.push(hex[(byte & 0x0f) as usize] as char);
    }
    fingerprint
}

fn sha256_digest(bytes: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98,0x71374491,0xb5c0fbcf,0xe9b5dba5,0x3956c25b,0x59f111f1,0x923f82a4,0xab1c5ed5,
        0xd807aa98,0x12835b01,0x243185be,0x550c7dc3,0x72be5d74,0x80deb1fe,0x9bdc06a7,0xc19bf174,
        0xe49b69c1,0xefbe4786,0x0fc19dc6,0x240ca1cc,0x2de92c6f,0x4a7484aa,0x5cb0a9dc,0x76f988da,
        0x983e5152,0xa831c66d,0xb00327c8,0xbf597fc7,0xc6e00bf3,0xd5a79147,0x06ca6351,0x14292967,
        0x27b70a85,0x2e1b2138,0x4d2c6dfc,0x53380d13,0x650a7354,0x766a0abb,0x81c2c92e,0x92722c85,
        0xa2bfe8a1,0xa81a664b,0xc24b8b70,0xc76c51a3,0xd192e819,0xd6990624,0xf40e3585,0x106aa070,
        0x19a4c116,0x1e376c08,0x2748774c,0x34b0bcb5,0x391c0cb3,0x4ed8aa4a,0x5b9cca4f,0x682e6ff3,
        0x748f82ee,0x78a5636f,0x84c87814,0x8cc70208,0x90befffa,0xa4506ceb,0xbef9a3f7,0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667,0xbb67ae85,0x3c6ef372,0xa54ff53a,0x510e527f,0x9b05688c,0x1f83d9ab,0x5be0cd19,
    ];
    let bit_len = (bytes.len() as u64).wrapping_mul(8);
    let mut message = bytes.to_vec();
    message.push(0x80);
    while message.len() % 64 != 56 { message.push(0); }
    message.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in message.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, part) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([part[0], part[1], part[2], part[3]]);
        }
        for i in 16..64 {
            let s0 = w[i-15].rotate_right(7) ^ w[i-15].rotate_right(18) ^ (w[i-15] >> 3);
            let s1 = w[i-2].rotate_right(17) ^ w[i-2].rotate_right(19) ^ (w[i-2] >> 10);
            w[i] = w[i-16].wrapping_add(s0).wrapping_add(w[i-7]).wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) =
            (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g; g = f; f = e; e = d.wrapping_add(t1);
            d = c; c = b; b = a; a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a); h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c); h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e); h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g); h[7] = h[7].wrapping_add(hh);
    }
    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i*4..i*4+4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// 最近一次验证是否在有效期内。用于让“显示 / 复制 / 编辑 / 安全检查”等
/// 敏感操作共享一次本机身份验证，避免每次点击都重复弹系统验证框。
fn pw_recently_verified(app: &AppHandle) -> bool {
    let state = app.state::<AppState>();
    let ttl = state.settings
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .password_verify_ttl;
    if ttl == 0 { return false; }
    let verified_at = state
        .pw_verified_at
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .to_owned();
    now_ts().checked_sub(verified_at).unwrap_or(u64::MAX) <= ttl
}

fn pw_issue_session(app: &AppHandle, purpose: &str) -> String {
    let state = app.state::<AppState>();
    let mut sessions = state.pw_sessions.lock().unwrap_or_else(|e| e.into_inner());
    let current = now_ts();
    let ttl = state.settings
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .password_verify_ttl;
    sessions.retain(|_, (_, issued)| current.checked_sub(*issued).unwrap_or(u64::MAX) <= ttl);
    let token = gen_id(&format!("pw-{}", purpose));
    sessions.insert(token.clone(), (purpose.to_string(), current));
    token
}

fn pw_consume_session(app: &AppHandle, purpose: &str, token: &str) -> Result<(), String> {
    let state = app.state::<AppState>();
    let ttl = state.settings
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .password_verify_ttl;
    if ttl == 0 { return Err("需要重新验证本机身份".to_string()); }
    let now = now_ts();
    let (valid, remaining) = {
        let mut sessions = state.pw_sessions.lock().unwrap_or_else(|e| e.into_inner());
        sessions.retain(|_, (_, issued)| now.checked_sub(*issued).unwrap_or(u64::MAX) <= ttl);
        let valid = sessions
            .get(token)
            .filter(|(issued_for, issued)| issued_for == purpose && now.checked_sub(*issued).unwrap_or(u64::MAX) <= ttl)
            .is_some()
        ;
        let remaining = sessions.len();
        (valid, remaining)
    };
    if !valid { return Err("需要重新验证本机身份".to_string()); }
    state.pw_sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(token);
    if remaining > 1 {
        let mut sessions = state.pw_sessions.lock().unwrap_or_else(|e| e.into_inner());
        sessions.retain(|_, (issued_for, _)| issued_for != purpose);
    }
    Ok(())
}

fn pw_site_matches_policy(credential_site: &str, host: &str, policy: &str) -> bool {
    let ch = pw_host_of(credential_site).to_lowercase();
    if ch.is_empty() || host.is_empty() { return false; }
    if ch == host { return true; }
    if policy == "subdomains" { return host.ends_with(&format!(".{}", ch)); }
    false
}

fn data_root() -> PathBuf {
    // Windows：%USERPROFILE%\AppData\LocalLow\Trawl（沿用历史位置）
    // macOS：~/Library/Application Support/Trawl
    #[cfg(windows)]
    let base = std::env::var("USERPROFILE")
        .map(|h| PathBuf::from(h).join("AppData").join("LocalLow").join("Trawl"))
        .unwrap_or_else(|_| std::env::temp_dir().join("com.trawl.browser"));
    #[cfg(target_os = "macos")]
    let base = std::env::var("HOME")
        .map(|h| PathBuf::from(h).join("Library").join("Application Support").join("Trawl"))
        .unwrap_or_else(|_| std::env::temp_dir().join("com.trawl.browser"));
    let _ = std::fs::create_dir_all(&base);
    base
}

fn webview_data_dir() -> PathBuf {
    data_root().join("webview-data")
}

/// 无痕窗口使用独立且随机关闭即删除的 WebView2 数据目录，避免 Cookie/登录态与正常窗口共享。
#[cfg(desktop)]
fn incognito_data_dir(label: &str) -> PathBuf {
    let root = std::env::temp_dir()
        .join("trawl-incognito")
        .join(label);
    let _ = std::fs::create_dir_all(&root);
    root
}

/// 注：WebView2 的 additional_browser_args 保持 wry 默认值，不额外注入第三方
/// Chromium flag（微软官方明确警告生产环境勿用未文档的 flag，如
/// --renderer-process-limit，可能随时失效/导致崩溃）。内存治理改用生命周期策略。

fn tauri_origin() -> &'static str {
    if cfg!(windows) {
        "http://tauri.localhost/"
    } else {
        "tauri://localhost/"
    }
}

/// 只给内置页面补 CSP 头；远程标签页使用网站自己的 CSP，不受这里影响。
/// 当前内置页大量使用内联 <script>/<style>，所以保留 'unsafe-inline'；
/// 外部脚本、对象、基础 URL、表单提交则严格限制在本地资源。
fn apply_internal_csp(request: &http::Request<Vec<u8>>, response: &mut http::Response<std::borrow::Cow<'static, [u8]>>) {
    let uri = request.uri();
    let is_internal = match uri.scheme_str() {
        Some("tauri") => true,
        // Windows 内置页走 http://tauri.localhost/，绝不拦截任意远程 http(s) 资源。
        Some("http") => uri.host() == Some("tauri.localhost"),
        _ => false,
    };
    if !is_internal { return; }
    let policy = "default-src 'self' tauri: asset: http://asset.localhost ipc: http://ipc.localhost; script-src 'self' 'unsafe-inline' tauri: asset: http://asset.localhost ipc: http://ipc.localhost; style-src 'self' 'unsafe-inline'; img-src 'self' tauri: asset: http://asset.localhost data: https: http:; font-src 'self' tauri: asset: http://asset.localhost data:; connect-src 'self' ipc: http://ipc.localhost; media-src 'self' tauri: asset: http://asset.localhost data:; frame-src 'self' tauri: asset: http://asset.localhost; object-src 'none'; base-uri 'self'; form-action 'self'";
    if let Ok(value) = HeaderValue::from_str(policy) {
        response.headers_mut().insert("Content-Security-Policy", value);
    }
}

/// 本地页面 URL 带版本号：WebView2 会把 tauri.localhost 资源持久缓存到磁盘，
/// 升级 exe 后旧 HTML 会被缓存复活（表现为「改了没生效」）。带 ?v= 后每次发版 URL 变化，绕开缓存。
fn versioned_url(path: &str) -> String {
    let sep = if path.contains('?') { '&' } else { '?' };
    format!("{}{}{}v={}", tauri_origin(), path, sep, env!("CARGO_PKG_VERSION"))
}

fn encode_query(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

fn looks_like_host(s: &str) -> bool {
    if s.is_empty() || s.chars().any(|c| c.is_whitespace()) {
        return false;
    }
    if s.starts_with("localhost") {
        return true;
    }
    let host = s.split(['/', ':', '?', '#']).next().unwrap_or("");
    if host.split('.').count() == 4 && host.split('.').all(|p| p.parse::<u8>().is_ok()) {
        return true;
    }
    host.contains('.')
        && !host.ends_with('.')
        && host.chars().all(|c| c.is_alphanumeric() || c == '-' || c == '.')
}

fn resolve_input(input: &str, settings: &Settings) -> String {
    let s = input.trim();
    if s.is_empty() {
        return HOME_URL.to_string();
    }
    if s.starts_with("http://") || s.starts_with("https://") || s.starts_with("trawl://") {
        return s.to_string();
    }
    if looks_like_host(s) {
        return format!("https://{}", s);
    }
    let engine = settings
        .engines
        .iter()
        .find(|e| e.name == settings.default_engine)
        .or_else(|| settings.engines.first());
    let q = encode_query(s);
    // 兜底：引擎列表被外部改空 / 模板被清空时不能崩，落到元宝搜索
    let Some(engine) = engine else {
        return format!("https://so.qq.com/isearch?query={}", q);
    };
    if engine.template.is_empty() {
        return format!("https://so.qq.com/isearch?query={}", q);
    }
    if engine.template.contains("{query}") {
        engine.template.replace("{query}", &q)
    } else if engine.template.contains("%s") {
        engine.template.replace("%s", &q)
    } else if engine.template.contains("{q}") {
        engine.template.replace("{q}", &q)
    } else {
        format!("{}{}", engine.template, q)
    }
}

#[cfg(desktop)]
fn content_bounds(state: &AppState) -> tauri::Rect {
    let (x, y, w, h) = *state.layout.lock().unwrap_or_else(|e| e.into_inner());
    tauri::Rect {
        position: LogicalPosition::new(x, y).into(),
        size: LogicalSize::new(w, h).into(),
    }
}

fn payload_of(state: &AppState) -> StatePayload {
    let tabs = state
        .tabs
        .lock()
        .unwrap()
        .iter()
        .map(|t| TabInfo {
            id: t.id.clone(),
            workspaceId: t.workspace_id.clone(),
            url: t.url.clone(),
            title: t.title.clone(),
            pinned: t.pinned,
            folderId: t.folder_id.clone(),
            loading: t.loading,
            zoom: t.zoom,
        })
        .collect();
    let workspaces = state
        .workspaces
        .lock()
        .unwrap()
        .iter()
        .map(|w| WsInfo {
            id: w.id.clone(),
            name: w.name.clone(),
            icon: w.icon.clone(),
        })
        .collect();
    let folders = state
        .folders
        .lock()
        .unwrap()
        .iter()
        .map(|f| FolderInfo {
            id: f.id.clone(),
            name: f.name.clone(),
            workspaceId: f.workspace_id.clone(),
        })
        .collect();
    let downloading = state
        .downloads
        .lock()
        .unwrap()
        .iter()
        .filter(|d| d.state == "started" || d.state == "paused")
        .count();
    StatePayload {
        tabs,
        activeTab: state.active_tab.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        workspaces,
        activeWorkspace: state.active_workspace.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        glanceOpen: state.glance.lock().unwrap_or_else(|e| e.into_inner()).is_some(),
        split: state
            .split
            .lock()
            .unwrap()
            .as_ref()
            .map(|(a, b)| vec![a.clone(), b.clone()]),
        splitVertical: *state.split_vertical.lock().unwrap_or_else(|e| e.into_inner()),
        folders,
        bookmarks: state.bookmarks.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        bookmarkFolders: state.bookmark_folders.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        settings: state.settings.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        downloading,
    }
}

/// 只推给 chrome（"ui"）webview。
/// 不能再用 app.emit：它会把 payload eval 进每一个标签页 webview，
/// 等于把书签/设置塞进任意远程页面的 JS 环境，同时每次推送 N 次 eval。
/// 状态推送队列。
///
/// 为什么不能直接 emit：
/// `emit_to` 会对目标 webview 执行 `eval`，而 eval 要等主线程跑脚本。
/// 一旦在「主线程回调里」推状态（on_page_load / on_document_title_changed /
/// Ready 里创建 webview 期间），就会自己等自己 → 整个窗口卡死（Responding=False）。
/// 这里改成：调用方只投递信号，由独立线程顺序推送，并合并积压请求。
static STATE_TX: std::sync::OnceLock<std::sync::mpsc::Sender<()>> = std::sync::OnceLock::new();

fn start_state_worker(app: AppHandle) {
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    if STATE_TX.set(tx).is_err() {
        return;
    }
    std::thread::spawn(move || {
        while rx.recv().is_ok() {
            // 合并积压：一次导航可能触发 3~4 次 push，只推最后一版快照
            while rx.try_recv().is_ok() {}
            let state = app.state::<AppState>();
            // 广播给所有 webview：chrome 渲染标签栏，新标签页等内页也要实时跟随设置/数据变化
            let _ = app.emit_to(CHROME_LABEL, "state", payload_of(&state));
            drop(state);

            // 高频状态变化（跳转、标题变化）节流落盘，异常退出也不丢会话
            let need_save = {
                let st = app.state::<AppState>();
                let mut last = st.last_save.lock().unwrap_or_else(|e| e.into_inner());
                match *last {
                    Some(t) if t.elapsed() < Duration::from_secs(2) => false,
                    _ => {
                        *last = Some(Instant::now());
                        true
                    }
                }
            };
            if need_save {
                save_state(&app);
            }
        }
    });
}

fn push_state(_app: &AppHandle) {
    if let Some(tx) = STATE_TX.get() {
        let _ = tx.send(());
    }
}

/// 系统通知：下载完成/失败时提醒（失败不影响主流程）
#[cfg(desktop)]
fn notify_download(app: &AppHandle, title: &str, body: &str) {
    use tauri_plugin_notification::NotificationExt;
    let _ = app
        .notification()
        .builder()
        .title(title)
        .body(body)
        .show();
}

#[cfg(desktop)]
fn notify_status(app: &AppHandle, title: &str, body: &str) {
    debug_log(&format!("{}：{}", title, body));
    notify_download(app, title, body);
}

/// 下载目录：优先用设置里的自定义绝对路径，否则回退系统「下载」文件夹。
#[cfg(desktop)]
fn effective_download_dir(app: &AppHandle) -> PathBuf {
    let custom = app
        .state::<AppState>()
        .settings
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .download_dir
        .clone();
    if !custom.trim().is_empty() {
        let path = PathBuf::from(custom.trim());
        if path.is_absolute() && path.is_dir() {
            return path;
        }
    }
    app.path()
        .download_dir()
        .unwrap_or_else(|_| std::env::temp_dir())
}

// ==================== 后端接管下载 ====================

/// 目标路径若已存在则生成 "名字 (1).ext" 风格的新路径
#[cfg(desktop)]
fn unique_download_path(dest: &std::path::Path) -> std::path::PathBuf {
    use std::path::Path;
    if !dest.exists() {
        return dest.to_path_buf();
    }
    let dir = dest.parent().unwrap_or(Path::new(".")).to_path_buf();
    let stem = dest
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "download".into());
    let ext = dest
        .extension()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    for n in 1..1000u32 {
        let name = if ext.is_empty() {
            format!("{stem} ({n})")
        } else {
            format!("{stem} ({n}).{ext}")
        };
        let p = dir.join(name);
        if !p.exists() {
            return p;
        }
    }
    dir.join(format!("{stem}-{}.bin", now_ts()))
}

/// 后端线程下载：实时更新 DownloadInfo 并推送进度（裸 GET，不附加 Cookie/Referer）
#[cfg(desktop)]
fn spawn_download(app: AppHandle, url: String, dest: std::path::PathBuf, resume_from: u64) {
    std::thread::spawn(move || {
        // 续传时沿用原文件（不生成 (1) 副本）；新下载才去重
        let dest = if resume_from > 0 && dest.exists() { dest.clone() } else { unique_download_path(&dest) };
        // 每个任务独立 id 与取消令牌：进度/失败都按 id 定位，同 URL 并发互不覆盖
        let id = gen_id("dl");
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let pause = std::sync::Arc::new(AtomicBool::new(false));
        {
            let st = app.state::<AppState>();
            st.cancel_tokens.lock().unwrap_or_else(|e| e.into_inner()).insert(id.clone(), cancel.clone());
            st.pause_tokens.lock().unwrap_or_else(|e| e.into_inner()).insert(id.clone(), pause.clone());
            let mut list = st.downloads.lock().unwrap_or_else(|e| e.into_inner());
            list.push(DownloadInfo {
                url: url.clone(),
                state: "started".into(),
                path: dest.display().to_string(),
                received: resume_from,
                total: 0,
                ts: now_ts(),
                id: id.clone(),
                error: String::new(),
                speed_bps: 0,
                eta_secs: 0,
            });
            if list.len() > DOWNLOAD_CAP {
                let excess = list.len() - DOWNLOAD_CAP;
                list.drain(0..excess);
            }
        }
        push_state(&app);

        // 按 id 定位记录（不再按 url 反查），避免同 URL 并发下载互相覆盖
        let mark = |app: &AppHandle, state: &str, received: u64, total: u64, path: &std::path::Path, speed_bps: u64, eta_secs: u64| {
            let st = app.state::<AppState>();
            let mut list = st.downloads.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(d) = list.iter_mut().find(|d| d.id == id) {
                // 暂停中的进度写回不能把状态翻回 started，否则 UI 显示"进行中"但进度冻结
                if !(d.state == "paused" && state == "started") {
                    d.state = state.into();
                }
                d.received = received;
                d.total = total;
                d.path = path.display().to_string();
                d.ts = now_ts();
                d.speed_bps = speed_bps;
                d.eta_secs = eta_secs;
            }
        };
        // 中断收口：保留半成品文件与已下载字节，标为可重试；用于暂停/慢网络/连接被断开
        let interrupt = |app: &AppHandle, reason: &str, path: &std::path::Path, received: u64, total: u64| {
            {
                let st = app.state::<AppState>();
                if let Some(d) = st.downloads.lock().unwrap_or_else(|e| e.into_inner()).iter_mut().find(|d| d.id == id) {
                    d.state = "failed".into();
                    d.error = format!("{}，可重试继续", reason);
                    d.received = received;
                    d.total = total;
                    d.path = path.display().to_string();
                    d.ts = now_ts();
                }
                st.cancel_tokens.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                st.pause_tokens.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
            }
            debug_log(&format!("下载中断 url={} id={} 原因={} 已保留字节={}", safe_url(&url), id, reason, received));
            *app.state::<AppState>().last_save.lock().unwrap_or_else(|e| e.into_inner()) = None;
            push_state(app);
        };
        // 失败收口：清理临时文件、写入错误分类、回收取消令牌、落 debug 日志
        let fail = |app: &AppHandle, reason: &str, path: &std::path::Path| {
            let _ = std::fs::remove_file(path);
            {
                let st = app.state::<AppState>();
                if let Some(d) = st.downloads.lock().unwrap_or_else(|e| e.into_inner()).iter_mut().find(|d| d.id == id) {
                    d.state = if reason == "已取消" { "cancelled" } else { "failed" }.into();
                    d.error = reason.to_string();
                    d.received = 0;
                    d.total = 0;
                    d.path = path.display().to_string();
                    d.ts = now_ts();
                }
                st.cancel_tokens.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
                st.pause_tokens.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
            }
            debug_log(&format!("下载失败 url={} id={} 原因={}", safe_url(&url), id, reason));
            if reason != "已取消" {
                let name = path.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "下载".into());
                notify_download(app, "下载失败", &format!("{}：{}", name, reason));
                let _ = app.emit_to(CHROME_LABEL, "download-toast", serde_json::json!({ "kind": "failed", "name": name, "reason": reason }));
            }
            *app.state::<AppState>().last_save.lock().unwrap_or_else(|e| e.into_inner()) = None;
            push_state(app);
        };

        let client = match reqwest::blocking::Client::builder()
            .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 Edg/131.0.0.0")
            .connect_timeout(std::time::Duration::from_secs(15))
            // 总超时放宽到 6 小时：避免暂停/慢速下载在 30 分钟被误杀；
            // 读取循环另有取消令牌与空闲检测，不会永久卡死
            .timeout(std::time::Duration::from_secs(6 * 3600))
            .redirect(reqwest::redirect::Policy::limited(10))
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                debug_log(&format!("下载失败 url={} id={} 阶段=client.build code=- 原因=未知错误 详情={}", safe_url(&url), id, e));
                return fail(&app, "未知错误", &dest);
            }
        };
        // 从发起下载的标签页会话带上 Cookie / Referer，支持需要登录的直链
        let (cookie_header, referer) = {
            let st = app.state::<AppState>();
            let label = st.active_tab.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let page_url = label.as_ref().and_then(|id| {
                st.tabs.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|t| &t.id == id).map(|t| t.url.clone())
            });
            let wv = label.and_then(|id| app.get_webview(&id));
            let cookies = match (url.parse::<tauri::Url>(), wv) {
                (Ok(u), Some(wv)) => wv.cookies_for_url(u).unwrap_or_default(),
                _ => Vec::new(),
            };
            let header = cookies
                .iter()
                .map(|c| format!("{}={}", c.name(), c.value()))
                .collect::<Vec<_>>()
                .join("; ");
            (header, page_url)
        };
        let mut req = client.get(&url);
        if resume_from > 0 {
            req = req.header("Range", format!("bytes={}-", resume_from));
        }
        if !cookie_header.is_empty() {
            req = req.header("Cookie", cookie_header);
        }
        if let Some(r) = referer {
            if r.starts_with("http://") || r.starts_with("https://") {
                req = req.header("Referer", r);
            }
        }
        let mut resp = match req.send() {
            Ok(r) if r.status().is_success() || r.status().as_u16() == 206 => r,
            Ok(r) => {
                let status = r.status().as_u16();
                let reason = match status {
                    401 | 403 => "需要登录",
                    400..=499 => "客户端错误",
                    500..=599 => "服务器错误",
                    _ => "未知错误",
                };
                debug_log(&format!("下载失败 url={} id={} 阶段=http status={} 原因={}", safe_url(&url), id, status, reason));
                return fail(&app, reason, &dest);
            }
            Err(e) => {
                let reason = if e.is_timeout() { "超时" }
                    else if e.is_connect() { "连接失败" }
                    else { "未知错误" };
                debug_log(&format!("下载失败 url={} id={} 阶段=send code={:?} 原因={}", safe_url(&url), id, e.status(), reason));
                return fail(&app, reason, &dest);
            }
        };
        let partial = resp.status().as_u16() == 206;
        let chunk_len = resp.content_length().unwrap_or(0);
        // 部分内容时 total 要加上已下载部分；服务器忽略 Range（200）时从头开始
        let (total, received_init) = if partial {
            (resume_from.saturating_add(chunk_len), resume_from)
        } else {
            (chunk_len, 0)
        };
        mark(&app, "started", received_init, total, &dest, 0, 0);
        let dl_name = dest.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "下载".into());
        let _ = app.emit_to(CHROME_LABEL, "download-toast", serde_json::json!({ "kind": "started", "name": dl_name, "id": id }));
        // 下载开始就弹出下载面板，像 Edge 那样立刻让用户看到进度
        let _ = app.emit_to(CHROME_LABEL, "open-downloads", serde_json::json!({}));
        push_state(&app);

        let mut file = if partial {
            use std::io::Seek;
            match std::fs::OpenOptions::new().write(true).open(&dest)
                .and_then(|mut f| { f.seek(std::io::SeekFrom::Start(received_init)).map(|_| f) })
            {
                Ok(f) => f,
                Err(e) => {
                    debug_log(&format!("下载失败 url={} id={} 阶段=续传打开 code={} 原因=写盘失败", safe_url(&url), id, e.raw_os_error().unwrap_or(-1)));
                    return fail(&app, "写盘失败", &dest);
                }
            }
        } else {
            match std::fs::File::create(&dest) {
                Ok(f) => f,
                Err(e) => {
                    debug_log(&format!("下载失败 url={} id={} 阶段=File::create code={} 原因=写盘失败", safe_url(&url), id, e.raw_os_error().unwrap_or(-1)));
                    return fail(&app, "写盘失败", &dest);
                }
            }
        };
        use std::io::{Read, Write};
        let mut received: u64 = received_init;
        let mut last_received: u64 = received_init;
        let mut last_emit = std::time::Instant::now();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            // 取消令牌：download_cancel 置位后尽快退出并清理半成品
            if cancel.load(Ordering::Relaxed) {
                debug_log(&format!("下载已取消 url={} id={}", safe_url(&url), id));
                return fail(&app, "已取消", &dest);
            }
            // 暂停：挂起线程但不关闭连接、不删文件，恢复后从当前字节继续（天然断点续传）
            if pause.load(Ordering::Relaxed) {
                std::thread::sleep(std::time::Duration::from_millis(120));
                continue;
            }
            match resp.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if let Err(e) = file.write_all(&buf[..n]) {
                        debug_log(&format!("下载失败 url={} id={} 阶段=write_all code={} 原因=写盘失败", safe_url(&url), id, e.raw_os_error().unwrap_or(-1)));
                        return fail(&app, "写盘失败", &dest);
                    }
                    received += n as u64;
                    if last_emit.elapsed().as_millis() >= 400 {
                        let elapsed = last_emit.elapsed().as_secs_f64();
                        let speed = if elapsed > 0.0 {
                            ((received.saturating_sub(last_received)) as f64 / elapsed) as u64
                        } else { 0 };
                        let eta = if speed > 0 && total > received {
                            ((total - received) / speed) as u64
                        } else { 0 };
                        mark(&app, "started", received, total, &dest, speed, eta);
                        last_received = received;
                        push_state(&app);
                        last_emit = std::time::Instant::now();
                    }
                }
                Err(e) => {
                    let reason = if e.kind() == std::io::ErrorKind::TimedOut { "读取超时" } else { "连接中断" };
                    return interrupt(&app, reason, &dest, received, total);
                }
            }
        }
        let _ = file.flush();
        // total == 0 表示服务器未给出长度（如 chunked），正常读到 EOF 即成功
        if total == 0 || received >= total {
            mark(&app, "done", received, total, &dest, 0, 0);
            app.state::<AppState>().cancel_tokens.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
            app.state::<AppState>().pause_tokens.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        } else {
            return interrupt(&app, "连接中断", &dest, received, total);
        }
        let name = dest.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "下载".into());
        notify_download(&app, "下载完成", &name);
        let _ = app.emit_to(CHROME_LABEL, "download-toast", serde_json::json!({ "kind": "done", "name": name, "id": id }));
        *app.state::<AppState>().last_save.lock().unwrap_or_else(|e| e.into_inner()) = None;
        push_state(&app);
    });
}

// ==================== 历史 / 书签 ====================

fn record_history(state: &AppState, url: &str, title: &str) {
    if url.starts_with("http") {
        let mut h = state.history.lock().unwrap_or_else(|e| e.into_inner());
        if h.last().map(|e| e.url == url).unwrap_or(false) {
            if let Some(e) = h.last_mut() {
                e.title = title.to_string();
                e.ts = now_ts();
            }
        } else {
            h.push(HistoryEntry {
                url: url.to_string(),
                title: title.to_string(),
                ts: now_ts(),
            });
            if h.len() > HISTORY_CAP {
                let excess = h.len() - HISTORY_CAP;
                h.drain(0..excess);
            }
        }
    }
}

fn save_bookmarks(state: &AppState) {
    let bookmarks = state.bookmarks.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Ok(json) = serde_json::to_string(&bookmarks) {
        if let Err(e) = write_atomic(&data_root().join(BOOKMARKS_FILE), &json) { debug_log(&format!("写盘失败: {}", e)); }
    }
}

/// 保存书签文件夹路径列表（独立文件，兼容老数据）
fn save_bookmark_folders(state: &AppState) {
    let folders = state.bookmark_folders.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Ok(json) = serde_json::to_string(&folders) {
        if let Err(e) = write_atomic(&data_root().join(BOOKMARK_FOLDERS_FILE), &json) {
            debug_log(&format!("写书签文件夹失败: {}", e));
        }
    }
}

/// 收集书签 folder 字段里出现过的所有路径（含各级父路径），用于从老数据重建文件夹树
fn folders_from_bookmarks(bookmarks: &[Bookmark]) -> Vec<String> {
    let mut set: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for b in bookmarks {
        if b.folder.is_empty() { continue; }
        let segs: Vec<&str> = b.folder.split('/').filter(|s| !s.is_empty()).collect();
        for i in 1..=segs.len() {
            set.insert(segs[..i].join("/"));
        }
    }
    set.into_iter().collect()
}

fn save_history(state: &AppState) {
    let history = state.history.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Ok(json) = serde_json::to_string(&history) {
        if let Err(e) = write_atomic(&data_root().join(HISTORY_FILE), &json) { debug_log(&format!("写盘失败: {}", e)); }
    }
}

/// 原子写序号：给临时文件名加唯一后缀，避免多线程并发写同一文件时互相踩踏
static WRITE_SEQ: AtomicU32 = AtomicU32::new(0);

/// 原子写：先写同目录唯一临时文件再 rename 覆盖。
/// 直接 fs::write 覆盖时，若进程被杀 / 磁盘满，会留下半截 JSON——下次启动解析失败，
/// 书签、历史、密码、会话会整体丢回默认值。rename 是原子操作，要么旧内容要么新内容。
/// 返回 Result，调用方应处理失败（数据写盘失败必须让用户知道）。
fn write_atomic(path: &std::path::Path, data: &str) -> Result<(), String> {
    let seq = WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp.{}.{}", std::process::id(), seq));
    std::fs::write(&tmp, data).map_err(|e| format!("写临时文件失败 {}: {}", tmp.display(), e))?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        // 不回退到非原子直写——那会留下半截 JSON；删除临时文件并报错
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("原子替换失败 {}: {}", path.display(), e));
    }
    Ok(())
}

/// 数据文件损坏时保留现场：改名为 xxx.json.corrupt-<时间戳>，方便用户/排障找回内容，
/// 而不是被下一次写入直接覆盖掉。
fn backup_corrupt(path: &std::path::Path) {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("data.json")
        .to_string();
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let dst = path.with_file_name(format!("{}.corrupt-{}", name, ts));
    if std::fs::rename(path, &dst).is_ok() {
        debug_log(&format!("数据文件损坏，已备份：{:?}", dst));
    }
}

/// 读 JSON 文本，兼容 BOM 与 UTF-16 编码。
/// 用户用记事本改配置文件是常见操作：记事本「UTF-8」带 BOM、「Unicode」是 UTF-16 LE，
/// 直接按 UTF-8 读会解析失败 → 被当成损坏文件重置，用户数据全丢。
fn read_json_text(path: &std::path::Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    let s = if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        // UTF-8 BOM
        String::from_utf8_lossy(&bytes[3..]).into_owned()
    } else if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xFE {
        // UTF-16 LE（记事本「Unicode」）
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else if bytes.len() >= 2 && bytes[0] == 0xFE && bytes[1] == 0xFF {
        // UTF-16 BE
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(&bytes).into_owned()
    };
    let trimmed = s.trim_start_matches('\u{FEFF}');
    if trimmed.trim().is_empty() { None } else { Some(trimmed.to_string()) }
}

fn load_json_list<T: for<'de> Deserialize<'de>>(file: &str) -> Option<Vec<T>> {
    let path = data_root().join(file);
    let content = read_json_text(&path)?;
    match serde_json::from_str(&content) {
        Ok(v) => Some(v),
        Err(e) => {
            debug_log(&format!("解析 {} 失败：{}", file, e));
            backup_corrupt(&path);
            None
        }
    }
}

// ==================== 核心逻辑 ====================

/// 计算某个标签页当前的显示区域：分屏时按比例取半幅，否则全幅
#[cfg(desktop)]
fn bounds_for_tab(state: &AppState, tab_id: &str, active: &Option<String>) -> tauri::Rect {
    let (x, y, w, h) = *state.layout.lock().unwrap_or_else(|e| e.into_inner());
    let split = state.split.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let vertical = *state.split_vertical.lock().unwrap_or_else(|e| e.into_inner());
    let ratio = state.split_ratio.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let is_left = split.as_ref().map(|(a, _)| a == tab_id).unwrap_or(false);
    let is_right = split.as_ref().map(|(_, b)| b == tab_id).unwrap_or(false);
    let active_in_split = active
        .as_ref()
        .map(|a| split.as_ref().map(|(l, r)| l == a || r == a).unwrap_or(false))
        .unwrap_or(false);
    if active_in_split && (is_left || is_right) {
        if vertical {
            let half = h * ratio;
            if is_left {
                tauri::Rect {
                    position: LogicalPosition::new(x, y).into(),
                    size: LogicalSize::new(w, half).into(),
                }
            } else {
                tauri::Rect {
                    position: LogicalPosition::new(x, y + half).into(),
                    size: LogicalSize::new(w, h - half).into(),
                }
            }
        } else {
            let half = w * ratio;
            if is_left {
                tauri::Rect {
                    position: LogicalPosition::new(x, y).into(),
                    size: LogicalSize::new(half, h).into(),
                }
            } else {
                tauri::Rect {
                    position: LogicalPosition::new(x + half, y).into(),
                    size: LogicalSize::new(w - half, h).into(),
                }
            }
        }
    } else {
        content_bounds(state)
    }
}

#[tauri::command]
fn debug_msg(msg: String) {
    debug_log(&format!("UI: {}", msg));
}

#[tauri::command]
#[cfg(desktop)]
fn emit_shortcut(app: AppHandle, what: String) {
    // 同步命令跑在主线程，直接 emit_to（内部走 eval）会静默丢事件，
    // 必须丢到工作线程发送（与 push_state 的队列线程同理）
    let app2 = app.clone();
    std::thread::spawn(move || {
        let _ = app2.emit_to(CHROME_LABEL, "shortcut", what);
    });
}

/// 日志记录 URL 时去掉查询串与片段，避免把预签名地址/临时令牌写进 debug.log
fn safe_url(url: &str) -> String {
    let s = url.split('#').next().unwrap_or(url);
    s.split('?').next().unwrap_or(s).to_string()
}

fn debug_log(msg: &str) {
    use std::io::Write;
    let file = data_root().join("debug.log");
    // 单文件超过 512KB 就清空重写，避免长期使用后日志无限膨胀
    if let Ok(meta) = std::fs::metadata(&file) {
        if meta.len() > DEBUG_LOG_MAX {
            let _ = std::fs::write(&file, b"");
        }
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(file) {
        let _ = writeln!(f, "[{}] {}", now_ts(), msg);
    }
}

/// 把 "trawl://xxx" 映射到内置资源；其余按外链处理
fn webview_url(url: &str) -> Result<WebviewUrl, String> {
    // 支持 trawl://settings#privacy-clear 之类的深链：hash 转成 ?h= 查询参数
    // 传给 settings.html（内部页通过 versioned_url 做缓存键控，不能直接挂 hash）
    if let Some(rest) = url.strip_prefix("trawl://settings") {
        // 按字符边界跳过开头的 '/'（深链形如 trawl://settings#privacy-clear）。
        // 直接用 &rest[1..] 会在首字符为多字节 UTF-8 时落在字符中间而 panic。
        let target = if rest.chars().count() > 1 {
            let skip = rest.chars().next().map(|c| c.len_utf8()).unwrap_or(0);
            versioned_url(&format!("settings.html?h={}", &rest[skip..]))
        } else {
            versioned_url("settings.html")
        };
        return target.parse().map(WebviewUrl::External).map_err(|e| format!("{:?}", e));
    }
    match url {
        "trawl://newtab" => versioned_url("newtab.html").parse().map(WebviewUrl::External).map_err(|e| format!("{:?}", e)),
        "trawl://passwords" => versioned_url("passwords.html").parse().map(WebviewUrl::External).map_err(|e| format!("{:?}", e)),
        _ => url
            .parse::<tauri::Url>()
            .map(WebviewUrl::External)
            .map_err(|e| format!("无效网址 {}: {}", url, e)),
    }
}

/// 串行化 webview 创建。
/// 主线程和命令线程可能同时想给同一个标签建 webview（如启动瞬间 chrome 上报 layout），
/// 并发 add_child 会互相等锁，直接把整个窗口拖死。
static WEBVIEW_LOCK: Mutex<()> = Mutex::new(());

fn lock_webviews() -> std::sync::MutexGuard<'static, ()> {
    match WEBVIEW_LOCK.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// 专用「创建线程」队列。
///
/// `Window::add_child` 内部是 `run_on_main_thread(...)` + `rx.recv()` 阻塞等待，
/// 而命令处理跑在主线程上 —— 主线程里调它必然自己等自己，窗口立刻假死。
/// 但只丢到「随便一个工作线程」也不安全：两个线程同时 add_child 会互相等
/// （主线程一次只能处理一条构建消息），偶发整窗卡死。
/// 所以所有 webview 创建都排队给**同一个**线程串行执行。
type CreatorJob = Box<dyn FnOnce(&AppHandle) + Send>;

static CREATOR: std::sync::OnceLock<std::sync::mpsc::Sender<CreatorJob>> =
    std::sync::OnceLock::new();

/// 启动创建线程（在 setup 里调用一次）
#[cfg(desktop)]
fn start_creator(app: AppHandle) {
    let (tx, rx) = std::sync::mpsc::channel::<CreatorJob>();
    let _ = CREATOR.set(tx);
    std::thread::spawn(move || {
        while let Ok(f) = rx.recv() {
            // 单个任务 panic 不能带走整条线程，否则后面所有创建请求都石沉大海
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&app)));
        }
    });
}

/// 把创建动作丢进队列（非阻塞，可从主线程安全调用）
fn spawn_create<F>(app: &AppHandle, f: F)
where
    F: FnOnce(&AppHandle) + Send + 'static,
{
    let mut job: Option<CreatorJob> = Some(Box::new(f));
    if let Some(tx) = CREATOR.get() {
        if let Some(j) = job.take() {
            if tx.send(j).is_ok() {
                return;
            }
        }
    }
    // 创建线程还没起来（极早期）时兜底：直接开线程
    let app2 = app.clone();
    if let Some(j) = job {
        std::thread::spawn(move || j(&app2));
    }
}

/// 真正创建某个标签页的 webview。
/// 标签页现在是「懒创建」：会话恢复时只建数据，等第一次显示才建 webview，
/// 否则 30 个标签页 = 30 个 webview 同时抢 CPU 加载，启动会卡死。
#[cfg(desktop)]
fn spawn_tab_webview(app: &AppHandle, id: &str, url: &str) -> Result<(), String> {
    if app.get_webview(id).is_some() {
        return Ok(());
    }
    let _guard = lock_webviews();
    // 拿到锁之后要再确认一次，可能别的线程已经建好了
    if app.get_webview(id).is_some() {
        return Ok(());
    }
    let target = webview_url(url)?;
    let label = id.to_string();

    // ---- 标题变化 ----
    // 底色跟主题走：加载间隙露出的是这层底色而不是 WebView2 默认黑/白
    let bg = {
        let st = app.state::<AppState>();
        let dark = st.settings.lock().unwrap_or_else(|e| e.into_inner()).theme == "dark";
        if dark {
            tauri::window::Color(0x15, 0x18, 0x1c, 0xff)
        } else {
            tauri::window::Color(0xff, 0xff, 0xff, 0xff)
        }
    };
    let builder = WebviewBuilder::new(&label, target)
        .data_directory(webview_data_dir())
        .background_color(bg)
        .on_web_resource_request(|request, response| apply_internal_csp(&request, response))
        // 页面被点一下要通知 chrome（见 PAGE_BRIDGE 注释）
        .initialization_script(PAGE_BRIDGE);
    let builder = builder.on_document_title_changed(move |wv, title| {
        let app2 = wv.app_handle().clone();
        let lid = wv.label().to_string();
        {
            let st = app2.state::<AppState>();
            let mut tabs = st.tabs.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(t) = tabs.iter_mut().find(|t| t.id == lid) {
                // 不能用 t.url 是否 trawl:// 来判断内部页：从首页(trawl://newtab)
                // 导航到外部网页时，标题事件常早于 on_page_load 更新 url，
                // 此时 t.url 还是 trawl:// 导致标题更新被跳过，标签卡在"首页"。
                // 改为按标题本身判断：内部页的 document.title 是已知固定值，跳过即可；
                // 外部网页标题照常更新。
                let internal_title = title == "新标签页" || title == "设置"
                    || title == "密码管理工具" || title == "Trawl";
                if !internal_title {
                    t.title = title;
                }
            }
        }
        push_state(&app2);
    });

    // ---- 加载状态 / 提交后的真实 URL ----
    let app_pl = app.clone();
    let builder = builder.on_page_load(move |wv, payload| {
        let lid = wv.label().to_string();
        let started = matches!(payload.event(), PageLoadEvent::Started);
        let real_url = payload.url().to_string();
        let is_http = real_url.starts_with("http://") || real_url.starts_with("https://");
        // 内置页（新标签页/设置）不覆盖 trawl:// 标识，也不写浏览历史
        let is_internal_page =
            real_url.contains("/newtab.html") || real_url.contains("/settings.html");
        let mut record: Option<(String, String)> = None;
        {
            let st = app_pl.state::<AppState>();
            let mut tabs = st.tabs.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(t) = tabs.iter_mut().find(|t| t.id == lid) {
                t.loading = started;
                if is_http && !is_internal_page {
                    t.url = real_url.clone();
                    if !started {
                        record = Some((real_url.clone(), t.title.clone()));
                    }
                }
            }
        }
        if let Some((u, ti)) = record {
            let st = app_pl.state::<AppState>();
            let is_incognito = st.incognito_tabs.lock().unwrap_or_else(|e| e.into_inner()).contains(&lid);
            if !is_incognito {
                record_history(&st, &u, &ti);
            }
        }
        if !started {
            // 首次加载完成才允许显示（黑屏闪烁修复）：把 webview 标记为就绪
            // 并立即按当前布局定位显示。is_internal_page 等内置页同样走这里。
            {
                let st = app_pl.state::<AppState>();
                let newly = st.ready_webviews.lock().unwrap_or_else(|e| e.into_inner()).insert(lid.clone());
                if newly {
                    let active = st.active_tab.lock().unwrap_or_else(|e| e.into_inner()).as_deref() == Some(lid.as_str());
                    if active {
                        show_active_tab(&app_pl, &st);
                    }
                }
            }
        }
        push_state(&app_pl);
    });

    // ---- target=_blank / window.open：转成本应用的新标签页 ----
    let app_nw = app.clone();
    let builder = builder.on_new_window(move |url, _features| {
        let app2 = app_nw.clone();
        let target = url.to_string();
        // 在 NewWindowRequested 回调里直接建 webview 会重入主线程，放到独立线程稍后执行
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(40));
            let st = app2.state::<AppState>();
            let ws = st.active_workspace.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let _ = create_tab(&app2, &st, target, ws, true);
        });
        NewWindowResponse::Deny
    });

    // ---- 下载 ----
    // 由后端全量接管：WebView2 的 DownloadOperation 在部分场景下会静默失败
    // （Requested 触发后文件始终不落盘，StateChanged 也不触发），因此这里返回
    // false 取消 WebView2 下载，改由 spawn_download 用 HTTP 下载并推送进度。
    let app_dl = app.clone();
    let builder = builder.on_download(move |_wv, event| {
        match event {
            DownloadEvent::Requested { url, destination } => {
                let caller_label = _wv.label().to_string();
                let is_incognito = app_dl
                    .state::<AppState>()
                    .incognito_tabs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .contains(&caller_label);
                if is_incognito {
                    return false;
                }
                let dir = effective_download_dir(&app_dl);
                let destination = destination
                    .file_name()
                    .map(|name| dir.join(name))
                    .unwrap_or_else(|| destination.to_path_buf());
                // 记录创建与 id 生成统一放到 spawn_download：进度按 id 定位，
                // 同 URL 并发下载互不覆盖（不再按 url 反查/去重）。
                spawn_download(app_dl.clone(), url.to_string(), destination.clone(), 0);
                push_state(&app_dl);
                false
            }
            _ => true,
        }
    });

    let window = app.get_window("main").ok_or("主窗口不存在")?;
    let (x, y, w, h) = { *app.state::<AppState>().layout.lock().unwrap_or_else(|e| e.into_inner()) };
    window
        .add_child(builder, LogicalPosition::new(x, y), LogicalSize::new(w, h))
        .map_err(|e| format!("创建标签页失败: {}", e))?;
    // webview 重建后 bounds 缓存失效，必须让 show_active_tab 重新定位
    app.state::<AppState>().bounds_cache.lock().unwrap_or_else(|e| e.into_inner()).remove(&label);
    // 先隐藏，交给 show_active_tab 在正确位置显示，避免所有标签同时闪一下
    if let Some(wv) = app.get_webview(&label) {
        let _ = wv.hide();
        debug_log(&format!(
            "tab webview created: asked label=`{}` real label=`{}`",
            label,
            wv.label()
        ));
    }
    Ok(())
}

/// 当前需要显示的标签（活动标签 + 分屏伙伴）
fn want_visible(state: &AppState) -> Vec<String> {
    let active = state.active_tab.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let split = state.split.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let mut want: Vec<String> = Vec::new();
    if let Some(a) = active {
        want.push(a);
    }
    if let Some((l, r)) = split {
        for id in [l, r] {
            if !want.contains(&id) {
                want.push(id);
            }
        }
    }
    want
}

#[cfg(desktop)]
fn missing_webview(app: &AppHandle, state: &AppState) -> bool {
    want_visible(state).iter().any(|id| app.get_webview(id).is_none())
}

/// 补建缺失的 webview。**只能在非主线程调用**。
#[cfg(desktop)]
fn spawn_missing_webviews(app: &AppHandle, state: &AppState) -> bool {
    let mut created = false;
    for id in want_visible(state) {
        if app.get_webview(&id).is_some() {
            continue;
        }
        let url = state
            .tabs
            .lock()
            .unwrap()
            .iter()
            .find(|t| t.id == id)
            .map(|t| t.url.clone());
        if let Some(u) = url {
            match spawn_tab_webview(app, &id, &u) {
                Ok(()) => created = true,
                Err(e) => debug_log(&format!("spawn tab failed: {}", e)),
            }
        }
    }
    created
}

/// 刷新视图（必要时补建 webview）。
///
/// 铁律：`Window::add_child` 内部是 run_on_main_thread + rx.recv() 阻塞等待，
/// 所以在**主线程**里调用它必然自己等自己 → 整个窗口假死（表现为 Responding=False）。
/// 因此补建 webview 必须放到工作线程，主线程只负责投递。
#[cfg(desktop)]
fn refresh_view(app: &AppHandle) {
    spawn_create(app, |app| {
        let st = app.state::<AppState>();
        spawn_missing_webviews(app, &st);
        show_active_tab(app, &st);
    });
}

/// 回收超限的标签 webview，限制同时存活的 WebView2 渲染进程数。
/// 标签开多了（十几个）会有十几个常驻渲染进程，内存暴涨导致卡死。
/// 策略：保留最近使用的 MAX 个，其余非活动标签 webview 关闭（tab 数据保留，
/// 切回时 spawn_missing_webviews 自动补建）。活动/分屏/固定标签永不回收。
#[cfg(desktop)]
const MAX_LIVE_TAB_WEBVIEWS: usize = 8;

#[cfg(desktop)]
fn prune_tab_webviews(app: &AppHandle, state: &AppState) {
    // 统计当前存活的标签 webview（排除 chrome / 浮层）
    let live: Vec<String> = {
        let tabs = state.tabs.lock().unwrap_or_else(|e| e.into_inner());
        tabs.iter()
            .filter(|t| app.get_webview(&t.id).is_some())
            .map(|t| t.id.clone())
            .collect()
    };
    if live.len() <= MAX_LIVE_TAB_WEBVIEWS {
        return;
    }
    let active = state.active_tab.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let split_ids = state.split.lock().unwrap_or_else(|e| e.into_inner()).clone()
        .map(|(a, b)| vec![a, b]).unwrap_or_default();
    let pinned: Vec<String> = {
        let tabs = state.tabs.lock().unwrap_or_else(|e| e.into_inner());
        tabs.iter().filter(|t| t.pinned).map(|t| t.id.clone()).collect()
    };
    let lru = state.webview_lru.lock().unwrap_or_else(|e| e.into_inner()).clone();
    // 会话恢复后 LRU 为空（本次启动还没记录过访问）。此时用 tab 在列表中的位置兜底：
    // 越靠后越可能是新开/不常用的，优先回收；避免 position 全为 0 导致回收顺序随机。
    let tab_order: Vec<String> = state.tabs.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|t| t.id.clone()).collect();

    // 候选 = 存活 - 活动 - 分屏 - 固定，按 LRU 顺序（队首最旧）排序
    let over = live.len().saturating_sub(MAX_LIVE_TAB_WEBVIEWS);
    let mut candidates: Vec<String> = live.into_iter()
        .filter(|id| Some(id) != active.as_ref() && !split_ids.contains(id) && !pinned.contains(id))
        .collect();
    candidates.sort_by_key(|id| {
        // 有 LRU 记录用 LRU；没有则用 tab 在列表里的索引（越靠后索引越大 = 越该回收）
        if lru.is_empty() {
            tab_order.iter().position(|x| x == id).unwrap_or(0)
        } else {
            lru.iter().position(|x| x == id).unwrap_or(usize::MAX)
        }
    });
    let to_close: Vec<String> = candidates.into_iter().take(over).collect();
    if to_close.is_empty() { return; }
    debug_log(&format!("prune tab webviews: closing {} (live over {})", to_close.len(), MAX_LIVE_TAB_WEBVIEWS));
    for id in to_close {
        state.ready_webviews.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        state.bounds_cache.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        close_webview_later(app, id);
    }
}

/// 纯定位：不动 webview 的创建，主线程可以放心调用（如窗口 resize、layout 上报）
#[cfg(desktop)]
fn show_active_tab(app: &AppHandle, state: &AppState) {
    let active = state.active_tab.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let active_ws = state.active_workspace.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let split = state.split.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let split_ids: Vec<String> = split
        .as_ref()
        .map(|(a, b)| vec![a.clone(), b.clone()])
        .unwrap_or_default();
    let active_in_split = active
        .as_ref()
        .map(|a| split_ids.iter().any(|x| x == a))
        .unwrap_or(false);

    let tabs: Vec<(String, String)> = state
        .tabs
        .lock()
        .unwrap()
        .iter()
        .map(|t| (t.id.clone(), t.workspace_id.clone()))
        .collect();
    for (id, ws) in tabs {
        let Some(wv) = app.get_webview(&id) else { continue };
        let is_active = active.as_deref() == Some(id.as_str()) && ws == active_ws;
        let is_partner = active_in_split && split_ids.iter().any(|x| x == &id) && ws == active_ws;
        if is_active || is_partner {
            // 更新 LRU：活动/分屏标签移到队尾（最近使用）
            {
                let mut lru = state.webview_lru.lock().unwrap_or_else(|e| e.into_inner());
                lru.retain(|x| x != &id);
                lru.push(id.clone());
            }
            // 只显示已完成首次加载的 webview：新创建的 webview 在页面画出第一帧
            // 之前先保持隐藏（ready_webviews），避免黑屏/白屏闪烁。
            let ready = state.ready_webviews.lock().unwrap_or_else(|e| e.into_inner()).contains(&id);
            if !ready {
                // 诊断：活动标签因未就绪而保持隐藏——若长期不 ready，就是黑屏根因
                debug_log(&format!("[BLACKSCREEN] active tab not ready, hidden: {}", id));
            }
            if ready {
                // 先定位再显示，避免从旧位置闪到新位置。
                // 关键：仅在 bounds 真变化时 set_bounds——WebView2 重设即使坐标相同也会重绘，
                // 数据类 state 事件会频繁走到这里，不设防就表现为「每次点击页面跳一下」。
                let bounds = bounds_for_tab(state, &id, &active);
                let changed = {
                    let mut cache = state.bounds_cache.lock().unwrap_or_else(|e| e.into_inner());
                    match cache.get(&id) {
                        Some(prev) if prev.position == bounds.position && prev.size == bounds.size => false,
                        _ => { cache.insert(id.clone(), bounds.clone()); true }
                    }
                };
                if changed { let _ = wv.set_bounds(bounds); }
                // 只对"当前未显示"的 webview 调 show()，避免重复显示触发重绘/焦点抖动
                let was_visible = state.visible_webviews.lock().unwrap_or_else(|e| e.into_inner()).contains(&id);
                if !was_visible {
                    let _ = wv.show();
                    state.visible_webviews.lock().unwrap_or_else(|e| e.into_inner()).insert(id.clone());
                }
            }
        } else {
            // 只对"当前显示中"的 webview 调 hide()，重复的 hide 是黑屏/卡鼠标的元凶
            let was_visible = state.visible_webviews.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
            if was_visible {
                let _ = wv.hide();
            }
        }
    }

    let glance = state.glance.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(glabel) = glance {
        if let Some(gwv) = app.get_webview(&glabel) {
            let b = match &active {
                Some(a) => bounds_for_tab(state, a, &active),
                None => content_bounds(state),
            };
            let _ = gwv.set_bounds(b);
            let _ = gwv.show();
        }
    }
    // 标签过多时回收最久未用的非活动 webview，防止 WebView2 进程堆积卡死
    prune_tab_webviews(app, state);
}

#[cfg(desktop)]
fn create_tab(
    app: &AppHandle,
    state: &AppState,
    url: String,
    ws_id: String,
    activate: bool,
) -> Result<String, String> {
    create_tab_with_incognito(app, state, url, ws_id, activate, false)
}

#[cfg(desktop)]
fn create_tab_with_incognito(
    app: &AppHandle,
    state: &AppState,
    url: String,
    ws_id: String,
    activate: bool,
    incognito: bool,
) -> Result<String, String> {
    let id = gen_id("tab");
    let title = if url.starts_with("trawl://settings") {
        "设置".to_string()
    } else if url == "trawl://passwords" {
        "密码管理工具".to_string()
    } else if url.starts_with("trawl://") {
        "新标签页".to_string()
    } else {
        "加载中…".to_string()
    };
    state.tabs.lock().unwrap_or_else(|e| e.into_inner()).push(Tab {
        id: id.clone(),
        workspace_id: ws_id,
        url,
        title,
        pinned: false,
        folder_id: None,
        incognito,
        loading: true,
        zoom: 1.0,
    });
    if incognito {
        state.incognito_tabs.lock().unwrap_or_else(|e| e.into_inner()).insert(id.clone());
    }

    if activate {
        *state.active_tab.lock().unwrap_or_else(|e| e.into_inner()) = Some(id.clone());
        // webview 懒创建，且必须离开当前线程（可能在主线程/命令线程上）
        refresh_view(app);
    }
    push_state(app);
    Ok(id)
}

#[cfg(desktop)]
fn close_tab(app: &AppHandle, id: &str) {
    let state = app.state::<AppState>();
    // 关标签后的继任者由设置决定：右侧 / 左侧 / 新标签页
    let behavior = state.settings.lock().unwrap_or_else(|e| e.into_inner()).close_tab_behavior.clone();
    let active_ws = state.active_workspace.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let mut tabs = state.tabs.lock().unwrap_or_else(|e| e.into_inner());
    let mut removed: Option<String> = None;
    // 最近关闭的普通标签 (url, title)，用于「重新打开已关闭标签」
    let mut closed: Option<(String, String)> = None;
    let mut neighbor: Option<String> = None;
    if let Some(pos) = tabs.iter().position(|t| t.id == id) {
        // 先按「本工作区 + 未固定」排出可见顺序，再算左右邻居
        let pool: Vec<String> = tabs
            .iter()
            .filter(|t| t.workspace_id == active_ws && !t.pinned)
            .map(|t| t.id.clone())
            .collect();
        let ppos = pool.iter().position(|x| x == id).unwrap_or(0);
        let tab = tabs.remove(pos);
        removed = Some(tab.id.clone());
        // 内部页（trawl://）不入栈，避免「重新打开」塞回一堆设置/新标签页
        if !tab.url.starts_with("trawl://") {
            closed = Some((tab.url.clone(), tab.title.clone()));
        }
        neighbor = match behavior.as_str() {
            "left" => pool
                .get(ppos.wrapping_sub(1))
                .cloned()
                .or_else(|| pool.get(ppos + 1).cloned()),
            "newtab" => None,
            // 默认：优先右侧，没有右侧就退回左侧（和 Chrome 一致）
            _ => pool
                .get(ppos + 1)
                .cloned()
                .or_else(|| ppos.checked_sub(1).and_then(|i| pool.get(i).cloned())),
        };
    }
    drop(tabs);
    // 压入「最近关闭」栈，最多保留 20 条
    if let Some((url, title)) = closed {
        let mut stack = state.closed_tabs.lock().unwrap_or_else(|e| e.into_inner());
        stack.push((url, title));
        if stack.len() > 20 {
            let excess = stack.len() - 20;
            stack.drain(0..excess);
        }
    }
    if let Some(label) = removed {
        close_webview_later(app, label);
    }

    let mut split = state.split.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((a, b)) = split.as_ref() {
        if a == id || b == id {
            *split = None;
        }
    }
    drop(split);

    let need_switch = state.active_tab.lock().unwrap_or_else(|e| e.into_inner()).as_deref() == Some(id);
    if need_switch {
        *state.active_tab.lock().unwrap_or_else(|e| e.into_inner()) = None;
        if let Some(next_id) = neighbor {
            *state.active_tab.lock().unwrap_or_else(|e| e.into_inner()) = Some(next_id);
        } else if behavior == "newtab" {
            let _ = create_tab(app, &state, "trawl://newtab".to_string(), active_ws.clone(), true);
        } else {
            let url = {
                let s = state.settings.lock().unwrap_or_else(|e| e.into_inner());
                default_newtab_url(&s)
            };
            let _ = create_tab(app, &state, url, active_ws.clone(), true);
        }
        refresh_view(app);
    }
    push_state(app);
}

#[cfg(desktop)]
fn switch_workspace(app: &AppHandle, id: &str) {
    let state = app.state::<AppState>();
    if !state.workspaces.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|w| w.id == id) {
        return;
    }
    *state.active_workspace.lock().unwrap_or_else(|e| e.into_inner()) = id.to_string();
    let last = state
        .tabs
        .lock()
        .unwrap()
        .iter()
        .filter(|t| t.workspace_id == id)
        .last()
        .map(|t| t.id.clone());
    match last {
        Some(tid) => {
            *state.active_tab.lock().unwrap_or_else(|e| e.into_inner()) = Some(tid);
            refresh_view(app);
            push_state(app);
        }
        None => {
            let url = {
                let s = state.settings.lock().unwrap_or_else(|e| e.into_inner());
                default_newtab_url(&s)
            };
            let _ = create_tab(app, &state, url, id.to_string(), true);
        }
    }
}

// ==================== Tauri 命令 ====================

#[tauri::command]
fn initial_state(state: State<'_, AppState>) -> StatePayload {
    payload_of(&state)
}

#[tauri::command]
#[cfg(desktop)]
fn new_tab(app: AppHandle, after: Option<String>) {
    let state = app.state::<AppState>();
    let ws = state.active_workspace.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let (use_internal, after_setting) = {
        let s = state.settings.lock().unwrap_or_else(|e| e.into_inner());
        (s.newtab == "internal", s.new_tab_position == "after")
    };
    let url = if use_internal { "trawl://newtab".to_string() } else { HOME_URL.to_string() };
    // 右键「在右侧新建标签页」显式传 after；否则跟随设置
    let prev = if after.is_some() { after } else if after_setting { state.active_tab.lock().unwrap_or_else(|e| e.into_inner()).clone() } else { None };
    let Ok(id) = create_tab(&app, &state, url, ws, true) else { return };
    if let Some(prev_id) = prev {
        let mut tabs = state.tabs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = tabs.iter().position(|t| t.id == prev_id) {
            if let Some(cur) = tabs.iter().position(|t| t.id == id) {
                let t = tabs.remove(cur);
                let target = (pos + 1).min(tabs.len());
                tabs.insert(target, t);
            }
        }
        drop(tabs);
        push_state(&app);
    }
}

/// 打开内置页面（settings 等）为新标签页
/// 注入到每个页面 webview 的小桥：把「页面被按下」上报给 chrome。
/// chrome 是独立 webview，用户点在页面上时它既收不到 mousedown、也未必拿到失焦，
/// 结果是地址栏一直停在编辑态（全选高亮 + 完整 URL），建议面板也不收起。
const PAGE_BRIDGE: &str = r#"
(function () {
  if (window.__trawlBridge) return;
  window.__trawlBridge = true;
  var last = 0;
  var findState = { text: '', index: -1, total: 0 };
  function clearSelection() {
    var sel = window.getSelection && window.getSelection();
    if (sel) sel.removeAllRanges();
  }
  function countMatches(needle) {
    clearSelection();
    var total = 0;
    var ok = window.find(needle, false, false, false, false, true, false);
    while (ok && total < 3000) {
      total += 1;
      ok = window.find(needle, false, false, false, false, true, false);
    }
    clearSelection();
    return total;
  }
  function selectMatch(needle, backwards, wrap) {
    clearSelection();
    var found = window.find(needle, false, backwards, false, false, true, !!wrap);
    if (found) return true;
    clearSelection();
    return !!window.find(needle, false, backwards, false, false, true, true);
  }
  function reportFind(current, total, wrapped) {
    try {
      window.__TAURI_INTERNALS__.invoke('report_find_result', {
        text: findState.text, current: current, total: total, wrapped: !!wrapped
      }).catch(function () {});
    } catch (e) {}
  }
  function runFind(backwards) {
    var needle = findState.text;
    if (!needle || !findState.total) return;
    var wrapped = backwards ? findState.index <= 0 : findState.index >= findState.total - 1;
    var next = backwards
      ? (findState.index <= 0 ? findState.total - 1 : findState.index - 1)
      : (findState.index >= findState.total - 1 ? 0 : findState.index + 1);
    if (!selectMatch(needle, backwards, false)) {
      if (!selectMatch(needle, backwards, true)) return;
      wrapped = true;
      next = backwards ? findState.total - 1 : 0;
    }
    findState.index = next;
    reportFind(next + 1, findState.total, wrapped);
  }
  window.addEventListener('trawl-find', function (ev) {
    var detail = ev.detail || {};
    var needle = String(detail.text || '').trim();
    if (!needle) {
      findState = { text: '', index: -1, total: 0 };
      clearSelection();
      reportFind(0, 0, false);
      return;
    }
    var total = countMatches(needle);
    findState = { text: needle, index: -1, total: total };
    if (!total || !selectMatch(needle, false, false)) {
      reportFind(0, total, false);
      return;
    }
    findState.index = 0;
    reportFind(1, total, false);
  });
  window.addEventListener('trawl-find-next', function () { runFind(false); });
  window.addEventListener('trawl-find-prev', function () { runFind(true); });
  document.addEventListener('mousedown', function () {
    var now = Date.now();
    if (now - last < 250) return;
    last = now;
    try { window.__TAURI_INTERNALS__.invoke('page_pressed'); } catch (e) {}
  }, true);

  // ---- 网页内容右键菜单：只上报最小上下文，由 chrome 侧生成菜单 ----
  document.addEventListener('contextmenu', function (ev) {
    try {
      if (ev.defaultPrevented) return;
      var target = ev.target;
      if (!target || target.nodeType !== 1) return;
      var selection = (window.getSelection && String(window.getSelection())) || '';
      var link = target.closest ? target.closest('a[href]') : null;
      var image = target.closest ? target.closest('img[src]') : null;
      var info = {
        x: ev.clientX,
        y: ev.clientY,
        pageX: ev.pageX,
        pageY: ev.pageY,
        selection: selection.slice(0, 500),
        linkUrl: link ? link.href : '',
        linkText: link ? (link.innerText || link.textContent || '').trim().slice(0, 120) : '',
        imageUrl: image ? image.src : '',
        editable: !!(target.isContentEditable || /^(INPUT|TEXTAREA|SELECT)$/.test(target.tagName || '')),
        srcUrl: location.href
      };
      if (!info.selection && !info.linkUrl && !info.imageUrl && !info.editable) return;
      ev.preventDefault();
      window.__TAURI_INTERNALS__.invoke('page_context_menu', { info: info }).catch(function () {});
    } catch (e) {}
  }, true);

  // ---- 密码助手（Edge 式）：自动填充 + 询问保存 ----
  // 注入脚本，不受页面 CSP 限制；所有浮层是页面内 DOM，定位天然准确。
  var pwInv = function (cmd, args) {
    try { return window.__TAURI_INTERNALS__.invoke(cmd, args || {}); }
    catch (e) { return Promise.reject(e); }
  };
  var pwPanel = null, pwSaveBar = null, pwCands = [], pwActiveField = null;
  var pwLastFocus = {}, pwOfferedKey = '';

  function fieldKind(el) {
    if (!el || el.tagName !== 'INPUT') return '';
    var type = (el.type || 'text').toLowerCase();
    var hint = ((el.name || '') + ' ' + (el.id || '') + ' ' + (el.getAttribute('autocomplete') || '') + ' ' + (el.placeholder || '')).toLowerCase();
    // 密码框：type=password，或 text 框但名字/占位符像密码（国内后台常见自定义密码框）
    var pwCn = '密' + '码';
    if (type === 'password' || /pass(word)?|pwd/.test(hint) || hint.indexOf(pwCn) >= 0) return 'password';
    if (/user|login|account|email|uname|username|用户名|账号|邮箱/.test(hint)) return 'username';
    return '';
  }
  function findFields(el) {
    // GIC 这类 SPA 账号框和密码框常不在同一个 form（甚至一个无 form），
    // 只在 form 内找会漏掉密码框，导致密码被填进账号框、要点第二次。
    // 先在 form 内找，缺哪个就回退到全 document 补齐。
    var form = el.closest ? el.closest('form') : null;
    var root = form || document;
    var all = root.querySelectorAll('input');
    var pw = null, user = null;
    var zhUser = '账号', zhName = '用户名';
    var zhLogin = '登录';
    for (var i = 0; i < all.length; i++) {
      var inp = all[i], t = (inp.type || 'text').toLowerCase();
      if (t === 'password' && !pw) pw = inp;
      // 账号框：name/id/autocomplete/placeholder 任一像账号即可（GIC 等只有 placeholder）
      var hint = ((inp.name || '') + ' ' + (inp.id || '') + ' ' +
                  (inp.getAttribute('autocomplete') || '') + ' ' + (inp.placeholder || '')).toLowerCase();
      if (!user && (t === 'email' || /user|login|account|uname|username/.test(hint) ||
          hint.indexOf(zhUser) >= 0 || hint.indexOf(zhName) >= 0 || hint.indexOf(zhLogin) >= 0)) {
        if (t !== 'password' && t !== 'hidden' && t !== 'submit' && t !== 'checkbox') user = inp;
      }
    }
    // 兜底：还没认出账号框，取密码框之前最近的一个可见文本输入框
    if (!user && pw) {
      var idx = Array.prototype.indexOf.call(all, pw);
      for (var k = idx - 1; k >= 0 && k >= idx - 6; k--) {
        var ct = (all[k].type || 'text').toLowerCase();
        if ((ct === 'text' || ct === 'email' || ct === 'tel') && all[k].offsetParent !== null) {
          user = all[k]; break;
        }
      }
    }
    // 关键兜底：form 内没找全（跨 form / 无 form 的 SPA），回退到全 document 补齐。
    // 避免密码填进账号框或只填了一半，表现为"点一次不生效、要点两次"。
    if ((!pw || !user) && form) {
      var docAll = document.querySelectorAll('input');
      for (var m = 0; m < docAll.length; m++) {
        var dinp = docAll[m], dt = (dinp.type || 'text').toLowerCase();
        if (dt === 'password' && !pw && dinp.offsetParent !== null) pw = dinp;
        var dhint = ((dinp.name || '') + ' ' + (dinp.id || '') + ' ' +
                     (dinp.getAttribute('autocomplete') || '') + ' ' + (dinp.placeholder || '')).toLowerCase();
        if (!user && dt !== 'password' && dt !== 'hidden' && dt !== 'submit' && dt !== 'checkbox'
            && dinp.offsetParent !== null &&
            (dt === 'email' || /user|login|account|uname|username/.test(dhint) ||
             dhint.indexOf(zhUser) >= 0 || dhint.indexOf(zhName) >= 0 || dhint.indexOf(zhLogin) >= 0)) {
          user = dinp;
        }
      }
      if (!user && pw) {
        var didx = Array.prototype.indexOf.call(docAll, pw);
        for (var n = didx - 1; n >= 0 && n >= didx - 6; n--) {
          var dct = (docAll[n].type || 'text').toLowerCase();
          if ((dct === 'text' || dct === 'email' || dct === 'tel') && docAll[n].offsetParent !== null) {
            user = docAll[n]; break;
          }
        }
      }
    }
    return { pw: pw, user: user };
  }
  function closePwPanel() { if (pwPanel) { pwPanel.remove(); pwPanel = null; } }
  function closeSaveBar() { if (pwSaveBar) { pwSaveBar.remove(); pwSaveBar = null; } }

  function setVal(input, val) {
    if (!input) return;
    try {
      var setter = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value').set;
      setter.call(input, val);
      input.dispatchEvent(new Event('input', { bubbles: true }));
      input.dispatchEvent(new Event('change', { bubbles: true }));
    } catch (e) { input.value = val; }
  }

  // 明文永不经过网页 JS：注入脚本先给目标输入框打临时标记，
  // 后端校验站点后自己 eval 填值。恶意脚本无法调用 pw_reveal 取明文。
  var pwFieldSeq = 0;
  function markField(el) {
    if (!el) return '';
    var key = '__trawl_pw_f_' + (++pwFieldSeq);
    try { el.setAttribute('data-trawl-fill', key); } catch (e) {}
    return key;
  }
  function fillCredential(c, field) {
    var f = findFields(field);
    var userKey = markField(f.user);
    var pwKey = markField(f.pw || field);
    pwInv('pw_autofill', { id: c.id, site: location.hostname, username: c.username || '', userKey: userKey, pwKey: pwKey })
      .then(function (ok) {
        if (!ok) throw new Error('填入失败');
        // 触发 input/change，让站点脚本感知到值变化
        [f.user, f.pw || field].forEach(function (el) {
          if (!el) return;
          try { el.dispatchEvent(new Event('input', { bubbles: true })); el.dispatchEvent(new Event('change', { bubbles: true })); } catch (e) {}
        });
        closePwPanel();
      }).catch(function (err) {
        var msg = '填入失败：' + (String(err && err.message || err || '站点不匹配'));
        showPwHint(field, msg);
      });
  }

  // 在输入框附近显示一条短提示（验证失败 / 无保存账号）
  function showPwHint(el, text) {
    closePwPanel();
    var tip = document.createElement('div');
    tip.id = '__trawl_pw_panel';
    tip.style.cssText = 'position:absolute;z-index:2147483647;max-width:300px;background:#fff;color:#b42318;border:1px solid #f3c6c0;border-radius:9px;box-shadow:0 8px 24px rgba(0,0,0,.14);padding:9px 12px;font:12px/1.5 -apple-system,"Segoe UI",sans-serif';
    tip.textContent = text;
    document.body.appendChild(tip);
    pwPanel = tip;
    var r = el.getBoundingClientRect();
    tip.style.left = Math.max(8, Math.min(r.left, window.innerWidth - 310)) + 'px';
    tip.style.top = (r.bottom + window.scrollY + 4) + 'px';
    setTimeout(function () { if (pwPanel === tip) closePwPanel(); }, 3200);
  }

  // 聚焦登录框：始终弹候选列表（含单个账号），让用户看到并点击填入
  function handleFocus(el) {
    closeSaveBar();
    var now = Date.now();
    var fieldKey = el.name || el.id || (el.type || 'text');
    if (now - (pwLastFocus[fieldKey] || 0) < 350) return;
    pwLastFocus[fieldKey] = now;
    pwInv('pw_match', { host: location.hostname }).then(function (list) {
      if (!list || !list.length) {
        // 该站点没存过账号：给一次可见提示，避免"点了没反应"
        showPwHint(el, '元搜：此网站暂无保存的账号');
        return;
      }
      pwCands = list;
      showPwPanel(el, list);
    }).catch(function () {});
  }

  // 头像配色：按用户名 hash 分配柔和渐变色（同一账号颜色固定，多账号易区分）
  var PW_AVATAR_COLORS = [
    ['#5b8def', '#7ba4f5'], ['#10b981', '#34d399'], ['#8b5cf6', '#a78bfa'],
    ['#f59e0b', '#fbbf24'], ['#ec4899', '#f472b6'], ['#14b8a6', '#2dd4bf'],
    ['#6366f1', '#818cf8'], ['#ef4444', '#f87171']
  ];
  function avatarColor(name) {
    var h = 0, str = String(name || '?');
    for (var i = 0; i < str.length; i++) h = (h * 31 + str.charCodeAt(i)) >>> 0;
    return PW_AVATAR_COLORS[h % PW_AVATAR_COLORS.length];
  }

  function showPwPanel(el, list) {
    closePwPanel();
    pwActiveField = el;
    var panel = document.createElement('div');
    panel.id = '__trawl_pw_panel';
    // 阻止面板上的 mousedown 转移焦点：否则点账号行会让密码框失焦，
    // 随后 setVal 重新聚焦触发 focusin→handleFocus→重建面板，表现为"要点两次"。
    panel.onmousedown = function (e) { e.preventDefault(); };
    panel.style.cssText = 'position:absolute;z-index:2147483647;min-width:240px;max-width:340px;background:#fff;color:#1f2329;border:1px solid #e6e9ef;border-radius:12px;box-shadow:0 10px 34px rgba(16,24,40,.16);padding:6px;font:13px/1.5 -apple-system,"Segoe UI",sans-serif';
    var head = document.createElement('div');
    var dot = document.createElement('span');
    dot.style.cssText = 'display:inline-block;width:6px;height:6px;border-radius:50%;background:#10b981;margin-right:6px;vertical-align:middle';
    head.appendChild(dot);
    head.appendChild(document.createTextNode('元搜 · 已保存的账号（选择填入）'));
    head.style.cssText = 'padding:6px 8px 8px;font-size:11px;font-weight:500;color:#6b7785;border-bottom:1px solid #eef0f2;margin-bottom:5px';
    panel.appendChild(head);
    list.forEach(function (c) {
      var row = document.createElement('div');
      row.style.cssText = 'display:flex;align-items:center;gap:10px;padding:7px 8px;border-radius:8px;cursor:pointer;transition:background .12s';
      row.onmouseenter = function () { row.style.background = '#f3f5f9'; };
      row.onmouseleave = function () { row.style.background = ''; };
      var ico = document.createElement('span');
      ico.textContent = (c.username || '?').charAt(0).toUpperCase();
      var pair = avatarColor(c.username);
      ico.style.cssText = 'width:30px;height:30px;min-width:30px;border-radius:50%;background:linear-gradient(135deg,' + pair[0] + ',' + pair[1] + ');color:#fff;display:flex;align-items:center;justify-content:center;font-weight:600;font-size:13px;box-shadow:0 1px 3px rgba(0,0,0,.12);text-transform:uppercase';
      var txt = document.createElement('span');
      txt.style.cssText = 'min-width:0;overflow:hidden';
      var u = document.createElement('div'); u.textContent = c.username || '(无用户名)';
      u.style.cssText = 'font-size:12.5px;font-weight:600;color:#1f2937;white-space:nowrap;overflow:hidden;text-overflow:ellipsis';
      var sd = document.createElement('div'); sd.textContent = c.site;
      sd.style.cssText = 'font-size:10.5px;color:#9aa4b2;margin-top:1px;white-space:nowrap;overflow:hidden;text-overflow:ellipsis';
      txt.appendChild(u); txt.appendChild(sd);
      row.appendChild(ico); row.appendChild(txt);
      // 用 mousedown 触发（面板已 preventDefault 焦点转移），一次点击即填入
      row.onmousedown = function (e) { e.preventDefault(); fillCredential(c, el); };
      panel.appendChild(row);
    });
    document.body.appendChild(panel);
    pwPanel = panel;
    var r = el.getBoundingClientRect();
    var left = Math.min(r.left, window.innerWidth - panel.offsetWidth - 12);
    var top = r.bottom + window.scrollY + 4;
    panel.style.left = Math.max(8, left) + 'px';
    panel.style.top = top + 'px';
  }

  // Edge 式「询问保存」：提交/离开密码框后判断新凭据，弹气泡让用户选
  function offerSave() {
    // 全局找同一表单/页面里的用户名+密码
    var pwEl = null, userEl = null;
    var all = document.querySelectorAll('input[type=password]');
    for (var i = 0; i < all.length; i++) {
      if (all[i].value && all[i].offsetParent !== null) { pwEl = all[i]; break; }
    }
    if (!pwEl) return;
    var around = findFields(pwEl);
    userEl = around.user;
    var user = userEl ? userEl.value.trim() : '';
    var pass = pwEl.value;
    if (!pass) return;
    var key = location.hostname + '|' + user + '|' + pass.length;
    if (pwOfferedKey === key) return;
    // 「永不保存」站点用 localStorage 记录（前端侧，避免新增后端命令）
    var neverList = [];
    try { neverList = JSON.parse(localStorage.getItem('trawl-pw-never') || '[]'); } catch (e) {}
    if (neverList.indexOf(location.hostname) >= 0) return;
    // 是否已存过：只查询本站点的元数据（pw_list 不再授予远程页面）
    pwInv('pw_match', { host: location.hostname }).then(function (list) {
      var dup = (list || []).some(function (r) {
        var rh = (r.site || '').replace(/^https?:\/\//,'').split('/')[0].replace(/^www\./,'').toLowerCase();
        return rh === location.hostname.toLowerCase() && r.username === user;
      });
      if (dup) return;
      pwOfferedKey = key;
      showSaveBar(user, pass);
    }).catch(function () {});
  }

  function showSaveBar(user, pass) {
    closeSaveBar();
    var bar = document.createElement('div');
    bar.id = '__trawl_save_bar';
    bar.style.cssText = 'position:fixed;z-index:2147483647;top:14px;right:14px;min-width:270px;max-width:360px;background:#fff;color:#1f2329;border:1px solid #dfe4ea;border-radius:12px;box-shadow:0 12px 36px rgba(0,0,0,.22);padding:13px 15px;font:13px/1.55 -apple-system,"Segoe UI",sans-serif';
    var title = document.createElement('div');
    title.textContent = '保存此网站的密码？';
    title.style.cssText = 'font-weight:600;font-size:13px;margin-bottom:3px';
    var desc = document.createElement('div');
    desc.textContent = (user || '(无用户名)') + ' · ' + location.hostname;
    desc.style.cssText = 'font-size:11px;color:#8a94a3;white-space:nowrap;overflow:hidden;text-overflow:ellipsis;margin-bottom:10px';
    var row = document.createElement('div');
    row.style.cssText = 'display:flex;gap:7px;align-items:center';
    var btnSave = document.createElement('button');
    btnSave.textContent = '保存';
    btnSave.style.cssText = 'border:0;background:#10b981;color:#fff;border-radius:7px;padding:6px 15px;font:600 12px inherit;cursor:pointer';
    var btnLater = document.createElement('button');
    btnLater.textContent = '忽略';
    btnLater.style.cssText = 'border:1px solid #d8dee6;background:#fff;color:#536072;border-radius:7px;padding:6px 12px;font:12px inherit;cursor:pointer';
    var btnNever = document.createElement('button');
    btnNever.textContent = '永不';
    btnNever.style.cssText = 'border:0;background:transparent;color:#98a2b3;border-radius:7px;padding:6px 8px;font:12px inherit;cursor:pointer';
    row.appendChild(btnSave); row.appendChild(btnLater); row.appendChild(btnNever);
    bar.appendChild(title); bar.appendChild(desc); bar.appendChild(row);
    document.body.appendChild(bar);
    pwSaveBar = bar;
    btnSave.onclick = function () {
      pwInv('pw_request_save', { site: location.hostname, username: user, password: pass, note: '' }).then(function (ok) {
        if (!ok) { closeSaveBar(); return; }
        var t = document.createElement('div');
        t.textContent = '已保存';
        t.style.cssText = 'position:absolute;right:15px;top:12px;font-size:11px;color:#10b981';
        bar.appendChild(t);
        setTimeout(closeSaveBar, 900);
      }).catch(function () { closeSaveBar(); });
    };
    btnLater.onclick = function () { closeSaveBar(); };
    btnNever.onclick = function () {
      try {
        var nl = JSON.parse(localStorage.getItem('trawl-pw-never') || '[]');
        if (nl.indexOf(location.hostname) < 0) nl.push(location.hostname);
        localStorage.setItem('trawl-pw-never', JSON.stringify(nl));
      } catch (e) {}
      closeSaveBar();
    };
  }

  document.addEventListener('focusin', function (e) {
    if (fieldKind(e.target) === 'password' || fieldKind(e.target) === 'username') handleFocus(e.target);
  }, true);
  document.addEventListener('submit', function (e) {
    // 表单提交时给一帧让最终值写入，再判断是否提示保存
    setTimeout(offerSave, 120);
  }, true);
  // 密码框失焦时也可能已经输完（部分登录不用 form submit）
  document.addEventListener('focusout', function (e) {
    if (fieldKind(e.target) === 'password') setTimeout(offerSave, 200);
  }, true);
  document.addEventListener('click', function (e) {
    if (pwPanel && !pwPanel.contains(e.target) && !fieldKind(e.target)) closePwPanel();
  }, true);

  // ---- 站点真实 favicon 上报（通用：所有 http(s) 页面）----
  // 页面的图标由 <link rel="icon"> 指定，常不在 /favicon.ico，且 SPA 可能动态插入。
  // 这里在页面上下文里读取，时机准；多次尝试 + 监听 head 变化覆盖动态插入。
  (function reportSiteIcon() {
    if (!/^https?:$/.test(location.protocol)) return;  // 只处理远程网页
    var reported = '';
    function grab() {
      try {
        var links = document.querySelectorAll('link[rel~="icon"],link[rel="shortcut icon"],link[rel="apple-touch-icon"]');
        for (var i = 0; i < links.length; i++) {
          var u = links[i].href;
          if (u && u !== reported) {
            reported = u;
            pwInv('report_favicon', { host: location.hostname, url: u }).catch(function () {});
            return true;
          }
        }
      } catch (e) {}
      return false;
    }
    // DOM 就绪后立即读 + 多次重试（SPA 异步插入图标）
    if (document.readyState === 'loading') {
      document.addEventListener('DOMContentLoaded', function () {
        grab(); setTimeout(grab, 600); setTimeout(grab, 2000);
      }, { once: true });
    } else {
      grab(); setTimeout(grab, 600); setTimeout(grab, 2000);
    }
    // 监听 head 里新插入的 link（动态换图标的站点）
    try {
      new MutationObserver(function () { grab(); }).observe(document.head || document.documentElement, { childList: true, subtree: true });
    } catch (e) {}
  })();
})();
"#;

#[tauri::command]
#[cfg(desktop)]
fn page_pressed(app: AppHandle) {
    let _ = app.emit_to(CHROME_LABEL, "page-pressed", ());
}

/// 远程网页右键上报：只把最小上下文转给 UI，不执行任何页面动作。
#[tauri::command]
#[cfg(desktop)]
fn page_context_menu(app: AppHandle, webview: Webview, info: serde_json::Value) {
    let mut payload = info;
    let tab_id = webview.label().to_string();
    if let Some(obj) = payload.as_object_mut() {
        for key in ["linkUrl", "imageUrl", "srcUrl"] {
            let safe = obj.get(key).and_then(|v| v.as_str())
                .filter(|v| v.len() <= 4096 && (v.starts_with("http://") || v.starts_with("https://")))
                .map(|v| v.to_string())
                .unwrap_or_default();
            obj.insert(key.into(), serde_json::json!(safe));
        }
        for key in ["selection", "linkText"] {
            let mut text = obj.get(key).and_then(|v| v.as_str()).unwrap_or("").to_string();
            if text.chars().count() > 500 {
                text = text.chars().take(500).collect();
            }
            obj.insert(key.into(), serde_json::json!(text));
        }
        obj.insert("tabId".into(), serde_json::json!(tab_id));
    }
    let _ = app.emit_to(CHROME_LABEL, "page-context-menu", payload);
}

/// 页面注入脚本上报的真实 favicon URL（通用：所有 http(s) 站点）
#[tauri::command]
#[cfg(desktop)]
fn report_favicon(webview: tauri::Webview, app: AppHandle, host: String, url: String) {
    if host.is_empty() || url.is_empty() { return; }
    // 用调用方 webview 的 label（=tab id）区分图标，避免同 host 不同子系统互相覆盖
    let tab_id = webview.label().to_string();
    // 后端下载图标转 data URI：chrome 用 <img src=data:...> 显示，
    // 绕开跨域/cookie/混合内容限制（内网 IP、需登录站点的图标也能显示）。
    let app_dl = app.clone();
    let host_dl = host.clone();
    let url_dl = url.clone();
    std::thread::spawn(move || {
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(6))
            .danger_accept_invalid_certs(true)  // 内网自签证书
            .build();
        let Ok(client) = client else { return };
        let Ok(resp) = client.get(&url_dl).send() else { return };
        if !resp.status().is_success() { return; }
        // 先取 headers（bytes() 会消耗 resp）
        let mime = resp.headers().get("content-type")
            .and_then(|v| v.to_str().ok()).unwrap_or("image/png")
            .split(';').next().unwrap_or("image/png").to_string();
        let Ok(bytes) = resp.bytes() else { return };
        if bytes.is_empty() || bytes.len() > 512_000 { return; }  // 忽略超大图标
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
        let data_uri = format!("data:{};base64,{}", mime, b64);
        let _ = app_dl.emit_to(CHROME_LABEL, "favicon", serde_json::json!({ "tabId": tab_id, "host": host_dl, "url": data_uri }));
    });
}

/// 打开内置页面（settings / extensions 等）为新标签页
#[tauri::command]
#[cfg(desktop)]
fn open_internal(app: AppHandle, page: String) {
    let state = app.state::<AppState>();
    let ws = state.active_workspace.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let url = format!("trawl://{}", page);
    let _ = create_tab(&app, &state, url, ws, true);
}

// ---- 批量操作 ----

#[tauri::command]
#[cfg(desktop)]
fn close_tabs(app: AppHandle, ids: Vec<String>) {
    for id in ids {
        close_tab(&app, &id);
    }
}

/// 「全部关闭」专用：一次性清空当前工作区的所有标签，并只开一个内置新标签页。
/// 老实现循环调用 close_tab，每关掉一个活动标签就自动补一个 HOME_URL（元宝搜索），
/// 面板自己又 open_internal 开一个，于是出现「元宝搜索 + 新标签页」两个标签。
#[tauri::command]
#[cfg(desktop)]
fn close_all_tabs_and_newtab(app: AppHandle) {
    let state = app.state::<AppState>();
    let ws = state.active_workspace.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let ids: Vec<String> = state
        .tabs
        .lock()
        .unwrap()
        .iter()
        .filter(|t| t.workspace_id == ws)
        .map(|t| t.id.clone())
        .collect();
    for id in &ids {
        close_webview_later(&app, id.clone());
    }
    state.tabs.lock().unwrap_or_else(|e| e.into_inner()).retain(|t| t.workspace_id != ws);
    *state.split.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *state.active_tab.lock().unwrap_or_else(|e| e.into_inner()) = None;
    let _ = create_tab(&app, &state, "trawl://newtab".to_string(), ws, true);
    push_state(&app);
}

#[tauri::command]
#[cfg(desktop)]
fn set_pins(app: AppHandle, ids: Vec<String>, pinned: bool) {
    let state = app.state::<AppState>();
    for t in state.tabs.lock().unwrap_or_else(|e| e.into_inner()).iter_mut() {
        if ids.contains(&t.id) {
            t.pinned = pinned;
        }
    }
    push_state(&app);
}

/// 关闭其他标签页：保留指定标签，清掉同工作区的其余标签（不自动补新页）
#[tauri::command]
#[cfg(desktop)]
fn close_other_tabs(app: AppHandle, id: String) {
    let state = app.state::<AppState>();
    let ws = state.active_workspace.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let keep_exists = state.tabs.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|t| t.id == id);
    if !keep_exists {
        return;
    }
    *state.active_tab.lock().unwrap_or_else(|e| e.into_inner()) = Some(id.clone());
    let ids: Vec<String> = state
        .tabs
        .lock()
        .unwrap()
        .iter()
        .filter(|t| t.workspace_id == ws && t.id != id)
        .map(|t| t.id.clone())
        .collect();
    for tid in &ids {
        close_webview_later(&app, tid.clone());
    }
    state.tabs.lock().unwrap_or_else(|e| e.into_inner()).retain(|t| !ids.contains(&t.id));
    *state.split.lock().unwrap_or_else(|e| e.into_inner()) = None;
    refresh_view(&app);
    push_state(&app);
}

/// 复制标签页：在原标签右侧开一个同地址的新标签
#[tauri::command]
#[cfg(desktop)]
fn duplicate_tab(app: AppHandle, id: String) {
    let state = app.state::<AppState>();
    let found = state
        .tabs
        .lock()
        .unwrap()
        .iter()
        .find(|t| t.id == id)
        .map(|t| (t.url.clone(), t.workspace_id.clone()));
    let Some((url, ws)) = found else { return };
    let Ok(new_id) = create_tab(&app, &state, url, ws, true) else { return };
    // 插到原标签后面，而不是永远排在末尾
    {
        let mut tabs = state.tabs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = tabs.iter().position(|t| t.id == id) {
            if let Some(cur) = tabs.iter().position(|t| t.id == new_id) {
                let t = tabs.remove(cur);
                let target = if cur < pos { pos } else { pos + 1 };
                let target = target.min(tabs.len());
                tabs.insert(target, t);
            }
        }
    }
    push_state(&app);
}

#[tauri::command]
#[cfg(desktop)]
fn activate_tab(app: AppHandle, id: String) {
    let state = app.state::<AppState>();
    *state.active_tab.lock().unwrap_or_else(|e| e.into_inner()) = Some(id);
    refresh_view(&app);
    spawn_create(&app, |app| close_all_overlays(app));
    push_state(&app);
}

#[tauri::command]
#[cfg(desktop)]
fn close_tab_cmd(app: AppHandle, id: String) {
    close_tab(&app, &id);
}

#[tauri::command]
#[allow(non_snake_case)]
fn move_tab(app: AppHandle, id: String, beforeId: Option<String>, pinned: bool) {
    let state = app.state::<AppState>();
    let mut tabs = state.tabs.lock().unwrap_or_else(|e| e.into_inner());
    let pos = match tabs.iter().position(|t| t.id == id) {
        Some(p) => p,
        None => return,
    };
    let mut tab = tabs.remove(pos);
    tab.pinned = pinned;
    let insert_at = match &beforeId {
        Some(b) => tabs.iter().position(|t| t.id == *b).unwrap_or(tabs.len()),
        None => tabs.len(),
    };
    tabs.insert(insert_at, tab);
    drop(tabs);
    push_state(&app);
}

#[tauri::command]
#[cfg(desktop)]
fn toggle_pin(app: AppHandle, id: String) {
    let state = app.state::<AppState>();
    let mut tabs = state.tabs.lock().unwrap_or_else(|e| e.into_inner());
    let Some(pos) = tabs.iter().position(|t| t.id == id) else { return };
    let mut tab = tabs.remove(pos);
    tab.pinned = !tab.pinned;
    if tab.pinned {
        // 固定后要挪到固定区末尾，否则每次渲染顺序都不对
        let insert_at = tabs.iter().rposition(|t| t.pinned && t.workspace_id == tab.workspace_id);
        match insert_at {
            Some(i) => tabs.insert(i + 1, tab),
            None => {
                let first = tabs
                    .iter()
                    .position(|t| t.workspace_id == tab.workspace_id)
                    .unwrap_or(0);
                tabs.insert(first, tab);
            }
        }
    } else {
        tabs.push(tab);
    }
    drop(tabs);
    push_state(&app);
}

// ---- 文件夹 ----

#[tauri::command]
#[allow(non_snake_case)]
fn create_folder(app: AppHandle, name: String, workspaceId: Option<String>) -> String {
    let state = app.state::<AppState>();
    let ws = workspaceId.unwrap_or_else(|| state.active_workspace.lock().unwrap_or_else(|e| e.into_inner()).clone());
    let id = gen_id("folder");
    state.folders.lock().unwrap_or_else(|e| e.into_inner()).push(Folder {
        id: id.clone(),
        name: if name.trim().is_empty() { "新文件夹".into() } else { name.trim().to_string() },
        workspace_id: ws,
    });
    push_state(&app);
    // 返回真实 id：前端以前靠 setTimeout(150) 猜「最后一个文件夹」，并发时会挂错标签
    id
}

#[tauri::command]
#[cfg(desktop)]
fn delete_folder(app: AppHandle, id: String) {
    let state = app.state::<AppState>();
    state.folders.lock().unwrap_or_else(|e| e.into_inner()).retain(|f| f.id != id);
    for t in state.tabs.lock().unwrap_or_else(|e| e.into_inner()).iter_mut() {
        if t.folder_id.as_deref() == Some(id.as_str()) {
            t.folder_id = None;
        }
    }
    push_state(&app);
}

#[tauri::command]
#[cfg(desktop)]
fn rename_folder(app: AppHandle, id: String, name: String) {
    let state = app.state::<AppState>();
    if let Some(f) = state.folders.lock().unwrap_or_else(|e| e.into_inner()).iter_mut().find(|f| f.id == id) {
        if !name.trim().is_empty() {
            f.name = name.trim().to_string();
        }
    }
    push_state(&app);
}

#[tauri::command]
#[allow(non_snake_case)]
fn move_tab_to_folder(app: AppHandle, id: String, folderId: Option<String>) {
    let state = app.state::<AppState>();
    if let Some(t) = state.tabs.lock().unwrap_or_else(|e| e.into_inner()).iter_mut().find(|t| t.id == id) {
        t.folder_id = folderId;
        t.pinned = false;
    }
    push_state(&app);
}

// ---- Glance / 分屏已移除（v0.8 减法）----
// 相关命令已下线；状态锁恒为 None，布局计算自然退化为全幅。

// ---- 书签 ----

#[tauri::command]
fn toggle_bookmark(app: AppHandle, url: String, title: String) {
    let active_label = app.state::<AppState>()
        .active_tab
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_default();
    if app.state::<AppState>()
        .incognito_tabs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(active_label.as_str())
    {
        return;
    }
    let state = app.state::<AppState>();
    let mut bookmarks = state.bookmarks.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(pos) = bookmarks.iter().position(|b| b.url == url) {
        bookmarks.remove(pos);
    } else {
        let order = bookmarks.iter().filter(|b| b.folder.is_empty()).map(|b| b.order).max().unwrap_or(0) + 1;
        bookmarks.push(Bookmark { url, title, folder: String::new(), order });
    }
    drop(bookmarks);
    save_bookmarks(&state);
    push_state(&app);
}

#[tauri::command]
fn remove_bookmark(app: AppHandle, url: String) {
    let state = app.state::<AppState>();
    state.bookmarks.lock().unwrap_or_else(|e| e.into_inner()).retain(|b| b.url != url);
    save_bookmarks(&state);
    push_state(&app);
}

// ============ 书签文件夹管理 ============
// 文件夹是独立路径列表（bookmark_folders.json），书签通过 folder 字符串归属。
// 所有变更都同时维护「文件夹列表」与「书签的 folder 前缀」，再统一写盘+推送。

/// 新建书签文件夹。parent 为空表示根级；name 不能含 "/"；同名直接返回 false。
#[tauri::command]
fn create_bookmark_folder(app: AppHandle, parent: String, name: String) -> bool {
    let name = name.trim().to_string();
    if name.is_empty() || name.contains('/') { return false; }
    let path = if parent.is_empty() { name.clone() } else { format!("{}/{}", parent.trim_end_matches('/'), name) };
    let state = app.state::<AppState>();
    {
        let mut folders = state.bookmark_folders.lock().unwrap_or_else(|e| e.into_inner());
        if folders.contains(&path) { return false; }
        // 父路径链也要存在（理论上已存在，兜底补上）
        let segs: Vec<&str> = path.split('/').collect();
        for i in 1..segs.len() {
            let p = segs[..i].join("/");
            if !folders.contains(&p) { folders.push(p); }
        }
        folders.push(path);
        folders.sort();
    }
    save_bookmark_folders(&state);
    push_state(&app);
    true
}

/// 重命名书签文件夹：改文件夹列表里的路径 + 所有子书签/子文件夹的 folder 前缀
#[tauri::command]
fn rename_bookmark_folder(app: AppHandle, old_path: String, new_name: String) -> bool {
    let new_name = new_name.trim().to_string();
    if new_name.is_empty() || new_name.contains('/') { return false; }
    let parent = old_path.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
    let new_path = if parent.is_empty() { new_name.clone() } else { format!("{}/{}", parent, new_name) };
    if old_path == new_path { return true; }
    let state = app.state::<AppState>();
    {
        let mut folders = state.bookmark_folders.lock().unwrap_or_else(|e| e.into_inner());
        if folders.contains(&new_path) { return false; }
        let prefix = format!("{}/", old_path);
        let mut updated = Vec::new();
        for f in folders.iter() {
            if f == &old_path { updated.push(new_path.clone()); }
            else if f.starts_with(&prefix) { updated.push(format!("{}{}", new_path, &f[old_path.len()..])); }
            else { updated.push(f.clone()); }
        }
        *folders = updated;
        folders.sort();
    }
    {
        let mut bookmarks = state.bookmarks.lock().unwrap_or_else(|e| e.into_inner());
        let prefix = format!("{}/", old_path);
        for b in bookmarks.iter_mut() {
            if b.folder == old_path { b.folder = new_path.clone(); }
            else if b.folder.starts_with(&prefix) { b.folder = format!("{}{}", new_path, &b.folder[old_path.len()..]); }
        }
    }
    save_bookmark_folders(&state);
    save_bookmarks(&state);
    push_state(&app);
    true
}

/// 删除书签文件夹：目录里的书签移到父目录（不删除书签，避免误删数据），子目录一并提升到父级
#[tauri::command]
fn delete_bookmark_folder(app: AppHandle, path: String) -> bool {
    if path.is_empty() { return false; }
    let parent = path.rsplit_once('/').map(|(p, _)| p.to_string()).unwrap_or_default();
    let state = app.state::<AppState>();
    {
        let mut folders = state.bookmark_folders.lock().unwrap_or_else(|e| e.into_inner());
        let prefix = format!("{}/", path);
        // 删除本目录及子目录；父级子目录里若有同名冲突则跳过（极少见）
        folders.retain(|f| f != &path && !f.starts_with(&prefix));
    }
    {
        let mut bookmarks = state.bookmarks.lock().unwrap_or_else(|e| e.into_inner());
        let prefix = format!("{}/", path);
        for b in bookmarks.iter_mut() {
            if b.folder == path || b.folder.starts_with(&prefix) {
                b.folder = parent.clone();
            }
        }
    }
    save_bookmark_folders(&state);
    save_bookmarks(&state);
    push_state(&app);
    true
}

/// 移动书签到指定文件夹（target_folder 为空表示移到根目录）
#[tauri::command]
fn move_bookmark(app: AppHandle, url: String, target_folder: String) -> bool {
    let state = app.state::<AppState>();
    let mut found = false;
    {
        let mut bookmarks = state.bookmarks.lock().unwrap_or_else(|e| e.into_inner());
        let next_order = bookmarks.iter().filter(|x| x.folder == target_folder && x.url != url).map(|x| x.order).max().unwrap_or(0) + 1;
        let moving = bookmarks.iter().find(|b| b.url == url).map(|b| (b.folder.clone(), b.order));
        if let Some((old_folder, old_order)) = moving {
            if let Some(b) = bookmarks.iter_mut().find(|b| b.url == url) {
                b.order = if old_folder == target_folder { old_order } else { next_order };
                b.folder = target_folder.clone();
                found = true;
            }
        }
    }
    if found {
        // 目标文件夹链不存在则补建
        if !target_folder.is_empty() {
            let mut folders = state.bookmark_folders.lock().unwrap_or_else(|e| e.into_inner());
            let segs: Vec<&str> = target_folder.split('/').collect();
            for i in 1..=segs.len() {
                let p = segs[..i].join("/");
                if !folders.contains(&p) { folders.push(p); }
            }
            folders.sort();
            save_bookmark_folders(&state);
        }
        save_bookmarks(&state);
        push_state(&app);
    }
    found
}

/// 按当前文件夹可视顺序重排书签；urls 按展示顺序传入，未列出的书签排在后面。
#[tauri::command]
fn reorder_bookmarks(app: AppHandle, urls: Vec<String>, folder: String) -> bool {
    let state = app.state::<AppState>();
    {
        let mut bookmarks = state.bookmarks.lock().unwrap_or_else(|e| e.into_inner());
        let mut rank = std::collections::HashMap::new();
        for (index, url) in urls.iter().enumerate() {
            rank.entry((folder.clone(), url.clone())).or_insert(index + 1);
        }
        let mut next_order = std::collections::HashMap::new();
        let counts = {
            let mut m = std::collections::HashMap::new();
            for b in bookmarks.iter() {
                *m.entry(b.folder.clone()).or_insert(0usize) += 1;
            }
            m
        };
        for b in bookmarks.iter_mut() {
            let key = (b.folder.clone(), b.url.clone());
            let remaining = *counts.get(&b.folder).unwrap_or(&0);
            let fallback = next_order.entry(b.folder.clone()).or_insert(remaining + 1);
            b.order = match rank.get(&key) {
                Some(index) => *index,
                None => { let order = *fallback; *fallback += 1; order }
            };
        }
    }
    save_bookmarks(&state);
    push_state(&app);
    true
}

/// 修改书签标题
#[tauri::command]
fn rename_bookmark(app: AppHandle, url: String, new_title: String) -> bool {
    let new_title = new_title.trim().to_string();
    if new_title.is_empty() { return false; }
    let state = app.state::<AppState>();
    let mut found = false;
    {
        let mut bookmarks = state.bookmarks.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(b) = bookmarks.iter_mut().find(|b| b.url == url) {
            b.title = new_title;
            found = true;
        }
    }
    if found { save_bookmarks(&state); push_state(&app); }
    found
}

/// 批量删除书签：一次写盘，避免逐条删除时重复 IO（全选几百条会明显卡顿）
#[tauri::command]
fn remove_bookmarks_batch(app: AppHandle, urls: Vec<String>) -> usize {
    let state = app.state::<AppState>();
    let url_set: std::collections::HashSet<String> = urls.into_iter().collect();
    // 在同一次持锁内完成「记旧长度 → 删除 → 算差值」，避免中途其它线程增改导致计数下溢
    let removed = {
        let mut bookmarks = state.bookmarks.lock().unwrap_or_else(|e| e.into_inner());
        let before = bookmarks.len();
        bookmarks.retain(|b| !url_set.contains(&b.url));
        before.saturating_sub(bookmarks.len())
    };
    save_bookmarks(&state);
    push_state(&app);
    removed
}

// ---- 历史 ----

#[tauri::command]
fn get_history(state: State<'_, AppState>) -> Vec<HistoryEntry> {
    let mut h = state.history.lock().unwrap_or_else(|e| e.into_inner()).clone();
    h.reverse();
    h
}

#[tauri::command]
fn clear_history(app: AppHandle) {
    let state = app.state::<AppState>();
    state.history.lock().unwrap_or_else(|e| e.into_inner()).clear();
    save_history(&state);
    push_state(&app);
}

/// 删除单条历史记录（供地址栏建议逐条清除使用）
#[tauri::command]
fn remove_history_entry(app: AppHandle, url: String) {
    let state = app.state::<AppState>();
    let before = { state.history.lock().unwrap_or_else(|e| e.into_inner()).len() };
    {
        let mut h = state.history.lock().unwrap_or_else(|e| e.into_inner());
        h.retain(|e| e.url != url);
    }
    if { state.history.lock().unwrap_or_else(|e| e.into_inner()).len() } != before {
        save_history(&state);
        push_state(&app);
    }
}

// ---- 页内查找 ----

#[tauri::command]
#[cfg(desktop)]
fn find_in_page(app: AppHandle, text: String, backwards: Option<bool>) {
    let text = text.trim().to_string();
    let state = app.state::<AppState>();
    let active = state.active_tab.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let Some(id) = active else { return };
    let Some(wv) = app.get_webview(&id) else { return };
    let mut query = state.find_query.lock().unwrap_or_else(|e| e.into_inner());
    let escaped = serde_json::to_string(&text).unwrap_or_else(|_| "\"\"".to_string());
    if text.is_empty() {
        query.clear();
        drop(query);
        let _ = wv.eval("window.dispatchEvent(new CustomEvent('trawl-find',{detail:{text:''}}));");
        let _ = app.emit_to(CHROME_LABEL, "find-result-forward", serde_json::json!({ "text": "", "current": 0, "total": 0, "wrapped": false }));
        return;
    }
    let changed = *query != text;
    *query = text.to_string();
    drop(query);
    if changed {
        let init_js = format!("window.dispatchEvent(new CustomEvent('trawl-find',{{detail:{{text:{}}}}}));", escaped);
        let _ = wv.eval(&init_js);
    } else if backwards.unwrap_or(false) {
        let _ = wv.eval("window.dispatchEvent(new CustomEvent('trawl-find-prev',{}));");
    } else {
        let _ = wv.eval("window.dispatchEvent(new CustomEvent('trawl-find-next',{}));");
    }
}

#[tauri::command]
#[cfg(desktop)]
fn report_find_result(app: AppHandle, webview: Webview, text: String, current: usize, total: usize, wrapped: bool) {
    if total > 3000 || current > total { return; }
    let state = app.state::<AppState>();
    let active = state.active_tab.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if active.as_deref() != Some(webview.label()) { return; }
    let query = state.find_query.lock().unwrap_or_else(|e| e.into_inner());
    if query.is_empty() || *query != text { return; }
    let _ = app.emit_to(
        CHROME_LABEL,
        "find-result-forward",
        serde_json::json!({ "text": text, "current": current, "total": total, "wrapped": wrapped }),
    );
}

#[tauri::command]
fn show_find_result(app: AppHandle, result: serde_json::Value) {
    let app2 = app.clone();
    std::thread::spawn(move || {
        let label = {
            let state = app2.state::<AppState>();
            let guard = state.overlay.lock().unwrap_or_else(|e| e.into_inner());
            guard.by_kind("find").map(|o| o.label.clone())
        };
        if let Some(label) = label {
            let _ = app2.emit_to(&label, "find-result", result);
        }
    });
}

// ---- 工作区 ----

#[tauri::command]
#[cfg(desktop)]
fn new_workspace(app: AppHandle) {
    let state = app.state::<AppState>();
    let id = gen_id("ws");
    state.workspaces.lock().unwrap_or_else(|e| e.into_inner()).push(Workspace {
        id: id.clone(),
        name: "新工作区".to_string(),
        icon: "🌐".to_string(),
    });
    drop(state);
    switch_workspace(&app, &id);
}

#[tauri::command]
#[cfg(desktop)]
fn switch_workspace_cmd(app: AppHandle, id: String) {
    switch_workspace(&app, &id);
}

#[tauri::command]
#[cfg(desktop)]
fn close_workspace(app: AppHandle, id: String) {
    let state = app.state::<AppState>();
    if state.workspaces.lock().unwrap_or_else(|e| e.into_inner()).len() <= 1 {
        return;
    }
    let idx = state
        .workspaces
        .lock()
        .unwrap()
        .iter()
        .position(|w| w.id == id);
    if let Some(idx) = idx {
        let tab_ids: Vec<String> = state
            .tabs
            .lock()
            .unwrap()
            .iter()
            .filter(|t| t.workspace_id == id)
            .map(|t| t.id.clone())
            .collect();
        let folder_ids: Vec<String> = state
            .folders
            .lock()
            .unwrap()
            .iter()
            .filter(|f| f.workspace_id == id)
            .map(|f| f.id.clone())
            .collect();
        drop(state);
        for tid in tab_ids {
            close_tab(&app, &tid);
        }
        let state = app.state::<AppState>();
        state.folders.lock().unwrap_or_else(|e| e.into_inner()).retain(|f| !folder_ids.contains(&f.id));
        state.workspaces.lock().unwrap_or_else(|e| e.into_inner()).remove(idx);
        let was_active = state.active_workspace.lock().unwrap_or_else(|e| e.into_inner()).clone() == id;
        if was_active {
            let fallback = state
                .workspaces
                .lock()
                .unwrap()
                .get(idx.saturating_sub(1))
                .map(|w| w.id.clone());
            drop(state);
            if let Some(fid) = fallback {
                switch_workspace(&app, &fid);
            }
        } else {
            push_state(&app);
        }
    }
}

/// 关闭分组：关掉该组内所有标签页，但保留分组本身（组里留一个空白新标签页）
#[tauri::command]
#[cfg(desktop)]
fn close_group_tabs(app: AppHandle, id: String) {
    let state = app.state::<AppState>();
    let tab_ids: Vec<String> = state
        .tabs
        .lock()
        .unwrap()
        .iter()
        .filter(|t| t.workspace_id == id)
        .map(|t| t.id.clone())
        .collect();
    for tid in tab_ids {
        close_tab(&app, &tid);
    }
    let state = app.state::<AppState>();
    // 组空了以后补一个空白新标签页，避免切过去是一片空白
    let empty = !state.tabs.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|t| t.workspace_id == id);
    if empty {
        let _ = create_tab(&app, &state, "trawl://newtab".to_string(), id, true);
    }
    push_state(&app);
}

/// 重命名工作区（标签分组面板顶部的「为分组命名」）
#[tauri::command]
#[cfg(desktop)]
fn rename_workspace(app: AppHandle, id: String, name: String) {
    let state = app.state::<AppState>();
    let name = name.trim().to_string();
    if name.is_empty() { return; }
    {
        let mut workspaces = state.workspaces.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ws) = workspaces.iter_mut().find(|w| w.id == id) {
            ws.name = name;
        } else {
            return;
        }
    }
    save_state(&app);
    push_state(&app);
}

/// 取消分组：保留组内标签，把它们并入另一个工作区后删掉当前分组。
/// 与「删除分组」(close_workspace) 的区别是后者会把组内标签一起关掉。
#[tauri::command]
#[cfg(desktop)]
fn ungroup_workspace(app: AppHandle, id: String) {
    let state = app.state::<AppState>();
    let target = {
        let workspaces = state.workspaces.lock().unwrap_or_else(|e| e.into_inner());
        if workspaces.len() <= 1 { return; }
        workspaces.iter().find(|w| w.id != id).map(|w| w.id.clone())
    };
    let Some(target) = target else { return };
    {
        let mut tabs = state.tabs.lock().unwrap_or_else(|e| e.into_inner());
        for t in tabs.iter_mut() {
            if t.workspace_id == id { t.workspace_id = target.clone(); }
        }
        let mut folders = state.folders.lock().unwrap_or_else(|e| e.into_inner());
        for f in folders.iter_mut() {
            if f.workspace_id == id { f.workspace_id = target.clone(); }
        }
    }
    state.workspaces.lock().unwrap_or_else(|e| e.into_inner()).retain(|w| w.id != id);
    if *state.active_workspace.lock().unwrap_or_else(|e| e.into_inner()) == id {
        *state.active_workspace.lock().unwrap_or_else(|e| e.into_inner()) = target;
    }
    save_state(&app);
    push_state(&app);
    refresh_view(&app);
}

#[tauri::command]
#[cfg(desktop)]
fn navigate(app: AppHandle, input: String) {
    let state = app.state::<AppState>();
    let settings = state.settings.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let target = resolve_input(&input, &settings);
    let active = state.active_tab.lock().unwrap_or_else(|e| e.into_inner()).clone();
    match active {
        Some(id) => {
            {
                let mut tabs = state.tabs.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(t) = tabs.iter_mut().find(|t| t.id == id) {
                    t.url = target.clone();
                    t.loading = true;
                    // 内部页标题由 Rust 侧管理（on_document_title_changed 会跳过内部标题），
                    // 这里主动设置，避免从外部网页返回首页时标签卡在旧标题。
                    if target == "trawl://newtab" {
                        t.title = "新标签页".to_string();
                    } else if target.starts_with("trawl://settings") {
                        t.title = "设置".to_string();
                    } else if target == "trawl://passwords" {
                        t.title = "密码管理工具".to_string();
                    }
                }
            }
            // 内部页（trawl://newtab 等）必须经过 webview_url 转成实际 html 路径，
            // 直接 navigate trawl:// 协议不会加载内置页（首页按钮覆盖当前标签要用）。
            let target_url = if target.starts_with("trawl://") {
                match webview_url(&target) {
                    Ok(WebviewUrl::External(u)) => u,
                    _ => {
                        debug_log(&format!("navigate 内部页解析失败 {}", target));
                        return;
                    }
                }
            } else {
                match target.parse() {
                    Ok(u) => u,
                    Err(e) => {
                        debug_log(&format!("navigate 解析失败 {}: {}", target, e));
                        return;
                    }
                }
            };
            match app.get_webview(&id) {
                Some(wv) => {
                    let _ = wv.navigate(target_url);
                }
                None => {
                    // 懒创建：该标签还没有 webview，交给工作线程补建
                    refresh_view(&app);
                }
            }
            push_state(&app);
        }
        None => {
            let ws = state.active_workspace.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let _ = create_tab(&app, &state, target, ws, true);
        }
    }
}

#[tauri::command]
#[cfg(desktop)]
fn nav_back(app: AppHandle) {
    let state = app.state::<AppState>();
    let active = state.active_tab.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(id) = active {
        if let Some(wv) = app.get_webview(&id) {
            let _ = wv.eval("history.back()");
        }
    }
}

#[tauri::command]
#[cfg(desktop)]
fn nav_forward(app: AppHandle) {
    let state = app.state::<AppState>();
    let active = state.active_tab.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(id) = active {
        if let Some(wv) = app.get_webview(&id) {
            let _ = wv.eval("history.forward()");
        }
    }
}

#[tauri::command]
#[cfg(desktop)]
fn stop_loading(app: AppHandle) {
    let state = app.state::<AppState>();
    let active = state.active_tab.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(id) = active {
        if let Some(wv) = app.get_webview(&id) {
            let _ = wv.eval("try{window.stop()}catch(e){}");
        }
    }
}

#[tauri::command]
#[cfg(desktop)]
fn nav_reload(app: AppHandle) {
    let state = app.state::<AppState>();
    let active = state.active_tab.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(id) = active {
        if let Some(wv) = app.get_webview(&id) {
            let _ = wv.reload();
        }
    }
}

#[tauri::command]
#[cfg(desktop)]
fn layout(app: AppHandle, x: f64, y: f64, width: f64, height: f64) {
    let state = app.state::<AppState>();
    *state.layout.lock().unwrap_or_else(|e| e.into_inner()) = (x, y, width, height);
    if missing_webview(&app, &state) {
        refresh_view(&app);
    } else {
        show_active_tab(&app, &state);
    }
}

#[tauri::command]
fn get_settings(state: State<'_, AppState>) -> Settings {
    state.settings.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

#[tauri::command]
fn save_settings(app: AppHandle, settings: Settings) {
    let state = app.state::<AppState>();
    // 校验：丢弃空名称/空模板的引擎（用户手滑或外部改文件），确保至少有一个可用引擎
    let mut settings = settings;
    settings
        .engines
        .retain(|e| !e.name.trim().is_empty() && !e.template.trim().is_empty());
    if settings.engines.is_empty() {
        settings.engines = Settings::default().engines;
    }
    // 校验：默认引擎必须在列表中
    if !settings.engines.iter().any(|e| e.name == settings.default_engine) {
        settings.default_engine = settings.engines.first().map(|e| e.name.clone()).unwrap_or_default();
    }
    *state.settings.lock().unwrap_or_else(|e| e.into_inner()) = settings.clone();
    let file = data_root().join(SETTINGS_FILE);
    if let Ok(json) = serde_json::to_string(&settings) {
        if let Err(e) = write_atomic(&file, &json) { debug_log(&format!("写盘失败: {}", e)); }
    }
    push_state(&app);
}

/// 恢复全部设置到出厂状态（「重置设置」页面用）
#[tauri::command]
fn reset_settings(app: AppHandle) -> Settings {
    let state = app.state::<AppState>();
    let fresh = Settings::default();
    *state.settings.lock().unwrap_or_else(|e| e.into_inner()) = fresh.clone();
    if let Ok(json) = serde_json::to_string(&fresh) {
        if let Err(e) = write_atomic(&data_root().join(SETTINGS_FILE), &json) { debug_log(&format!("写盘失败: {}", e)); }
    }
    push_state(&app);
    fresh
}

/// 开机自启：Windows 写 HKCU Run，macOS 写用户 LaunchAgents，不额外引第三方插件
#[tauri::command]
#[cfg(desktop)]
fn set_autostart(app: AppHandle, enable: bool) -> Result<(), String> {
    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var("HOME").map_err(|_| "找不到 HOME".to_string())?;
        let dir = std::path::PathBuf::from(home).join("Library/LaunchAgents");
        std::fs::create_dir_all(&dir).map_err(|e| format!("创建 LaunchAgents 目录失败: {}", e))?;
        let plist = dir.join("com.trawl.browser.plist");
        if enable {
            let escaped = exe.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
            let xml = format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict><key>Label</key><string>com.trawl.browser</string><key>ProgramArguments</key><array><string>{}</string></array><key>RunAtLoad</key><true/></dict></plist>\n",
                escaped
            );
            std::fs::write(&plist, xml).map_err(|e| format!("写入自启配置失败: {}", e))?;
        } else {
            let _ = std::fs::remove_file(&plist);
        }
    }
    #[cfg(windows)]
    {
        // 直接写注册表，避免 reg.exe 子进程在某些环境被拦截（返回 code=1、值写成空串）
        let result = (|| -> Result<(), String> {
            use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE};
            use winreg::RegKey;
            let hkcu = RegKey::predef(HKEY_CURRENT_USER);
            let key = r"Software\Microsoft\Windows\CurrentVersion\Run";
            let (k, _) = hkcu
                .create_subkey_with_flags(key, KEY_READ | KEY_SET_VALUE)
                .map_err(|e| format!("open key: {}", e))?;
            if enable {
                k.set_value("Trawl", &exe)
                    .map_err(|e| format!("set value: {}", e))?;
            } else {
                let _ = k.delete_value("Trawl");
            }
            Ok(())
        })();
        match result {
            Ok(()) => debug_log(&format!("autostart enable={} exe=`{}` ok", enable, exe)),
            Err(e) => {
                debug_log(&format!("autostart enable={} failed: {}", enable, e));
                return Err(format!("设置开机自启失败：{}", e));
            }
        }
    }
    let state = app.state::<AppState>();
    let mut s = state.settings.lock().unwrap_or_else(|e| e.into_inner()).clone();
    s.autostart = enable;
    *state.settings.lock().unwrap_or_else(|e| e.into_inner()) = s.clone();
    if let Ok(json) = serde_json::to_string(&s) {
        if let Err(e) = write_atomic(&data_root().join(SETTINGS_FILE), &json) { debug_log(&format!("写盘失败: {}", e)); }
    }
    push_state(&app);
    Ok(())
}

/// 打开 Windows「默认应用」设置页，方便把 Trawl 设为默认浏览器
#[tauri::command]
#[cfg(desktop)]
fn open_default_apps() {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", "ms-settings:defaultapps"])
            .creation_flags(0x08000000)
            .spawn();
    }
}

// ==================== 扩展程序 ====================

#[tauri::command]
fn get_extensions() -> Vec<ExtensionItem> {
    load_json_list::<ExtensionItem>(EXTENSIONS_FILE).unwrap_or_else(default_extensions)
}

#[tauri::command]
fn save_extensions(_app: AppHandle, list: Vec<ExtensionItem>) {
    if let Ok(json) = serde_json::to_string(&list) {
        if let Err(e) = write_atomic(&data_root().join(EXTENSIONS_FILE), &json) { debug_log(&format!("写盘失败: {}", e)); }
    }
}

/// 阅读模式注入脚本：抽出正文（article/main/[role=main]/body）重排为干净的阅读版。
/// __W__ 会被替换成插件配置的正文宽度（680/820/960）。
const READER_JS: &str = r#"(() => {
  const root = document.querySelector('article') || document.querySelector('main')
    || document.querySelector('[role="main"]') || document.body;
  const title = document.title || '';
  const html = root.innerHTML;
  document.open();
  document.write('<!DOCTYPE html><html><head><meta charset="utf-8"><title>' + title
    + ' · 阅读模式</title><style>'
    + 'body{margin:0;background:#faf9f5;color:#232323}'
    + 'main{max-width:__W__px;margin:0 auto;padding:52px 24px 80px;'
    + 'font:16px/1.9 -apple-system,"Segoe UI","Microsoft YaHei",sans-serif}'
    + 'h1{font-size:26px;line-height:1.4;margin:0 0 8px}'
    + '.trawl-reader-meta{color:#8a8a80;font-size:13px;border-bottom:1px solid #e5e2d8;padding-bottom:14px;margin-bottom:26px}'
    + 'img,video{max-width:100%;height:auto;border-radius:6px}'
    + 'pre{overflow:auto;background:#f1efe6;padding:12px;border-radius:8px;font-size:13px}'
    + 'a{color:#2f7d5d}blockquote{border-left:3px solid #d8d4c4;margin:0;padding:2px 16px;color:#555}'
    + '</style></head><body><main><h1>' + title + '</h1>'
    + '<div class="trawl-reader-meta">阅读模式 · 关闭请从「更多菜单」再点一次阅读模式</div>'
    + html + '</main></body></html>');
  document.close();
})()"#;

/// 关闭确认：用户在 chrome 确认框里点了「全部关闭」，放行真正的窗口关闭
#[tauri::command]
#[cfg(desktop)]
fn force_close_app(app: AppHandle) {
    CLOSE_BYPASS.store(true, Ordering::SeqCst);
    // 主窗口是纯 Window（非 WebviewWindow），必须用 get_window
    if let Some(w) = app.get_window("main") {
        let _ = w.close();
    }
}

/// 新标签页打开 URL（网页翻译插件「结果在新标签页打开」等场景用）
#[tauri::command]
#[cfg(desktop)]
fn navigate_new_tab(app: AppHandle, input: String) {
    let state = app.state::<AppState>();
    let settings = state.settings.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let url = resolve_input(&input, &settings);
    let ws = state.active_workspace.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let _ = create_tab(&app, &state, url, ws, true);
}

/// 阅读模式开关：开启注入阅读版式，再次执行时刷新页面还原
#[tauri::command]
#[cfg(desktop)]
fn toggle_reader(app: AppHandle, id: String) {
    let on = builtin_ext("trawl-reading")
        .map(|x| x.enabled)
        .unwrap_or(false);
    if !on {
        let app2 = app.clone();
        std::thread::spawn(move || {
            let _ = app2.emit_to(CHROME_LABEL, "ext-toast", "阅读模式插件未开启，请在扩展程序页打开");
        });
        return;
    }
    // 前端传来的 tab id 同时就是 webview label（create_tab 用 id.to_string() 建 webview）
    let label = id;
    let state = app.state::<AppState>();
    let was_reader = state.reader_tabs.lock().unwrap_or_else(|e| e.into_inner()).remove(&label).is_some();
    // 前端传来的 tab id 就是 webview label（spawn_tab_webview 用 id 建 webview），
    // 用 Manager::get_webview 查（child webview 不在 window.webview_windows() 集合里）
    let found = app.get_webview(&label);
    let Some(wv) = found else {
        let tabs: Vec<String> = state
            .tabs
            .lock()
            .unwrap()
            .iter()
            .map(|t| t.id.clone())
            .collect();
        debug_log(&format!(
            "reader: no webview for label={} tabs={:?}",
            label, tabs
        ));
        return;
    };
    if was_reader {
        let _ = wv.reload();
        debug_log("reader: reload to exit");
    } else {
        let width = match builtin_ext("trawl-reading") {
            Some(x) => match x.cfg.get("width").and_then(|v| v.as_str()) {
                Some(s) => s.to_string(),
                None => "820".to_string(),
            },
            None => "820".to_string(),
        };
        let js = READER_JS.replace("__W__", &width);
        match wv.eval(&js) {
            Ok(()) => debug_log(&format!("reader: eval ok label={} width={}", label, width)),
            Err(e) => debug_log(&format!("reader: eval err {:?}", e)),
        }
        state.reader_tabs.lock().unwrap_or_else(|e| e.into_inner()).insert(label, true);
    }
}

// ==================== 页内沉浸式翻译 ====================
//
// 注入脚本只负责在页面内收集段落、展示双语对照；实际翻译经后端 translate_text 完成：
//   后端按 Azure → 百度 → MyMemory → B站 → Google 自动降级，均不需要用户配置。
// 旧版在页面内 fetch 微软/Google 的架构已废弃（见下方注释）。脚本自带开关：再次注入即为还原。
const IMMERSIVE_JS: &str = r#"(() => {
  if (window.__trawlTrActive) {
    document.querySelectorAll('.trawl-tr-block').forEach(n => n.remove());
    document.querySelectorAll('.trawl-tr-panel').forEach(n => n.remove());
    window.__trawlTrActive = false;
    return 'off';
  }
  window.__trawlTrActive = true;
  const TO0 = __TO__;
  const LANGS = { zh: '中文（简体）', en: 'English', ja: '日本語', ko: '한국어' };

  const panel = document.createElement('div');
  panel.className = 'trawl-tr-panel';
  panel.style.cssText = 'position:fixed;top:14px;right:14px;z-index:2147483647;background:#fff;'
    + 'border:1px solid #e3e7ec;border-radius:12px;box-shadow:0 10px 30px rgba(16,24,40,.20);'
    + 'padding:12px 14px;font:13px/1.6 "Segoe UI","Microsoft YaHei",sans-serif;color:#1f2329;width:236px;';
  panel.innerHTML = '<div style="display:flex;align-items:center;gap:8px">'
    + '<b style="flex:1;font-size:13px">Trawl 网页翻译</b>'
    + '<span class="tt-close" style="cursor:pointer;color:#8a94a0;font-size:16px;line-height:1;padding:0 2px">×</span></div>'
    + '<div style="display:flex;gap:6px;align-items:center;margin-top:10px">'
    + '<span style="color:#6b7480;font-size:12px;flex-shrink:0">翻译成</span>'
    + '<select class="tt-lang" style="flex:1;height:28px;border:1px solid #d6dde3;border-radius:7px;'
    + 'font:12px sans-serif;background:#fff"></select></div>'
    + '<button class="tt-go" style="width:100%;margin-top:10px;height:30px;border:none;border-radius:8px;'
    + 'background:#10b981;color:#fff;font:12.5px sans-serif;cursor:pointer">翻译此页</button>'
    + '<div class="tt-stat" style="margin-top:8px;color:#8a94a0;font-size:11.5px">正在获取翻译服务…</div>';
  document.documentElement.appendChild(panel);
  const sel = panel.querySelector('.tt-lang');
  for (const [k, label] of Object.entries(LANGS)) {
    const o = document.createElement('option'); o.value = k; o.textContent = label; sel.appendChild(o);
  }
  sel.value = LANGS[TO0] ? TO0 : 'zh';
  const goBtn = panel.querySelector('.tt-go');
  const stat = panel.querySelector('.tt-stat');
  const closeAll = () => {
    document.querySelectorAll('.trawl-tr-block').forEach(n => n.remove());
    panel.remove();
    window.__trawlTrActive = false;
  };
  panel.querySelector('.tt-close').onclick = closeAll;
  goBtn.onclick = () => { translateAll(sel.value); };
  sel.onchange = () => { if (window.__trawlTrDone) translateAll(sel.value); };

  function collect() {
    const tags = 'p,h1,h2,h3,h4,h5,h6,li,dd,dt,blockquote,figcaption,td,th,caption';
    const out = [];
    for (const el of document.querySelectorAll(tags)) {
      if (el.closest('.trawl-tr-panel') || el.closest('.trawl-tr-block')) continue;
      if (el.querySelector('.trawl-tr-block')) continue;
      if (el.offsetParent === null && getComputedStyle(el).position !== 'fixed') continue;
      const txt = (el.innerText || '').trim();
      if (txt.length < 2 || txt.length > 4000) continue;
      if (/^(https?:\/\/|[\w.+-]+@[\w-]+\.)|^[\d\s.:,%\-/]+$/.test(txt)) continue;
      // 只取元素自身的直接文本太少的跳过（纯容器）
      out.push(el);
    }
    return out;
  }

  // 翻译统一走后端代理：后端用 reqwest 直连翻译服务，不受网页 CORS 限制，
  // 后端多通道自动降级：Azure → 百度 → MyMemory → B站 → Google。
  // 旧版在页面内 fetch 微软/Google 的架构已废弃：微软 Edge 免费令牌端点已于
  // 2026-07 下线，Google 国内不可达，页面内跨域 fetch 还被 CORS 拦截。
  const invokeTr = (() => {
    try {
      const it = window.__TAURI_INTERNALS__;
      return it && typeof it.invoke === 'function' ? it.invoke : null;
    } catch (e) { return null; }
  })();
  let channel = '';
  async function translateBatch(texts, to) {
    if (!invokeTr) throw new Error('翻译桥不可用');
    const outs = await invokeTr('translate_text', { texts, to });
    if (!Array.isArray(outs) || outs.length !== texts.length) {
      throw new Error('译文格式异常');
    }
    channel = '智能翻译';
    return outs;
  }

  let running = false;
  async function translateAll(to) {
    if (running) return;
    running = true;
    window.__trawlTrDone = false;
    goBtn.textContent = '翻译中…';
    document.querySelectorAll('.trawl-tr-block').forEach(n => n.remove());
    try {
      const els = collect();
      // 分批：每批最多 40 条 / 6000 字符，串行发送避免限流
      const batches = [];
      let cur = [], len = 0;
      for (const el of els) {
        const t = (el.innerText || '').trim();
        if (cur.length >= 40 || len + t.length > 6000) { batches.push(cur); cur = []; len = 0; }
        cur.push(el); len += t.length;
      }
      if (cur.length) batches.push(cur);
      let done = 0;
      stat.textContent = '待翻译 ' + els.length + ' 个段落';
      for (const batch of batches) {
        const texts = batch.map(el => (el.innerText || '').trim());
        const outs = await translateBatch(texts, to);
        for (let i = 0; i < batch.length; i++) {
          const el = batch[i];
          const t = (outs[i] || '').trim();
          if (!t || t === texts[i]) continue;
          const block = document.createElement('div');
          block.className = 'trawl-tr-block';
          block.style.cssText = 'margin:4px 0 0;color:#2563eb;font-size:.97em;line-height:1.7;'
            + 'user-select:text;cursor:auto;';
          block.textContent = t;
          const tag = el.tagName;
          if (tag === 'TD' || tag === 'TH' || tag === 'LI' || tag === 'DD' || tag === 'DT'
            || tag === 'BLOCKQUOTE' || tag === 'FIGCAPTION' || tag === 'CAPTION') {
            el.appendChild(block);
          } else {
            el.after(block);
          }
        }
        done += batch.length;
        stat.textContent = '已翻译 ' + done + ' / ' + els.length;
      }
      window.__trawlTrDone = true;
      stat.textContent = (channel || '翻译') + ' · 已译 ' + els.length + ' 段（双语对照）';
      goBtn.textContent = '还原页面';
    } catch (e) {
      const reason = (e && e.message) ? String(e.message) : String(e || '');
      stat.textContent = reason
        ? ('翻译失败：' + reason.slice(0, 60) + '，请检查网络后重试')
        : '翻译服务暂不可用，请检查网络后重试';
      goBtn.textContent = '重试';
    }
    running = false;
  }
  translateAll(sel.value);
})()"#;

/// 翻译默认目标语言码 → 各翻译服务接受的语言码
fn tr_lang_code(to: &str) -> &'static str {
    match to {
        "zh" | "zh-Hans" => "zh",
        "zh-TW" | "zh-Hant" => "zh-TW",
        "en" => "en",
        "ja" => "ja",
        "ko" => "ko",
        "fr" => "fr",
        "de" => "de",
        "es" => "es",
        "ru" => "ru",
        _ => "zh",
    }
}

/// 从编号文本里解析译文，按原顺序返回。
///  LLM 返回形如 "1|译文\n2|译文"，逐行解析编号；缺失的条目回退为空串，
///  由调用方决定是否保留原文。
fn parse_numbered_translation(raw: &str, count: usize) -> Vec<String> {
    let mut out = vec![String::new(); count];
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() { continue; }
        // 支持 "1|xxx"、"1. xxx"、"1、xxx" 等常见编号格式
        let sep = line.find(|c| c == '|' || c == '.');
        let Some(pos) = sep.or_else(|| line.find('、')) else { continue };
        let num_part = line[..pos].trim().trim_start_matches('#').trim();
        if let Ok(n) = num_part.parse::<usize>() {
            if n >= 1 && n <= count {
                let val = line[pos + 1..].trim().trim_matches('"').to_string();
                out[n - 1] = val;
            }
        }
    }
    out
}

/// 翻译服务凭据：DPAPI 加密存于用户数据目录，绝不写入项目源码/报告。
/// 由安装时/首次配置写入；这里只读取并解密。
#[derive(serde::Deserialize, Default, Clone)]
struct TranslateCredentials {
    #[serde(default)] baidu_appid: String,
    #[serde(default)] baidu_secret: String,
    #[serde(default)] azure_key: String,
    #[serde(default)] azure_endpoint: String,
    #[serde(default)] azure_region: String,
}

#[cfg(windows)]
const TRANSLATE_ENTROPY: &[u8] = b"trawl-translate-credentials-v1";
const TRANSLATE_CRED_FILE: &str = "translate-credentials.enc";

/// 读取并解密翻译凭据（Windows DPAPI CurrentUser + 独立 entropy）。
#[cfg(windows)]
fn load_translate_credentials() -> TranslateCredentials {
    use windows::Win32::Security::Cryptography::{CryptUnprotectData, CRYPT_INTEGER_BLOB};
    use base64::Engine;
    let path = data_root().join(TRANSLATE_CRED_FILE);
    let b64 = match std::fs::read_to_string(&path) { Ok(s) => s.trim().to_string(), Err(_) => return TranslateCredentials::default() };
    let mut bytes = match base64::engine::general_purpose::STANDARD.decode(b64.as_bytes()) { Ok(b) => b, Err(_) => return TranslateCredentials::default() };
    if bytes.is_empty() { return TranslateCredentials::default(); }
    let data = CRYPT_INTEGER_BLOB { cbData: bytes.len() as u32, pbData: bytes.as_mut_ptr() };
    let entropy = CRYPT_INTEGER_BLOB {
        cbData: TRANSLATE_ENTROPY.len() as u32,
        pbData: TRANSLATE_ENTROPY.as_ptr() as *mut u8,
    };
    let mut out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
    unsafe {
        if CryptUnprotectData(&data, None, Some(&entropy), None, None, 0, &mut out).is_err() {
            return TranslateCredentials::default();
        }
    }
    let slice = unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize) };
    let json = String::from_utf8_lossy(slice).to_string();
    unsafe { let _ = windows::Win32::Foundation::LocalFree(Some(windows::Win32::Foundation::HLOCAL(out.pbData as *mut _))); }
    serde_json::from_str(&json).unwrap_or_default()
}

#[cfg(not(windows))]
fn load_translate_credentials() -> TranslateCredentials { TranslateCredentials::default() }

/// Azure Translator（官方 F0/付费 Key）：微软同款引擎，质量最稳。
#[cfg(desktop)]
fn translate_via_azure(texts: &[String], to: &str, cred: &TranslateCredentials) -> Result<Vec<String>, String> {
    if cred.azure_key.is_empty() { return Err("未配置 Azure Key".to_string()); }
    let client = reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(25))
        .build()
        .map_err(|e| format!("client: {}", e))?;
    let lang = match tr_lang_code(to) {
        "zh" => "zh-Hans",
        "zh-TW" => "zh-Hant",
        other => other,
    };
    let endpoint = if cred.azure_endpoint.is_empty() {
        "https://api.cognitive.microsofttranslator.com".to_string()
    } else {
        cred.azure_endpoint.trim_end_matches('/').to_string()
    };
    let payload: Vec<serde_json::Value> = texts.iter().map(|t| serde_json::json!({ "Text": t })).collect();
    // 不传 from：让 Azure 自动检测源语言。传 from=auto 在部分订阅上会报 400035
    // "The source language is not valid"，实测省略后正常返回 detectedLanguage。
    let mut req = client
        .post(format!("{}/translate", endpoint))
        .query(&[("api-version", "3.0"), ("to", lang)])
        .header("Ocp-Apim-Subscription-Key", cred.azure_key.as_str())
        .header("Content-Type", "application/json");
    if !cred.azure_region.is_empty() {
        req = req.header("Ocp-Apim-Subscription-Region", cred.azure_region.as_str());
    }
    let resp = req.json(&payload).send().map_err(|e| format!("请求失败: {}", e))?;
    if resp.status().as_u16() == 429 { return Err("Azure 免费额度已用完".to_string()); }
    if !resp.status().is_success() { return Err(format!("HTTP {}", resp.status().as_u16())); }
    let data: serde_json::Value = resp.json().map_err(|e| format!("响应解析: {}", e))?;
    let arr = data.as_array().ok_or_else(|| "响应格式异常".to_string())?;
    if arr.len() != texts.len() { return Err("译文数量不匹配".to_string()); }
    let out: Vec<String> = arr.iter()
        .map(|item| item["translations"][0]["text"].as_str().unwrap_or("").to_string())
        .collect();
    if out.iter().all(|s| s.is_empty()) { return Err("译文为空".to_string()); }
    Ok(out)
}

fn csv_cell(value: &str) -> String {
    let mut escaped = value.replace('"', "\"\"");
    if escaped.starts_with('=') || escaped.starts_with('+') || escaped.starts_with('-') || escaped.starts_with('@') {
        escaped.insert(0, '\'');
    }
    if escaped.contains(',') || escaped.contains('"') || escaped.contains('\n') || escaped.contains('\r') {
        format!("\"{}\"", escaped)
    } else {
        escaped
    }
}

fn html_escape(value: &str) -> String {
    value.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// 导出书签为 Netscape HTML（Chrome/Edge/Firefox 通用格式）
#[tauri::command]
#[cfg(desktop)]
fn export_bookmarks_html(app: AppHandle) -> Result<String, String> {
    let state = app.state::<AppState>();
    let bookmarks = state.bookmarks.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let folders = state.bookmark_folders.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let mut lines = vec![
        "<!DOCTYPE NETSCAPE-Bookmark-file-1>".to_string(),
        "<!-- This is an automatically generated file. -->".to_string(),
        "<META HTTP-EQUIV=\"Content-Type\" CONTENT=\"text/html; charset=UTF-8\">".to_string(),
        "<TITLE>Bookmarks</TITLE>".to_string(),
        "<H1>Bookmarks</H1>".to_string(),
        "<DL><p>".to_string(),
    ];
    let mut group: std::collections::BTreeMap<String, Vec<Bookmark>> = std::collections::BTreeMap::new();
    for b in bookmarks {
        group.entry(b.folder.clone()).or_default().push(b);
    }
    for items in group.values_mut() {
        items.sort_by(|a, b| a.order.cmp(&b.order).then_with(|| a.title.cmp(&b.title)).then_with(|| a.url.cmp(&b.url)));
    }
    let mut folder_paths: Vec<String> = folders;
    for path in group.keys() {
        if !path.is_empty() && !folder_paths.contains(path) {
            folder_paths.push(path.clone());
        }
    }
    folder_paths.sort();
    let mut all_paths: Vec<String> = folder_paths.iter().cloned().chain(group.keys().filter(|p| !p.is_empty()).cloned()).collect();
    all_paths.sort();
    all_paths.dedup();
    let mut opens = 0usize;
    let mut previous: Vec<String> = Vec::new();
    for path in all_paths {
        let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        if segs.is_empty() { continue; }
        let mut common = 0usize;
        while common < previous.len() && common < segs.len() && previous[common] == segs[common] {
            common += 1;
        }
        while opens > common {
            lines.push("</DL><p>".into());
            opens -= 1;
        }
        for depth in common..segs.len() {
            lines.push(format!("<DT><H3>{}</H3>", html_escape(segs[depth])));
            lines.push("<DL><p>".into());
            opens += 1;
        }
        if let Some(items) = group.get(&path) {
            for b in items {
                lines.push(format!(
                    "<DT><A HREF=\"{}\">{}</A>",
                    html_escape(&b.url),
                    html_escape(&b.title)
                ));
            }
        }
        previous = segs.iter().map(|s| s.to_string()).collect();
    }
    while opens > 0 {
        lines.push("</DL><p>".into());
        opens -= 1;
    }
    if let Some(items) = group.get("") {
        for b in items {
            lines.push(format!(
                "<DT><A HREF=\"{}\">{}</A>",
                html_escape(&b.url),
                html_escape(&b.title)
            ));
        }
    }
    lines.push("</DL><p>".into());
    let dir = app.path().download_dir().map_err(|e| format!("获取下载目录失败: {}", e))?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建目录失败: {}", e))?;
    let path = dir.join(format!("trawl-bookmarks-{}.html", now_ts()));
    let text = lines.join("\r\n");
    write_atomic(&path, &text).map_err(|e| format!("写盘失败: {}", e))?;
    Ok(path.to_string_lossy().into_owned())
}

/// 导出密码为 Chrome 兼容 CSV：name,url,username,password
#[tauri::command]
#[cfg(desktop)]
fn export_passwords_csv(app: AppHandle, session: String) -> Result<String, String> {
    pw_consume_session(&app, "EXPORT", &session)?;
    let records = load_pw_records();
    let mut lines = vec!["name,url,username,password".to_string()];
    for r in records {
        let password = pw_unprotect(&r.id, &r.blob).unwrap_or_default();
        lines.push([
            csv_cell(if r.note.trim().is_empty() { &r.site } else { r.note.trim() }),
            csv_cell(&r.site),
            csv_cell(&r.username),
            csv_cell(&password),
        ].join(","));
    }
    let dir = app.path().download_dir().map_err(|e| format!("获取下载目录失败: {}", e))?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建目录失败: {}", e))?;
    let path = dir.join(format!("trawl-passwords-{}.csv", now_ts()));
    write_atomic(&path, &lines.join("\r\n")).map_err(|e| format!("写盘失败: {}", e))?;
    let out = path.to_string_lossy().into_owned();
    notify_status(&app, "密码导出完成", "CSV 已写入下载目录，请妥善保管");
    Ok(out)
}

/// 百度翻译官方 API：APPID + 密钥，签名 MD5(appid + q + salt + secret)。
#[cfg(desktop)]
fn translate_via_baidu(texts: &[String], to: &str, cred: &TranslateCredentials) -> Result<Vec<String>, String> {
    if cred.baidu_appid.is_empty() || cred.baidu_secret.is_empty() { return Err("未配置百度翻译凭据".to_string()); }
    use std::time::{SystemTime, UNIX_EPOCH};
    let client = reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(25))
        .build()
        .map_err(|e| format!("client: {}", e))?;
    let target = match tr_lang_code(to) {
        "zh" | "zh-TW" => "zh",
        other => other,
    };
    // 简单 MD5 实现（避免为 4 个凭据新增依赖）
    fn md5_hex(input: &str) -> String {
        // 使用一个最小的 MD5 实现
        fn md5(data: &[u8]) -> [u8; 16] {
            const S: [u32; 64] = [
                7,12,17,22,7,12,17,22,7,12,17,22,7,12,17,22,
                5,9,14,20,5,9,14,20,5,9,14,20,5,9,14,20,
                4,11,16,23,4,11,16,23,4,11,16,23,4,11,16,23,
                6,10,15,21,6,10,15,21,6,10,15,21,6,10,15,21];
            const K: [u32; 64] = [
                0xd76aa478,0xe8c7b756,0x242070db,0xc1bdceee,0xf57c0faf,0x4787c62a,0xa8304613,0xfd469501,
                0x698098d8,0x8b44f7af,0xffff5bb1,0x895cd7be,0x6b901122,0xfd987193,0xa679438e,0x49b40821,
                0xf61e2562,0xc040b340,0x265e5a51,0xe9b6c7aa,0xd62f105d,0x02441453,0xd8a1e681,0xe7d3fbc8,
                0x21e1cde6,0xc33707d6,0xf4d50d87,0x455a14ed,0xa9e3e905,0xfcefa3f8,0x676f02d9,0x8d2a4c8a,
                0xfffa3942,0x8771f681,0x6d9d6122,0xfde5380c,0xa4beea44,0x4bdecfa9,0xf6bb4b60,0xbebfbc70,
                0x289b7ec6,0xeaa127fa,0xd4ef3085,0x04881d05,0xd9d4d039,0xe6db99e5,0x1fa27cf8,0xc4ac5665,
                0xf4292244,0x432aff97,0xab9423a7,0xfc93a039,0x655b59c3,0x8f0ccc92,0xffeff47d,0x85845dd1,
                0x6fa87e4f,0xfe2ce6e0,0xa3014314,0x4e0811a1,0xf7537e82,0xbd3af235,0x2ad7d2bb,0xeb86d391];
            let mut msg = data.to_vec();
            let bit_len = (msg.len() as u64).wrapping_mul(8);
            msg.push(0x80);
            while msg.len() % 64 != 56 { msg.push(0); }
            msg.extend_from_slice(&bit_len.to_le_bytes());
            let (mut a0, mut b0, mut c0, mut d0) = (0x67452301u32, 0xefcdab89u32, 0x98badcfeu32, 0x10325476u32);
            for chunk in msg.chunks_exact(64) {
                let mut m = [0u32; 16];
                for (i, w) in m.iter_mut().enumerate() {
                    *w = u32::from_le_bytes([chunk[i*4], chunk[i*4+1], chunk[i*4+2], chunk[i*4+3]]);
                }
                let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
                for i in 0..64 {
                    let (f, g) = if i < 16 { ((b & c) | (!b & d), i) }
                        else if i < 32 { ((d & b) | (!d & c), (5*i + 1) % 16) }
                        else if i < 48 { (b ^ c ^ d, (3*i + 5) % 16) }
                        else { (c ^ (b | !d), (7*i) % 16) };
                    let tmp = d;
                    d = c;
                    c = b;
                    b = b.wrapping_add(a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g]).rotate_left(S[i]));
                    a = tmp;
                }
                a0 = a0.wrapping_add(a); b0 = b0.wrapping_add(b); c0 = c0.wrapping_add(c); d0 = d0.wrapping_add(d);
            }
            let mut out = [0u8; 16];
            out[0..4].copy_from_slice(&a0.to_le_bytes());
            out[4..8].copy_from_slice(&b0.to_le_bytes());
            out[8..12].copy_from_slice(&c0.to_le_bytes());
            out[12..16].copy_from_slice(&d0.to_le_bytes());
            out
        }
        md5(input.as_bytes()).iter().map(|b| format!("{:02x}", b)).collect()
    }
    let mut out = Vec::with_capacity(texts.len());
    for text in texts {
        if text.trim().is_empty() { out.push(String::new()); continue; }
        let salt = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis().to_string();
        let sign_src = format!("{}{}{}{}", cred.baidu_appid, text, salt, cred.baidu_secret);
        let sign = md5_hex(&sign_src);
        let params = [
            ("q", text.as_str()), ("from", "auto"), ("to", target),
            ("appid", cred.baidu_appid.as_str()), ("salt", salt.as_str()), ("sign", sign.as_str()),
        ];
        let resp = client
            .get("https://fanyi-api.baidu.com/api/trans/vip/translate")
            .query(&params)
            .send()
            .map_err(|e| format!("请求失败: {}", e))?;
        if !resp.status().is_success() { return Err(format!("HTTP {}", resp.status().as_u16())); }
        let data: serde_json::Value = resp.json().map_err(|e| format!("响应解析: {}", e))?;
        if let Some(code) = data["error_code"].as_str() {
            return Err(format!("百度错误 {}", code));
        }
        let piece = data["trans_result"][0]["dst"].as_str().unwrap_or("").to_string();
        // 译文与原文相同是正常的（本来就是中文/数字/专有名词），不算失败；
        // 只有接口没返回内容才回退原文占位，避免整批因一段失败。
        out.push(if piece.is_empty() { text.clone() } else { piece });
    }
    if out.iter().all(|s| s.is_empty()) { return Err("译文为空".to_string()); }
    Ok(out)
}

/// 首选翻译通道：MyMemory 免费公共接口，无需 Key / 令牌，自动识别源语言。
/// 实测 2026-12-03 可用（Edge 匿名 auth 端点已 404 失效）。匿名额度约 5000 字符/天，
/// 超额后自动降级 B站 / Google。
#[cfg(desktop)]
fn translate_via_mymemory(texts: &[String], to: &str) -> Result<Vec<String>, String> {
    let client = reqwest::blocking::Client::builder()
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36")
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(25))
        .build()
        .map_err(|e| format!("client: {}", e))?;
    let target = match tr_lang_code(to) {
        "zh" => "zh-CN",
        "zh-TW" => "zh-TW",
        other => other,
    };
    let langpair = format!("autodetect|{}", target);
    // MyMemory 支持 ||| 分隔批量翻译：一次请求翻多段，返回用 | 分隔。
    // 之前逐段请求 40 段 = 40 次 HTTP，慢且易触发匿名额度限流。
    const BATCH: usize = 10;
    let mut out = Vec::with_capacity(texts.len());
    for chunk in texts.chunks(BATCH) {
        let joined = chunk.join("|||");
        let resp = client
            .get("https://api.mymemory.translated.net/get")
            .query(&[("q", joined.as_str()), ("langpair", langpair.as_str())])
            .send()
            .map_err(|e| format!("请求失败: {}", e))?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status().as_u16()));
        }
        let data: serde_json::Value = resp.json().map_err(|e| format!("响应解析: {}", e))?;
        if data["quotaFinished"].as_bool().unwrap_or(false) {
            return Err("匿名额度已用完".to_string());
        }
        let translated = data["responseData"]["translatedText"].as_str().unwrap_or("");
        // 按 | 拆回各段；段数不符时降级用原文补齐，保证长度对齐
        let pieces: Vec<&str> = translated.split('|').collect();
        for (k, original) in chunk.iter().enumerate() {
            if original.trim().is_empty() {
                out.push(String::new());
            } else {
                out.push(pieces.get(k).filter(|s| !s.is_empty())
                    .map(|s| s.to_string()).unwrap_or_else(|| original.clone()));
            }
        }
    }
    if out.iter().all(|s| s.is_empty()) {
        return Err("译文为空".to_string());
    }
    Ok(out)
}

/// 主翻译通道：B站 Index-Translate 免费文本翻译 API（无需 Key / Cookie，国内直连）。
///  OpenAI 兼容格式，批量把多段文本一次翻完，用编号对齐。
#[cfg(desktop)]
fn translate_via_bilibili(texts: &[String], to: &str) -> Result<Vec<String>, String> {
    // B站网关会拒绝非浏览器 UA（返回 412），必须带浏览器 UA
    let client = reqwest::blocking::Client::builder()
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36")
        .connect_timeout(Duration::from_secs(12))
        .timeout(Duration::from_secs(45))
        .build()
        .map_err(|e| format!("client: {}", e))?;

    let lang = tr_lang_code(to);
    let lang_name = match lang {
        "zh" => "简体中文", "zh-TW" => "繁体中文", "en" => "English",
        "ja" => "日本語", "ko" => "한국어", other => other,
    };
    // 分批翻译：实测 40 段一次要 27 秒、长页面必超时 504；
    // 每批 12 段控制在 ~8 秒，稳定不超时。
    const BATCH: usize = 12;
    let mut out = Vec::with_capacity(texts.len());
    for chunk in texts.chunks(BATCH) {
        let body_src = chunk.iter().enumerate()
            .map(|(i, t)| format!("{}|{}", i + 1, t))
            .collect::<Vec<_>>()
            .join("\n");
        let prompt = format!(
            "Translate each numbered line below into {}. Keep the same number prefix, one line per input, output ONLY the translations with no explanation.\n{}",
            lang_name, body_src
        );
        let payload = serde_json::json!({
            "model": "Index-Translate-35B-A3B",
            "messages": [{ "role": "user", "content": prompt }],
            "stream": false,
            "thinking": { "type": "disabled" }
        });
        let resp = client
            .post("https://index-translate.bilibili.com/v1/chat/completions")
            .json(&payload)
            .send()
            .map_err(|e| format!("请求失败: {}", e))?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status().as_u16()));
        }
        let data: serde_json::Value = resp.json().map_err(|e| format!("响应解析: {}", e))?;
        let content = data["choices"][0]["message"]["content"]
            .as_str()
            .ok_or_else(|| "响应无译文".to_string())?;
        let mut piece = parse_numbered_translation(content, chunk.len());
        // 容忍单段译文==原文，空段用原文补齐，保证长度对齐
        for (k, item) in piece.iter_mut().enumerate() {
            if item.is_empty() { *item = chunk[k].clone(); }
        }
        out.append(&mut piece);
    }
    if out.iter().all(|s| s.is_empty()) {
        return Err("译文为空".to_string());
    }
    Ok(out)
}

/// 备用翻译通道：Google gtx（海外网络可用时降级）。国内通常不通，仅作兜底。
#[cfg(desktop)]
fn translate_via_google(texts: &[String], to: &str) -> Result<Vec<String>, String> {
    let client = reqwest::blocking::Client::builder()
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36")
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|e| format!("client: {}", e))?;
    let lang = tr_lang_code(to);
    let mut out = Vec::with_capacity(texts.len());
    for text in texts {
        // 用表单参数提交，reqwest 自动做 URL 编码，避免手动编码遗漏特殊字符
        let resp = client
            .post("https://translate.googleapis.com/translate_a/single")
            .query(&[("client", "gtx"), ("dt", "t"), ("sl", "auto"), ("tl", lang)])
            .form(&[("q", text.as_str())])
            .send()
            .map_err(|e| format!("请求失败: {}", e))?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status().as_u16()));
        }
        let data: serde_json::Value = resp.json().map_err(|e| format!("响应解析: {}", e))?;
        let piece = data[0].as_array()
            .map(|arr| arr.iter().filter_map(|x| x[0].as_str()).collect::<Vec<_>>().join(""))
            .unwrap_or_default();
        out.push(piece);
    }
    if out.iter().all(|s| s.is_empty()) {
        return Err("译文为空".to_string());
    }
    Ok(out)
}

/// 供注入脚本调用的整页翻译：把收集到的段落交给后端翻译，返回同序译文数组。
///  优先级：Azure（已配置）→ 百度（已配置）→ MyMemory → B站 → Google。
///  凭据只从 DPAPI 加密文件读取，不进日志、不进源码。
#[tauri::command]
#[cfg(desktop)]
async fn translate_text(texts: Vec<String>, to: String) -> Result<Vec<String>, String> {
    // 防止网页脚本用超大文本把翻译线程/额度耗尽
    if texts.len() > 200 || texts.iter().map(|s| s.len()).sum::<usize>() > 200_000 {
        return Err("翻译内容过多（最多 200 段 / 20 万字符）".to_string());
    }
    tauri::async_runtime::spawn_blocking(move || translate_text_blocking(&texts, &to))
        .await
        .map_err(|e| format!("翻译任务失败: {}", e))?
}

#[cfg(desktop)]
fn translate_text_blocking(texts: &[String], to: &str) -> Result<Vec<String>, String> {
    if texts.is_empty() {
        return Ok(Vec::new());
    }
    debug_log(&format!("translate_text: 段落={} 目标={}", texts.len(), to));
    let cred = load_translate_credentials();
    if !cred.azure_key.is_empty() {
        match translate_via_azure(texts, &to, &cred) {
            Ok(out) => {
                debug_log(&format!("translate_text: Azure 通道成功 段落={}", texts.len()));
                return Ok(out);
            }
            Err(e) => debug_log(&format!("translate_text: Azure 通道失败 {} → 降级百度", e)),
        }
    }
    if !cred.baidu_appid.is_empty() {
        match translate_via_baidu(texts, &to, &cred) {
            Ok(out) => {
                debug_log(&format!("translate_text: 百度通道成功 段落={}", texts.len()));
                return Ok(out);
            }
            Err(e) => debug_log(&format!("translate_text: 百度通道失败 {} → 降级 MyMemory", e)),
        }
    }
    match translate_via_mymemory(texts, &to) {
        Ok(out) => {
            debug_log(&format!("translate_text: MyMemory 通道成功 段落={}", texts.len()));
            return Ok(out);
        }
        Err(e) => debug_log(&format!("translate_text: MyMemory 通道失败 {} → 降级 B站", e)),
    }
    match translate_via_bilibili(texts, &to) {
        Ok(out) => {
            debug_log(&format!("translate_text: B站通道成功 段落={}", texts.len()));
            return Ok(out);
        }
        Err(e) => debug_log(&format!("translate_text: B站通道失败 {} → 降级 Google", e)),
    }
    translate_via_google(texts, &to).map_err(|e| {
        debug_log(&format!("translate_text: 全部通道失败 {}", e));
        format!("翻译服务暂不可用：{}", e)
    })
}

/// 页内翻译开关：注入沉浸式翻译脚本（再次注入 = 还原）
#[tauri::command]
#[cfg(desktop)]
fn toggle_translate(app: AppHandle, id: String, to: Option<String>) {
    let ext = builtin_ext("trawl-translate");
    if ext.as_ref().map(|x| x.enabled).unwrap_or(true) == false {
        let app2 = app.clone();
        std::thread::spawn(move || {
            let _ = app2.emit_to(CHROME_LABEL, "ext-toast", "网页翻译插件未开启，请在扩展程序页打开");
        });
        return;
    }
    let Some(wv) = app.get_webview(&id) else { return };
    let target = to
        .or_else(|| {
            ext.as_ref()
                .and_then(|x| x.cfg.get("target"))
                .and_then(|v| v.as_str())
                .map(String::from)
        })
        .unwrap_or_else(|| "zh".to_string());
    // 用 JSON 序列化生成 JS 字符串字面量（自动转义引号/反斜杠/换行），
    // 防止 to 参数注入任意 JS；旧做法 IMMERSIVE_JS.replace("__TO__", &target) 可被 `x';alert(1);//` 突破。
    let target_js = serde_json::to_string(&target).unwrap_or_else(|_| "\"zh\"".into());
    let js = IMMERSIVE_JS.replace("__TO__", &target_js);
    match wv.eval(&js) {
        Ok(()) => debug_log(&format!("translate: eval ok label={} to={}", id, target)),
        Err(e) => debug_log(&format!("translate: eval 失败 label={} to={} 原因={}", id, target, e)),
    }
}

// ==================== 书签导入 ====================

/// 从 Chrome / Edge 的 Bookmarks JSON（或 Netscape HTML 文件）导入书签。
/// source: "chrome" | "edge" | "html"；html 需要传 path。
#[tauri::command]
fn import_bookmarks(app: AppHandle, source: String, path: Option<String>) -> Result<serde_json::Value, String> {
    let found: Vec<Bookmark> = match source.as_str() {
        "html" => {
            let p = path.ok_or("缺少文件路径")?;
            parse_bookmarks_html(&p)?
        }
        "chrome" | "edge" => {
            let base = {
                #[cfg(windows)]
                {
                    let local = std::env::var("LOCALAPPDATA").map_err(|_| "找不到 LOCALAPPDATA")?;
                    if source == "chrome" {
                        PathBuf::from(&local).join("Google").join("Chrome").join("User Data")
                    } else {
                        PathBuf::from(&local).join("Microsoft").join("Edge").join("User Data")
                    }
                }
                #[cfg(target_os = "macos")]
                {
                    let home = std::env::var("HOME").map_err(|_| "找不到 HOME")?;
                    if source == "chrome" {
                        PathBuf::from(&home).join("Library/Application Support/Google/Chrome")
                    } else {
                        PathBuf::from(&home).join("Library/Application Support/Microsoft Edge")
                    }
                }
            };
            let mut found = Vec::new();
            // 遍历 Default 和 Profile N
            let entries = std::fs::read_dir(&base).map_err(|_| format!("没有找到 {} 的用户数据", source))?;
            let mut profiles: Vec<PathBuf> = Vec::new();
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if name == "Default" || name.starts_with("Profile ") {
                    profiles.push(e.path());
                }
            }
            if profiles.is_empty() {
                return Err(format!("{} 中没有找到浏览器配置目录", source));
            }
            for p in profiles {
                let bf = p.join("Bookmarks");
                if let Ok(content) = std::fs::read_to_string(&bf) {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&content) {
                        // roots 的三个桶（bookmark_bar/other/synced）是浏览器 UI 概念，
                        // 其 name（"收藏夹栏"等）不计入文件夹路径；只保留桶内真实子文件夹
                        if let Some(roots) = v.get("roots").and_then(|r| r.as_object()) {
                            for (_, bucket) in roots {
                                if let Some(children) = bucket.get("children") {
                                    collect_bookmark_nodes(Some(children), &mut found, "");
                                }
                            }
                        }
                    }
                }
            }
            if found.is_empty() {
                return Err(format!("{} 的书签是空的", source));
            }
            found
        }
        _ => return Err(format!("不支持的来源: {}", source)),
    };
    let state = app.state::<AppState>();
    let mut bookmarks = state.bookmarks.lock().unwrap_or_else(|e| e.into_inner());
    let mut added = 0;
    let mut updated = 0;
    for b in found {
        if !b.url.starts_with("http") {
            continue;
        }
        if let Some(existing) = bookmarks.iter_mut().find(|x| x.url == b.url) {
            // 已存在：若是之前导入的平铺数据（folder 为空）而这次带上了文件夹，补上 folder
            if existing.folder.is_empty() && !b.folder.is_empty() {
                existing.folder = b.folder.clone();
                existing.title = b.title.clone();
                updated += 1;
            }
        } else {
            bookmarks.push(b);
            added += 1;
        }
    }
    drop(bookmarks);
    save_bookmarks(&state);
    push_state(&app);
    Ok(serde_json::json!({ "added": added, "updated": updated }))
}

/// 递归收集 Chrome Bookmarks JSON 里 type=url 的节点，保留文件夹路径。
/// roots 是 object（bookmark_bar/other/synced）；folder 节点的 name 作为路径一段，
/// 用 "/" 分隔。roots 本身不计入路径（其直属书签显示在书签栏根层）。
fn collect_bookmark_nodes(node: Option<&serde_json::Value>, out: &mut Vec<Bookmark>, folder: &str) {
    let Some(v) = node else { return };
    // url 节点先识别并收集（它本身也是 object，必须在 object 遍历前处理）
    if v.get("type").and_then(|x| x.as_str()) == Some("url") {
        let url = v.get("url").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let title = v
            .get("name")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        if url.starts_with("http") {
            let order = out.iter().filter(|b| b.folder == folder).map(|b| b.order).max().unwrap_or(0) + 1;
            out.push(Bookmark { url, title, folder: folder.to_string(), order });
        }
        return;
    }
    // folder 节点：把 name 追加到路径，再递归 children
    if v.get("type").and_then(|x| x.as_str()) == Some("folder") {
        let name = v.get("name").and_then(|x| x.as_str()).unwrap_or("").trim();
        let next = if name.is_empty() {
            folder.to_string()
        } else if folder.is_empty() {
            name.to_string()
        } else {
            format!("{}/{}", folder, name)
        };
        if let Some(children) = v.get("children") {
            collect_bookmark_nodes(Some(children), out, &next);
        }
        return;
    }
    // array：逐个递归（沿用当前路径）
    if let Some(arr) = v.as_array() {
        for x in arr {
            collect_bookmark_nodes(Some(x), out, folder);
        }
        return;
    }
    // object：roots 的 bookmark_bar/other/synced 等，沿用当前路径递归
    if let Some(map) = v.as_object() {
        for (_, child) in map {
            collect_bookmark_nodes(Some(child), out, folder);
        }
    }
}

/// 在原文字节中查找 ASCII 标签（大小写不敏感），返回字节偏移。
/// 只在 ASCII 层面比较 needle，非 ASCII 字节不会误匹配；索引始终对应原文，
/// 避免 `content.to_lowercase()` 因 Unicode 变长映射（如 İ/ẞ）导致偏移错位。
fn find_tag_ci(bytes: &[u8], needle_lower: &[u8], from: usize) -> Option<usize> {
    if needle_lower.is_empty() || from > bytes.len() { return None; }
    bytes[from..].windows(needle_lower.len()).position(|w| {
        w.iter().zip(needle_lower.iter()).all(|(&b, &n)| b.to_ascii_lowercase() == n)
    }).map(|p| from + p)
}

/// 解析 Netscape 书签 HTML（各大浏览器「导出书签」的标准格式）。
/// 结构：<DL><p> ... <DT><H3>文件夹名</H3> <DL><p> ... <DT><A HREF="url">标题</A> ... </DL> ... </DL>
/// 用扫描标签的方式维护文件夹栈，保留 <H3> 定义的层级路径。
fn parse_bookmarks_html(path: &str) -> Result<Vec<Bookmark>, String> {
    let content = std::fs::read_to_string(path).map_err(|e| format!("读取文件失败: {}", e))?;
    let bytes = content.as_bytes();
    let mut out: Vec<Bookmark> = Vec::new();
    let mut stack: Vec<String> = Vec::new(); // 当前文件夹路径栈
    let mut i = 0usize;
    while i < bytes.len() {
        // 找下一个感兴趣的开始标签：<h3 / <a  / </dl（全部在原文上按 ASCII 不敏感匹配）
        let h3 = find_tag_ci(bytes, b"<h3", i);
        let a = find_tag_ci(bytes, b"<a ", i);
        let dl_close = find_tag_ci(bytes, b"</dl", i);
        let next = [h3, a, dl_close].into_iter().flatten().min();
        let Some(pos) = next else { break };
        if dl_close == Some(pos) {
            stack.pop(); // 关闭一层文件夹
            i = pos + 4;
            continue;
        }
        if h3 == Some(pos) {
            // 文件夹名：<H3 ...>名称</H3>
            let Some(gt_rel) = find_tag_ci(bytes, b">", pos) else { break };
            let ts = gt_rel + 1;
            let Some(end) = find_tag_ci(bytes, b"</h3", ts) else { break };
            let name = content[ts..end].trim().to_string();
            stack.push(name);
            i = end + 5;
            continue;
        }
        // <a href="..." ...>标题</a>
        let start = pos + 3;
        let Some(href_rel) = find_tag_ci(bytes, b"href", start) else { i = start; continue };
        let hstart = href_rel;
        let Some(q1) = find_tag_ci(bytes, b"\"", hstart) else { i = hstart; continue };
        let vstart = q1 + 1;
        if vstart > bytes.len() { break; }
        let Some(q2) = find_tag_ci(bytes, b"\"", vstart) else { i = vstart; continue };
        let url = content[vstart..q2].to_string();
        let Some(gt) = find_tag_ci(bytes, b">", q2) else { break };
        let tstart = gt + 1;
        let Some(text_end) = find_tag_ci(bytes, b"</a", tstart) else { break };
        let title = content[tstart..text_end].trim().to_string();
        if url.starts_with("http") {
                        let folder = stack.join("/");
            let order = out.iter().filter(|b| b.folder == folder).map(|b| b.order).max().unwrap_or(0) + 1;
            out.push(Bookmark { url, title, folder, order });
        }
        i = text_end + 3;
    }
    if out.is_empty() {
        return Err("文件里没有解析到书签（请用浏览器「导出书签」生成的 HTML）".to_string());
    }
    Ok(out)
}

// ==================== 本机密码管理 ====================
//
// 密码用 Windows DPAPI（CryptProtectData，当前用户作用域）加密后落盘，
// 只能被同一 Windows 账户解密，换电脑/换账户读不出明文。
// 导入走 CSV（各浏览器密码管理器都支持「导出密码」为 CSV）。

#[derive(Clone, Serialize, Deserialize)]
struct PwRecord {
    id: String,
    site: String,
    username: String,
    /// DPAPI 加密后的十六进制密文
    blob: String,
    /// 备注（可选，老数据没有时反序列化为空）
    #[serde(default)]
    note: String,
    #[serde(default)]
    password_fingerprint: String,
}

#[derive(Serialize)]
struct PwEntry {
    id: String,
    site: String,
    username: String,
    password: String,
    note: String,
}

#[derive(Serialize)]
struct PwImportSummary {
    total: usize,
    added: usize,
    skipped: usize,
    failed: usize,
    limit: usize,
    domains: Vec<String>,
}

#[cfg(windows)]
const DPAPI_ENTROPY: &[u8] = b"Trawl.Pw.v1";

#[cfg(windows)]
fn dpapi_protect(plain: &str) -> Result<String, String> {
    use windows::Win32::Security::Cryptography::{CryptProtectData, CRYPT_INTEGER_BLOB};
    let data = CRYPT_INTEGER_BLOB {
        cbData: plain.len() as u32,
        pbData: plain.as_ptr() as *mut u8,
    };
    let entropy = CRYPT_INTEGER_BLOB {
        cbData: DPAPI_ENTROPY.len() as u32,
        pbData: DPAPI_ENTROPY.as_ptr() as *mut u8,
    };
    let mut out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
    unsafe {
        CryptProtectData(&data, None, Some(&entropy), None, None, 0, &mut out)
            .map_err(|e| format!("DPAPI 加密失败: {}", e))?;
    }
    let slice = unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize) };
    let mut hex = String::with_capacity(out.cbData as usize * 2);
    for b in slice {
        hex.push_str(&format!("{:02x}", b));
    }
    unsafe {
        let _ = windows::Win32::Foundation::LocalFree(
            Some(windows::Win32::Foundation::HLOCAL(out.pbData as *mut _)),
        );
    }
    Ok(hex)
}

#[cfg(windows)]
fn dpapi_unprotect(hex: &str) -> Result<String, String> {
    use windows::Win32::Security::Cryptography::{CryptUnprotectData, CRYPT_INTEGER_BLOB};
    let mut bytes = Vec::with_capacity(hex.len() / 2);
    let hb = hex.as_bytes();
    let mut i = 0;
    while i + 1 < hb.len() {
        let hi = (hb[i] as char).to_digit(16).ok_or("密文格式错误")? as u8;
        let lo = (hb[i + 1] as char).to_digit(16).ok_or("密文格式错误")? as u8;
        bytes.push(hi << 4 | lo);
        i += 2;
    }
    let data = CRYPT_INTEGER_BLOB { cbData: bytes.len() as u32, pbData: bytes.as_mut_ptr() };
    let entropy = CRYPT_INTEGER_BLOB {
        cbData: DPAPI_ENTROPY.len() as u32,
        pbData: DPAPI_ENTROPY.as_ptr() as *mut u8,
    };
    let mut out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
    unsafe {
        CryptUnprotectData(&data, None, Some(&entropy), None, None, 0, &mut out)
            .map_err(|e| format!("DPAPI 解密失败: {}", e))?;
    }
    let slice = unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize) };
    let plain = String::from_utf8_lossy(slice).to_string();
    unsafe {
        let _ = windows::Win32::Foundation::LocalFree(
            Some(windows::Win32::Foundation::HLOCAL(out.pbData as *mut _)),
        );
    }
    Ok(plain)
}

/// 密码存储的平台抽象：Windows=DPAPI 密文；macOS=系统钥匙串（blob 仅存占位标记）。
#[cfg(target_os = "macos")]
const PW_KEYCHAIN_SERVICE: &str = "com.trawl.browser.passwords";

/// 加密密码并返回可落盘的字符串。id 在 macOS 下作为钥匙串 account。
#[cfg(windows)]
fn pw_protect(_id: &str, plain: &str) -> Result<String, String> {
    dpapi_protect(plain)
}
#[cfg(target_os = "macos")]
fn pw_protect(id: &str, plain: &str) -> Result<String, String> {
    security_framework::passwords::set_generic_password(PW_KEYCHAIN_SERVICE, id, plain.as_bytes())
        .map_err(|e| format!("钥匙串保存失败: {}", e))?;
    Ok("keychain".into())
}
/// 解密密码。macOS 从钥匙串按 id 读取（blob 是占位标记）。
#[cfg(windows)]
fn pw_unprotect(_id: &str, blob: &str) -> Result<String, String> {
    dpapi_unprotect(blob)
}
#[cfg(target_os = "macos")]
fn pw_unprotect(id: &str, _blob: &str) -> Result<String, String> {
    let bytes = security_framework::passwords::get_generic_password(PW_KEYCHAIN_SERVICE, id)
        .map_err(|e| format!("钥匙串读取失败: {}", e))?;
    Ok(String::from_utf8_lossy(&bytes).to_string())
}
/// 删除密码（macOS 需要同步删除钥匙串条目）。
#[cfg(windows)]
fn pw_delete(_id: &str) {}
#[cfg(target_os = "macos")]
fn pw_delete(id: &str) {
    let _ = security_framework::passwords::delete_generic_password(PW_KEYCHAIN_SERVICE, id);
}
fn load_pw_records() -> Vec<PwRecord> {
    load_json_list::<PwRecord>(PASSWORDS_FILE).unwrap_or_default()
}

fn save_pw_records(list: &[PwRecord]) {
    if let Ok(json) = serde_json::to_string(list) {
        if let Err(e) = write_atomic(&data_root().join(PASSWORDS_FILE), &json) { debug_log(&format!("写盘失败: {}", e)); }
    }
}

#[tauri::command]
fn pw_list() -> Vec<PwEntry> {
    // 安全边界：列表不再下发明文密码。需要明文的场景（显示/编辑/安全检查）
    // 走 pw_reveal / pw_check，二者在后端校验近期是否通过本机身份验证。
    load_pw_records()
        .into_iter()
        .map(|r| PwEntry {
            id: r.id,
            site: r.site,
            username: r.username,
            password: String::new(),
            note: r.note,
        })
        .collect()
}

/// 把 site 字符串归一成 hostname（去掉协议、www.、端口、路径）
fn pw_host_of(site: &str) -> String {
    let mut s = site.trim();
    if let Some(i) = s.find("://") { s = &s[i + 3..]; }
    let s = s.split('/').next().unwrap_or(s);
    let s = s.split('?').next().unwrap_or(s);
    let s = s.split(':').next().unwrap_or(s);
    s.trim_start_matches("www.").to_lowercase()
}





/// 网页密码自动填充：按当前站点 host 找匹配账号（只回元数据，明文仍需 pw_reveal 验证后取）
#[tauri::command]
fn pw_match(app: AppHandle, host: String) -> Vec<PwEntry> {
    let target = pw_host_of(&host);
    if target.is_empty() { return Vec::new(); }
    let policy = { app.state::<AppState>().settings.lock().unwrap_or_else(|e| e.into_inner()).password_site_match.clone() };
    let out: Vec<PwEntry> = load_pw_records()
        .into_iter()
        .filter(|r| {
            let h = pw_host_of(&r.site);
            !h.is_empty() && pw_site_matches_policy(&h, &target, &policy)
        })
        .map(|r| PwEntry {
            id: r.id,
            site: r.site,
            username: r.username,
            password: String::new(),
            note: r.note,
        })
        .collect();
    out
}

/// 调用方是否为浏览器内部页（trawl://）。内部页属于本机 UI，可查看密码；
/// 远程网页不能直接调用 pw_reveal（权限已收回），只能由 pw_autofill 在后端校验站点后填入。
fn is_internal_caller(app: &AppHandle, webview: &Webview) -> bool {
    let label = webview.label().to_string();
    let st = app.state::<AppState>();
    st.tabs
        .lock()
        .map(|tabs| {
            tabs.iter()
                .find(|t| t.id == label)
                .map(|t| t.url.starts_with("trawl://"))
                .unwrap_or(false)
        })
        .unwrap_or(false)
}

/// 弹一个原生确认框。必须在工作线程调用（主线程会卡死 UI）。
#[cfg(desktop)]
#[allow(dead_code)]
fn ask_native(app: &AppHandle, title: &str, message: &str, ok: &str, cancel: &str) -> bool {
    let (tx, rx) = std::sync::mpsc::channel();
    let app = app.clone();
    let (title, message) = (title.to_string(), message.to_string());
    let (ok, cancel) = (ok.to_string(), cancel.to_string());
    std::thread::spawn(move || {
        // Windows 原生对话框依赖 COM，线程必须是 STA；否则 blocking_show 会卡死整个 UI。
        #[cfg(windows)]
        {
            use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
            unsafe { let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED); }
        }
        let yes = app
            .dialog()
            .message(message)
            .title(title)
            .buttons(MessageDialogButtons::OkCancelCustom(ok, cancel))
            .blocking_show();
        #[cfg(windows)]
        {
            use windows::Win32::System::Com::CoUninitialize;
            unsafe { CoUninitialize(); }
        }
        let _ = tx.send(yes);
    });
    rx.recv_timeout(Duration::from_secs(30)).unwrap_or(false)
}

/// 取当前 webview 已提交的页面 host（用 label 对应的 tab.url，且只信任 http(s)）。
fn caller_host(app: &AppHandle, webview: &Webview) -> Option<String> {
    let label = webview.label();
    let st = app.state::<AppState>();
    let tab = st.tabs.lock().unwrap_or_else(|e| e.into_inner())
        .iter().find(|t| t.id == label).cloned()?;
    if st.incognito_tabs.lock().unwrap_or_else(|e| e.into_inner()).contains(label) {
        return None;
    }
    let url = tab.url;
    let u = tauri::Url::parse(&url).ok()?;
    if u.scheme() != "http" && u.scheme() != "https" { return None; }
    u.host_str().map(|h| h.to_lowercase())
}

fn caller_tab_is_incognito(app: &AppHandle, webview: &Webview) -> bool {
    let label = webview.label();
    app.state::<AppState>()
        .incognito_tabs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(label)
}

fn site_matches_with_policy(app: &AppHandle, credential_site: &str, host: &str) -> bool {
    let policy = app.state::<AppState>()
        .settings
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .password_site_match
        .clone();
    pw_site_matches_policy(credential_site, host, &policy)
}

/// 后端直接把密码填入页面输入框：明文只在 Rust→webview.eval 之间传递，
/// 网页脚本拿不到 pw_reveal 权限，无法自行拖库。调用方 host 必须与凭据站点匹配。
#[tauri::command]
#[cfg(desktop)]
fn pw_autofill(
    webview: Webview,
    app: AppHandle,
    id: String,
    site: String,
    username: String,
    user_key: String,
    pw_key: String,
) -> Result<bool, String> {
    let host = caller_host(&app, &webview).ok_or_else(|| "无法确认当前站点".to_string())?;
    if caller_tab_is_incognito(&app, &webview) {
        return Err("无痕窗口不使用已保存密码".to_string());
    }
    if !site_matches_with_policy(&app, &site, &host) {
        return Err("凭据与当前站点不匹配".to_string());
    }
    let rec = load_pw_records().into_iter().find(|r| r.id == id)
        .ok_or_else(|| "密码条目不存在".to_string())?;
    if !site_matches_with_policy(&app, &rec.site, &host) {
        return Err("凭据与当前站点不匹配".to_string());
    }
    let plain = pw_unprotect(&rec.id, &rec.blob)?;
    let json_user = serde_json::to_string(&username).unwrap_or_else(|_| "\"\"".to_string());
    let json_pw = serde_json::to_string(&plain).unwrap_or_else(|_| "\"\"".to_string());
    let user_key = serde_json::to_string(&user_key).unwrap_or_else(|_| "\"\"".to_string());
    let pw_key = serde_json::to_string(&pw_key).unwrap_or_else(|_| "\"\"".to_string());
    let js = format!(
        "(function(){{var set=Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype,'value').set;function put(k,v){{var e=document.querySelector('[data-trawl-fill=\"'+k+'\"]');if(e&&set){{set.call(e,v);e.removeAttribute('data-trawl-fill');}}}}put({},{ });put({},{ });}})()",
        user_key, json_user, pw_key, json_pw
    );
    webview.eval(&js).map_err(|e| format!("填入失败: {}", e))?;
    Ok(true)
}

/// 远程网页请求保存密码：site 必须是调用方当前页面 host，防止给任意站点种凭据。
#[tauri::command]
#[cfg(desktop)]
fn pw_request_save(
    webview: Webview,
    app: AppHandle,
    site: String,
    username: String,
    password: String,
    note: Option<String>,
) -> Result<bool, String> {
    let host = caller_host(&app, &webview).ok_or_else(|| "无法确认当前站点".to_string())?;
    if caller_tab_is_incognito(&app, &webview) {
        return Err("无痕窗口不保存密码".to_string());
    }
    if !site_matches_with_policy(&app, &site, &host) {
        return Err("站点不匹配，拒绝保存".to_string());
    }
    let host_for_record = pw_host_of(&site);
    let records = load_pw_records();
    let duplicate = records.iter().any(|r| {
        pw_host_of(&r.site) == host_for_record
            && r.username == username
            && (r.password_fingerprint == pw_password_fingerprint(&password)
                || pw_unprotect(&r.id, &r.blob).map(|p| p == password).unwrap_or(false))
    });
    if duplicate {
        return Ok(false);
    }
    pw_add(host_for_record, username, password, note)?;
    Ok(true)
}

/// 单条取明文密码。仅供内部页（trawl://）使用；远程页无此命令权限。
#[tauri::command]
fn pw_reveal(webview: Webview, app: AppHandle, id: String, session: String) -> Result<String, String> {
    // 远程页没有 pw_reveal 权限；这里只允许多 webview 架构里的内部页。
    if !is_internal_caller(&app, &webview) {
        return Err("仅本机界面可查看密码".to_string());
    }
    pw_consume_session(&app, "VIEW", &session)?;
    let record = load_pw_records().into_iter().find(|r| r.id == id)
        .ok_or_else(|| "密码条目不存在".to_string())?;
    pw_unprotect(&record.id, &record.blob)
}

/// 本机不具备验证能力（not_available）或用户主动关闭验证时，
/// 前端取得显式确认后调用此命令解锁 pw_reveal / pw_check。
/// 单独成命令而非在 verify 返回 not_available 时自动解锁，避免仅调用一次 verify 就放行。
#[tauri::command]
fn pw_confirm_insecure(app: AppHandle, purpose: String) -> String {
    let state = app.state::<AppState>();
    *state.pw_verified_at.lock().unwrap_or_else(|e| e.into_inner()) = now_ts();
    pw_issue_session(&app, &purpose)
}

/// 本机验证成功后，按用途签发一次性令牌；验证不在有效期内则拒绝。
#[tauri::command]
fn pw_session(app: AppHandle, purpose: String) -> Result<String, String> {
    if purpose != "VIEW" && purpose != "EDIT" && purpose != "EXPORT" && purpose != "BACKUP" && purpose != "CHECK" {
        return Err("未知的敏感操作用途".to_string());
    }
    if !pw_recently_verified(&app) {
        return Err("需要重新验证本机身份".to_string());
    }
    Ok(pw_issue_session(&app, &purpose))
}

/// 后端安全检查：只返回重复/弱口令的条目 id，不返回明文密码本身
#[tauri::command]
fn pw_check(app: AppHandle, session: String) -> Result<serde_json::Value, String> {
    pw_consume_session(&app, "CHECK", &session)?;
    let mut plaintexts: Vec<(String, String)> = Vec::new();
    for r in load_pw_records() {
        if let Ok(p) = pw_unprotect(&r.id, &r.blob) {
            plaintexts.push((r.id, p));
        }
    }
    let mut freq: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();
    let mut weak = Vec::new();
    for (id, p) in &plaintexts {
        if !p.is_empty() { freq.entry(p.clone()).or_default().push(id.clone()); }
        if p.len() < 8 || matches!(p.as_str(), "123456" | "password" | "admin" | "111111" | "000000" | "qwerty") {
            weak.push(id.clone());
        }
    }
    let reused: Vec<Vec<String>> = freq.into_values().filter(|ids| ids.len() > 1).collect();
    Ok(serde_json::json!({ "need_verify": false, "reused": reused, "weak": weak }))
}

#[tauri::command]
fn pw_add(site: String, username: String, password: String, note: Option<String>) -> Result<(), String> {
    let site = site.trim().to_string();
    if site.is_empty() {
        return Err("站点不能为空".to_string());
    }
    let id = gen_id("pw");
    let blob = pw_protect(&id, &password)?;
    let mut list = load_pw_records();
    if list.len() >= 200 {
        return Err("密码条目已达上限（200）".to_string());
    }
    list.push(PwRecord {
        id,
        site,
        username,
        blob,
        note: note.unwrap_or_default(),
        password_fingerprint: pw_password_fingerprint(&password),
    });
    save_pw_records(&list);
    Ok(())
}

/// 修改一条已保存的密码（用户名 / 密码 / 备注任一可改，密码改动后重新加密落盘）
#[tauri::command]
fn pw_update(id: String, username: String, password: Option<String>, note: Option<String>) -> Result<(), String> {
    let mut list = load_pw_records();
    let rec = list
        .iter_mut()
        .find(|r| r.id == id)
        .ok_or_else(|| "条目不存在".to_string())?;
    rec.username = username;
    if let Some(password) = password.filter(|p| !p.is_empty()) {
        rec.blob = pw_protect(&id, &password)?;
        rec.password_fingerprint = pw_password_fingerprint(&password);
    }
    if let Some(n) = note {
        rec.note = n;
    }
    save_pw_records(&list);
    Ok(())
}

/// 本机身份验证：Windows Hello / macOS Touch ID 或登录密码。
/// 密码管理工具进入站点详情前必须通过。返回 verified / not_available / denied。
#[tauri::command]
async fn verify_user_consent(app: AppHandle) -> String {
    // 弹 Windows Hello / 凭据 UI 前强制把主窗口置为系统前台窗口。
    // 单纯 Tauri set_focus() 受 Windows 前台锁定策略限制经常不生效，导致凭据
    // 对话框挂到后台窗口、被主窗口挡住。这里用原生 API + AttachThreadInput
    // 绕过前台锁：把当前线程临时附加到前台线程，再 SetForegroundWindow。
    #[cfg(windows)]
    {
        use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
        use windows::Win32::UI::WindowsAndMessaging::{
            BringWindowToTop, GetForegroundWindow, GetWindowThreadProcessId,
            SetForegroundWindow, ShowWindow, SW_RESTORE,
        };
        if let Some(w) = app.get_window("main") {
            if let Ok(hwnd) = w.hwnd() {
                let _ = w.show();
                unsafe {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                    let fg = GetForegroundWindow();
                    let cur_tid = GetCurrentThreadId();
                    let fg_tid = GetWindowThreadProcessId(fg, None);
                    if fg_tid != 0 && fg_tid != cur_tid {
                        let _ = AttachThreadInput(cur_tid, fg_tid, true);
                        let _ = BringWindowToTop(hwnd);
                        let _ = SetForegroundWindow(hwnd);
                        let _ = AttachThreadInput(cur_tid, fg_tid, false);
                    } else {
                        let _ = BringWindowToTop(hwnd);
                        let _ = SetForegroundWindow(hwnd);
                    }
                }
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(w) = app.get_window("main") {
            let _ = w.show();
            let _ = w.set_focus();
        }
    }
    // 给系统一点时间完成窗口切换，再弹凭据 UI
    std::thread::sleep(std::time::Duration::from_millis(120));
    let res = tauri::async_runtime::spawn_blocking(|| {
        #[cfg(windows)]
        {
            use windows::Security::Credentials::UI::{
                UserConsentVerificationResult, UserConsentVerifier,
            };
            let avail = UserConsentVerifier::CheckAvailabilityAsync()
                .and_then(|op| op.join())
                .map(|a| a.0 == 0 /* Available */)
                .unwrap_or(false);
            if !avail {
                return "not_available".to_string();
            }
            let msg = windows::core::HSTRING::from("验证本机身份后才能查看密码");
            let verified = UserConsentVerifier::RequestVerificationAsync(&msg)
                .and_then(|op| op.join())
                .map(|r| r == UserConsentVerificationResult::Verified)
                .unwrap_or(false);
            if verified { "verified".to_string() } else { "denied".to_string() }
        }
        #[cfg(target_os = "macos")]
        {
            use block2::RcBlock;
            use objc2::runtime::Bool;
            use objc2_foundation::{NSError, NSString};
            use objc2_local_authentication::{LAContext, LAPolicy};
            let ctx = unsafe { LAContext::new() };
            // DeviceOwnerAuthentication：Touch ID 可用时走指纹，否则弹登录密码。
            // 先做可用性预检，未 enroll / 未设置密码直接返回 not_available 让前端降级确认。
            if unsafe { ctx.canEvaluatePolicy_error(LAPolicy::DeviceOwnerAuthentication) }.is_err() {
                return "not_available".to_string();
            }
            let reason = NSString::from_str("验证本机身份后才能查看密码");
            let (tx, rx) = std::sync::mpsc::channel::<bool>();
            let block: RcBlock<dyn Fn(Bool, *mut NSError)> =
                RcBlock::new(move |ok: Bool, _err: *mut NSError| { let _ = tx.send(ok.as_bool()); });
            unsafe {
                ctx.evaluatePolicy_localizedReason_reply(
                    LAPolicy::DeviceOwnerAuthentication,
                    &reason,
                    &block,
                );
            }
            // 等待用户操作（Touch ID / 密码），设 5 分钟上限防止永久挂起
            match rx.recv_timeout(std::time::Duration::from_secs(300)) {
                Ok(true) => "verified".to_string(),
                Ok(false) => "denied".to_string(),
                Err(_) => "denied".to_string(),
            }
        }
    });
    let result = res.await.unwrap_or_else(|_| String::from("denied"));
    // 验证通过时写入时间戳：pw_reveal / pw_check 据此判断能否返回明文（安全边界后端化）
    if result == "verified" {
        let state = app.state::<AppState>();
        *state.pw_verified_at.lock().unwrap_or_else(|e| e.into_inner()) = now_ts();
    }
    result
}

#[tauri::command]
fn pw_del(id: String) {
    pw_delete(&id);
    let mut list = load_pw_records();
    list.retain(|r| r.id != id);
    save_pw_records(&list);
}

/// 预览 CSV：只统计可新增/跳过/失败条目与域名，不解密、不写盘。
#[tauri::command]
fn pw_import_csv_preview(path: String) -> Result<PwImportSummary, String> {
    let content = std::fs::read_to_string(&path).map_err(|e| format!("读取 CSV 失败: {}", e))?;
    let mut lines = content.lines().filter(|l| !l.trim().is_empty());
    let first = lines.next().ok_or("CSV 是空的")?;
    let lower = first.to_lowercase();
    let header = lower.contains("username") || lower.contains("password");
    let mut records = Vec::new();
    let mut failed = 0usize;
    let parse_line = |line: &str| -> Option<(String, String, String)> {
        let fields = parse_csv_line(line);
        let (site, username, password) = if fields.len() >= 4
            && (fields[1].trim().starts_with("http")
                || fields[0].trim().eq_ignore_ascii_case("name"))
        {
            (fields[1].trim().to_string(), fields[2].trim().to_string(), fields[3].trim().to_string())
        } else if fields.len() >= 3 {
            (fields[0].trim().to_string(), fields[1].trim().to_string(), fields[2].trim().to_string())
        } else {
            return None;
        };
        let site = site.trim_start_matches("http://").trim_start_matches("https://").to_string();
        if site.is_empty() || !site.contains('.') { return None; }
        Some((site, username, password))
    };
    if !header {
        if let Some((site, username, password)) = parse_line(first) {
            records.push((site, username, password));
        } else {
            failed += 1;
        }
    }
    for line in lines {
        if let Some((site, username, password)) = parse_line(line) {
            records.push((site, username, password));
        } else {
            failed += 1;
        }
    }
    let existing = load_pw_records();
    let mut added = 0usize;
    let mut skipped = 0usize;
    let mut domains = Vec::new();
    let mut capacity = existing.len();
    for (site, username, password) in records {
        if password.is_empty()
            || existing.iter().any(|r| pw_host_of(&r.site) == pw_host_of(&site) && r.username == username)
            || capacity >= 200
        {
            skipped += 1;
            continue;
        }
        let host = pw_host_of(&site);
        if !domains.contains(&host) { domains.push(host); }
        capacity += 1;
        added += 1;
    }
    Ok(PwImportSummary { total: added + skipped + failed, added, skipped, failed, limit: 200, domains })
}

/// 从浏览器导出的密码 CSV 导入（第一列 url/site，第二列 username，第三列 password；
/// 自动识别带表头的 Chrome / Edge 导出格式）
#[tauri::command]
fn pw_import_csv(path: String) -> Result<PwImportSummary, String> {
    let content = std::fs::read_to_string(&path).map_err(|e| format!("读取 CSV 失败: {}", e))?;
    let mut lines = content.lines().filter(|l| !l.trim().is_empty());
    let first = lines.next().ok_or("CSV 是空的")?;
    let lower = first.to_lowercase();
    // 带表头（Chrome / Edge 导出格式：name,url,username,password）时跳过表头行
    let header = lower.contains("username") || lower.contains("password");
    let mut records = Vec::new();
    let mut failed = 0usize;
    let parse_line = |line: &str| -> Option<(String, String, String)> {
        let fields = parse_csv_line(line);
        let (site, username, password) = if fields.len() >= 4
            && (fields[1].trim().starts_with("http")
                || fields[0].trim().eq_ignore_ascii_case("name"))
        {
            // 四列格式：name, url, username, password
            (
                fields[1].trim().to_string(),
                fields[2].trim().to_string(),
                fields[3].trim().to_string(),
            )
        } else if fields.len() >= 3 {
            // 三列格式：site, username, password
            (
                fields[0].trim().to_string(),
                fields[1].trim().to_string(),
                fields[2].trim().to_string(),
            )
        } else {
            return None;
        };
        let site = site.trim_start_matches("http://").trim_start_matches("https://").to_string();
        if site.is_empty() || !site.contains('.') {
            return None;
        }
        Some((site, username, password))
    };
    if !header {
        if let Some((s, u, p)) = parse_line(first) {
            records.push((s, u, p));
        } else {
            failed += 1;
        }
    }
    for line in lines {
        if let Some((s, u, p)) = parse_line(line) {
            records.push((s, u, p));
        } else {
            failed += 1;
        }
    }
    {
        let existing = load_pw_records();
        let mut list = existing.clone();
        let mut added = 0;
        let mut skipped = 0;
        let mut domains = Vec::new();
        for (site, username, password) in records {
            if password.is_empty() {
                skipped += 1;
                continue;
            }
            if existing.iter().any(|r| pw_host_of(&r.site) == pw_host_of(&site) && r.username == username) {
                skipped += 1;
                continue;
            }
            if list.len() >= 200 {
                skipped += 1;
                continue;
            }
            let id = gen_id("pw");
            let blob = pw_protect(&id, &password)?;
            let host = pw_host_of(&site);
            if !domains.contains(&host) {
                domains.push(host.clone());
            }
            list.push(PwRecord {
                id,
                site: host,
                username,
                blob,
                note: String::new(),
                password_fingerprint: pw_password_fingerprint(&password),
            });
            added += 1;
        }
        save_pw_records(&list);
        Ok(PwImportSummary {
            total: added + skipped + failed,
            added,
            skipped,
            failed,
            limit: 200,
            domains,
        })
    }
}

/// 简易 CSV 解析：支持引号包裹与转义引号
fn parse_csv_line(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    cur.push('"');
                    chars.next();
                } else {
                    in_quotes = false;
                }
            } else {
                cur.push(c);
            }
        } else if c == '"' {
            in_quotes = true;
        } else if c == ',' {
            out.push(cur.clone());
            cur.clear();
        } else {
            cur.push(c);
        }
    }
    out.push(cur);
    out
}

// ==================== 持久化 ====================

fn save_state(app: &AppHandle) {
    let state = app.state::<AppState>();
    save_history(&state);
    save_bookmarks(&state);

    // 注意：不能把这些 lock() 直接写进结构体字面量。
    // Rust 的临时量存活到整条语句结束，字面量里两次 lock 同一个 Mutex 会**自锁**，
    // 而且第一个 guard 会一直持有到语句末尾，造成跨字段长期占用。
    // 老版本就是这样：启动后第一次 save_state 直接把主线程/工作线程锁死，窗口假死。
    let workspaces: Vec<SavedWorkspace> = {
        let guard = state.workspaces.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .iter()
            .map(|w| SavedWorkspace {
                id: w.id.clone(),
                name: w.name.clone(),
                icon: w.icon.clone(),
            })
            .collect()
    };
    let active_workspace = { state.active_workspace.lock().unwrap_or_else(|e| e.into_inner()).clone() };
    let tabs: Vec<SavedTab> = {
        let guard = state.tabs.lock().unwrap_or_else(|e| e.into_inner());
        let incognito = state.incognito_tabs.lock().unwrap_or_else(|e| e.into_inner()).clone();
        guard
            .iter()
            .filter(|t| !incognito.contains(&t.id))
            .map(|t| SavedTab {
                url: t.url.clone(),
                workspace_id: t.workspace_id.clone(),
                title: t.title.clone(),
                pinned: t.pinned,
                folder_id: t.folder_id.clone(),
                incognito: t.incognito,
            })
            .collect()
    };
    let folders: Vec<SavedFolder> = {
        let guard = state.folders.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .iter()
            .map(|f| SavedFolder {
                id: f.id.clone(),
                name: f.name.clone(),
                workspace_id: f.workspace_id.clone(),
            })
            .collect()
    };
    let active_tab_index = {
        let active = { state.active_tab.lock().unwrap_or_else(|e| e.into_inner()).clone() };
        let guard = state.tabs.lock().unwrap_or_else(|e| e.into_inner());
        guard.iter().position(|t| Some(&t.id) == active.as_ref())
    };

    let downloads: Vec<DownloadInfo> = {
        state.downloads.lock().unwrap_or_else(|e| e.into_inner()).clone()
    };
    let saved = SavedState {
        workspaces,
        active_workspace,
        tabs,
        folders,
        active_tab_index,
        downloads,
    };
    let file = data_root().join(STATE_FILE);
    if let Ok(json) = serde_json::to_string(&saved) {
        if let Err(e) = write_atomic(&file, &json) { debug_log(&format!("写盘失败: {}", e)); }
    }
}

fn load_settings() -> Settings {
    let path = data_root().join(SETTINGS_FILE);
    let mut recovered = false;
    let mut settings: Settings = match read_json_text(&path) {
        Some(c) => match serde_json::from_str(&c) {
            Ok(s) => s,
            Err(e) => {
                debug_log(&format!("settings.json 解析失败：{}", e));
                backup_corrupt(&path);
                recovered = true;
                Settings::default()
            }
        },
        None => {
            recovered = true;
            Settings::default()
        }
    };
    // 兼容旧版引擎命名，统一为首页使用的名称
    for e in &mut settings.engines {
        if e.name == "必应" { e.name = "Bing".into(); }
        if e.name == "谷歌" { e.name = "Google".into(); }
        // 元宝搜索已提供可用直达 URL：把旧模板升级为 /isearch?query={query}，保留元宝搜索。
        if e.template.contains("so.qq.com") && !e.template.contains("/isearch") {
            e.template = "https://so.qq.com/isearch?query={query}".into();
            recovered = true;
        }
    }
    // 引擎列表被外部改空时补回默认，否则地址栏搜索无处可去
    let before = settings.engines.len();
    settings
        .engines
        .retain(|e| !e.name.trim().is_empty() && !e.template.trim().is_empty());
    if settings.engines.len() != before { recovered = true; }
    if settings.engines.is_empty() {
        settings.engines = Settings::default().engines;
        recovered = true;
    }
    // 一次性迁移：老配置补元宝搜索，并把默认引擎设为元宝（只做一次，之后尊重用户选择）
    if !settings.engine_migrated_v2 {
        if !settings.engines.iter().any(|e| e.name == "元宝搜索") {
            settings.engines.insert(0, SearchEngine {
                name: "元宝搜索".into(),
                template: "https://so.qq.com/isearch?query={query}".into(),
            });
        }
        settings.default_engine = "元宝搜索".into();
        settings.engine_migrated_v2 = true;
        recovered = true;
    }
    if settings.default_engine == "必应" { settings.default_engine = "Bing".into(); }
    if settings.default_engine == "谷歌" { settings.default_engine = "Google".into(); }
    if !settings.engines.iter().any(|e| e.name == settings.default_engine) {
        settings.default_engine = settings.engines[0].name.clone();
        recovered = true;
    }
    // 修复过的配置立刻落盘：否则设置页给内存默认值、磁盘却没有文件，
    // 下次启动又走一遍「文件缺失」分支，用户会以为设置没保存。
    if recovered {
        if let Ok(json) = serde_json::to_string(&settings) {
            if let Err(e) = write_atomic(&path, &json) { debug_log(&format!("写盘失败: {}", e)); }
        }
    }
    settings
}

#[cfg(desktop)]
fn restore_state(app: &AppHandle) {
    let state = app.state::<AppState>();
    *state.settings.lock().unwrap_or_else(|e| e.into_inner()) = load_settings();
    if let Some(b) = load_json_list::<Bookmark>(BOOKMARKS_FILE) {
        // 老数据兼容：文件夹列表中出现的路径也要补进来（避免旧书签名下文件夹树空白）
        let mut f = load_json_list::<String>(BOOKMARK_FOLDERS_FILE).unwrap_or_default();
        for extra in folders_from_bookmarks(&b) {
            if !f.contains(&extra) { f.push(extra); }
        }
        *state.bookmark_folders.lock().unwrap_or_else(|e| e.into_inner()) = f;
        *state.bookmarks.lock().unwrap_or_else(|e| e.into_inner()) = b;
        // 内存里已重建 folders；落盘留到首次文件夹操作时做，避免启动路径多余 IO
    }
    if let Some(h) = load_json_list::<HistoryEntry>(HISTORY_FILE) {
        *state.history.lock().unwrap_or_else(|e| e.into_inner()) = h;
    }

    let content = match read_json_text(&data_root().join(STATE_FILE)) {
        Some(c) => c,
        None => return,
    };
    let saved: SavedState = match serde_json::from_str(&content) {
        Ok(s) => s,
        Err(e) => {
            debug_log(&format!("state.json 解析失败：{}", e));
            backup_corrupt(&data_root().join(STATE_FILE));
            return;
        }
    };
    // 恢复下载历史：进行中/已暂停的任务在上次退出时必然已中断，标记为 failed 并保留已下载字节，
    // 用户可在面板里点「重试」继续（后续接 Range 断点续传）。
    {
        let mut restored = saved.downloads.clone();
        for d in &mut restored {
            if d.state == "started" || d.state == "paused" {
                d.state = "failed".into();
                d.error = "已中断，可重试继续".into();
            }
        }
        if !restored.is_empty() {
            *state.downloads.lock().unwrap_or_else(|e| e.into_inner()) = restored;
        }
    }
    if saved.workspaces.is_empty() {
        return;
    }
    {
        let mut ws = state.workspaces.lock().unwrap_or_else(|e| e.into_inner());
        ws.clear();
        for w in &saved.workspaces {
            ws.push(Workspace {
                id: w.id.clone(),
                name: w.name.clone(),
                icon: w.icon.clone(),
            });
        }
        state.folders.lock().unwrap_or_else(|e| e.into_inner()).clear();
        for f in &saved.folders {
            state.folders.lock().unwrap_or_else(|e| e.into_inner()).push(Folder {
                id: f.id.clone(),
                name: f.name.clone(),
                workspace_id: f.workspace_id.clone(),
            });
        }
    }
    *state.active_workspace.lock().unwrap_or_else(|e| e.into_inner()) = if saved
        .workspaces
        .iter()
        .any(|w| w.id == saved.active_workspace)
    {
        saved.active_workspace.clone()
    } else {
        saved.workspaces[0].id.clone()
    };
    state.incognito_tabs.lock().unwrap_or_else(|e| e.into_inner()).clear();

    // 启动行为：设置里选了「打开新标签页」时，不恢复上次会话，
    // 只在当前分组开一张空白新标签页（分组本身仍然保留）。
    if state.settings.lock().unwrap_or_else(|e| e.into_inner()).startup == "newtab" {
        let ws = state.active_workspace.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let _ = create_tab(app, &state, "trawl://newtab".to_string(), ws, true);
        return;
    }

    let mut created: Vec<(String, String)> = Vec::new();
    for t in &saved.tabs {
        if !saved.workspaces.iter().any(|w| w.id == t.workspace_id) {
            continue;
        }
        if let Ok(id) = create_tab(app, &state, t.url.clone(), t.workspace_id.clone(), false) {
            if let Some(tab) = state.tabs.lock().unwrap_or_else(|e| e.into_inner()).iter_mut().find(|x| x.id == id) {
                tab.title = t.title.clone();
                tab.pinned = t.pinned;
                tab.folder_id = t.folder_id.clone().filter(|fid| {
                    state.folders.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|f| f.id == *fid)
                });
            }
            created.push((id, t.workspace_id.clone()));
        }
    }
    if let Some(idx) = saved.active_tab_index {
        if let Some((id, ws)) = created.get(idx) {
            *state.active_workspace.lock().unwrap_or_else(|e| e.into_inner()) = ws.clone();
            *state.active_tab.lock().unwrap_or_else(|e| e.into_inner()) = Some(id.clone());
            // 会话恢复后 LRU 是空的：把活动标签记为最近使用，
            // 这样 prune_tab_webviews 有 LRU 依据，不会随机回收刚恢复的常用标签
            state.webview_lru.lock().unwrap_or_else(|e| e.into_inner()).push(id.clone());
        }
    }
}

// ==================== 入口 ====================

// ==================== 浮层（查找 / 历史 / 书签 / 命令面板 / 下载 / 地址栏） ====================
//
// 关键点：浮层是原生 webview，盖在页面之上，**物理上会拦截鼠标**。
// 所以浮层的尺寸必须等于面板本身，绝不能铺满整个窗口（老版本就是全窗口，
// 打开查找条后整个页面点不动）。同时因为页面 webview 在 chrome 之上，
// 任何在 chrome 里向下溢出到内容区的 DOM（地址栏建议、下载 toast）都会被压住看不见，
// 因此这些 UI 一律走浮层。

/// 根据浮层类型算出窗口内的逻辑坐标矩形
#[cfg(desktop)]
fn overlay_rect(state: &AppState, kind: &str) -> (f64, f64, f64, f64) {
    let (x, y, w, h) = *state.layout.lock().unwrap_or_else(|e| e.into_inner());
    match kind {
        "find" => {
            let ow = 386.0_f64.min(w - 24.0).max(240.0);
            (x + w - ow - 12.0, y + 10.0, ow, 54.0)
        }
        "download-bubble" => {
            let ow = 380.0_f64.min(w - 24.0).max(300.0);
            let oh = 430.0_f64.min(h - 24.0).max(220.0);
            (x + w - ow - 12.0, y + 8.0, ow, oh)
        }
        "site" => {
            let ow = 420.0_f64.min(w - 48.0).max(320.0);
            (x + 120.0, y + 52.0, ow, 320.0_f64.min(h - 80.0).max(240.0))
        }
        "palette" => {
            let ow = 560.0_f64.min(w - 48.0);
            let oh = (h * 0.62).min(480.0);
            (x + (w - ow) / 2.0, y + 56.0, ow, oh)
        }
        "bookmarks" => {
            // 书签管理页是双栏（左文件夹树 + 右列表），比其它面板更宽才不挤
            let ow = 780.0_f64.min(w - 48.0).max(560.0);
            let oh = (h * 0.82).min(660.0);
            (x + (w - ow) / 2.0, y + 32.0, ow, oh)
        }
        _ => {
            let ow = 620.0_f64.min(w - 48.0);
            let oh = (h * 0.74).min(600.0);
            (x + (w - ow) / 2.0, y + 40.0, ow, oh)
        }
    }
}

#[cfg(desktop)]
fn dismiss_overlay_item(app: &AppHandle, item: OverlayState) {
    if let Some(wv) = app.get_webview(&item.label) {
        let _ = wv.close();
    }
    app.state::<AppState>()
        .visible_webviews
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&item.label);
}

/// 按 kind 或 label 关闭指定浮层；无参数时关闭栈顶。
/// 同类型多次打开只保留最新 generation，子浮层在父级关闭时一并收起。
#[cfg(desktop)]
fn close_overlay_target(app: &AppHandle, kind: Option<&str>, label: Option<&str>) {
    let state = app.state::<AppState>();
    let (target, descendants) = {
        let mut registry = state.overlay.lock().unwrap_or_else(|e| e.into_inner());
        let target = match (label, kind) {
            (Some(label), _) => registry
                .stack
                .iter()
                .rposition(|item| item.label == label)
                .map(|position| (position, registry.stack[position].clone())),
            (_, Some(kind)) => registry
                .stack
                .iter()
                .rposition(|item| item.kind == kind)
                .map(|position| (position, registry.stack[position].clone())),
            _ => registry
                .stack
                .len()
                .checked_sub(1)
                .map(|position| (position, registry.stack[position].clone())),
        };
        let Some((position, item)) = target else { return };
        let lifetime = OverlayLifetime::for_kind(&item.kind);
        let descendants = if lifetime.closes_descendants() || matches!(lifetime, OverlayLifetime::BookmarkMenu) {
            let rest = registry.stack.split_off(position + 1);
            rest
        } else {
            Vec::new()
        };
        registry.stack.truncate(position + 1);
        registry.stack.remove(position);
        debug_log(&format!(
            "overlay-close kind={} label={} generation={}",
            item.kind, item.label, item.generation
        ));
        (item, descendants)
    };
    let mut to_dismiss = descendants;
    to_dismiss.push(target);
    for item in to_dismiss {
        dismiss_overlay_item(app, item);
    }
}

#[cfg(desktop)]
fn close_all_overlays(app: &AppHandle) {
    let items = app
        .state::<AppState>()
        .overlay
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    for item in items {
        dismiss_overlay_item(app, item);
    }
}

// ==================== 预热浮层 ====================
//
// 地址栏建议和「更多」菜单都是在用户输入/点击的瞬间弹出，如果每次都 add_child
// 新建 webview，会有两个后果：
//   1) 新建 controller 会抢一次焦点，正在输入的 IME 组合串会被 cancel
//      （Chromium 收到 blur 后发 deleteContentBackward，整段文字消失）；
//   2) 首帧要等 200~400ms，弹层明显「慢半拍」。
// 所以这两类浮层改成启动时创建好、平时隐藏，打开时只改 bounds + show。

const WARM_KINDS: [&str; 2] = ["quickbar", "menu"];

fn warm_basis(kind: &str) -> &'static str {
    match kind {
        "menu" => "menu.html",
        _ => "quickbar.html",
    }
}

fn warm_label(kind: &str) -> String {
    format!("warm-{}", kind)
}

/// 启动时把预热浮层建出来（隐藏、不取焦点）
#[cfg(desktop)]
fn warm_popups(app: &AppHandle) {
    let Some(window) = app.get_window("main") else { return };
    for kind in WARM_KINDS {
        let label = warm_label(kind);
        if app.get_webview(&label).is_some() {
            continue;
        }
        // 预热窗口不能给 1x1：页面会按 1x1 视口排一次版，之后复用时
        // 自己量出来的高度就是被裁掉的值（菜单会只剩一条）。
        let (ww, wh) = match kind {
            "menu" => (240.0, 430.0),
            _ => (420.0, 240.0),
        };
        let builder = WebviewBuilder::new(&label, WebviewUrl::App(warm_basis(kind).into()))
            .data_directory(webview_data_dir())
            .on_web_resource_request(|request, response| apply_internal_csp(&request, response))
            .focused(false)
            .transparent(true);
        if window
            .add_child(builder, LogicalPosition::new(0.0, 0.0), LogicalSize::new(ww, wh))
            .is_err()
        {
            debug_log(&format!("warm popup failed: {}", kind));
            continue;
        }
        // 建完立刻藏起来，避免启动时闪一个方块
        if let Some(wv) = app.get_webview(&label) {
            let _ = wv.hide();
        }
    }
    // 创建过程会把焦点从 chrome 抢走，启动最后还回去
    if let Some(ui) = app.get_webview(CHROME_LABEL) {
        let _ = ui.set_focus();
    }
}

/// 显示预热浮层；返回 false 表示预热失败，调用方退回新建路径
#[cfg(desktop)]
fn show_warm(app: &AppHandle, kind: &str, x: f64, y: f64, w: f64, h: f64) -> bool {
    let label = warm_label(kind);
    let Some(wv) = app.get_webview(&label) else { return false };
    let state = app.state::<AppState>();
    // 同类型替换，异类型保留；预热浮层不与菜单/右键菜单互相顶掉。
    close_overlay_target(app, None, Some(&label));
    let _ = wv.set_bounds(tauri::Rect {
        position: LogicalPosition::new(x, y).into(),
        size: LogicalSize::new(w, h).into(),
    });
    let _ = wv.show();
    // 预热浮层是在标签页 webview 之前建的，z 序在下面，会被页面盖住；
    // set_bounds 用的是 SWP_NOZORDER，改不动层级。reparent 到同一个父窗口
    // 相当于再 SetParent 一次，能把它提到兄弟窗口最上层。
    let (generation, focus_owner) = {
        let mut registry = state.overlay.lock().unwrap_or_else(|e| e.into_inner());
        let generation = registry.next_generation();
        let focus_owner = registry
            .stack
            .iter()
            .find(|item| item.kind == "ctx" || item.kind == "menu")
            .and_then(|item| item.focus_owner.clone());
        registry.register(OverlayState {
            label: label.clone(),
            kind: kind.to_string(),
            x,
            y,
            w,
            height: h,
            generation,
            focus_owner: focus_owner.clone(),
        });
        (generation, focus_owner)
    };
    debug_log(&format!(
        "overlay-open kind={} label={} generation={} owner={:?}",
        kind, label, generation, focus_owner
    ));
    // 让页面重新量一次内容高度 / 刷新一遍数据（预热时拿到的是旧快照）
    let _ = app.emit_to(&label, "warm-shown", generation);
    // show() 会让新窗口拿走键盘焦点（chrome 收到 blur，地址输入框掉焦，
    // 用户接着打字/回车就全落空），所以显示之后要把焦点还回去。
    let app2 = app.clone();
    let owner = focus_owner.clone().unwrap_or_else(|| CHROME_LABEL.to_string());
    std::thread::spawn(move || {
        let generation_snapshot = generation;
        for delay in [50_u64, 160] {
            std::thread::sleep(std::time::Duration::from_millis(delay));
            let current = {
                let app_state = app2.state::<AppState>();
                let registry = app_state
                    .overlay
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                registry.is_current(&label, generation_snapshot)
            };
            if !current { return; }
            if let Some(ui) = app2.get_webview(&owner) {
                let _ = ui.set_focus();
            }
        }
        let _ = app2.emit_to(CHROME_LABEL, "refocus", ());
    });
    true
}

#[cfg(desktop)]
fn take_focus_owner(app: &AppHandle) -> Option<String> {
    app.state::<AppState>()
        .overlay
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .stack
        .last()
        .and_then(|item| item.focus_owner.clone())
}

#[cfg(desktop)]
fn register_popup(app: &AppHandle, label: String, kind: &str, x: f64, y: f64, w: f64, h: f64, focus_owner: Option<String>) -> u64 {
    let state = app.state::<AppState>();
    let mut registry = state.overlay.lock().unwrap_or_else(|e| e.into_inner());
    let generation = registry.next_generation();
    registry.register(OverlayState {
        label: label.clone(),
        kind: kind.to_string(),
        x,
        y,
        w,
        height: h,
        generation,
        focus_owner,
    });
    debug_log(&format!(
        "overlay-open kind={} label={} generation={}",
        kind, label, generation
    ));
    generation
}

/// 关闭某个 webview。
///
/// 只能从创建线程调用：`close()` 销毁 webview 时 WebView2 会做同步收尾，
/// 与排队中的 `add_child` 撞在一起会把主线程卡死（第二个 add_child 永远等不到消息循环）。
#[cfg(desktop)]
fn close_webview_now(app: &AppHandle, label: &str) {
    if let Some(wv) = app.get_webview(label) {
        let _ = wv.close();
    }
    // 同步清理可见性跟踪，避免集合残留已销毁的 label
    app.state::<AppState>().visible_webviews.lock().unwrap_or_else(|e| e.into_inner()).remove(label);
}

/// 把关闭动作排进创建队列（主线程/命令回调里一律用这个）
#[cfg(desktop)]
fn close_webview_later(app: &AppHandle, label: String) {
    spawn_create(app, move |app| close_webview_now(app, &label));
}

/// 创建浮层 webview（尺寸 == 面板尺寸，透明背景由页面自己铺卡片）。
///
/// 前提：必须在工作线程里调用（`add_child` 阻塞等主线程，否则窗口假死）。
#[cfg(desktop)]
fn create_popup(
    app: &AppHandle,
    page: String,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    kind: &str,
    focus: bool,
) {
    let (x, y, w, h) = constrain_popup_rect(app, x, y, w, h);
    if OverlayLifetime::for_kind(kind).closes_existing() {
        close_all_overlays(app);
    } else {
        close_overlay_target(app, Some(kind), None);
    }
    let focus_owner = take_focus_owner(app);
    let Some(window) = app.get_window("main") else { return };
    // 标签唯一：旧浮层是异步销毁的，复用同名 label 会和它撞车导致创建失败
    let label = gen_id(&format!("overlay-{}", kind));
    let builder = WebviewBuilder::new(&label, WebviewUrl::External(versioned_url(&page).parse().expect("popup url")))
        .data_directory(webview_data_dir())
        .on_web_resource_request(|request, response| apply_internal_csp(&request, response))
        // 关键：不传 focused(false) 时 wry 会对新建的 controller 调 MoveFocus，
        // 直接把焦点从地址栏抢走——正在输入的 IME 组合串会被整段丢弃，
        // 回车也会落到浮层上（表现为「输完网址按回车没反应」）。
        .focused(focus)
        .transparent(true);

    if window
        .add_child(builder, LogicalPosition::new(x, y), LogicalSize::new(w, h))
        .is_err()
    {
        debug_log(&format!("popup create failed: {} at ({},{}) {}x{}", kind, x, y, w, h));
        return;
    }
    if let Some(wv) = app.get_webview(&label) {
        let _ = wv.show();
        // 地址栏建议 / 下拉菜单不能抢焦点：焦点必须留在 chrome 的地址输入框里，
        // 否则用户接着打字会打到浮层上，回车也会被浮层吃掉。
        // WebView2 在 controller 挂载完成后还会再抢一次焦点，所以「创建后立刻
        // set_focus 回去」是无效的：必须延迟重试，最后再让 chrome 把 DOM 焦点
        // 还给地址框（浮层是被点开/打字弹出的，DOM 焦点这时已经掉到 body 上了）。
        if focus {
            let _ = wv.set_focus();
        } else {
            let app2 = app.clone();
            let owner = focus_owner.clone().unwrap_or_else(|| CHROME_LABEL.to_string());
            let label2 = label.clone();
            std::thread::spawn(move || {
                let generation = {
                    let app_state = app2.state::<AppState>();
                    let registry = app_state
                        .overlay
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    registry.by_label(&label2).map(|item| item.generation)
                };
                let Some(generation) = generation else { return };
                for delay in [70_u64, 180, 340] {
                    std::thread::sleep(std::time::Duration::from_millis(delay));
                    let current = {
                        let app_state = app2.state::<AppState>();
                        let registry = app_state
                            .overlay
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        registry.is_current(&label2, generation)
                    };
                    if !current { return; }
                    if let Some(ui) = app2.get_webview(&owner) {
                        let _ = ui.set_focus();
                    }
                }
                let _ = app2.emit_to(CHROME_LABEL, "refocus", ());
            });
        }
    }
    register_popup(app, label, kind, x, y, w, h, focus_owner);
}

/// 居中面板（历史 / 书签 / 下载 / 命令面板）
#[cfg(desktop)]
fn show_overlay(app: &AppHandle, kind: &str) {
    let state = app.state::<AppState>();
    let (ox, oy, ow, oh) = overlay_rect(&state, kind);
    let oh = oh.min(popup_max_h(app, oy));
    create_popup(
        app,
        format!("overlay.html?action={}", kind),
        ox,
        oy,
        ow,
        oh,
        kind,
        true,
    );
}

/// 主窗口逻辑尺寸（宽, 高），用于把浮层高度钳制在窗口范围内
#[cfg(desktop)]
fn window_logical_size(app: &AppHandle) -> (f64, f64) {
    if let Some(w) = app.get_window("main") {
        if let Ok(s) = w.inner_size() {
            let scale = w.scale_factor().unwrap_or(1.0);
            return (s.width as f64 / scale, s.height as f64 / scale);
        }
    }
    (0.0, 0.0)
}

/// 浮层可用高度上限：窗口高度 - 顶部偏移 - 余量。
/// 超出部分会被窗口边缘裁掉且无法滚动到（菜单溢出 bug 的根因）。
#[cfg(desktop)]
fn popup_max_h(app: &AppHandle, y: f64) -> f64 {
    let (_, wh) = window_logical_size(app);
    (wh - y - 6.0).max(120.0)
}

/// 统一的浮层定位：输入期望矩形，输出受窗口约束且不越界的命中区域。
#[cfg(desktop)]
fn constrain_popup_rect(app: &AppHandle, x: f64, y: f64, w: f64, h: f64) -> (f64, f64, f64, f64) {
    let (_, wh) = window_logical_size(app);
    let cw = {
        let state = app.state::<AppState>();
        let layout = *state.layout.lock().unwrap_or_else(|e| e.into_inner());
        layout.2
    };
    let max_width = if cw > 0.0 { cw } else { 1920.0 };
    let ww = w.clamp(120.0, max_width.max(120.0));
    let px = x.clamp(0.0, (max_width - ww).max(0.0));
    let py = y.max(0.0);
    let ph = h.clamp(56.0, (wh - py - 6.0).max(120.0));
    (px, py, ww, ph)
}

/// 「更多」下拉菜单：贴着触发按钮向下展开，尺寸由 chrome 侧给出
#[tauri::command]
#[cfg(desktop)]
fn open_menu(app: AppHandle, x: f64, y: f64, width: f64, height: f64) {
    spawn_create(&app, move |app| {
        let w = width.max(200.0);
        // 菜单项比之前多了一倍，高度上限放宽，屏幕不够时页面内部滚动；
        // 但绝不能超过窗口底边 —— 超出部分既显示不出来也滚不到
        let h = height.clamp(160.0, 780.0).min(popup_max_h(app, y));
        if show_warm(app, "menu", x, y, w, h) {
            return;
        }
        create_popup(app, "menu.html".to_string(), x, y, w, h, "menu", false);
    });
}

/// 左上角 Logo 的「标签分组 / 工作区」面板（Tabbit 风格）。
/// 与右键菜单不同，它带输入框和配色圆点，所以用独立页面；再次点击 Logo 收回。
#[tauri::command]
#[cfg(desktop)]
fn open_brandpanel(app: AppHandle, x: f64, y: f64, width: f64, height: f64) {
    let state = app.state::<AppState>();
    let is_open = state
        .overlay
        .lock()
        .unwrap()
        .by_kind("brandpanel")
        .is_some();
    if is_open {
        spawn_create(&app, |app| close_overlay_target(app, Some("brandpanel"), None));
        return;
    }
    spawn_create(&app, move |app| {
        let w = width.max(280.0);
        let h = height.clamp(360.0, 760.0);
        create_popup(app, "brandpanel.html".to_string(), x, y, w, h, "brandpanel", false);
    });
}

/// 标签列表（夸克式网格视图）
#[tauri::command]
#[cfg(desktop)]
fn open_tablist(app: AppHandle) {
    spawn_create(&app, move |app| {
        let state = app.state::<AppState>();
        // 再次点击标签列表按钮时收回面板（toggle 行为）
        let already_open = state
            .overlay
            .lock()
            .unwrap()
            .by_kind("tablist")
            .is_some();
        if already_open {
            close_overlay_target(app, Some("tablist"), None);
            return;
        }
        let (x, y, w, h) = { *state.layout.lock().unwrap_or_else(|e| e.into_inner()) };
        // 参考夸克的标签管理页：面板要够大，位置在中上（不要垂直居中），
        // 四周留白给阴影，否则 webview 的矩形边界会把阴影裁成硬边。
        let ow = (w * 0.78).clamp(900.0, 1300.0);
        let oh = (h * 0.78).clamp(480.0, 720.0);
        let ox = x + (w - ow) / 2.0;
        let oy = y + (h * 0.03).max(12.0);
        create_popup(
            app,
            "tablist.html".to_string(),
            ox,
            oy,
            ow,
            oh,
            "tablist",
            true,
        );
    });
}

/// 地址栏浮层：位置与尺寸由 chrome 侧按地址栏实际位置给出，高度会随条目数回调调整
#[tauri::command]
#[cfg(desktop)]
fn open_quickbar(app: AppHandle, x: f64, y: f64, width: f64, height: f64) {
    spawn_create(&app, move |app| open_quickbar_inner(app, x, y, width, height));
}

#[cfg(desktop)]
fn open_quickbar_inner(app: &AppHandle, x: f64, y: f64, width: f64, height: f64) {
    let ow = width.clamp(360.0, 900.0);
    let oh = height.clamp(56.0, 460.0);
    if show_warm(app, "quickbar", x, y, ow, oh) {
        return;
    }
    create_popup(app, "quickbar.html".to_string(), x, y, ow, oh, "quickbar", false);
}

/// 地址栏输入：把关键词转发给 quickbar 浮层做实时建议。
/// chrome 与浮层是两个 webview，没法直接通信，走一趟 Rust。
#[tauri::command]
#[cfg(desktop)]
fn push_suggest(app: AppHandle, q: String) {
    let state = app.state::<AppState>();
    let label = {
        let guard = state.overlay.lock().unwrap_or_else(|e| e.into_inner());
        guard.by_kind("quickbar").map(|i| i.label.clone())
    };
    if let Some(label) = label {
        let _ = app.emit_to(label, "suggest", q);
    }
}

/// 浮层自己报告需要多高（地址栏建议条数变化时）
#[tauri::command]
#[cfg(desktop)]
fn resize_overlay(webview: tauri::Webview, app: AppHandle, height: f64, generation: Option<u64>) {
    let h = height.clamp(56.0, 480.0);
    let state = app.state::<AppState>();
    // 只改「调用者自己」的窗口：预热浮层是常驻的，它在后台加载/渲染时也会
    // 回调一次 resize_overlay，如果按 state.overlay 去找目标，会把当前正在
    // 显示的那个浮层改错尺寸。
    let me = webview.label().to_string();
    // 用创建时记下的逻辑坐标，别去读 bounds()：那是物理像素，
    // 拿 to_logical(1.0) 转一次再当 Logical 用，尺寸会越改越偏。
    let target = {
        let mut guard = state.overlay.lock().unwrap_or_else(|e| e.into_inner());
        match guard.stack.iter_mut().rev().find(|i| i.label == me) {
            Some(i) if generation.is_none_or(|value| value == i.generation) => {
                i.height = h;
                Some((i.x, i.y, i.w, i.kind.clone()))
            }
            _ => None,
        }
    };
    let Some((x, mut y, w, kind)) = target else { return };
    if kind == "tablist" {
        // 面板高度变化时保持「中上」位置：顶部偏移按内容区高度取 3%（至少 12px），
        // 不能垂直居中，否则窗口一矮面板会往下掉。
        let (cy, ch) = {
            let l = state.layout.lock().unwrap_or_else(|e| e.into_inner());
            (l.1, l.3)
        };
        y = cy + (ch * 0.03).max(12.0);
        let mut guard = state.overlay.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = guard.stack.iter_mut().rev().find(|i| i.label == me) {
            i.y = y;
        }
    }
    // 钳制到窗口内：超出窗口底边的部分既看不到也滚不到
    let (x_fit, y_fit, w_fit, h_fit) = constrain_popup_rect(&app, x, y, w, h);
    let mut guard = state.overlay.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(i) = guard.stack.iter_mut().rev().find(|i| i.label == me) {
        i.x = x_fit;
        i.y = y_fit;
        i.w = w_fit;
        i.height = h_fit;
    }
    drop(guard);
    if let Some(wv) = app.get_webview(&me) {
        let _ = wv.set_bounds(tauri::Rect {
            position: LogicalPosition::new(x_fit, y_fit).into(),
            size: LogicalSize::new(w_fit, h_fit).into(),
        });
    }
}

#[tauri::command]
#[cfg(desktop)]
fn close_overlay(app: AppHandle, kind: Option<String>, label: Option<String>) {
    spawn_create(&app, move |app| {
        close_overlay_target(app, kind.as_deref(), label.as_deref())
    });
}

#[tauri::command]
#[cfg(desktop)]
fn dismiss_overlay(app: AppHandle, kind: String) {
    spawn_create(&app, move |app| close_overlay_target(app, Some(&kind), None));
}

#[tauri::command]
#[cfg(desktop)]
fn ui_action(app: AppHandle, what: String) {
    spawn_create(&app, move |app| show_overlay(app, &what));
}

// ==================== 通用右键菜单 ====================

#[cfg(desktop)]
fn open_ctxmenu_inner(app: &AppHandle, x: f64, y: f64, width: f64, items: Vec<CtxMenuItem>) {
    let is_bm = items.iter().any(|i| !i.kind.is_empty() || i.header);
    let h = if is_bm {
        // 书签下拉：单行 32px，最多显示 ~14 行，超出由 ctxmenu.html 内部滚动
        let rows = items.iter().filter(|i| !i.sep && !i.header).count() as f64;
        let seps = items.iter().filter(|i| i.sep).count() as f64;
        let header_h = if items.iter().any(|i| i.header) { 30.0 } else { 0.0 };
        (rows * 32.0 + seps * 9.0 + header_h + 12.0).min(480.0).max(80.0)
    } else {
        (items.iter().filter(|i| !i.sep).count() as f64) * 36.0
            + (items.iter().filter(|i| i.sep).count() as f64) * 9.0
            + 12.0
    };
    let w = width.clamp(168.0, 320.0);
    create_popup(
        app,
        "ctxmenu.html".to_string(),
        x,
        y,
        w,
        h.min(480.0).max(60.0),
        if is_bm { "bookmark-menu" } else { "ctx" },
        false,
    );
}

#[tauri::command]
#[cfg(desktop)]
fn open_ctxmenu(app: AppHandle, x: f64, y: f64, width: f64, items: Vec<CtxMenuItem>) {
    let state = app.state::<AppState>();
    *state.ctx_items.lock().unwrap_or_else(|e| e.into_inner()) = items.clone();
    spawn_create(&app, move |app| open_ctxmenu_inner(app, x, y, width, items));
}

#[tauri::command]
#[cfg(desktop)]
fn get_ctxmenu(state: State<'_, AppState>) -> Vec<CtxMenuItem> {
    state.ctx_items.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// 右键菜单项被点击：先把动作转给 chrome（它持有标签/书签状态），再收起浮层。
/// 注意顺序：必须先 emit 再 close，否则 webview 销毁后 IPC 丢失。
#[tauri::command]
#[cfg(desktop)]
fn ctxmenu_pick(app: AppHandle, action: String) {
    let state = app.state::<AppState>();
    let current = {
        let guard = state.overlay.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .by_kind("bookmark-menu")
            .or_else(|| guard.by_kind("ctx"))
            .map(|i| (i.label.clone(), i.generation))
    };
    let Some((label, generation)) = current else { return };
    let _ = app.emit_to(CHROME_LABEL, "ctx-action", action);
    spawn_create(&app, move |app| {
        let still_current = app
            .state::<AppState>()
            .overlay
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_current(&label, generation);
        if still_current {
            close_overlay_target(app, None, Some(&label));
        }
    });
}

// ==================== 无边框窗口控制 ====================

#[tauri::command]
#[cfg(desktop)]
fn win_minimize(app: AppHandle) {
    if let Some(w) = app.get_window("main") {
        let _ = w.minimize();
    }
}

#[tauri::command]
#[cfg(desktop)]
fn win_toggle_maximize(app: AppHandle) {
    if let Some(w) = app.get_window("main") {
        let _ = if w.is_maximized().unwrap_or(false) {
            w.unmaximize()
        } else {
            w.maximize()
        };
    }
}


#[tauri::command]
#[cfg(desktop)]
fn win_close(app: AppHandle) {
    // close 走 send_event，非阻塞；但保持一致仍投到队列里
    spawn_create(&app, |app| {
        if let Some(w) = app.get_window("main") {
            let _ = w.close();
        }
    });
}

/// 显示并激活主窗口（托盘单击 / 托盘菜单「打开」共用）
#[cfg(desktop)]
fn show_main_window(app: &AppHandle) {
    if let Some(w) = app.get_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

// ==================== 更新检测 ====================

/// 更新源：GitHub Releases 最新版。仓库转公开后此地址即生效；
/// 拿不到（私库 / 断网 / 被墙）时静默跳过，不影响使用。
const UPDATE_API_URL: &str =
    "https://api.github.com/repos/wangtongxue1/trawl/releases/latest";

#[derive(serde::Serialize, Clone)]
struct UpdateInfo {
    has_update: bool,
    latest: String,
    url: String,
    notes: String,
    /// 可应用内下载的安装包直链；为空表示无合适产物
    asset_url: String,
    asset_name: String,
    asset_size: u64,
    /// nsis / msi / portable / dmg / ""
    installer_kind: String,
}

fn version_is_newer(latest: &str, current: &str) -> bool {
    let parse = |s: &str| -> Vec<u64> {
        s.trim_start_matches('v')
            .split('.')
            .map(|p| p.split(['-', '+']).next().unwrap_or("0").parse::<u64>().unwrap_or(0))
            .collect()
    };
    let (a, b) = (parse(latest), parse(current));
    for i in 0..a.len().max(b.len()) {
        let (x, y) = (a.get(i).copied().unwrap_or(0), b.get(i).copied().unwrap_or(0));
        if x != y {
            return x > y;
        }
    }
    false
}

/// 检查更新：拉取 GitHub 最新 Release 并与当前版本比较。
/// 手动（设置页按钮）与启动时共用；失败返回 has_update=false 的兜底信息。
#[tauri::command]
#[cfg(desktop)]
fn check_update() -> UpdateInfo {
    check_update_impl()
}

#[cfg(desktop)]
fn check_update_impl() -> UpdateInfo {
    let fallback = || UpdateInfo {
        has_update: false,
        latest: String::new(),
        url: String::new(),
        notes: "暂时无法获取更新信息（可能是网络原因，或更新源尚未公开）".into(),
        asset_url: String::new(),
        asset_name: String::new(),
        asset_size: 0,
        installer_kind: String::new(),
    };
    let client = match reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(8))
        .user_agent("trawl-browser")
        .build()
    {
        Ok(c) => c,
        Err(_) => return fallback(),
    };
    let resp = match client
        .get(UPDATE_API_URL)
        .header("Accept", "application/vnd.github+json")
        .send()
    {
        Ok(r) => r,
        Err(_) => return fallback(),
    };
    if !resp.status().is_success() {
        return fallback();
    }
    #[derive(serde::Deserialize)]
    struct RelAsset {
        name: String,
        browser_download_url: String,
        #[serde(default)]
        size: u64,
    }
    #[derive(serde::Deserialize)]
    struct Rel {
        tag_name: String,
        html_url: String,
        #[serde(default)]
        assets: Vec<RelAsset>,
    }
    let rel: Rel = match resp.json() {
        Ok(r) => r,
        Err(_) => return fallback(),
    };
    let current = env!("CARGO_PKG_VERSION");
    let has = version_is_newer(&rel.tag_name, current);
    // 优先可静默安装的 Windows 包：NSIS setup.exe > MSI > 便携 zip；macOS 用 dmg
    let mut picked: Option<(&RelAsset, &str)> = None;
    for a in &rel.assets {
        let n = a.name.to_lowercase();
        #[cfg(target_os = "windows")]
        let kind = if n.contains("setup.exe") && !n.contains("portable") {
            Some("nsis")
        } else if n.ends_with(".msi") {
            Some("msi")
        } else if n.ends_with("-windows-x64-portable.zip") {
            Some("portable")
        } else {
            None
        };
        #[cfg(target_os = "macos")]
        let kind = if n.ends_with(".dmg") { Some("dmg") } else { None };
        if let Some(k) = kind {
            let rank = |x: &str| match x { "nsis" => 3, "msi" => 2, "portable" => 1, _ => 0 };
            if picked.map_or(true, |(_, pk)| rank(k) > rank(pk)) {
                picked = Some((a, k));
            }
        }
    }
    let (asset_url, asset_name, asset_size, installer_kind) = match picked {
        Some((a, k)) => (a.browser_download_url.clone(), a.name.clone(), a.size, k.to_string()),
        None => (String::new(), String::new(), 0, String::new()),
    };
    UpdateInfo {
        has_update: has,
        latest: rel.tag_name.trim_start_matches('v').to_string(),
        url: rel.html_url,
        notes: if has {
            format!("发现新版本 v{}（当前 v{}）", rel.tag_name.trim_start_matches('v'), current)
        } else {
            format!("当前已是最新版本 v{}", current)
        },
        asset_url,
        asset_name,
        asset_size,
        installer_kind,
    }
}

/// 安装更新包：NSIS 静默 /S；MSI 走 msiexec /qn；zip/dmg 只打开所在文件夹。
#[cfg(desktop)]
fn install_update_inner(app: &AppHandle, path: &str, kind: &str) -> bool {
    #[cfg(windows)]
    {
        if kind == "nsis" || path.to_lowercase().ends_with(".exe") {
            use windows::core::HSTRING;
            use windows::Win32::UI::Shell::ShellExecuteW;
            use windows::Win32::UI::WindowsAndMessaging::SHOW_WINDOW_CMD;
            let file = HSTRING::from(path);
            let op = HSTRING::from("open");
            let params = HSTRING::from("/S");
            let ok = unsafe { ShellExecuteW(None, &op, &file, &params, None, SHOW_WINDOW_CMD(1)) }.0 as i32 > 32;
            if ok { return true; }
        }
        if kind == "msi" || path.to_lowercase().ends_with(".msi") {
            let ok = std::process::Command::new("msiexec.exe")
                .arg("/i").arg(path).arg("/qn").arg("/norestart")
                .spawn().is_ok();
            if ok { return true; }
        }
    }
    #[cfg(target_os = "macos")]
    {
        if std::process::Command::new("open").arg(path).spawn().is_ok() { return true; }
    }
    let _ = app;
    // 便携包 / 非安装包：打开所在文件夹交给用户手动处理
    let _ = reveal_download(path.to_string());
    false
}

/// 应用内下载更新包：下到系统临时目录，进度复用下载面板，完成后询问是否安装。
#[cfg(desktop)]
fn spawn_update_download(app: AppHandle, info: UpdateInfo) {
    if info.asset_url.is_empty() { return; }
    // 去重：同一更新包已在下载/已完成时不重复创建任务
    {
        let st = app.state::<AppState>();
        let list = st.downloads.lock().unwrap_or_else(|e| e.into_inner());
        if list.iter().any(|d| d.url == info.asset_url && (d.state == "started" || d.state == "paused" || d.state == "done")) {
            return;
        }
    }
    let dest = std::env::temp_dir().join(&info.asset_name);
    let id = gen_id("upd");
    let dest_s = dest.display().to_string();
    let cancel = std::sync::Arc::new(AtomicBool::new(false));
    {
        let st = app.state::<AppState>();
        st.cancel_tokens.lock().unwrap_or_else(|e| e.into_inner()).insert(id.clone(), cancel.clone());
        st.downloads.lock().unwrap_or_else(|e| e.into_inner()).push(DownloadInfo {
            url: info.asset_url.clone(), state: "started".into(), path: dest_s.clone(),
            received: 0, total: info.asset_size, ts: now_ts(), id: id.clone(), error: String::new(),
            speed_bps: 0, eta_secs: 0,
        });
    }
    push_state(&app);

    // 统一失败收口：标 failed + 回收令牌 + 可见反馈，避免僵尸"进行中"
    let fail_id = id.clone();
    let fail_dest = dest.clone();
    let fail_name = info.asset_name.clone();
    let fail = move |app: &AppHandle, reason: &str| {
        let _ = std::fs::remove_file(&fail_dest);
        {
            let st = app.state::<AppState>();
            if let Some(d) = st.downloads.lock().unwrap_or_else(|e| e.into_inner()).iter_mut().find(|d| d.id == fail_id) {
                d.state = "failed".into(); d.error = reason.to_string(); d.received = 0; d.total = 0; d.ts = now_ts();
            }
            st.cancel_tokens.lock().unwrap_or_else(|e| e.into_inner()).remove(&fail_id);
        }
        debug_log(&format!("更新包下载失败 id={} 原因={}", fail_id, reason));
        let _ = app.emit_to(CHROME_LABEL, "download-toast", serde_json::json!({ "kind": "failed", "name": fail_name, "reason": reason }));
        *app.state::<AppState>().last_save.lock().unwrap_or_else(|e| e.into_inner()) = None;
        push_state(app);
    };

    std::thread::spawn(move || {
        // 只设连接超时，不设总超时：安装包几十~几百 MB，60s 总超时必然中途失败
        let client = match reqwest::blocking::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(15))
            .user_agent("trawl-browser")
            .build() {
            Ok(c) => c,
            Err(_) => { fail(&app, "网络错误"); return; }
        };
        let mut resp = match client.get(&info.asset_url).send() {
            Ok(r) if r.status().is_success() => r,
            Ok(r) => { fail(&app, &format!("HTTP {}", r.status().as_u16())); return; }
            Err(e) => { fail(&app, if e.is_timeout() { "超时" } else { "连接失败" }); return; }
        };
        let total = resp.content_length().unwrap_or(info.asset_size);
        if let Some(d) = app.state::<AppState>().downloads.lock().unwrap_or_else(|e| e.into_inner()).iter_mut().find(|d| d.id == id) {
            d.total = total;
        }
        push_state(&app);

        use std::io::{Read, Write};
        let mut file = match std::fs::File::create(&dest) {
            Ok(f) => f,
            Err(_) => { fail(&app, "写盘失败"); return; }
        };
        let mut received: u64 = 0;
        let mut last_received: u64 = 0;
        let mut last = std::time::Instant::now();
        let mut buf = vec![0u8; 128 * 1024];
        loop {
            if cancel.load(Ordering::Relaxed) { fail(&app, "已取消"); return; }
            match resp.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if let Err(_) = file.write_all(&buf[..n]) { fail(&app, "写盘失败"); return; }
                    received += n as u64;
                    if last.elapsed().as_millis() >= 300 {
                        let elapsed = last.elapsed().as_secs_f64();
                        let speed = if elapsed > 0.0 {
                            ((received.saturating_sub(last_received)) as f64 / elapsed) as u64
                        } else { 0 };
                        let eta = if speed > 0 && total > received {
                            ((total - received) / speed) as u64
                        } else { 0 };
                        if let Some(d) = app.state::<AppState>().downloads.lock().unwrap_or_else(|e| e.into_inner()).iter_mut().find(|d| d.id == id) {
                            d.received = received; d.total = total;
                            d.speed_bps = speed; d.eta_secs = eta;
                        }
                        last_received = received;
                        push_state(&app);
                        last = std::time::Instant::now();
                    }
                }
                Err(e) => { fail(&app, if e.kind() == std::io::ErrorKind::TimedOut { "超时" } else { "读取失败" }); return; }
            }
        }
        let _ = file.flush();
        // 完成度校验：服务器给了长度但没下够，视为失败，不给"安装"按钮
        if total > 0 && received < total { fail(&app, "内容不完整"); return; }
        {
            let st = app.state::<AppState>();
            st.cancel_tokens.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
            let mut list = st.downloads.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(d) = list.iter_mut().find(|d| d.id == id) {
                d.state = "done".into(); d.received = received; d.total = total; d.ts = now_ts();
            }
        }
        let _ = app.emit_to(CHROME_LABEL, "update-downloaded", serde_json::json!({ "path": dest_s, "name": info.asset_name, "kind": info.installer_kind }));
        let _ = app.emit_to(CHROME_LABEL, "download-toast", serde_json::json!({ "kind": "done", "name": info.asset_name, "id": id }));
        notify_download(&app, "更新已下载", &info.asset_name);
        *app.state::<AppState>().last_save.lock().unwrap_or_else(|e| e.into_inner()) = None;
        push_state(&app);
        // 不再弹原生确认框打断用户；横幅提供「安装」按钮，用户自行决定时机。
    });
}

/// 前端主动触发：检查并应用内下载更新包
#[tauri::command]
#[cfg(desktop)]
fn start_update_download(app: AppHandle) -> bool {
    let info = check_update_impl();
    if !info.has_update || info.asset_url.is_empty() { return false; }
    spawn_update_download(app, info);
    true
}

/// 前端下载面板「安装」按钮
#[tauri::command]
#[cfg(desktop)]
fn install_update(app: AppHandle, path: String, kind: String) -> bool {
    install_update_inner(&app, &path, &kind)
}

/// 「以后再说」：记住被跳过的版本，本次不再弹启动提醒
#[tauri::command]
fn skip_update(app: AppHandle, version: String) {
    let state = app.state::<AppState>();
    {
        let mut s = state.settings.lock().unwrap_or_else(|e| e.into_inner());
        s.update_skipped = version;
    }
    let snap = state.settings.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Ok(json) = serde_json::to_string(&snap) {
        if let Err(e) = write_atomic(&data_root().join(SETTINGS_FILE), &json) { debug_log(&format!("写盘失败: {}", e)); }
    }
    push_state(&app);
}

/// 用系统默认浏览器打开更新页（立即更新 → 跳转下载页）
#[tauri::command]
#[cfg(desktop)]
fn open_external(app: AppHandle, url: String) {
    // 严格校验：必须是合法 http/https URL 且有 host，拒绝 shell 元字符
    // 旧做法 cmd /c start 会把 & | ^ 当命令分隔符，造成命令注入
    if !url.starts_with("http://") && !url.starts_with("https://") { return; }
    if url.chars().any(|c| matches!(c, '&' | '|' | '^' | '<' | '>' | '`' | '$' | '\r' | '\n')) {
        return;
    }
    // host 必须非空（形如 http:// 的裸协议头不允许）
    let after_scheme = url.split_once("://").map(|(_, r)| r).unwrap_or("");
    if after_scheme.is_empty() || after_scheme.starts_with('/') { return; }
    let _ = &app;
    #[cfg(windows)]
    {
        use windows::core::HSTRING;
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SHOW_WINDOW_CMD;
        let url_h = HSTRING::from(&url);
        let open_h = HSTRING::from("open");
        unsafe {
            // ShellExecuteW 直接交给系统 shell，不经 cmd.exe，参数不存在命令解析
            ShellExecuteW(None, &open_h, &url_h, None, None, SHOW_WINDOW_CMD(1));
        }
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("open").arg(&url).spawn();
    }
}

/// 启动 3 秒后后台检查更新；有新版本且用户没跳过该版本时发非模态横幅事件。
/// 横幅由 chrome webview 显示，不打断启动流程；用户可选择下载或跳过。
#[cfg(desktop)]
fn startup_update_check(app: AppHandle) {
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(3));
        let info = check_update_impl();
        if !info.has_update {
            return;
        }
        let skipped = {
            let st = app.state::<AppState>();
            let s = st.settings.lock().unwrap_or_else(|e| e.into_inner());
            s.update_skipped.clone()
        };
        if skipped == info.latest {
            return;
        }
        let _ = app.emit_to(CHROME_LABEL, "update-available", info);
    });
}

// ==================== 标签整理 / 排序 / 竖直标签栏 ====================

/// 智能标签整理：按域名把当前工作区未固定、未归档的标签分进文件夹
#[tauri::command]
#[cfg(desktop)]
fn smart_organize(app: AppHandle) {
    let state = app.state::<AppState>();
    let ws = state.active_workspace.lock().unwrap_or_else(|e| e.into_inner()).clone();
    // 先只读收集分组，避免边遍历边改
    let mut groups: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    {
        let tabs = state.tabs.lock().unwrap_or_else(|e| e.into_inner());
        for t in tabs.iter() {
            if t.workspace_id != ws || t.pinned || t.folder_id.is_some() {
                continue;
            }
            let host = t
                .url
                .split("://")
                .nth(1)
                .unwrap_or(&t.url)
                .split('/')
                .next()
                .unwrap_or("")
                .trim_start_matches("www.")
                .to_string();
            let key = if host.is_empty() {
                "其他".to_string()
            } else {
                host
            };
            groups.entry(key).or_default().push(t.id.clone());
        }
    }
    // 只有 2 个及以上同域名标签才值得建文件夹
    for (host, ids) in groups {
        if ids.len() < 2 {
            continue;
        }
        let existing = {
            let folders = state.folders.lock().unwrap_or_else(|e| e.into_inner());
            folders
                .iter()
                .find(|f| f.workspace_id == ws && f.name == host)
                .map(|f| f.id.clone())
        };
        let fid = existing.unwrap_or_else(|| {
            let id = gen_id("folder");
            state.folders.lock().unwrap_or_else(|e| e.into_inner()).push(Folder {
                id: id.clone(),
                name: host.clone(),
                workspace_id: ws.clone(),
            });
            id
        });
        let mut tabs = state.tabs.lock().unwrap_or_else(|e| e.into_inner());
        for t in tabs.iter_mut() {
            if ids.contains(&t.id) {
                t.folder_id = Some(fid.clone());
            }
        }
    }
    push_state(&app);
}

/// 标签排序：title=按标题 A-Z / domain=按域名 / recent=按最近访问（当前顺序即最近）
#[tauri::command]
#[cfg(desktop)]
fn sort_tabs(app: AppHandle, mode: String) {
    let state = app.state::<AppState>();
    let ws = state.active_workspace.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let mut tabs = state.tabs.lock().unwrap_or_else(|e| e.into_inner());
    // 固定标签、文件夹内的标签保持原位，只排序当前工作区“散装”标签
    let mut loose: Vec<usize> = tabs
        .iter()
        .enumerate()
        .filter(|(_, t)| t.workspace_id == ws && !t.pinned && t.folder_id.is_none())
        .map(|(i, _)| i)
        .collect();
    if loose.is_empty() {
        return;
    }
    loose.sort_by(|&a, &b| match mode.as_str() {
        "domain" => {
            let ha = host_key(&tabs[a].url);
            let hb = host_key(&tabs[b].url);
            ha.cmp(&hb).then_with(|| tabs[a].title.cmp(&tabs[b].title))
        }
        "recent" => b.cmp(&a),
        _ => tabs[a]
            .title
            .to_lowercase()
            .cmp(&tabs[b].title.to_lowercase()),
    });
    // 先按目标顺序把 Tab 克隆出来（Tab 已 derive Clone），再写回槽位
    let picked: Vec<Tab> = loose.iter().map(|&i| tabs[i].clone()).collect();
    for (slot, t) in loose.iter().zip(picked) {
        tabs[*slot] = t;
    }
    drop(tabs);
    // 标签 ID 没变，webview 位置不变，只需要推状态让 chrome 重绘
    push_state(&app);
}

fn host_key(url: &str) -> String {
    url.split("://")
        .nth(1)
        .unwrap_or(url)
        .split('/')
        .next()
        .unwrap_or("")
        .trim_start_matches("www.")
        .to_lowercase()
}

#[tauri::command]
#[cfg(desktop)]
fn toggle_vertical_tabs(app: AppHandle) {
    let state = app.state::<AppState>();
    {
        let mut s = state.settings.lock().unwrap_or_else(|e| e.into_inner());
        s.vertical_tabs = !s.vertical_tabs;
    }
    // 立刻落盘，避免改完关窗丢失
    let settings = state.settings.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Ok(json) = serde_json::to_string(&settings) {
        if let Err(e) = write_atomic(&data_root().join(SETTINGS_FILE), &json) { debug_log(&format!("写盘失败: {}", e)); }
    }
    push_state(&app);
}

/// 新建独立窗口 / 无痕窗口：一个只含单页的内置浏览窗口（不写历史）
#[tauri::command]
#[cfg(desktop)]
fn open_standalone_window(app: AppHandle, incognito: bool) -> Result<(), String> {
    let label = gen_id("standalone");
    let title = if incognito { "无痕窗口 · Trawl" } else { "Trawl" };
    let url = if incognito {
        versioned_url("newtab.html?incognito=1")
    } else {
        versioned_url("newtab.html")
    };
    let icon = app
        .default_window_icon()
        .cloned()
        .expect("应用图标缺失（打包配置未包含 icon）");
    let mut builder =
        WebviewWindowBuilder::new(&app, &label, WebviewUrl::External(url.parse().expect("standalone url")))
        .title(title)
        .icon(icon)
        .expect("设置窗口图标失败")
        .inner_size(1000.0, 720.0)
        .min_inner_size(480.0, 360.0);
    if incognito {
        let data_dir = incognito_data_dir(&label);
        builder = builder.data_directory(data_dir);
    }
    let built = builder.build().map_err(|e| {
        let message = format!("创建独立窗口失败: {}", e);
        debug_log(&message);
        message
    })?;
    #[cfg(windows)]
    {
        let w = &built;
        if let Ok(raw) = w.hwnd() {
            apply_taskbar_icon(raw.0 as *mut std::ffi::c_void, false);
        }
    }
    if incognito {
        let w = &built;
        let data_dir = incognito_data_dir(&label);
        w.on_window_event(move |event| {
            if matches!(event, tauri::WindowEvent::CloseRequested { .. }) {
                let dir = data_dir.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(300));
                    let _ = std::fs::remove_dir_all(&dir);
                });
            }
        });
    }
    drop(built);
    Ok(())
}

// ==================== 页面缩放 ====================

#[tauri::command]
#[cfg(desktop)]
fn zoom_page(app: AppHandle, delta: f64) {
    let state = app.state::<AppState>();
    let Some(id) = state.active_tab.lock().unwrap_or_else(|e| e.into_inner()).clone() else { return };
    let zoom = {
        let mut tabs = state.tabs.lock().unwrap_or_else(|e| e.into_inner());
        match tabs.iter_mut().find(|t| t.id == id) {
            Some(t) => {
                t.zoom = if delta == 0.0 { 1.0 } else { (t.zoom + delta).clamp(0.5, 2.0) };
                t.zoom
            }
            None => return,
        }
    };
    if let Some(wv) = app.get_webview(&id) {
        let _ = wv.set_zoom(zoom);
    }
    push_state(&app);
}

// ==================== 下载 ====================

#[tauri::command]
fn get_downloads(state: State<'_, AppState>) -> Vec<DownloadInfo> {
    let mut list = state.downloads.lock().unwrap_or_else(|e| e.into_inner()).clone();
    list.reverse();
    list
}

#[tauri::command]
fn clear_downloads(app: AppHandle) {
    let state = app.state::<AppState>();
    state.downloads.lock().unwrap_or_else(|e| e.into_inner()).retain(|d| d.state == "started" || d.state == "paused");
    push_state(&app);
}

/// 删除单条下载记录（进行中的不允许删，避免任务失控）
#[tauri::command]
#[cfg(desktop)]
fn delete_download(app: AppHandle, id: String) -> bool {
    let st = app.state::<AppState>();
    let mut list = st.downloads.lock().unwrap_or_else(|e| e.into_inner());
    let before = list.len();
    list.retain(|d| d.id != id || d.state == "started" || d.state == "paused");
    let changed = list.len() != before;
    drop(list);
    if changed { push_state(&app); }
    changed
}

/// 取消指定下载：置取消令牌，下载线程在读取循环里轮询退出、清理临时文件并标记 failed
#[tauri::command]
#[cfg(desktop)]
fn download_cancel(app: AppHandle, id: String) -> bool {
    let st = app.state::<AppState>();
    // 绑到局部变量，确保 MutexGuard 临时量在 st 之前释放（否则尾部表达式借用冲突）
    let found = {
        let tokens = st.cancel_tokens.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(flag) = tokens.get(&id) {
            flag.store(true, Ordering::Relaxed);
            true
        } else {
            false
        }
    };
    found
}

/// 暂停下载：置暂停令牌，下载线程挂起但保留连接与半成品文件。
#[tauri::command]
#[cfg(desktop)]
fn download_pause(app: AppHandle, id: String) -> bool {
    let st = app.state::<AppState>();
    let tokens = st.pause_tokens.lock().unwrap_or_else(|e| e.into_inner());
    let Some(flag) = tokens.get(&id) else { return false; };
    flag.store(true, Ordering::Relaxed);
    if let Some(d) = st.downloads.lock().unwrap_or_else(|e| e.into_inner()).iter_mut().find(|d| d.id == id) {
        d.state = "paused".into();
    }
    push_state(&app);
    true
}

/// 恢复下载：清除暂停令牌，下载线程从当前字节继续。
#[tauri::command]
#[cfg(desktop)]
fn download_resume(app: AppHandle, id: String) -> bool {
    let st = app.state::<AppState>();
    let tokens = st.pause_tokens.lock().unwrap_or_else(|e| e.into_inner());
    let Some(flag) = tokens.get(&id) else { return false; };
    flag.store(false, Ordering::Relaxed);
    if let Some(d) = st.downloads.lock().unwrap_or_else(|e| e.into_inner()).iter_mut().find(|d| d.id == id) {
        d.state = "started".into();
    }
    push_state(&app);
    true
}

/// 重试下载：复用历史记录的目标路径重新发起裸 GET；无记录时落到系统下载目录
#[tauri::command]
#[cfg(desktop)]
fn download_retry(app: AppHandle, url: String) -> bool {
    let st = app.state::<AppState>();
    let (dest, resume_from) = {
        let list = st.downloads.lock().unwrap_or_else(|e| e.into_inner());
        list.iter()
            .rev()
            .find(|d| d.url == url && !d.path.is_empty())
            .map(|d| {
                let exists = std::path::Path::new(&d.path).is_file();
                let size = std::fs::metadata(&d.path).map(|m| m.len()).unwrap_or(0);
                // 只有文件仍在且本地大小 >= 记录的已下载字节数，才安全续传
                let resume = if exists && size >= d.received && d.received > 0 { d.received } else { 0 };
                (std::path::PathBuf::from(&d.path), resume)
            })
            .unwrap_or((std::path::PathBuf::new(), 0))
    };
    let dest = if dest.as_os_str().is_empty() {
        let name = url.rsplit('/').next().unwrap_or("download");
        let name = name.split('?').next().unwrap_or("download");
        app.path()
            .download_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(if name.is_empty() { "download" } else { name })
    } else {
        dest
    };
    spawn_download(app, url, dest, resume_from);
    true
}

/// 重新打开最近关闭的普通标签：弹栈返回 url，前端负责用 new_tab 打开
#[tauri::command]
#[cfg(desktop)]
fn reopen_tab(app: AppHandle) -> Option<String> {
    app.state::<AppState>()
        .closed_tabs
        .lock()
        .unwrap()
        .pop()
        .map(|(url, _title)| url)
}

/// 备份数据结构：带版本号，便于后续格式升级兼容
#[derive(Serialize, Deserialize)]
struct BackupPayload {
    version: u32,
    exported_at: u64,
    history: Vec<HistoryEntry>,
    bookmarks: Vec<Bookmark>,
    #[serde(default)]
    passwords: Vec<PwRecord>,
    settings: Settings,
    downloads: Vec<DownloadInfo>,
}

/// 导出备份：历史/书签/设置/下载 -> 下载目录 trawl-backup-<时间戳>.json，返回绝对路径；失败返回空串
#[tauri::command]
#[cfg(desktop)]
fn export_backup(app: AppHandle, include_passwords: Option<bool>, session: Option<String>) -> Result<String, String> {
    let st: tauri::State<'_, AppState> = app.state::<AppState>();
    if include_passwords == Some(true) {
        let session = session.ok_or_else(|| "需要重新验证本机身份后才能导出密码".to_string())?;
        pw_consume_session(&app, "BACKUP", &session)?;
    }
    let payload = BackupPayload {
        version: 1,
        exported_at: now_ts(),
        history: st.history.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        bookmarks: st.bookmarks.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        passwords: if include_passwords.unwrap_or(false) {
            load_pw_records()
        } else {
            Vec::new()
        },
        settings: st.settings.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        downloads: st.downloads.lock().unwrap_or_else(|e| e.into_inner()).clone(),
    };
    let json = match serde_json::to_string_pretty(&payload) {
        Ok(j) => j,
        Err(e) => {
            debug_log(&format!("导出备份失败：序列化失败 {}", e));
            return Err(format!("备份序列化失败: {}", e));
        }
    };
    let dir = match app.path().download_dir() {
        Ok(d) => d,
        Err(e) => {
            debug_log(&format!("导出备份失败：获取下载目录失败 {}", e));
            return Err(format!("获取下载目录失败: {}", e));
        }
    };
    if let Err(e) = std::fs::create_dir_all(&dir) {
        debug_log(&format!("导出备份失败：创建目录失败 {}", e));
        return Err(format!("创建目录失败: {}", e));
    }
    let path = dir.join(format!("trawl-backup-{}.json", now_ts()));
    if let Err(e) = write_atomic(&path, &json) {
        debug_log(&format!("导出备份失败：写盘失败 {}", e));
        return Err(format!("写盘失败: {}", e));
    }
    let out = path.to_string_lossy().into_owned();
    debug_log(&format!(
        "导出备份成功 path={} 历史={} 书签={} 密码={} 下载={}",
        out, payload.history.len(), payload.bookmarks.len(), payload.passwords.len(), payload.downloads.len()
    ));
    notify_status(
        &app,
        "备份导出完成",
        if include_passwords == Some(true) { "备份含密码，仅本机同账户可恢复" } else { "备份不含密码，已写入下载目录" },
    );
    Ok(out)
}

/// 导入备份：校验版本/结构，按 url/site 去重合并回各状态并持久化；失败返回 false
#[tauri::command]
#[cfg(desktop)]
fn import_backup(app: AppHandle, path: String) -> bool {
    let content = match read_json_text(std::path::Path::new(&path)) {
        Some(c) => c,
        None => {
            debug_log(&format!("导入备份失败：读取文件失败 path={}", path));
            return false;
        }
    };
    let payload: BackupPayload = match serde_json::from_str(&content) {
        Ok(p) => p,
        Err(e) => {
            debug_log(&format!("导入备份失败：结构解析失败 path={} err={}", path, e));
            return false;
        }
    };
    if payload.version != 1 {
        debug_log(&format!("导入备份失败：版本不支持 version={}", payload.version));
        return false;
    }
    let st = app.state::<AppState>();
    // 历史：按 url 去重，同 url 保留较新的 ts
    {
        let mut list = st.history.lock().unwrap_or_else(|e| e.into_inner());
        for h in payload.history {
            if let Some(old) = list.iter_mut().find(|x| x.url == h.url) {
                if h.ts > old.ts { *old = h; }
            } else {
                list.push(h);
            }
        }
        if list.len() > HISTORY_CAP {
            let excess = list.len() - HISTORY_CAP;
            list.drain(0..excess);
        }
    }
    // 书签：按 url 去重
    {
        let mut list = st.bookmarks.lock().unwrap_or_else(|e| e.into_inner());
        for b in payload.bookmarks {
            if !list.iter().any(|x| x.url == b.url) { list.push(b); }
        }
    }
    // 密码：按 site + username 去重（blob 为 DPAPI/钥匙串密文，仅同机同账户可解）
    {
        let mut list = load_pw_records();
        for pw in payload.passwords {
            if !list.iter().any(|x| x.site == pw.site && x.username == pw.username) {
                list.push(pw);
            }
        }
        save_pw_records(&list);
    }
    // 设置：用户主动导入，以备份为准整体覆盖
    *st.settings.lock().unwrap_or_else(|e| e.into_inner()) = payload.settings;
    // 下载：按 url + ts 去重
    {
        let mut list = st.downloads.lock().unwrap_or_else(|e| e.into_inner());
        for d in payload.downloads {
            if !list.iter().any(|x| x.url == d.url && x.ts == d.ts) {
                list.push(d);
            }
        }
        if list.len() > DOWNLOAD_CAP {
            let excess = list.len() - DOWNLOAD_CAP;
            list.drain(0..excess);
        }
    }
    // 持久化（下载记录本应用不单独落盘，保留在内存并推送状态）
    save_history(&st);
    save_bookmarks(&st);
    let settings = st.settings.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Ok(json) = serde_json::to_string(&settings) {
        if let Err(e) = write_atomic(&data_root().join(SETTINGS_FILE), &json) {
            debug_log(&format!("写盘失败: {}", e));
        }
    }
    push_state(&app);
    debug_log(&format!("导入备份成功 path={}", path));
    true
}

/// 弹窗打开时显示的历史总条数（预估用）
#[tauri::command]
#[cfg(desktop)]
fn get_initial_history_count(state: State<'_, AppState>) -> usize {
    state.history.lock().unwrap_or_else(|e| e.into_inner()).len()
}

/// 当前页调起系统打印对话框（等同 Ctrl+P）
#[tauri::command]
#[cfg(desktop)]
fn print_page(app: AppHandle) {
    let state = app.state::<AppState>();
    let id = state.active_tab.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(id) = id {
        if let Some(wv) = app.get_webview(&id) {
            let _ = wv.eval("window.print()");
        }
    }
}

/// 应用版本号（菜单「关于」显示用）
#[tauri::command]
fn get_version(app: AppHandle) -> String {
    app.package_info().version.to_string()
}

/// 打开系统邮件客户端发送反馈
#[tauri::command]
#[cfg(desktop)]
fn open_feedback() {
    let url = "mailto:feedback@trawlbrowser.com?subject=Trawl%20%E5%8F%8D%E9%A6%88";
    #[cfg(windows)]
    let _ = std::process::Command::new("cmd").args(["/c", "start", "", url]).spawn();
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
    }
}

/// 退出整个应用（菜单「退出」）
#[tauri::command]
fn exit_app(app: AppHandle) {
    app.exit(0);
}

/// 全窗口截图（含浏览器界面），保存 PNG 到「图片\Trawl截图」，返回文件路径
#[cfg(windows)]
#[tauri::command]
fn capture_screen(app: AppHandle) -> Result<String, String> {
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, CreateCompatibleBitmap, SelectObject, DeleteObject, DeleteDC,
        GetWindowDC, ReleaseDC, HBITMAP,
    };
    use windows::Win32::Graphics::GdiPlus::{
        GdipCreateBitmapFromHBITMAP, GdipDisposeImage, GdipSaveImageToFile, GdiplusShutdown,
        GdiplusStartup, GdiplusStartupInput, GpBitmap, GpImage, Ok as GdiOk,
    };
    use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, PW_RENDERFULLCONTENT};
    use windows::core::PCWSTR;

    // 主窗口是纯 Window（无关联 webview），必须用 get_window；
    // get_webview_window("main") 永远返回 None，导致截图 100% 失败。
    let Some(win) = app.get_window("main") else {
        return Err("主窗口不存在".into());
    };
    let hwnd = win.hwnd().map_err(|e| e.to_string())?;
    let mut rect = windows::Win32::Foundation::RECT::default();
    unsafe { GetWindowRect(hwnd, &mut rect).map_err(|e| e.to_string())? };
    let w = (rect.right - rect.left).max(1);
    let h = (rect.bottom - rect.top).max(1);

    let hdc_win = unsafe { GetWindowDC(Some(hwnd)) };
    let hdc_mem = unsafe { CreateCompatibleDC(None) };
    let hbmp: HBITMAP = unsafe { CreateCompatibleBitmap(hdc_win, w, h) };
    let old = unsafe { SelectObject(hdc_mem, hbmp.into()) };
    let _ = unsafe { PrintWindow(hwnd, hdc_mem, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)) };
    unsafe { SelectObject(hdc_mem, old) };
    unsafe { ReleaseDC(Some(hwnd), hdc_win) };

    // 保存目标：图片\Trawl截图\trawl-时间.png（取不到图片目录则落到数据目录）
    let dir = unsafe {
        use windows::Win32::UI::Shell::{SHGetKnownFolderPath, FOLDERID_Pictures};
        match SHGetKnownFolderPath(&FOLDERID_Pictures, Default::default(), None) {
            Ok(p) => {
                let os = p.to_string().unwrap_or_default();
                if os.is_empty() { data_root().join("screenshots") } else { std::path::PathBuf::from(os).join("Trawl截图") }
            }
            Err(_) => data_root().join("screenshots"),
        }
    };
    let _ = std::fs::create_dir_all(&dir);
    let ts = now_ts();
    let file = dir.join(format!("trawl-{}-{:06}.png", ts, ts % 1000000));

    // GDI+ 编码 PNG
    let mut token = 0usize;
    let input = GdiplusStartupInput::default();
    unsafe { GdiplusStartup(&mut token, &input, std::ptr::null_mut()) };
    let mut bmp: *mut GpBitmap = std::ptr::null_mut();
    let mut ok = false;
    unsafe {
        if GdipCreateBitmapFromHBITMAP(hbmp, windows::Win32::Graphics::Gdi::HPALETTE::default(), &mut bmp) == GdiOk && !bmp.is_null() {
            let wpath: Vec<u16> = file.as_os_str().to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
            // PNG 编码器 CLSID {557CF406-1A04-11D3-9A73-0000F81EF32E}
            let clsid = windows::core::GUID::from_u128(0x557cf406_1a04_11d3_9a73_0000f81ef32e);
            let img: *mut GpImage = bmp.cast();
            ok = GdipSaveImageToFile(img, PCWSTR::from_raw(wpath.as_ptr()), &clsid, std::ptr::null()) == GdiOk;
            GdipDisposeImage(img);
        }
        GdiplusShutdown(token);
        let _ = DeleteObject(hbmp.into());
        let _ = DeleteDC(hdc_mem);
    }
    if ok { Ok(file.to_string_lossy().into_owned()) } else { Err("PNG 编码失败".into()) }
}

/// 删除浏览数据（设置页「隐私与安全」弹窗）。
/// hours: 1=过去1小时 / 24=过去24小时 / 168=过去7天 / 0=全部时间。
/// cookies/cache 为尽力删除：浏览器运行中部分文件被占用时返回 pending，重启浏览器后再次执行可清干净。
#[tauri::command]
#[cfg(desktop)]
fn clear_browsing_data(
    app: AppHandle,
    hours: u64,
    history: bool,
    cookies: bool,
    cache: bool,
    downloads: bool,
) -> serde_json::Value {
    let state = app.state::<AppState>();
    // hours 前端可控：乘法与减法都要防溢出，否则 debug panic / release 回绕导致误删历史
    let cutoff: u64 = if hours == 0 {
        0
    } else {
        hours.checked_mul(3600)
            .and_then(|secs| now_ts().checked_sub(secs))
            .unwrap_or(0)
    };
    let mut result = serde_json::json!({
        "history": 0, "downloads": 0, "cache_items": 0, "cache_pending": false
    });

    if history {
        let mut list = state.history.lock().unwrap_or_else(|e| e.into_inner());
        let before = list.len();
        list.retain(|h| h.ts < cutoff);
        result["history"] = serde_json::json!(before - list.len());
        drop(list);
        save_history(&state);
        push_state(&app);
    }

    if downloads {
        let mut list = state.downloads.lock().unwrap_or_else(|e| e.into_inner());
        let before = list.len();
        // 与 history 分支同语义：删除 cutoff 之后（所选时间范围内）的已完成/失败记录，
        // 保留范围外的旧记录 + 进行中的任务。hours=0 时 cutoff=0，仅留 started。
        // 注意：契约里写的 d.ts >= cutoff 方向相反（那样 hours=0 会一条不删），已按实际语义纠正。
        list.retain(|d| d.ts < cutoff || d.state == "started");
        result["downloads"] = serde_json::json!(before - list.len());
        drop(list);
        push_state(&app);
    }

    if cookies || cache {
        let base = webview_data_dir().join("EBWebView").join("Default");
        let mut targets: Vec<PathBuf> = Vec::new();
        if cache {
            for d in ["Cache", "Code Cache", "GPUCache", "DawnCache", "Service Worker/CacheStorage", "Service Worker/ScriptCache"] {
                targets.push(base.join(d));
            }
        }
        if cookies {
            targets.push(base.join("Cookies"));
            targets.push(base.join("Sessions"));
        }
        let mut removed = 0u64;
        let mut pending = false;
        for t in targets {
            if t.is_dir() {
                match std::fs::remove_dir_all(&t) { Ok(_) => removed += 1, Err(_) => pending = true }
            } else if t.is_file() {
                match std::fs::remove_file(&t) { Ok(_) => removed += 1, Err(_) => pending = true }
            }
        }
        result["cache_items"] = serde_json::json!(removed);
        result["cache_pending"] = serde_json::json!(pending);
    }

    debug_log(&format!("clear_browsing_data hours={} -> {}", hours, result));
    result
}

/// 截图存根：非 Windows 平台暂不支持（GDI+ 截图逻辑依赖 Win32 API）
#[cfg(not(windows))]
#[tauri::command]
fn capture_screen(_app: AppHandle) -> Result<String, String> {
    Err("截图功能目前仅支持 Windows 版".to_string())
}

/// 在资源管理器里定位下载文件
#[tauri::command]
#[cfg(desktop)]
fn reveal_download(path: String) {
    if path.is_empty() || !std::path::Path::new(&path).exists() {
        return;
    }
    #[cfg(windows)]
    {
        use windows::core::{HSTRING, PCWSTR};
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SHOW_WINDOW_CMD;
        // explorer /select, 后面必须带引号包住路径，否则含空格的路径会定位失败
        let params = HSTRING::from(format!("/select,\"{}\"", path));
        let op = HSTRING::from("open");
        let explorer = HSTRING::from("explorer.exe");
        unsafe {
            ShellExecuteW(None, &op, &explorer, PCWSTR::from_raw(params.as_ptr()), None, SHOW_WINDOW_CMD(1));
        }
    }
    // macOS：Finder 选中文件
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open")
            .args(["-R", &path])
            .spawn();
    }
}

/// 用系统默认程序打开已下载文件（对应下载面板的「打开」按钮）
#[tauri::command]
#[cfg(desktop)]
fn open_download_file(path: String) -> bool {
    if path.is_empty() || !std::path::Path::new(&path).exists() {
        return false;
    }
    #[cfg(windows)]
    {
        use windows::core::HSTRING;
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SHOW_WINDOW_CMD;
        let file = HSTRING::from(&path);
        let op = HSTRING::from("open");
        return unsafe { ShellExecuteW(None, &op, &file, None, None, SHOW_WINDOW_CMD(1)) }.0 as i32 > 32;
    }
    #[cfg(target_os = "macos")]
    {
        return std::process::Command::new("open").arg(&path).spawn().is_ok();
    }
    #[allow(unreachable_code)]
    false
}

/// 在系统文件管理器里打开指定目录
fn open_dir(dir: PathBuf) {
    let _ = std::fs::create_dir_all(&dir);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("explorer")
            .arg(dir.as_os_str())
            .creation_flags(0x08000000) // CREATE_NO_WINDOW
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(&dir).spawn();
    }
}

/// 打开系统「下载」文件夹
#[tauri::command]
#[cfg(desktop)]
fn open_download_dir(app: AppHandle) {
    open_dir(effective_download_dir(&app));
}

/// 选择下载目录：系统文件夹对话框，返回路径；取消返回空串。
#[tauri::command]
#[cfg(desktop)]
async fn choose_download_dir(app: AppHandle) -> String {
    tauri::async_runtime::spawn_blocking(move || {
        app.dialog()
            .file()
            .blocking_pick_folder()
            .and_then(|p| p.into_path().ok())
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
    })
    .await
    .unwrap_or_default()
}

/// 打开应用数据目录（状态、书签、历史等都存在这里）
#[tauri::command]
#[cfg(desktop)]
fn open_data_dir() {
    open_dir(data_root());
}

// ==================== 键盘快捷键 ====================

/// 热键线程 id（0 表示未就绪）
static HOTKEY_TID: AtomicU32 = AtomicU32::new(0);
/// 自定义线程消息：注册 / 注销热键
const WM_HOTKEYS_ON: u32 = 0x8001; // WM_APP + 1
const WM_HOTKEYS_OFF: u32 = 0x8002; // WM_APP + 2

// MOD_ALT = 0x0001, MOD_CONTROL = 0x0002, MOD_SHIFT = 0x0004, MOD_NOREPEAT = 0x4000
const MOD_ALT_NR: u32 = 0x0001 | 0x4000;
const MOD_CTRL_NR: u32 = 0x0002 | 0x4000;
const MOD_CTRL_SHIFT_NR: u32 = 0x0002 | 0x0004 | 0x4000;

const HOTKEYS: [(i32, u32, u32); 25] = [
    (1, MOD_CTRL_NR, b'T' as u32),
    (2, MOD_CTRL_NR, b'H' as u32),
    (3, MOD_CTRL_NR, b'F' as u32),
    (4, MOD_CTRL_NR, b'K' as u32),
    (5, MOD_CTRL_NR, b'D' as u32),
    (6, MOD_CTRL_NR, b'L' as u32),
    (7, MOD_ALT_NR, 0x25), // VK_LEFT
    (8, MOD_ALT_NR, 0x27), // VK_RIGHT
    (9, MOD_CTRL_NR, b'W' as u32),
    (10, MOD_CTRL_NR, b'R' as u32),
    (11, MOD_CTRL_NR, b'J' as u32),
    (12, MOD_CTRL_SHIFT_NR, b'B' as u32),
    (13, MOD_CTRL_NR, 0xBB), // VK_OEM_PLUS  Ctrl+=
    (14, MOD_CTRL_NR, 0xBD), // VK_OEM_MINUS Ctrl+-
    (15, MOD_CTRL_NR, b'0' as u32),
    (16, MOD_CTRL_NR, 0x09),        // VK_TAB       Ctrl+Tab   下一个标签
    (17, MOD_CTRL_SHIFT_NR, 0x09),  // VK_TAB       Ctrl+Shift+Tab 上一个标签
    // 只在 Trawl 窗口聚焦期间注册（set_hotkeys_enabled 按 Focused 切换），
    // 焦点在标签页 webview 里时 chrome 的 keydown 收不到，靠这两条全局热键补齐。
    // Ctrl+Shift+T 恢复最近关闭标签；Ctrl+Shift+L 标签列表。
    (18, MOD_CTRL_SHIFT_NR, b'T' as u32),
    (19, MOD_CTRL_SHIFT_NR, b'L' as u32),
    (20, 0, 0x7A), // VK_F11 全屏切换（无修饰键）
    (21, 0, 0x7B), // VK_F12 开发者工具（无修饰键）
    (22, MOD_CTRL_SHIFT_NR, b'N' as u32), // Ctrl+Shift+N 新建无痕窗口
    (23, MOD_CTRL_NR, b'G' as u32),       // Ctrl+G 查找下一处
    (24, MOD_CTRL_SHIFT_NR, b'I' as u32), // Ctrl+Shift+I 开发者工具
    (25, MOD_CTRL_NR, b'P' as u32),       // Ctrl+P 打印（页面聚焦时由全局热键补发）
];

/// 非 Windows 平台：热键依赖 Win32 RegisterHotKey，暂不提供
#[cfg(not(windows))]
fn set_hotkeys_enabled(_enabled: bool) {}

/// 只在主窗口获得焦点时注册热键。
/// RegisterHotKey 是**系统级**抢占：老版本不问焦点就注册 Ctrl+T/F/L…，
/// 结果用户在 Word、VS Code 里按 Ctrl+F 会弹 Trawl 的查找条，这是最招人恨的缺陷。
#[cfg(windows)]
fn set_hotkeys_enabled(enabled: bool) {
    let tid = HOTKEY_TID.load(Ordering::Relaxed);
    if tid == 0 {
        return;
    }
    use windows::Win32::UI::WindowsAndMessaging::PostThreadMessageW;
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    unsafe {
        let _ = PostThreadMessageW(
            tid,
            if enabled { WM_HOTKEYS_ON } else { WM_HOTKEYS_OFF },
            WPARAM(0),
            LPARAM(0),
        );
    }
}

/// 非 Windows 平台：全局热键暂不提供
#[cfg(not(windows))]
fn start_global_hotkeys(_app: AppHandle) {}

/// 全局热键线程：独立消息循环，不依赖任何 webview 是否有焦点
/// （webview 内部按键不会冒泡到宿主窗口，这是 Tauri 多 webview 架构的硬限制）
#[cfg(windows)]
fn start_global_hotkeys(app: AppHandle) {
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, GetMessageW, TranslateMessage, MSG, WM_HOTKEY,
    };

    std::thread::spawn(move || {
        HOTKEY_TID.store(unsafe { GetCurrentThreadId() }, Ordering::Relaxed);
        debug_log("hotkey thread ready（等待窗口聚焦后注册）");

        let mut msg = MSG::default();
        loop {
            let r = unsafe { GetMessageW(&mut msg, None, 0, 0) };
            if r.0 <= 0 {
                break;
            }
            match msg.message {
                WM_HOTKEY => {
                    let id = msg.wParam.0 as u32;
                    match id {
                        1 => { let _ = app.emit_to(CHROME_LABEL, "shortcut", serde_json::json!({ "what": "new_tab" })); }
                        2 => show_overlay(&app, "history"),
                        3 => show_overlay(&app, "find"),
                        4 => show_overlay(&app, "palette"),
                        5 => { let _ = app.emit_to(CHROME_LABEL, "shortcut", serde_json::json!({ "what": "bookmark" })); }
                        6 => { let _ = app.emit_to(CHROME_LABEL, "shortcut", serde_json::json!({ "what": "address" })); }
                        7 => { let _ = app.emit_to(CHROME_LABEL, "shortcut", serde_json::json!({ "what": "back" })); }
                        8 => { let _ = app.emit_to(CHROME_LABEL, "shortcut", serde_json::json!({ "what": "forward" })); }
                        9 => { let _ = app.emit_to(CHROME_LABEL, "shortcut", serde_json::json!({ "what": "close_tab" })); }
                        10 => { let _ = app.emit_to(CHROME_LABEL, "shortcut", serde_json::json!({ "what": "reload" })); }
                        11 => { let _ = app.emit_to(CHROME_LABEL, "shortcut", serde_json::json!({ "what": "downloads" })); }
                        12 => { let _ = app.emit_to(CHROME_LABEL, "shortcut", serde_json::json!({ "what": "bookmarks" })); }
                        13 => { let _ = app.emit_to(CHROME_LABEL, "shortcut", serde_json::json!({ "what": "zoom_in" })); }
                        14 => { let _ = app.emit_to(CHROME_LABEL, "shortcut", serde_json::json!({ "what": "zoom_out" })); }
                        15 => { let _ = app.emit_to(CHROME_LABEL, "shortcut", serde_json::json!({ "what": "zoom_reset" })); }
                        16 => { let _ = app.emit_to(CHROME_LABEL, "shortcut", serde_json::json!({ "what": "tab_next" })); }
                        17 => { let _ = app.emit_to(CHROME_LABEL, "shortcut", serde_json::json!({ "what": "tab_prev" })); }
                        18 => { let _ = app.emit_to(CHROME_LABEL, "shortcut", serde_json::json!({ "what": "reopen_tab" })); }
                        19 => { let _ = app.emit_to(CHROME_LABEL, "shortcut", serde_json::json!({ "what": "tablist" })); }
                        20 => { let _ = app.emit_to(CHROME_LABEL, "shortcut", serde_json::json!({ "what": "fullscreen" })); }
                        21 => { let _ = app.emit_to(CHROME_LABEL, "shortcut", serde_json::json!({ "what": "devtools" })); }
                        22 => { let _ = app.emit_to(CHROME_LABEL, "shortcut", serde_json::json!({ "what": "incognito" })); }
                        23 => { let _ = app.emit_to(CHROME_LABEL, "shortcut", serde_json::json!({ "what": "find_next" })); }
                        24 => { let _ = app.emit_to(CHROME_LABEL, "shortcut", serde_json::json!({ "what": "devtools" })); }
                        25 => { let _ = app.emit_to(CHROME_LABEL, "shortcut", serde_json::json!({ "what": "print" })); }
                        _ => {}
                    }
                }
                WM_HOTKEYS_ON => {
                    // 先注销全部再注册：否则已注册成功的键会返回 ALREADY_REGISTERED，
                    // 被误当成失败刷屏（窗口每次聚焦都会走到这里）。
                    for (id, _, _) in HOTKEYS {
                        let _ = unsafe { UnregisterHotKey(None, id) };
                    }
                    for (id, mods, vk) in HOTKEYS {
                        let _ = unsafe {
                            RegisterHotKey(None, id, HOT_KEY_MODIFIERS(mods), vk)
                        };
                        // 注册失败是常态（F12 常被系统占用），静默跳过，不刷日志
                    }
                }
                WM_HOTKEYS_OFF => {
                    for (id, _, _) in HOTKEYS {
                        let _ = unsafe { UnregisterHotKey(None, id) };
                    }
                }
                _ => {}
            }
            unsafe {
                let _ = TranslateMessage(&msg);
                let _ = DispatchMessageW(&msg);
            }
        }
    });
}

pub fn run() {
    // 窗口程序没有控制台，panic 默认静默；统一落盘，方便排查
    std::panic::set_hook(Box::new(|info| {
        debug_log(&format!("PANIC: {}", info));
    }));
    desktop_run();
}

/// 任务栏 / Alt-Tab 图标修复（仅 Windows）。
/// tao 只给窗口设了小图标（WM_SETICON ICON_SMALL），而任务栏按钮读的是大图标
/// （ICON_BIG），窗口类图标又为空 → 任务栏显示空白。
/// 这里把窗口已持有的小图标句柄（内容即应用 logo）补设到大图标；
/// 主窗口额外设窗口类图标作为进程级兜底。拿不到句柄就不动，
/// 绝不回退到系统通用图标（那会把正确 logo 覆盖成白框）。
#[cfg(windows)]
fn apply_taskbar_icon(hwnd_ptr: *mut std::ffi::c_void, set_class_icon: bool) {
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        LoadIconW, SendMessageW, SetClassLongPtrW, GCLP_HICON, GCLP_HICONSM, ICON_BIG,
        ICON_SMALL, WM_GETICON, WM_SETICON,
    };
    use windows::core::PCWSTR;
    let hwnd = HWND(hwnd_ptr);
    unsafe {
        // 1) 优先取 Tauri 创建窗口时已设好的小图标句柄
        let mut hicon = SendMessageW(hwnd, WM_GETICON, Some(WPARAM(ICON_SMALL as usize)), Some(LPARAM(0))).0;
        if hicon == 0 {
            hicon = SendMessageW(hwnd, WM_GETICON, Some(WPARAM(ICON_BIG as usize)), Some(LPARAM(0))).0;
        }
        // 2) 兜底：从 exe 图标资源按 ID 1..16 加载（winres 嵌入的图标组）
        if hicon == 0 {
            if let Ok(hmod) = GetModuleHandleW(None) {
                let hinst = windows::Win32::Foundation::HINSTANCE(hmod.0 as isize as *mut std::ffi::c_void);
                for id in 1u16..=16 {
                    if let Ok(h) = LoadIconW(Some(hinst), PCWSTR(id as *const u16)) {
                        hicon = h.0 as isize;
                        break;
                    }
                }
            }
        }
        if hicon == 0 {
            return;
        }
        // 3) 大图标（任务栏 / Alt-Tab）与小图标（标题栏）都设为应用图标
        let _ = SendMessageW(hwnd, WM_SETICON, Some(WPARAM(ICON_BIG as usize)), Some(LPARAM(hicon)));
        let _ = SendMessageW(hwnd, WM_SETICON, Some(WPARAM(ICON_SMALL as usize)), Some(LPARAM(hicon)));
        // 4) 主窗口再设窗口类图标（进程级兜底；句柄随主窗口存活到进程退出，无悬垂）
        if set_class_icon {
            let _ = SetClassLongPtrW(hwnd, GCLP_HICON, hicon);
            let _ = SetClassLongPtrW(hwnd, GCLP_HICONSM, hicon);
        }
    }
}

/// 桌面入口（Windows / macOS）：多 webview 架构（chrome UI + 每标签一个 webview）
#[cfg(desktop)]
fn desktop_run() {
    let app = tauri::Builder::default()
        // 单实例：两个实例会共享同一份数据目录与 WebView2 缓存，会话互相覆盖、窗口互相抢焦点。
        // 第二次启动时把已有窗口提到前台，然后本进程退出。
        .plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            use tauri::Manager;
            app.state::<AppState>().find_query.lock().unwrap_or_else(|e| e.into_inner()).clear();
            if let Some(w) = app.get_window("main") {
                let _ = w.unminimize();
                let _ = w.show();
                let _ = w.set_focus();
            }
            // 第二个实例带 URL 启动时，把网址交给已运行的实例在新标签打开
            for arg in argv.iter().skip(1) {
                if arg.starts_with("http://") || arg.starts_with("https://") || arg.starts_with("trawl://") {
                    navigate_new_tab(app.clone(), arg.clone());
                }
            }
        }))
        // 文件选择器：导入书签/密码/备份时让用户挑文件（desktop_run 已 cfg(desktop) 门控）
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .manage(AppState {
            settings: Mutex::new(load_settings()),
            ..Default::default()
        })
        .invoke_handler(tauri::generate_handler![
            initial_state,
            new_tab,
            open_internal,
            page_pressed,
            page_context_menu,
            report_favicon,
            close_tabs,
            close_all_tabs_and_newtab,
            set_pins,
            close_other_tabs,
            duplicate_tab,
            activate_tab,
            close_tab_cmd,
            reopen_tab,
            move_tab,
            toggle_pin,
            create_folder,
            delete_folder,
            rename_folder,
            move_tab_to_folder,
            toggle_bookmark,
            remove_bookmark,
            create_bookmark_folder,
            rename_bookmark_folder,
            delete_bookmark_folder,
            move_bookmark,
            reorder_bookmarks,
            rename_bookmark,
            remove_bookmarks_batch,
            get_history,
            clear_history,
            remove_history_entry,
            find_in_page,
            report_find_result,
            show_find_result,
            new_workspace,
            rename_workspace,
            ungroup_workspace,
            switch_workspace_cmd,
            close_workspace,
            close_group_tabs,
            navigate,
            nav_back,
            nav_forward,
            nav_reload,
            stop_loading,
            layout,
            get_settings,
            save_settings,
            reset_settings,
            set_autostart,
            open_default_apps,
            get_extensions,
            save_extensions,
            toggle_translate,
            translate_text,
            import_bookmarks,
            pw_list,
            pw_match,
            pw_reveal,
            pw_autofill,
            pw_request_save,
            pw_check,
            pw_confirm_insecure,
            pw_session,
            pw_add,
            pw_update,
            pw_del,
            pw_import_csv,
            pw_import_csv_preview,
            verify_user_consent,
            force_close_app,
            navigate_new_tab,
            toggle_reader,
            debug_msg,
            emit_shortcut,
            ui_action,
            close_overlay,
            dismiss_overlay,
            open_quickbar,
            open_menu,
            open_brandpanel,
            open_tablist,
            push_suggest,
            resize_overlay,
            zoom_page,
            get_downloads,
            clear_downloads,
            download_cancel,
            download_pause,
            download_resume,
            delete_download,
            download_retry,
            export_backup,
            import_backup,
            export_bookmarks_html,
            export_passwords_csv,
            clear_browsing_data,
            get_initial_history_count,
            print_page,
            get_version,
            open_feedback,
            exit_app,
            capture_screen,
            reveal_download,
            open_download_file,
            open_download_dir,
            choose_download_dir,
            open_data_dir,
            open_ctxmenu,
            get_ctxmenu,
            ctxmenu_pick,
            win_minimize,
            win_toggle_maximize,
            win_close,
            check_update,
            skip_update,
            open_external,
            start_update_download,
            install_update,
            smart_organize,
            sort_tabs,
            toggle_vertical_tabs,
            open_standalone_window
        ])
        .setup(|app| {
            // 白屏排查锚点：setup 里每一步都落盘。进程活着但没有 WebView2 子进程、
            // 且看不到 "app ready" 时，靠这几条日志可定位卡在哪一步（常见于
            // WebView2 用户数据目录被上一次未退出的实例占用）。
            debug_log("=== setup start ===");
            start_creator(app.handle().clone());
            // 任务栏托盘：关闭窗口默认缩到这里（设置里可改成完全关闭）
            {
                use tauri::menu::{Menu, MenuItem};
                use tauri::tray::{TrayIconBuilder, TrayIconEvent};
                let open = MenuItem::with_id(app, "tray-open", "打开 Trawl", true, None::<&str>)
                    .map_err(|e| format!("创建托盘菜单项失败: {e}"))?;
                let quit = MenuItem::with_id(app, "tray-quit", "退出 Trawl", true, None::<&str>)
                    .map_err(|e| format!("创建托盘菜单项失败: {e}"))?;
                let menu = Menu::with_items(app, &[&open, &quit])
                    .map_err(|e| format!("创建托盘菜单失败: {e}"))?;
                TrayIconBuilder::with_id("trawl-tray")
                    .icon(
                        app.default_window_icon()
                            .cloned()
                            .expect("应用图标缺失（打包配置未包含 icon）"),
                    )
                    .tooltip("Trawl 元搜浏览器")
                    .menu(&menu)
                    .show_menu_on_left_click(false)
                    .on_menu_event(|app, event| match event.id().as_ref() {
                        "tray-open" => show_main_window(app),
                        "tray-quit" => app.exit(0),
                        _ => {}
                    })
                    .on_tray_icon_event(|tray, event| {
                        // 左键单击托盘图标：恢复主窗口
                        if let TrayIconEvent::Click {
                            button: tauri::tray::MouseButton::Left,
                            button_state: tauri::tray::MouseButtonState::Up,
                            ..
                        } = event
                        {
                            show_main_window(tray.app_handle());
                        }
                    })
                    .build(app)
                    .map_err(|e| format!("创建托盘失败: {e}"))?;
            }
            let app_icon = app
                .default_window_icon()
                .cloned()
                .expect("应用图标缺失（打包配置未包含 icon）");
            let window = WindowBuilder::new(app, "main")
                .title("Trawl")
                .icon(app_icon)?
                .inner_size(1240.0, 820.0)
                .min_inner_size(720.0, 480.0)
                // 无边框：标题栏由 chrome webview 自己画（夸克 / Tabbit 风格），
                // Windows 下 undecorated_resizing 会自动挂上边缘缩放钩子。
                .decorations(false)
                .shadow(true)
                // 窗口底色跟 chrome 一致（浅灰），避免全屏/启动瞬间露出黑底
                .background_color(tauri::window::Color(0xf5, 0xf7, 0xf9, 0xff))
                .build()
                .map_err(|e| format!("创建主窗口失败: {e}"))?;
            // 任务栏/Alt-Tab 图标：tao 只设了小图标，任务栏读大图标（且类图标为空）会显示空白。
            #[cfg(windows)]
            {
                if let Ok(raw) = window.hwnd() {
                    apply_taskbar_icon(raw.0 as *mut std::ffi::c_void, true);
                }
            }
            // 启动居中 + 分辨率适配：默认尺寸不超过主屏的 88%（逻辑像素），
            // 小屏幕按比例缩小，避免窗口超出屏幕或偏在角落。
            {
                let _ = window.center();
                if let Ok(Some(mon)) = window.primary_monitor() {
                    let scale = mon.scale_factor();
                    let mw = mon.size().width as f64 / scale;
                    let mh = mon.size().height as f64 / scale;
                    let w = (mw * 0.88).min(1240.0).max(760.0);
                    let h = (mh * 0.88).min(820.0).max(540.0);
                    let _ = window.set_size(tauri::LogicalSize::new(w, h));
                    let _ = window.center();
                }
            }
            let size = window.inner_size().unwrap_or_default();
            debug_log("=== setup: main window created, adding chrome webview ===");
            // 初始化内容区布局（逻辑像素），避免第一帧标签页用 800x600 的默认值
            {
                let st = app.state::<AppState>();
                let scale = window.scale_factor().unwrap_or(1.0);
                let lw = size.width as f64 / scale;
                let lh = size.height as f64 / scale;
                *st.layout.lock().unwrap_or_else(|e| e.into_inner()) = (0.0, 0.0, lw, lh);
            }
            window
                .add_child(
                    WebviewBuilder::new(
                        CHROME_LABEL,
                        WebviewUrl::External(versioned_url("index.html").parse().expect("chrome url")),
                    )
                        .data_directory(webview_data_dir())
                        .on_web_resource_request(|request, response| apply_internal_csp(&request, response))
                        // 启动瞬间 chrome 底色：避免窗口先闪一帧黑/白
                        .background_color(tauri::window::Color(0xf5, 0xf7, 0xf9, 0xff)),
                    tauri::PhysicalPosition::new(0, 0),
                    size,
                )
                .map_err(|e| format!("创建UI webview失败: {e}"))?;
            debug_log("=== setup: chrome webview added ===");
            // 启动即最大化（保留任务栏，不像真全屏那样遮住 dock）。
            // 放在 chrome webview 添加之后；尺寸跳变由前端 #fs-veil 遮罩盖住。
            let _ = window.maximize();
            // 预热浮层放在创建线程里做：add_child 不能在主线程调用
            spawn_create(app.handle(), |app| warm_popups(app));
            Ok(())
        })
        .on_window_event(|window, event| {
            if window.label() != "main" {
                return;
            }
            match event {
                tauri::WindowEvent::Resized(_) => {
                    let size = window.inner_size().unwrap_or_default();
                    if let Some(ui) = window.get_webview(CHROME_LABEL) {
                        let _ = ui.set_bounds(tauri::Rect {
                            position: tauri::PhysicalPosition::new(0, 0).into(),
                            size: size.into(),
                        });
                    }
                    let app = window.app_handle().clone();
                    let state = app.state::<AppState>();
                    {
                        let scale = window.scale_factor().unwrap_or(1.0);
                        let mut l = state.layout.lock().unwrap_or_else(|e| e.into_inner());
                        // 保留 x：竖直标签栏时内容区向右让出 188px，resize 不能把它清零
                        let old_x = l.0;
                        let chrome_h = l.1;
                        let lw = size.width as f64 / scale;
                        let lh = size.height as f64 / scale;
                        *l = (old_x, chrome_h, (lw - old_x).max(0.0), (lh - chrome_h).max(0.0));
                    }
                    // 内容区立即重排：以前只等 chrome 的 resize 事件上报，
                    // 拖动窗口时页面区会滞后一拍，露出白边。
                    // 注意：如果需要新建 webview，不能在主线程做（会自锁），丢给工作线程。
                    if missing_webview(&app, &state) {
                        refresh_view(&app);
                    } else {
                        show_active_tab(&app, &state);
                    }

                    // 浮层跟随窗口：按注册表逐项重算锚点，不再只处理栈顶一项。
                    let info = state
                        .overlay
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .stack
                        .iter()
                        .map(|i| (i.label.clone(), i.kind.clone(), i.w, i.height))
                        .collect::<Vec<_>>();
                    for (label, kind, width, height) in info {
                        let (ox, oy, ow, oh) = overlay_rect(&state, &kind);
                        let (ox, oy, ow, oh) = constrain_popup_rect(&app, ox, oy, ow, oh.min(height));
                        let registry = state.overlay.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(item) = registry.stack.iter().rev().find(|item| item.label == label) {
                            let generation = item.generation;
                            debug_log(&format!(
                                "overlay-resize kind={} label={} generation={} rect={},{},{},{}",
                                kind, label, generation, ox, oy, ow, oh
                            ));
                        }
                        if let Some(wv) = app.get_webview(&label) {
                            let next = tauri::Rect {
                                position: LogicalPosition::new(ox, oy).into(),
                                size: LogicalSize::new(ow.max(width), oh).into(),
                            };
                            let changed = wv.bounds().map(|old| {
                                old.position != next.position || old.size != next.size
                            }).unwrap_or(true);
                            if changed {
                                let _ = wv.set_bounds(next);
                            }
                        }
                    }
                }
                tauri::WindowEvent::Focused(focused) => {
                    set_hotkeys_enabled(*focused);
                }
                // 「关闭确认」插件：标签数达到阈值时先弹 chrome 内确认框，而不是直接关窗
                tauri::WindowEvent::CloseRequested { api, .. } => {
                    let guard = builtin_ext("trawl-close-guard");
                    let enabled = guard.as_ref().map(|x| x.enabled).unwrap_or(false);
                    let threshold = guard
                        .as_ref()
                        .and_then(|x| x.cfg.get("threshold"))
                        .and_then(|v| v.as_str())
                        .and_then(|s| s.parse::<usize>().ok())
                        .unwrap_or(5);
                    let count = window
                        .app_handle()
                        .state::<AppState>()
                        .tabs
                        .lock()
                        .unwrap()
                        .len();
                    let bypass = CLOSE_BYPASS.swap(false, Ordering::SeqCst);
                    let app2 = window.app_handle().clone();
                    if enabled && !bypass && count >= threshold {
                        api.prevent_close();
                        // 主线程 emit_to 会静默丢事件（确认框永远不出现 → 窗口“关不掉”），
                        // 必须丢到工作线程发送
                        std::thread::spawn(move || {
                            let _ = app2.emit_to(CHROME_LABEL, "close-guard", count);
                        });
                        return;
                    }
                    // 关闭行为设置：tray = 缩到任务栏托盘（默认）；exit = 完全关闭。
                    // bypass（force_close_app / 托盘「退出」）直通，不受影响。
                    let action = app2
                        .state::<AppState>()
                        .settings
                        .lock()
                        .unwrap()
                        .close_action
                        .clone();
                    if !bypass && action != "exit" {
                        api.prevent_close();
                        let _ = window.hide();
                        // 托盘还没建（理论上 setup 就建了）就兜底提示，避免窗口"消失"
                        if app2.tray_by_id("trawl-tray").is_none() {
                            let _ = window.show();
                        } else if !TRAY_HINT_SHOWN.swap(true, Ordering::SeqCst) {
                            let app3 = app2.clone();
                            std::thread::spawn(move || {
                                let _ = app3.emit_to(CHROME_LABEL, "tray-hint", ());
                            });
                        }
                    }
                }
                _ => {}
            }
        })
        .build(tauri::generate_context!())
        .expect("构建 Trawl 应用失败");

    start_state_worker(app.handle().clone());

    app.run(|app_handle, event| match event {
        RunEvent::Ready => {
            debug_log(&format!(
                "=== app ready v{} exe={:?} ===",
                env!("CARGO_PKG_VERSION"),
                std::env::current_exe()
            ));
            start_global_hotkeys(app_handle.clone());
            restore_state(app_handle);
            // 启动更新检测（3 秒后后台执行，不打扰启动流程）
            startup_update_check(app_handle.clone());
            let state = app_handle.state::<AppState>();
            let has_ws = !state.workspaces.lock().unwrap_or_else(|e| e.into_inner()).is_empty();
            if !has_ws {
                state.workspaces.lock().unwrap_or_else(|e| e.into_inner()).push(Workspace {
                    id: "ws-default".into(),
                    name: "日常".into(),
                    icon: "🏠".into(),
                });
                state.workspaces.lock().unwrap_or_else(|e| e.into_inner()).push(Workspace {
                    id: "ws-work".into(),
                    name: "工作".into(),
                    icon: "💼".into(),
                });
                state.workspaces.lock().unwrap_or_else(|e| e.into_inner()).push(Workspace {
                    id: "ws-fun".into(),
                    name: "娱乐".into(),
                    icon: "🎮".into(),
                });
                *state.active_workspace.lock().unwrap_or_else(|e| e.into_inner()) = "ws-default".into();
            }
            drop(state);
            let active_ws = app_handle
                .state::<AppState>()
                .active_workspace
                .lock()
                .unwrap()
                .clone();
            let ws_has_tab = app_handle
                .state::<AppState>()
                .tabs
                .lock()
                .unwrap()
                .iter()
                .any(|t| t.workspace_id == active_ws);
            let use_internal = app_handle
                .state::<AppState>()
                .settings
                .lock()
                .unwrap()
                .newtab
                == "internal";
            let start_url = if use_internal { "trawl://newtab".to_string() } else { HOME_URL.to_string() };
            // 第一个标签页的 webview 不能在 Ready 回调里建：主线程此时还在事件分发中，
            // add_child 会等主线程消息循环 → 整个窗口假死。统一丢到工作线程。
            let st = app_handle.state::<AppState>();
            if !ws_has_tab {
                let _ = create_tab(app_handle, &st, start_url, active_ws, true);
            } else {
                refresh_view(app_handle);
                push_state(app_handle);
            }
        }
        RunEvent::ExitRequested { .. } => {
            save_state(app_handle);
        }
        _ => {}
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_site_match_is_parent_to_subdomain_only() {
        assert!(pw_site_matches_policy("example.com", "example.com", "subdomains"));
        assert!(pw_site_matches_policy("example.com", "mail.example.com", "subdomains"));
        assert!(!pw_site_matches_policy("mail.example.com", "example.com", "subdomains"));
        assert!(!pw_site_matches_policy("evil-example.com", "example.com", "subdomains"));
    }

    #[test]
    fn password_site_match_policy_exact_by_default() {
        assert!(pw_site_matches_policy("https://www.example.com/path", "example.com", "exact"));
        assert!(!pw_site_matches_policy("example.com", "mail.example.com", "exact"));
        assert!(pw_site_matches_policy("example.com", "mail.example.com", "subdomains"));
        assert!(!pw_site_matches_policy("mail.example.com", "example.com", "subdomains"));
        assert!(!pw_site_matches_policy("evil-example.com", "example.com", "subdomains"));
    }

    #[test]
    fn password_fingerprint_matches_known_sha256_prefix() {
        let expected = pw_password_fingerprint("password");
        assert_eq!(expected.len(), 64);
        assert!(expected.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(pw_password_fingerprint("password"), pw_password_fingerprint("Password"));
    }

    #[test]
    fn password_duplicate_detection_uses_fingerprint() {
        let record = PwRecord {
            id: "pw-test".into(),
            site: "example.com".into(),
            username: "user".into(),
            blob: String::new(),
            note: String::new(),
            password_fingerprint: pw_password_fingerprint("password"),
        };
        assert_eq!(record.password_fingerprint, pw_password_fingerprint("password"));
        assert_ne!(record.password_fingerprint, pw_password_fingerprint("password1"));
    }

    fn engine(name: &str, tpl: &str) -> SearchEngine {
        SearchEngine { name: name.into(), template: tpl.into() }
    }
    fn settings_with(engines: Vec<SearchEngine>, def: &str) -> Settings {
        Settings { engines, default_engine: def.into(), ..Settings::default() }
    }

    #[test]
    fn chrome_bookmarks_roots_object_parsed() {
        // Chrome/Edge 的 Bookmarks 文件：roots 是 object（bookmark_bar/other/synced），
        // 每个 folder 才有 children —— 必须递归遍历 object 的 value
        let json = serde_json::json!({
            "checksum": "x",
            "roots": {
                "bookmark_bar": {
                    "type": "folder", "name": "Bookmarks bar",
                    "children": [
                        {"type": "url", "name": "Bing", "url": "https://www.bing.com/"},
                        {"type": "folder", "name": "子文件夹", "children": [
                            {"type": "url", "name": "GitHub", "url": "https://github.com/"}
                        ]}
                    ]
                },
                "other": {"type": "folder", "name": "Other bookmarks", "children": [
                    {"type": "url", "name": "百度", "url": "https://www.baidu.com/"}
                ]},
                "synced": {"type": "folder", "name": "Mobile bookmarks", "children": []}
            },
            "version": 1
        });
        let mut out = Vec::new();
        // 与 import_bookmarks 一致：遍历 roots 的各桶 children，桶名不计入路径
        if let Some(roots) = json.get("roots").and_then(|r| r.as_object()) {
            for (_, bucket) in roots {
                if let Some(children) = bucket.get("children") {
                    collect_bookmark_nodes(Some(children), &mut out, "");
                }
            }
        }
        assert_eq!(out.len(), 3, "应收集全部 3 条书签（含嵌套文件夹）");
        assert!(out.iter().any(|b| b.url == "https://www.bing.com/"));
        assert!(out.iter().any(|b| b.url == "https://github.com/"));
        assert!(out.iter().any(|b| b.url == "https://www.baidu.com/"));
        // 文件夹路径：根桶名（Bookmarks bar）不计入，只保留真实子文件夹
        let gh = out.iter().find(|b| b.url == "https://github.com/").unwrap();
        assert_eq!(gh.folder, "子文件夹", "嵌套文件夹应记录路径，不含根桶名");
        let bing = out.iter().find(|b| b.url == "https://www.bing.com/").unwrap();
        assert_eq!(bing.folder, "", "根桶直属书签 folder 应为空");
    }

    #[test]
    fn netscape_html_folder_path_parsed() {
        let html = r#"<!DOCTYPE NETSCAPE-Bookmark-file-1>
<TITLE>Bookmarks</TITLE>
<H1>Bookmarks</H1>
<DL><p>
    <DT><A HREF="https://root.example/">根书签</A>
    <DT><H3>工作</H3>
    <DL><p>
        <DT><A HREF="https://work.example/">工作书签</A>
        <DT><H3>子目录</H3>
        <DL><p>
            <DT><A HREF="https://sub.example/">子书签</A>
        </DL><p>
        <DT><H3>İstanbul ẞ</H3>
        <DL><p>
            <DT><A HREF="https://unicode.example/İ">Unicode 书签</A>
        </DL><p>
    </DL><p>
</DL><p>"#;
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/test-tmp").join(format!("trawl-html-{}", now_ts()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("bookmarks.html");
        std::fs::write(&f, html).unwrap();
        let out = parse_bookmarks_html(f.to_str().unwrap()).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(out.len(), 4, "含 Unicode 字符的书签不应丢失（M1 回归）");
        assert_eq!(out[0].folder, "", "根书签 folder 为空");
        assert_eq!(out[1].folder, "工作");
        assert_eq!(out[2].folder, "工作/子目录", "嵌套文件夹路径用 / 分隔");
        assert_eq!(out[3].folder, "工作/İstanbul ẞ", "变长小写映射字符的文件夹名应完整保留");
        assert_eq!(out[3].url, "https://unicode.example/İ", "Unicode URL 应完整保留");
    }

    #[test]
    fn update_version_compare() {
        assert!(version_is_newer("v0.7.14", "0.7.13"));
        assert!(version_is_newer("0.8", "0.7.99"));
        assert!(version_is_newer("1.0.0", "0.9.9"));
        assert!(!version_is_newer("v0.7.13", "0.7.13"));
        assert!(!version_is_newer("0.7.12", "0.7.13"));
        assert!(!version_is_newer("0.7.13-beta", "0.7.13"));
    }

    #[cfg(desktop)]
    #[test]
    fn download_path_dedup() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/test-tmp").join(format!("trawl-dl-test-{}", now_ts()));
        std::fs::create_dir_all(&dir).unwrap();
        let base = dir.join("setup.exe");
        // 不存在 → 原样返回
        assert_eq!(unique_download_path(&base), base);
        // 存在 → (1)，再存在 → (2)
        std::fs::write(&base, b"x").unwrap();
        let one = unique_download_path(&base);
        assert_eq!(one, dir.join("setup (1).exe"));
        std::fs::write(&one, b"x").unwrap();
        assert_eq!(unique_download_path(&base), dir.join("setup (2).exe"));
        // 无扩展名文件
        let noext = dir.join("file");
        std::fs::write(&noext, b"x").unwrap();
        assert_eq!(unique_download_path(&noext), dir.join("file (1)"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn empty_input_goes_home() {
        let s = Settings::default();
        assert_eq!(resolve_input("", &s), HOME_URL);
        assert_eq!(resolve_input("   ", &s), HOME_URL);
    }

    #[test]
    fn explicit_url_preserved() {
        let s = Settings::default();
        assert_eq!(resolve_input("https://a.com/x?y=1", &s), "https://a.com/x?y=1");
        assert_eq!(resolve_input("http://b.cn", &s), "http://b.cn");
    }

    #[test]
    fn host_like_gets_scheme() {
        let s = Settings::default();
        assert_eq!(resolve_input("example.com", &s), "https://example.com");
        assert_eq!(resolve_input("localhost:5173", &s), "https://localhost:5173");
        assert_eq!(resolve_input("192.168.1.1", &s), "https://192.168.1.1");
    }

    #[test]
    fn keyword_uses_default_engine() {
        let s = settings_with(vec![engine("Bing", "https://www.bing.com/search?q={query}")], "Bing");
        let out = resolve_input("你好 世界", &s);
        assert!(out.starts_with("https://www.bing.com/search?q="), "{}", out);
        assert!(out.contains("%E4%BD%A0%E5%A5%BD"), "中文应被编码: {}", out);
    }

    #[test]
    fn percent_placeholder_supported() {
        let s = settings_with(vec![engine("X", "https://x.com/s?q=%s")], "X");
        assert_eq!(resolve_input("abc", &s), "https://x.com/s?q=abc");
    }

    #[test]
    fn template_without_placeholder_appends() {
        let s = settings_with(vec![engine("X", "https://x.com/s?q=")], "X");
        assert_eq!(resolve_input("abc", &s), "https://x.com/s?q=abc");
    }

    /// 回归：引擎列表为空时曾经 expect panic（外部改坏 settings.json 就能触发进程崩溃）
    #[test]
    fn empty_engine_list_falls_back() {
        let s = settings_with(vec![], "");
        let out = resolve_input("hello", &s);
        assert!(out.starts_with("https://so.qq.com/isearch?query="), "{}", out);
    }

    #[test]
    fn empty_template_falls_back() {
        let s = settings_with(vec![engine("坏引擎", "")], "坏引擎");
        let out = resolve_input("hello", &s);
        assert!(out.starts_with("https://so.qq.com/isearch?query="), "{}", out);
    }

    /// 超长输入不应 panic / 不应截断出错
    #[test]
    fn very_long_input_ok() {
        let s = Settings::default();
        let q = "长".repeat(5000);
        let out = resolve_input(&q, &s);
        assert!(out.starts_with("https://so.qq.com/isearch?query="));
        assert!(out.len() > 5000);
    }

    /// javascript: 之类不应被当成关键字搜索（安全：不执行脚本）
    #[test]
    fn javascript_scheme_is_searched_not_executed() {
        let s = Settings::default();
        let out = resolve_input("javascript:alert(1)", &s);
        assert!(out.starts_with("https://so.qq.com/isearch?query="), "{}", out);
    }

    #[test]
    fn write_atomic_roundtrip() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/test-tmp").join(format!("trawl-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("t.json");
        if let Err(e) = write_atomic(&f, "{\"a\":1}") { debug_log(&format!("写盘失败: {}", e)); }
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "{\"a\":1}");
        if let Err(e) = write_atomic(&f, "{\"a\":2}") { debug_log(&format!("写盘失败: {}", e)); }
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "{\"a\":2}");
        assert!(!dir.join("t.tmp").exists(), "临时文件应被 rename 掉");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn backup_corrupt_renames_file() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/test-tmp").join(format!("trawl-bk-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("bad.json");
        std::fs::write(&f, "not json").unwrap();
        backup_corrupt(&f);
        assert!(!f.exists(), "坏文件应被移走");
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".corrupt-"))
            .collect();
        assert_eq!(leftovers.len(), 1, "应生成一个 .corrupt 备份");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod encoding_tests {
    use super::*;

    #[test]
    fn read_json_text_strips_utf8_bom() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/test-tmp").join(format!("trawl-bom-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("bom.json");
        let mut bytes = vec![0xEFu8, 0xBB, 0xBF];
        bytes.extend_from_slice(b"{\"a\":1}");
        std::fs::write(&f, &bytes).unwrap();
        let s = read_json_text(&f).unwrap();
        assert!(serde_json::from_str::<serde_json::Value>(&s).is_ok(), "BOM 文件应可解析: {:?}", s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn csv_cell_guards_formulas_and_escapes_quotes() {
        assert_eq!(csv_cell("=SUM(A1:A2)"), "'=SUM(A1:A2)");
        assert_eq!(csv_cell("@cmd"), "'@cmd");
        assert_eq!(csv_cell("+123"), "'+123");
        assert_eq!(csv_cell("-123"), "'-123");
        assert_eq!(csv_cell("a,b"), "\"a,b\"");
        assert_eq!(csv_cell("a\"b"), "\"a\"\"b\"");
    }

    #[test]
    fn html_escape_guards_bookmark_fields() {
        assert_eq!(html_escape("a&b<c>d\"e'f"), "a&amp;b&lt;c&gt;d&quot;e&#39;f");
    }

    #[test]
    fn read_json_text_supports_utf16le() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/test-tmp").join(format!("trawl-u16-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("u16.json");
        let text = "{\"书签\":1}";
        let mut bytes = vec![0xFFu8, 0xFE];
        for u in text.encode_utf16() {
            bytes.extend_from_slice(&u.to_le_bytes());
        }
        std::fs::write(&f, &bytes).unwrap();
        let s = read_json_text(&f).unwrap();
        let v: serde_json::Value = serde_json::from_str(&s).expect("UTF-16LE 文件应可解析");
        assert_eq!(v["书签"], 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
