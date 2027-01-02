use tauri::{AppHandle, Manager};

use crate::state::js_string_literal;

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

/// 关闭子 WebView 的 DevTools（尽力而为）：macOS/Linux 为真实关闭；Windows wry close_devtools 为空实现，
/// 这里不假装能关闭，切标签/淘汰路径不依赖它保证视图正确。
pub(crate) fn close_webview_devtools(webview: &tauri::Webview) {
    if !cfg!(target_os = "windows") {
        webview.close_devtools();
    }
}
