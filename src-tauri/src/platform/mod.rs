//! 平台适配层：每个平台一个文件，公共入口在本文件按 cfg 分发。
//! 新增平台差异只改对应平台文件，不触碰其他平台代码。

pub(crate) mod clear;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub(crate) use macos::install_macos_media_permission_for_webview_handle as install_media_permission;

#[cfg(not(target_os = "macos"))]
pub(crate) fn install_media_permission(_wv: &tauri::Webview) {}

/// Windows wry 的 close_devtools / is_devtools_open 为空实现，按钮只做幂等「打开」。
/// 关闭由用户在 DevTools 窗口手动完成（UI tooltip 已提示）。
pub(crate) fn open_devtools(webview: &tauri::Webview) {
    #[cfg(target_os = "windows")]
    {
        webview.open_devtools();
    }
    #[cfg(not(target_os = "windows"))]
    {
        if webview.is_devtools_open() {
            webview.close_devtools();
        } else {
            webview.open_devtools();
        }
    }
}

/// 关闭子 WebView 的 DevTools（尽力而为）：Windows 为空实现，不假装能关闭。
pub(crate) fn close_devtools(webview: &tauri::Webview) {
    if !cfg!(target_os = "windows") {
        webview.close_devtools();
    }
}

/// Linux：wry 的 decide_policy 处理器固定返回 true 会短路后续 handler；
/// 先挂本处理器观察 BackForward 导航类型，把下一跳 URL 交给 Linux 历史状态机。
#[cfg(not(target_os = "linux"))]
pub(crate) fn on_linux_decide_policy(
    _main_wv: &tauri::Webview,
    _pool: std::sync::Arc<std::sync::Mutex<crate::state::WebViewPool>>,
    ) {
}

#[cfg(target_os = "linux")]
pub(crate) fn on_linux_decide_policy(
    main_wv: &tauri::Webview,
    pool: std::sync::Arc<std::sync::Mutex<crate::state::WebViewPool>>,
) {
    use webkit2gtk::{NavigationPolicyDecision, NavigationPolicyDecisionExt, URIRequestExt, WebViewExt};
    use webkit2gtk::glib::prelude::*;
    let pool_for_bf = pool;
    let _ = main_wv.with_webview(move |wv| {
        let inner = wv.inner();
        inner.connect_decide_policy(move |_v, decision, _type| {
            if let Some(nav) = decision.dynamic_cast_ref::<NavigationPolicyDecision>() {
                if let Some(action) = nav.navigation_action() {
                    if action.navigation_type() == webkit2gtk::NavigationType::BackForward {
                        let mut g = crate::state::lock_pool(&pool_for_bf);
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

pub(crate) fn apply_platform_webview_args(builder: tauri::webview::WebviewBuilder<tauri::Wry>) -> tauri::webview::WebviewBuilder<tauri::Wry> {
    #[cfg(target_os = "windows")]
    let builder = builder.additional_browser_args(WEBVIEW2_BROWSER_ARGS);
    if let Some(ua) = user_agent() {
        builder.user_agent(ua)
    } else {
        builder
    }
}

pub(crate) fn apply_platform_window_args<'a, M: tauri::Manager<tauri::Wry> + 'a>(
    builder: tauri::WebviewWindowBuilder<'a, tauri::Wry, M>,
) -> tauri::WebviewWindowBuilder<'a, tauri::Wry, M> {
    #[cfg(target_os = "windows")]
    let builder = builder.additional_browser_args(WEBVIEW2_BROWSER_ARGS);
    if let Some(ua) = user_agent() {
        builder.user_agent(ua)
    } else {
        builder
    }
}
