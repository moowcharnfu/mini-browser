use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use tauri::{AppHandle, Manager};

use crate::clearing::{run_browsing_data_clear_wait, BROWSING_DATA_CLEAR_TIMEOUT, CLEAR_LATE_CALLBACK_GRACE};
use crate::log::redact_url;
use crate::popup::open_popup_tab;
use crate::scripts::{CTX_MENU_SCRIPT, CTX_MENU_REMOVE_SCRIPT, TOOLBAR_SCRIPT};
use crate::platform::open_devtools;
use crate::security::{
    app_scripts_allowed_for, constant_time_eq, consume_command_nonce, issue_command_nonces, parse_command,
    parse_command_token, parse_command_nonce,
};
use crate::settings::{apply_settings_and_persist, SessionSettings};
use crate::state::{
    NEXT_TAB_ID, display_url, js_string_literal, lock_pool, lock_settings, native_popup_enabled, TabInfo, WebViewPool, MAX_TABS,
};
use crate::url_utils::normalize_url_input;
use crate::state_actions::active_tab_url;
use crate::webview_actions::navigate_main_replace;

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
pub(crate) fn inject_toolbar(app: &AppHandle, page_url: &str, force: bool) {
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
pub(crate) fn build_toolbar_script(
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
pub(crate) enum LinuxCommandEffect {
    Navigate(String),
    RefreshToolbar,
    Handled,
}

pub(crate) struct LinuxCommandRequest {
    app: AppHandle,
    key: String,
    value: String,
}

pub(crate) static LINUX_COMMAND_TX: std::sync::OnceLock<std::sync::mpsc::Sender<LinuxCommandRequest>> =
    std::sync::OnceLock::new();

/// 启动单条 FIFO 命令工作线程：串行消费协议命令，避免多条 about:blank 命令并发交错导航，
/// 同时保证 token/nonce 的“校验消费”与“执行”严格一一对应。
pub(crate) fn start_linux_command_worker() {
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
pub(crate) fn try_dispatch_linux_command(app: &AppHandle, url: &str) -> bool {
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
pub(crate) fn handle_linux_command(app: &AppHandle, key: &str, value: &str) {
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
                if let Some(webview) = wv.get_webview(wv.label()) {
                    crate::platform::open_devtools(&webview);
                }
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

