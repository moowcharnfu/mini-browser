/// URL 比较：忽略末尾斜杠、fragment；仅 scheme + host 大小写不敏感
/// 用于判断「是否同 path+query」（如 hash-only 变化检测、协议命令跳板归一）
pub(crate) fn urls_equivalent(a: &str, b: &str) -> bool {
    let (left, right) = (strip_fragment(a), strip_fragment(b));
    normalize_base_url(&left) == normalize_base_url(&right)
}

/// 历史条目级 URL 比较：保留 fragment（原生 BF 列表把不同 #hash 视为独立条目），
/// 仍忽略末尾斜杠与 scheme/host 大小写。用于游标对齐、expected_traverse 匹配与 provisional 判定，
/// 防止 hash 导航被误判成同条目覆写或后退落错页覆写其它槽位。
pub(crate) fn urls_same_entry(a: &str, b: &str) -> bool {
    normalize_with_fragment(a) == normalize_with_fragment(b)
}

/// 仅比较 scheme + host（忽略 path/query/fragment）：用于判定重定向链落地是否同站点
pub(crate) fn urls_same_origin(a: &str, b: &str) -> bool {
    let parsed_a = url::Url::parse(a);
    let parsed_b = url::Url::parse(b);
    match (parsed_a, parsed_b) {
        (Ok(a), Ok(b)) => {
            a.scheme().eq_ignore_ascii_case(b.scheme())
                && a.host_str().map(|h| h.to_ascii_lowercase())
                    == b.host_str().map(|h| h.to_ascii_lowercase())
        }
        _ => false,
    }
}

pub(crate) fn strip_fragment(u: &str) -> String {
    let s = u.trim();
    match s.find('#') {
        Some(idx) => s[..idx].to_string(),
        None => s.to_string(),
    }
}

pub(crate) fn normalize_base_url(u: &str) -> String {
    let mut s = u.trim().to_string();
    if let Some(pos) = s.find("://") {
        let scheme = s[..pos].to_ascii_lowercase();
        let rest = &s[pos + 3..];
        let end = rest.find(['/', '?']).unwrap_or(rest.len());
        let (host, tail) = rest.split_at(end);
        s = format!("{}://{}{}", scheme, host.to_ascii_lowercase(), tail);
    }
    while s.len() > 1 && s.ends_with('/') {
        s.pop();
    }
    s
}

pub(crate) fn normalize_with_fragment(u: &str) -> String {
    let s = u.trim();
    if let Some(idx) = s.find('#') {
        let base = normalize_base_url(&s[..idx]);
        format!("{}{}", base, &s[idx..])
    } else {
        normalize_base_url(s)
    }
}

/// 查询串编码集：保留 unreserved 字符，其余百分号编码
pub(crate) const QUERY_ENCODE_SET: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

/// 从 authority（scheme 后、path/query/fragment 前）解析 (host, port)：
/// - 含 `@`（userinfo 钓鱼，如 `trusted.com@evil.com`）直接返回 None（降级为搜索词）
/// - `[ipv6]:port` 按括号解析 IPv6 host；否则按最后一个 `:` 拆端口
/// - 显式端口必须全是数字且在 1..=65535，否则返回 None
pub(crate) fn parse_host_port(authority: &str) -> Option<(&str, Option<u16>)> {
    if authority.contains('@') {
        return None;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let close = rest.find(']')?;
        let host = &rest[..close];
        if host.parse::<std::net::Ipv6Addr>().is_err() {
            return None;
        }
        let tail = &rest[close + 1..];
        if tail.is_empty() {
            return Some((host, None));
        }
        let port_str = tail.strip_prefix(':')?;
        let port = port_str.parse::<u16>().ok().filter(|p| *p > 0)?;
        return Some((host, Some(port)));
    }
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => {
            let port = p.parse::<u16>().ok().filter(|p| *p > 0)?;
            (h, Some(port))
        }
        None => (authority, None),
    };
    if host.is_empty() {
        return None;
    }
    Some((host, port))
}

pub(crate) fn authority_of(input: &str) -> &str {
    input.split(['/', '?', '#']).next().unwrap_or("")
}

