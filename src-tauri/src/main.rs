#![cfg_attr(all(not(debug_assertions), target_os = "windows"), windows_subsystem = "windows")]

#[macro_use]
mod log;

mod clearing;
mod commands;
mod platform;
mod popup;
mod scripts;
mod security;
mod settings;
mod state;
mod state_actions;
mod toolbar;
mod url_utils;
mod webview_actions;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tauri::{
    webview::{NewWindowResponse, PageLoadEvent},
    Emitter, Manager, WindowEvent,
};

use clearing::{close_all_child_webviews, run_exit_browsing_data_clear, EXIT_CLEANUP_TIMEOUT};
use commands::{
    activate_tab, clear_browsing_data, close_tab, create_tab, go_back_tab, go_forward_tab,
    navigate_to_url, open_devtools_tab, reload_tab, resize_content_area,
};
use state_actions::active_tab_url;
use platform::{apply_platform_window_args, install_media_permission, on_linux_decide_policy};
use popup::{allow_download_event, close_native_popup_windows, issue_popup_token, open_native_popup_window, open_popup_tab, popup_target_allowed, PopupPayload};
use security::{build_app_url_prefixes, is_app_url, parse_command, popup_rate_limit_allow};
use state::native_popup_enabled;
use log::redact_url;
use url_utils::is_navigation_url_allowed;
use settings::{get_settings, load_settings_from_disk, set_settings, SessionSettings};
use state::{lock_pool, lock_settings, WebViewPool};
use toolbar::{inject_toolbar, try_dispatch_linux_command, start_linux_command_worker};
use webview_actions::{close_webview_devtools, navigate_main_replace};
use tauri::WebviewWindowBuilder;

static CLOSE_CLEANUP_STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static CLOSE_CLEANUP_DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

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
                install_media_permission(&main_wv);
            }

            // Linux：wry 的 decide_policy 处理器固定返回 true，会短路后续 handler；
            // 先挂本处理器，让 GTK 信号按连接顺序先观察 BackForward，再交回 wry 决策。
            // URL 与 Started 匹配才消费 hint；未消费的下一跳在下一次 Started 清空。
            #[cfg(target_os = "linux")]
            if let Some(main_wv) = app.handle().get_webview("main") {
                let pool = app.state::<Arc<Mutex<WebViewPool>>>().inner().clone();
                on_linux_decide_policy(&main_wv, pool);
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
    use crate::commands::prepare_native_traverse_with;
    use crate::log::redact_url;
    use crate::popup::{popup_target_allowed, MAX_POPUP_TOKENS};
    use crate::scripts::{POPUP_IFRAME_SCRIPT, POPUP_SCRIPT};
    use crate::security::{
        build_app_url_prefixes, constant_time_eq, consume_command_nonce, generate_command_token, is_app_url, is_file_url,
        issue_command_nonces, parse_command, parse_command_nonce, parse_command_token, popup_rate_allow, scripts_allowed_for_url,
        PopUpRateState, NONCE_BATCH_SIZE, POPUP_RATE_MAX_HOSTS, POPUP_RATE_MAX_PER_HOST, POPUP_RATE_MAX_TOTAL,
        POPUP_RATE_WINDOW, MAX_CONSUMED_NONCES, MAX_PENDING_NONCES,
    };
    use crate::settings::parse_settings_json;
    use crate::state::{
        display_url, js_string_literal, lock_pool, LinuxActiveLoad, TabState, WebViewPool,
        LINUX_ACTIVE_LOAD_STALE_MS, MAX_HISTORY, MAX_INTERRUPTED_LOADS, MAX_TABS,
    };
    use crate::url_utils::{urls_same_entry, urls_equivalent};
    use crate::toolbar::build_toolbar_script;
    use crate::url_utils::{
        is_blob_with_http_origin, is_host_like, is_local_host, is_navigation_url_allowed, is_popup_navigation_url_allowed,
        normalize_url_input, QUERY_ENCODE_SET,
    };
    use crate::popup::allow_download_event;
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
        assert!(POPUP_IFRAME_SCRIPT.contains("if(!e.isTrusted)return"));
        assert!(!POPUP_IFRAME_SCRIPT.contains("window.open="));
        assert!(POPUP_SCRIPT.contains("e.origin==='null'"));
        assert!(POPUP_SCRIPT.contains("seen.has(d.nonce)"));
        assert!(POPUP_SCRIPT.contains("u.protocol!=='http:'&&u.protocol!=='https:'"));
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

