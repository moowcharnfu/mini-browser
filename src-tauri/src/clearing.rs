use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tauri::{AppHandle, Manager};

use crate::platform::clear::native_browsing_data_clear;
use crate::state::{lock_pool, WebViewPool};
use crate::webview_actions::close_webview_devtools;

pub(crate) const BROWSING_DATA_CLEAR_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(4);
pub(crate) const EXIT_CLEANUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
pub(crate) const CLEAR_LATE_CALLBACK_GRACE: std::time::Duration = std::time::Duration::from_millis(500);
pub(crate) const NATIVE_CLEAR_CALLBACK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

static BROWSING_DATA_CLEAR_STATE: std::sync::OnceLock<Arc<(Mutex<ClearSharedState>, std::sync::Condvar)>> =
    std::sync::OnceLock::new();
static BROWSING_DATA_CLEARING: AtomicBool = AtomicBool::new(false);

pub(crate) struct ClearSharedState {
    pub(crate) in_flight: bool,
    last_result: Option<Result<(), String>>,
}

pub(crate) fn is_browsing_data_clearing() -> bool {
    BROWSING_DATA_CLEARING.load(Ordering::SeqCst)
}

pub(crate) fn browsing_data_clear_state() -> &'static Arc<(Mutex<ClearSharedState>, std::sync::Condvar)> {
    BROWSING_DATA_CLEAR_STATE.get_or_init(|| {
        Arc::new((
            Mutex::new(ClearSharedState { in_flight: false, last_result: None }),
            std::sync::Condvar::new(),
        ))
    })
}

pub(crate) fn clear_pool_browsing_data_lock() {
    BROWSING_DATA_CLEARING.store(false, Ordering::SeqCst);
}

/// 原生删除回调统一出口：只在真实完成回调触发时释放底层互斥状态并唤醒 Condvar。
/// UI 等待超时不会调用它，因此迟到原生删除未完成前锁仍被持有，无法并发发起第二次清理。
pub(crate) fn finish_browsing_data_clear_state(
    shared: &Arc<(Mutex<ClearSharedState>, std::sync::Condvar)>,
    result: Result<(), String>,
) {
    let (mutex, cv) = shared.as_ref();
    {
        let mut state = mutex.lock().unwrap_or_else(|e| e.into_inner());
        state.in_flight = false;
        state.last_result = Some(result);
    }
    clear_pool_browsing_data_lock();
    cv.notify_all();
}

/// 抢占底层原生清理并在指定预算内等待真实完成结果。
/// 返回 Ok(Ok(())) 表示本次真实完成；Ok(Err(msg)) 表示本次原生执行失败；Err(()) 表示预算内未完成。
/// 预算超时后底层互斥（BROWSING_DATA_CLEARING / shared.in_flight）保持占用，直到真实原生回调到达才释放。
pub(crate) fn run_browsing_data_clear_wait(
    app: &AppHandle,
    timeout: std::time::Duration,
    join_existing: bool,
    on_acquired: impl FnOnce(),
) -> Result<Result<(), String>, ()> {
    let shared = browsing_data_clear_state().clone();
    let deadline = std::time::Instant::now() + timeout;
    let (mutex, cv) = shared.as_ref();
    let mut state = mutex.lock().unwrap_or_else(|e| e.into_inner());

    if !state.in_flight {
        state.in_flight = true;
        state.last_result = None;
        drop(state);
        BROWSING_DATA_CLEARING.store(true, Ordering::SeqCst);
        // 已确认拿到清理执行权后才执行准备动作（切空白页/关闭子 WebView），互斥被占时绝不动用户页面
        on_acquired();
        let shared_for_cb = shared.clone();
        native_browsing_data_clear(app, move |res| {
            finish_browsing_data_clear_state(&shared_for_cb, res);
        });
        state = mutex.lock().unwrap_or_else(|e| e.into_inner());
    } else if !join_existing {
        return Err(());
    }

    loop {
        if !state.in_flight {
            return Ok(state.last_result.clone().unwrap_or_else(|| Ok(())));
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            return Err(());
        }
        let wait_dur = deadline.saturating_duration_since(now);
        let (next, res) = cv.wait_timeout(state, wait_dur).unwrap_or_else(|e| e.into_inner());
        state = next;
        if res.timed_out() && state.in_flight {
            return Err(());
        }
    }
}