/// 判断输入是否形如主机名（含 IPv4、IPv6 括号地址、localhost:port、域名:port）
pub(crate) fn is_host_like(input: &str) -> bool {
    if input.is_empty() || input.chars().any(char::is_whitespace) {
        return false;
    }
    let authority = authority_of(input);
    let Some((host, port)) = parse_host_port(authority) else {
        return false;
    };
    if input.contains("://") {
        return false;
    }
    // *.localhost 是 RFC 6761 保留回环域，按主机处理而非搜索词
    if host.eq_ignore_ascii_case("localhost")
        || host.to_ascii_lowercase().ends_with(".localhost")
    {
        return true;
    }
    // 无冒号端口的 IPv6 裸串必须带括号才算（裸 ::1 含多个冒号已被 parse_host_port 拒绝）
    if input.contains('[') || host.contains(':') {
        return host.parse::<std::net::Ipv6Addr>().is_ok();
    }
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() == 4
        && labels
            .iter()
            .all(|l| !l.is_empty() && l.chars().all(|c| c.is_ascii_digit()))
    {
        // 四段纯数字还要求每段 0..=255（避免 999.999.999.999 被当 IP）
        return labels.iter().all(|l| l.parse::<u8>().is_ok());
    }
    // 带显式端口的单标签内网名（nas:8080）视为内网主机，不外发搜索引擎；
    // 无端口的单标签（intranet）仍降级搜索，避免把普通单词误判为内网主机（回滚开关见 single_label_host_allowed）
    if labels.len() < 2 {
        return labels[0].chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            && labels[0].chars().next().map(|c| c.is_ascii_alphanumeric()).unwrap_or(false)
            && port.is_some()
            && single_label_host_allowed();
    }
    let tld = labels[labels.len() - 1];
    tld.len() >= 2 && tld.chars().all(|c| c.is_ascii_alphabetic())
}

/// 启动前设置 MINI_BROWSER_SINGLE_LABEL_HOST=0 可回滚「带端口单标签内网名按 URL 打开」行为。
/// OnceLock 进程内冻结一次，不在运行期反复读环境变量。
pub(crate) fn single_label_host_allowed() -> bool {
    static ALLOWED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ALLOWED.get_or_init(|| {
        std::env::var("MINI_BROWSER_SINGLE_LABEL_HOST")
            .map(|v| v != "0")
            .unwrap_or(true)
    })
}

/// 本机/内网地址：http 协议优先，避免内网 http 服务被 https 拦下
/// - localhost 与 *.localhost（RFC 6761 回环）
/// - .local（mDNS 局域网主机名，绝大多数内网服务为 http）
/// - IPv6 loopback / unspecified / ULA fc00::/7 / link-local fe80::/10
/// - IPv4 127/8、10/8、192.168/16、172.16/12、100.64/10（CGNAT/Tailscale）、169.254/16（链路本地）
pub(crate) fn is_local_host(input: &str) -> bool {
    let Some((host, port)) = parse_host_port(authority_of(input)) else {
        return false;
    };
    let host_lower = host.to_ascii_lowercase();
    if host_lower == "localhost"
        || host_lower.ends_with(".localhost")
        || host_lower.ends_with(".local")
    {
        return true;
    }
    if let Ok(ip) = host.parse::<std::net::Ipv6Addr>() {
        let seg = ip.segments();
        // 100.64.0.0/10 等没有对应 Ipv6Addr 稳定方法的段按高 7/10 位判断；
        // fc00::/7 = 高 7 位 0b1111110，fe80::/10 = 高 10 位 0b1111111010
        return ip.is_loopback()
            || ip.is_unspecified()
            || (seg[0] & 0xfe00) == 0xfc00
            || (seg[0] & 0xffc0) == 0xfe80;
    }
    // 必须恰好 4 段全为数字且在 0..=255（不能用 filter_map 过滤，否则 127.0.0.1.evil.com 会被误判为内网）
    let labels: Vec<&str> = host.split('.').collect();
    // 单标签内网主机名（如 nas，仅在带端口且开关开启时经 is_host_like 进入）：同 localhost 走 http
    // 单标签主机名仅在端口为 80 时自动降级 http（例如 nas:80）；其它非标端口可能是公网解析歧义
    // 或 HTTPS 服务，不再自动降级明文（需要 https 可显式输入 https://nas:8443）。
    if labels.len() == 1 && single_label_host_allowed() {
        return port == Some(80);
    }
    if labels.len() != 4
        || labels
            .iter()
            .any(|l| l.is_empty() || !l.chars().all(|c| c.is_ascii_digit()))
    {
        return false;
    }
    let nums: Vec<u8> = match labels.iter().map(|l| l.parse::<u8>().ok()).collect() {
        Some(v) => v,
        None => return false,
    };
    nums[0] == 127
        || nums[0] == 10
        || (nums[0] == 192 && nums[1] == 168)
        || (nums[0] == 172 && (16..=31).contains(&nums[1]))
        || (nums[0] == 100 && (64..=127).contains(&nums[1]))
        || (nums[0] == 169 && nums[1] == 254)
}

