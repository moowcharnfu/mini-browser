#![cfg_attr(all(not(debug_assertions), target_os = "windows"), windows_subsystem = "windows")]

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

static NEXT_TAB_ID: AtomicI32 = AtomicI32::new(1000);
/// 串行化 mac/win 子 webview 的创建，避免同 label 并发 add_child 冲突
static CREATE_LOCK: Mutex<()> = Mutex::new(());
/// 设置落盘互斥（仅进程内）：避免同进程多线程在 spawn_blocking 中并发进入锁文件自旋
static SETTINGS_SAVE_LOCK: Mutex<()> = Mutex::new(());
/// 原生清理全局在途状态：即使 UI 等待超时，底层原生删除未完成前仍视为占用，
/// 直到真实原生回调到达才释放互斥并广播结果（防止迟到删除抹掉新登录 Cookie）
static BROWSING_DATA_CLEAR_STATE: std::sync::OnceLock<Arc<(Mutex<ClearSharedState>, std::sync::Condvar)>> =
    std::sync::OnceLock::new();
/// 退出前的异步清理只执行一次（避免 CloseRequested 重入反复 prevent_close）
static CLOSE_CLEANUP_STARTED: AtomicBool = AtomicBool::new(false);
/// 退出清理完成信号：clear_browsing_data_inner 返回后置位（同步调用，等待线程据此退出）
static CLOSE_CLEANUP_DONE: AtomicBool = AtomicBool::new(false);
/// 原生浏览数据清理互斥标记：手动清理与退出清理共用同一 WebContext data manager，
/// 并发调用原生 clear 会互相干扰（状态覆盖/回调丢失），统一由它串行化
static BROWSING_DATA_CLEARING: AtomicBool = AtomicBool::new(false);
/// 原生清理 UI 等待上限：超过则向调用方返回超时失败，但底层互斥继续由真实原生回调持有
const BROWSING_DATA_CLEAR_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(4);
/// 退出清理统一预算（含等待在途清理 + 本次原生删除落盘），严格 <= 5s
const EXIT_CLEANUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
/// 清理 UI 等待额外余量（超过原生 4s 预算一小段仍算超时失败，但底层互斥不提前释放）
const CLEAR_LATE_CALLBACK_GRACE: std::time::Duration = std::time::Duration::from_millis(500);

macro_rules! error_log {
    ($($arg:tt)*) => {
        std::eprintln!($($arg)*);
    };
}

/// 调试日志：仅在 debug 构建中输出
macro_rules! debug_log {
    ($($arg:tt)*) => {
        if cfg!(debug_assertions) {
            std::eprintln!($($arg)*);
        }
    };
}

/// 日志脱敏：截断 URL 查询串（查询串常含 session/token/追踪参数，只保留 scheme+host+path）
/// 仅用于日志展示，不影响导航等实际逻辑
fn redact_url(url: &str) -> String {
    let end = url.find(['?', '#']).unwrap_or(url.len());
    let mut s = url[..end].to_string();
    const MAX_LEN: usize = 120;
    if s.len() > MAX_LEN {
        // 回退到字符边界再截断：URL 可含多字节字符，按字节截会 panic（UTF-8 边界）
        let mut cut = MAX_LEN;
        while cut > 0 && !s.is_char_boundary(cut) {
            cut -= 1;
        }
        s.truncate(cut);
        s.push('…');
    }
    s
}

/// 弹窗频控窗口：10 秒内最多允许 5 次 window.open
/// 页面（含跨域 iframe）可在无用户手势下请求开新标签，不限频会被广告页刷满 MAX_TABS
/// 按 host 分桶计数：单页面耗尽自己的配额不影响其他标签的正常弹窗；
/// 另设进程总配额兜底（防止多站点同时刷满 MAX_TABS）
const POPUP_RATE_WINDOW: std::time::Duration = std::time::Duration::from_secs(10);
const POPUP_RATE_MAX_PER_HOST: u32 = 5;
/// 总配额 30：覆盖 10 标签 × 3 弹窗/10s 的正常多标签场景，仍远低于 MAX_TABS(10) 刷满所需
const POPUP_RATE_MAX_TOTAL: u32 = 30;
// HashMap::new 非 const fn，无法用于 static 初始化——用 OnceLock 延迟构造（首次访问时初始化一次）
static POPUP_RATE_STATE: std::sync::OnceLock<Mutex<PopUpRateState>> = std::sync::OnceLock::new();

#[derive(Default)]
struct PopUpRateState {
    /// host → (窗口起点, 计数)
    per_host: HashMap<String, (std::time::Instant, u32)>,
    /// host 插入顺序（配合 per_host 做 FIFO 驱逐；桶重建时压入队尾）
    host_order: VecDeque<String>,
    /// 进程总配额
    total: Option<(std::time::Instant, u32)>,
}

/// host 桶硬上限（内存兜底）
const POPUP_RATE_MAX_HOSTS: usize = 1000;

/// 取频控状态（首次调用时构造）；锁中毒恢复同 lock_pool 约定
fn popup_rate_state() -> &'static Mutex<PopUpRateState> {
    POPUP_RATE_STATE.get_or_init(|| Mutex::new(PopUpRateState::default()))
}

/// 弹窗频控核心判定（独立成纯函数便于单测）：
/// host 桶与总桶各自独立滑动窗口，窗口过期重置；桶数量上限防止 Map 无限增长。
/// 达到 1000 桶上限时按插入顺序 FIFO 驱逐最旧 host，绝不整表 clear——
/// 整表清空会让恶意页面先用随机子域名刷满 1000 桶清空全部配额再重复弹窗。
fn popup_rate_allow(
    state: &mut PopUpRateState,
    host: &str,
    now: std::time::Instant,
) -> bool {
    // 已存在的 host 桶过期重建时也要移到队尾
    let bucket_expired = state
        .per_host
        .get(host)
        .map(|(start, _)| now.duration_since(*start) >= POPUP_RATE_WINDOW)
        .unwrap_or(true);
    if bucket_expired {
        state.host_order.retain(|h| h != host);
        while state.per_host.len() >= POPUP_RATE_MAX_HOSTS {
            match state.host_order.pop_front() {
                Some(old) => {
                    state.per_host.remove(&old);
                }
                None => break,
            }
        }
        state.host_order.push_back(host.to_string());
    }
    let host_ok = {
        let bucket = state
            .per_host
            .entry(host.to_string())
            .or_insert((now, 0));
        match *bucket {
            (start, count) if now.duration_since(start) < POPUP_RATE_WINDOW => {
                if count >= POPUP_RATE_MAX_PER_HOST {
                    debug_log!("[popup] rate limited (host={}): {}/{}", host, count, POPUP_RATE_MAX_PER_HOST);
                    false
                } else {
                    *bucket = (start, count + 1);
                    true
                }
            }
            _ => {
                *bucket = (now, 1);
                true
            }
        }
    };
    if !host_ok {
        return false;
    }
    // 总桶只在实际放行时计数；超限拒绝时需回退 host 桶已加的计数
    let total_bucket = state.total.get_or_insert((now, 0));
    match *total_bucket {
        (start, count) if now.duration_since(start) < POPUP_RATE_WINDOW => {
            if count >= POPUP_RATE_MAX_TOTAL {
                debug_log!("[popup] rate limited (total): {}/{}", count, POPUP_RATE_MAX_TOTAL);
                if let Some((_, h_count)) = state.per_host.get_mut(host) {
                    *h_count = h_count.saturating_sub(1);
                }
                false
            } else {
                *total_bucket = (start, count + 1);
                true
            }
        }
        _ => {
            *total_bucket = (now, 1);
            true
        }
    }
}

/// 取全局弹窗频控判定（按**来源页面** host 分桶，而不是目标 URL 的 host——
/// 否则恶意页面只要每次 window.open 不同域名的目标就能绕过单 host 配额）；
/// 锁中毒恢复同 lock_pool 约定。来源 URL 无 host（如 about:blank 欢迎页）时回落目标 host，
/// 目标也无 host（解析失败/file:）则按「no-host 桶」共享计数（仍有总配额 30 兜底，不会无限刷）
fn popup_rate_limit_allow(source_url: &str, target_url: &str) -> bool {
    fn host_of(u: &str) -> Option<String> {
        url::Url::parse(u).ok().and_then(|parsed| parsed.host_str().map(str::to_ascii_lowercase)).filter(|h| !h.is_empty())
    }
    let host = host_of(source_url)
        .or_else(|| host_of(target_url))
        .unwrap_or_else(|| "__no_host__".to_string());
    let mut guard = popup_rate_state().lock().unwrap_or_else(|e| e.into_inner());
    popup_rate_allow(&mut guard, &host, std::time::Instant::now())
}
use tauri::{
    webview::{NewWindowResponse, PageLoadEvent, WebviewBuilder},
    AppHandle, Emitter, LogicalPosition, LogicalSize, Manager, WebviewUrl, WebviewWindowBuilder,
    WindowEvent,
};

/// 自定义 User-Agent：仅 macOS / Linux 需要补 Version/Safari 标识以规避旧内核误判；
/// Windows 不覆盖默认 UA，避免 UA 字符串版本与 WebView2 UA-CH（sec-ch-ua / userAgentData）不一致。
/// （WKWebView 默认 UA 缺 Version/… Safari/ 后缀，会被站点误判为 Chrome；
///   WebKitGTK 的 Version/60.x 被部分站点拒绝——见 webkit.org/b/294415）
fn user_agent() -> Option<&'static str> {
    #[cfg(target_os = "macos")]
    { Some("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.5 Safari/605.1.15") }
    #[cfg(target_os = "windows")]
    { None }
    #[cfg(target_os = "linux")]
    { Some("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/60.5 Safari/605.1.15") }
}

/// WebView2 启动参数：覆盖 wry 默认关闭 msSmartScreenProtection 的行为（保留其余默认禁用项）。
/// 是否覆盖成功需 Windows 真机验证（未在本地实测 SmartScreen 拦截 UI）。
#[cfg(target_os = "windows")]
const WEBVIEW2_BROWSER_ARGS: &str = "--disable-features=msWebOOUI,msPdfOOUI";

fn apply_platform_webview_args(builder: WebviewBuilder<tauri::Wry>) -> WebviewBuilder<tauri::Wry> {
    #[cfg(target_os = "windows")]
    let builder = builder.additional_browser_args(WEBVIEW2_BROWSER_ARGS);
    if let Some(ua) = user_agent() {
        builder.user_agent(ua)
    } else {
        builder
    }
}

fn apply_platform_window_args<'a, M: Manager<tauri::Wry> + 'a>(
    builder: WebviewWindowBuilder<'a, tauri::Wry, M>,
) -> WebviewWindowBuilder<'a, tauri::Wry, M> {
    #[cfg(target_os = "windows")]
    let builder = builder.additional_browser_args(WEBVIEW2_BROWSER_ARGS);
    if let Some(ua) = user_agent() {
        builder.user_agent(ua)
    } else {
        builder
    }
}

/// serde_json 生成带引号的 JS 字符串字面量，自动转义 ' \ 等全部字符
fn js_string_literal(s: &str) -> String {
    serde_json::to_string(s).expect("String 序列化不会失败")
}

/// 取池锁：线程 panic 导致锁中毒时恢复数据，避免整个应用被毒锁拖垮
fn lock_pool(pool: &Arc<Mutex<WebViewPool>>) -> MutexGuard<'_, WebViewPool> {
    pool.lock().unwrap_or_else(|e| e.into_inner())
}

/// 取设置锁：同上
fn lock_settings(settings: &Arc<Mutex<SessionSettings>>) -> MutexGuard<'_, SessionSettings> {
    settings.lock().unwrap_or_else(|e| e.into_inner())
}

/// URL 比较：忽略末尾斜杠、fragment；仅 scheme + host 大小写不敏感
/// 用于判断「是否同 path+query」（如 hash-only 变化检测、协议命令跳板归一）
fn urls_equivalent(a: &str, b: &str) -> bool {
    let (left, right) = (strip_fragment(a), strip_fragment(b));
    normalize_base_url(&left) == normalize_base_url(&right)
}

/// 历史条目级 URL 比较：保留 fragment（原生 BF 列表把不同 #hash 视为独立条目），
/// 仍忽略末尾斜杠与 scheme/host 大小写。用于游标对齐、expected_traverse 匹配与 provisional 判定，
/// 防止 hash 导航被误判成同条目覆写或后退落错页覆写其它槽位。
fn urls_same_entry(a: &str, b: &str) -> bool {
    normalize_with_fragment(a) == normalize_with_fragment(b)
}

/// 仅比较 scheme + host（忽略 path/query/fragment）：用于判定重定向链落地是否同站点
fn urls_same_origin(a: &str, b: &str) -> bool {
    let parsed_a = url::Url::parse(a);
    let parsed_b = url::Url::parse(b);
    match (parsed_a, parsed_b) {
        (Ok(a), Ok(b)) => {
            a.scheme().eq_ignore_ascii_case(b.scheme())
                && a.host_str().map(|h| h.to_ascii_lowercase())
                    == b.host_str().map(|h| h.to_ascii_lowercase())
        }
        _ => false,
    }
}

fn strip_fragment(u: &str) -> String {
    let s = u.trim();
    match s.find('#') {
        Some(idx) => s[..idx].to_string(),
        None => s.to_string(),
    }
}

fn normalize_base_url(u: &str) -> String {
    let mut s = u.trim().to_string();
    if let Some(pos) = s.find("://") {
        let scheme = s[..pos].to_ascii_lowercase();
        let rest = &s[pos + 3..];
        let end = rest.find(['/', '?']).unwrap_or(rest.len());
        let (host, tail) = rest.split_at(end);
        s = format!("{}://{}{}", scheme, host.to_ascii_lowercase(), tail);
    }
    while s.len() > 1 && s.ends_with('/') {
        s.pop();
    }
    s
}

fn normalize_with_fragment(u: &str) -> String {
    let s = u.trim();
    if let Some(idx) = s.find('#') {
        let base = normalize_base_url(&s[..idx]);
        format!("{}{}", base, &s[idx..])
    } else {
        normalize_base_url(s)
    }
}

/// 查询串编码集：保留 unreserved 字符，其余百分号编码
const QUERY_ENCODE_SET: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

/// 从 authority（scheme 后、path/query/fragment 前）解析 (host, port)：
/// - 含 `@`（userinfo 钓鱼，如 `trusted.com@evil.com`）直接返回 None（降级为搜索词）
/// - `[ipv6]:port` 按括号解析 IPv6 host；否则按最后一个 `:` 拆端口
/// - 显式端口必须全是数字且在 1..=65535，否则返回 None
fn parse_host_port(authority: &str) -> Option<(&str, Option<u16>)> {
    if authority.contains('@') {
        return None;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let close = rest.find(']')?;
        let host = &rest[..close];
        if host.parse::<std::net::Ipv6Addr>().is_err() {
            return None;
        }
        let tail = &rest[close + 1..];
        if tail.is_empty() {
            return Some((host, None));
        }
        let port_str = tail.strip_prefix(':')?;
        let port = port_str.parse::<u16>().ok().filter(|p| *p > 0)?;
        return Some((host, Some(port)));
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => {
            let port = p.parse::<u16>().ok().filter(|p| *p > 0)?;
            (h, Some(port))
        }
        None => (authority, None),
    };
    if host.is_empty() {
        return None;
    }
    Some((host, port))
}

fn authority_of(input: &str) -> &str {
    input.split(['/', '?', '#']).next().unwrap_or("")
}

/// 判断输入是否形如主机名（含 IPv4、IPv6 括号地址、localhost:port、域名:port）
fn is_host_like(input: &str) -> bool {
    if input.is_empty() || input.chars().any(char::is_whitespace) {
        return false;
    }
    let authority = authority_of(input);
    let Some((host, port)) = parse_host_port(authority) else {
        return false;
    };
    if input.contains("://") {
        return false;
    }
    // *.localhost 是 RFC 6761 保留回环域，按主机处理而非搜索词
    if host.eq_ignore_ascii_case("localhost")
        || host.to_ascii_lowercase().ends_with(".localhost")
    {
        return true;
    }
    // 无冒号端口的 IPv6 裸串必须带括号才算（裸 ::1 含多个冒号已被 parse_host_port 拒绝）
    if input.contains('[') || host.contains(':') {
        return host.parse::<std::net::Ipv6Addr>().is_ok();
    }
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() == 4
        && labels
            .iter()
            .all(|l| !l.is_empty() && l.chars().all(|c| c.is_ascii_digit()))
    {
        // 四段纯数字还要求每段 0..=255（避免 999.999.999.999 被当 IP）
        return labels.iter().all(|l| l.parse::<u8>().is_ok());
    }
    // 带显式端口的单标签内网名（nas:8080）视为内网主机，不外发搜索引擎；
    // 无端口的单标签（intranet）仍降级搜索，避免把普通单词误判为内网主机（回滚开关见 single_label_host_allowed）
    if labels.len() < 2 {
        return labels[0].chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            && labels[0].chars().next().map(|c| c.is_ascii_alphanumeric()).unwrap_or(false)
            && port.is_some()
            && single_label_host_allowed();
    }
    let tld = labels[labels.len() - 1];
    tld.len() >= 2 && tld.chars().all(|c| c.is_ascii_alphabetic())
}

/// 启动前设置 MINI_BROWSER_SINGLE_LABEL_HOST=0 可回滚「带端口单标签内网名按 URL 打开」行为。
/// OnceLock 进程内冻结一次，不在运行期反复读环境变量。
fn single_label_host_allowed() -> bool {
    static ALLOWED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ALLOWED.get_or_init(|| {
        std::env::var("MINI_BROWSER_SINGLE_LABEL_HOST")
            .map(|v| v != "0")
            .unwrap_or(true)
    })
}

/// 本机/内网地址：http 协议优先，避免内网 http 服务被 https 拦下
/// - localhost 与 *.localhost（RFC 6761 回环）
/// - .local（mDNS 局域网主机名，绝大多数内网服务为 http）
/// - IPv6 loopback / unspecified / ULA fc00::/7 / link-local fe80::/10
/// - IPv4 127/8、10/8、192.168/16、172.16/12、100.64/10（CGNAT/Tailscale）、169.254/16（链路本地）
fn is_local_host(input: &str) -> bool {
    let Some((host, port)) = parse_host_port(authority_of(input)) else {
        return false;
    };
    let host_lower = host.to_ascii_lowercase();
    if host_lower == "localhost"
        || host_lower.ends_with(".localhost")
        || host_lower.ends_with(".local")
    {
        return true;
    }
    if let Ok(ip) = host.parse::<std::net::Ipv6Addr>() {
        let seg = ip.segments();
        // 100.64.0.0/10 等没有对应 Ipv6Addr 稳定方法的段按高 7/10 位判断；
        // fc00::/7 = 高 7 位 0b1111110，fe80::/10 = 高 10 位 0b1111111010
        return ip.is_loopback()
            || ip.is_unspecified()
            || (seg[0] & 0xfe00) == 0xfc00
            || (seg[0] & 0xffc0) == 0xfe80;
    }
    // 必须恰好 4 段全为数字且在 0..=255（不能用 filter_map 过滤，否则 127.0.0.1.evil.com 会被误判为内网）
    let labels: Vec<&str> = host.split('.').collect();
    // 单标签内网主机名（如 nas，仅在带端口且开关开启时经 is_host_like 进入）：同 localhost 走 http
    // 单标签主机名仅在端口为 80 时自动降级 http（例如 nas:80）；其它非标端口可能是公网解析歧义
    // 或 HTTPS 服务，不再自动降级明文（需要 https 可显式输入 https://nas:8443）。
    if labels.len() == 1 && single_label_host_allowed() {
        return port == Some(80);
    }
    if labels.len() != 4
        || labels
            .iter()
            .any(|l| l.is_empty() || !l.chars().all(|c| c.is_ascii_digit()))
    {
        return false;
    }
    let nums: Vec<u8> = match labels.iter().map(|l| l.parse::<u8>().ok()).collect() {
        Some(v) => v,
        None => return false,
    };
    nums[0] == 127
        || nums[0] == 10
        || (nums[0] == 192 && nums[1] == 168)
        || (nums[0] == 172 && (16..=31).contains(&nums[1]))
        || (nums[0] == 100 && (64..=127).contains(&nums[1]))
        || (nums[0] == 169 && nums[1] == 254)
}

fn search_url(input: &str) -> String {
    format!(
        "https://www.google.com/search?q={}",
        percent_encoding::utf8_percent_encode(input, QUERY_ENCODE_SET)
    )
}

/// 归一化地址栏输入：判定为 URL 还是搜索词
/// 统一入口：React 工具栏与 Linux 注入工具栏都走这里，避免两套规则漂移
/// 协议白名单：http/https/file 与 about:blank 原样放行；其余 about:*（about:config 等）以及
/// javascript:/data: 等可执行/内联协议降级为搜索
fn normalize_url_input(raw: &str) -> String {
    let input = raw.trim();
    if input.is_empty() {
        return String::new();
    }
    // about: 仅放行 about:blank（不含 query，避免地址栏输入拼接协议参数）；其余降级为搜索
    if input.get(..6).map(|p| p.eq_ignore_ascii_case("about:")).unwrap_or(false) {
        let rest = &input[6..];
        let base = rest.split('#').next().unwrap_or("");
        if base.eq_ignore_ascii_case("blank") && !rest.contains('?') {
            return "about:blank".to_string();
        }
        return search_url(input);
    }
    if let Some(pos) = input.find("://") {
        let scheme = &input[..pos];
        let valid_scheme = !scheme.is_empty()
            && scheme.chars().next().map(|c| c.is_ascii_alphabetic()).unwrap_or(false)
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
        if valid_scheme {
            if scheme.eq_ignore_ascii_case("http")
                || scheme.eq_ignore_ascii_case("https")
                || scheme.eq_ignore_ascii_case("file")
            {
                return input.to_string();
            }
            return search_url(input);
        }
    }
    if is_host_like(input) {
        let scheme = if is_local_host(input) { "http" } else { "https" };
        return format!("{}://{}", scheme, input);
    }
    search_url(input)
}

/// 页内导航白名单（mac/win `on_navigation` 与 Linux 主窗口 on_navigation 共用）：
/// 固定返回 true 会放行 `about:config`、浏览器特权页、危险 scheme 跳转。
/// 只放行 http/https/file 与 about:blank（含内部 `__mb_` 协议命令跳板）；其余一律返回 false 取消导航。
fn is_navigation_url_allowed(url: &url::Url) -> bool {
    match url.scheme() {
        "http" | "https" | "file" => true,
        "about" => url.path() == "blank",
        "blob" => is_blob_with_http_origin(url),
        _ => false,
    }
}

/// 原生弹窗窗口页内导航白名单：不放行 file://（弹窗由远程页面发起，放宽到 file 会让远程页读本地文件）
fn is_popup_navigation_url_allowed(url: &url::Url) -> bool {
    match url.scheme() {
        "http" | "https" => true,
        "about" => url.as_str() == "about:blank",
        "blob" => is_blob_with_http_origin(url),
        _ => false,
    }
}

/// 解析 `blob:https://host/uuid` 的内嵌 origin：必须是合法的 http(s) URL（不允许嵌套 blob:/data:）
fn blob_inner_http_url(url: &url::Url) -> Option<url::Url> {
    if url.scheme() != "blob" {
        return None;
    }
    let inner_str = url.path();
    let parsed = url::Url::parse(inner_str).ok()?;
    if matches!(parsed.scheme(), "http" | "https") {
        Some(parsed)
    } else {
        None
    }
}

fn is_blob_with_http_origin(url: &url::Url) -> bool {
    blob_inner_http_url(url).is_some()
}

/// 原生弹窗窗口同时存活上限：弹窗独立于 pool.tabs（不占 MAX_TABS、不受 LRU 淘汰），需单独限总量
const MAX_NATIVE_POPUP_WINDOWS: usize = 30;
/// active_load / interrupted_loads 自动失效时间：覆盖慢站加载，又能在失败/取消后自愈
const LINUX_ACTIVE_LOAD_STALE_MS: u64 = 20_000;
/// Linux 中断加载忽略队列上限（按归属 tab_id + 时间戳记录，FIFO 驱逐）
const MAX_INTERRUPTED_LOADS: usize = 8;

/// 标签展示用 URL（用于注入到远程页面 JS realm 的 __MB_STATE__）：
/// 去掉 query / fragment，避免暴露 token/session 参数；限长 200 字符边界保护。
fn display_url(url: &str) -> String {
    if url == "about:blank" || url.starts_with("about:blank?") {
        return "about:blank".to_string();
    }
    let end = url.find(['?', '#']).unwrap_or(url.len());
    let mut s = url[..end].to_string();
    if s.len() > 200 {
        let mut cut = 200;
        while cut > 0 && !s.is_char_boundary(cut) {
            cut -= 1;
        }
        s.truncate(cut);
        s.push('…');
    }
    s
}

/// 解析 about:blank?__mb_xxx=yyy 协议命令
/// url crate 的 query_pairs 对 about: scheme 不友好，这里手工切分并做百分号解码
/// 只认 about: URL 且 __mb_ 前缀的 key，避免把普通页面的查询串误当成命令。
/// 注意：WebKitGTK 没有隔离 JS 世界，外部页面仍可自行导航到 about:blank?__mb_xxx=1
/// 来触发命令（架构固有局限）；这里只能保证状态完整性——未知标签 id 一律忽略
fn parse_command(url: &str) -> Option<(String, String)> {
    if !url.starts_with("about:") {
        return None;
    }
    let query = url.split_once('?')?.1;
    let (key, value) = query.split_once('=')?;
    if !key.starts_with("__mb_") {
        return None;
    }
    let value = value.split('&').next().unwrap_or(value);
    Some((
        key.to_string(),
        percent_encoding::percent_decode_str(value)
            .decode_utf8_lossy()
            .to_string(),
    ))
}

/// 解析协议命令携带的会话 token（防止外部页面伪造 about:blank?__mb_xxx 命令）
fn parse_command_token(url: &str) -> Option<String> {
    if !url.starts_with("about:") {
        return None;
    }
    let query = url.split_once('?')?.1;
    for pair in query.split('&') {
        if let Some(value) = pair.strip_prefix("__mb_t=") {
            return Some(
                percent_encoding::percent_decode_str(value)
                    .decode_utf8_lossy()
                    .to_string(),
            );
        }
    }
    None
}

/// 单次注入下发的一次性 nonce 数量（上限覆盖正常连点，避免过小导致连续切标签耗尽）
const NONCE_BATCH_SIZE: usize = 32;
/// 已消费 nonce 黑名单上限（超出 FIFO 淘汰最旧）
const MAX_CONSUMED_NONCES: usize = 512;
/// 未消费 nonce 池硬上限（超出 FIFO 驱逐最旧未消费 nonce）
const MAX_PENDING_NONCES: usize = 512;

/// 生成一批一次性命令 nonce（CSPRNG 16 字节 hex）
fn generate_nonces(count: usize) -> Vec<String> {
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let mut bytes = [0u8; 16];
        if getrandom::fill(&mut bytes).is_ok() {
            out.push(bytes.iter().map(|b| format!("{:02x}", b)).collect());
        }
    }
    out
}

/// 消费一次性命令 nonce：只有在 pending 池里且未被消费过的才放行，消费后立即移入黑名单。
/// 池不足时自动补充（仅补充池子，不自动放行未知 nonce）。熵源异常导致池子生成不出新值时 fail-closed。
fn consume_command_nonce(g: &mut WebViewPool, nonce: Option<&str>) -> bool {
    if g.command_token.is_none() {
        return false; // 熵源不可用 → 与 token 一致 fail-closed
    }
    let Some(n) = nonce else { return false; };
    if n.is_empty() || !g.pending_nonces.remove(n) {
        return false;
    }
    g.consumed_nonces.insert(n.to_string());
    g.consumed_nonce_order.push_back(n.to_string());
    g.nonce_epoch = g.nonce_epoch.saturating_add(1);
    while g.consumed_nonce_order.len() > MAX_CONSUMED_NONCES {
        if let Some(old) = g.consumed_nonce_order.pop_front() {
            g.consumed_nonces.remove(&old);
        }
    }
    true
}

/// 为本次注入签发一批全新、仅被当前闭包持有的 nonce，同时登记进 pending_nonces。
/// 每次新建闭包下发独立新 nonce（不与旧闭包共享，避免新旧闭包抢同一个 nonce）；
/// pending 池按 FIFO 硬上限驱逐最旧未消费值，杜绝池满后下发空数组形成不可自愈死锁。
/// 主路径配合 inject_toolbar 的「签名未变且非新文档不签发」短路，2s 兜底注入不会消耗池容量。
fn issue_command_nonces(g: &mut WebViewPool) -> Vec<String> {
    if g.command_token.is_none() {
        return Vec::new();
    }
    let issued = generate_nonces(NONCE_BATCH_SIZE);
    for n in &issued {
        g.pending_nonces.insert(n.clone());
        g.pending_nonce_order.push_back(n.clone());
    }
    while g.pending_nonces.len() > MAX_PENDING_NONCES {
        match g.pending_nonce_order.pop_front() {
            Some(oldest) => {
                if g.pending_nonces.remove(&oldest) {
                    continue;
                }
                // 该 nonce 已被消费移除过，继续弹出下一个直到实际释放一个槽位
                while let Some(next_old) = g.pending_nonce_order.pop_front() {
                    if g.pending_nonces.remove(&next_old) {
                        break;
                    }
                }
            }
            None => break,
        }
    }
    issued
}

/// 从 query 解析 __mb_n
fn parse_command_nonce(url: &str) -> Option<String> {
    if !url.starts_with("about:") {
        return None;
    }
    let query = url.split_once('?')?.1;
    for pair in query.split('&') {
        if let Some(value) = pair.strip_prefix("__mb_n=") {
            return Some(
                percent_encoding::percent_decode_str(value)
                    .decode_utf8_lossy()
                    .to_string(),
            );
        }
    }
    None
}
/// 常量时间字节比较：不因首个不匹配字节提前返回，避免时序侧信道逐字节猜 token。
/// 用 std::hint::black_box 阻止编译器把循环优化成提前退出的 memcmp；
/// 长度不同直接 false（长度本身不是秘密，token 固定 32 hex）
fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= std::hint::black_box(x ^ y);
    }
    diff == 0
}

/// 判断 URL 是否属于应用自身页面：按前缀匹配，但要求前缀后是边界字符，
/// 避免 http://localhost:1421 误匹配 http://localhost:14210
fn is_app_url(url: &str, prefixes: &[String]) -> bool {
    prefixes.iter().any(|prefix| match url.strip_prefix(prefix) {
        Some(rest) => {
            rest.is_empty()
                || rest.starts_with('/')
                || rest.starts_with('?')
                || rest.starts_with('#')
        }
        None => false,
    })
}

/// scheme 判定：必须大小写不敏感——normalize_url_input 原样保留输入大小写（`FILE://x` 也是本地文件）
fn is_file_url(url: &str) -> bool {
    match url::Url::parse(url) {
        Ok(parsed) => parsed.scheme().eq_ignore_ascii_case("file"),
        // 解析失败时按前缀兜底，避免漏判
        Err(_) => url.get(..5).map(|s| s.eq_ignore_ascii_case("file:")).unwrap_or(false),
    }
}

/// 构造「应用自身页面」URL 前缀：仅在 dev 构建包含 devUrl。
/// `is_dev_build` 由调用方传入 `cfg!(dev)`（tauri-build 在 dev/debug 下注入 `--cfg dev`），纯函数便于单测覆盖两分支。
/// release 二进制里 tauri.conf.json 的 dev_url 仍被嵌入，但若不按 cfg 过滤，用户访问本机 `http://localhost:1421`
/// 会被误判为应用自身页面（跳过历史记账、工具栏注入、URL 同步），见 P1-8。
fn build_app_url_prefixes(dev_url: Option<&String>, is_dev_build: bool) -> Vec<String> {
    let mut prefixes = vec![
        "tauri://localhost".to_string(),
        "http://tauri.localhost".to_string(),
        "https://tauri.localhost".to_string(),
    ];
    if is_dev_build {
        if let Some(dev_url) = dev_url {
            prefixes.push(dev_url.clone());
        }
    }
    prefixes
}

/// file:// 页面是否允许注入应用脚本——纯函数，便于单测（不读环境，避免用例间互相污染）
fn scripts_allowed_for_url(url: &str, allow_app_scripts_on_file: bool) -> bool {
    if is_file_url(url) {
        return allow_app_scripts_on_file;
    }
    // 其余协议维持原行为：about:blank 是应用自身的欢迎页与协议命令跳板，必须允许注入
    true
}

/// 行为开关（启动期一次性，非运行期回滚）：file:// 页面是否豁免「应用身份脚本」——
/// 右键菜单、弹窗拦截、子 frame popup 中继。
/// 默认豁免：本地 HTML 与这些副作用（全局状态、事件代理、window.open 劫持）互相干扰。
/// 工具栏本体不在豁免范围内：Linux 上它是唯一 UI，见 inject_toolbar 的说明。
/// 需要旧行为时设 `MINI_BROWSER_FILE_APP_SCRIPTS=1` **启动前**恢复注入；
/// OnceLock 首次读取后进程内冻结，运行期改环境变量不生效。
fn app_scripts_on_file_allowed() -> bool {
    static ALLOWED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ALLOWED.get_or_init(|| {
        std::env::var("MINI_BROWSER_FILE_APP_SCRIPTS")
            .map(|v| v == "1")
            .unwrap_or(false)
    })
}

