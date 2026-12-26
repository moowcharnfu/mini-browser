/**
 * 浏览器模式 IPC 垫片
 *
 * 前端既跑在 Tauri webview 里（真实 IPC），也跑在普通浏览器里（e2e 用）。
 * 浏览器里没有 window.__TAURI_INTERNALS__，这里用官方 mock 补一个最小实现：
 * 记录调用参数供测试断言，模拟 Rust 侧按标签维护的权威历史快照（App 只镜像快照、不自行猜测后退/前进）。
 *
 * 注意：本模块有副作用（导入即安装），必须在 App 之前导入
 * —— App 模块顶层会调用 getCurrentWindow()，那时还没有 __TAURI_INTERNALS__.metadata。
 */
import { mockIPC, mockWindows } from '@tauri-apps/api/mocks';
import { emit, listen } from '@tauri-apps/api/event';

interface BrowserCall {
    cmd: string;
    args: Record<string, unknown>;
}

interface ShimTabHistory {
    url: string;
    history: string[];
    historyIndex: number;
}

const calls: BrowserCall[] = [];
const tabHistories = new Map<number, ShimTabHistory>([
    [1, { url: 'about:blank', history: ['about:blank'], historyIndex: 0 }],
]);

function urlsEquivalent(a: string, b: string): boolean {
    return a.trim().replace(/#.*$/, '') === b.trim().replace(/#.*$/, '');
}

function pushSnapshot(state: ShimTabHistory, url: string): void {
    if (urlsEquivalent(state.url, url)) {
        state.url = url;
        state.history[state.historyIndex] = url;
        return;
    }
    const next = [...state.history.slice(0, state.historyIndex + 1), url];
    state.history = next.length > 100 ? next.slice(next.length - 100) : next;
    state.historyIndex = state.history.length - 1;
    state.url = url;
}

function snapshotPayload(tabId: number) {
    const state = tabHistories.get(tabId);
    if (!state) return null;
    return {
        tab_id: tabId,
        url: state.url,
        history: [...state.history],
        history_index: state.historyIndex,
    };
}

function installBrowserShim(): void {
    if ('__TAURI_INTERNALS__' in window) {
        return;
    }

    // 同步外部（测试脚本 __mbEmit）下发的 url-changed 到垫片历史（__mbEmit 里同步处理，不依赖异步 listen 完成）
    const applyExternalUrlEvent = (p: { tab_id: number; url: string; history?: string[]; history_index?: number }) => {
        if (!p || typeof p.tab_id !== 'number') return;
        if (Array.isArray(p.history) && typeof p.history_index === 'number') {
            tabHistories.set(p.tab_id, {
                url: p.url,
                history: [...p.history],
                historyIndex: p.history_index,
            });
            return;
        }
        const cur = tabHistories.get(p.tab_id) ?? { url: p.url, history: [], historyIndex: 0 };
        pushSnapshot(cur, p.url);
        tabHistories.set(p.tab_id, cur);
    };
    void listen<{ tab_id: number; url: string; history?: string[]; history_index?: number }>(
        'browser://url-changed',
        (e) => {
            applyExternalUrlEvent(e.payload);
        },
    );

    mockWindows('main');
    mockIPC(
        (cmd: string, payload?: unknown) => {
            const args = (payload ?? {}) as Record<string, unknown>;
            calls.push({ cmd, args });
            const tabId = typeof args.tabId === 'number' ? args.tabId : 1;
            switch (cmd) {
                case 'get_settings':
                    return { auto_clear_on_exit: false };
                case 'activate_tab':
                    return {
                        tab_id: args.activeTabId,
                        needs_recreate: false,
                        exists: true,
                    };
                case 'navigate_to_url': {
                    const cur = tabHistories.get(tabId) ?? { url: 'about:blank', history: ['about:blank'], historyIndex: 0 };
                    pushSnapshot(cur, String(args.url ?? cur.url));
                    tabHistories.set(tabId, cur);
                    const snap = snapshotPayload(tabId);
                    if (snap) {
                        void emit('browser://url-changed', snap);
                    }
                    return null;
                }
                case 'go_back_tab':
                case 'go_forward_tab': {
                    const cur = tabHistories.get(tabId);
                    if (cur) {
                        const nextIdx = cmd === 'go_back_tab' ? cur.historyIndex - 1 : cur.historyIndex + 1;
                        if (nextIdx >= 0 && nextIdx < cur.history.length) {
                            cur.historyIndex = nextIdx;
                            cur.url = cur.history[nextIdx];
                            const snap = snapshotPayload(tabId);
                            if (snap) {
                                void emit('browser://url-changed', snap);
                            }
                            return cur.url;
                        }
                    }
                    return null;
                }
                case 'close_tab':
                    tabHistories.delete(tabId);
                    return null;
                default:
                    return null;
            }
        },
        { shouldMockEvents: true },
    );

    // 模拟后端事件（测试驱动用）
    (window as unknown as Record<string, unknown>).__mbEmit = (
        event: string,
        payload: unknown,
    ) => {
        if (event === 'browser://url-changed') {
            applyExternalUrlEvent(payload as { tab_id: number; url: string; history?: string[]; history_index?: number });
        }
        void emit(event, payload);
    };

    (window as unknown as Record<string, unknown>).__mbCalls = calls;
}

installBrowserShim();
