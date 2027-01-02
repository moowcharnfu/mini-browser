use std::sync::Arc;
use std::sync::Mutex;

use tauri::{AppHandle, Manager};

use crate::state::lock_settings;

/// 设置持久化文件路径：<app_data_dir>/settings.json
/// 读取失败/不存在按默认值处理（设置丢失可接受，不阻塞启动）
pub(crate) fn settings_file_path(app: &AppHandle) -> Option<std::path::PathBuf> {
    let dir = app.path().app_data_dir().ok()?;
    Some(dir.join("settings.json"))
}

/// 启动时从磁盘恢复设置；写盘失败仅记日志（设置非关键数据）
pub(crate) fn load_settings_from_disk(app: &AppHandle) -> Option<SessionSettings> {
    let path = settings_file_path(app)?;
    // 清理历史崩溃残留的 settings.json.tmp.<pid>：只删超过 10 秒的陈旧临时文件，
    // 避免误删另一实例刚刚写入、正准备 rename 的 .tmp（跨实例并发误删）
    if let Some(dir) = path.parent() {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with("settings.json.tmp.") && entry.path().is_file() {
                    let stale = entry
                        .metadata()
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.elapsed().ok())
                        .map(|age| age.as_secs() >= 10)
                        .unwrap_or(false);
                    if stale {
                        let _ = std::fs::remove_file(entry.path());
                    }
                }
            }
        }
    }
    let content = std::fs::read_to_string(&path).ok()?;
    parse_settings_json(&content)
}

/// settings.json schema 校验：必须是 JSON 对象、含 `auto_clear_on_exit` 字段且类型严格为 bool，
/// 忽略未知扩展字段（向前兼容）。字段缺失/类型不对（如 "true" 字符串、数字 1）拒绝并回落默认设置，
/// 不把损坏或手改错类型的 JSON 灌进运行时状态
pub(crate) fn parse_settings_json(content: &str) -> Option<SessionSettings> {
    let value: serde_json::Value = serde_json::from_str(content).ok()?;
    let obj = value.as_object()?;
    match obj.get("auto_clear_on_exit").and_then(|v| v.as_bool()) {
        Some(b) => Some(SessionSettings { auto_clear_on_exit: b }),
        None => None,
    }
}

pub(crate) fn generate_settings_lock_token() -> String {
    let mut bytes = [0u8; 16];
    if getrandom::fill(&mut bytes).is_ok() {
        format!("{}-{}", std::process::id(), bytes.iter().map(|b| format!("{:02x}", b)).collect::<String>())
    } else {
        format!("{}-{:?}", std::process::id(), std::time::SystemTime::now())
    }
}

/// 跨实例锁文件守卫：持有时记录随机 token；Drop 仅当锁文件内容仍等于自己的 token 时才删除，
/// 防止进程 A 休眠超 10s 后恢复误删进程 B 新建立的锁。
pub(crate) struct SettingsFileLock {
    lock_path: std::path::PathBuf,
    token: String,
}

impl Drop for SettingsFileLock {
    fn drop(&mut self) {
        let owned_by_me = std::fs::read_to_string(&self.lock_path)
            .map(|content| content.trim() == self.token)
            .unwrap_or(false);
        if owned_by_me {
            let _ = std::fs::remove_file(&self.lock_path);
        }
    }
}

pub(crate) fn acquire_settings_file_lock(path: &std::path::Path, budget_ms: u64) -> Result<SettingsFileLock, String> {
    use std::io::Write;
    let lock_path = path.with_extension("json.lock");
    let token = generate_settings_lock_token();
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(budget_ms);
    loop {
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&lock_path) {
            Ok(mut file) => {
                file.write_all(token.as_bytes()).map_err(|e| {
                    let _ = std::fs::remove_file(&lock_path);
                    format!("写入设置锁文件失败: {}", e)
                })?;
                return Ok(SettingsFileLock { lock_path, token });
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let stale = std::fs::metadata(&lock_path)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .map(|age| age.as_secs() >= 10)
                    .unwrap_or(false);
                if stale {
                    // 先检查内容没变再删除，降低误删刚接管实例新锁的概率；随后重新 create_new 原子竞争
                    if let Ok(content) = std::fs::read_to_string(&lock_path) {
                        let same_stale = std::fs::read_to_string(&lock_path).map(|c2| c2 == content).unwrap_or(false);
                        if same_stale {
                            let _ = std::fs::remove_file(&lock_path);
                        }
                    }
                    continue;
                }
                if std::time::Instant::now() >= deadline {
                    return Err("设置文件正在被其它窗口写入，请稍后重试".to_string());
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(e) => return Err(format!("创建设置锁失败: {}", e)),
        }
    }
}

pub(crate) fn rename_settings_atomic(tmp: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    let mut last_err = None;
    for attempt in 0..5 {
        match std::fs::rename(tmp, dst) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                if attempt < 4 {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| std::io::Error::new(std::io::ErrorKind::Other, "rename failed")))
}

pub(crate) fn save_settings_to_disk(app: &AppHandle, settings: &SessionSettings) -> Result<(), String> {
    static SETTINGS_SAVE_LOCK: Mutex<()> = Mutex::new(());
    let path = settings_file_path(app).ok_or_else(|| "无法解析设置存储目录".to_string())?;
    let dir = path.parent().ok_or_else(|| "设置路径无父目录".to_string())?;
    let _process_guard = SETTINGS_SAVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::fs::create_dir_all(dir).map_err(|e| format!("创建设置目录失败: {}", e))?;
    let _file_lock = acquire_settings_file_lock(&path, 300)?;

    // 锁内合并当前最新磁盘状态（只覆盖本字段，保留向后兼容）
    let merged = SessionSettings {
        auto_clear_on_exit: settings.auto_clear_on_exit,
    };
    let serialized = serde_json::to_string(&merged).map_err(|e| format!("序列化设置失败: {}", e))?;
    let tmp = path.with_extension(format!("json.tmp.{}.{}", std::process::id(), generate_settings_lock_token()));

    let write_result = (|| -> std::io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp)?;
        std::io::Write::write_all(&mut file, serialized.as_bytes())?;
        file.sync_all()?;
        drop(file);
        rename_settings_atomic(&tmp, &path)
    })();
    if let Err(e) = write_result {
        let _ = std::fs::remove_file(&tmp);
        error_log!("[settings] save failed: {}", e);
        return Err(format!("设置写入磁盘失败: {}", e));
    }
    Ok(())
}

pub(crate) fn apply_settings_and_persist(app: &AppHandle, settings: &SessionSettings) -> Result<(), String> {
    let s = app.state::<Arc<Mutex<SessionSettings>>>();
    let prev = {
        let mut guard = lock_settings(&s);
        let prev = guard.clone();
        *guard = settings.clone();
        prev
    };
    if let Err(err) = save_settings_to_disk(app, settings) {
        // 持久化失败回滚内存态，保证 UI、内存与磁盘三方一致
        let mut guard = lock_settings(&s);
        *guard = prev;
        return Err(err);
    }
    Ok(())
}

#[tauri::command]
pub(crate) fn get_settings(app: AppHandle) -> SessionSettings {
    let settings = app.state::<Arc<Mutex<SessionSettings>>>();
    let snapshot = lock_settings(&settings).clone();
    snapshot
}

#[tauri::command]
pub(crate) async fn set_settings(settings: SessionSettings, app: AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || apply_settings_and_persist(&app, &settings))
        .await
        .map_err(|e| format!("设置写入任务异常: {}", e))?
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct SessionSettings {
    pub(crate) auto_clear_on_exit: bool,
}