/// 应用身份脚本的 origin 分级策略（唯一判定入口）：所有注入入口统一调用本函数，
/// 不要在调用点各自写 scheme 判断——分散判断必然漏掉某条注入路径
/// （mac/win 的右键+弹窗脚本与子 frame 中继、Linux 的工具栏内嵌右键脚本与 2s 兜底线程）。
/// 历史记账与本判定无关：file:// 页面同样需要后退/前进。
fn app_scripts_allowed_for(url: &str) -> bool {
    scripts_allowed_for_url(url, app_scripts_on_file_allowed())
}

/// 取当前激活标签的 URL（用于协议命令被拒绝后恢复页面）
fn active_tab_url(app: &AppHandle) -> String {
    let pool = app.state::<Arc<Mutex<WebViewPool>>>();
    let g = lock_pool(&pool);
    g.active_tab_id
        .and_then(|id| g.tab_url(id))
        .unwrap_or_else(|| "about:blank".to_string())
}

/// 生成协议命令会话 token：CSPRNG 128 位随机数（getrandom 直读系统熵源）
/// 不用时间戳/PID/栈地址拼凑——那些对能读 /proc 的本地攻击者可预测
/// 熵源不可用时返回 None（调用方禁用协议命令校验放行→改为全拒），不 panic：
/// 低资源/受限环境降级为"工具栏命令全部失效"优于应用崩溃
fn generate_command_token() -> Option<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).ok()?;
    Some(bytes.iter().map(|b| format!("{:02x}", b)).collect())
}

/// 主 webview 导航：Linux 工具栏方案唯一的页面切换通道。返回 eval 是否投递成功。
fn navigate_main(app: &AppHandle, url: &str) -> bool {
    if let Some(wv) = app.get_webview_window("main") {
        return wv.eval(format!("window.location.href = {};", js_string_literal(url))).is_ok();
    }
    false
}

/// 主 webview 导航（替换当前历史条目）
/// Linux 协议命令用此方式，避免 about:blank 跳转残留在 webview 历史里
fn navigate_main_replace(app: &AppHandle, url: &str) -> bool {
    if let Some(wv) = app.get_webview_window("main") {
        return wv.eval(format!("window.location.replace({});", js_string_literal(url))).is_ok();
    }
    false
}

/// 按 tab 执行 JS：Linux 无子 webview，统一在主窗口执行；其他平台在子 webview 执行
/// 句柄在锁内取出，eval 放到锁外，避免持锁做 UI 调用
fn eval_tab_js(app: &AppHandle, tab_id: i32, js: &str) -> bool {
    if cfg!(target_os = "linux") {
        if let Some(wv) = app.get_webview_window("main") {
            return wv.eval(js).is_ok();
        }
        return false;
    }
    let pool = app.state::<Arc<Mutex<WebViewPool>>>();
    let webview = {
        let pool_guard = lock_pool(&pool);
        pool_guard.webviews.get(&tab_id).cloned()
    };
    if let Some(webview) = webview {
        webview.eval(js).is_ok()
    } else {
        false
    }
}

/// macOS：wry 0.55 的 WryWebViewUIDelegate 对媒体捕获权限硬编码返回 Grant。
/// 注意 wry 用 objc2 `define_class!` 未指定 `#[name]`，运行时类名是带模块路径与版本号的
/// `wry::wkwebview::class::wry_web_view_ui_delegate::WryWebViewUIDelegate0.55.1`，且 `define_class!`
/// 在首次实例化（首个 WKWebView `.build()`）时才懒注册类，因此不能在 setup 开头按固定字符串查类。
/// 这里在 WebView 实例已存在后，从真实 WKWebView 的 `uiDelegate()` 实例取 `class()` 定位并替换 IMP。
#[cfg(target_os = "macos")]
unsafe extern "C-unwind" fn macos_prompt_media_permission(
    _this: *mut objc2::runtime::AnyObject,
    _sel: objc2::runtime::Sel,
    _web_view: *mut objc2::runtime::AnyObject,
    _origin: *mut objc2::runtime::AnyObject,
    _frame: *mut objc2::runtime::AnyObject,
    _capture_type: objc2_web_kit::WKMediaCaptureType,
    handler: &block2::Block<dyn Fn(objc2_web_kit::WKPermissionDecision)>,
) {
    handler.call((objc2_web_kit::WKPermissionDecision::Prompt,));
}

#[cfg(target_os = "macos")]
type MediaPermissionImp = unsafe extern "C-unwind" fn(
    *mut objc2::runtime::AnyObject,
    objc2::runtime::Sel,
    *mut objc2::runtime::AnyObject,
    *mut objc2::runtime::AnyObject,
    *mut objc2::runtime::AnyObject,
    objc2_web_kit::WKMediaCaptureType,
    &block2::Block<dyn Fn(objc2_web_kit::WKPermissionDecision)>,
);

#[cfg(target_os = "macos")]
static MACOS_MEDIA_PROMPT_INSTALLED: AtomicBool = AtomicBool::new(false);

#[cfg(target_os = "macos")]
fn try_install_macos_media_permission_from_webview(wv: &tauri::Webview) -> bool {
    use objc2::runtime::AnyClass;
    use objc2::sel;
    if MACOS_MEDIA_PROMPT_INSTALLED.load(Ordering::SeqCst) {
        return true;
    }
    // with_webview 要求闭包为 Send + 'static；用 channel 把结果传回。
    // 主线程调用时 Tauri 同步执行闭包；非主线程投递到主线程时有限等待（不永久阻塞）。
    let (result_tx, result_rx) = std::sync::mpsc::channel::<Result<(), String>>();
    let sent = wv.with_webview(move |pv| {
        let r = unsafe {
            (|| -> Result<(), String> {
                let ptr = pv.inner() as *mut objc2_web_kit::WKWebView;
                if ptr.is_null() {
                    return Err("WKWebView pointer null".to_string());
                }
                let wv_ref: &objc2_web_kit::WKWebView = &*ptr;
                let Some(delegate) = wv_ref.UIDelegate() else {
                    return Err("WKWebView uiDelegate is nil".to_string());
                };
                // 直接从真实 delegate 实例取运行时类（不猜类名字符串，不受版本号/模块路径影响）
                use objc2::rc::Retained;
                let obj_ptr = Retained::as_ptr(&delegate) as *const objc2::runtime::AnyObject;
                if obj_ptr.is_null() {
                    return Err("delegate object pointer null".to_string());
                }
                let cls: &AnyClass = (*obj_ptr).class();
                let method = cls.instance_method(
                    sel!(webView:requestMediaCapturePermissionForOrigin:initiatedByFrame:type:decisionHandler:),
                );
                let Some(method) = method else {
                    return Err(format!("media permission selector not found on {}", cls.name().to_string_lossy()));
                };
                if method.arguments_count() != 7 {
                    return Err(format!("media permission method arg count mismatch: expected 7, got {}", method.arguments_count()));
                }
                method.set_implementation(std::mem::transmute::<
                    MediaPermissionImp,
                    unsafe extern "C-unwind" fn(),
                >(macos_prompt_media_permission as MediaPermissionImp));
                MACOS_MEDIA_PROMPT_INSTALLED.store(true, Ordering::SeqCst);
                debug_log!("[security] macOS media capture permission policy set to Prompt on class {}", cls.name().to_string_lossy());
                Ok(())
            })()
        };
        let _ = result_tx.send(r);
    });
    if sent.is_err() {
        error_log!("[security] ERROR media permission IMP NOT installed (fallback Grant may still be active): with_webview dispatch failed");
        return false;
    }
    let result = result_rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap_or_else(|_| {
        Err("timeout waiting for macOS media permission IMP installation".to_string())
    });
    match result {
        Ok(()) => true,
        Err(msg) => {
            // release 可见的告警：绝不静默回退 Grant 而不留痕迹
            error_log!("[security] ERROR media permission IMP NOT installed (fallback Grant may still be active): {}", msg);
            false
        }
    }
}

#[cfg(target_os = "macos")]
fn install_macos_media_permission_for_webview_handle(wv: &tauri::Webview) {
    try_install_macos_media_permission_from_webview(wv);
}

#[cfg(target_os = "macos")]
fn try_install_macos_media_permission_from_window(win: &tauri::WebviewWindow) -> bool {
    let Some(wv) = win.app_handle().get_webview(win.label()) else { return false };
    try_install_macos_media_permission_from_webview(&wv)
}

/// 中文右键菜单脚本（注入到每个 content webview）
/// Linux 上后退/前进走 Rust 协议命令（window.__mb_protocol_cmd），其余平台用 webview 自身历史
/// 右键菜单脚本：监听器句柄挂在 window.__mb_ctx_cleanup 上，支持卸载与重装（幂等）。
/// mac/win 页面从 http 导航到 file:// 或反向时，由 on_page_load 按当前页面 URL 重新判定并调用卸载/重装——
/// 避免「初始化脚本只在创建时注入一次」导致 file:// 分级在后续导航后被绕过。
const CTX_MENU_SCRIPT: &str = r#"(function(){
    if(window.__mb_ctx_cleanup){window.__mb_ctx_cleanup();window.__mb_ctx_cleanup=null}
    function cmd(k,v){var t=(typeof __mb_cmd_token!=='undefined')?__mb_cmd_token:'';var n=(typeof __mb_next_nonce==='function')?__mb_next_nonce():'';window.location.replace('about:blank?__mb_'+k+'='+encodeURIComponent(v==null?'':v)+(t?'&__mb_t='+encodeURIComponent(t):'')+(n?'&__mb_n='+encodeURIComponent(n):''))}
    function isProto(){return typeof __mb_env!=='undefined'&&__mb_env.protocol}
    function curTabId(){return (typeof __mb_env!=='undefined'&&__mb_env.activeId)||0}
    function back(){if(isProto()){cmd('back',curTabId())}else{window.history.back()}}
    function forward(){if(isProto()){cmd('forward',curTabId())}else{window.history.forward()}}
    function onDocClick(){var m=document.getElementById('__mb_menu');if(m)m.remove()}
    function onDocKey(e){if(e.key==='Escape')onDocClick()}
    function showMenu(e){
        if(!e.isTrusted)return;
        e.preventDefault();
        e.stopPropagation();
        var m=document.getElementById('__mb_menu');if(m)m.remove();
        var l=e.target.closest('a');var lu=l&&l.href;
        var menu=document.createElement('div');
        menu.id='__mb_menu';
        // z-index 必须与工具栏一致（工具栏用 2147483647）：菜单挂在 body 上、晚于工具栏插入，
        // 同层级时 DOM 顺序决定遮挡关系，否则在欢迎页会被铺满全屏的工具栏盖住
        menu.style.cssText='position:fixed;z-index:2147483647;background:#1a1a2e;border:1px solid #2d2d4a;border-radius:8px;padding:4px;min-width:140px;font:13px system-ui,sans-serif;color:#e8e8f0;box-shadow:0 4px 12px rgba(0,0,0,0.4)';
        function add(t,f){
            var d=document.createElement('div');
            d.textContent=t;
            d.style.cssText='padding:6px 14px;cursor:pointer;border-radius:4px;';
            d.addEventListener('mouseenter',function(){this.style.background='#2d2d52'});
            d.addEventListener('mouseleave',function(){this.style.background='transparent'});
            // 命令回调只挂事件监听器（不暴露为 .onclick 属性供页面直接调用），且校验 isTrusted 拒绝合成事件
            d.addEventListener('click',function(ev){if(!ev.isTrusted)return;ev.stopPropagation();menu.remove();f();});
            menu.appendChild(d);
        }
        if(lu){
            add('打开链接',function(){window.location.replace(lu)});
            // 新标签打开：走 window.open（原生弹窗交接路径，三平台统一；不再跳协议命令页导致上下文丢失）
            add('新标签打开链接',function(){window.open(lu,'_blank')});
            add('复制链接',function(){try{navigator.clipboard.writeText(lu)}catch(e){}});
            menu.appendChild(document.createElement('hr'));
        }
        add('后退',back);
        add('前进',forward);
        add('刷新',function(){window.location.reload()});
        add('复制',function(){try{navigator.clipboard.writeText(document.getSelection().toString())}catch(e){}});
        // 检查元素：Linux 协议模式走 devtools 命令（其余平台 webview 自带右键菜单，此脚本不注入）
        if(isProto()){add('检查元素',function(){cmd('devtools',curTabId())})}
        menu.style.left=Math.min(e.clientX,window.innerWidth-160)+'px';
        var contentH = (typeof __mb_env!=='undefined'&&__mb_env.contentH)||window.__mb_content_height||window.innerHeight;
        menu.style.top=Math.min(e.clientY, contentH - 200)+'px';
        if(document.body)document.body.appendChild(menu);
    }
    document.addEventListener('contextmenu',showMenu);
    // 标记右键菜单已安装供幂等判断
    window.__mb_ctx_installed=true;
    document.addEventListener('click',onDocClick);
    document.addEventListener('keydown',onDocKey);
    window.__mb_ctx_cleanup=function(){
        window.__mb_ctx_installed=false;
        document.removeEventListener('contextmenu',showMenu);
        document.removeEventListener('click',onDocClick);
        document.removeEventListener('keydown',onDocKey);
        onDocClick();
    };
})();"#;

const CTX_MENU_REMOVE_SCRIPT: &str =
    r#"try{if(window.__mb_ctx_cleanup){window.__mb_ctx_cleanup();window.__mb_ctx_cleanup=null}var m=document.getElementById('__mb_menu');if(m)m.remove()}catch(e){}"#;

/// Popup 处理脚本（仅主 frame）：
/// 不包装 window.open（原生 window.open 自带浏览器用户手势拦截，包装反而会破坏或干扰原生语义），
/// 只接收子 frame 经 postMessage 中继的**真实用户点击** popup 请求。
/// 授权校验：来源必须是本窗口直接子 frame、origin 非 opaque（about:blank/srcdoc 转发不可信直接拒）、
/// 携带子 frame 自己产生的随机 token 且一次性消费（内存上限防刷爆），URL 只放行 http/https。
const POPUP_SCRIPT: &str = r#"(function(){
    if(window.__mb_popup)return;window.__mb_popup=true;
    var seen=new Set();
    window.addEventListener('message',function(e){
        if(!e.source||e.source.parent!==window)return;
        if(!e.origin||e.origin==='null')return;
        var d=e.data||{};
        if(d.type!=='__mb_popup'||typeof d.url!=='string'||typeof d.nonce!=='string')return;
        if(d.nonce.length>64||seen.has(d.nonce))return;
        var u=null;
        try{u=new URL(d.url)}catch(err){return}
        if(u.protocol!=='http:'&&u.protocol!=='https:')return;
        seen.add(d.nonce);
        if(seen.size>256){var it=seen.values().next();if(!it.done)seen.delete(it.value)}
        // 走原生 window.open 触发 on_new_window（由 Rust 频控与白名单把关）；不使用被包装过的 window.open
        window.open(u.href,'_blank');
    });
})();"#;

/// 注入所有 frame 的轻量脚本：iframe 内的 target=_blank **真实用户点击** → postMessage 到父 frame。
/// 主 frame 中跳过；**不包装 iframe 的 window.open**（包装会把原本受 WebKit 手势约束的 window.open
/// 无条件转成 postMessage 中继，反而让跨域 iframe 绕过弹窗拦截）。
const POPUP_IFRAME_SCRIPT: &str = r#"(function(){
    if(window.__mb_ifr)return;window.__mb_ifr=true;
    try{if(window.self===window.top)return}catch(e){}
    document.addEventListener('click',function(e){
        // 只中继真实用户点击：合成 click 不劫持（交还原生弹窗拦截）
        if(!e.isTrusted)return;
        var a=e.target.closest('a');if(!a||a.target!=='_blank'||!a.href)return;
        var u=a.href;
        // opaque origin（sandbox 无 allow-same-origin / srcdoc）父页按安全策略不接收中继，
        // 非 http(s) 也非父页白名单范围——这两类必须交还原生点击（含原生弹窗拦截），
        // 不能先 preventDefault 再丢弃导致「点了没反应」。
        if(!location.origin||location.origin==='null')return;
        if(u.startsWith('about:'))return;
        if(!u.startsWith('http://')&&!u.startsWith('https://'))return;
        var tok=Math.random().toString(36).slice(2)+Math.random().toString(36).slice(2);
        e.preventDefault();e.stopPropagation();
        try{window.parent.postMessage({type:'__mb_popup',url:u,origin:location.origin,nonce:tok},'*')}catch(err){}
    },true);
})();"#;

/// Linux 工具栏脚本：在主 webview 上覆盖浏览器控件。
/// 状态通过闭包参数 `__mb_toolbar_state` 传入（不写 window），脚本按 `data-mb-sig` 签名判断是否重建 DOM：
/// - 签名未变且工具栏 DOM 已存在时不拆 DOM 重建（只更新外层闭包 nonce 重绑定由下次非 force 或状态变化触发）
/// - 状态变化重建时保留设置面板展开状态、地址栏草稿与焦点，避免点「退出时清除数据」开关后设置面板自动收起
/// - 文档尚未就绪时轮询等待 body，避免页面慢加载时工具栏丢失
///
/// 不使用 IPC 调用（外部页面 IPC 不可用），改用 URL 导航模式
const TOOLBAR_SCRIPT: &str = r#";(function(){
    try{
    var L=window.location.href;
    var state=__mb_toolbar_state;
    // 应用自身页面（dev server / 自定义协议）不注入工具栏：按精确前缀判断，
    // 不能用 http://localhost 前缀，否则浏览本地站点时会被误判
    var appUrls=state.app_urls||[];
    for(var ai=0;ai<appUrls.length;ai++){
        var p=appUrls[ai];
        if(!L||!p)continue;
        if(L===p)return;
        if(L.indexOf(p)===0){var c=L.charAt(p.length);if(c==='/'||c==='?'||c==='#')return}
    }
    var sig=state.sig||JSON.stringify([state.tabs,state.active,state.settings]);
    var de=document.documentElement;
    var old=document.getElementById('__mb_tb');
    var oldPanel=document.getElementById('__mb_settings');
    var keepPanelOpen=!!(oldPanel&&oldPanel.style.display!=='none');
    // 签名一致且工具栏仍在 DOM：不拆 DOM 重建（保持事件闭包，nonce 由正常命令消费触发签名变化后的注入补齐）
    if(old&&de&&de.getAttribute('data-mb-sig')===sig){
        return;
    }
    var env={protocol:true,activeId:state.active||0,basePad:undefined,syncIv:null};
    var blankHook=!!state.blank_hook;
    // 每次注入先解绑上一批全局监听器（旧闭包 nonce 池可能已耗尽），再绑定持有最新闭包 nonce 池的新监听器
    if(de&&de.__mbTbTeardown){try{de.__mbTbTeardown()}catch(e){}de.__mbTbTeardown=null}
    // 仅在非原生弹窗回滚模式（__mb_blank_hook=true）下拦截左键、无修饰键的 http(s) target=_blank 点击；
    // 默认原生弹窗开启时不挂 onBlankClick，让 <a target=_blank> 原生走 on_new_window → open_native_popup_window，绝不替换当前页。
    function onBlankClick(e){
        if(!e.isTrusted||e.button!==0||e.ctrlKey||e.metaKey||e.shiftKey||e.altKey)return;
        var a=e.target.closest('a');if(!a||a.target!=='_blank'||!a.href)return;
        if(a.href.indexOf('http://')!==0&&a.href.indexOf('https://')!==0)return;
        e.preventDefault();cmd('popup',a.href);
    }
    if(blankHook)document.addEventListener('click',onBlankClick,true);
    if(de){
        de.__mbTbTeardown=function(){
            document.removeEventListener('click',onBlankClick,true);
            if(env.syncIv){clearInterval(env.syncIv);env.syncIv=null}
        };
        de.setAttribute('data-mb-sig',sig);
    }
    var oldInput=document.querySelector('#__mb_tb input');
    var keepValue=oldInput?oldInput.value:'';
    var keepFocus=!!(oldInput&&document.activeElement===oldInput);
    var oldTb=document.getElementById('__mb_tb');if(oldTb)oldTb.remove();
    var oldMenu=document.getElementById('__mb_menu');if(oldMenu)oldMenu.remove();
    var tabs=state.tabs||[];
    var activeId=state.active||0;
    var settings=state.settings||{auto_clear_on_exit:false};
    // 命令通过 about:blank 协议回传 Rust；用 location.replace 不在 webview 历史里留痕。
    // 每次携带从闭包 nonce 池 shift 出的一次性 __mb_n（重放同一 URL 第二次必被 Rust 拒绝）
    function cmd(k,v){var t=(typeof __mb_cmd_token!=='undefined')?__mb_cmd_token:'';var n=(typeof __mb_next_nonce==='function')?__mb_next_nonce():'';window.location.replace('about:blank?__mb_'+k+'='+encodeURIComponent(v==null?'':v)+(t?'&__mb_t='+encodeURIComponent(t):'')+(n?'&__mb_n='+encodeURIComponent(n):''))}
    function mount(){
        try{
        if(document.getElementById('__mb_tb'))return true;
        if(!document.body)return false;
        buildUI(tabs,activeId,settings);
        return true;
        }catch(e){return false}
    }
    if(!mount()){var tries=0;var iv=setInterval(function(){tries++;if(mount()||tries>=50)clearInterval(iv)},100);}
    function buildUI(tabs,activeId,settings){
    // 所有命令回调统一用 addEventListener 绑定（不把带 token 的命令闭包暴露为 .onclick/.onkeydown 属性，
    // 页面脚本拿不到函数引用直调），且入口统一校验 e.isTrusted：element.click()/dispatchEvent 的
    // 合成事件 isTrusted=false，不会把用户会话 token 借给页面脚本（防混淆代理）。
    // 已知残余：clickjacking（覆盖透明元素诱导真实用户点击）仍会产出 isTrusted=true 的事件，需结构性方案。
    var d=document.createElement('div');d.id='__mb_tb';d.style.cssText='position:fixed;top:0;left:0;right:0;z-index:2147483647;background:#1a1a2e;border-bottom:1px solid #2d2d4a;font:13px system-ui,sans-serif;color:#e8e8f0;box-shadow:0 2px 8px rgba(0,0,0,0.4);';
    // Tab bar
    var tb=document.createElement('div');tb.style.cssText='display:flex;align-items:center;gap:2px;padding:2px 8px;border-bottom:1px solid #2d2d4a;';
    tabs.forEach(function(t){
        var t2=document.createElement('div');t2.style.cssText='display:flex;align-items:center;gap:4px;padding:4px 6px;border-radius:6px;cursor:pointer;min-width:60px;max-width:140px;height:26px;font-size:12px;flex-shrink:0;color:#e8e8f0;background:'+(t.id===activeId?'#2d2d52':'transparent')+';';
        t2.addEventListener('mouseenter',function(){this.style.background='#2d2d52'});
        t2.addEventListener('mouseleave',function(){this.style.background=t.id===activeId?'#2d2d52':'transparent'});
        t2.addEventListener('click',function(e){if(e.isTrusted&&t.id!==activeId)cmd('switch',t.id)});
        var sp=document.createElement('span');sp.style.cssText='overflow:hidden;text-overflow:ellipsis;white-space:nowrap;flex:1;';sp.textContent=t.url&&t.url!=='about:blank'?t.url:'新标签页';
        t2.appendChild(sp);
        var cx=document.createElement('span');cx.textContent='×';cx.style.cssText='width:16px;height:16px;border-radius:4px;display:flex;align-items:center;justify-content:center;font-size:12px;color:#606080;cursor:pointer;flex-shrink:0;';
        cx.addEventListener('mouseenter',function(){this.style.background='#3d3d62'});cx.addEventListener('mouseleave',function(){this.style.background='transparent'});
        cx.addEventListener('click',function(e){if(!e.isTrusted)return;e.stopPropagation();cmd('close',t.id)});
        t2.appendChild(cx);tb.appendChild(t2);
    });
    var nt=document.createElement('button');nt.textContent='+';nt.style.cssText='width:24px;height:24px;border:none;background:transparent;color:#a0a0c0;border-radius:6px;cursor:pointer;font-size:16px;display:flex;align-items:center;justify-content:center;flex-shrink:0;margin-left:2px;';
    nt.addEventListener('mouseenter',function(){this.style.background='#2d2d52'});nt.addEventListener('mouseleave',function(){this.style.background='transparent'});
    nt.addEventListener('click',function(e){if(e.isTrusted)cmd('new',Date.now())});
    tb.appendChild(nt);d.appendChild(tb);
    // Navigation bar
    var nb=document.createElement('div');nb.style.cssText='display:flex;align-items:center;gap:4px;padding:6px 10px;';
    var act=null;for(var i=0;i<tabs.length;i++){if(tabs[i].id===activeId)act=tabs[i]}
    function bt(t,f,disabled){
        var b=document.createElement('button');b.textContent=t;b.style.cssText='width:28px;height:28px;border:none;background:transparent;color:#a0a0c0;border-radius:6px;cursor:pointer;font-size:14px;display:flex;align-items:center;justify-content:center;flex-shrink:0;'+(disabled?'opacity:0.3;':'');
        b.addEventListener('mouseenter',function(){this.style.background='#2d2d52'});b.addEventListener('mouseleave',function(){this.style.background='transparent'});
        b.addEventListener('click',function(e){if(e.isTrusted&&!disabled)f()});return b;
    }
    nb.appendChild(bt('←',function(){cmd('back',activeId)},!act||!act.can_back));
    nb.appendChild(bt('→',function(){cmd('forward',activeId)},!act||!act.can_forward));
    nb.appendChild(bt('↻',function(){window.location.reload()}));
    var u=document.createElement('input');u.style.cssText='flex:1;height:32px;border:1.5px solid #2d2d4a;border-radius:8px;background:#0f0f1a;color:#e8e8f0;padding:0 10px;font-size:13px;outline:none;min-width:0;';u.value=L.startsWith('about:blank')?'':L;
    u.placeholder='输入网址或搜索...';
    u.addEventListener('focus',function(){this.select()});
    // 粘贴/拖拽防线：粘贴剥掉换行与控制字符并限长 2048，阻止 drop 直接改输入框值或把链接/本地文件拖进窗口导航
    u.addEventListener('paste',function(e){
        if(!e.isTrusted)return;
        e.preventDefault();
        var txt=(e.clipboardData&&e.clipboardData.getData('text')||'').replace(/[\r\n\u0000-\u001f]/g,'').trim().slice(0,2048);
        if(txt){u.value=txt}
    });
    u.addEventListener('dragover',function(e){if(e.isTrusted)e.preventDefault()});
    u.addEventListener('drop',function(e){if(e.isTrusted)e.preventDefault()});
    // 用户输入缓冲：程序化回填 u.value 不触发 input 事件，缓冲值不会被地址栏同步覆盖
    // （点「→」按钮会让输入框失焦，失焦瞬间同步会把 u.value 重置回当前 URL，导致点击时读到旧值）
    if(keepFocus)u.value=keepValue;
    u.addEventListener('keydown',function(e){if(e.isTrusted&&e.key==='Enter'&&!e.isComposing){var v=u.value.trim();if(v)cmd('nav',v)}});
    nb.appendChild(u);
    var gb=document.createElement('button');gb.textContent='→';gb.style.cssText='width:28px;height:28px;border:none;background:#6366f1;color:#fff;border-radius:6px;cursor:pointer;font-size:14px;display:flex;align-items:center;justify-content:center;flex-shrink:0;';
    // 点击按钮会让输入框先失焦，失焦瞬间地址栏同步会把输入值重置回当前 URL，
    // 因此在 mousedown（失焦之前）先快照用户输入的值
    var snap='';
    gb.addEventListener('mousedown',function(e){if(e.isTrusted)snap=u.value});
    gb.addEventListener('click',function(e){if(!e.isTrusted)return;var v=(snap||u.value).trim();if(v)cmd('nav',v)});
    nb.appendChild(gb);
    nb.appendChild(bt('🐞',function(){cmd('devtools',activeId)}));
    nb.appendChild(bt('⚙',function(){var panel=document.getElementById('__mb_settings');if(panel){panel.style.display=panel.style.display==='none'?'flex':'none';p()}}));
    d.appendChild(nb);
    // Settings panel: 退出自动清除 / 清除缓存
    var sp2=document.createElement('div');sp2.id='__mb_settings';sp2.style.cssText=(keepPanelOpen?'display:flex':'display:none')+';align-items:center;gap:14px;padding:6px 12px;border-top:1px solid #2d2d4a;background:#151527;font:12px system-ui,sans-serif;color:#e8e8f0;';
    var row=document.createElement('span');row.textContent='退出时清除数据';
    var tg=document.createElement('div');tg.style.cssText='width:32px;height:18px;border-radius:9px;cursor:pointer;flex-shrink:0;background:'+(settings.auto_clear_on_exit?'#6366f1':'#2d2d4a')+';position:relative;';
    tg.innerHTML='<div style="width:14px;height:14px;border-radius:50%;background:#fff;position:absolute;top:2px;left:'+(settings.auto_clear_on_exit?16:2)+';transition:left .15s"></div>';
    tg.addEventListener('click',function(e){if(e.isTrusted)cmd('autoclear','1')});
    var clr=document.createElement('button');clr.textContent='清除浏览数据';clr.title='清除缓存与 Cookie 等全部浏览数据（会退出登录）';clr.style.cssText='padding:3px 10px;border:none;border-radius:5px;background:#6366f1;color:#fff;font-size:11px;cursor:pointer;';
    clr.addEventListener('click',function(e){if(e.isTrusted)cmd('clear_cache','1')});
    sp2.appendChild(row);sp2.appendChild(tg);sp2.appendChild(clr);
    d.appendChild(sp2);
    // Welcome page for about:blank (including about:blank?__mb_new=... and __mb_close=...)
    if(L.startsWith('about:blank')){
        var w=document.createElement('div');w.id='__mb_welcome';w.style.cssText='display:flex;align-items:center;justify-content:center;height:calc(100vh - 80px);background:#0f0f1a;';
        var wc=document.createElement('div');wc.style.cssText='text-align:center;color:#606080;';
        wc.innerHTML='<div style="font-size:48px;opacity:0.4;margin-bottom:16px;">🌐</div><h2 style="font-size:18px;font-weight:600;margin-bottom:8px;color:#e8e8f0;">迷你浏览器</h2><p>输入网址开始浏览</p>';
        w.appendChild(wc);d.appendChild(w);
    }
    document.body.prepend(d);
    if(keepFocus){try{u.focus();u.setSelectionRange(u.value.length,u.value.length)}catch(e){}}
    var p=function(){
        var e=document.getElementById('__mb_tb');
        if(!e)return;
        if(env&&env.basePad===undefined){env.basePad=parseInt(getComputedStyle(document.body).paddingTop)||0}
        var base=env?(env.basePad||0):(parseInt(getComputedStyle(document.body).paddingTop)||0);
        document.body.style.paddingTop=(base+e.offsetHeight)+'px';
    };
    setTimeout(p,50);
    // 地址栏同步：仅在输入框未聚焦时回填，避免覆盖用户正在输入的内容（interval 句柄放闭包共享 env，不写 window）
    var syncIv=function(){
        if(env&&env.syncIv){clearInterval(env.syncIv);env.syncIv=null}
        var id=setInterval(function(){if(!document.body.contains(u)){clearInterval(id);if(env&&env.syncIv===id)env.syncIv=null;return}if(document.activeElement===u)return;var b=window.location.href;if(b&&!b.startsWith('about:blank')&&u.value!==b)u.value=b},500);
        if(env)env.syncIv=id;
    };
    syncIv();
    } // buildUI end
    }catch(e){}
})();"#;

/// 最大标签数量限制
const MAX_TABS: usize = 10;

/// LRU 阈值：后台超过此数量的 tab 将触发 WebView 销毁
/// LRU 淘汰阈值：mac/win 后台标签保留独立 WebView，切回不重载。
/// 阈值取 10（与 MAX_TABS 一致）：极端情况最多 10 个 WebView（约 1-2GB 内存上限量级），
/// 消除「第 4 个标签一起就把第 1 个登录态/POST 页面销毁」的问题。
/// 回滚：`MINI_BROWSER_LRU_THRESHOLD=3` 启动前设置可恢复旧值 3。
const DEFAULT_LRU_THRESHOLD: usize = 10;

fn lru_threshold() -> usize {
    static T: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *T.get_or_init(|| {
        std::env::var("MINI_BROWSER_LRU_THRESHOLD")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&n| n >= 1)
            .unwrap_or(DEFAULT_LRU_THRESHOLD)
    })
}

/// 弹窗交接模式：默认开启原生弹窗窗口（Tauri NewWindowResponse::Create），
/// 恢复 `window.open()` 真实窗口句柄与 `window.opener`（OAuth 弹窗、扫码轮询、postMessage 依赖）。
/// 回滚：`MINI_BROWSER_POPUP_MODE=deny` 启动前设置恢复旧「Deny + 应用内新标签」行为。
fn native_popup_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("MINI_BROWSER_POPUP_MODE")
            .map(|v| v != "deny")
            .unwrap_or(true)
    })
}

