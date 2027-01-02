use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};

use tauri::{
    webview::NewWindowResponse, AppHandle, Manager, WebviewUrl, WebviewWindowBuilder,
};

use crate::platform::install_media_permission;

use crate::log::redact_url;
use crate::platform::apply_platform_window_args;
use crate::security::{app_scripts_allowed_for, popup_rate_limit_allow};
use crate::state_actions::active_tab_url;
use crate::webview_actions::navigate_main_replace;
use crate::state::native_popup_enabled;
use crate::state::{lock_pool, NEXT_TAB_ID, MAX_NATIVE_POPUP_WINDOWS, WebViewPool};
use crate::state::MAX_TABS;
use crate::scripts::CTX_MENU_SCRIPT;
use crate::url_utils::{is_blob_with_http_origin, is_popup_navigation_url_allowed, normalize_url_input, urls_equivalent};

/// 弹窗（window.open）转应用内标签页
/// Linux 上 React 界面在首次导航后已不存在，由 Rust 直接建 tab 并导航主 webview
/// 弹窗 URL 协议白名单（纯函数，与前端 isPopupUrlAllowed 语义一致）：
/// 先校验**原始输入**的 scheme，再归一化——否则 javascript: 会被 normalize 降级成
/// https://www.google.com/search?q=… 后因 https:// 前缀放行。
/// 无显式 scheme 的主机输入（如 "example.com"）在弹窗场景同样拒绝：window.open 正常入参是完整 URL，
/// 裸域名弹窗无正常用例且会放宽白名单。返回归一化后的目标 URL（None = 拒绝）。
pub(crate) fn popup_target_allowed(url: &str) -> Option<String> {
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

pub(crate) fn open_popup_tab(app: &AppHandle, url: &str) {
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
pub(crate) const MAX_POPUP_TOKENS: usize = 128;

/// 签发弹窗一次性 token：绑定目标 URL（归一化后）与签发时的导航序号，只能被成功消费一次。
/// 作用：1）前端弹窗建标签必须凭此 token，外部页面伪造 `popup://request` 事件无法建标签
/// （即使能 emit 到窗口，token 不在 JS 里可预测生成）；2）绑定 URL 防 token 换目标重放。
pub(crate) fn issue_popup_token(app: &AppHandle, target: &str) -> Option<(String, u64)> {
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
pub(crate) fn consume_popup_token(app: &AppHandle, token: &str, target: &str) -> bool {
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
pub(crate) fn risky_path_extension(raw_path: &str) -> Option<String> {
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
pub(crate) fn is_safe_download_extension(ext: &str) -> bool {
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

pub(crate) fn extension_of_filename(raw: &str) -> Option<String> {
    risky_path_extension(raw).or_else(|| {
        let decoded = percent_encoding::percent_decode_str(raw).decode_utf8_lossy().into_owned();
        let clean = decoded.trim_end_matches(['.', ' ']);
        let last_seg = clean.rsplit(['/', '\\']).next().unwrap_or("");
        let last_seg = last_seg.rsplit(':').next().unwrap_or(last_seg);
        last_seg.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).filter(|e| !e.is_empty())
    })
}

pub(crate) fn has_risky_extension_str(raw: &str) -> bool {
    risky_path_extension(raw).is_some()
}

/// 应用层下载防线（mac/win 子 webview、三平台主 webview 共用）：
/// - 协议只放行 http/https 与「内嵌 http(s) origin」的 blob:（支持网页纯前端导出 CSV/Excel/PDF/图片）；
/// - 同时校验 URL path 扩展名与 Content-Disposition 落盘文件名扩展名：命中可执行黑名单或不在白名单内均拒绝；
/// - 白名单要求最终落盘文件有可识别的安全扩展名（URL path 无扩展名时以 destination 为准）。
pub(crate) fn allow_download_event(url: &url::Url, destination: &std::path::Path) -> bool {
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
pub(crate) static NEXT_POPUP_WINDOW_ID: AtomicI32 = AtomicI32::new(1);

pub(crate) fn source_popup_host(pool: &Arc<Mutex<WebViewPool>>, tab_id: i32) -> String {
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
pub(crate) fn count_native_popup_windows(app: &AppHandle) -> usize {
    app.webview_windows()
        .keys()
        .filter(|k| k.starts_with("popup-"))
        .count()
}

/// 关闭全部原生弹窗窗口（主窗口关闭时调用，避免无主孤儿弹窗拖住进程不退出）
pub(crate) fn close_native_popup_windows(app: &AppHandle) {
    for (label, win) in app.webview_windows() {
        if label.starts_with("popup-") {
            let _ = win.close();
        }
    }
}

pub(crate) fn open_native_popup_window(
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
                install_media_permission(&wv);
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


#[derive(Clone, serde::Serialize)]
pub(crate) struct PopupPayload {
    pub(crate) url: String,
    pub(crate) source_tab_id: Option<i32>,
    pub(crate) source_url: String,
    pub(crate) nav_seq: u64,
    pub(crate) token: String,
}