pub(crate) fn search_url(input: &str) -> String {
    format!(
        "https://www.google.com/search?q={}",
        percent_encoding::utf8_percent_encode(input, QUERY_ENCODE_SET)
    )
}

/// 归一化地址栏输入：判定为 URL 还是搜索词
/// 统一入口：React 工具栏与 Linux 注入工具栏都走这里，避免两套规则漂移
/// 协议白名单：http/https/file 与 about:blank 原样放行；其余 about:*（about:config 等）以及
/// javascript:/data: 等可执行/内联协议降级为搜索
pub(crate) fn normalize_url_input(raw: &str) -> String {
    let input = raw.trim();
    if input.is_empty() {
        return String::new();
    }
    // about: 仅放行 about:blank（不含 query，避免地址栏输入拼接协议参数）；其余降级为搜索
    if input.get(..6).map(|p| p.eq_ignore_ascii_case("about:")).unwrap_or(false) {
        let rest = &input[6..];
        let base = rest.split('#').next().unwrap_or("");
        if base.eq_ignore_ascii_case("blank") && !rest.contains('?') {
            return "about:blank".to_string();
        }
        return search_url(input);
    }
    if let Some(pos) = input.find("://") {
        let scheme = &input[..pos];
        let valid_scheme = !scheme.is_empty()
            && scheme.chars().next().map(|c| c.is_ascii_alphabetic()).unwrap_or(false)
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
        if valid_scheme {
            if scheme.eq_ignore_ascii_case("http")
                || scheme.eq_ignore_ascii_case("https")
                || scheme.eq_ignore_ascii_case("file")
            {
                return input.to_string();
            }
            return search_url(input);
        }
    }
    if is_host_like(input) {
        let scheme = if is_local_host(input) { "http" } else { "https" };
        return format!("{}://{}", scheme, input);
    }
    search_url(input)
}

/// 页内导航白名单（mac/win `on_navigation` 与 Linux 主窗口 on_navigation 共用）：
/// 固定返回 true 会放行 `about:config`、浏览器特权页、危险 scheme 跳转。
/// 只放行 http/https/file 与 about:blank（含内部 `__mb_` 协议命令跳板）；其余一律返回 false 取消导航。
pub(crate) fn is_navigation_url_allowed(url: &url::Url) -> bool {
    match url.scheme() {
        "http" | "https" | "file" => true,
        "about" => url.path() == "blank",
        "blob" => is_blob_with_http_origin(url),
        _ => false,
    }
}

/// 原生弹窗窗口页内导航白名单：不放行 file://（弹窗由远程页面发起，放宽到 file 会让远程页读本地文件）
pub(crate) fn is_popup_navigation_url_allowed(url: &url::Url) -> bool {
    match url.scheme() {
        "http" | "https" => true,
        "about" => url.as_str() == "about:blank",
        "blob" => is_blob_with_http_origin(url),
        _ => false,
    }
}

/// 解析 `blob:https://host/uuid` 的内嵌 origin：必须是合法的 http(s) URL（不允许嵌套 blob:/data:）
pub(crate) fn blob_inner_http_url(url: &url::Url) -> Option<url::Url> {
    if url.scheme() != "blob" {
        return None;
    }
    let inner_str = url.path();
    let parsed = url::Url::parse(inner_str).ok()?;
    if matches!(parsed.scheme(), "http" | "https") {
        Some(parsed)
    } else {
        None
    }
}

pub(crate) fn is_blob_with_http_origin(url: &url::Url) -> bool {
    blob_inner_http_url(url).is_some()
}

