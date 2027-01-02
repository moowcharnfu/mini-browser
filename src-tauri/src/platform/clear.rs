use std::sync::Arc;

use tauri::{AppHandle, Manager};

use crate::clearing::NATIVE_CLEAR_CALLBACK_TIMEOUT;


/// 原生浏览数据清理（非阻塞投递）：真实原生删除回调携带 Result 返回。
/// Linux/macOS/Windows 任一环节接口获取失败、投递失败、原生回调 Err/HRESULT Err 均立即回调 Err；
/// 只有原生真实回调 Ok 才回调 Ok。Windows COM 链构建失败时明确失败并释放互斥，
/// 不再调用吞掉完成结果的 wry 回退 API 造成假失败后锁仍占用。
/// 注意：`completed` 与释放 `shared` 互斥状态在同一次触发里完成；超时由外层 Condvar::wait_timeout 处理。
pub(crate) fn native_browsing_data_clear(app: &AppHandle, on_done: impl FnOnce(Result<(), String>) + Send + 'static) {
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
            let res = rx.recv_timeout(NATIVE_CLEAR_CALLBACK_TIMEOUT).unwrap_or_else(|_| Err("原生清理回调等待超时".to_string()));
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
            let res = rx.recv_timeout(NATIVE_CLEAR_CALLBACK_TIMEOUT).unwrap_or_else(|_| Err("macOS 原生清理回调等待超时".to_string()));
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
            let res = rx.recv_timeout(NATIVE_CLEAR_CALLBACK_TIMEOUT).unwrap_or_else(|_| Err("Windows 原生清理回调等待超时".to_string()));
            call_done(res);
        });
        return;
    }
}

