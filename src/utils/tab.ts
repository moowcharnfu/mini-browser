/** 空白页 URL：新标签页与欢迎页共用 */
export const BLANK_URL = 'about:blank';

/** 最大标签数量（与 Rust 侧 MAX_TABS 保持一致） */
export const MAX_TABS = 10;

/** 单个标签保留的最大历史条数 */
export const MAX_HISTORY = 100;

export interface Tab {
    id: number;
    title: string;
    url: string;
    history: string[];
    historyIndex: number;
    addressInput: string;
}

/** 是否为空白页 */
export function isBlankUrl(url: string): boolean {
    return url === BLANK_URL;
}

/** 标签标题：空白页显示「新标签页」，其余显示 URL */
export function deriveTabTitle(url: string): string {
    return isBlankUrl(url) ? '新标签页' : url;
}

/** 新标签 ID：当前最大 ID + 1 */
export function nextTabId(tabs: Tab[]): number {
    return Math.max(0, ...tabs.map((t) => t.id)) + 1;
}

/** 创建默认标签 */
export function defaultTab(id: number): Tab {
    return {
        id,
        title: '新标签页',
        url: BLANK_URL,
        history: [BLANK_URL],
        historyIndex: 0,
        addressInput: '',
    };
}

/**
 * URL 等价比较：与 Rust 侧 urls_equivalent 一致，忽略末尾斜杠与 fragment（仅 scheme+host 大小写不敏感）。
 * 用于「是否同 path+query」判断（如弹窗来源是否跳到新文档）；历史条目是否相同请用 urlsSameEntry。
 */
export function urlsEquivalent(a: string, b: string): boolean {
    /** 仅 scheme + host 大小写不敏感；路径与查询串大小写敏感（/Path 与 /path 常是两个页面） */
    const normalize = (u: string): string => {
        let s = u.trim();
        const hash = s.indexOf('#');
        if (hash >= 0) {
            s = s.slice(0, hash);
        }
        const sep = s.indexOf('://');
        if (sep >= 0) {
            const scheme = s.slice(0, sep).toLowerCase();
            const rest = s.slice(sep + 3);
            const end = rest.search(/[/?]/);
            const host = end >= 0 ? rest.slice(0, end) : rest;
            const tail = end >= 0 ? rest.slice(end) : '';
            s = `${scheme}://${host.toLowerCase()}${tail}`;
        }
        while (s.length > 1 && s.endsWith('/')) {
            s = s.slice(0, -1);
        }
        return s;
    };
    return normalize(a) === normalize(b);
}

/** 历史条目级 URL 比较：保留 fragment（与 Rust urls_same_entry 一致），供弹窗来源精确 hash 变化与去重使用 */
export function urlsSameEntry(a: string, b: string): boolean {
    const normalize = (u: string): string => {
        let s = u.trim();
        const hash = s.indexOf('#');
        const frag = hash >= 0 ? s.slice(hash) : '';
        if (hash >= 0) s = s.slice(0, hash);
        const sep = s.indexOf('://');
        if (sep >= 0) {
            const scheme = s.slice(0, sep).toLowerCase();
            const rest = s.slice(sep + 3);
            const end = rest.search(/[/?]/);
            const host = end >= 0 ? rest.slice(0, end) : rest;
            const tail = end >= 0 ? rest.slice(end) : '';
            s = `${scheme}://${host.toLowerCase()}${tail}`;
        }
        while (s.length > 1 && s.endsWith('/')) s = s.slice(0, -1);
        return s + frag;
    };
    return normalize(a) === normalize(b);
}

/**
 * 应用 Rust 下发的权威历史快照（前端只镜像、不自行维护平行历史游标）。
 * 对裁剪上限做边界保护，防止异常载荷把游标推出数组范围。
 */
export function applyHistorySnapshot(
    current: { history: string[]; historyIndex: number },
    snapshotHistory: unknown,
    snapshotIndex: unknown,
): { history: string[]; historyIndex: number } {
    if (
        !Array.isArray(snapshotHistory)
        || snapshotHistory.length === 0
        || !snapshotHistory.every((item): item is string => typeof item === 'string')
        || typeof snapshotIndex !== 'number'
        || !Number.isInteger(snapshotIndex)
        || snapshotIndex < 0
        || snapshotIndex >= snapshotHistory.length
    ) {
        return { history: current.history, historyIndex: current.historyIndex };
    }
    const sliced = snapshotHistory.slice(-MAX_HISTORY);
    const shift = snapshotHistory.length - sliced.length;
    return {
        history: sliced,
        historyIndex: Math.max(0, snapshotIndex - shift),
    };
}

/**
 * 无权威快照时的保守历史更新（与 Rust TabState::record 语义一致）：
 * 与当前条目等价时去重/hash 就地更新；其余一律视为新导航压栈并截断前向分支。
 * 禁止按相邻 URL 猜测后退/前进——主动导航回旧 URL 是真实新导航。
 */
export function pushHistory(
    history: string[],
    historyIndex: number,
    url: string,
): { history: string[]; historyIndex: number } {
    if (history[historyIndex] !== undefined && urlsSameEntry(history[historyIndex], url)) {
        return { history, historyIndex };
    }
    const nextHistory = [...history.slice(0, historyIndex + 1), url];
    let nextIndex = historyIndex + 1;
    if (nextHistory.length > MAX_HISTORY) {
        const excess = nextHistory.length - MAX_HISTORY;
        nextHistory.splice(0, excess);
        nextIndex -= excess;
    }
    return { history: nextHistory, historyIndex: nextIndex };
}

/** 关闭标签后选中的下一个标签：优先前一个，否则后一个 */
export function pickNextActiveTab(tabs: Tab[], closedId: number): Tab | undefined {
    if (tabs.length <= 1) {
        return undefined;
    }
    const idx = tabs.findIndex((t) => t.id === closedId);
    if (idx < 0) {
        return undefined;
    }
    return idx > 0 ? tabs[idx - 1] : tabs[idx + 1];
}

/**
 * 弹窗 URL 白名单：与 Rust 侧 open_popup_tab 的协议白名单保持一致。
 * 页面 window.open 可无手势触发（滥用面），只放行 http/https/about:blank；
 * file:// / javascript: / data: 等一律拒绝（弹出文件对话框或执行脚本不可控）。
 * 输入先按原始 scheme 校验，再做归一化——否则 javascript: 会被降级成
 * https://www.google.com/search?q=… 后因 https:// 前缀放行（同 Rust 侧教训）
 */
export function isPopupUrlAllowed(url: string): boolean {
    const trimmed = url.trim();
    if (trimmed === BLANK_URL) return true;
    const schemeMatch = /^([a-zA-Z][a-zA-Z0-9+.-]*):/.exec(trimmed);
    if (!schemeMatch) return false;
    const scheme = schemeMatch[1].toLowerCase();
    return scheme === 'http' || scheme === 'https';
}

/**
 * 日志脱敏：截断 URL 查询串与 fragment（常含 token/session），只保留 scheme+host+path
 * 与 Rust 侧 redact_url 语义一致；仅用于日志展示，不影响导航逻辑
 */
export function redactUrl(url: string): string {
    const end = url.search(/[?#]/) >= 0 ? url.search(/[?#]/) : url.length;
    const MAX_LEN = 120;
    let s = url.slice(0, end);
    if (s.length > MAX_LEN) {
        s = s.slice(0, MAX_LEN) + '…';
    }
    return s;
}