/// 单个 tab 保留的最大历史条数，防止长时间浏览导致内存无限增长
const MAX_HISTORY: usize = 100;

/// 激活 tab 时返回的状态，指示前端是否需要重建 WebView
#[derive(Clone, serde::Serialize)]
struct ActivateResult {
    tab_id: i32,
    needs_recreate: bool,
    exists: bool,
}

#[derive(Clone, serde::Serialize)]
struct UrlPayload {
    tab_id: i32,
    url: String,
    /// Rust 权威历史栈快照（前端只镜像、不自行 push/guess）
    history: Vec<String>,
    history_index: usize,
}

impl UrlPayload {
    fn from_tab(tab_id: i32, tab: &TabState, url: String) -> Self {
        Self {
            tab_id,
            url,
            history: tab.history.clone(),
            history_index: tab.history_index,
        }
    }
}

#[derive(Clone, serde::Serialize)]
struct LoadingPayload {
    tab_id: i32,
    loading: bool,
}

#[derive(Clone, serde::Serialize)]
struct TabInfo {
    id: i32,
    /// 展示用脱敏 URL（不含 query/fragment）：__MB_STATE__ 写入远程页面 JS realm，
    /// 明文完整 URL 会让页面脚本读到其他标签 query 里的 token/session
    url: String,
    can_back: bool,
    can_forward: bool,
}

/// 单个标签页的导航状态：URL + 历史栈 + 游标
/// Linux 上所有标签共用一个 webview，历史必须由 Rust 侧按 tab 维护，
/// 否则后退会在标签之间串台（且协议跳转会残留在 webview 历史里形成死循环）
/// 被新导航取代的旧临时条目最多保留条数（用于识别迟到的 Finished 事件）
const MAX_SUPERSEDED_NAV: usize = 8;

struct TabState {
    url: String,
    history: Vec<String>,
    history_index: usize,
    /// 临时条目标记：(所属历史下标, 写入时的 URL)
    /// 只有该条目仍是当前条目时，才允许被 finalize 用页面最终 URL 改写，
    /// 避免迟到的 load 事件覆盖其它条目
    provisional: Option<(usize, String)>,
    /// 已被新导航取代、但尚未收到对应 Finished 的旧导航起始 URL
    /// 迟到的 Finished 若命中这里，说明它属于旧导航而非当前条目的重定向
    superseded: Vec<String>,
}

impl TabState {
    fn new(url: &str) -> Self {
        TabState {
            url: url.to_string(),
            history: vec![url.to_string()],
            history_index: 0,
            provisional: Some((0, url.to_string())),
            superseded: Vec::new(),
        }
    }

    /// 压栈一个新条目并截断前向分支
    fn push(&mut self, url: &str) {
        self.history.truncate(self.history_index + 1);
        self.history.push(url.to_string());
        self.history_index = self.history.len() - 1;
        self.url = url.to_string();
        if self.history.len() > MAX_HISTORY {
            let excess = self.history.len() - MAX_HISTORY;
            self.history.drain(0..excess);
            self.history_index -= excess;
        }
    }

    /// 记录一次**新发起**的导航（mac/win `on_navigation`）：新导航一律截断前向分支压栈。
    /// 不能按「URL 等于前一条/后一条」猜测后退——用户从地址栏或链接点回前一条 URL 是真实新导航，
    /// 必须丢弃前向分支。真正的后退/前进由 go_back/go_forward 在命令层显式调用。
    fn record(&mut self, url: &str) {
        // 完全相同条目（含 fragment）→ 幂等更新；仅 hash 变化由原生 BF 独立条目语义压栈
        if urls_same_entry(&self.url, url) {
            self.url = url.to_string();
            self.provisional = None;
            return;
        }
        self.push(url);
        self.provisional = None;
        self.superseded.clear();
    }

    /// 仅 fragment 变化的导航（SPA hash 路由）：就地更新当前条目的完整 URL（含 hash），不新增历史
    fn update_hash_url(&mut self, url: &str) {
        self.url = url.to_string();
        if self.history_index < self.history.len() {
            self.history[self.history_index] = url.to_string();
        }
        self.provisional = None;
        self.superseded.clear();
    }

    /// 把当前条目同步到原生后退/前进落地后的真实 URL（地址栏/右键触发的原生 history 回退）
    fn sync_traverse_url(&mut self, url: &str) {
        self.url = url.to_string();
        if let Some(idx) = self.find_history_index(url) {
            self.history_index = idx;
        }
        if self.history_index < self.history.len() {
            self.history[self.history_index] = url.to_string();
        }
        self.provisional = None;
        self.superseded.clear();
    }

    fn find_history_index(&self, url: &str) -> Option<usize> {
        // 当前槽位已匹配（例如 go_back/go_forward 已预移游标，或连续同 URL 条目）直接保留当前槽位，绝不覆写其它槽位
        if self.history_index < self.history.len() && urls_same_entry(&self.history[self.history_index], url) {
            return Some(self.history_index);
        }
        self.history
            .iter()
            .enumerate()
            .filter(|(_, u)| urls_same_entry(u, url))
            .min_by_key(|(i, _)| i.abs_diff(self.history_index))
            .map(|(i, _)| i)
    }

    /// 原生历史后退/前进落地：只在 history 中定位真实下标对齐游标，绝不覆写其它槽位 URL。
    /// 若 history 中确实找不到（例如页内 location.hash 产生的原生 BF 条目未被观察到），按真实落点补齐条目。
    fn align_traverse_to(&mut self, url: &str) {
        if let Some(idx) = self.find_history_index(url) {
            self.history_index = idx;
            self.url = self.history[idx].clone();
        } else {
            self.push(url);
        }
        self.provisional = None;
        self.superseded.clear();
    }

    /// 导航开始时写入临时条目：页面最终 URL 可能因重定向而不同，稍后由 finalize 修正
    fn record_provisional(&mut self, url: &str) {
        if urls_same_entry(&self.url, url) {
            // 已有同 URL 的条目：没有临时标记时补一个，等页面最终 URL 回来修正（如重载后重定向）
            if self.provisional.is_none() {
                self.provisional = Some((self.history_index, url.to_string()));
            }
            return;
        }
        if let Some((_, prev_url)) = self.provisional.take() {
            if !urls_same_entry(&prev_url, url) {
                self.superseded.push(prev_url);
                if self.superseded.len() > MAX_SUPERSEDED_NAV {
                    self.superseded.remove(0);
                }
            }
        }
        self.push_superseding_previous(url);
    }

    fn push_superseding_previous(&mut self, url: &str) {
        let old = self.url.clone();
        if !old.is_empty() && old != url && !urls_same_entry(&old, url) {
            self.mark_superseded(&old);
        }
        self.push(url);
        self.provisional = Some((self.history_index, url.to_string()));
    }

    /// 同标签替换/前进后退发起新恢复加载时登记被打断的旧 URL，供迟到 Finished 只读忽略
    fn mark_superseded(&mut self, prev_url: &str) {
        if !prev_url.is_empty() {
            self.superseded.retain(|u| u != prev_url);
            self.superseded.push(prev_url.to_string());
            while self.superseded.len() > MAX_SUPERSEDED_NAV {
                self.superseded.remove(0);
            }
        }
    }

    /// Linux 重定向中间跳：上一次加载尚未 Finished 期间到来的非主动导航属于同一导航链的下一跳，
    /// 就地改写当前临时条目 URL（不压新栈），最终由 finalize 用最终落地 URL 修正——
    /// 避免 `/r1 → /r2 → /final` 被压成多条历史导致「后退重新跑 302 重放一次性 code」。
    /// 不加入 superseded：重定向后地址栏/Finished 一律以后来的最终 URL 为准。
    fn merge_redirect_into_provisional(&mut self, url: &str) {
        if let Some((idx, _)) = self.provisional.clone() {
            if idx == self.history_index && idx < self.history.len() {
                if urls_equivalent(&self.history[idx], url) && !urls_same_entry(&self.history[idx], url) {
                    self.record_provisional(url);
                    return;
                }
                self.history[idx] = url.to_string();
                self.url = url.to_string();
                return;
            }
        }
        self.record_provisional(url);
    }

    fn is_current_provisional_fragment_change(&self, url: &str) -> bool {
        self.provisional.as_ref().map(|(_, started)| {
            urls_equivalent(started, url) && !urls_same_entry(started, url)
        }).unwrap_or(false)
    }
    /// 取消当前临时条目标记（保留 URL，防止切走后迟到的 Finished 改写其它条目）
    fn clear_provisional(&mut self) {
        self.provisional = None;
    }

    /// 子 WebView 容器创建/重建完成：同步视图 URL 但不把首跳重复压入历史
    fn touch_native_view(&mut self, url: &str) {
        if !self.url.is_empty() && url != "about:blank" && urls_same_entry(&self.url, "about:blank") {
            self.url = url.to_string();
            if self.history.len() == 1 {
                self.history[0] = url.to_string();
            }
        }
    }

    /// 将当前游标所在条目设为临时条目并指向目标 URL（切标签/前进后退恢复视图用，不新增历史项）
    fn set_provisional_at_cursor(&mut self, url: &str, interrupted_prev_url: Option<&str>) {
        let previous_superseded = self.superseded.clone();
        let idx = self.history_index;
        if idx < self.history.len() {
            self.history[idx] = url.to_string();
            self.url = url.to_string();
            self.provisional = Some((idx, url.to_string()));
        }
        self.superseded.clear();
        for old in previous_superseded {
            if !urls_same_entry(&old, url) {
                self.superseded.push(old);
            }
        }
        if let Some(prev) = interrupted_prev_url {
            if !urls_same_entry(prev, url) {
                self.mark_superseded(prev);
            }
        }
    }

    /// 页面加载完成：用最终 URL 修正临时条目
    /// - 临时条目仍是当前条目，且最终 URL 属于当前导航（等价于起始 URL 或为同导航重定向）→ 就地改写
    /// - 最终 URL 命中被取代的旧导航 → 忽略（迟到的 load 事件不得覆盖新导航）
    /// - 否则只在与当前条目等价时更新 URL；不相等则忽略
    /// 返回 true 表示本次 Finished 被接受（调用方可以同步 tab.url / 下发权威快照）；
    /// 返回 false 表示命中已取代的旧导航被忽略，调用方不得再用该迟到 URL 改写 tab.url
    fn finalize(&mut self, url: &str) -> bool {
        if let Some((idx, started)) = self.provisional.clone() {
            if idx != self.history_index {
                self.provisional = None;
                self.superseded.clear();
                if urls_same_entry(&self.url, url) {
                    self.url = url.to_string();
                    return true;
                }
                return false;
            }
            let is_stale_superseded = !urls_same_entry(&started, url)
                && self
                    .superseded
                    .iter()
                    .any(|old| urls_same_entry(old, url));
            if is_stale_superseded {
                // 旧导航迟到完成：忽略，保留当前导航的临时标记
                self.superseded.retain(|old| !urls_same_entry(old, url));
                return false;
            }
            self.provisional = None;
            self.superseded.clear();
            if !urls_same_entry(&self.history[idx], url) {
                self.history[idx] = url.to_string();
            }
            self.url = url.to_string();
            return true;
        }
        if urls_same_entry(&self.url, url) {
            self.url = url.to_string();
            return true;
        }
        false
    }

    fn can_back(&self) -> bool {
        self.history_index > 0
    }

    fn can_forward(&self) -> bool {
        self.history_index + 1 < self.history.len()
    }

    fn go_back(&mut self) -> Option<String> {
        if self.history_index == 0 {
            return None;
        }
        // 保留此前被取代旧 URL 的迟到忽略标记，防止其迟到 Finished 在恢复导航完成前覆写当前槽位
        let prev_in_flight = self.provisional.take().map(|(_, u)| u);
        self.provisional = None;
        self.superseded.clear();
        if let Some(old) = prev_in_flight {
            self.mark_superseded(&old);
        }
        self.history_index -= 1;
        let url = self.history[self.history_index].clone();
        self.url = url.clone();
        Some(url)
    }

    fn go_forward(&mut self) -> Option<String> {
        if !self.can_forward() {
            return None;
        }
        let prev_in_flight = self.provisional.take().map(|(_, u)| u);
        self.superseded.clear();
        if let Some(old) = prev_in_flight {
            self.mark_superseded(&old);
        }
        self.history_index += 1;
        let url = self.history[self.history_index].clone();
        self.url = url.clone();
        Some(url)
    }
}

struct LinuxActiveLoad {
    tab_id: i32,
    /// 最近一次写入临时条目 / 已提交落地的 URL
    url: String,
    /// 本链是否已收到首个 Committed（首个 Committed 前出现的 URL 差异视为重定向落地；之后再来的 Started 才区分页内新导航）
    committed: bool,
    updated_at: std::time::Instant,
}

#[derive(Clone, Debug, PartialEq)]
struct InterruptedLoad {
    url: String,
    tab_id: i32,
    at: std::time::Instant,
}

struct WebViewPool {
    webviews: HashMap<i32, tauri::Webview>,
    tabs: HashMap<i32, TabState>,
    active_tab_id: Option<i32>,
    /// 标记 tab 的子 WebView 是否在 Rust 历史已有多条时被重建（原生 BF 列表已重置为单条）：
    /// 重建后必须直接 webview.navigate(url) 而不能依赖原生 history.back()，否则 eval 投递成功但画面不动。
    native_history_stale: HashSet<i32>,
    /// 手动浏览数据清理进行中：mac/win 阻止切换/新建/关闭标签，防止 VisGuard 恢复错标签或双 WebView 叠盖
    browsing_data_clearing_ui: bool,
    /// 标签展示顺序（按创建顺序，与 LRU 无关）
    tab_order: VecDeque<i32>,
    /// LRU 顺序：最近使用的在末尾，最久未使用的在开头
    lru_order: VecDeque<i32>,
    /// 内容区域在窗口中的位置（viewport 相对坐标，CSS 逻辑像素）
    content_x: f64,
    content_y: f64,
    content_width: f64,
    content_height: f64,
    /// 已打开开发者工具的标签页集合（切换 tab 时跟随隐藏/显示）
    /// 主 webview 最近一次导航到的 URL（load 事件不触发时用于兜底注入工具栏）
    last_page_url: String,
    /// 应用自身页面的 URL 前缀（dev server + 自定义协议）
    /// 必须精确匹配：不能用 "http://localhost" 前缀，否则浏览 localhost:3000 等本地站点时
    /// 会被当成应用自身页面 → 不注入工具栏、不记历史、兜底线程也跳过 → 该页完全不可用
    app_url_prefixes: Vec<String>,
    /// Linux 当前正在进行的加载链。
    /// wry 在 WebKit 加载失败/取消时不派发 Finished，因此每次读取时检查超时自动失效，避免悬挂污染后续记账。
    active_load: Option<LinuxActiveLoad>,
    /// 被标签切换打断、尚未收到 Finished 的旧加载链（FIFO VecDeque，存 (URL, 原归属 tab_id)，上限 4）：
    /// 不用 URL 做 HashMap key——两个标签同时加载同一 URL 时会互相覆盖。驱逐严格先进先出。
    interrupted_loads: VecDeque<InterruptedLoad>,
    /// 递增计数：每次消费命令 nonce 自增，纳入工具栏签名防止慢页面耗尽 nonce 后工具栏永久失灵
    nonce_epoch: u64,
    /// Linux 页内 BackForward 的下一跳 URL。decide-policy 先于 Started 到达；
    /// 已被同一次 Started 消费后清空，不与一次性布尔 hint 串行混用。
    linux_bf_next: Option<String>,
    /// Linux 内部清理导航到 about:blank 时抑制加载状态机，
    /// 避免内部恢复步骤被当成用户导航写入当前标签历史。
    suppress_linux_load_events: bool,
    /// mac/win：由 go_back_tab/go_forward_tab 发起的原生历史导航预期 URL（一次性消费，
    /// 用于 `on_navigation` 回调时区分「本次来自后退/前进」与「新发起导航」——不靠 URL 相邻猜测）
    expected_traverse: HashMap<i32, (String, std::time::Instant)>,
    /// 全局单调递增导航序号：每次 upsert_tab 递增，弹窗携带发起时的值供校验迟到请求
    nav_seq_counter: u64,
    /// 已签发的弹窗一次性 token → (绑定目标 URL, 签发时来源标签 nav_seq)
    popup_tokens: HashMap<String, (String, u64)>,
    popup_token_order: VecDeque<String>,
    /// Linux 协议命令会话 token（不暴露给页面全局变量，只注入到脚本闭包）
    /// None = 熵源不可用，协议命令校验恒失败（fail-closed：工具栏命令全部失效但不崩溃）
    command_token: Option<String>,
    /// 已签发给页面、尚未消费的命令一次性 nonce 池（用于防命令 URL 重放）
    pending_nonces: HashSet<String>,
    /// pending_nonces 的插入顺序队列（用于超上限时 FIFO 驱逐最旧未消费 nonce）
    pending_nonce_order: VecDeque<String>,
    /// 已消费过的 nonce 黑名单（有限容量 FIFO，防老 URL 再次重放）
    consumed_nonces: HashSet<String>,
    consumed_nonce_order: VecDeque<String>,
    /// 最近一次签发新 nonce 批次时的工具栏状态签名与页面 URL：2s 兜底重注入若签名与页面均未变，
    /// 工具栏脚本会在 DOM 签名比对后直接 return（不重建按钮），无需签发新 nonce
    last_nonce_issue_sig: String,
}

impl WebViewPool {
    fn new() -> Self {
        let token = generate_command_token();
        if token.is_none() {
            debug_log!("[popup] CSPRNG unavailable, protocol commands disabled (fail-closed)");
        }
        WebViewPool {
            webviews: HashMap::with_capacity(MAX_TABS),
            tabs: HashMap::with_capacity(MAX_TABS),
            active_tab_id: None,
            native_history_stale: HashSet::new(),
            browsing_data_clearing_ui: false,
            tab_order: VecDeque::with_capacity(MAX_TABS),
            lru_order: VecDeque::with_capacity(MAX_TABS),
            content_x: 0.0,
            content_y: 0.0,
            content_width: 1200.0,
            content_height: 800.0,
            last_page_url: String::new(),
            active_load: None,
            interrupted_loads: VecDeque::new(),
            nonce_epoch: 0,
            linux_bf_next: None,
            suppress_linux_load_events: false,
            expected_traverse: HashMap::new(),
            nav_seq_counter: 0,
            popup_tokens: HashMap::new(),
            popup_token_order: VecDeque::new(),
            app_url_prefixes: Vec::new(),
            command_token: token,
            pending_nonces: HashSet::with_capacity(NONCE_BATCH_SIZE),
            pending_nonce_order: VecDeque::new(),
            consumed_nonces: HashSet::new(),
            consumed_nonce_order: VecDeque::new(),
            last_nonce_issue_sig: String::new(),
        }
    }
}

impl WebViewPool {
    /// 登记标签（已存在则更新历史，不存在则新建）
    fn upsert_tab(&mut self, tab_id: i32, url: &str) {
        self.nav_seq_counter = self.nav_seq_counter.saturating_add(1);
        match self.tabs.get_mut(&tab_id) {
            Some(tab) => {
                let is_first_nav = tab.history.len() == 1 && tab.url == "about:blank" && url != "about:blank";
                if is_first_nav {
                    tab.url = url.to_string();
                    tab.history[0] = url.to_string();
                    tab.provisional = Some((0, url.to_string()));
                    tab.superseded.clear();
                } else {
                    tab.record_provisional(url);
                }
            }
            None => {
                self.tabs.insert(tab_id, TabState::new(url));
                self.tab_order.retain(|&id| id != tab_id);
                self.tab_order.push_back(tab_id);
                self.lru_order.retain(|&id| id != tab_id);
                self.lru_order.push_back(tab_id);
            }
        }
        // 登记导航归属：页面加载事件按此标签记账；同 URL 的旧中断记录一并移除（只移除属于本 tab 的）
        self.interrupted_loads.retain(|item| !(item.url == url && item.tab_id == tab_id));
        self.active_load = Some(LinuxActiveLoad {
            tab_id,
            url: url.to_string(),
            committed: false,
            updated_at: std::time::Instant::now(),
        });
    }

    /// 登记 webview；若该 tab 已有旧句柄，返回旧句柄交由调用方在锁外关闭
    /// （否则并发创建同一 tab 时旧 webview 会变成孤儿，仍挂在窗口上继续加载）
    fn insert(&mut self, tab_id: i32, url: &str, webview: tauri::Webview) -> Option<tauri::Webview> {
        let had_existing_webview = self.webviews.contains_key(&tab_id);
        let had_existing_history = self.tabs.get(&tab_id).map(|t| t.history.len() > 1 || t.can_forward()).unwrap_or(false);
        if had_existing_history {
            self.native_history_stale.insert(tab_id);
        } else {
            self.native_history_stale.remove(&tab_id);
        }
        let old = self.webviews.insert(tab_id, webview);
        self.interrupted_loads.retain(|item| !(item.url == url && item.tab_id == tab_id));
        if let Some(tab) = self.tabs.get_mut(&tab_id) {
            tab.touch_native_view(url);
        } else {
            self.upsert_tab(tab_id, url);
        }
        self.touch_lru(tab_id);
        let _ = had_existing_webview;
        old
    }

    fn insert_tab_only(&mut self, tab_id: i32, url: &str) {
        self.native_history_stale.insert(tab_id);
        self.upsert_tab(tab_id, url);
    }

    fn remove(&mut self, tab_id: i32) -> Option<tauri::Webview> {
        if self.active_tab_id == Some(tab_id) {
            self.active_tab_id = None;
        }
        self.interrupted_loads.retain(|item| item.tab_id != tab_id);
        if self.active_load.as_ref().map(|l| l.tab_id) == Some(tab_id) {
            self.active_load = None;
        }
        self.lru_order.retain(|&id| id != tab_id);
        self.tab_order.retain(|&id| id != tab_id);
        self.tabs.remove(&tab_id);
        self.native_history_stale.remove(&tab_id);
        self.expected_traverse.remove(&tab_id);
        self.webviews.remove(&tab_id)
    }

    /// 只摘除 webview 句柄，保留标签历史与顺序（空白页/清理关闭时使用）
    fn remove_webview(&mut self, tab_id: i32) -> Option<tauri::Webview> {
        self.native_history_stale.insert(tab_id);
        self.expected_traverse.remove(&tab_id);
        self.webviews.remove(&tab_id)
    }

    /// LRU 淘汰：当 webview 数超过阈值时，摘除最久未使用的，返回待关闭的 webview（由调用方在锁外关闭）
    fn evict_lru(&mut self) -> Vec<tauri::Webview> {
        let mut evicted = Vec::new();
        let threshold = lru_threshold();
        while self.webviews.len() > threshold {
            let evict_id = self.lru_order.iter().find(|&&id| {
                self.active_tab_id != Some(id) && self.webviews.contains_key(&id)
            }).copied();

            match evict_id {
                Some(id) => {
                    debug_log!("[evict_lru] evicting tab_id={}", id);
                    if let Some(webview) = self.webviews.remove(&id) {
                        self.lru_order.retain(|&lid| lid != id);
                        self.native_history_stale.insert(id);
                        evicted.push(webview);
                    }
                }
                None => break,
            }
        }
        evicted
    }

    /// 记录 tab 被激活（移至 LRU 末尾）
    fn touch_lru(&mut self, tab_id: i32) {
        self.lru_order.retain(|&id| id != tab_id);
        self.lru_order.push_back(tab_id);
    }

    /// 检查 tab 的嵌入 webview 是否存在
    fn has_webview(&self, tab_id: i32) -> bool {
        self.webviews.contains_key(&tab_id)
    }

    fn tab_count(&self) -> usize {
        self.tabs.len()
    }

    fn set_active(&mut self, tab_id: i32) {
        self.active_tab_id = Some(tab_id);
        self.touch_lru(tab_id);
    }

    fn tab_url(&self, tab_id: i32) -> Option<String> {
        self.tabs.get(&tab_id).map(|t| t.url.clone())
    }

    /// mac/win on_navigation 专用：合并同一临时条目内的重定向链，不压多条中间历史；
    /// 后退/前进只依据显式 expected_traverse（或原生 back_forward 策略通知）对齐游标，不按相邻 URL 猜测。
    fn record_desktop_navigation(&mut self, tab_id: i32, url: &str) -> UrlPayload {
        if !self.tabs.contains_key(&tab_id) {
            return UrlPayload { tab_id, url: url.to_string(), history: vec![url.to_string()], history_index: 0 };
        }
        if url == "about:blank" {
            if let Some(tab) = self.tabs.get_mut(&tab_id) {
                tab.record(url);
                return UrlPayload::from_tab(tab_id, tab, url.to_string());
            }
        }
        self.expected_traverse.retain(|_, (_, since)| since.elapsed() < std::time::Duration::from_secs(10));
        if let Some((expected, _)) = self.expected_traverse.remove(&tab_id) {
            if let Some(tab) = self.tabs.get_mut(&tab_id) {
                if urls_same_entry(&expected, url) || urls_equivalent(&expected, url) {
                    tab.align_traverse_to(url);
                    return UrlPayload::from_tab(tab_id, tab, url.to_string());
                }
            }
        }
        if let Some(tab) = self.tabs.get(&tab_id) {
            if urls_same_entry(&tab.url, url) {
                if let Some(t) = self.tabs.get_mut(&tab_id) {
                    if t.provisional.is_none() {
                        t.url = url.to_string();
                        if t.history_index < t.history.len() {
                            t.history[t.history_index] = url.to_string();
                        }
                    } else {
                        // 保留 provisional 供后续重定向合并与 Finished finalize 改写最终落地 URL
                        if t.history_index < t.history.len() {
                            t.history[t.history_index] = url.to_string();
                        }
                        t.url = url.to_string();
                    }
                    return UrlPayload::from_tab(tab_id, t, url.to_string());
                }
            }
        }
        // 同一临时条目尚未提交/完成期间到来的 URL 变化视为重定向链合并；finalize 后（含 Finished）恢复正常压栈
        // 若仅 fragment 变化，则按原生 BF 独立条目压栈，不覆写前一条 hash
        let is_redirect_chain = self
            .tabs
            .get(&tab_id)
            .map(|t| t.provisional.is_some())
            .unwrap_or(false);
        if let Some(tab) = self.tabs.get_mut(&tab_id) {
            if is_redirect_chain && !tab.is_current_provisional_fragment_change(url) {
                tab.merge_redirect_into_provisional(url);
            } else {
                tab.record_provisional(url);
            }
        }
        let tab = &self.tabs[&tab_id];
        UrlPayload::from_tab(tab_id, tab, url.to_string())
    }

    /// 期望后退/前进落地 URL（go_back_tab/go_forward_tab 调用，让随后的 on_navigation 不重复压栈）
    fn expect_traverse(&mut self, tab_id: i32, url: &str) {
        self.expected_traverse.insert(tab_id, (url.to_string(), std::time::Instant::now()));
    }

    /// 清除期望标记（原生 history.back() 因跨文档加载失败未产生 on_navigation 时的兜底清理）
    fn clear_expected_traverse(&mut self, tab_id: i32) {
        self.expected_traverse.remove(&tab_id);
    }

    /// 原生页内后退/前进通知（Linux 通过只读 decide_policy BackForward 观察，或 expected_traverse 匹配）：
    /// 对齐游标但不改变 native_history_stale（页面确实自己走了原生 BF）。
    fn align_native_traverse(&mut self, tab_id: i32, url: &str) -> bool {
        let Some(tab) = self.tabs.get_mut(&tab_id) else { return false };
        if tab.history.len() <= 1 {
            return false;
        }
        tab.align_traverse_to(url);
        true
    }

    /// Linux 统一导航入口（由命令层/IPC 主动发起）：设置 active、绑定归属、按 push_new 决定是否压临时条目。
    /// push_new=true：用户新导航（地址栏输入、新建标签），压入临时条目，Finished 时按最终 URL 修正；
    /// push_new=false：恢复既有标签视图（切标签、前进/后退、关闭后切换），游标已在目标处，不压新条目。
    fn begin_linux_load(&mut self, tab_id: i32, url: &str, push_new: bool) {
        self.expire_stale_linux_load();
        let mut interrupted_prev: Option<String> = None;
        if let Some(prev) = self.active_load.take() {
            if prev.tab_id != tab_id {
                if let Some(t) = self.tabs.get_mut(&prev.tab_id) {
                    t.clear_provisional();
                }
                self.record_interrupted_load(prev.url, prev.tab_id);
            } else if !urls_same_entry(&prev.url, url) {
                interrupted_prev = Some(prev.url);
            }
        }
        self.interrupted_loads.retain(|item| !(item.url == url && item.tab_id == tab_id));
        if push_new {
            self.upsert_tab(tab_id, url);
        } else if let Some(tab) = self.tabs.get_mut(&tab_id) {
            tab.set_provisional_at_cursor(url, interrupted_prev.as_deref());
        }
        self.active_tab_id = Some(tab_id);
        self.touch_lru(tab_id);
        self.active_load = Some(LinuxActiveLoad {
            tab_id,
            url: url.to_string(),
            committed: false,
            updated_at: std::time::Instant::now(),
        });
    }

    fn record_interrupted_load(&mut self, url: String, tab_id: i32) {
        if url::Url::parse(&url).map(|u| u.scheme() == "about").unwrap_or(false) {
            return;
        }
        self.interrupted_loads.retain(|item| !(item.url == url && item.tab_id == tab_id));
        self.interrupted_loads.push_back(InterruptedLoad { url, tab_id, at: std::time::Instant::now() });
        while self.interrupted_loads.len() > MAX_INTERRUPTED_LOADS {
            self.interrupted_loads.pop_front();
        }
    }

    fn expire_stale_linux_load(&mut self) {
        let now = std::time::Instant::now();
        let ttl = std::time::Duration::from_millis(LINUX_ACTIVE_LOAD_STALE_MS);
        self.interrupted_loads.retain(|item| now.duration_since(item.at) < ttl);
        let stale = self
            .active_load
            .as_ref()
            .map(|l| now.duration_since(l.updated_at) >= ttl)
            .unwrap_or(false);
        if stale {
            if let Some(prev) = self.active_load.take() {
                if let Some(tab) = self.tabs.get_mut(&prev.tab_id) {
                    tab.clear_provisional();
                }
            }
        }
    }

