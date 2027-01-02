use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use tauri::AppHandle;

use crate::security::{consume_command_nonce, issue_command_nonces, parse_command, is_app_url, NONCE_BATCH_SIZE};
use crate::settings::SessionSettings;
use crate::url_utils::{urls_equivalent, urls_same_entry, urls_same_origin};

pub(crate) static NEXT_TAB_ID: AtomicI32 = AtomicI32::new(1000);
/// 串行化 mac/win 子 webview 的创建，避免同 label 并发 add_child 冲突
pub(crate) static CREATE_LOCK: Mutex<()> = Mutex::new(());

/// serde_json 生成带引号的 JS 字符串字面量，自动转义 ' \ 等全部字符
pub(crate) fn js_string_literal(s: &str) -> String {
    serde_json::to_string(s).expect("String 序列化不会失败")
}

/// 取池锁：线程 panic 导致锁中毒时恢复数据，避免整个应用被毒锁拖垮
pub(crate) fn lock_pool(pool: &Arc<Mutex<WebViewPool>>) -> MutexGuard<'_, WebViewPool> {
    pool.lock().unwrap_or_else(|e| e.into_inner())
}

/// 取设置锁：同上
pub(crate) fn lock_settings(settings: &Arc<Mutex<SessionSettings>>) -> MutexGuard<'_, SessionSettings> {
    settings.lock().unwrap_or_else(|e| e.into_inner())
}

/// 原生弹窗窗口同时存活上限：弹窗独立于 pool.tabs（不占 MAX_TABS、不受 LRU 淘汰），需单独限总量
pub(crate) const MAX_NATIVE_POPUP_WINDOWS: usize = 30;
/// active_load / interrupted_loads 自动失效时间：覆盖慢站加载，又能在失败/取消后自愈
pub(crate) const LINUX_ACTIVE_LOAD_STALE_MS: u64 = 20_000;
/// Linux 中断加载忽略队列上限（按归属 tab_id + 时间戳记录，FIFO 驱逐）
pub(crate) const MAX_INTERRUPTED_LOADS: usize = 8;

/// 标签展示用 URL（用于注入到远程页面 JS realm 的 __MB_STATE__）：
/// 去掉 query / fragment，避免暴露 token/session 参数；限长 200 字符边界保护。
pub(crate) fn display_url(url: &str) -> String {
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
/// 最大标签数量限制
pub(crate) const MAX_TABS: usize = 10;

/// LRU 阈值：后台超过此数量的 tab 将触发 WebView 销毁
/// LRU 淘汰阈值：mac/win 后台标签保留独立 WebView，切回不重载。
/// 阈值取 10（与 MAX_TABS 一致）：极端情况最多 10 个 WebView（约 1-2GB 内存上限量级），
/// 消除「第 4 个标签一起就把第 1 个登录态/POST 页面销毁」的问题。
/// 回滚：`MINI_BROWSER_LRU_THRESHOLD=3` 启动前设置可恢复旧值 3。
pub(crate) const DEFAULT_LRU_THRESHOLD: usize = 10;

pub(crate) fn lru_threshold() -> usize {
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
pub(crate) fn native_popup_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("MINI_BROWSER_POPUP_MODE")
            .map(|v| v != "deny")
            .unwrap_or(true)
    })
}

/// 单个 tab 保留的最大历史条数，防止长时间浏览导致内存无限增长
pub(crate) const MAX_HISTORY: usize = 100;

/// 激活 tab 时返回的状态，指示前端是否需要重建 WebView
#[derive(Clone, serde::Serialize)]
pub(crate) struct ActivateResult {
    pub(crate) tab_id: i32,
    pub(crate) needs_recreate: bool,
    pub(crate) exists: bool,
}

#[derive(Clone, serde::Serialize)]
pub(crate) struct UrlPayload {
    pub(crate) tab_id: i32,
    pub(crate) url: String,
    /// Rust 权威历史栈快照（前端只镜像、不自行 push/guess）
    pub(crate) history: Vec<String>,
    pub(crate) history_index: usize,
}

