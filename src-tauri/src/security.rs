use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

use crate::state::WebViewPool;

/// 弹窗频控窗口：10 秒内最多允许 5 次 window.open
/// 页面（含跨域 iframe）可在无用户手势下请求开新标签，不限频会被广告页刷满 MAX_TABS
/// 按 host 分桶计数：单页面耗尽自己的配额不影响其他标签的正常弹窗；
/// 另设进程总配额兜底（防止多站点同时刷满 MAX_TABS）
pub(crate) const POPUP_RATE_WINDOW: std::time::Duration = std::time::Duration::from_secs(10);
pub(crate) const POPUP_RATE_MAX_PER_HOST: u32 = 5;
/// 总配额 30：覆盖 10 标签 × 3 弹窗/10s 的正常多标签场景，仍远低于 MAX_TABS(10) 刷满所需
pub(crate) const POPUP_RATE_MAX_TOTAL: u32 = 30;
// HashMap::new 非 const fn，无法用于 static 初始化——用 OnceLock 延迟构造（首次访问时初始化一次）
static POPUP_RATE_STATE: std::sync::OnceLock<Mutex<PopUpRateState>> = std::sync::OnceLock::new();

#[derive(Default)]
pub(crate) struct PopUpRateState {
    /// host → (窗口起点, 计数)
    pub(crate) per_host: HashMap<String, (std::time::Instant, u32)>,
    /// host 插入顺序（配合 per_host 做 FIFO 驱逐；桶重建时压入队尾）
    pub(crate) host_order: VecDeque<String>,
    /// 进程总配额
    pub(crate) total: Option<(std::time::Instant, u32)>,
}

/// host 桶硬上限（内存兜底）
pub(crate) const POPUP_RATE_MAX_HOSTS: usize = 1000;

/// 取频控状态（首次调用时构造）；锁中毒恢复同 lock_pool 约定
fn popup_rate_state() -> &'static Mutex<PopUpRateState> {
    POPUP_RATE_STATE.get_or_init(|| Mutex::new(PopUpRateState::default()))
}

/// 弹窗频控核心判定（独立成纯函数便于单测）：
/// host 桶与总桶各自独立滑动窗口，窗口过期重置；桶数量上限防止 Map 无限增长。
/// 达到 1000 桶上限时按插入顺序 FIFO 驱逐最旧 host，绝不整表 clear——
/// 整表清空会让恶意页面先用随机子域名刷满 1000 桶清空全部配额再重复弹窗。
pub(crate) fn popup_rate_allow(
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
pub(crate) fn popup_rate_limit_allow(source_url: &str, target_url: &str) -> bool {
    fn host_of(u: &str) -> Option<String> {
        url::Url::parse(u).ok().and_then(|parsed| parsed.host_str().map(str::to_ascii_lowercase)).filter(|h| !h.is_empty())
    }
    let host = host_of(source_url)
        .or_else(|| host_of(target_url))
        .unwrap_or_else(|| "__no_host__".to_string());
    let mut guard = popup_rate_state().lock().unwrap_or_else(|e| e.into_inner());
    popup_rate_allow(&mut guard, &host, std::time::Instant::now())
}

/// 解析 about:blank?__mb_xxx=yyy 协议命令
/// url crate 的 query_pairs 对 about: scheme 不友好，这里手工切分并做百分号解码
/// 只认 about: URL 且 __mb_ 前缀的 key，避免把普通页面的查询串误当成命令。
/// 注意：WebKitGTK 没有隔离 JS 世界，外部页面仍可自行导航到 about:blank?__mb_xxx=1
/// 来触发命令（架构固有局限）；这里只能保证状态完整性——未知标签 id 一律忽略
pub(crate) fn parse_command(url: &str) -> Option<(String, String)> {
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
pub(crate) fn parse_command_token(url: &str) -> Option<String> {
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
pub(crate) const NONCE_BATCH_SIZE: usize = 32;
/// 已消费 nonce 黑名单上限（超出 FIFO 淘汰最旧）
pub(crate) const MAX_CONSUMED_NONCES: usize = 512;
/// 未消费 nonce 池硬上限（超出 FIFO 驱逐最旧未消费 nonce）
pub(crate) const MAX_PENDING_NONCES: usize = 512;

/// 生成一批一次性命令 nonce（CSPRNG 16 字节 hex）
pub(crate) fn generate_nonces(count: usize) -> Vec<String> {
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
pub(crate) fn consume_command_nonce(g: &mut WebViewPool, nonce: Option<&str>) -> bool {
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
pub(crate) fn issue_command_nonces(g: &mut WebViewPool) -> Vec<String> {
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
pub(crate) fn parse_command_nonce(url: &str) -> Option<String> {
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
pub(crate) fn constant_time_eq(a: &str, b: &str) -> bool {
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
pub(crate) fn is_app_url(url: &str, prefixes: &[String]) -> bool {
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
pub(crate) fn is_file_url(url: &str) -> bool {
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
pub(crate) fn build_app_url_prefixes(dev_url: Option<&String>, is_dev_build: bool) -> Vec<String> {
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
pub(crate) fn scripts_allowed_for_url(url: &str, allow_app_scripts_on_file: bool) -> bool {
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
pub(crate) fn app_scripts_on_file_allowed() -> bool {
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
pub(crate) fn app_scripts_allowed_for(url: &str) -> bool {
    scripts_allowed_for_url(url, app_scripts_on_file_allowed())
}

pub(crate) fn generate_command_token() -> Option<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).ok()?;
    Some(bytes.iter().map(|b| format!("{:02x}", b)).collect())
}