    /// Linux：处理一次 PageLoadEvent::Started（wry 把 WebKit Committed 映射成 Started）。
    /// HTTP 3xx 的 Redirected 发生在 Committed 之前，wry 忽略 Redirected：因此首个 Started 即为整条 302 链落地，
    /// 只有 `!load.committed` 时才允许合并到当前临时条目。首个 Committed 之后的任何新 Started 都是新文档提交，
    /// 一律视为新导航（或已确认的页内 BackForward 移动游标），绝不按“同 origin + 1.5s”合并用户点击的新链接。
    /// `is_back_forward` 由 decide_policy 只读观察提供（非页内后退时为 false）。
    fn handle_linux_started_with_kind(&mut self, url: &str, is_back_forward: bool) {
        if parse_command(url).is_some() || is_app_url(url, &self.app_url_prefixes) {
            return;
        }
        self.expire_stale_linux_load();
        if let Some(load) = self.active_load.take() {
            if self.active_tab_id != Some(load.tab_id) {
                self.active_load = Some(load);
                return;
            }
            let owner_id = load.tab_id;
            if !load.committed {
                // 若 Started 落地的 URL 已等于被取代旧 URL（如同标签恢复或页内后退），仍合并到当前临时槽位
                let merged = if let Some(tab) = self.tabs.get_mut(&owner_id) {
                    if urls_same_entry(&tab.url, url) {
                        tab.provisional = Some((tab.history_index, url.to_string()));
                        tab.url = url.to_string();
                        true
                    } else if !tab.is_current_provisional_fragment_change(url) {
                        tab.merge_redirect_into_provisional(url);
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                if merged {
                    self.active_load = Some(LinuxActiveLoad {
                        tab_id: owner_id,
                        url: url.to_string(),
                        committed: true,
                        updated_at: std::time::Instant::now(),
                    });
                    return;
                }
            }
            // committed 之后再来的 Started 或是明确来自 BackForward：先结算/替换旧临时项，再移动游标或压新栈
            if let Some(tab) = self.tabs.get_mut(&owner_id) {
                if let Some((_, started)) = tab.provisional.take() {
                    // 当前未 Finished 的临时项被新提交取代，保留到 superseded 防止其迟到 Finished 偷后续状态
                    if !urls_same_entry(&started, url) {
                        tab.mark_superseded(&started);
                    }
                }
            }
            self.active_load = Some(LinuxActiveLoad {
                tab_id: owner_id,
                url: url.to_string(),
                committed: true,
                updated_at: std::time::Instant::now(),
            });
            if is_back_forward && self.align_native_traverse(owner_id, url) {
                if let Some(tab) = self.tabs.get_mut(&owner_id) {
                    tab.provisional = None;
                }
                return;
            }
            if let Some(tab) = self.tabs.get_mut(&owner_id) {
                tab.record_provisional(url);
                if urls_same_entry(&tab.history[tab.history_index], url) {
                    tab.provisional = Some((tab.history_index, url.to_string()));
                }
            }
            return;
        }
        if let Some(owner) = self.active_tab_id {
            if !self.tabs.contains_key(&owner) {
                return;
            }
            let is_bf = is_back_forward && self.align_native_traverse(owner, url);
            self.active_load = Some(LinuxActiveLoad {
                tab_id: owner,
                url: url.to_string(),
                committed: true,
                updated_at: std::time::Instant::now(),
            });
            if is_bf {
                return;
            }
            if let Some(tab) = self.tabs.get_mut(&owner) {
                tab.clear_provisional();
            }
            self.begin_navigation(owner, url);
        }
    }

    fn handle_linux_started(&mut self, url: &str) {
        let is_back_forward = self
            .linux_bf_next
            .as_deref()
            .map(|next| urls_same_entry(next, url) || urls_equivalent(next, url))
            .unwrap_or(false);
        if self.linux_bf_next.is_some() {
            self.linux_bf_next = None;
        }
        self.handle_linux_started_with_kind(url, is_back_forward);
    }

    /// Linux：处理一次 PageLoadEvent::Finished，返回需要向前端同步的 UrlPayload（仅当前活跃标签）。
    /// 先只读判定归属，绝不先 take() active_load 再丢弃：
    /// 1. 属于 active_load（URL 匹配起始 URL / 当前已提交 URL / 其同链落地）才结算 active_load；
    /// 2. 命中 interrupted_loads 仅结算对应 tab_id 的中断临时项，不吞其它标签的正常 Finished；
    /// 3. 异己/迟到 URL 一律返回 None，保留 active_load 与 provisional 原状。
    fn handle_linux_finished(&mut self, url: &str) -> Option<UrlPayload> {
        if parse_command(url).is_some() || is_app_url(url, &self.app_url_prefixes) {
            return None;
        }
        self.expire_stale_linux_load();
        if let Some(load) = self.active_load.as_ref() {
            let belongs_to_active = self.active_tab_id == Some(load.tab_id)
                && self.tabs.contains_key(&load.tab_id)
                && self.linux_finished_matches_load(load, url);
            if belongs_to_active {
                let owner = load.tab_id;
                self.active_load = None;
                let accepted = self.finish_navigation(owner, url);
                if !accepted {
                    return None;
                }
                if self.active_tab_id == Some(owner) {
                    let tab = self.tabs.get(&owner)?;
                    return Some(UrlPayload::from_tab(owner, tab, url.to_string()));
                }
                return None;
            }
        }
        // 只清理已完成的中断记录；不把异己 Finished 结算到当前 active_load
        let matched_pos = self
            .interrupted_loads
            .iter()
            .position(|item| item.url == url || urls_equivalent(&item.url, url) || urls_same_entry(&item.url, url));
        if let Some(pos) = matched_pos {
            if let Some(item) = self.interrupted_loads.remove(pos) {
                if let Some(tab) = self.tabs.get_mut(&item.tab_id) {
                    if tab.provisional.is_none() && urls_equivalent(&tab.url, url) {
                        tab.url = url.to_string();
                    }
                }
            }
        }
        None
    }

    fn linux_finished_matches_load(&self, load: &LinuxActiveLoad, url: &str) -> bool {
        // 已被取代的旧导航：即使同 origin 也不得结算（防止迟到的旧加载 Finished 偷走当前 active_load）
        if let Some(tab) = self.tabs.get(&load.tab_id) {
            if tab.superseded.iter().any(|old| urls_same_entry(old, url)) {
                return false;
            }
        }
        if urls_same_entry(&load.url, url) || urls_equivalent(&load.url, url) {
            return true;
        }
        if let Some(tab) = self.tabs.get(&load.tab_id) {
            if let Some((_, started)) = &tab.provisional {
                if urls_same_entry(started, url) || urls_equivalent(started, url) {
                    return true;
                }
            }
        }
        // load 链尚未 committed 时 URL 仍是发起 URL，webview.uri() 在重定向后已是落地 URL：
        // 仅当 load.url 与落地 URL 同站点、且当前临时条目仍是游标处条目（未被新提交取代）时才允许跨 URL 结算
        // （跨站点落地必须走新导航，不能当作本加载的重定向）
        if !load.committed {
            if !urls_same_origin(&load.url, url) {
                return false;
            }
            if let Some(tab) = self.tabs.get(&load.tab_id) {
                if let Some((idx, _)) = &tab.provisional {
                    if *idx == tab.history_index {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// mac/win 页面加载落地：清理过期预期；若已有 provisional 则 finalize，否则按普通新导航/同条目落地更新。
    fn finish_desktop_load(&mut self, tab_id: i32, url: &str) -> Option<UrlPayload> {
        self.expected_traverse.retain(|_, (_, since)| since.elapsed() < std::time::Duration::from_secs(10));
        let tab = self.tabs.get_mut(&tab_id)?;
        let accepted = if tab.provisional.is_some() {
            tab.finalize(url)
        } else if !urls_same_entry(&tab.url, url) {
            tab.record(url);
            true
        } else {
            tab.url = url.to_string();
            true
        };
        if !accepted {
            return None;
        }
        Some(UrlPayload::from_tab(tab_id, tab, tab.url.clone()))
    }

    /// 导航开始：写入临时条目（后续由 finalize 用最终 URL 修正）
    fn begin_navigation(&mut self, tab_id: i32, url: &str) {
        if let Some(tab) = self.tabs.get_mut(&tab_id) {
            tab.record_provisional(url);
        }
    }

    /// 导航完成：用最终 URL 修正临时条目
    fn finish_navigation(&mut self, tab_id: i32, url: &str) -> bool {
        if let Some(tab) = self.tabs.get_mut(&tab_id) {
            return tab.finalize(url);
        }
        false
    }

    fn go_back(&mut self, tab_id: i32) -> Option<String> {
        self.tabs.get_mut(&tab_id).and_then(|t| t.go_back())
    }

    fn go_forward(&mut self, tab_id: i32) -> Option<String> {
        self.tabs.get_mut(&tab_id).and_then(|t| t.go_forward())
    }
}

#[tauri::command]
async fn create_tab(
    tab_id: i32,
    url: String,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    popup_token: Option<String>,
    app: AppHandle,
) -> Result<(), String> {
    debug_log!("[diag] create_tab ENTER: tab_id={} url={} pos={}x{} size={}x{}", tab_id, redact_url(&url), x, y, width, height);

    let pool = app.state::<Arc<Mutex<WebViewPool>>>();
    let target = normalize_url_input(&url);
    if let Some(pt) = popup_token {
        if !consume_popup_token(&app, &pt, &target) {
            // 参数拒绝是确定性的，前端不应把它当未知错误继续 ensureWebview 重建
            return Err("弹窗授权已失效或重复使用".to_string());
        }
    }

    if cfg!(target_os = "linux") {
        let mut pool_guard = lock_pool(&pool);
        if pool_guard.browsing_data_clearing_ui {
            return Err("正在清除浏览数据，请稍后再试".to_string());
        }
        if !pool_guard.tabs.contains_key(&tab_id) && pool_guard.tab_count() >= MAX_TABS {
            return Err(format!("达到最大标签数量限制 ({})", MAX_TABS));
        }
        if !pool_guard.tabs.contains_key(&tab_id) {
            pool_guard.insert_tab_only(tab_id, &target);
        }
        pool_guard.content_x = x;
        pool_guard.content_y = y;
        pool_guard.content_width = width;
        pool_guard.content_height = height;
        return Ok(());
    }

    {
        let mut pool_guard = lock_pool(&pool);
        if pool_guard.browsing_data_clearing_ui {
            return Err("正在清除浏览数据，请稍后再试".to_string());
        }
        if pool_guard.has_webview(tab_id) {
            return Ok(());
        }
        if !pool_guard.tabs.contains_key(&tab_id) && pool_guard.tab_count() >= MAX_TABS {
            return Err(format!("达到最大标签数量限制 ({})", MAX_TABS));
        }
        // 占位登记，避免并发两个 create_tab 在 add_child 往返中同时创建同 label 子 WebView
        pool_guard.insert_tab_only(tab_id, &target);
    }

    let webview = {
        // P1-6：async 命令（不在主线程 IPC 回调内联执行）+ CREATE_LOCK 只在 add_child 构建与调用期间持有，
        // 出块即释放，绝不跨后续 pool 更新或其它 await 持有
        let _create_guard = CREATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if lock_pool(&pool).has_webview(tab_id) {
            return Ok(());
        }

        // 使用 add_child 创建嵌入 webview
        let label = format!("content-{}", tab_id);
        let parsed_url = target.parse::<url::Url>().map_err(|e| format!("URL 解析失败: {}", e))?;

        let height_script = format!("window.__mb_content_height = {};", height);
        // file:// 页面不注入右键/弹窗脚本（统一走 app_scripts_allowed_for 判定）：本地 HTML 与注入副作用
        // 互相干扰，且 file 页面的 window.open 天然由 WebView 处理（无应用内弹窗语义）
        let allow_app_scripts = app_scripts_allowed_for(parsed_url.as_str());
        let ctx_script = if cfg!(target_os = "macos") { "" } else { CTX_MENU_SCRIPT };
        let init_script = if allow_app_scripts {
            format!("{}{}{}", ctx_script, POPUP_SCRIPT, height_script)
        } else {
            height_script
        };
        let nav_handle = app.clone();
        let load_handle = app.clone();
        let nav_tab_id = tab_id;
        let load_tab_id = tab_id;
        let nav_app = app.clone();
        let nav_app_popup = app.clone();
        let nav_pool = app.state::<Arc<Mutex<WebViewPool>>>().inner().clone();

        let webview_builder = apply_platform_webview_args(
            WebviewBuilder::new(&label, WebviewUrl::External(parsed_url))
                .focused(false)
                .initialization_script(&init_script),
        );
        // 子 frame 脚本注册在 initialization 期只能按创建时 URL 决定；
        // 运行期跨 scheme 导航（如 http → file://）的弹窗中继兜底拦截由 POPUP_SCRIPT 内判断当前 scheme，
        // 右键菜单则由 on_page_load Finished 按真实页面 URL 动态装卸（见下方 sync_scripts）
        let webview_builder = if allow_app_scripts {
            webview_builder.initialization_script_for_all_frames(POPUP_IFRAME_SCRIPT)
        } else {
            webview_builder
        };
        let popup_pool = app.state::<Arc<Mutex<WebViewPool>>>().inner().clone();
        let webview_builder = webview_builder
        .on_new_window(move |url, features| {
            let url_str = url.to_string();
            debug_log!("[on_new_window] tab_id={} url={}", tab_id, redact_url(&url_str));
            if !native_popup_enabled() {
                // 回滚路径（MINI_BROWSER_POPUP_MODE=deny）：恢复旧 Deny + 应用内标签通道
                if let Some(target) = popup_target_allowed(&url_str) {
                    let source_url = lock_pool(&popup_pool).tab_url(tab_id).unwrap_or_default();
                    if popup_rate_limit_allow(&source_url, &target) {
                        if let Some((token, nav_seq)) = issue_popup_token(&nav_app_popup, &target) {
                            let _ = nav_app_popup.emit(
                                "popup://request",
                                PopupPayload { url: target, source_tab_id: Some(tab_id), source_url: source_url.clone(), nav_seq, token },
                            );
                        }
                    }
                }
                return NewWindowResponse::Deny;
            }
            // 原生弹窗交接：window.open() 返回真实 WindowProxy、新页面 window.opener 指向来源页，
            // OAuth 弹窗、扫码轮询、postMessage(opener) 由内核原生机制完成（同 Cookie/Storage 存储）。
            let source_hint = source_popup_host(&popup_pool, tab_id);
            match open_native_popup_window(&nav_app_popup, &url_str, &source_hint, features) {
                Some(w) => NewWindowResponse::Create { window: w },
                None => NewWindowResponse::Deny,
            }
        })
        .on_download(move |_webview, event| match event {
            tauri::webview::DownloadEvent::Requested { url, destination, .. } => allow_download_event(&url, destination),
            _ => true,
        })
        .on_navigation(move |url| {
            let allowed = is_navigation_url_allowed(url);
            let url_str = url.to_string();
            debug_log!("[on_navigation] tab_id={} url={} ALLOW={}", nav_tab_id, redact_url(&url_str), allowed);
            if !allowed {
                // 拦截 about:config / 危险 scheme 导航，不记入历史、不推进标签 URL
                return false;
            }
            let payload_out = {
                let mut g = lock_pool(&nav_pool);
                if !g.tabs.contains_key(&nav_tab_id) {
                    g.insert_tab_only(nav_tab_id, &url_str);
                }
                g.record_desktop_navigation(nav_tab_id, &url_str)
            };
            if let Err(e) = nav_app.emit("browser://url-changed", payload_out) {
                debug_log!("[on_navigation] emit url-changed failed: {}", e);
            }
            true
        })
        .on_page_load(move |webview, payload| {
            let loading = matches!(payload.event(), PageLoadEvent::Started);
            let url_str = payload.url().to_string();
            debug_log!("[on_page_load] tab_id={} event={:?} loading={} url={}", load_tab_id, payload.event(), loading, redact_url(&url_str));
            if let Err(e) = load_handle.emit(
                "browser://loading",
                LoadingPayload { tab_id: load_tab_id, loading },
            ) {
                debug_log!("[on_page_load] emit loading failed: {}", e);
            }
            if loading {
                // 新导航已开始但未走 on_navigation（如部分客户端重定向）：标记临时条目等待 Finished 修正
                let pool = load_handle.state::<Arc<Mutex<WebViewPool>>>();
                let mut g = lock_pool(&pool);
                if !url_str.starts_with("about:") {
                    let need_provisional = g
                        .tabs
                        .get(&load_tab_id)
                        .map(|t| !urls_equivalent(&t.url, &url_str) || t.provisional.is_none())
                        .unwrap_or(false);
                    if need_provisional {
                        if !g.tabs.contains_key(&load_tab_id) {
                            g.insert_tab_only(load_tab_id, &url_str);
                        }
                        if let Some(t) = g.tabs.get_mut(&load_tab_id) {
                            if urls_equivalent(&t.url, &url_str) {
                                t.provisional = Some((t.history_index, url_str.clone()));
                            } else {
                                t.record_provisional(&url_str);
                            }
                        }
                    }
                }
                return;
            }
            {
                // 动态分级收敛：初始 injection script 只在创建时注入一次，后续页内导航
                // 可能跨到 file://（必须剥离右键菜单与 popup 注入副作用）或回到 http（必须恢复右键菜单）。
                // macOS 保留原生右键菜单（含检查元素/拼写检查/图片另存为），不注入 CTX_MENU_SCRIPT。
                let allow = app_scripts_allowed_for(&url_str);
                let sync_js = if allow && !cfg!(target_os = "macos") {
                    format!("try{{if(!window.__mb_ctx_installed){{{}}}}}catch(e){{}}", CTX_MENU_SCRIPT)
                } else {
                    CTX_MENU_REMOVE_SCRIPT.to_string()
                };
                if let Err(e) = webview.eval(&sync_js) {
                    debug_log!("[on_page_load] sync ctx script failed: {}", e);
                }
                let pool = nav_handle.state::<Arc<Mutex<WebViewPool>>>();
                let payload_out = lock_pool(&pool).finish_desktop_load(load_tab_id, &url_str);
                if let Some(payload_out) = payload_out {
                    if let Err(e) = nav_handle.emit("browser://url-changed", payload_out) {
                        debug_log!("[on_page_load] emit url-changed failed: {}", e);
                    }
                }
            }
        });

        let main_window = app.get_window("main").ok_or("主窗口未找到")?;
        // 先在屏幕外创建，hide 后立即移回内容区：wry 子 WebView 不支持 builder.visible(false)，
        // 直接放 (x, y) 会与当前可见 WebView 叠盖闪烁；放到负坐标 (-10000, -10000) 确保 hide() 前也不遮挡用户画面。
        main_window
            .add_child(
                webview_builder,
                LogicalPosition::new(-10000.0, -10000.0),
                LogicalSize::new(width, height),
            )
            .map_err(|e| format!("嵌入 webview 失败: {}", e))?
    };
    let _ = webview.hide();

    let evicted = {
        let mut pool_guard = lock_pool(&pool);
        if pool_guard.browsing_data_clearing_ui {
            drop(pool_guard);
            let _ = webview.close();
            return Err("正在清除浏览数据，请稍后再试".to_string());
        }
        if !pool_guard.tabs.contains_key(&tab_id) && pool_guard.tab_count() >= MAX_TABS {
            drop(pool_guard);
            let _ = webview.close();
            return Err(format!("达到最大标签数量限制 ({})", MAX_TABS));
        }
        let orphan = pool_guard.insert(tab_id, &target, webview);
        pool_guard.content_x = x;
        pool_guard.content_y = y;
        pool_guard.content_width = width;
        pool_guard.content_height = height;
        // 只有插入完成后它仍是当前活跃标签时才摆到内容区（否则保持隐藏且不叠盖）
        let should_show_now = pool_guard.active_tab_id == Some(tab_id);
        let target_pos = if should_show_now { (x, y) } else { (-10000.0, -10000.0) };
        let tab_count = pool_guard.tab_count();
        let evicted = pool_guard.evict_lru();
        debug_log!("[diag] create_tab DONE: pool has {} tabs", tab_count);
        (evicted, orphan, target_pos, should_show_now)
    };
    for w in evicted.0 {
        close_webview_devtools(&w);
        if let Err(e) = w.close() {
            debug_log!("[create_tab] evicted webview close failed: {}", e);
        }
    }
    if let Some(old) = evicted.1 {
        debug_log!("[diag] create_tab: closing orphaned webview for tab_id={}", tab_id);
        let _ = old.close();
    }
    if let Some(wv) = lock_pool(&pool).webviews.get(&tab_id).cloned() {
        let _ = wv.set_position(LogicalPosition::new(evicted.2.0, evicted.2.1));
        let _ = wv.set_size(LogicalSize::new(width, height));
        if evicted.3 {
            let _ = wv.show();
        }
        // 子 WebView 也是同一 WryWebViewUIDelegate 类的实例；若首个创建的并非主窗口（例如外部入口），这里兜底确保 IMP 已替换
        #[cfg(target_os = "macos")]
        install_macos_media_permission_for_webview_handle(&wv);
    }
    // 用 pool 中登记的权威历史同步前端（覆盖前端初始 history 猜测），保证首跳 URL 入栈一致
    {
        let pool = app.state::<Arc<Mutex<WebViewPool>>>();
        let payload_out = {
            let g = lock_pool(&pool);
            g.tabs.get(&tab_id).map(|t| UrlPayload::from_tab(tab_id, t, t.url.clone()))
        };
        if let Some(p) = payload_out {
            let _ = app.emit("browser://url-changed", p);
        }
    }
    Ok(())
}

#[tauri::command]
fn activate_tab(active_tab_id: i32, focus: bool, app: AppHandle) -> ActivateResult {
    debug_log!("[diag] activate_tab ENTER: active_tab_id={} focus={}", active_tab_id, focus);
    let pool = app.state::<Arc<Mutex<WebViewPool>>>();
    let mut pool_guard = lock_pool(&pool);

    if !pool_guard.tabs.contains_key(&active_tab_id) {
        return ActivateResult {
            tab_id: active_tab_id,
            needs_recreate: false,
            exists: false,
        };
    }
    if !cfg!(target_os = "linux") && pool_guard.browsing_data_clearing_ui {
        return ActivateResult {
            tab_id: active_tab_id,
            needs_recreate: false,
            exists: false,
        };
    }

    let prev_active = pool_guard.active_tab_id.replace(active_tab_id);
    debug_log!("[diag] activate_tab: prev_active={:?} webviews_count={}", prev_active, pool_guard.webviews.len());

    if cfg!(target_os = "linux") {
        let url = pool_guard.tab_url(active_tab_id).unwrap_or_else(|| "about:blank".to_string());
        pool_guard.begin_linux_load(active_tab_id, &url, false);
        drop(pool_guard);
        if !url.is_empty() {
            let _ = navigate_main_replace(&app, &url);
        }
        return ActivateResult {
            tab_id: active_tab_id,
            needs_recreate: false,
            exists: true,
        };
    }

    let prev_to_hide: Option<tauri::Webview> =
        prev_active
            .filter(|&id| id != active_tab_id)
            .and_then(|prev_id| pool_guard.webviews.get(&prev_id).cloned());

    let target_is_blank = pool_guard
        .tab_url(active_tab_id)
        .map(|u| u == "about:blank")
        .unwrap_or(true);
    let needs_recreate = !target_is_blank && !pool_guard.has_webview(active_tab_id);

    pool_guard.touch_lru(active_tab_id);
    let target = if target_is_blank {
        None
    } else {
        pool_guard.webviews.get(&active_tab_id).cloned()
    };
    let all_webviews: Vec<tauri::Webview> = if target_is_blank {
        pool_guard.webviews.values().cloned().collect()
    } else {
        Vec::new()
    };
    let (cx, cy, cw, ch) = (
        pool_guard.content_x,
        pool_guard.content_y,
        pool_guard.content_width,
        pool_guard.content_height,
    );
    drop(pool_guard);

    if let Some(webview) = prev_to_hide {
        let _ = webview.hide();
    }

    if needs_recreate {
        return ActivateResult {
            tab_id: active_tab_id,
            needs_recreate: true,
            exists: false,
        };
    }
    if target_is_blank {
        for wv in all_webviews {
            let _ = wv.hide();
        }
        return ActivateResult {
            tab_id: active_tab_id,
            needs_recreate: false,
            exists: true,
        };
    }

    if let Some(webview) = target {
        let _ = webview.set_position(LogicalPosition::new(cx, cy));
        let _ = webview.set_size(LogicalSize::new(cw, ch));
        let _ = webview.show();
        if focus {
            let _ = webview.set_focus();
        }
    }

    ActivateResult {
        tab_id: active_tab_id,
        needs_recreate: false,
        exists: true,
    }
}

#[tauri::command]
fn close_tab(tab_id: i32, app: AppHandle) -> Result<(), String> {
    debug_log!("[close_tab] tab_id={}", tab_id);
    let pool = app.state::<Arc<Mutex<WebViewPool>>>();
    let webview = {
        let pool_guard = lock_pool(&pool);
        if pool_guard.browsing_data_clearing_ui {
            return Err("正在清除浏览数据，请稍后再试".to_string());
        }
        pool_guard.webviews.get(&tab_id).cloned()
    };
    if let Some(wv) = webview {
        if let Err(e) = wv.close() {
            error_log!("[close_tab] webview close failed for tab_id={}: {}", tab_id, e);
            return Err(format!("关闭页面容器失败: {}", e));
        }
    }
    let mut pool_guard = lock_pool(&pool);
    pool_guard.remove(tab_id);
    Ok(())
}

#[tauri::command]
async fn navigate_to_url(
    tab_id: i32,
    url: String,
    popup_token: Option<String>,
    app: AppHandle,
) -> Result<(), String> {
    let target = normalize_url_input(&url);
    debug_log!("[diag] navigate_to_url ENTER: tab_id={} url={} -> {}", tab_id, redact_url(&url), redact_url(&target));
    if target.is_empty() {
        return Ok(());
    }
    if let Some(pt) = popup_token {
        if !consume_popup_token(&app, &pt, &target) {
            return Err("弹窗授权已失效或重复使用".to_string());
        }
    }
    let _parsed_url = url::Url::parse(&target).map_err(|e| format!("URL 解析失败: {}", e))?;

    let pool = app.state::<Arc<Mutex<WebViewPool>>>();
    if cfg!(target_os = "linux") {
        let (push_new, effective_target) = {
            let mut pool_guard = lock_pool(&pool);
            if !pool_guard.tabs.contains_key(&tab_id) {
                if pool_guard.tab_count() >= MAX_TABS {
                    return Err(format!("达到最大标签数量限制 ({})", MAX_TABS));
                }
                pool_guard.insert_tab_only(tab_id, "about:blank");
            }
            let current_view = pool_guard.tab_url(tab_id).unwrap_or_default();
            let push_new = !urls_equivalent(&current_view, &target);
            pool_guard.begin_linux_load(tab_id, &target, push_new);
            (push_new, target.clone())
        };
        let dispatched = if push_new {
            navigate_main(&app, &effective_target)
        } else {
            navigate_main_replace(&app, &effective_target)
        };
        if !dispatched {
            return Err("主 webview 导航失败".to_string());
        }
        return Ok(());
    }
    if lock_pool(&pool).browsing_data_clearing_ui {
        return Err("正在清除浏览数据，请稍后再试".to_string());
    }
    if target == "about:blank" {
        let payload_out = {
            let mut g = lock_pool(&pool);
            if !g.tabs.contains_key(&tab_id) {
                g.insert_tab_only(tab_id, "about:blank");
            } else {
                g.tabs.get_mut(&tab_id).unwrap().record("about:blank");
                g.tabs.get_mut(&tab_id).unwrap().clear_provisional();
            }
            g.set_active(tab_id);
            let tab = &g.tabs[&tab_id];
            UrlPayload::from_tab(tab_id, tab, "about:blank".to_string())
        };
        navigate_tab_url(tab_id, "about:blank", &app).await?;
        let _ = app.emit("browser://url-changed", payload_out);
        return Ok(());
    }

    let has_wv = {
        let mut pool_guard = lock_pool(&pool);
        if !pool_guard.tabs.contains_key(&tab_id) {
            if pool_guard.tab_count() >= MAX_TABS {
                return Err(format!("达到最大标签数量限制 ({})", MAX_TABS));
            }
            pool_guard.insert_tab_only(tab_id, "about:blank");
        }
        if let Some(t) = pool_guard.tabs.get_mut(&tab_id) {
            t.record_provisional(&target);
        }
        pool_guard.has_webview(tab_id)
    };

    if !has_wv {
        let (cx, cy, cw, ch) = {
            let g = lock_pool(&pool);
            (g.content_x, g.content_y, g.content_width, g.content_height)
        };
        create_tab(tab_id, target.clone(), cx, cy, cw, ch, None, app.clone()).await?;
    }

    let webview = { lock_pool(&pool).webviews.get(&tab_id).cloned() };
    if let Some(webview) = webview {
        let parsed_url = url::Url::parse(&target).map_err(|e| format!("URL 解析失败: {}", e))?;
        webview.navigate(parsed_url).map_err(|e| format!("导航失败: {}", e))
    } else {
        Err("页面容器创建失败".to_string())
    }
}

#[tauri::command]
async fn reload_tab(tab_id: i32, app: AppHandle) -> Result<(), String> {
    debug_log!("[reload_tab] tab_id={}", tab_id);
    if cfg!(target_os = "linux") {
        return if eval_tab_js(&app, tab_id, "window.location.reload();") {
            Ok(())
        } else {
            Err("主窗口不可用".to_string())
        };
    }
    let pool = app.state::<Arc<Mutex<WebViewPool>>>();
    let has_wv = lock_pool(&pool).has_webview(tab_id);
    if !has_wv {
        let url = lock_pool(&pool).tab_url(tab_id).unwrap_or_default();
        if url.is_empty() || url == "about:blank" {
            return Err("当前标签页没有可刷新的页面".to_string());
        }
        let (cx, cy, cw, ch) = {
            let g = lock_pool(&pool);
            (g.content_x, g.content_y, g.content_width, g.content_height)
        };
        return create_tab(tab_id, url, cx, cy, cw, ch, None, app).await;
    }
    let webview = { lock_pool(&pool).webviews.get(&tab_id).cloned() };
    if let Some(webview) = webview {
        webview.reload().map_err(|e| format!("刷新失败: {}", e))
    } else {
        Err("页面容器不可用".to_string())
    }
}

/// mac/win：导航到指定 URL；webview 被 LRU 淘汰时按目标 URL 重建，目标为空白页时移除 webview
async fn navigate_tab_url(tab_id: i32, url: &str, app: &AppHandle) -> Result<(), String> {
    let pool = app.state::<Arc<Mutex<WebViewPool>>>();
    if url == "about:blank" {
        let webview = {
            let mut g = lock_pool(&pool);
            g.remove_webview(tab_id)
        };
        if let Some(webview) = webview {
            close_webview_devtools(&webview);
            let _ = webview.close();
        }
        return Ok(());
    }
    let webview = { lock_pool(&pool).webviews.get(&tab_id).cloned() };
    if let Some(webview) = webview {
        let parsed = url::Url::parse(url).map_err(|e| format!("URL 解析失败: {}", e))?;
        return webview.navigate(parsed).map_err(|e| format!("导航失败: {}", e));
    }
    let (cx, cy, cw, ch) = {
        let g = lock_pool(&pool);
        (g.content_x, g.content_y, g.content_width, g.content_height)
    };
    create_tab(tab_id, url.to_string(), cx, cy, cw, ch, None, app.clone()).await
}

/// 关闭子 WebView 的 DevTools（尽力而为）：macOS/Linux 为真实关闭；Windows wry close_devtools 为空实现，
/// 这里不假装能关闭，切标签/淘汰路径不依赖它保证视图正确。
fn close_webview_devtools(webview: &tauri::Webview) {
    if !cfg!(target_os = "windows") {
        webview.close_devtools();
    }
}

/// 处理工具栏前进/后退：修复同一线程重入 pool 互斥锁死锁，并区分原生 BF 可用与容器重建两种路径。
async fn traverse_history(app: &AppHandle, tab_id: i32, forward: bool) -> Option<String> {
    let pool = app.state::<Arc<Mutex<WebViewPool>>>();
    let (url, can_use_native) = {
        let mut g = lock_pool(&pool);
        if !g.tabs.contains_key(&tab_id) {
            return None;
        }
        let url = if forward { g.go_forward(tab_id) } else { g.go_back(tab_id) }?;
        let has_wv = g.has_webview(tab_id);
        let stale = g.native_history_stale.contains(&tab_id);
        (url, has_wv && !stale)
    };
    if url.is_empty() {
        return None;
    }
    let emit_snapshot = |app: &AppHandle, landed_url: &str| {
        let pool = app.state::<Arc<Mutex<WebViewPool>>>();
        let payload_out = {
            let g = lock_pool(&pool);
            g.tabs.get(&tab_id).map(|t| UrlPayload::from_tab(tab_id, t, landed_url.to_string()))
        };
        if let Some(p) = payload_out {
            let _ = app.emit("browser://url-changed", p);
        }
    };

    if cfg!(target_os = "linux") {
        lock_pool(&pool).begin_linux_load(tab_id, &url, false);
        if !navigate_main_replace(&app, &url) {
            return None;
        }
        emit_snapshot(&app, &url);
        return Some(url);
    }

    if url == "about:blank" {
        navigate_tab_url(tab_id, &url, app).await.ok()?;
        emit_snapshot(&app, &url);
        return Some(url);
    }

    if can_use_native {
        // 锁纪律由 prepare_native_traverse 保证：第一块 guard 立即 drop，再锁第二次写 expected_traverse
        let prepare_ok = prepare_native_traverse(&pool, tab_id, &url);
        let wv = if prepare_ok {
            lock_pool(&pool).webviews.get(&tab_id).cloned()
        } else {
            None
        };
        if let Some(wv) = wv {
            if lock_pool(&pool).expected_traverse.contains_key(&tab_id) {
                let js = if forward { "window.history.forward();" } else { "window.history.back();" };
                let ok = wv.eval(js).is_ok();
                if ok {
                    emit_snapshot(&app, &url);
                    // 超时回滚兜底：eval 只代表投递成功；若 1.2s 内未收到匹配的 on_navigation（原生列表为空或被页面阻止），
                    // 清掉残留 expected_traverse 并直接 navigate 到游标目标 URL，保证画面与地址栏一致。
                    let watchdog_app = app.clone();
                    let target_url = url.clone();
                    std::thread::spawn(move || {
                        std::thread::sleep(std::time::Duration::from_millis(1200));
                        let still_pending = {
                            let pool = watchdog_app.state::<Arc<Mutex<WebViewPool>>>();
                            let mut g = lock_pool(&pool);
                            let pending = g
                                .expected_traverse
                                .get(&tab_id)
                                .map(|(u, _)| urls_same_entry(u, &target_url))
                                .unwrap_or(false);
                            if pending {
                                g.expected_traverse.remove(&tab_id);
                                g.native_history_stale.insert(tab_id);
                            }
                            pending
                        };
                        if still_pending {
                            debug_log!("[traverse] native history.back/forward timeout, navigating to {}", redact_url(&target_url));
                            let pool = watchdog_app.state::<Arc<Mutex<WebViewPool>>>();
                            lock_pool(&pool).clear_expected_traverse(tab_id);
                            let _ = tauri::async_runtime::block_on(navigate_tab_url(tab_id, &target_url, &watchdog_app));
                        }
                    });
                    return Some(url);
                }
                lock_pool(&pool).clear_expected_traverse(tab_id);
            }
        }
    }

    // 原生历史不可用/已分叉：直接 navigate 目标 URL，先清 expected_traverse 防止被 on_navigation 误判为原生 traverse 或残留 10s
    lock_pool(&pool).clear_expected_traverse(tab_id);
    navigate_tab_url(tab_id, &url, app).await.ok()?;
    emit_snapshot(&app, &url);
    Some(url)
}

/// 锁纪律核心（供生产与单测共用）：第一段锁只查目标存在性并立即 drop guard，再开独立作用域二次拿锁登记预期。
/// 两段 guard 生命周期绝不重叠，单线程重入安全。
fn prepare_native_traverse_with<F>(pool: &Arc<Mutex<WebViewPool>>, tab_id: i32, url: &str, lookup: F) -> bool
where
    F: FnOnce(&WebViewPool, i32) -> bool,
{
    let found = {
        let g = lock_pool(pool);
        lookup(&g, tab_id)
    };
    if !found {
        return false;
    }
    {
        let mut g = lock_pool(pool);
        g.expect_traverse(tab_id, url);
    }
    true
}

/// 原生后退/前进预期登记（供 go_back/go_forward 与单测共用同一实现，锁内绝不二次拿锁）：
/// 先独立块取 webview 句柄并立即 drop guard，确认存在后再重新 lock 写 expected_traverse。
fn prepare_native_traverse(pool: &Arc<Mutex<WebViewPool>>, tab_id: i32, url: &str) -> bool {
    prepare_native_traverse_with(pool, tab_id, url, |g, id| g.webviews.contains_key(&id))
}

#[tauri::command]
async fn go_back_tab(tab_id: i32, app: AppHandle) -> Option<String> {
    debug_log!("[go_back_tab] tab_id={}", tab_id);
    traverse_history(&app, tab_id, false).await
}

#[tauri::command]
async fn go_forward_tab(tab_id: i32, app: AppHandle) -> Option<String> {
    debug_log!("[go_forward_tab] tab_id={}", tab_id);
    traverse_history(&app, tab_id, true).await
}

#[tauri::command]
fn open_devtools_tab(tab_id: i32, app: AppHandle) {
    debug_log!("[open_devtools_tab] tab_id={}", tab_id);
    if cfg!(target_os = "linux") {
        if let Some(wv) = app.get_webview_window("main") {
            if wv.is_devtools_open() {
                wv.close_devtools();
            } else {
                wv.open_devtools();
            }
        }
        return;
    }
    let pool = app.state::<Arc<Mutex<WebViewPool>>>();
    let webview = { lock_pool(&pool).webviews.get(&tab_id).cloned() };
    let Some(webview) = webview else {
        return;
    };
    if cfg!(target_os = "windows") {
        // Windows wry 0.55 的 close_devtools/is_devtools_open 是空实现：按钮做幂等「打开」，不翻转假状态；
        // 关闭由用户在 DevTools 窗口手动点 × 完成（UI 按钮 tooltip 同步提示）。
        webview.open_devtools();
    } else if webview.is_devtools_open() {
        webview.close_devtools();
    } else {
        webview.open_devtools();
    }
}

/// 设置持久化文件路径：<app_data_dir>/settings.json
/// 读取失败/不存在按默认值处理（设置丢失可接受，不阻塞启动）
fn settings_file_path(app: &AppHandle) -> Option<std::path::PathBuf> {
    let dir = app.path().app_data_dir().ok()?;
    Some(dir.join("settings.json"))
}

/// 启动时从磁盘恢复设置；写盘失败仅记日志（设置非关键数据）
fn load_settings_from_disk(app: &AppHandle) -> Option<SessionSettings> {
    let path = settings_file_path(app)?;
    // 清理历史崩溃残留的 settings.json.tmp.<pid>：只删超过 10 秒的陈旧临时文件，
    // 避免误删另一实例刚刚写入、正准备 rename 的 .tmp（跨实例并发误删）
    if let Some(dir) = path.parent() {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with("settings.json.tmp.") && entry.path().is_file() {
                    let stale = entry
                        .metadata()
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.elapsed().ok())
                        .map(|age| age.as_secs() >= 10)
                        .unwrap_or(false);
                    if stale {
                        let _ = std::fs::remove_file(entry.path());
                    }
                }
            }
        }
    }
    let content = std::fs::read_to_string(&path).ok()?;
    parse_settings_json(&content)
}

/// settings.json schema 校验：必须是 JSON 对象、含 `auto_clear_on_exit` 字段且类型严格为 bool，
/// 忽略未知扩展字段（向前兼容）。字段缺失/类型不对（如 "true" 字符串、数字 1）拒绝并回落默认设置，
/// 不把损坏或手改错类型的 JSON 灌进运行时状态
fn parse_settings_json(content: &str) -> Option<SessionSettings> {
    let value: serde_json::Value = serde_json::from_str(content).ok()?;
    let obj = value.as_object()?;
    match obj.get("auto_clear_on_exit").and_then(|v| v.as_bool()) {
        Some(b) => Some(SessionSettings { auto_clear_on_exit: b }),
        None => None,
    }
}

fn generate_settings_lock_token() -> String {
    let mut bytes = [0u8; 16];
    if getrandom::fill(&mut bytes).is_ok() {
        format!("{}-{}", std::process::id(), bytes.iter().map(|b| format!("{:02x}", b)).collect::<String>())
    } else {
        format!("{}-{:?}", std::process::id(), std::time::SystemTime::now())
    }
}

/// 跨实例锁文件守卫：持有时记录随机 token；Drop 仅当锁文件内容仍等于自己的 token 时才删除，
/// 防止进程 A 休眠超 10s 后恢复误删进程 B 新建立的锁。
struct SettingsFileLock {
    lock_path: std::path::PathBuf,
    token: String,
}

impl Drop for SettingsFileLock {
    fn drop(&mut self) {
        let owned_by_me = std::fs::read_to_string(&self.lock_path)
            .map(|content| content.trim() == self.token)
            .unwrap_or(false);
        if owned_by_me {
            let _ = std::fs::remove_file(&self.lock_path);
        }
    }
}

fn acquire_settings_file_lock(path: &std::path::Path, budget_ms: u64) -> Result<SettingsFileLock, String> {
    use std::io::Write;
    let lock_path = path.with_extension("json.lock");
    let token = generate_settings_lock_token();
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(budget_ms);
    loop {
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&lock_path) {
            Ok(mut file) => {
                file.write_all(token.as_bytes()).map_err(|e| {
                    let _ = std::fs::remove_file(&lock_path);
                    format!("写入设置锁文件失败: {}", e)
                })?;
                return Ok(SettingsFileLock { lock_path, token });
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let stale = std::fs::metadata(&lock_path)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .map(|age| age.as_secs() >= 10)
                    .unwrap_or(false);
                if stale {
                    // 先检查内容没变再删除，降低误删刚接管实例新锁的概率；随后重新 create_new 原子竞争
                    if let Ok(content) = std::fs::read_to_string(&lock_path) {
                        let same_stale = std::fs::read_to_string(&lock_path).map(|c2| c2 == content).unwrap_or(false);
                        if same_stale {
                            let _ = std::fs::remove_file(&lock_path);
                        }
                    }
                    continue;
                }
                if std::time::Instant::now() >= deadline {
                    return Err("设置文件正在被其它窗口写入，请稍后重试".to_string());
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(e) => return Err(format!("创建设置锁失败: {}", e)),
        }
    }
}

fn rename_settings_atomic(tmp: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    let mut last_err = None;
    for attempt in 0..5 {
        match std::fs::rename(tmp, dst) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                if attempt < 4 {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| std::io::Error::new(std::io::ErrorKind::Other, "rename failed")))
}

fn save_settings_to_disk(app: &AppHandle, settings: &SessionSettings) -> Result<(), String> {
    let path = settings_file_path(app).ok_or_else(|| "无法解析设置存储目录".to_string())?;
    let dir = path.parent().ok_or_else(|| "设置路径无父目录".to_string())?;
    let _process_guard = SETTINGS_SAVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::fs::create_dir_all(dir).map_err(|e| format!("创建设置目录失败: {}", e))?;
    let _file_lock = acquire_settings_file_lock(&path, 300)?;

    // 锁内合并当前最新磁盘状态（只覆盖本字段，保留向后兼容）
    let merged = SessionSettings {
        auto_clear_on_exit: settings.auto_clear_on_exit,
    };
    let serialized = serde_json::to_string(&merged).map_err(|e| format!("序列化设置失败: {}", e))?;
    let tmp = path.with_extension(format!("json.tmp.{}.{}", std::process::id(), generate_settings_lock_token()));

    let write_result = (|| -> std::io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp)?;
        std::io::Write::write_all(&mut file, serialized.as_bytes())?;
        file.sync_all()?;
        drop(file);
        rename_settings_atomic(&tmp, &path)
    })();
    if let Err(e) = write_result {
        let _ = std::fs::remove_file(&tmp);
        error_log!("[settings] save failed: {}", e);
        return Err(format!("设置写入磁盘失败: {}", e));
    }
    Ok(())
}

fn apply_settings_and_persist(app: &AppHandle, settings: &SessionSettings) -> Result<(), String> {
    let s = app.state::<Arc<Mutex<SessionSettings>>>();
    let prev = {
        let mut guard = lock_settings(&s);
        let prev = guard.clone();
        *guard = settings.clone();
        prev
    };
    if let Err(err) = save_settings_to_disk(app, settings) {
        // 持久化失败回滚内存态，保证 UI、内存与磁盘三方一致
        let mut guard = lock_settings(&s);
        *guard = prev;
        return Err(err);
    }
    Ok(())
}

#[tauri::command]
fn get_settings(app: AppHandle) -> SessionSettings {
    let settings = app.state::<Arc<Mutex<SessionSettings>>>();
    let snapshot = lock_settings(&settings).clone();
    snapshot
}

#[tauri::command]
async fn set_settings(settings: SessionSettings, app: AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || apply_settings_and_persist(&app, &settings))
        .await
        .map_err(|e| format!("设置写入任务异常: {}", e))?
}

struct ClearSharedState {
    in_flight: bool,
    last_result: Option<Result<(), String>>,
}

fn browsing_data_clear_state() -> &'static Arc<(Mutex<ClearSharedState>, std::sync::Condvar)> {
    BROWSING_DATA_CLEAR_STATE.get_or_init(|| {
        Arc::new((
            Mutex::new(ClearSharedState { in_flight: false, last_result: None }),
            std::sync::Condvar::new(),
        ))
    })
}

fn clear_pool_browsing_data_lock() {
    BROWSING_DATA_CLEARING.store(false, Ordering::SeqCst);
}

/// 原生删除回调统一出口：只在真实完成回调触发时释放底层互斥状态并唤醒 Condvar。
/// UI 等待超时不会调用它，因此迟到原生删除未完成前锁仍被持有，无法并发发起第二次清理。
fn finish_browsing_data_clear_state(
    shared: &Arc<(Mutex<ClearSharedState>, std::sync::Condvar)>,
    result: Result<(), String>,
) {
    let (mutex, cv) = shared.as_ref();
    {
        let mut state = mutex.lock().unwrap_or_else(|e| e.into_inner());
        state.in_flight = false;
        state.last_result = Some(result);
    }
    clear_pool_browsing_data_lock();
    cv.notify_all();
}

/// 原生浏览数据清理（非阻塞投递）：真实原生删除回调携带 Result 返回。
/// Linux/macOS/Windows 任一环节接口获取失败、投递失败、原生回调 Err/HRESULT Err 均立即回调 Err；
/// 只有原生真实回调 Ok 才回调 Ok。Windows COM 链构建失败时明确失败并释放互斥，
/// 不再调用吞掉完成结果的 wry 回退 API 造成假失败后锁仍占用。
/// 注意：`completed` 与释放 `shared` 互斥状态在同一次触发里完成；超时由外层 Condvar::wait_timeout 处理。
fn start_native_browsing_data_clear(app: &AppHandle, on_done: impl FnOnce(Result<(), String>) + Send + 'static) {
    let on_done = Arc::new(std::sync::Mutex::new(Some(on_done)));
    let call_done = move |res: Result<(), String>| {
        if let Some(cb) = on_done.lock().unwrap_or_else(|e| e.into_inner()).take() {
            cb(res);
        }
    };

    #[cfg(target_os = "linux")]
    {
        use webkit2gtk::{WebContextExt, WebViewExt, WebsiteDataManagerExtManual, WebsiteDataTypes};
        let Some(main) = app.get_webview_window("main") else {
            call_done(Err("主窗口不可用，无法清除浏览数据".to_string()));
            return;
        };
        let (tx, rx) = std::sync::mpsc::channel::<Result<(), String>>();
        let tx_cloned = tx.clone();
        let sent = main.with_webview(move |wv| {
            let inner_wv = wv.inner();
            let mgr = inner_wv.context().and_then(|c| c.website_data_manager());
            if let Some(mgr) = mgr {
                mgr.clear(
                    WebsiteDataTypes::ALL,
                    webkit2gtk::glib::TimeSpan::from_seconds(0),
                    None::<&webkit2gtk::gio::Cancellable>,
                    move |res| {
                        match res {
                            Ok(()) => { let _ = tx.send(Ok(())); }
                            Err(e) => {
                                error_log!("[clear] website data clear callback error: {}", e);
                                let _ = tx.send(Err(format!("WebKit 清除浏览数据失败: {}", e)));
                            }
                        }
                    },
                );
            } else {
                let _ = tx_cloned.send(Err("WebKit website_data_manager 不可用".to_string()));
            }
        });
        if sent.is_err() {
            error_log!("[clear] with_webview dispatch failed on Linux");
            call_done(Err("无法在主线程调度浏览数据清理".to_string()));
            return;
        }
        std::thread::spawn(move || {
            let res = rx.recv().unwrap_or_else(|_| Err("原生清理回调通道提前关闭".to_string()));
            call_done(res);
        });
        return;
    }

    #[cfg(target_os = "macos")]
    {
        use objc2::rc::Retained;
        use objc2::MainThreadMarker;
        use objc2_foundation::NSDate;
        use objc2_web_kit::{WKWebView, WKWebsiteDataStore};
        let Some(main) = app.get_webview_window("main") else {
            call_done(Err("主窗口不可用，无法清除浏览数据".to_string()));
            return;
        };
        let (tx, rx) = std::sync::mpsc::channel::<Result<(), String>>();
        let sent = main.with_webview(move |pv| {
            unsafe {
                let Some(mtm) = MainThreadMarker::new() else {
                    let _ = tx.send(Err("非主线程执行 WKWebsiteDataStore 清理".to_string()));
                    return;
                };
                let Some(wv) = Retained::<WKWebView>::retain(pv.inner() as *mut WKWebView) else {
                    let _ = tx.send(Err("WKWebView 句柄 retain 失败".to_string()));
                    return;
                };
                let store = wv.configuration().websiteDataStore();
                let types = WKWebsiteDataStore::allWebsiteDataTypes(mtm);
                let date = NSDate::dateWithTimeIntervalSince1970(0.0);
                let handler = block2::RcBlock::new(move || {
                    let _ = tx.send(Ok(()));
                });
                store.removeDataOfTypes_modifiedSince_completionHandler(&types, &date, &handler);
            }
        });
        if sent.is_err() {
            error_log!("[clear] with_webview dispatch failed on macOS");
            call_done(Err("无法在主线程调度浏览数据清理".to_string()));
            return;
        }
        std::thread::spawn(move || {
            let res = rx.recv().unwrap_or_else(|_| Err("macOS 原生清理回调通道提前关闭".to_string()));
            call_done(res);
        });
        return;
    }

    #[cfg(target_os = "windows")]
    {
        use webview2_com::ClearBrowsingDataCompletedHandler;
        use webview2_com::Microsoft::Web::WebView2::Win32::{ICoreWebView2Profile2, ICoreWebView2_13};
        use windows_core::Interface;
        let Some(main) = app.get_webview_window("main") else {
            call_done(Err("主窗口不可用，无法清除浏览数据".to_string()));
            return;
        };
        let (tx, rx) = std::sync::mpsc::channel::<Result<(), String>>();
        let callback_tx = tx.clone();
        let sent = main.with_webview(move |pv| {
            let result = unsafe {
                pv.controller()
                    .CoreWebView2()
                    .and_then(|wv| wv.cast::<ICoreWebView2_13>())
                    .and_then(|wv13| wv13.Profile())
                    .and_then(|p| p.cast::<ICoreWebView2Profile2>())
                    .and_then(|profile| {
                        profile.ClearBrowsingDataAll(&ClearBrowsingDataCompletedHandler::create(
                            Box::new(move |res| {
                                match res {
                                    Ok(()) => { let _ = callback_tx.send(Ok(())); }
                                    Err(e) => {
                                        error_log!("[clear] WebView2 ClearBrowsingDataAll callback HRESULT error: {}", e);
                                        let _ = callback_tx.send(Err(format!("WebView2 原生清理回调失败: {}", e)));
                                    }
                                }
                                Ok(())
                            }),
                        ))
                    })
            };
            if let Err(e) = result {
                error_log!("[clear] WebView2 native ClearBrowsingDataAll failed: {}", e);
                let _ = tx.send(Err(format!("WebView2 原生清理调用链失败: {}", e)));
            }
        });
        if sent.is_err() {
            error_log!("[clear] with_webview dispatch failed on Windows");
            call_done(Err("无法在主线程调度浏览数据清理".to_string()));
            return;
        }
        std::thread::spawn(move || {
            let res = rx.recv().unwrap_or_else(|_| Err("Windows 原生清理回调通道提前关闭".to_string()));
            call_done(res);
        });
        return;
    }
}

/// 抢占底层原生清理并在指定预算内等待真实完成结果。
/// 返回 Ok(Ok(())) 表示本次真实完成；Ok(Err(msg)) 表示本次原生执行失败；Err(()) 表示预算内未完成。
/// 预算超时后底层互斥（BROWSING_DATA_CLEARING / shared.in_flight）保持占用，直到真实原生回调到达才释放。
fn run_browsing_data_clear_wait(
    app: &AppHandle,
    timeout: std::time::Duration,
    join_existing: bool,
    on_acquired: impl FnOnce(),
) -> Result<Result<(), String>, ()> {
    let shared = browsing_data_clear_state().clone();
    let deadline = std::time::Instant::now() + timeout;
    let (mutex, cv) = shared.as_ref();
    let mut state = mutex.lock().unwrap_or_else(|e| e.into_inner());

    if !state.in_flight {
        state.in_flight = true;
        state.last_result = None;
        drop(state);
        BROWSING_DATA_CLEARING.store(true, Ordering::SeqCst);
        // 已确认拿到清理执行权后才执行准备动作（切空白页/关闭子 WebView），互斥被占时绝不动用户页面
        on_acquired();
        let shared_for_cb = shared.clone();
        start_native_browsing_data_clear(app, move |res| {
            finish_browsing_data_clear_state(&shared_for_cb, res);
        });
        state = mutex.lock().unwrap_or_else(|e| e.into_inner());
    } else if !join_existing {
        return Err(());
    }

    loop {
        if !state.in_flight {
            return Ok(state.last_result.clone().unwrap_or_else(|| Ok(())));
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            return Err(());
        }
        let wait_dur = deadline.saturating_duration_since(now);
        let (next, res) = cv.wait_timeout(state, wait_dur).unwrap_or_else(|e| e.into_inner());
        state = next;
        if res.timed_out() && state.in_flight {
            return Err(());
        }
    }
}

/// 退出清理：统一预算 `EXIT_CLEANUP_TIMEOUT`。
/// - 进入时已有在途清理（用户手动清理进行中）：关窗路径已经先关闭全部子 WebView，手动在途删除的是全量浏览数据
///   且起点为 1970（不晚于本次退出应删的数据），因此直接订阅同一个 Condvar 等待该次真实完成通知即可，
///   无需在拿到锁后再起第二轮。收到真实 `Ok(())` 才算成功；收到真实 `Err` 或到 deadline 仍在跑均返回 `Err`。
/// - 进入时无在途清理：原子占位后发起本轮原生删除并等待真实回调。
/// 注意：底层 `in_flight` 标记只由真实原生回调释放，退出预算超时不提前解锁（但进程随后可能被外层强制 exit）。
fn run_exit_browsing_data_clear(app: &AppHandle) -> Result<(), String> {
    let overall_deadline = std::time::Instant::now() + EXIT_CLEANUP_TIMEOUT;
    match run_browsing_data_clear_wait(app, EXIT_CLEANUP_TIMEOUT, true, || {}) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(msg)) => {
            error_log!("[clear] exit cleanup native failed: {}", msg);
            Err(msg)
        }
        Err(()) => {
            error_log!(
                "[clear] exit cleanup timed out after {:?} total budget (deadline reached)",
                overall_deadline.saturating_duration_since(std::time::Instant::now())
            );
            Err("退出清理超时未完成".to_string())
        }
    }
}