impl UrlPayload {
    pub(crate) fn from_tab(tab_id: i32, tab: &TabState, url: String) -> Self {
        Self {
            tab_id,
            url,
            history: tab.history.clone(),
            history_index: tab.history_index,
        }
    }
}

#[derive(Clone, serde::Serialize)]
pub(crate) struct LoadingPayload {
    pub(crate) tab_id: i32,
    pub(crate) loading: bool,
}

#[derive(Clone, serde::Serialize)]
pub(crate) struct TabInfo {
    pub(crate) id: i32,
    /// 展示用脱敏 URL（不含 query/fragment）：__MB_STATE__ 写入远程页面 JS realm，
    /// 明文完整 URL 会让页面脚本读到其他标签 query 里的 token/session
    pub(crate) url: String,
    pub(crate) can_back: bool,
    pub(crate) can_forward: bool,
}

/// 单个标签页的导航状态：URL + 历史栈 + 游标
/// Linux 上所有标签共用一个 webview，历史必须由 Rust 侧按 tab 维护，
/// 否则后退会在标签之间串台（且协议跳转会残留在 webview 历史里形成死循环）
/// 被新导航取代的旧临时条目最多保留条数（用于识别迟到的 Finished 事件）
pub(crate) const MAX_SUPERSEDED_NAV: usize = 8;

pub(crate) struct TabState {
    pub(crate) url: String,
    pub(crate) history: Vec<String>,
    pub(crate) history_index: usize,
    /// 临时条目标记：(所属历史下标, 写入时的 URL)
    /// 只有该条目仍是当前条目时，才允许被 finalize 用页面最终 URL 改写，
    /// 避免迟到的 load 事件覆盖其它条目
    pub(crate) provisional: Option<(usize, String)>,
    /// 已被新导航取代、但尚未收到对应 Finished 的旧导航起始 URL
    /// 迟到的 Finished 若命中这里，说明它属于旧导航而非当前条目的重定向
    pub(crate) superseded: Vec<String>,
}

impl TabState {
    pub(crate) fn new(url: &str) -> Self {
        TabState {
            url: url.to_string(),
            history: vec![url.to_string()],
            history_index: 0,
            provisional: Some((0, url.to_string())),
            superseded: Vec::new(),
        }
    }

