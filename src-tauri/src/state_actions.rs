use std::sync::{Arc, Mutex};

use tauri::{AppHandle, Manager};

use crate::state::{lock_pool, WebViewPool};

/// 取当前激活标签的 URL（用于协议命令被拒绝后恢复页面）
pub(crate) fn active_tab_url(app: &AppHandle) -> String {
    let pool = app.state::<Arc<Mutex<WebViewPool>>>();
    let g = lock_pool(&pool);
    g.active_tab_id
        .and_then(|id| g.tab_url(id))
        .unwrap_or_else(|| "about:blank".to_string())
}