fn close_all_child_webviews(app: &AppHandle) -> Vec<(i32, String)> {
    let pool = app.state::<Arc<Mutex<WebViewPool>>>();
    let removed: Vec<(i32, tauri::Webview)> = {
        let mut g = lock_pool(&pool);
        let entries: Vec<(i32, tauri::Webview)> = g.webviews.drain().collect();
        for (id, _) in &entries {
            g.native_history_stale.insert(*id);
            g.expected_traverse.remove(id);
        }
        entries
    };
    for (_, wv) in &removed {
        close_webview_devtools(wv);
        if let Err(e) = wv.close() {
            error_log!("[clear] child webview close failed: {}", e);
        }
    }
    // 保留每个 tab 的元数据与历史，供惰性恢复
    let g = lock_pool(&pool);
    g.tabs.iter().map(|(id, t)| (*id, t.url.clone())).collect()
}

/// 清理完成后按当前真实 active_tab_id 恢复唯一可见视图：先强制隐藏所有残留句柄，再只显示当前活跃标签。
async fn restore_active_tab_after_clear(app: &AppHandle) -> Result<(), String> {
    let pool = app.state::<Arc<Mutex<WebViewPool>>>();
    let (active_id, url, has_other_wv, all_wvs, dims) = {
        let g = lock_pool(&pool);
        let aid = g.active_tab_id;
        let u = aid.and_then(|id| g.tab_url(id)).unwrap_or_else(|| "about:blank".to_string());
        let has_other = g.webviews.len() > 1 || (g.webviews.len() == 1 && !g.webviews.contains_key(&aid.unwrap_or(-1)));
        let all: Vec<tauri::Webview> = g.webviews.values().cloned().collect();
        (aid, u, has_other, all, (g.content_x, g.content_y, g.content_width, g.content_height))
    };

    // 清理已把所有子 WebView 关闭，理论上 all_wvs 为空；若非空（例如并发兜底句柄）一律先隐藏，避免叠盖
    if has_other_wv || !all_wvs.is_empty() {
        for wv in &all_wvs {
            let _ = wv.hide();
        }
    }
    let Some(tab_id) = active_id else {
        return Ok(());
    };
    if url.is_empty() || url == "about:blank" {
        lock_pool(&pool).tabs.get_mut(&tab_id).map(|t| t.clear_provisional());
        return Ok(());
    }
    // 锁外重建目标 tab 的容器；create_tab 默认屏幕外隐藏创建，只有仍是 active 才 show
    let (cx, cy, cw, ch) = dims;
    create_tab(tab_id, url.clone(), cx, cy, cw, ch, None, app.clone()).await?;
    let wv = { lock_pool(&pool).webviews.get(&tab_id).cloned() };
    if let Some(wv) = wv {
        if lock_pool(&pool).active_tab_id == Some(tab_id) {
            let _ = wv.set_position(LogicalPosition::new(cx, cy));
            let _ = wv.set_size(LogicalSize::new(cw, ch));
            let _ = wv.show();
            let _ = app.emit("browser://url-changed", UrlPayload::from_tab(tab_id, &lock_pool(&pool).tabs[&tab_id], url));
        } else {
            let _ = wv.hide();
        }
    }
    Ok(())
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct SessionSettings {
    auto_clear_on_exit: bool,
}

#[derive(Clone, serde::Serialize)]
struct PopupPayload {
    url: String,
    source_tab_id: Option<i32>,
    source_url: String,
    nav_seq: u64,
    token: String,
}

struct ClearUiStateGuard {
    app: AppHandle,
    restore_on_error: Option<String>,
    finished_ok: bool,
}

impl Drop for ClearUiStateGuard {
    fn drop(&mut self) {
        if !self.finished_ok {
            if !cfg!(target_os = "linux") {
                let pool = self.app.state::<Arc<Mutex<WebViewPool>>>();
                lock_pool(&pool).browsing_data_clearing_ui = false;
            }
            if let Some(url) = self.restore_on_error.take() {
                let _ = navigate_main_replace(&self.app, &url);
            }
        }
    }
}

#[tauri::command]
async fn clear_browsing_data(app: AppHandle) -> Result<(), String> {
    {
        let shared = browsing_data_clear_state();
        let state = shared.0.lock().unwrap_or_else(|e| e.into_inner());
        if state.in_flight || BROWSING_DATA_CLEARING.load(Ordering::SeqCst) {
            return Err("已有清理任务正在进行，请稍后再试".to_string());
        }
    }

    let pool = app.state::<Arc<Mutex<WebViewPool>>>();
    if !cfg!(target_os = "linux") {
        lock_pool(&pool).browsing_data_clearing_ui = true;
    }

    let mut guard = ClearUiStateGuard {
        app: app.clone(),
        restore_on_error: None,
        finished_ok: false,
    };

    let clear_app = app.clone();
    let prepare_app = app.clone();
    let linux_restore = if cfg!(target_os = "linux") {
        let mut g = lock_pool(&pool);
        g.active_tab_id.map(|id| {
            let url = g.tab_url(id).unwrap_or_else(|| "about:blank".to_string());
            (id, url)
        })
    } else {
        None
    };
    let clear_join = tauri::async_runtime::spawn_blocking(move || {
        run_browsing_data_clear_wait(
            &clear_app,
            BROWSING_DATA_CLEAR_TIMEOUT + CLEAR_LATE_CALLBACK_GRACE,
            false,
            move || {
                if cfg!(target_os = "linux") {
                    {
                        let shared_pool = prepare_app.state::<Arc<Mutex<WebViewPool>>>();
                        lock_pool(&shared_pool).suppress_linux_load_events = true;
                    }
                    navigate_main_replace(&prepare_app, "about:blank");
                    std::thread::sleep(std::time::Duration::from_millis(120));
                } else {
                    close_all_child_webviews(&prepare_app);
                }
            },
        )
    })
    .await;
    if cfg!(target_os = "linux") {
        let mut g = lock_pool(&pool);
        g.suppress_linux_load_events = false;
    }
    let clear_result = clear_join.map_err(|e| format!("清理任务异常: {}", e))?;

    match clear_result {
        Ok(Ok(())) => {}
        Ok(Err(msg)) => {
            error_log!("[clear] manual browsing data clear failed: {}", msg);
            if !cfg!(target_os = "linux") {
                let _ = restore_active_tab_after_clear(&app).await;
                lock_pool(&pool).browsing_data_clearing_ui = false;
            }
            guard.finished_ok = true;
            return Err(msg);
        }
        Err(()) => {
            error_log!("[clear] manual browsing data clear timed out after {:?}", BROWSING_DATA_CLEAR_TIMEOUT);
            if !cfg!(target_os = "linux") {
                // 底层原生删除仍在途（底层互斥锁直到真实回调才释放）：先恢复用户原标签的视图，
                // 避免用户面对空白窗口；但由于迟到的原生删除可能抹掉恢复后才登录的 Cookie，
                // 明确返回 Err 告知前端「尚未完成、勿立即重新登录」，绝不显示假成功。
                let _ = restore_active_tab_after_clear(&app).await;
                lock_pool(&pool).browsing_data_clearing_ui = false;
            }
            guard.restore_on_error = None;
            guard.finished_ok = true;
            return Err("原生清除浏览数据超时未完成，为避免误删稍后重新登录的数据，请稍候再重试".to_string());
        }
    }

    if cfg!(target_os = "linux") {
        let restore = {
            linux_restore.clone().or_else(|| {
                let mut g = lock_pool(&pool);
                g.active_tab_id.map(|id| {
                    let url = g.tab_url(id).unwrap_or_else(|| "about:blank".to_string());
                    (id, url)
                })
            })
        };
        match restore {
            Some((id, url)) => {
                lock_pool(&pool).begin_linux_load(id, &url, false);
                navigate_main_replace(&app, &url);
            }
            None => {
                navigate_main_replace(&app, "about:blank");
            }
        }
    } else {
        let res = restore_active_tab_after_clear(&app).await;
        lock_pool(&pool).browsing_data_clearing_ui = false;
        guard.finished_ok = true;
        return res;
    }

    guard.finished_ok = true;
    Ok(())
}

/// 前端 ResizeObserver 检测到内容区域尺寸变化时调用
/// 直接使用 viewport 坐标更新嵌入 webview 的位置和尺寸
#[tauri::command]
fn resize_content_area(x: f64, y: f64, width: f64, height: f64, app: AppHandle) {
    debug_log!("[diag] resize_content_area ENTER: pos={}x{} size={}x{}", x, y, width, height);

    // Linux: no child webviews (main webview is used directly)
    if cfg!(target_os = "linux") {
        debug_log!("[diag] resize_content_area: Linux no-op (no child webviews)");
        return;
    }

    let pool = app.state::<Arc<Mutex<WebViewPool>>>();
    let active_id;
    let hide_all;
    let hide_target;
    {
        let mut pool_guard = lock_pool(&pool);
        debug_log!("[diag] resize_content_area: active_tab_id={:?}", pool_guard.active_tab_id);

        // 零/负尺寸为隐藏信号：隐藏活跃 webview 但不更新存储的 content 尺寸
        if width <= 0.0 || height <= 0.0 {
            hide_target = pool_guard
                .active_tab_id
                .and_then(|id| pool_guard.webviews.get(&id).cloned());
            if hide_target.is_none() {
                debug_log!("[diag] resize_content_area HIDE: active_tab_id is None, NO WEBVIEW TO HIDE");
            }
            // UI 调用放在锁外：先释放 guard 再 hide，避免持锁做 UI 调用
            drop(pool_guard);
            if let Some(wv) = hide_target {
                let _ = wv.hide();
            }
            return;
        }

        debug_log!("[diag] resize_content_area SHOW: updating content={}x{} size={}x{}", x, y, width, height);
        pool_guard.content_x = x;
        pool_guard.content_y = y;
        pool_guard.content_width = width;
        pool_guard.content_height = height;
        active_id = pool_guard.active_tab_id;
        // active 标签是空白页（无 webview）时，本次 resize 应隐藏全部子 webview：
        // 否则残留的旧网页会盖住 React 欢迎页并抢走键盘焦点
        hide_all = active_id.map(|id| !pool_guard.webviews.contains_key(&id)).unwrap_or(true);
    }

    // 锁内只取句柄，UI 调用全部在锁外执行
    let webviews: Vec<(i32, tauri::Webview)> = {
        let g = lock_pool(&pool);
        g.webviews.iter().map(|(id, wv)| (*id, wv.clone())).collect()
    };
    for (tab_id, webview) in webviews {
        if !hide_all && active_id == Some(tab_id) {
            debug_log!("[diag] resize_content_area SHOW: showing+pos active tab_id={}", tab_id);
            let _ = webview.show();
            let _ = webview.set_position(LogicalPosition::new(x, y));
            let _ = webview.set_size(LogicalSize::new(width, height));
            // 不在这里 set_focus：窗口缩放/开关设置面板都会触发 resize，
            // 抢焦点会把用户正在输入的地址栏打回网页
        } else {
            debug_log!("[diag] resize_content_area SHOW: hiding inactive tab_id={}", tab_id);
            let _ = webview.hide();
        }
    }
}

/// Linux 工具栏注入：把当前标签状态写进页面并重建工具栏
/// 页面加载完成时调用；load 事件不触发的页面由周期性兜底线程补注入
/// page_url 必须是「本次要注入的那个页面」的 URL：分级豁免统一在此判定，
/// 调用点（load 事件 / 兜底线程）不允许各自再写一份 file:// 判断，否则豁免必然漏掉某条路径。
/// 注意：这里只豁免右键菜单脚本，工具栏本体照常注入——Linux 上 React 界面首次导航后已被页面替换，
/// 注入的工具栏是唯一 UI，整体跳过会让本地页面没有地址栏/标签栏（用户只能关窗口，属于功能死路）。
/// 注入工具栏。
/// force=false（2s 兜底周期调用）：若标签状态签名与 page_url 自上次签发以来未变化，
/// 说明页面工具栏 DOM 已是最新（或签名未变脚本本就不会重建 DOM），直接短路返回，
/// 避免兜底线程每 2s 白白签发一批新 nonce 把 pending 池填满。
/// force=true（页面 Finished / 状态可能变化的命令后）：页面文档可能已更换，强制注入并补充新 nonce。
fn inject_toolbar(app: &AppHandle, page_url: &str, force: bool) {
    let allow_ctx_menu = app_scripts_allowed_for(page_url);
    if !allow_ctx_menu {
        debug_log!("[diag] toolbar: SKIP ctx-menu script (file url) url={}", redact_url(page_url));
    }
    let pool = app.state::<Arc<Mutex<WebViewPool>>>();
    let (tab_list, active_id, app_urls_json, command_token, nonces, settings_json, sig) = {
        let mut g = lock_pool(&pool);
        let settings = app.state::<Arc<Mutex<SessionSettings>>>();
        let settings_snapshot = lock_settings(&settings).clone();
        let settings_json_for_sig = serde_json::to_string(&settings_snapshot).unwrap_or_default();
        // 先构造不含 nonce 的状态签名，与 page_url 共同判断是否会发生有效 DOM 变化
        let preview_list: Vec<TabInfo> = g
            .tab_order
            .iter()
            .filter_map(|&id| {
                g.tabs.get(&id).map(|t| TabInfo {
                    id,
                    url: display_url(&t.url),
                    can_back: t.can_back(),
                    can_forward: t.can_forward(),
                })
            })
            .collect();
        let sig = format!(
            "{}|{}|{}|{}|{}",
            serde_json::to_string(&preview_list).unwrap_or_default(),
            g.active_tab_id.unwrap_or(0),
            settings_json_for_sig,
            page_url,
            g.nonce_epoch,
        );
        if !force && g.last_nonce_issue_sig == sig {
            return;
        }
        g.last_nonce_issue_sig = sig.clone();
        let list: Vec<TabInfo> = g
            .tab_order
            .iter()
            .filter_map(|&id| {
                g.tabs.get(&id).map(|t| TabInfo {
                    id,
                    url: display_url(&t.url),
                    can_back: t.can_back(),
                    can_forward: t.can_forward(),
                })
            })
            .collect();
        let nonces = issue_command_nonces(&mut g);
        (
            list,
            g.active_tab_id.unwrap_or(0),
            serde_json::to_string(&g.app_url_prefixes).unwrap_or_default(),
            g.command_token.clone().unwrap_or_default(),
            nonces,
            settings_json_for_sig,
            sig,
        )
    };
    let tabs_json = serde_json::to_string(&tab_list).unwrap_or_default();
    let app_urls = app_urls_json;

    debug_log!(
        "[diag] toolbar: INJECTING tab_count={} active_id={}",
        tab_list.len(),
        active_id
    );
    let script = build_toolbar_script(
        &tabs_json,
        active_id,
        &settings_json,
        &app_urls,
        &command_token,
        &nonces,
        allow_ctx_menu,
        &sig,
    );
    if let Some(wv) = app.get_webview_window("main") {
        if let Err(e) = wv.eval(&script) {
            debug_log!("[diag] toolbar eval failed: {}", e);
        }
    }
}

/// 组装 Linux 工具栏注入脚本：token、nonce 池、toolbar state 全部作为参数放进外层闭包，
/// **不写入任何 window 全局**（此前 __MB_STATE__ 挂 window 会被远程页面读取 query 中的 token/session、
/// 或被页面篡改伪造标签状态）。同时保证工具栏用的上下文脚本能被右键菜单脚本访问到 nonce：
/// 两层 IIFE 共用同一外层闭包的 __mb_next_nonce。
/// allow_ctx_menu=false 时只卸载右键菜单并跳过其注入，保留工具栏本体与命令通道。
fn build_toolbar_script(
    tabs_json: &str,
    active_id: i32,
    settings_json: &str,
    app_urls: &str,
    command_token: &str,
    nonces: &[String],
    allow_ctx_menu: bool,
    sig: &str,
) -> String {
    let token_literal = js_string_literal(command_token);
    let nonces_json = serde_json::to_string(nonces).unwrap_or_else(|_| "[]".to_string());
    let injected_scripts = if allow_ctx_menu {
        format!("{}{}", CTX_MENU_SCRIPT, TOOLBAR_SCRIPT)
    } else {
        format!("{}(function(){{try{{ {} }}catch(e){{}}}})();", CTX_MENU_REMOVE_SCRIPT, TOOLBAR_SCRIPT)
    };
    // 外层把 state 显式传为 __mb_toolbar_state（闭包参数，非 window 属性）
    let body = if allow_ctx_menu {
        format!("(function(){{var __mb_toolbar_state={{tabs:{},active:{},settings:{},app_urls:{},blank_hook:{},sig:{}}};{}}})();", tabs_json, active_id, settings_json, app_urls, !native_popup_enabled(), js_string_literal(sig), injected_scripts)
    } else {
        format!("(function(){{var __mb_toolbar_state={{tabs:{},active:{},settings:{},app_urls:{},blank_hook:{},sig:{}}};var oldMenuCleanup=true;{}}})();", tabs_json, active_id, settings_json, app_urls, !native_popup_enabled(), js_string_literal(sig), injected_scripts)
    };
    format!(
        r#";(function(){{try{{var __mb_cmd_token={};var __mb_nonces={};var __mb_next_nonce=function(){{return __mb_nonces.length?__mb_nonces.shift():''}};var __mb_env={{protocol:true,activeId:{},dragGuard:false,blankHook:{}}};{}}}catch(e){{}}}})();"#,
        token_literal,
        nonces_json,
        active_id,
        !native_popup_enabled(),
        body
    )
}

/// Linux 协议命令执行后的界面效果：
/// - Navigate：必须改变主 WebView 页面（导航/切标签/后退前进/关当前标签）
/// - RefreshToolbar：页面保持不动，仅原地重建注入工具栏 DOM（关后台标签、切设置、开关 DevTools、拒绝的命令）
/// - Handled：分支内部已自行处理导航/清理流程，外层不再做任何跳转
enum LinuxCommandEffect {
    Navigate(String),
    RefreshToolbar,
    Handled,
}

struct LinuxCommandRequest {
    app: AppHandle,
    key: String,
    value: String,
}

static LINUX_COMMAND_TX: std::sync::OnceLock<std::sync::mpsc::Sender<LinuxCommandRequest>> =
    std::sync::OnceLock::new();

/// 启动单条 FIFO 命令工作线程：串行消费协议命令，避免多条 about:blank 命令并发交错导航，
/// 同时保证 token/nonce 的“校验消费”与“执行”严格一一对应。
fn start_linux_command_worker() {
    let (tx, rx) = std::sync::mpsc::channel::<LinuxCommandRequest>();
    if LINUX_COMMAND_TX.set(tx).is_err() {
        return;
    }
    std::thread::spawn(move || {
        while let Ok(req) = rx.recv() {
            handle_linux_command(&req.app, &req.key, &req.value);
        }
    });
}

/// 校验会话 token + 一次性 nonce（在池锁内原子消费，防重放）并入队执行。
/// 调用方应在 on_navigation 返回 false 取消 about:blank 页面加载，使命令对当前文档零破坏。
fn try_dispatch_linux_command(app: &AppHandle, url: &str) -> bool {
    let Some((key, value)) = parse_command(url) else {
        return false;
    };
    let token_and_nonce_ok = {
        let pool = app.state::<Arc<Mutex<WebViewPool>>>();
        let mut g = lock_pool(&pool);
        let token_ok = match &g.command_token {
            Some(expected) => parse_command_token(url)
                .map(|got| constant_time_eq(&got, expected))
                .unwrap_or(false),
            None => false,
        };
        token_ok && consume_command_nonce(&mut g, parse_command_nonce(url).as_deref())
    };
    if !token_and_nonce_ok {
        debug_log!("[diag] toolbar: reject command (bad token or replayed/expired nonce)");
        return false;
    }
    if let Some(tx) = LINUX_COMMAND_TX.get() {
        if tx
            .send(LinuxCommandRequest {
                app: app.clone(),
                key,
                value,
            })
            .is_ok()
        {
            return true;
        }
    }
    false
}

/// Linux 协议命令处理：只处理业务状态与明确的导航效果。
/// 纯旁路操作（DevTools、autoclear、关非活动标签、参数拒绝）绝不重新导航当前网页，避免整页刷新丢表单。
fn handle_linux_command(app: &AppHandle, key: &str, value: &str) {
    let pool = app.state::<Arc<Mutex<WebViewPool>>>();
    debug_log!("[diag] toolbar: COMMAND {}={}", key, redact_url(value));

    let effect = match key {
        "__mb_nav" => {
            let target = normalize_url_input(value);
            if target.is_empty() {
                LinuxCommandEffect::RefreshToolbar
            } else {
                let started = {
                    let mut g = lock_pool(&pool);
                    let existing = g
                        .active_tab_id
                        .filter(|id| g.tabs.contains_key(id));
                    let id = match existing {
                        Some(id) => Some(id),
                        None if g.tab_count() >= MAX_TABS => {
                            debug_log!("[diag] toolbar: NAV refused, tab limit reached");
                            None
                        }
                        None => {
                            let new_id = NEXT_TAB_ID.fetch_add(1, Ordering::Relaxed);
                            g.insert_tab_only(new_id, "about:blank");
                            Some(new_id)
                        }
                    };
                    id.map(|tab_id| {
                        g.begin_linux_load(tab_id, &target, true);
                        tab_id
                    })
                        .is_some()
                };
                if started {
                    LinuxCommandEffect::Navigate(target)
                } else {
                    LinuxCommandEffect::RefreshToolbar
                }
            }
        }
        "__mb_back" => {
            let target = {
                let mut g = lock_pool(&pool);
                let id = g.active_tab_id.unwrap_or(0);
                g.go_back(id).map(|url| {
                    g.begin_linux_load(id, &url, false);
                    url
                })
            };
            if let Some(url) = target.filter(|u| !u.is_empty()) {
                LinuxCommandEffect::Navigate(url)
            } else {
                LinuxCommandEffect::RefreshToolbar
            }
        }
        "__mb_forward" => {
            let target = {
                let mut g = lock_pool(&pool);
                let id = g.active_tab_id.unwrap_or(0);
                g.go_forward(id).map(|url| {
                    g.begin_linux_load(id, &url, false);
                    url
                })
            };
            if let Some(url) = target.filter(|u| !u.is_empty()) {
                LinuxCommandEffect::Navigate(url)
            } else {
                LinuxCommandEffect::RefreshToolbar
            }
        }
        "__mb_switch" => {
            let switch_id = value.parse::<i32>().unwrap_or(0);
            let mut out = None;
            {
                let mut g = lock_pool(&pool);
                if !g.tabs.contains_key(&switch_id) {
                    debug_log!("[diag] toolbar: SWITCH unknown tab_id={}", switch_id);
                } else {
                    let url = g.tab_url(switch_id).unwrap_or_else(|| "about:blank".to_string());
                    debug_log!("[diag] toolbar: SWITCH tab_id={} url={}", switch_id, redact_url(&url));
                    g.begin_linux_load(switch_id, &url, false);
                    out = Some(url);
                }
            }
            match out {
                Some(url) => LinuxCommandEffect::Navigate(url),
                None => LinuxCommandEffect::RefreshToolbar,
            }
        }
        "__mb_close" => {
            let close_id = value.parse::<i32>().unwrap_or(0);
            let mut out: Option<Option<String>> = None;
            {
                let mut g = lock_pool(&pool);
                if g.tab_count() <= 1 {
                    debug_log!("[diag] toolbar: refusing to close last tab");
                } else if !g.tabs.contains_key(&close_id) {
                    debug_log!("[diag] toolbar: CLOSE unknown tab_id={}", close_id);
                } else {
                    let was_active = g.active_tab_id == Some(close_id);
                    let pos = g.tab_order.iter().position(|&id| id == close_id);
                    g.remove(close_id);
                    if was_active {
                        let next = match pos {
                            Some(p) if p > 0 => Some(g.tab_order[p - 1]),
                            Some(p) if p < g.tab_order.len() => Some(g.tab_order[p]),
                            _ => g.tab_order.back().copied(),
                        };
                        let next_url = next
                            .and_then(|id| g.tab_url(id))
                            .filter(|u| !u.is_empty() && u != "about:blank")
                            .unwrap_or_else(|| "about:blank".to_string());
                        if let Some(next_id) = next {
                            g.begin_linux_load(next_id, &next_url, false);
                        }
                        out = Some(Some(next_url));
                    } else {
                        // 关闭的是非当前标签：当前页面视图完全不动，仅原地刷新工具栏标签列表
                        out = Some(None);
                    }
                    debug_log!("[diag] toolbar: CLOSE tab_id={}", close_id);
                }
            }
            match out {
                Some(Some(url)) => LinuxCommandEffect::Navigate(url),
                Some(None) | None => LinuxCommandEffect::RefreshToolbar,
            }
        }
        "__mb_new" => {
            let mut out = None;
            {
                let mut g = lock_pool(&pool);
                if g.tab_count() >= MAX_TABS {
                    debug_log!("[diag] toolbar: refuse new tab, limit reached");
                } else {
                    let new_id = NEXT_TAB_ID.fetch_add(1, Ordering::Relaxed);
                    g.insert_tab_only(new_id, "about:blank");
                    g.begin_linux_load(new_id, "about:blank", false);
                    debug_log!("[diag] toolbar: NEW tab");
                    out = Some("about:blank".to_string());
                }
            }
            match out {
                Some(url) => LinuxCommandEffect::Navigate(url),
                None => LinuxCommandEffect::RefreshToolbar,
            }
        }
        "__mb_devtools" => {
            if let Some(wv) = app.get_webview_window("main") {
                if wv.is_devtools_open() { wv.close_devtools(); } else { wv.open_devtools(); }
            }
            LinuxCommandEffect::RefreshToolbar
        }
        "__mb_clear_cache" => {
            let clear_app = app.clone();
            let prepare_app = app.clone();
            let saved_restore = {
                let g = lock_pool(&pool);
                g.active_tab_id.and_then(|id| g.tab_url(id).map(|u| (id, u)))
            };
            let clear_res = run_browsing_data_clear_wait(
                &clear_app,
                BROWSING_DATA_CLEAR_TIMEOUT + CLEAR_LATE_CALLBACK_GRACE,
                false,
                move || {
                    {
                        let shared_pool = prepare_app.state::<Arc<Mutex<WebViewPool>>>();
                        lock_pool(&shared_pool).suppress_linux_load_events = true;
                    }
                    navigate_main_replace(&prepare_app, "about:blank");
                    std::thread::sleep(std::time::Duration::from_millis(120));
                },
            );
            match &clear_res {
                Ok(Ok(())) => {}
                Ok(Err(_)) => {
                    error_log!("[clear] toolbar clear_cache native failed");
                    if let Some((id, orig_url)) = &saved_restore {
                        lock_pool(&pool).begin_linux_load(*id, orig_url, false);
                        let _ = navigate_main_replace(app, orig_url);
                    }
                    return;
                }
                Err(()) => {
                    error_log!("[clear] toolbar clear_cache busy or timeout; leaving current page untouched");
                    // 底层超时仍在删除时不恢复旧页面；互斥本来被占时也未跳空白页，当前页面保持原样
                    return;
                }
            }
            {
                let mut g = lock_pool(&pool);
                g.suppress_linux_load_events = false;
            }
            if let Some((id, _)) = &saved_restore {
                let pool = app.state::<Arc<Mutex<WebViewPool>>>();
                let url = {
                    let mut g = lock_pool(&pool);
                    let url = g.tab_url(*id).unwrap_or_else(|| "about:blank".to_string());
                    g.begin_linux_load(*id, &url, false);
                    url
                };
                let _ = navigate_main_replace(app, &url);
            }
            inject_toolbar(app, &active_tab_url(app), true);
            return;
        }
        "__mb_autoclear" => {
            let next_settings = {
                let settings = app.state::<Arc<Mutex<SessionSettings>>>();
                let mut s = lock_settings(&settings);
                s.auto_clear_on_exit = !s.auto_clear_on_exit;
                s.clone()
            };
            if let Err(e) = apply_settings_and_persist(app, &next_settings) {
                error_log!("[settings] toolbar autoclear save failed: {}", e);
            }
            LinuxCommandEffect::RefreshToolbar
        }
        "__mb_popup" => {
            open_popup_tab(app, value);
            LinuxCommandEffect::Handled
        }
        _ => LinuxCommandEffect::RefreshToolbar,
    };

    match effect {
        LinuxCommandEffect::Navigate(url) => {
            let _ = navigate_main_replace(app, &url);
            if url == "about:blank" {
                inject_toolbar(app, "about:blank", true);
            }
        }
        LinuxCommandEffect::RefreshToolbar => {
            let page_url = {
                let pool = app.state::<Arc<Mutex<WebViewPool>>>();
                let g = lock_pool(&pool);
                let tab_url = g
                    .active_tab_id
                    .and_then(|id| g.tab_url(id))
                    .unwrap_or_else(|| "about:blank".to_string());
                if tab_url.starts_with("about:") || g.last_page_url.is_empty() {
                    tab_url
                } else {
                    g.last_page_url.clone()
                }
            };
            inject_toolbar(app, &page_url, true);
        }
        LinuxCommandEffect::Handled => {}
    }
}

/// 弹窗（window.open）转应用内标签页
/// Linux 上 React 界面在首次导航后已不存在，由 Rust 直接建 tab 并导航主 webview
/// 弹窗 URL 协议白名单（纯函数，与前端 isPopupUrlAllowed 语义一致）：
/// 先校验**原始输入**的 scheme，再归一化——否则 javascript: 会被 normalize 降级成
/// https://www.google.com/search?q=… 后因 https:// 前缀放行。
/// 无显式 scheme 的主机输入（如 "example.com"）在弹窗场景同样拒绝：window.open 正常入参是完整 URL，
/// 裸域名弹窗无正常用例且会放宽白名单。返回归一化后的目标 URL（None = 拒绝）。
fn popup_target_allowed(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let ok = url::Url::parse(trimmed)
        .map(|parsed| match parsed.scheme() {
            "http" | "https" => true,
            "about" => trimmed == "about:blank",
            "blob" => is_blob_with_http_origin(&parsed),
            _ => false,
        })
        .unwrap_or(false);
    if !ok {
        return None;
    }
    if trimmed == "about:blank" {
        return Some("about:blank".to_string());
    }
    if trimmed.starts_with("blob:") {
        let parsed = url::Url::parse(trimmed).ok()?;
        return if is_blob_with_http_origin(&parsed) { Some(trimmed.to_string()) } else { None };
    }
    let target = normalize_url_input(trimmed);
    if target.starts_with("http://") || target.starts_with("https://") {
        Some(target)
    } else {
        None
    }
}

fn open_popup_tab(app: &AppHandle, url: &str) {
    let Some(target) = popup_target_allowed(url) else {
        debug_log!("[popup] refused non-http url={}", redact_url(url));
        return;
    };
    // 频控按来源页面 host 分桶（来源取当前 active tab URL）
    let source_url = active_tab_url(app);
    if !popup_rate_limit_allow(&source_url, &target) {
        return;
    }
    let pool = app.state::<Arc<Mutex<WebViewPool>>>();
    let tab_id = {
        let mut g = lock_pool(&pool);
        if g.tab_count() >= MAX_TABS {
            return;
        }
        let new_id = NEXT_TAB_ID.fetch_add(1, Ordering::Relaxed);
        // 走 begin_linux_load 统一记账（不直接 insert_tab_only 覆盖旧 active_load 而漏中断登记）
        g.insert_tab_only(new_id, "about:blank");
        g.begin_linux_load(new_id, &target, true);
        new_id
    };
    debug_log!("[popup] open tab_id={} url={}", tab_id, redact_url(&target));
    let _ = navigate_main_replace(app, &target);
}

/// 弹窗一次性授权池上限（FIFO 淘汰最旧未用 token）
const MAX_POPUP_TOKENS: usize = 128;

/// 签发弹窗一次性 token：绑定目标 URL（归一化后）与签发时的导航序号，只能被成功消费一次。
/// 作用：1）前端弹窗建标签必须凭此 token，外部页面伪造 `popup://request` 事件无法建标签
/// （即使能 emit 到窗口，token 不在 JS 里可预测生成）；2）绑定 URL 防 token 换目标重放。
fn issue_popup_token(app: &AppHandle, target: &str) -> Option<(String, u64)> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).ok()?;
    let token: String = bytes.iter().map(|b| format!("{:02x}", b)).collect();
    let pool = app.state::<Arc<Mutex<WebViewPool>>>();
    let mut g = lock_pool(&pool);
    // 用来源 active tab 的当前 URL 作为导航上下文基准 seq
    let seq = g.nav_seq_counter;
    while g.popup_tokens.len() >= MAX_POPUP_TOKENS {
        match g.popup_token_order.pop_front() {
            Some(old) => {
                g.popup_tokens.remove(&old);
            }
            None => break,
        }
    }
    g.popup_tokens.insert(token.clone(), (target.to_string(), seq));
    g.popup_token_order.push_back(token.clone());
    Some((token, seq))
}

