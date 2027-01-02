use std::sync::{Arc, Mutex};

use tauri::{
    webview::{NewWindowResponse, PageLoadEvent},
    AppHandle, Emitter, LogicalPosition, LogicalSize, Manager, WebviewBuilder, WebviewUrl,
};

use crate::clearing::{
    BROWSING_DATA_CLEARING,
    begin_clear_ui_restore, browsing_data_clear_state, close_all_child_webviews, run_browsing_data_clear_wait,
    run_exit_browsing_data_clear, BROWSING_DATA_CLEAR_TIMEOUT, CLEAR_LATE_CALLBACK_GRACE,
};
use crate::log::redact_url;
use crate::platform::{apply_platform_webview_args, install_media_permission, open_devtools, close_devtools, on_linux_decide_policy};
use crate::popup::{allow_download_event, issue_popup_token, open_native_popup_window, popup_target_allowed, source_popup_host, consume_popup_token, PopupPayload};
use crate::scripts::{CTX_MENU_SCRIPT, POPUP_SCRIPT, POPUP_IFRAME_SCRIPT, TOOLBAR_SCRIPT};
use crate::security::{
    app_scripts_allowed_for, consume_command_nonce, is_app_url, issue_command_nonces, generate_command_token,
    parse_command, parse_command_nonce, parse_command_token, constant_time_eq, popup_rate_limit_allow,
};
use crate::state::native_popup_enabled;
use crate::settings::SessionSettings;
use crate::url_utils::{normalize_url_input, urls_equivalent, urls_same_entry};
use crate::state::{
    CREATE_LOCK, NEXT_TAB_ID, js_string_literal, lock_pool, lock_settings, ActivateResult, LoadingPayload, TabInfo, UrlPayload, WebViewPool, MAX_TABS,
};

/// 取当前激活标签的 URL（用于协议命令被拒绝后恢复页面）
pub(crate) fn active_tab_url(app: &AppHandle) -> String {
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
/// 主 webview 导航：Linux 工具栏方案唯一的页面切换通道。返回 eval 是否投递成功。
pub(crate) fn navigate_main(app: &AppHandle, url: &str) -> bool {
    if let Some(wv) = app.get_webview_window("main") {
        return wv.eval(format!("window.location.href = {};", js_string_literal(url))).is_ok();
    }
    false
}

/// 主 webview 导航（替换当前历史条目）
/// Linux 协议命令用此方式，避免 about:blank 跳转残留在 webview 历史里
pub(crate) fn navigate_main_replace(app: &AppHandle, url: &str) -> bool {
    if let Some(wv) = app.get_webview_window("main") {
        return wv.eval(format!("window.location.replace({});", js_string_literal(url))).is_ok();
    }
    false
}

/// 按 tab 执行 JS：Linux 无子 webview，统一在主窗口执行；其他平台在子 webview 执行
/// 句柄在锁内取出，eval 放到锁外，避免持锁做 UI 调用
pub(crate) fn eval_tab_js(app: &AppHandle, tab_id: i32, js: &str) -> bool {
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


#[tauri::command]
pub(crate) async fn create_tab(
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
        install_media_permission(&wv);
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
pub(crate) fn activate_tab(active_tab_id: i32, focus: bool, app: AppHandle) -> ActivateResult {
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
pub(crate) fn close_tab(tab_id: i32, app: AppHandle) -> Result<(), String> {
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
pub(crate) async fn navigate_to_url(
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
pub(crate) async fn reload_tab(tab_id: i32, app: AppHandle) -> Result<(), String> {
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
pub(crate) async fn navigate_tab_url(tab_id: i32, url: &str, app: &AppHandle) -> Result<(), String> {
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
pub(crate) fn close_webview_devtools(webview: &tauri::Webview) {
    if !cfg!(target_os = "windows") {
        webview.close_devtools();
    }
}

/// 处理工具栏前进/后退：修复同一线程重入 pool 互斥锁死锁，并区分原生 BF 可用与容器重建两种路径。
pub(crate) async fn traverse_history(app: &AppHandle, tab_id: i32, forward: bool) -> Option<String> {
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
pub(crate) fn prepare_native_traverse_with<F>(pool: &Arc<Mutex<WebViewPool>>, tab_id: i32, url: &str, lookup: F) -> bool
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
pub(crate) fn prepare_native_traverse(pool: &Arc<Mutex<WebViewPool>>, tab_id: i32, url: &str) -> bool {
    prepare_native_traverse_with(pool, tab_id, url, |g, id| g.webviews.contains_key(&id))
}

#[tauri::command]
pub(crate) async fn go_back_tab(tab_id: i32, app: AppHandle) -> Option<String> {
    debug_log!("[go_back_tab] tab_id={}", tab_id);
    traverse_history(&app, tab_id, false).await
}

#[tauri::command]
pub(crate) async fn go_forward_tab(tab_id: i32, app: AppHandle) -> Option<String> {
    debug_log!("[go_forward_tab] tab_id={}", tab_id);
    traverse_history(&app, tab_id, true).await
}

#[tauri::command]
pub(crate) fn open_devtools_tab(tab_id: i32, app: AppHandle) {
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

/// 前端 ResizeObserver 检测到内容区域尺寸变化时调用
/// 直接使用 viewport 坐标更新嵌入 webview 的位置和尺寸
#[tauri::command]
pub(crate) fn resize_content_area(x: f64, y: f64, width: f64, height: f64, app: AppHandle) {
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

/// 清理完成后按当前真实 active_tab_id 恢复唯一可见视图：先强制隐藏所有残留句柄，再只显示当前活跃标签。
pub(crate) async fn restore_active_tab_after_clear(app: &AppHandle) -> Result<(), String> {
    let pool = app.state::<Arc<Mutex<WebViewPool>>>();
    // 重建期间临时解除 UI 清理锁，否则 create_tab 会被自己的锁拒绝 → 恢复失败 → 锁永不清除
    let _restore_guard = begin_clear_ui_restore(app);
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
    create_tab(tab_id, url.clone(), cx, cy, cw, ch, None, app.clone()).await.map_err(|e| {
        error_log!("[clear] restore active tab webview failed: {}", e);
        format!("恢复页面容器失败: {}", e)
    })?;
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

pub(crate) struct ClearUiStateGuard {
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
pub(crate) async fn clear_browsing_data(app: AppHandle) -> Result<(), String> {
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
