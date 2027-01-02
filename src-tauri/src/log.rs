macro_rules! error_log {
    ($($arg:tt)*) => {
        std::eprintln!($($arg)*);
    };
}

/// 调试日志：仅在 debug 构建中输出
macro_rules! debug_log {
    ($($arg:tt)*) => {
        if cfg!(debug_assertions) {
            std::eprintln!($($arg)*);
        }
    };
}

/// 日志脱敏：截断 URL 查询串（查询串常含 session/token/追踪参数，只保留 scheme+host+path）
/// 仅用于日志展示，不影响导航等实际逻辑
pub(crate) fn redact_url(url: &str) -> String {
    let end = url.find(['?', '#']).unwrap_or(url.len());
    let mut s = url[..end].to_string();
    const MAX_LEN: usize = 120;
    if s.len() > MAX_LEN {
        // 回退到字符边界再截断：URL 可含多字节字符，按字节截会 panic（UTF-8 边界）
        let mut cut = MAX_LEN;
        while cut > 0 && !s.is_char_boundary(cut) {
            cut -= 1;
        }
        s.truncate(cut);
        s.push('…');
    }
    s
}