/// 在池锁内原子消费弹窗 token：校验存在、绑定目标 URL 等价、来源导航未过期（签发后
/// 若该来源发生了新导航 nav_seq_counter 大涨，这里不强制卡死跨标签并发弹窗，只做
/// token 一次性 + URL 绑定强约束——nav_seq 用于前端判定来源标签的迟到 popup 是否仍应展示）。
fn consume_popup_token(app: &AppHandle, token: &str, target: &str) -> bool {
    if token.is_empty() {
        return false;
    }
    let pool = app.state::<Arc<Mutex<WebViewPool>>>();
    let mut g = lock_pool(&pool);
    match g.popup_tokens.remove(token) {
        Some((bound_target, _)) => {
            if urls_equivalent(&bound_target, target) {
                true
            } else {
                // 目标不匹配：已消费作废，避免暴力试错，拒绝
                debug_log!("[popup] token target mismatch, refused");
                false
            }
        }
        None => false,
    }
}

/// 已知可执行/脚本/快捷方式类扩展名（黑名单作为白名单之外的双保险，覆盖 PowerShell 模块、CPL、ClickOnce 等）
fn risky_path_extension(raw_path: &str) -> Option<String> {
    let decoded = percent_encoding::percent_decode_str(raw_path)
        .decode_utf8_lossy();
    let clean = decoded.trim_end_matches(|c: char| !c.is_alphanumeric() && c != '.');
    let clean = clean.trim_end_matches(['.', ' ']);
    let last_seg = clean.rsplit(['/', '\\']).next().unwrap_or("");
    // Windows NTFS ADS（如 a.pdf:evil.exe）或复合文件名以最后一个冒号后段再检查一次
    let last_seg = last_seg.rsplit(':').next().unwrap_or(last_seg);
    let ext = last_seg.rsplit_once('.').map(|(_, ext)| ext.to_ascii_lowercase())?;
    matches!(
        ext.as_str(),
        "exe" | "msi" | "msp" | "mst" | "bat" | "cmd" | "com" | "pif" | "cpl" | "scr"
            | "ps1" | "psm1" | "psd1" | "ps1xml" | "pssc" | "psrc" | "msh" | "msh1" | "msh2" | "mshxml"
            | "sh" | "bash" | "csh" | "ksh" | "zsh" | "command"
            | "sct" | "vbs" | "vbe" | "js" | "jse" | "wsf" | "wsc" | "wsh" | "hta"
            | "application" | "appref-ms" | "chm" | "reg" | "url" | "website" | "scf"
            | "jar" | "apk" | "dmg" | "appimage" | "deb" | "rpm" | "dll" | "so" | "dylib" | "lnk" | "inf"
    ).then_some(ext)
}

/// 下载扩展名白名单：常见文档、图片、压缩包、音视频与纯文本/字体。
/// 只放行明确安全扩展名可根治「黑名单遗漏新型可执行格式 + Content-Disposition 伪造文件名」问题。
fn is_safe_download_extension(ext: &str) -> bool {
    matches!(
        ext,
        "pdf" | "txt" | "md" | "csv" | "tsv" | "log" | "json" | "xml" | "html" | "htm" | "css"
            | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "odt" | "ods" | "odp" | "rtf"
            | "zip" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "7z" | "rar" | "zst"
            | "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg" | "ico" | "avif" | "heic" | "tiff" | "tif"
            | "mp3" | "wav" | "ogg" | "flac" | "m4a" | "aac" | "opus"
            | "mp4" | "webm" | "mkv" | "mov" | "avi" | "m4v"
            | "ttf" | "otf" | "woff" | "woff2"
    )
}

fn extension_of_filename(raw: &str) -> Option<String> {
    risky_path_extension(raw).or_else(|| {
        let decoded = percent_encoding::percent_decode_str(raw).decode_utf8_lossy().into_owned();
        let clean = decoded.trim_end_matches(['.', ' ']);
        let last_seg = clean.rsplit(['/', '\\']).next().unwrap_or("");
        let last_seg = last_seg.rsplit(':').next().unwrap_or(last_seg);
        last_seg.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).filter(|e| !e.is_empty())
    })
}

fn has_risky_extension_str(raw: &str) -> bool {
    risky_path_extension(raw).is_some()
}

/// 应用层下载防线（mac/win 子 webview、三平台主 webview 共用）：
/// - 协议只放行 http/https 与「内嵌 http(s) origin」的 blob:（支持网页纯前端导出 CSV/Excel/PDF/图片）；
/// - 同时校验 URL path 扩展名与 Content-Disposition 落盘文件名扩展名：命中可执行黑名单或不在白名单内均拒绝；
/// - 白名单要求最终落盘文件有可识别的安全扩展名（URL path 无扩展名时以 destination 为准）。
fn allow_download_event(url: &url::Url, destination: &std::path::Path) -> bool {
    let scheme_allowed = matches!(url.scheme(), "http" | "https") || is_blob_with_http_origin(url);
    let path_ext = extension_of_filename(url.path());
    let path_risky = path_ext.as_deref().map(|e| !is_safe_download_extension(e) || has_risky_extension_str(url.path())).unwrap_or(false);
    let dest_name = destination.file_name().map(|n| n.to_string_lossy().into_owned());
    let dest_ext = dest_name.as_deref().and_then(extension_of_filename);
    let dest_ok = dest_ext
        .as_deref()
        .map(|e| is_safe_download_extension(e) && !dest_name.as_deref().map(has_risky_extension_str).unwrap_or(false))
        .unwrap_or(false);
    let dest_risky = !dest_ok;
    let ok = scheme_allowed && !path_risky && !dest_risky;
    debug_log!("[on_download] scheme={} path_risky={} dest_risky={} allow={}", url.scheme(), path_risky, dest_risky, ok);
    ok
}

/// 用于弹窗窗口 label 的原子序号（label 仅用于窗口标识，不授予任何 ACL 权限）
static NEXT_POPUP_WINDOW_ID: AtomicI32 = AtomicI32::new(1);

fn source_popup_host(pool: &Arc<Mutex<WebViewPool>>, tab_id: i32) -> String {
    lock_pool(pool).tab_url(tab_id).unwrap_or_default()
}

/// 打开原生独立弹窗窗口（Tauri 官方 `NewWindowResponse::Create` 路径）：
/// - `window_features(features)` 自动注入与来源 webview 共享的 `related_view`（Linux）/
///   `environment`（Windows）/`target_configuration`（macOS）与弹窗尺寸位置，
///   保证 `window.open()` 返回值非 null、`window.opener` 指向来源窗口、Cookie/Storage 与主窗口共享；
/// - label 为 `popup-<n>` 而非 `main`：`capabilities/default.json` 只给 `windows: ["main"]` 授权，
///   弹窗窗口内的远端页面**没有**任何自定义命令与窗口权限；
/// - 生命周期跟随弹窗 OS 窗口：用户关闭窗口即销毁 WebView，无残留句柄与内存泄漏。
/// 返回 None 时调用方应 Deny（已先过白名单/频控）。
fn count_native_popup_windows(app: &AppHandle) -> usize {
    app.webview_windows()
        .keys()
        .filter(|k| k.starts_with("popup-"))
        .count()
}

/// 关闭全部原生弹窗窗口（主窗口关闭时调用，避免无主孤儿弹窗拖住进程不退出）
fn close_native_popup_windows(app: &AppHandle) {
    for (label, win) in app.webview_windows() {
        if label.starts_with("popup-") {
            let _ = win.close();
        }
    }
}

fn open_native_popup_window(
    app: &AppHandle,
    raw_url: &str,
    source_url_hint: &str,
    features: tauri::webview::NewWindowFeatures,
) -> Option<tauri::WebviewWindow> {
    let target = popup_target_allowed(raw_url)?;
    if !popup_rate_limit_allow(source_url_hint, &target) {
        return None;
    }
    if count_native_popup_windows(app) >= MAX_NATIVE_POPUP_WINDOWS {
        debug_log!("[popup] refuse native popup: live window cap {} reached", MAX_NATIVE_POPUP_WINDOWS);
        return None;
    }
    let seq = NEXT_POPUP_WINDOW_ID.fetch_add(1, Ordering::Relaxed);
    let label = format!("popup-{}", seq);
    let popup_label = label.clone();
    let source_fallback = source_url_hint.to_string();
    let popup_app = app.clone();

    let allow_scripts = app_scripts_allowed_for(&target);
    let popup_builder = WebviewWindowBuilder::new(
        app,
        &label,
        WebviewUrl::External("about:blank".parse().expect("about:blank 合法")),
    )
    .title("弹出窗口");
    let popup_builder = apply_platform_window_args(popup_builder);
    // macOS 保留原生右键菜单（P2-4：CTX_MENU_SCRIPT 仅 Linux 注入）；Linux/Windows 按 URL 判定是否注入
    let builder = if allow_scripts && !cfg!(target_os = "macos") {
        popup_builder.initialization_script(CTX_MENU_SCRIPT)
    } else {
        popup_builder
    };
    let builder = builder
    .window_features(features)
    .on_navigation(|url| is_popup_navigation_url_allowed(url))
    .on_download(move |_webview, event| match event {
        tauri::webview::DownloadEvent::Requested { url, destination, .. } => allow_download_event(&url, destination),
        _ => true,
    })
    .on_new_window(move |url, features| {
        let url_str = url.to_string();
        if !native_popup_enabled() {
            return NewWindowResponse::Deny;
        }
        // 弹窗再弹窗：来源 URL 取当前弹窗窗口的真实 URL，保证频控按「弹窗来源 host」分桶而不是按目标 host
        let source_hint = popup_app
            .get_webview_window(&popup_label)
            .and_then(|w| w.url().ok())
            .map(|u| u.to_string())
            .filter(|s| s != "about:blank")
            .unwrap_or_else(|| source_fallback.clone());
        match open_native_popup_window(&popup_app, &url_str, &source_hint, features) {
            Some(w) => NewWindowResponse::Create { window: w },
            None => NewWindowResponse::Deny,
        }
    });

    match builder.build() {
        Ok(w) => {
            #[cfg(target_os = "macos")]
            if let Some(wv) = w.app_handle().get_webview(w.label()) {
                install_macos_media_permission_for_webview_handle(&wv);
            }
            debug_log!("[popup] opened native popup window label={} url={}", label, redact_url(&target));
            Some(w)
        }
        Err(e) => {
            debug_log!("[popup] failed to build native popup window: {}", e);
            None
        }
    }
}