/// 退出清理：统一预算 `EXIT_CLEANUP_TIMEOUT`。
/// - 进入时已有在途清理（用户手动清理进行中）：关窗路径已经先关闭全部子 WebView，手动在途删除的是全量浏览数据
///   且起点为 1970（不晚于本次退出应删的数据），因此直接订阅同一个 Condvar 等待该次真实完成通知即可，
///   无需在拿到锁后再起第二轮。收到真实 `Ok(())` 才算成功；收到真实 `Err` 或到 deadline 仍在跑均返回 `Err`。
/// - 进入时无在途清理：原子占位后发起本轮原生删除并等待真实回调。
/// 注意：底层 `in_flight` 标记只由真实原生回调释放，退出预算超时不提前解锁（但进程随后可能被外层强制 exit）。
pub(crate) fn run_exit_browsing_data_clear(app: &AppHandle) -> Result<(), String> {
    let overall_deadline = std::time::Instant::now() + EXIT_CLEANUP_TIMEOUT;
    match run_browsing_data_clear_wait(app, EXIT_CLEANUP_TIMEOUT, true, || {}) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(msg)) => {
            error_log!("[clear] exit cleanup native failed: {}", msg);
            Err(msg)
        }
        Err(()) => {
            error_log!(
                "[clear] exit cleanup timed out after {:?} total budget (deadline reached)",
                overall_deadline.saturating_duration_since(std::time::Instant::now())
            );
            Err("退出清理超时未完成".to_string())
        }
    }
}

pub(crate) fn close_all_child_webviews(app: &AppHandle) -> Vec<(i32, String)> {
    let pool = app.state::<Arc<Mutex<WebViewPool>>>();
    let removed: Vec<(i32, tauri::Webview)> = {
        let mut g = lock_pool(&pool);
        let entries: Vec<(i32, tauri::Webview)> = g.webviews.drain().collect();
        for (id, _) in &entries {
            g.native_history_stale.insert(*id);
            g.expected_traverse.remove(id);
        }
        entries
    };
    for (_, wv) in &removed {
        close_webview_devtools(wv);
        if let Err(e) = wv.close() {
            error_log!("[clear] child webview close failed: {}", e);
        }
    }
    // 保留每个 tab 的元数据与历史，供惰性恢复
    let g = lock_pool(&pool);
    g.tabs.iter().map(|(id, t)| (*id, t.url.clone())).collect()
}

/// 内部恢复守卫：在清理锁仍持有期间，允许 restore_active_tab_after_clear 重建活跃 WebView。
/// 进入时把 browsing_data_clearing_ui 置 false 并记住原值；Drop 时按原值恢复（异常路径也恢复）。
/// 只用于 Rust 内部恢复流程，不向用户命令层开放——用户切/关/建标签仍由 clearing_ui 拒绝。
pub(crate) struct ClearUiRestoreGuard {
    app: AppHandle,
    restore_to: bool,
}

impl Drop for ClearUiRestoreGuard {
    fn drop(&mut self) {
        if self.restore_to {
            let pool = self.app.state::<Arc<Mutex<WebViewPool>>>();
            lock_pool(&pool).browsing_data_clearing_ui = true;
        }
    }
}

pub(crate) fn begin_clear_ui_restore(app: &AppHandle) -> ClearUiRestoreGuard {
    let pool = app.state::<Arc<Mutex<WebViewPool>>>();
    let restore_to = {
        let mut g = lock_pool(&pool);
        let prev = g.browsing_data_clearing_ui;
        g.browsing_data_clearing_ui = false;
        prev
    };
    ClearUiRestoreGuard { app: app.clone(), restore_to }
}
