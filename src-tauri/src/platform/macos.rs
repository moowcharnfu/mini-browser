//! macOS 专属：WKWebView 媒体捕获权限策略（把 wry 硬编码的 Grant 改为 Prompt）。

use std::sync::atomic::{AtomicBool, Ordering};

use tauri::{Manager, Webview, WebviewWindow};


/// macOS：wry 0.55 的 WryWebViewUIDelegate 对媒体捕获权限硬编码返回 Grant。
/// 注意 wry 用 objc2 `define_class!` 未指定 `#[name]`，运行时类名是带模块路径与版本号的
/// `wry::wkwebview::class::wry_web_view_ui_delegate::WryWebViewUIDelegate0.55.1`，且 `define_class!`
/// 在首次实例化（首个 WKWebView `.build()`）时才懒注册类，因此不能在 setup 开头按固定字符串查类。
/// 这里在 WebView 实例已存在后，从真实 WKWebView 的 `uiDelegate()` 实例取 `class()` 定位并替换 IMP。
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

type MediaPermissionImp = unsafe extern "C-unwind" fn(
    *mut objc2::runtime::AnyObject,
    objc2::runtime::Sel,
    *mut objc2::runtime::AnyObject,
    *mut objc2::runtime::AnyObject,
    *mut objc2::runtime::AnyObject,
    objc2_web_kit::WKMediaCaptureType,
    &block2::Block<dyn Fn(objc2_web_kit::WKPermissionDecision)>,
);

static MACOS_MEDIA_PROMPT_INSTALLED: AtomicBool = AtomicBool::new(false);

pub(crate) fn try_install_macos_media_permission_from_webview(wv: &tauri::Webview) -> bool {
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

pub(crate) fn install_macos_media_permission_for_webview_handle(wv: &tauri::Webview) {
    try_install_macos_media_permission_from_webview(wv);
}

pub(crate) fn try_install_macos_media_permission_from_window(win: &tauri::WebviewWindow) -> bool {
    let Some(wv) = win.app_handle().get_webview(win.label()) else { return false };
    try_install_macos_media_permission_from_webview(&wv)
}