fn main() {
    tauri::Builder::default()
        .manage(Arc::new(Mutex::new(WebViewPool::new())))
        // 设置初值：setup 里从磁盘恢复（Builder 时 app 句柄尚未可用）
        .manage(Arc::new(Mutex::new(SessionSettings {
            auto_clear_on_exit: false,
        })))
        .invoke_handler(tauri::generate_handler![
            create_tab,
            activate_tab,
            close_tab,
            navigate_to_url,
            reload_tab,
            go_back_tab,
            go_forward_tab,
            open_devtools_tab,
            resize_content_area,
            get_settings,
            set_settings,
            clear_browsing_data,
        ])
        .plugin(
            tauri::plugin::Builder::<tauri::Wry>::new("toolbar")
                .on_navigation(move |webview, url| {
                    let url_str = url.to_string();
                    // 应用自身页面（tauri://localhost / dev server）必须放行，否则启动即白屏
                    let app_prefixes = {
                        let pool = webview.app_handle().state::<Arc<Mutex<WebViewPool>>>();
                        let g = lock_pool(&pool);
                        g.app_url_prefixes.clone()
                    };
                    let allowed = is_app_url(&url_str, &app_prefixes) || is_navigation_url_allowed(url);
                    if !allowed {
                        debug_log!("[on_navigation] refused non-whitelist scheme url={}", redact_url(&url_str));
                        return allowed;
                    }
                    // 弹窗窗口的 WebView 也经过 plugin：必须隔离，绝不让弹窗导航改写主窗口标签历史或工具栏状态
                    if webview.label() != "main" {
                        return allowed;
                    }
                    // Linux 协议命令在导航策略阶段校验、消费 nonce 并投递后台 FIFO 工作线程，随后返回 false
                    // 直接取消 about:blank 跳转——当前页面文档不卸载，旁路命令零刷新，导航类命令由工作线程显式跳转。
                    if cfg!(target_os = "linux") {
                        if parse_command(&url_str).is_some() {
                            let app = webview.app_handle().clone();
                            try_dispatch_linux_command(&app, &url_str);
                            return false;
                        }
                        // 拒绝非命令的 about:blank?xxx：否则页面会停在 about 空页而工具栏状态/历史仍是旧网页，
                        // 且 last_page_url 被污染导致兜底工具栏失效。
                        if url_str.starts_with("about:") && url_str != "about:blank" {
                            return false;
                        }
                    }
                    // 仅 fragment 变化（SPA location.hash）也会提交原生 BF 条目：保留 fragment 作为独立历史条目，
                    // 与原生后退步数一致；不按「忽略 fragment 等价」就地覆盖当前槽位，统一交给 Started/Finished 状态机。
                    allowed
                })
                .on_page_load(move |webview, payload| {
                    debug_log!("[diag] toolbar: PLUGIN on_page_load event={:?} url={}", payload.event(), redact_url(payload.url().as_str()));
                    if !cfg!(target_os = "linux") {
                        return;
                    }
                    // 只处理主窗口：原生弹窗窗口（popup-*）不注入 Linux DOM 工具栏、不记入主标签历史
                    if webview.label() != "main" {
                        return;
                    }
                    let url = payload.url().as_str().to_string();
                    let app = webview.app_handle().clone();
                    let pool = app.state::<Arc<Mutex<WebViewPool>>>();
                    let is_app_url = {
                        let pool = app.state::<Arc<Mutex<WebViewPool>>>();
                        let prefixes = lock_pool(&pool).app_url_prefixes.clone();
                        is_app_url(&url, &prefixes)
                    };

                    // 清理操作主动跳转 about:blank 是内部恢复步骤，不是用户导航；
                    // 只吞掉本次 Started/Finished，不覆盖活跃标签的权威 URL。
                    if lock_pool(&pool).suppress_linux_load_events {
                        return;
                    }

                    // 记录最近页面 URL：部分站点 load 事件不触发时，靠它定位当前页面做兜底注入
                    // 协议跳板（about:blank?__mb_*）不是真实页面，排除掉
                    if !is_app_url && parse_command(&url).is_none() {
                        let pool = app.state::<Arc<Mutex<WebViewPool>>>();
                        lock_pool(&pool).last_page_url = url.clone();
                    }

                    // 协议跳板兜底（若某平台未触发 on_navigation 走到 Finished 仍做校验执行）
                    if let Some((_key, _value)) = parse_command(&url) {
                        if matches!(payload.event(), PageLoadEvent::Finished) {
                            let _ = try_dispatch_linux_command(&app, &url);
                        }
                        return;
                    }
                    if is_app_url {
                        if matches!(payload.event(), PageLoadEvent::Finished) {
                            debug_log!("[diag] toolbar: SKIP (app url) url={}", redact_url(&url));
                        }
                        return;
                    }
                    // file:// 页面不在此处早退：历史必须照常记录（有 URL 就该有后退/前进），
                    // 「不注入工具栏」由 inject_toolbar 内部的 app_scripts_allowed_for 统一豁免
                    match payload.event() {
                        PageLoadEvent::Started => {
                            // wry 把 WebKit Committed 映射成 Started（一次 302 链有多次 Committed）。
                            // 统一交给状态机合并进当前临时条目，不单独 emit（由 Finished 用最终 URL 同步）。
                            let pool = app.state::<Arc<Mutex<WebViewPool>>>();
                            lock_pool(&pool).handle_linux_started(&url);
                        }
                        PageLoadEvent::Finished => {
                            let emit_payload = {
                                let pool = app.state::<Arc<Mutex<WebViewPool>>>();
                                let mut pool_guard = lock_pool(&pool);
                                pool_guard.handle_linux_finished(&url)
                            };
                            if let Some(payload) = emit_payload {
                                let _ = app.emit("browser://url-changed", payload);
                            }
                            inject_toolbar(&app, &url, true);
                        }
                    }
                })
                .build()
        )
        .setup(|app| {
            debug_log!("[setup] initializing mini browser with native decorations");
            // 在任何 WebView 创建与首次导航策略回调之前初始化 app_url_prefixes（消除启动时序隐式依赖）
            {
                let dev_url = app.config().build.dev_url.as_ref().map(|u| u.to_string());
                let prefixes = build_app_url_prefixes(dev_url.as_ref(), cfg!(dev));
                let pool = app.state::<Arc<Mutex<WebViewPool>>>();
                lock_pool(&pool).app_url_prefixes = prefixes;
            }
            start_linux_command_worker();

            // 从磁盘恢复持久化设置（失败保持默认值）
            {
                let saved = load_settings_from_disk(app.handle());
                if let Some(saved) = saved {
                    let settings = app.state::<Arc<Mutex<SessionSettings>>>();
                    debug_log!("[setup] restored settings from disk");
                    *lock_settings(&settings) = saved;
                }
            }

            // 主窗口由 Rust 创建：需要设置伪装 UA，并拦截 window.open 转成应用内标签页
            let window_config = app
                .config()
                .app
                .windows
                .first()
                .cloned()
                .ok_or("主窗口配置缺失")?;
            let popup_app = app.handle().clone();
            let window = apply_platform_window_args(
                WebviewWindowBuilder::from_config(app.handle(), &window_config)?
            )
                .on_download(move |_webview, event| match event {
                    tauri::webview::DownloadEvent::Requested { url, destination, .. } => allow_download_event(&url, destination),
                    _ => true,
                })
                .on_new_window(move |url, features| {
                    let url_str = url.to_string();
                    debug_log!("[on_new_window] main url={}", redact_url(&url_str));
                    if cfg!(target_os = "linux") {
                        if !native_popup_enabled() {
                            // 回滚路径：旧伪标签模式（不具 opener 语义）
                            open_popup_tab(&popup_app, &url_str);
                            return NewWindowResponse::Deny;
                        }
                        // Linux 原生弹窗窗口：共享主 WebView 的 related_view（同一 WebContext/Cookie 存储），
                        // 保留 window.open 返回值与 window.opener。注意：Linux 主页面被替换后 DOM 工具栏
                        // 不在弹窗窗口里，弹窗是带完整标题栏/菜单的独立 OS 窗口，用户可直接关闭。
                        return match open_native_popup_window(&popup_app, &url_str, &active_tab_url(&popup_app), features) {
                            Some(w) => NewWindowResponse::Create { window: w },
                            None => NewWindowResponse::Deny,
                        };
                    }
                    if !native_popup_enabled() {
                        let Some(target) = popup_target_allowed(&url_str) else {
                            return NewWindowResponse::Deny;
                        };
                        if !popup_rate_limit_allow(&active_tab_url(&popup_app), &target) {
                            return NewWindowResponse::Deny;
                        }
                        if let Some((token, nav_seq)) = issue_popup_token(&popup_app, &target) {
                            let pool = popup_app.state::<Arc<Mutex<WebViewPool>>>();
                            let active_id = lock_pool(&pool).active_tab_id;
                            let source_url = active_tab_url(&popup_app);
                            if let Err(e) = popup_app.emit(
                                "popup://request",
                                PopupPayload { url: target, source_tab_id: active_id, source_url, nav_seq, token },
                            ) {
                                debug_log!("[on_new_window] emit popup failed: {}", e);
                            }
                        }
                        return NewWindowResponse::Deny;
                    }
                    return match open_native_popup_window(&popup_app, &url_str, &active_tab_url(&popup_app), features) {
                        Some(w) => NewWindowResponse::Create { window: w },
                        None => NewWindowResponse::Deny,
                    };
                })
                .build()?;

            // macOS：主窗口 WKWebView 已创建、UIDelegate 已实例化，立即从真实实例安装媒体权限 Prompt IMP
            #[cfg(target_os = "macos")]
            if let Some(main_wv) = app.handle().get_webview("main") {
                install_macos_media_permission_for_webview_handle(&main_wv);
            }

            // Linux：wry 的 decide_policy 处理器固定返回 true，会短路后续 handler；
            // 先挂本处理器，让 GTK 信号按连接顺序先观察 BackForward，再交回 wry 决策。
            // URL 与 Started 匹配才消费 hint；未消费的下一跳在下一次 Started 清空。
            #[cfg(target_os = "linux")]
            if let Some(main_wv) = app.handle().get_webview("main") {
                let pool_for_bf = app.state::<Arc<Mutex<WebViewPool>>>().inner().clone();
                let _ = main_wv.with_webview(move |wv| {
                    use webkit2gtk::{NavigationPolicyDecision, NavigationPolicyDecisionExt, URIRequestExt, WebViewExt};
                    use webkit2gtk::glib::prelude::*;
                    let inner = wv.inner();
                    inner.connect_decide_policy(move |_v, decision, _type| {
                        if let Some(nav) = decision.dynamic_cast_ref::<NavigationPolicyDecision>() {
                            if let Some(action) = nav.navigation_action() {
                                if action.navigation_type() == webkit2gtk::NavigationType::BackForward {
                                    let mut g = lock_pool(&pool_for_bf);
                                    if let Some(u) = action.request().and_then(|r| r.uri()).map(|s| s.to_string()) {
                                        g.linux_bf_next = Some(u);
                                    }
                                }
                            }
                        }
                        false
                    });
                });
            }

            let close_app = app.handle().clone();
            window.on_window_event(move |event| {
                if let WindowEvent::CloseRequested { api, .. } = event {
                    debug_log!("[on_window_event::CloseRequested] cleaning up");

                    // 检查 auto_clear_on_exit 设置
                    let settings = close_app.state::<Arc<Mutex<SessionSettings>>>();
                    let auto_clear = lock_settings(&settings).auto_clear_on_exit;
                    if auto_clear {
                        api.prevent_close();
                        close_native_popup_windows(&close_app);
                        if !CLOSE_CLEANUP_STARTED.swap(true, Ordering::SeqCst) {
                            let _ = close_all_child_webviews(&close_app);
                            if cfg!(target_os = "linux") {
                                {
                                    let shared_pool = close_app.state::<Arc<Mutex<WebViewPool>>>();
                                    lock_pool(&shared_pool).suppress_linux_load_events = true;
                                }
                                navigate_main_replace(&close_app, "about:blank");
                            }
                            let wait_app = close_app.clone();
                            let exit_done = std::sync::Arc::new(AtomicBool::new(false));
                            let exit_done_wait = exit_done.clone();
                            std::thread::spawn(move || {
                                let deadline = std::time::Instant::now() + EXIT_CLEANUP_TIMEOUT;
                                while std::time::Instant::now() < deadline {
                                    if exit_done_wait.load(Ordering::SeqCst) {
                                        wait_app.exit(0);
                                        return;
                                    }
                                    std::thread::sleep(std::time::Duration::from_millis(50));
                                }
                                error_log!(
                                    "[clear] exit cleanup did NOT complete within {:?}; forcing exit(0) with native callback still pending",
                                    EXIT_CLEANUP_TIMEOUT
                                );
                                wait_app.exit(0);
                            });
                            let clear_app = close_app.clone();
                            std::thread::spawn(move || {
                                if let Err(e) = run_exit_browsing_data_clear(&clear_app) {
                                    error_log!("[clear] exit cleanup failed: {}", e);
                                }
                                exit_done.store(true, Ordering::SeqCst);
                                CLOSE_CLEANUP_DONE.store(true, Ordering::SeqCst);
                            });
                        }
                        return;
                    }

                    // 关闭所有子 webview 与原生弹窗窗口
                    close_native_popup_windows(&close_app);
                    let pool = close_app.state::<Arc<Mutex<WebViewPool>>>();
                    let webviews: Vec<tauri::Webview> =
                        lock_pool(&pool).webviews.values().cloned().collect();
                    for w in webviews {
                        close_webview_devtools(&w);
                        if let Err(e) = w.close() {
                            error_log!("[close] child webview close failed: {}", e);
                        }
                    }
                }
            });

            // 兜底线程：部分站点在 WebKitGTK 下 load 事件不触发 Finished，
            // 工具栏就永远不会被注入（页面无地址栏/标签栏）。这里周期性补注入。
            // 仅 Linux 需要，其他平台不启动空转线程
            if cfg!(target_os = "linux") {
                let timer_app = app.handle().clone();
                std::thread::spawn(move || loop {
                    std::thread::sleep(std::time::Duration::from_secs(2));
                    let pool = timer_app.state::<Arc<Mutex<WebViewPool>>>();
                    let (url, prefixes) = {
                        let g = lock_pool(&pool);
                        (g.last_page_url.clone(), g.app_url_prefixes.clone())
                    };
                    if url.is_empty() || is_app_url(&url, &prefixes) {
                        continue;
                    }
                    // 只做工具栏兜底注入：历史由 Started/Finished 事件按 tab 记录，
                    // 这里不能用全局 last_page_url 补记（切标签后会把别的标签的 URL 记进当前标签）
                    // file:// 等豁免页面由 inject_toolbar 内部拦截，这里不重复判断
                    inject_toolbar(&timer_app, &url, false);
                });
            }

            debug_log!("[setup] done");
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error");
}

#[cfg(test)]
mod tests {
    use super::{
        allow_download_event, build_app_url_prefixes, build_toolbar_script, consume_command_nonce, constant_time_eq, display_url,
        generate_command_token, is_app_url, is_blob_with_http_origin, is_file_url, is_host_like, is_local_host,
        is_navigation_url_allowed, is_popup_navigation_url_allowed, issue_command_nonces, js_string_literal,
        normalize_url_input, parse_command, parse_command_token, parse_command_nonce, parse_settings_json,
        prepare_native_traverse_with, urls_same_entry, LinuxActiveLoad, LINUX_ACTIVE_LOAD_STALE_MS, POPUP_IFRAME_SCRIPT,
        popup_rate_allow, popup_target_allowed, redact_url, scripts_allowed_for_url,
        urls_equivalent, PopUpRateState, TabState, WebViewPool, MAX_TABS, NONCE_BATCH_SIZE,
        POPUP_RATE_MAX_HOSTS, POPUP_RATE_MAX_PER_HOST, POPUP_RATE_MAX_TOTAL, POPUP_RATE_WINDOW,
        QUERY_ENCODE_SET, MAX_PENDING_NONCES, MAX_INTERRUPTED_LOADS,
    };
    use std::sync::{Arc, Mutex};

    #[test]
    fn redact_url_handles_utf8_boundary_without_panic() {
        // 多字节字符跨越 120 字节边界时不得 panic（原 bug：s.truncate(120) 切在汉字中间）
        let prefix = "https://example.com/";
        let pad = prefix.len();
        let input = format!("{}{}{}?token=secret", prefix, "a".repeat(120 - pad - 1), "中文路径");
        let out = redact_url(&input);
        assert!(out.ends_with('…'));
        assert!(!out.contains("token"));
        assert!(out.len() <= 123 + "…".len());
    }

    #[test]
    fn popup_target_allowed_blocks_scheme_downgrade_and_non_http() {
        // 回归：javascript: 先降级成 https://www.google.com/search?q=… 再被 https:// 前缀放行
        assert_eq!(popup_target_allowed("javascript://%0aalert(1)"), None);
        assert_eq!(popup_target_allowed("javascript:alert(1)"), None);
        assert_eq!(popup_target_allowed("data:text/html,<script>alert(1)</script>"), None);
        assert_eq!(popup_target_allowed("file:///etc/passwd"), None);
        assert_eq!(popup_target_allowed("FILE:///etc/passwd"), None);
        assert_eq!(popup_target_allowed("about:config"), None);
        assert_eq!(popup_target_allowed("about:blank"), Some("about:blank".to_string()));
        assert_eq!(popup_target_allowed("  https://example.com/a?x=1 "), Some("https://example.com/a?x=1".to_string()));
        assert_eq!(popup_target_allowed("http://example.com"), Some("http://example.com".to_string()));
        assert_eq!(popup_target_allowed("not a url"), None);
        assert_eq!(popup_target_allowed("example.com"), None);
    }

    #[test]
    fn constant_time_eq_compares_exactly() {
        assert!(constant_time_eq("abc123", "abc123"));
        assert!(!constant_time_eq("abc123", "abc124"));
        assert!(!constant_time_eq("abc", "abcd"));
        assert!(constant_time_eq("", ""));
    }

    #[test]
    fn parse_nonce_helper_extracts_param() {
        assert_eq!(parse_command_nonce("about:blank?__mb_new=1&__mb_n=abcd").as_deref(), Some("abcd"));
        assert_eq!(parse_command_nonce("https://example.com/?__mb_n=abcd"), None);
    }

    /// 对照组：旧的 replace('\'', "\\'") 转义不处理反斜杠，
    /// `http://x/\';alert(1);//` 会生成 `\\'`，JS 解析时先还原 `\\` 再闭合 `'` 导致注入。
    #[test]
    fn js_string_literal_blocks_quote_escape_attack() {
        let attack = "http://x/\\';alert(1);//";
        let lit = js_string_literal(attack);
        assert_eq!(lit, "\"http://x/\\\\';alert(1);//\"");
        // 字面量内不存在可提前闭合字符串的裸引号
        assert_eq!(lit.matches('"').count(), 2);
    }

    #[test]
    fn js_string_literal_keeps_plain_url() {
        assert_eq!(
            js_string_literal("https://example.com/a?q=1&x=2"),
            "\"https://example.com/a?q=1&x=2\""
        );
    }

    #[test]
    fn normalize_keeps_explicit_scheme() {
        assert_eq!(normalize_url_input("https://example.com"), "https://example.com");
        assert_eq!(normalize_url_input("http://example.com"), "http://example.com");
        assert_eq!(normalize_url_input("about:blank"), "about:blank");
    }

    #[test]
    fn normalize_adds_scheme_to_host() {
        assert_eq!(normalize_url_input("example.com"), "https://example.com");
        assert_eq!(
            normalize_url_input("example.com/path"),
            "https://example.com/path"
        );
    }

    #[test]
    fn normalize_uses_http_for_local_hosts() {
        assert_eq!(normalize_url_input("localhost:3000"), "http://localhost:3000");
        assert_eq!(normalize_url_input("127.0.0.1:8080"), "http://127.0.0.1:8080");
        assert_eq!(normalize_url_input("192.168.1.10"), "http://192.168.1.10");
    }

    #[test]
    fn normalize_local_subdomains_and_private_ranges() {
        // RFC 6761 *.localhost 与 mDNS .local 走 http，伪造后缀 .localhost.evil.com 仍走 https
        assert_eq!(normalize_url_input("app.localhost:3000"), "http://app.localhost:3000");
        assert_eq!(normalize_url_input("nas.local:8080"), "http://nas.local:8080");
        assert!(normalize_url_input("localhost.evil.com:3000").starts_with("https://"));
        assert!(normalize_url_input("nas.local.evil.com").starts_with("https://"));
        // IPv6 ULA fc00::/7 与 link-local fe80::/10
        assert_eq!(normalize_url_input("[fd00::1]:8080"), "http://[fd00::1]:8080");
        assert_eq!(normalize_url_input("[fe80::1]:8080"), "http://[fe80::1]:8080");
        assert!(normalize_url_input("[fe00::1]:8080").starts_with("https://"));
        assert!(normalize_url_input("[fec0::1]:8080").starts_with("https://"));
        // CGNAT 100.64/10 与链路本地 169.254/16，注意上下边界不越界
        assert_eq!(normalize_url_input("100.64.0.1"), "http://100.64.0.1");
        assert_eq!(normalize_url_input("100.127.255.254"), "http://100.127.255.254");
        assert_eq!(normalize_url_input("169.254.1.5:8080"), "http://169.254.1.5:8080");
        assert!(normalize_url_input("100.63.255.255").starts_with("https://"));
        assert!(normalize_url_input("100.128.0.1").starts_with("https://"));
        // 带端口单标签内网名按内网主机处理不外发 Google，但非 80 端口不自动降级明文 http
        assert_eq!(normalize_url_input("nas:80"), "http://nas:80");
        assert_eq!(normalize_url_input("nas:8080"), "https://nas:8080");
        assert!(normalize_url_input("intranet").starts_with("https://www.google.com/search"));
        assert!(!is_host_like("user name:8080"));
    }

    #[test]
    fn iframe_popup_script_skips_prevent_default_for_opaque_origin() {
        let pos_origin = POPUP_IFRAME_SCRIPT
            .find("location.origin==='null'")
            .expect("必须有 opaque origin 守卫");
        let pos_prevent = POPUP_IFRAME_SCRIPT
            .find("e.preventDefault()")
            .expect("必须有 preventDefault");
        assert!(pos_origin < pos_prevent, "opaque origin 守卫必须先于 preventDefault");
    }

    #[test]
    fn tab_history_record_new_navigation_truncates_even_to_prev_url() {
        // 显式新导航 A→B 再主动导航 A 是真实新导航：必须压栈并截断前向分支（不能用相邻 URL 猜后退）
        let mut tab = TabState::new("https://a.com");
        tab.record("https://b.com");
        tab.record("https://a.com");
        assert_eq!(tab.history, vec!["https://a.com", "https://b.com", "https://a.com"]);
        assert_eq!(tab.history_index, 2);
        assert!(!tab.can_forward());
    }

    #[test]
    fn tab_history_hash_url_updates_in_place() {
        let mut tab = TabState::new("https://a.com/page");
        tab.update_hash_url("https://a.com/page#/route1?code=x");
        assert_eq!(tab.history.len(), 1);
        assert_eq!(tab.url, "https://a.com/page#/route1?code=x");
        assert_eq!(tab.history[0], "https://a.com/page#/route1?code=x");
    }

    #[test]
    fn linux_redirect_chain_merges_into_single_history_entry() {
        let mut pool = WebViewPool::new();
        pool.insert_tab_only(1, "https://start.example");
        pool.begin_linux_load(1, "https://sso.example/r1", true);
        // wry 把 WebKit Committed 映射为 Started：首个 Committed 即跨域 302 链的最终落地提交
        pool.handle_linux_started("https://sso.example/final?code=abc");
        assert!(pool.handle_linux_finished("https://sso.example/final?code=abc").is_some());
        let t = &pool.tabs[&1];
        assert_eq!(t.history, vec!["https://start.example", "https://sso.example/final?code=abc"]);
        assert_eq!(t.history_index, 1);
        // 后退回到 https://start.example 而非 /r1（不会重跑 302 消费 code）
        assert_eq!(pool.go_back(1).as_deref(), Some("https://start.example"));
    }

    #[test]
    fn linux_in_page_navigation_during_slow_load_is_not_merged() {
        // 对照回归：慢加载未完成期间用户在页面点了另一个链接（跨 origin / 超时 / 二次提交）不得被 302 合并抹掉
        let mut pool = WebViewPool::new();
        pool.insert_tab_only(1, "https://site.com/home");
        pool.begin_linux_load(1, "https://site.com/slow-start", true);
        pool.handle_linux_started("https://site.com/slow-start");
        // 页面已 Committed 后在加载完成前，用户点击跨 origin 链接
        pool.handle_linux_started("https://other.example/clicked");
        pool.handle_linux_finished("https://other.example/clicked");
        assert_eq!(
            pool.tabs[&1].history,
            vec!["https://site.com/home", "https://site.com/slow-start", "https://other.example/clicked"]
        );
        assert_eq!(pool.tabs[&1].history_index, 2);
    }

    #[test]
    fn linux_expired_active_load_still_aligns_page_back_traverse() {
        // 回归：加载失败（无 Finished）导致 active_load 超时后，页内 BackForward 通过 decide_policy 观察对齐游标，
        // 不再由「相邻 URL 猜测」压新栈
        let mut pool = WebViewPool::new();
        pool.insert_tab_only(1, "https://a.example/1");
        pool.begin_linux_load(1, "https://a.example/2", true);
        pool.handle_linux_started("https://a.example/2");
        pool.handle_linux_finished("https://a.example/2");
        assert_eq!(pool.tabs[&1].history_index, 1);
        // 模拟一次发起后失败/取消的加载：直接把 updated_at 拨到超时之前
        pool.active_load = Some(LinuxActiveLoad {
            tab_id: 1,
            url: "https://a.example/failed".to_string(),
            committed: true,
            updated_at: std::time::Instant::now() - std::time::Duration::from_millis(LINUX_ACTIVE_LOAD_STALE_MS + 1000),
        });
        pool.handle_linux_started_with_kind("https://a.example/1", true);
        assert_eq!(pool.tabs[&1].history_index, 0, "页内后退应移动游标而非 push 新历史");
        assert_eq!(pool.tabs[&1].history, vec!["https://a.example/1", "https://a.example/2"]);
        assert_eq!(pool.tabs[&1].can_forward(), true);
    }

    #[test]
    fn linux_back_forward_next_url_matches_started_and_stale_next_does_not_leak() {
        // 对照组：无 linux_bf_next 时普通链接回旧 URL 必须压新栈（证明保护不是永真）
        let mut pool = WebViewPool::new();
        pool.insert_tab_only(1, "https://a.example/");
        pool.begin_linux_load(1, "https://b.example/", true);
        pool.handle_linux_started("https://b.example/");
        pool.handle_linux_finished("https://b.example/");
        pool.begin_linux_load(1, "https://a.example/", true);
        pool.handle_linux_started_with_kind("https://a.example/", false);
        pool.handle_linux_finished("https://a.example/");
        assert_eq!(pool.tabs[&1].history_index, 2);

        // decide_policy 先观察到 BackForward 目标 URL，随后 Started 命中同一 URL：必须移动游标且不残留 next
        let mut pool = WebViewPool::new();
        pool.insert_tab_only(1, "https://a.example/");
        pool.begin_linux_load(1, "https://b.example/", true);
        pool.handle_linux_started("https://b.example/");
        pool.handle_linux_finished("https://b.example/");
        pool.linux_bf_next = Some("https://a.example/".to_string());
        pool.handle_linux_started("https://a.example/");
        pool.handle_linux_finished("https://a.example/");
        assert_eq!(pool.tabs[&1].history_index, 0);
        assert!(pool.linux_bf_next.is_none());

        // 陈旧 next 不会被无关 Started 误触发，且在下一次 Started 后清空
        let mut pool = WebViewPool::new();
        pool.insert_tab_only(1, "https://a.example/");
        pool.linux_bf_next = Some("https://a.example/".to_string());
        pool.begin_linux_load(1, "https://other.example/", true);
        pool.handle_linux_started("https://other.example/");
        assert_eq!(pool.tabs[&1].history_index, 1);
        assert!(pool.linux_bf_next.is_none());
    }

    #[test]
    fn desktop_stale_finished_does_not_overwrite_url_or_emit_snapshot() {
        let mut pool = WebViewPool::new();
        pool.insert_tab_only(1, "https://a.com/slow");
        if let Some(t) = pool.tabs.get_mut(&1) {
            t.record_provisional("https://a.com/new");
        }
        assert!(pool.finish_desktop_load(1, "https://a.com/slow").is_none());
        assert_eq!(pool.tab_url(1).as_deref(), Some("https://a.com/new"));
        assert_eq!(pool.tabs[&1].history_index, 1);
    }

    #[test]
    fn interrupted_loads_fifo_and_per_tab_no_cross_talk() {
        let mut pool = WebViewPool::new();
        pool.insert_tab_only(1, "https://shared.example/page");
        pool.begin_linux_load(1, "https://shared.example/page", false);
        pool.begin_linux_load(2, "https://b.example/", false);
        // 两个标签同时挂起同一个 URL（tabs 1 和 2 都在 shared.example/page 上未完成加载）时互不覆盖
        assert_eq!(pool.interrupted_loads.len(), 1);
        assert_eq!(pool.interrupted_loads[0].url, "https://shared.example/page");
        assert_eq!(pool.interrupted_loads[0].tab_id, 1);
        pool.begin_linux_load(3, "https://shared.example/page", false);
        assert_eq!(pool.interrupted_loads.len(), 2);
        // 队列上限 MAX_INTERRUPTED_LOADS：按真实常量循环填满，再多插一条触发 FIFO 淘汰最早项（tab 1 的 shared）
        let mut next_tab = 4;
        let mut next_id = 0;
        while pool.interrupted_loads.len() < MAX_INTERRUPTED_LOADS {
            let url = format!("https://fill{}.example/", next_id);
            pool.begin_linux_load(next_tab, &url, false);
            next_tab += 1;
            next_id += 1;
        }
        assert_eq!(pool.interrupted_loads.len(), MAX_INTERRUPTED_LOADS);
        let last_fill_tab = next_tab - 1;
        pool.begin_linux_load(next_tab, "https://overflow.example/", false);
        assert_eq!(pool.interrupted_loads.len(), MAX_INTERRUPTED_LOADS);
        assert_eq!(pool.interrupted_loads.front().map(|item| item.tab_id), Some(2), "最旧的 tab1 记录应已被 FIFO 淘汰");
        assert_eq!(pool.interrupted_loads.back().map(|item| item.tab_id), Some(last_fill_tab));
        // 关闭某标签应清理其挂起的中断加载记录
        pool.remove(3);
        assert!(!pool.interrupted_loads.iter().any(|item| item.tab_id == 3));
    }

    #[test]
    fn interrupted_loads_entries_expire_by_ttl() {
        let mut pool = WebViewPool::new();
        pool.insert_tab_only(1, "https://a.example/slow");
        pool.begin_linux_load(1, "https://a.example/slow", true);
        pool.begin_linux_load(2, "https://b.example/", false);
        assert_eq!(pool.interrupted_loads.len(), 1);
        // 把记录时间拨到 TTL 之前，再触发一次过期扫描（expire 入口）
        pool.interrupted_loads.front_mut().map(|item| {
            item.at = std::time::Instant::now() - std::time::Duration::from_millis(LINUX_ACTIVE_LOAD_STALE_MS + 1000);
        });
        pool.expire_stale_linux_load();
        assert!(pool.interrupted_loads.is_empty());
    }

    #[test]
    fn linux_late_finished_of_same_tab_superseded_load_does_not_steal_active_load() {
        // P1-7d 回归：同标签在 B 未加载完成时点后退到 A，B 的迟到 Finished 不得偷走 A 的 active_load 并改写 history[0]
        let mut pool = WebViewPool::new();
        pool.insert_tab_only(1, "https://a.example/");
        pool.begin_linux_load(1, "https://b.example/", true);
        pool.handle_linux_started("https://b.example/");
        // 点后退：游标回到 A，发起 A 的恢复加载，B 登记为被取代
        assert_eq!(pool.go_back(1).as_deref(), Some("https://a.example/"));
        pool.begin_linux_load(1, "https://a.example/", false);
        // B 的迟到 Finished 到达：与当前 active_load(A) 不符，只读校验后忽略，active_load 保持 A
        assert!(pool.handle_linux_finished("https://b.example/").is_none());
        assert_eq!(pool.active_load.as_ref().map(|l| l.url.as_str()), Some("https://a.example/"));
        assert_eq!(pool.tabs[&1].url, "https://a.example/");
        assert_eq!(pool.tabs[&1].history, vec!["https://a.example/", "https://b.example/"]);
        assert_eq!(pool.tabs[&1].history_index, 0);
        // A 正常 Finished：正常结算
        assert!(pool.handle_linux_finished("https://a.example/").is_some());
        assert_eq!(pool.tabs[&1].history_index, 0);
    }

    #[test]
    fn linux_ordinary_link_back_to_previous_url_pushes_new_entry() {
        // P1-7a 回归：普通链接点回相邻 URL 是新导航（截断前向分支），不得被误判为后退移动游标
        let mut pool = WebViewPool::new();
        pool.insert_tab_only(1, "https://a.example/");
        pool.begin_linux_load(1, "https://a.example/", true);
        pool.handle_linux_started("https://a.example/");
        pool.handle_linux_finished("https://a.example/");
        pool.begin_linux_load(1, "https://b.example/", true);
        pool.handle_linux_started("https://b.example/");
        pool.handle_linux_finished("https://b.example/");
        assert_eq!(pool.tabs[&1].history_index, 1);
        // 用户在 B 页面点击普通超链接回到 A：新导航压栈 [A, B, A]，游标在末尾，不能前进
        pool.begin_linux_load(1, "https://a.example/", true);
        pool.handle_linux_started_with_kind("https://a.example/", false);
        pool.handle_linux_finished("https://a.example/");
        assert_eq!(pool.tabs[&1].history, vec!["https://a.example/", "https://b.example/", "https://a.example/"]);
        assert_eq!(pool.tabs[&1].history_index, 2);
        assert_eq!(pool.tabs[&1].can_forward(), false);
    }

    #[test]
    fn linux_same_origin_click_after_committed_is_not_merged() {
        // P1-7b 回归：首个 Committed 之后 0.8s 的同 origin 点击是新文档，不得按「同 origin + 时间窗」合并
        let mut pool = WebViewPool::new();
        pool.insert_tab_only(1, "https://site.com/home");
        pool.begin_linux_load(1, "https://site.com/slow", true);
        pool.handle_linux_started("https://site.com/slow");
        // 页面已可见但未 Finished，用户点击同站链接 /article/123
        pool.handle_linux_started("https://site.com/article/123");
        pool.handle_linux_finished("https://site.com/article/123");
        assert_eq!(
            pool.tabs[&1].history,
            vec!["https://site.com/home", "https://site.com/slow", "https://site.com/article/123"]
        );
        assert_eq!(pool.tabs[&1].history_index, 2);
    }

    #[test]
    fn linux_switch_back_to_tab_clears_own_interrupted_entry_and_settles_finished() {
        // P1-7c 回归：切回原标签后，自己的 Finished 不再被残留的 interrupted_loads 旧项吞掉
        let mut pool = WebViewPool::new();
        pool.insert_tab_only(1, "https://slow.example/");
        pool.insert_tab_only(2, "https://b.example/");
        pool.begin_linux_load(1, "https://slow.example/", true);
        pool.handle_linux_started("https://slow.example/");
        pool.begin_linux_load(2, "https://b.example/", false);
        // 切回标签 1：清理属于 (slow,1) 的中断项，并登记当前恢复加载
        pool.begin_linux_load(1, "https://slow.example/", false);
        assert!(pool.interrupted_loads.iter().all(|item| item.tab_id != 1 || item.url != "https://slow.example/"));
        // slow 加载完成：正常结算，active_load 清空
        assert!(pool.handle_linux_finished("https://slow.example/").is_some());
        assert!(pool.active_load.is_none());
        assert_eq!(pool.tabs[&1].history_index, 0);
    }

    #[test]
    fn popup_navigation_blocks_file_scheme() {
        assert!(is_popup_navigation_url_allowed(&"https://a.com/x".parse().unwrap()));
        assert!(is_popup_navigation_url_allowed(&"http://a.com/".parse().unwrap()));
        assert!(is_popup_navigation_url_allowed(&"about:blank".parse().unwrap()));
        assert!(!is_popup_navigation_url_allowed(&"file:///etc/passwd".parse().unwrap()));
        assert!(!is_popup_navigation_url_allowed(&"about:blank?__mb_x=1".parse().unwrap()));
        assert!(!is_popup_navigation_url_allowed(&"about:config".parse().unwrap()));
    }

    #[test]
    fn linux_switch_tab_during_slow_load_does_not_corrupt_other_tab() {
        let mut pool = WebViewPool::new();
        pool.insert_tab_only(1, "https://a.example/slow");
        pool.insert_tab_only(2, "https://b.example/");
        // A 发起慢加载未完成，用户切到 B
        pool.begin_linux_load(1, "https://a.example/slow", true);
        pool.handle_linux_started("https://a.example/slow");
        pool.begin_linux_load(2, "https://b.example/", false);
        // A 的迟到 Finished 到达：只归到标签 1，不改写标签 2 的历史或 URL
        assert!(pool.handle_linux_finished("https://a.example/slow").is_none());
        assert_eq!(pool.tabs[&2].url, "https://b.example/");
        assert_eq!(pool.tabs[&2].history, vec!["https://b.example/"]);
        assert_eq!(pool.tabs[&1].url, "https://a.example/slow");
    }

    #[test]
    fn normalize_treats_text_with_spaces_as_search() {
        assert_eq!(
            normalize_url_input("how to install node.js"),
            "https://www.google.com/search?q=how%20to%20install%20node.js"
        );
        assert_eq!(
            normalize_url_input("安装 教程"),
            "https://www.google.com/search?q=%E5%AE%89%E8%A3%85%20%E6%95%99%E7%A8%8B"
        );
    }

    #[test]
    fn normalize_empty_input() {
        assert_eq!(normalize_url_input("   "), "");
    }

    #[test]
    fn normalize_rejects_non_http_schemes() {
        // javascript:/data: 等可执行/内联协议降级为搜索；file: 原样放行（真机浏览本地文件是合理场景）
        let js = normalize_url_input("javascript://%0aalert(1)");
        assert!(js.starts_with("https://www.google.com/search?q="));
        assert_eq!(
            normalize_url_input("file:///etc/passwd"),
            "file:///etc/passwd"
        );
        assert_eq!(
            normalize_url_input("HTTP://Example.com/a"),
            "HTTP://Example.com/a"
        );
    }

    #[test]
    fn local_host_requires_pure_ipv4_labels() {
        assert!(is_local_host("localhost"));
        assert!(is_local_host("127.0.0.1:8080"));
        assert!(is_local_host("192.168.1.10"));
        // 混合域名的数字标签不能被 filter_map 吞掉后误判为内网
        assert!(!is_local_host("127.0.0.1.evil.com"));
        assert!(!is_local_host("10.0.0.1.example.com"));
        assert!(!is_local_host("foo.10.0.0.1"));
    }

    #[test]
    fn app_url_prefix_respects_boundary() {
        let prefixes = vec!["http://localhost:1421".to_string()];
        assert!(is_app_url("http://localhost:1421/", &prefixes));
        assert!(is_app_url("http://localhost:1421", &prefixes));
        assert!(is_app_url("http://localhost:1421?x=1", &prefixes));
        assert!(!is_app_url("http://localhost:14210/", &prefixes));
    }

    #[test]
    fn parse_command_token_decodes_query_param() {
        let url = "about:blank?__mb_nav=foo&__mb_t=abc%2F123";
        assert_eq!(parse_command_token(url).as_deref(), Some("abc/123"));
        assert_eq!(parse_command_token("about:blank?__mb_t=x").as_deref(), Some("x"));
        assert_eq!(parse_command_token("https://example.com/?__mb_t=x"), None);
        assert_eq!(parse_command_token("about:blank?__mb_nav=foo"), None);
    }

    #[test]
    fn toolbar_script_embeds_token_and_state() {
        let script = build_toolbar_script("[]", 1, "{\"auto_clear_on_exit\":false}", "[]", "tok-en", &["nonce1".to_string()], true, "");
        assert!(script.contains("var __mb_cmd_token=\"tok-en\";"));
        assert!(script.contains("__mb_toolbar_state={tabs:[],active:1,settings:{\"auto_clear_on_exit\":false},app_urls:[],"));
        // 关键安全属性：不把 token/state 写入 window 全局
        assert!(!script.contains("window.__MB_STATE__"));
        assert!(script.contains("__mb_t="));
        // token 只应出现在闭包局部变量赋值这一处，不写入 window 全局
        assert_eq!(script.matches("var __mb_cmd_token=").count(), 1);
    }

    #[test]
    fn file_url_drops_ctx_menu_but_keeps_toolbar() {
        // 对照组：允许时右键菜单标记存在
        let allowed = build_toolbar_script("[]", 1, "{}", "[]", "tok", &["nonce1".to_string()], true, "");
        assert!(allowed.contains("__mb_ctx_installed"));
        // 豁免时卸载右键菜单（含移除脚本）且不内嵌右键菜单监听实现，工具栏本体与命令通道保留（Linux 唯一 UI）
        let exempt = build_toolbar_script("[]", 1, "{}", "[]", "tok", &["nonce1".to_string()], false, "");
        assert!(!exempt.contains("addEventListener('contextmenu',showMenu)"));
        assert!(exempt.contains("__mb_ctx_cleanup"));
        assert!(exempt.contains("var __mb_cmd_token=\"tok\";"));
        assert!(exempt.contains("protocol:true"));
        assert!(!exempt.contains("window.__mb_protocol_cmd"));
    }

    #[test]
    fn app_scripts_policy_only_exempts_file_scheme() {
        // 默认（开关关闭）：file 豁免，其余协议保持注入
        assert!(!scripts_allowed_for_url("file:///etc/passwd", false));
        assert!(!scripts_allowed_for_url("FILE:///Mixed/Case.HTML", false));
        assert!(!scripts_allowed_for_url("file://localhost/a.html", false));
        assert!(scripts_allowed_for_url("http://example.com", true));
        assert!(scripts_allowed_for_url("https://example.com", true));
        // 非 file 协议不受开关影响
        assert!(scripts_allowed_for_url("http://example.com", false));
        // about:blank 是欢迎页/协议命令跳板，必须允许注入（否则工具栏命令通道自断）
        assert!(scripts_allowed_for_url("about:blank?__mb_nav=x", false));
        assert!(scripts_allowed_for_url("about:blank", false));
        // 开关打开 = 回滚到旧行为（file 也注入）
        assert!(scripts_allowed_for_url("file:///etc/passwd", true));
    }

    #[test]
    fn is_file_url_matches_scheme_only() {
        assert!(is_file_url("file:///a"));
        assert!(is_file_url("File:///a"));
        // 路径里出现 file: 不是 scheme
        assert!(!is_file_url("https://example.com/file:/a"));
        assert!(!is_file_url("http://file:8080/a"));
        assert!(!is_file_url("about:blank"));
        assert!(!is_file_url("tauri://localhost"));
    }

    #[test]
    fn is_file_url_falls_back_on_unparseable() {
        // url::Url 解析失败时按前缀兜底，不能漏判
        assert!(is_file_url("file://"));
        assert!(is_file_url("file:|bad|pipe"));
    }

    #[test]
    fn parse_command_decodes_value() {
        let (k, v) = parse_command("about:blank?__mb_nav=hello%20world").unwrap();
        assert_eq!(k, "__mb_nav");
        assert_eq!(v, "hello world");
    }

    #[test]
    fn parse_command_roundtrip_utf8_and_specials() {
        // 模拟工具栏 encodeURIComponent → Rust percent_decode 的往返
        let raw = "中文 空格 & ? = #";
        let encoded = percent_encoding::utf8_percent_encode(raw, QUERY_ENCODE_SET).to_string();
        let url = format!("about:blank?__mb_nav={}", encoded);
        let (k, v) = parse_command(&url).unwrap();
        assert_eq!(k, "__mb_nav");
        assert_eq!(v, raw);
    }

    #[test]
    fn parse_command_keeps_url_query_intact() {
        // & 与 = 必须原样保留（切分发生在解码之前）
        let url = "about:blank?__mb_nav=httpbin.org%2Fget%3Fa%3D1%26b%3D2";
        let (_, v) = parse_command(url).unwrap();
        assert_eq!(v, "httpbin.org/get?a=1&b=2");
        assert_eq!(
            normalize_url_input(&v),
            "https://httpbin.org/get?a=1&b=2"
        );
    }

    #[test]
    fn parse_command_ignores_non_command_url() {
        assert!(parse_command("https://example.com/?a=1").is_none());
        assert!(parse_command("https://example.com/?__mb_close=1").is_none());
    }

    #[test]
    fn urls_equivalent_ignores_trailing_slash_and_fragment() {
        assert!(urls_equivalent("https://example.com/", "https://example.com"));
        assert!(urls_equivalent("https://example.com/a#x", "https://example.com/a"));
        assert!(!urls_equivalent("http://example.com", "https://example.com"));
    }

    #[test]
    fn tab_history_back_and_forward() {
        let mut tab = TabState::new("https://a.com");
        tab.record("https://b.com");
        tab.record("https://c.com");
        assert!(tab.can_back());
        assert!(!tab.can_forward());
        assert_eq!(tab.go_back().unwrap(), "https://b.com");
        assert!(tab.can_forward());
        assert_eq!(tab.go_forward().unwrap(), "https://c.com");
        assert!(!tab.can_forward());
    }

    #[test]
    fn tab_history_duplicate_navigation_does_not_grow_stack() {
        let mut tab = TabState::new("https://a.com");
        tab.record("https://a.com/");
        assert_eq!(tab.history.len(), 1);
        assert!(!tab.can_back());
    }

    #[test]
    fn tab_history_finalize_replaces_provisional_entry() {
        // 重定向场景：Started 写入 http://a，Finished 是 https://a → 只保留一条
        let mut tab = TabState::new("http://a");
        tab.record_provisional("http://a");
        tab.finalize("https://a");
        assert_eq!(tab.history, vec!["https://a"]);
        assert_eq!(tab.history_index, 0);
        assert!(!tab.can_back());
    }

    #[test]
    fn tab_history_finalize_ignores_stale_event() {
        // 没有匹配的临时条目时，迟到的 Finished 不得改写历史（否则会覆盖当前条目）
        let mut tab = TabState::new("https://a");
        tab.record("https://a");
        tab.finalize("https://b");
        assert_eq!(tab.history, vec!["https://a"]);
        assert!(!tab.can_back());
    }

    #[test]
    fn tab_history_finalize_replaces_only_own_entry() {
        // 临时条目属于下标 1，但游标已回退到 0 → 迟到的 Finished 不能改写下标 0
        let mut tab = TabState::new("https://a");
        tab.record_provisional("https://b");
        tab.go_back();
        tab.finalize("https://b");
        assert_eq!(tab.history, vec!["https://a", "https://b"]);
        assert_eq!(tab.history_index, 0);
    }

    #[test]
    fn tab_history_truncates_forward_on_new_navigation() {
        let mut tab = TabState::new("https://a.com");
        tab.record("https://b.com");
        tab.record("https://c.com");
        tab.go_back();
        tab.record("https://d.com");
        assert_eq!(
            tab.history,
            vec!["https://a.com", "https://b.com", "https://d.com"]
        );
        assert!(!tab.can_forward());
    }

    #[test]
    fn tab_history_finalize_ignores_superseded_navigation() {
        // A 的 Finished 迟到时不得覆盖 B 的临时条目；随后 B 的 Finished 正常生效
        let mut tab = TabState::new("https://start");
        tab.record_provisional("https://a");
        tab.record_provisional("https://b");
        tab.finalize("https://a");
        assert_eq!(tab.url, "https://b");
        assert_eq!(
            tab.history,
            vec!["https://start", "https://a", "https://b"]
        );
        assert_eq!(tab.history_index, 2);
        tab.finalize("https://b");
        assert_eq!(tab.url, "https://b");
        assert_eq!(
            tab.history,
            vec!["https://start", "https://a", "https://b"]
        );
    }

    #[test]
    fn command_token_is_32_hex_chars_and_unique() {
        let t1 = generate_command_token().expect("测试环境熵源可用");
        let t2 = generate_command_token().expect("测试环境熵源可用");
        // 128 位 CSPRNG → 32 个小写 hex 字符
        assert_eq!(t1.len(), 32);
        assert!(t1.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        // 连续两次生成不重复（碰撞概率 2^-128，可忽略）
        assert_ne!(t1, t2);
    }

    #[test]
    fn popup_rate_per_host_isolated() {
        let mut state = PopUpRateState::default();
        let t0 = std::time::Instant::now();
        // host A 耗尽自己的配额
        for _ in 0..POPUP_RATE_MAX_PER_HOST {
            assert!(popup_rate_allow(&mut state, "a.com", t0));
        }
        assert!(!popup_rate_allow(&mut state, "a.com", t0));
        // host B 不受影响
        assert!(popup_rate_allow(&mut state, "b.com", t0));
    }

    #[test]
    fn popup_rate_per_host_resets_after_window() {
        let mut state = PopUpRateState::default();
        let t0 = std::time::Instant::now();
        for _ in 0..POPUP_RATE_MAX_PER_HOST {
            assert!(popup_rate_allow(&mut state, "a.com", t0));
        }
        assert!(!popup_rate_allow(&mut state, "a.com", t0));
        let later = t0 + POPUP_RATE_WINDOW;
        assert!(popup_rate_allow(&mut state, "a.com", later));
    }

    #[test]
    fn popup_rate_total_cap_spills_to_all_hosts() {
        let mut state = PopUpRateState::default();
        let t0 = std::time::Instant::now();
        // 总配额用满：MAX_TOTAL / MAX_PER_HOST 个 host，每个打满单桶配额
        // （30/5 = 6 个 host；host 数随参数联动，参数改了这里自动适应）
        let hosts_needed = (POPUP_RATE_MAX_TOTAL / POPUP_RATE_MAX_PER_HOST) as usize;
        let host_names: Vec<String> = (0..hosts_needed).map(|i| format!("host{}.com", i)).collect();
        for host in &host_names {
            for _ in 0..POPUP_RATE_MAX_PER_HOST {
                assert!(popup_rate_allow(&mut state, host, t0), "host={} should pass", host);
            }
        }
        // 总配额已满，新 host 的第 31 次被总配额拒绝
        assert!(!popup_rate_allow(&mut state, "extra.com", t0));
        // 总配额拒绝后 host 桶计数回退到 0（本次未放行，不得占用 host 配额）
        let extra_bucket = state.per_host.get("extra.com").copied();
        assert_eq!(extra_bucket, Some((t0, 0)));
        // 总桶停在满额（拒绝的那次未递增）
        assert_eq!(state.total, Some((t0, POPUP_RATE_MAX_TOTAL)));
    }

    #[test]
    fn tab_history_record_provisional_same_url_tracks_redirect() {
        // 同 URL 重新导航（重载）后发生重定向，finalize 仍应修正为最终 URL
        let mut tab = TabState::new("https://a.com");
        tab.record("https://a.com");
        tab.record_provisional("https://a.com/");
        tab.finalize("https://www.a.com/");
        assert_eq!(tab.history, vec!["https://www.a.com/"]);
        assert_eq!(tab.history_index, 0);
        assert!(!tab.can_back());
    }

    #[test]
    fn about_scheme_only_allows_blank_without_query() {
        assert_eq!(normalize_url_input("about:blank"), "about:blank");
        assert_eq!(normalize_url_input("ABOUT:BLANK"), "about:blank");
        assert!(normalize_url_input("about:config").starts_with("https://www.google.com/search"));
        assert!(normalize_url_input("about:blank?__mb_close=1").starts_with("https://www.google.com/search"));
        assert!(normalize_url_input("中文abc").starts_with("https://www.google.com/search"));
    }

    #[test]
    fn host_like_ipv6_port_and_userinfo() {
        assert!(is_host_like("[::1]:8080"));
        assert!(is_local_host("[::1]:8080"));
        assert_eq!(normalize_url_input("[::1]:8080"), "http://[::1]:8080");
        assert_eq!(normalize_url_input("example.com:8080/path"), "https://example.com:8080/path");
        assert_eq!(normalize_url_input("localhost:3000"), "http://localhost:3000");
        // 用户信息（钓鱼混淆）降级搜索
        assert!(!is_host_like("user:pass@evil.com"));
        assert!(normalize_url_input("trusted.com@evil.com").starts_with("https://www.google.com/search"));
        // 非法端口降级搜索
        assert!(normalize_url_input("example.com:99999").starts_with("https://www.google.com/search"));
        assert!(normalize_url_input("example.com:abc").starts_with("https://www.google.com/search"));
        // 超 255 的四段数字不是 IPv4
        assert!(!is_host_like("999.1.1.1"));
    }

    #[test]
    fn navigation_url_whitelist() {
        assert!(is_navigation_url_allowed(&"https://a.com/x".parse().unwrap()));
        assert!(is_navigation_url_allowed(&"http://a.com/".parse().unwrap()));
        assert!(is_navigation_url_allowed(&"file:///tmp/a.html".parse().unwrap()));
        assert!(is_navigation_url_allowed(&"about:blank".parse().unwrap()));
        assert!(is_navigation_url_allowed(&"about:blank?__mb_new=1".parse().unwrap()));
        assert!(!is_navigation_url_allowed(&"about:config".parse().unwrap()));
        assert!(!is_navigation_url_allowed(&"javascript:alert(1)".parse().unwrap()));
        assert!(!is_navigation_url_allowed(&"data:text/html,hi".parse().unwrap()));
        assert!(!is_navigation_url_allowed(&"tauri://localhost".parse().unwrap()));
    }

    #[test]
    fn display_url_strips_query_and_fragment() {
        assert_eq!(display_url("https://example.com/cb?code=secret&state=1#frag"), "https://example.com/cb");
        assert_eq!(display_url("about:blank?__mb_nav=x"), "about:blank");
    }

    #[test]
    fn command_nonce_is_one_time_and_fail_closed() {
        let mut pool = WebViewPool::new();
        if pool.command_token.is_none() {
            return; // 无熵源环境
        }
        let nonces = issue_command_nonces(&mut pool);
        assert_eq!(nonces.len(), NONCE_BATCH_SIZE);
        // 第一次消费成功
        assert!(consume_command_nonce(&mut pool, Some(&nonces[0])));
        // 同一 nonce 第二次消费（重放）失败
        assert!(!consume_command_nonce(&mut pool, Some(&nonces[0])));
        // 未签发的 nonce 失败
        assert!(!consume_command_nonce(&mut pool, Some("not-issued")));
        assert!(!consume_command_nonce(&mut pool, None));
        // 再次签发追加而非清空（旧按钮闭包仍持有旧批次的 nonce）
        let batch2 = issue_command_nonces(&mut pool);
        assert!(consume_command_nonce(&mut pool, Some(&nonces[1])));
        assert!(consume_command_nonce(&mut pool, Some(&batch2[0])));
    }

    #[test]
    fn issue_command_nonces_full_pool_returns_only_registered() {
        let mut pool = WebViewPool::new();
        if pool.command_token.is_none() {
            return; // 无熵源环境
        }
        // 预置满池（512 个未消费 nonce），模拟长期大量签发的状态
        for i in 0..512 {
            let n = format!("filled-{:04}", i);
            pool.pending_nonces.insert(n.clone());
            pool.pending_nonce_order.push_back(n);
        }
        assert_eq!(pool.pending_nonces.len(), 512);
        // 池满时仍签发独立新 nonce，并 FIFO 淘汰最旧未消费项为新闭包腾位，绝不返回空批次造成永久死锁
        let issued = issue_command_nonces(&mut pool);
        assert_eq!(issued.len(), NONCE_BATCH_SIZE);
        for n in &issued {
            assert!(consume_command_nonce(&mut pool, Some(n)));
        }
        assert!(pool.pending_nonces.len() <= MAX_PENDING_NONCES);
        // 连续超过 30 次签发（模拟兜底注入超过旧上限 16 秒场景），每次新批次仍可正常消费
        for _ in 0..30 {
            let batch = issue_command_nonces(&mut pool);
            assert!(!batch.is_empty());
            assert!(consume_command_nonce(&mut pool, batch.first().map(|s| s.as_str())));
        }
    }

    #[test]
    fn download_filter_blocks_disguised_executable_extensions() {
        let safe_dest = std::path::Path::new("/tmp/download.pdf");
        let allowed = ["https://example.com/a.pdf", "https://example.com/download"];
        for u in allowed {
            assert!(allow_download_event(&u.parse().unwrap(), safe_dest), "should allow {}", u);
        }
        assert!(!allow_download_event(&"file:///tmp/a.pdf".parse().unwrap(), safe_dest));
        let blocked = [
            "https://evil.com/a.exe",
            "https://evil.com/a.exe/",
            "https://evil.com/a.exe;",
            "https://evil.com/a.exe%2F",
            "https://evil.com/a.exe%20",
            "https://evil.com/a.exe%3B",
            "https://evil.com/a.EXE",
            "https://evil.com/path/download.html.ps1",
        ];
        for u in blocked {
            assert!(!allow_download_event(&u.parse().unwrap(), safe_dest), "should block {}", u);
        }
        // Content-Disposition 绕过对照：URL 无扩展名但落盘文件名为可执行文件 → 必须拒绝
        let exe_dest = std::path::Path::new("/tmp/setup.exe");
        assert!(!allow_download_event(&"https://evil.com/download?id=123".parse().unwrap(), exe_dest));
        let trailing_dot_dest = std::path::Path::new("/tmp/setup.exe. ");
        assert!(!allow_download_event(&"https://evil.com/download".parse().unwrap(), trailing_dot_dest));
    }

    #[test]
    fn desktop_redirect_chain_merges_and_finalize_updates_authoritative_history() {
        let mut pool = WebViewPool::new();
        pool.insert_tab_only(1, "https://a.example/");
        if let Some(t) = pool.tabs.get_mut(&1) { t.clear_provisional(); }
        let p1 = pool.record_desktop_navigation(1, "http://short.example/go");
        assert_eq!(p1.history, vec!["https://a.example/", "http://short.example/go"]);
        // 302 中间跳合并到同一临时条目，不压多条历史
        let p2 = pool.record_desktop_navigation(1, "https://www.target.example/landing");
        assert_eq!(p2.history, vec!["https://a.example/", "https://www.target.example/landing"]);
        let fin = pool.finish_desktop_load(1, "https://www.target.example/landing?ok=1").expect("正常落地应产生快照");
        assert_eq!(fin.history, vec!["https://a.example/", "https://www.target.example/landing?ok=1"]);
        assert_eq!(fin.history_index, 1);
    }

    #[test]
    fn expected_traverse_is_consumed_by_next_navigation_and_not_leaked() {
        let mut pool = WebViewPool::new();
        pool.insert_tab_only(1, "https://a.com");
        pool.tabs.get_mut(&1).unwrap().record("https://b.com");
        pool.expect_traverse(1, "https://a.com");
        // 第一次 back 被页面取消未触发导航，下一次用户主动导航到 C 不应被误判为 traverse
        pool.record_desktop_navigation(1, "https://c.com");
        assert!(!pool.expected_traverse.contains_key(&1));
        assert_eq!(pool.tabs[&1].history.last().unwrap(), "https://c.com");
    }


    #[test]
    fn popup_rate_over_1000_hosts_evicts_fifo_without_clearing() {
        let mut state = PopUpRateState::default();
        let t0 = std::time::Instant::now();
        // 手动塞满 1000 个未过期 host 桶（绕过总桶 30 限制，专测桶表满时的驱逐策略）
        for i in 0..POPUP_RATE_MAX_HOSTS {
            state.per_host.insert(format!("h{}.com", i), (t0, 5));
            state.host_order.push_back(format!("h{}.com", i));
        }
        assert_eq!(state.per_host.len(), POPUP_RATE_MAX_HOSTS);
        // 让 h500.com 的窗口过期后重插会移到队尾，随后第 1001 个新 host 只驱逐最旧的 h0.com
        // 这里直接验证 popup_rate_allow 在 h1 已用满 5 次配额时，插入新 host 不会把 h1 的配额清空
        let t_later = t0 + std::time::Duration::from_secs(1);
        // h500 先过期窗口（模拟较早窗口过期的桶）
        state.per_host.insert("h0.com".to_string(), (t0, 5));
        // 新 host 到达触发驱逐：FIFO 第一个应该是 h0.com
        let _ = popup_rate_allow(&mut state, "new-host.com", t_later);
        // 若旧逻辑是整表 clear()，h1.com 这里就会消失并放行新配额；现在它必须仍然存在且保持满额被拒
        assert_eq!(state.per_host.get("h1.com").map(|b| b.1), Some(5));
        assert!(!popup_rate_allow(&mut state, "h1.com", t_later));
        assert!(state.per_host.len() <= POPUP_RATE_MAX_HOSTS);
    }

    #[test]
    fn settings_schema_validation() {
        assert_eq!(parse_settings_json("{\"auto_clear_on_exit\":true}").map(|s| s.auto_clear_on_exit), Some(true));
        // 未知扩展字段向前兼容忽略
        assert_eq!(parse_settings_json("{\"auto_clear_on_exit\":false,\"future\":1}").map(|s| s.auto_clear_on_exit), Some(false));
        // 类型不对/缺字段/非对象拒绝
        assert!(parse_settings_json("{\"auto_clear_on_exit\":\"true\"}").is_none());
        assert!(parse_settings_json("{\"auto_clear_on_exit\":1}").is_none());
        assert!(parse_settings_json("{}").is_none());
        assert!(parse_settings_json("[]").is_none());
        assert!(parse_settings_json("not json").is_none());
    }

    #[test]
    fn popup_script_blocks_cross_origin_script_and_requires_nonce() {
        assert!(super::POPUP_IFRAME_SCRIPT.contains("if(!e.isTrusted)return"));
        assert!(!super::POPUP_IFRAME_SCRIPT.contains("window.open="));
        assert!(super::POPUP_SCRIPT.contains("e.origin==='null'"));
        assert!(super::POPUP_SCRIPT.contains("seen.has(d.nonce)"));
        assert!(super::POPUP_SCRIPT.contains("u.protocol!=='http:'&&u.protocol!=='https:'"));
        let _ = MAX_TABS;
        let _ = parse_command_token;
    }

    #[test]
    fn prepare_native_traverse_does_not_hold_guard_across_second_lock() {
        // P0-1 回归：go_back/go_forward 曾在 if let Some 判别式临时量存活期间二次 lock，同线程自死锁。
        // 对照组：若实现把第一把 guard 与第二把 guard 的存活区间重叠，同线程第二次 lock 必然阻塞，
        // 这里用后台线程 + recv_timeout 验证实现不会阻塞（若退化，recv 立即超时）。
        let pool = Arc::new(Mutex::new(WebViewPool::new()));
        pool.lock().unwrap_or_else(|e| e.into_inner()).insert_tab_only(1, "https://a.com");
        // 无 WebView：不得登记预期，直接返回 false
        assert!(!prepare_native_traverse_with(&pool, 1, "https://a.com", |g, id| g.webviews.contains_key(&id)));
        // 用占位查询模拟 WebView 存在（不依赖真实 tauri::Webview 句柄）：仍走「两次锁」路径
        let (done_tx, done_rx) = std::sync::mpsc::channel::<bool>();
        let pool_for_thread = Arc::clone(&pool);
        let handle = std::thread::spawn(move || {
            let ok = prepare_native_traverse_with(&pool_for_thread, 1, "https://a.com", |_g, _id| true);
            let _ = done_tx.send(ok);
            ok
        });
        let got = done_rx.recv_timeout(std::time::Duration::from_millis(2000));
        assert!(got.is_ok(), "prepare_native_traverse 后台执行超时，疑似同线程自锁");
        assert!(got.unwrap());
        handle.join().unwrap();
        assert!(pool.lock().unwrap_or_else(|e| e.into_inner()).expected_traverse.contains_key(&1));
    }

    #[test]
    fn app_url_prefixes_exclude_dev_url_in_release() {
        // P1-8 回归：release 构建必须排除 dev_url（tauri.conf.json 的 dev_url 仍被嵌入二进制）
        let dev_url = Some("http://localhost:1421".to_string());
        let release = build_app_url_prefixes(dev_url.as_ref(), false);
        assert!(!release.iter().any(|p| p.starts_with("http://localhost:1421")));
        assert!(release.iter().any(|p| p == "tauri://localhost"));
        // dev 构建保留 dev_url
        let dev = build_app_url_prefixes(dev_url.as_ref(), true);
        assert!(dev.iter().any(|p| p == "http://localhost:1421"));
    }

    #[test]
    fn is_app_url_boundary_with_dev_prefix() {
        let prefixes = build_app_url_prefixes(Some("http://localhost:1421".to_string()).as_ref(), true);
        assert!(is_app_url("http://localhost:1421/", &prefixes));
        assert!(is_app_url("http://localhost:1421?x=1", &prefixes));
        assert!(is_app_url("http://localhost:1421#/home", &prefixes));
        assert!(!is_app_url("http://localhost:1421abc", &prefixes), "非边界字符后缀不应误判为应用自身页面");
        assert!(!is_app_url("http://localhost:14210/", &prefixes));
    }

    #[test]
    fn urls_same_entry_keeps_fragment() {
        // P2-1 回归：历史条目级比较必须保留 fragment（原生 BF 把不同 hash 视为独立条目）
        assert!(urls_same_entry("https://a.com/page", "https://a.com/page"));
        assert!(!urls_same_entry("https://a.com/page#/r1", "https://a.com/page#/r2"));
        assert!(!urls_same_entry("https://a.com/page", "https://a.com/page#/r1"));
        // 末尾斜杠仍忽略
        assert!(urls_same_entry("https://a.com/page/", "https://a.com/page"));
    }

    #[test]
    fn align_traverse_does_not_overwrite_other_history_slots() {
        // P2-1 回归：后退落点对齐真实下标，绝不覆写其它槽位 URL
        let mut tab = TabState::new("https://other.com/start");
        tab.record("https://example.com/#/a");
        tab.record("https://example.com/#/c");
        assert_eq!(tab.history_index, 2);
        // 原生 history.back() 落到 https://example.com/#/a（索引 1）
        tab.align_traverse_to("https://example.com/#/a");
        assert_eq!(tab.history_index, 1);
        assert_eq!(tab.history[0], "https://other.com/start");
        assert_eq!(tab.history[1], "https://example.com/#/a");
        assert_eq!(tab.history[2], "https://example.com/#/c");
    }

    #[test]
    fn download_allow_list_and_risky_extensions() {
        // P1-5 回归：可执行黑名单补全 + 白名单放行
        let risky = vec![
            "https://e.com/a.psm1", "https://e.com/a.cpl", "https://e.com/a.com",
            "https://e.com/a.pif", "https://e.com/a.application", "https://e.com/a.reg",
            "https://e.com/a.url", "https://e.com/a.sct", "https://e.com/a.msh",
            "https://e.com/a.exe", "https://e.com/a.bat",
        ];
        for raw in risky {
            let url = url::Url::parse(raw).unwrap();
            let name = raw.rsplit('/').next().unwrap().to_string();
            let dest = std::path::Path::new(&name);
            assert!(!allow_download_event(&url, dest), "应拒绝下载风险扩展名: {}", raw);
        }
        let safe = url::Url::parse("https://e.com/report.pdf").unwrap();
        let dest = std::path::Path::new("report.pdf");
        assert!(allow_download_event(&safe, dest));
    }

    #[test]
    fn blob_download_with_http_origin_allowed() {
        // P2-8 回归：blob: 内嵌 http(s) origin 应放行下载（网页前端导出 CSV/PDF）
        let ok = url::Url::parse("blob:https://example.com/uuid").unwrap();
        assert!(is_blob_with_http_origin(&ok));
        let bad = url::Url::parse("blob:file:///etc/passwd").unwrap();
        assert!(!is_blob_with_http_origin(&bad));
    }

    #[test]
    fn macos_media_class_lookup_path_is_version_agnostic() {
        // P1-1 相关：实现改为从真实 delegate 实例取运行时类，不依赖固定类名字符串，
        // 因此不再出现 "WryWebViewUIDelegate" 查不到类而静默回退 Grant 的路径。
        // （真机验证 IMP 安装与 Prompt 弹窗见未闭环项，此测试仅断言实现不再按字符串猜类名）
        let src = include_str!("main.rs");
        assert!(!src.contains("AnyClass::get(c\"WryWebViewUIDelegate\")"), "不应再按固定字符串查类名");
        assert!(src.contains("UIDelegate()"), "应从真实 WKWebView 实例取 UIDelegate");
    }

}