    /// 压栈一个新条目并截断前向分支
    pub(crate) fn push(&mut self, url: &str) {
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
    pub(crate) fn record(&mut self, url: &str) {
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
    pub(crate) fn update_hash_url(&mut self, url: &str) {
        self.url = url.to_string();
        if self.history_index < self.history.len() {
            self.history[self.history_index] = url.to_string();
        }
        self.provisional = None;
        self.superseded.clear();
    }

    /// 把当前条目同步到原生后退/前进落地后的真实 URL（地址栏/右键触发的原生 history 回退）
    pub(crate) fn sync_traverse_url(&mut self, url: &str) {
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

    pub(crate) fn find_history_index(&self, url: &str) -> Option<usize> {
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
    pub(crate) fn align_traverse_to(&mut self, url: &str) {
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
    pub(crate) fn record_provisional(&mut self, url: &str) {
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

    pub(crate) fn push_superseding_previous(&mut self, url: &str) {
        let old = self.url.clone();
        if !old.is_empty() && old != url && !urls_same_entry(&old, url) {
            self.mark_superseded(&old);
        }
        self.push(url);
        self.provisional = Some((self.history_index, url.to_string()));
    }

    /// 同标签替换/前进后退发起新恢复加载时登记被打断的旧 URL，供迟到 Finished 只读忽略
    pub(crate) fn mark_superseded(&mut self, prev_url: &str) {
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
    pub(crate) fn merge_redirect_into_provisional(&mut self, url: &str) {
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

    pub(crate) fn is_current_provisional_fragment_change(&self, url: &str) -> bool {
        self.provisional.as_ref().map(|(_, started)| {
            urls_equivalent(started, url) && !urls_same_entry(started, url)
        }).unwrap_or(false)
    }
    /// 取消当前临时条目标记（保留 URL，防止切走后迟到的 Finished 改写其它条目）
    pub(crate) fn clear_provisional(&mut self) {
        self.provisional = None;
    }

    /// 子 WebView 容器创建/重建完成：同步视图 URL 但不把首跳重复压入历史
    pub(crate) fn touch_native_view(&mut self, url: &str) {
        if !self.url.is_empty() && url != "about:blank" && urls_same_entry(&self.url, "about:blank") {
            self.url = url.to_string();
            if self.history.len() == 1 {
                self.history[0] = url.to_string();
            }
        }
    }

    /// 将当前游标所在条目设为临时条目并指向目标 URL（切标签/前进后退恢复视图用，不新增历史项）
    pub(crate) fn set_provisional_at_cursor(&mut self, url: &str, interrupted_prev_url: Option<&str>) {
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
    pub(crate) fn finalize(&mut self, url: &str) -> bool {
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

    pub(crate) fn can_back(&self) -> bool {
        self.history_index > 0
    }

    pub(crate) fn can_forward(&self) -> bool {
        self.history_index + 1 < self.history.len()
    }

    pub(crate) fn go_back(&mut self) -> Option<String> {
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

    pub(crate) fn go_forward(&mut self) -> Option<String> {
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

pub(crate) struct LinuxActiveLoad {
    pub(crate) tab_id: i32,
    /// 最近一次写入临时条目 / 已提交落地的 URL
    pub(crate) url: String,
    /// 本链是否已收到首个 Committed（首个 Committed 前出现的 URL 差异视为重定向落地；之后再来的 Started 才区分页内新导航）
    pub(crate) committed: bool,
    pub(crate) updated_at: std::time::Instant,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct InterruptedLoad {
    pub(crate) url: String,
    pub(crate) tab_id: i32,
    pub(crate) at: std::time::Instant,
}

pub(crate) struct WebViewPool {
    pub(crate) webviews: HashMap<i32, tauri::Webview>,
    pub(crate) tabs: HashMap<i32, TabState>,
    pub(crate) active_tab_id: Option<i32>,
    /// 标记 tab 的子 WebView 是否在 Rust 历史已有多条时被重建（原生 BF 列表已重置为单条）：
    /// 重建后必须直接 webview.navigate(url) 而不能依赖原生 history.back()，否则 eval 投递成功但画面不动。
    pub(crate) native_history_stale: HashSet<i32>,
    /// 手动浏览数据清理进行中：mac/win 阻止切换/新建/关闭标签，防止 VisGuard 恢复错标签或双 WebView 叠盖
    pub(crate) browsing_data_clearing_ui: bool,
    /// 标签展示顺序（按创建顺序，与 LRU 无关）
    pub(crate) tab_order: VecDeque<i32>,
    /// LRU 顺序：最近使用的在末尾，最久未使用的在开头
    pub(crate) lru_order: VecDeque<i32>,
    /// 内容区域在窗口中的位置（viewport 相对坐标，CSS 逻辑像素）
    pub(crate) content_x: f64,
    pub(crate) content_y: f64,
    pub(crate) content_width: f64,
    pub(crate) content_height: f64,
    /// 已打开开发者工具的标签页集合（切换 tab 时跟随隐藏/显示）
    /// 主 webview 最近一次导航到的 URL（load 事件不触发时用于兜底注入工具栏）
    pub(crate) last_page_url: String,
    /// 应用自身页面的 URL 前缀（dev server + 自定义协议）
    /// 必须精确匹配：不能用 "http://localhost" 前缀，否则浏览 localhost:3000 等本地站点时
    /// 会被当成应用自身页面 → 不注入工具栏、不记历史、兜底线程也跳过 → 该页完全不可用
    pub(crate) app_url_prefixes: Vec<String>,
    /// Linux 当前正在进行的加载链。
    /// wry 在 WebKit 加载失败/取消时不派发 Finished，因此每次读取时检查超时自动失效，避免悬挂污染后续记账。
    pub(crate) active_load: Option<LinuxActiveLoad>,
    /// 被标签切换打断、尚未收到 Finished 的旧加载链（FIFO VecDeque，存 (URL, 原归属 tab_id)，上限 4）：
    /// 不用 URL 做 HashMap key——两个标签同时加载同一 URL 时会互相覆盖。驱逐严格先进先出。
    pub(crate) interrupted_loads: VecDeque<InterruptedLoad>,
    /// 递增计数：每次消费命令 nonce 自增，纳入工具栏签名防止慢页面耗尽 nonce 后工具栏永久失灵
    pub(crate) nonce_epoch: u64,
    /// Linux 页内 BackForward 的下一跳 URL。decide-policy 先于 Started 到达；
    /// 已被同一次 Started 消费后清空，不与一次性布尔 hint 串行混用。
    pub(crate) linux_bf_next: Option<String>,
    /// Linux 内部清理导航到 about:blank 时抑制加载状态机，
    /// 避免内部恢复步骤被当成用户导航写入当前标签历史。
    pub(crate) suppress_linux_load_events: bool,
    /// mac/win：由 go_back_tab/go_forward_tab 发起的原生历史导航预期 URL（一次性消费，
    /// 用于 `on_navigation` 回调时区分「本次来自后退/前进」与「新发起导航」——不靠 URL 相邻猜测）
    pub(crate) expected_traverse: HashMap<i32, (String, std::time::Instant)>,
    /// 全局单调递增导航序号：每次 upsert_tab 递增，弹窗携带发起时的值供校验迟到请求
    pub(crate) nav_seq_counter: u64,
    /// 已签发的弹窗一次性 token → (绑定目标 URL, 签发时来源标签 nav_seq)
    pub(crate) popup_tokens: HashMap<String, (String, u64)>,
    pub(crate) popup_token_order: VecDeque<String>,
    /// Linux 协议命令会话 token（不暴露给页面全局变量，只注入到脚本闭包）
    /// None = 熵源不可用，协议命令校验恒失败（fail-closed：工具栏命令全部失效但不崩溃）
    pub(crate) command_token: Option<String>,
    /// 已签发给页面、尚未消费的命令一次性 nonce 池（用于防命令 URL 重放）
    pub(crate) pending_nonces: HashSet<String>,
    /// pending_nonces 的插入顺序队列（用于超上限时 FIFO 驱逐最旧未消费 nonce）
    pub(crate) pending_nonce_order: VecDeque<String>,
    /// 已消费过的 nonce 黑名单（有限容量 FIFO，防老 URL 再次重放）
    pub(crate) consumed_nonces: HashSet<String>,
    pub(crate) consumed_nonce_order: VecDeque<String>,
    /// 最近一次签发新 nonce 批次时的工具栏状态签名与页面 URL：2s 兜底重注入若签名与页面均未变，
    /// 工具栏脚本会在 DOM 签名比对后直接 return（不重建按钮），无需签发新 nonce
    pub(crate) last_nonce_issue_sig: String,
}

impl WebViewPool {
    pub(crate) fn new() -> Self {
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
    pub(crate) fn upsert_tab(&mut self, tab_id: i32, url: &str) {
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
    pub(crate) fn insert(&mut self, tab_id: i32, url: &str, webview: tauri::Webview) -> Option<tauri::Webview> {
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

    pub(crate) fn insert_tab_only(&mut self, tab_id: i32, url: &str) {
        self.native_history_stale.insert(tab_id);
        self.upsert_tab(tab_id, url);
    }

    pub(crate) fn remove(&mut self, tab_id: i32) -> Option<tauri::Webview> {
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
    pub(crate) fn remove_webview(&mut self, tab_id: i32) -> Option<tauri::Webview> {
        self.native_history_stale.insert(tab_id);
        self.expected_traverse.remove(&tab_id);
        self.webviews.remove(&tab_id)
    }

    /// LRU 淘汰：当 webview 数超过阈值时，摘除最久未使用的，返回待关闭的 webview（由调用方在锁外关闭）
    pub(crate) fn evict_lru(&mut self) -> Vec<tauri::Webview> {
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
    pub(crate) fn touch_lru(&mut self, tab_id: i32) {
        self.lru_order.retain(|&id| id != tab_id);
        self.lru_order.push_back(tab_id);
    }

    /// 检查 tab 的嵌入 webview 是否存在
    pub(crate) fn has_webview(&self, tab_id: i32) -> bool {
        self.webviews.contains_key(&tab_id)
    }

    pub(crate) fn tab_count(&self) -> usize {
        self.tabs.len()
    }

    pub(crate) fn set_active(&mut self, tab_id: i32) {
        self.active_tab_id = Some(tab_id);
        self.touch_lru(tab_id);
    }

    pub(crate) fn tab_url(&self, tab_id: i32) -> Option<String> {
        self.tabs.get(&tab_id).map(|t| t.url.clone())
    }

    /// mac/win on_navigation 专用：合并同一临时条目内的重定向链，不压多条中间历史；
    /// 后退/前进只依据显式 expected_traverse（或原生 back_forward 策略通知）对齐游标，不按相邻 URL 猜测。
    pub(crate) fn record_desktop_navigation(&mut self, tab_id: i32, url: &str) -> UrlPayload {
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
    pub(crate) fn expect_traverse(&mut self, tab_id: i32, url: &str) {
        self.expected_traverse.insert(tab_id, (url.to_string(), std::time::Instant::now()));
    }

    /// 清除期望标记（原生 history.back() 因跨文档加载失败未产生 on_navigation 时的兜底清理）
    pub(crate) fn clear_expected_traverse(&mut self, tab_id: i32) {
        self.expected_traverse.remove(&tab_id);
    }

    /// 原生页内后退/前进通知（Linux 通过只读 decide_policy BackForward 观察，或 expected_traverse 匹配）：
    /// 对齐游标但不改变 native_history_stale（页面确实自己走了原生 BF）。
    pub(crate) fn align_native_traverse(&mut self, tab_id: i32, url: &str) -> bool {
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
    pub(crate) fn begin_linux_load(&mut self, tab_id: i32, url: &str, push_new: bool) {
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

    pub(crate) fn record_interrupted_load(&mut self, url: String, tab_id: i32) {
        if url::Url::parse(&url).map(|u| u.scheme() == "about").unwrap_or(false) {
            return;
        }
        self.interrupted_loads.retain(|item| !(item.url == url && item.tab_id == tab_id));
        self.interrupted_loads.push_back(InterruptedLoad { url, tab_id, at: std::time::Instant::now() });
        while self.interrupted_loads.len() > MAX_INTERRUPTED_LOADS {
            self.interrupted_loads.pop_front();
        }
    }

    pub(crate) fn expire_stale_linux_load(&mut self) {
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
    pub(crate) fn handle_linux_started_with_kind(&mut self, url: &str, is_back_forward: bool) {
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

    pub(crate) fn handle_linux_started(&mut self, url: &str) {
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
    pub(crate) fn handle_linux_finished(&mut self, url: &str) -> Option<UrlPayload> {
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

    pub(crate) fn linux_finished_matches_load(&self, load: &LinuxActiveLoad, url: &str) -> bool {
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
    pub(crate) fn finish_desktop_load(&mut self, tab_id: i32, url: &str) -> Option<UrlPayload> {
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
    pub(crate) fn begin_navigation(&mut self, tab_id: i32, url: &str) {
        if let Some(tab) = self.tabs.get_mut(&tab_id) {
            tab.record_provisional(url);
        }
    }

    /// 导航完成：用最终 URL 修正临时条目
    pub(crate) fn finish_navigation(&mut self, tab_id: i32, url: &str) -> bool {
        if let Some(tab) = self.tabs.get_mut(&tab_id) {
            return tab.finalize(url);
        }
        false
    }

    pub(crate) fn go_back(&mut self, tab_id: i32) -> Option<String> {
        self.tabs.get_mut(&tab_id).and_then(|t| t.go_back())
    }

    pub(crate) fn go_forward(&mut self, tab_id: i32) -> Option<String> {
        self.tabs.get_mut(&tab_id).and_then(|t| t.go_forward())
    }
}

