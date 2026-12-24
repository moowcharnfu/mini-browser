import { useState, useCallback, useEffect, useRef } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { getCurrentWindow } from '@tauri-apps/api/window';
import {
    Tab,
    MAX_TABS,
    defaultTab,
    deriveTabTitle,
    isBlankUrl,
    isPopupUrlAllowed,
    pickNextActiveTab,
    pushHistory,
    redactUrl,
    urlsEquivalent,
} from './utils/tab';

const hasTauriIpc = '__TAURI_INTERNALS__' in window;
// 无 Tauri IPC 环境（如 npm run preview 纯浏览器预览）下 getCurrentWindow 顶层会抛错，提供空实现兜底
const appWindow = hasTauriIpc
    ? getCurrentWindow()
    : { onResized: () => Promise.resolve(() => {}), isMinimized: () => Promise.resolve(false) };
const isLinux = navigator.userAgent.includes('Linux');

const TABBAR_HEIGHT = 36;
const TOOLBAR_HEIGHT = 44;

export default function App() {
    const [tabs, setTabs] = useState<Tab[]>([]);
    const [activeTabId, setActiveTabId] = useState(0);
    const [loading, setLoading] = useState(false);
    const [settingsPanelOpen, setSettingsPanelOpen] = useState(false);
    const [settings, setSettings] = useState({ auto_clear_on_exit: false });
    const [clearFeedback, setClearFeedback] = useState<'idle' | 'clearing' | 'done'>('idle');

    const activeTab = tabs.find((t) => t.id === activeTabId);

    const tabsRef = useRef(tabs);
    tabsRef.current = tabs;
    const activeTabIdRef = useRef(activeTabId);
    activeTabIdRef.current = activeTabId;
    const contentRef = useRef<HTMLDivElement>(null);
    const addressInputRef = useRef<HTMLInputElement>(null);
    const loadingTabsRef = useRef<Set<number>>(new Set());
    // 在途关闭的标签：closeTab 的并发互斥（invoke 往返期间防重复递减计数）
    const closingTabsRef = useRef<Set<number>>(new Set());
    // 单调递增切换/导航序号：旧异步操作晚返回时识别自己已过期，避免旧结果覆盖新状态
    const switchSeqRef = useRef(0);
    const navSeqRef = useRef<Map<number, number>>(new Map());
    const clearTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
    // 标签生命周期（新建/关闭/切换中的建删与激活）串行队列：避免多个 async 流的 IPC 交错执行
    // （如 A 切换慢一步、B 关闭后激活，导致已关闭的 webview 被重新 show）
    const lifecycleQueueRef = useRef<Promise<void>>(Promise.resolve());
    // 生命周期世代号：每次用户显式意图（切标签/新建/关闭）递增，排队任务执行前若世代已变则放弃抢焦点
    const lifecycleGenRef = useRef(0);
    const nextIdRef = useRef(2);
    // 同步维护标签总数，避免并发 popup 读到未 flush 的 tabsRef 绕过 MAX_TABS
    const tabCountRef = useRef(1);

    const markTabLoading = useCallback((tabId: number, value: boolean) => {
        if (value) {
            loadingTabsRef.current.add(tabId);
        } else {
            loadingTabsRef.current.delete(tabId);
        }
        if (tabId === activeTabIdRef.current) {
            setLoading(value);
        }
    }, []);

    // 单调分配标签 id，避免并发新建（多个 popup 同 tick 到达）读到同一份陈旧 tabsRef 生成重复 id
    const allocateTabId = useCallback(() => {
        const maxExisting = tabsRef.current.reduce((max, t) => Math.max(max, t.id), 0);
        const id = Math.max(nextIdRef.current, maxExisting + 1);
        nextIdRef.current = id + 1;
        return id;
    }, []);

    // Listen for URL changes from content webviews
    useEffect(() => {
        const unlisten = listen<{ tab_id: number; url: string }>('browser://url-changed', (e) => {
            const { tab_id, url } = e.payload;
            // 用户正在编辑当前标签的地址栏时，不用页面回传的 URL 覆盖输入内容
            const editing = tab_id === activeTabIdRef.current
                && document.activeElement === addressInputRef.current;
            setTabs((prev) =>
                prev.map((t) => {
                    if (t.id !== tab_id) return t;
                    const next = pushHistory(t.history, t.historyIndex, url);
                    return {
                        ...t,
                        url,
                        title: deriveTabTitle(url),
                        addressInput: editing ? t.addressInput : url,
                        history: next.history,
                        historyIndex: next.historyIndex,
                    };
                }),
            );
        });
        return () => { unlisten.then((f) => f()).catch(() => console.error('[diag] unlisten failed')); };
    }, []);

    // Listen for loading state
    // 加载超时兜底：部分站点 Started 后 Finished 不触发（或被页面脚本阻断），
    // 进度条会永久显示——15s 无结束事件强制复位该标签的 loading
    const LOADING_TIMEOUT_MS = 15000;
    const loadingTimeoutsRef = useRef<Map<number, ReturnType<typeof setTimeout>>>(new Map());
    useEffect(() => {
        const unlisten = listen<{ tab_id: number; loading: boolean }>('browser://loading', (e) => {
            const { tab_id, loading: isLoading } = e.payload;
            const timeouts = loadingTimeoutsRef.current;
            if (isLoading) {
                loadingTabsRef.current.add(tab_id);
                const prev = timeouts.get(tab_id);
                if (prev) clearTimeout(prev);
                timeouts.set(
                    tab_id,
                    setTimeout(() => {
                        timeouts.delete(tab_id);
                        if (loadingTabsRef.current.delete(tab_id) && tab_id === activeTabIdRef.current) {
                            setLoading(false);
                        }
                    }, LOADING_TIMEOUT_MS),
                );
            } else {
                loadingTabsRef.current.delete(tab_id);
                const t = timeouts.get(tab_id);
                if (t) { clearTimeout(t); timeouts.delete(tab_id); }
            }
            if (tab_id === activeTabIdRef.current) {
                setLoading(isLoading);
            }
        });
        // 卸载时清理所有未触发的定时器，避免定时器回调操作已卸载组件的状态
        return () => {
            unlisten.then((f) => f()).catch(() => console.error('[diag] unlisten failed'));
            loadingTimeoutsRef.current.forEach((t) => clearTimeout(t));
            loadingTimeoutsRef.current.clear();
        };
    }, []);

    // 初始标签：挂载即创建，避免首帧 activeTabId 与标签 id 不一致导致地址栏不可输入
    useEffect(() => {
        const id = 1;
        nextIdRef.current = Math.max(nextIdRef.current, id + 1);
        tabCountRef.current = 1;
        setTabs([defaultTab(id)]);
        setActiveTabId(id);
    }, []);

    // ResizeObserver: sync content area position to Rust
    useEffect(() => {
        const el = contentRef.current;
        if (!el) return;

        const sendContentSize = async () => {
            // Linux: 没有子 webview，无需发送 resize
            if (isLinux) return;
            const rect = el.getBoundingClientRect();
            invoke('resize_content_area', {
                x: Math.round(rect.left),
                y: Math.round(rect.top),
                width: Math.round(rect.width),
                height: Math.round(rect.height),
            }).catch(() => console.error('IPC invoke failed'));
        };

        sendContentSize().catch(() => console.error('IPC invoke failed'));

        const observer = new ResizeObserver(() => {
            sendContentSize().catch(() => console.error('IPC invoke failed'));
        });
        observer.observe(el);
        return () => observer.disconnect();
    }, []);

    // 把涉及多个 IPC 的标签生命周期操作串行化：前一个任务完成后（或失败 catch 后）再执行下一个，
    // 保证 Rust 侧 activate/create/close 的到达顺序与前端意图顺序一致（FIFO），消除交错覆盖。
    const enqueueLifecycle = useCallback((task: () => Promise<void>): Promise<void> => {
        const next = lifecycleQueueRef.current.then(task, task);
        lifecycleQueueRef.current = next.catch(() => {});
        return next.catch(() => {});
    }, []);

    // 创建 tab 或重建被 LRU 淘汰的 WebView
    // about:blank 时不创建 webview（欢迎页和 webview 互斥），但仍通知 Rust 切换 active
    const ensureWebview = useCallback(async (
        tabId: number,
        tabOverride?: Tab,
        focusPage = false,
        isStale?: () => boolean,
    ): Promise<boolean> => {
        // Linux 没有子 webview，所有页面在主 webview 中加载
        if (isLinux) return false;
        const tab = tabOverride ?? tabsRef.current.find((t) => t.id === tabId);
        if (!tab) {
            console.error('[diag] ensureWebview: tab not found', tabId);
            return false;
        }
        if (isBlankUrl(tab.url)) {
            if (isStale?.()) return false;
            await invoke('activate_tab', { activeTabId: tabId, focus: false });
            return false;
        }
        const result = await invoke<{ tab_id: number; needs_recreate: boolean }>('activate_tab', { activeTabId: tabId, focus: focusPage });
        // 多次 await 之间可能被更新的切换/导航抢占：过期操作不得继续 create/activate 覆盖新状态
        if (isStale?.()) return false;
        if (result.needs_recreate) {
            const el = contentRef.current;
            const rect = el?.getBoundingClientRect();
            await invoke('create_tab', {
                tabId,
                url: tab.url,
                x: Math.round(rect?.left ?? 0),
                y: Math.round(rect?.top ?? 0),
                width: Math.round(rect?.width ?? 1200),
                height: Math.round(rect?.height ?? 800),
            });
            if (isStale?.()) return false;
            await invoke('activate_tab', { activeTabId: tabId, focus: focusPage });
            return true;
        }
        return false;
    }, []);

    // 创建失败统一回滚：移除标签 + 回退激活 + 回退配额计数。
    // 回退激活在 updater 外判定（用 ref 快照），setActiveTabId 不放进 setTabs updater——
    // updater 必须是纯函数，内含 setState 在 StrictMode 双调用下会执行两次
    const rollbackNewTab = useCallback((id: number) => {
        const wasActive = activeTabIdRef.current === id;
        setTabs((prev) => prev.filter((t) => t.id !== id));
        if (wasActive) {
            const remaining = tabsRef.current.filter((t) => t.id !== id);
            if (remaining.length > 0) setActiveTabId(remaining[0].id);
        }
        tabCountRef.current = Math.max(1, tabCountRef.current - 1);
    }, []);

    // 导航：地址栏输入的原始文本交给 Rust 归一化（URL / 搜索词判定只有一份实现）
    const navigate = useCallback(async (url?: string) => {
        const tabId = activeTabIdRef.current;
        const tab = tabsRef.current.find((t) => t.id === tabId);
        const raw = (url ?? tab?.addressInput ?? '').trim();
        if (!raw || !tab) return;

        markTabLoading(tabId, true);
        // 导航序号：快速连续导航时，先发出的慢请求晚失败不能把后一次导航的 loading 清掉
        const seq = (navSeqRef.current.get(tabId) ?? 0) + 1;
        navSeqRef.current.set(tabId, seq);
        const isLatest = () => navSeqRef.current.get(tabId) === seq;
        try {
            // Linux: 主 webview 直接导航，无需 ensureWebview
            if (!isLinux) {
                await ensureWebview(tabId, undefined, false, () => !isLatest());
                if (!isLatest()) return;
            }
            await invoke('navigate_to_url', { tabId, url: raw });
        } catch {
            // 导航失败（如达到标签上限）必须复位 loading，否则进度条永久显示
            console.error('[diag] navigate failed');
            if (isLatest()) markTabLoading(tabId, false);
        }
    }, [ensureWebview, markTabLoading]);

    const reload = useCallback(async () => {
        const tabId = activeTabIdRef.current;
        const tab = tabsRef.current.find((t) => t.id === tabId);
        if (!tab || isBlankUrl(tab.url)) return;
        markTabLoading(tabId, true);
        try {
            await invoke('reload_tab', { tabId });
        } catch {
            console.error('[diag] reload failed');
            markTabLoading(tabId, false);
        }
    }, [markTabLoading]);

    const goBack = useCallback(async () => {
        const tabId = activeTabIdRef.current;
        const tab = tabsRef.current.find((t) => t.id === tabId);
        if (tab && tab.historyIndex > 0) {
            const fromIndex = tab.historyIndex;
            try {
                const targetUrl = await invoke<string | null>('go_back_tab', { tabId });
                setTabs((prev) =>
                    prev.map((t) => {
                        if (t.id !== tabId || t.historyIndex !== fromIndex) return t;
                        // Rust 返回目标 URL 时按 URL 对齐游标（与 Rust 栈一致），否则退化为游标 -1
                        if (targetUrl) {
                            const idx = t.history.findIndex((h) => h === targetUrl || urlsEquivalent(h, targetUrl));
                            if (idx >= 0) return { ...t, historyIndex: idx };
                        }
                        return { ...t, historyIndex: t.historyIndex - 1 };
                    }),
                );
            } catch {
                console.error('[diag] goBack failed');
            }
        }
    }, []);

    const goForward = useCallback(async () => {
        const tabId = activeTabIdRef.current;
        const tab = tabsRef.current.find((t) => t.id === tabId);
        if (tab && tab.historyIndex < tab.history.length - 1) {
            const fromIndex = tab.historyIndex;
            try {
                const targetUrl = await invoke<string | null>('go_forward_tab', { tabId });
                setTabs((prev) =>
                    prev.map((t) => {
                        if (t.id !== tabId || t.historyIndex !== fromIndex) return t;
                        if (targetUrl) {
                            const idx = t.history.findIndex((h) => h === targetUrl || urlsEquivalent(h, targetUrl));
                            if (idx >= 0) return { ...t, historyIndex: idx };
                        }
                        return { ...t, historyIndex: t.historyIndex + 1 };
                    }),
                );
            } catch {
                console.error('[diag] goForward failed');
            }
        }
    }, []);

    const newTab = useCallback(async (url?: string, popupToken?: string) => {
        if (tabCountRef.current >= MAX_TABS) {
            console.warn('[diag] newTab: reached MAX_TABS', MAX_TABS);
            return;
        }
        tabCountRef.current += 1;
        const id = allocateTabId();
        const myGen = ++lifecycleGenRef.current;
        const hasRealUrl = !!(url && !isBlankUrl(url));
        const tab: Tab = hasRealUrl && url
            ? {
                ...defaultTab(id),
                url,
                addressInput: url,
                title: deriveTabTitle(url),
                history: [url],
                historyIndex: 0,
            }
            : defaultTab(id);

        setTabs((prev) => [...prev, tab]);
        setActiveTabId(id);
        if (hasRealUrl) {
            markTabLoading(id, true);
        } else {
            loadingTabsRef.current.delete(id);
            setLoading(false);
        }

        // Rust 侧建标签与激活放进串行队列，按入队顺序执行
        await enqueueLifecycle(async () => {
            try {
                if (hasRealUrl && url) {
                    // 弹窗来源携带一次性 popupToken：走 Rust create_tab/navigate_to_url 的 token 消费校验，
                    // 防止伪造 popup 事件绕过上限/授权（前端传入 token 在 Rust 端原子核销）
                    if (isLinux) {
                        await invoke('navigate_to_url', { tabId: id, url, popupToken: popupToken ?? null });
                    } else {
                        // create_tab 带 token 时 Rust 会核销并创建指定 URL 的 webview
                        const el = contentRef.current;
                        const rect = el?.getBoundingClientRect();
                        try {
                            await invoke('create_tab', {
                                tabId: id,
                                url,
                                x: Math.round(rect?.left ?? 0),
                                y: Math.round(rect?.top ?? 0),
                                width: Math.round(rect?.width ?? 1200),
                                height: Math.round(rect?.height ?? 800),
                                popupToken: popupToken ?? null,
                            });
                        } catch (createErr) {
                            // 若该标签 webview 已存在（并发兜底），回落 activate
                            if (popupToken) throw createErr;
                            await ensureWebview(id, tab);
                        }
                        if (popupToken) {
                            // create_tab 已创建目标 URL 的 webview，激活展示
                            await invoke('activate_tab', { activeTabId: id, focus: true });
                        } else {
                            const created = await ensureWebview(id, tab);
                            if (!created) {
                                await invoke('navigate_to_url', { tabId: id, url, popupToken: null });
                            }
                        }
                    }
                } else if (!isLinux) {
                    await ensureWebview(id, tab);
                }
            } catch {
                console.error('[diag] newTab failed');
                markTabLoading(id, false);
                rollbackNewTab(id);
                return;
            }
            // 排队期间用户已切到别的标签：不要强行把激活抢回来（只回推 Rust active 同步）
            if (lifecycleGenRef.current !== myGen && !isLinux) {
                try {
                    await invoke('activate_tab', { activeTabId: activeTabIdRef.current, focus: false });
                } catch {
                    console.error('[diag] newTab restore active failed');
                }
            }
        });
    }, [ensureWebview, markTabLoading, allocateTabId, rollbackNewTab, enqueueLifecycle]);

    // Listen for popup requests from content webviews (window.open / target=_blank)
    // payload 携带来源标签 source_tab_id、导航序号 nav_seq 与一次性 token；
    // 来源标签已关闭或来源页面已跳转到其他文档（迟到旧页面弹窗）时丢弃，避免已离开页面继续开新标签
    useEffect(() => {
        const unlisten = listen<{ url: string; source_tab_id?: number | null; source_url?: string; nav_seq?: number; token?: string }>('popup://request', (e) => {
            const { url, source_tab_id, source_url, token } = e.payload;
            if (!isPopupUrlAllowed(url)) {
                console.warn('[diag] popup refused (scheme not allowed): ' + redactUrl(url));
                return;
            }
            // 必须有 Rust 签发的非空 token；无 token 的事件（如外部伪造 emit）直接拒绝
            if (!token) {
                console.warn('[diag] popup refused (missing one-time token)');
                return;
            }
            if (source_tab_id != null) {
                const srcTab = tabsRef.current.find((t) => t.id === source_tab_id);
                if (!srcTab) {
                    return; // 来源标签已不存在 → 迟到弹窗丢弃
                }
                // 若签发时的来源文档 URL 已知且当前标签已跳到不同文档（非仅 hash 差异），判定为旧文档迟到弹窗
                if (source_url && !urlsEquivalent(srcTab.url, source_url)) {
                    console.info('[diag] popup refused (stale source navigation): nav_seq=' + (e.payload.nav_seq ?? 0));
                    return;
                }
            }
            void newTab(url, token);
        });
        return () => { unlisten.then((f) => f()).catch(() => { console.error('[diag] unlisten popup failed'); }); };
    }, [newTab]);

    const closeTab = useCallback(async (id: number) => {
        // 并发互斥：invoke 往返期间再次点击/快速关多个标签时，同一 id 只允许一个在途关闭，
        // 否则 tabCountRef 会被多次递减（计数与实际标签数漂移）
        if (closingTabsRef.current.has(id)) return;
        closingTabsRef.current.add(id);
        try {
            if (tabsRef.current.length <= 1) return;
            await enqueueLifecycle(async () => {
                try {
                    // Rust close_tab 先关 webview 再改 pool，失败会返回 Err：
                    // 失败时前端必须保留标签与计数，否则前后端状态漂移
                    await invoke('close_tab', { tabId: id });
                } catch {
                    console.error('[diag] close_tab failed (tab kept in sync with backend)');
                    return;
                }

                // setTabs 异步调度期间 tabsRef.current 不会立即变，切换目标必须在 setTabs 之前算好
                const beforeClose = tabsRef.current;
                const wasActive = activeTabIdRef.current === id;
                const nextTab = wasActive ? pickNextActiveTab(beforeClose, id) : undefined;
                loadingTabsRef.current.delete(id);
                tabCountRef.current = Math.max(1, tabCountRef.current - 1);
                setTabs((prev) => prev.filter((t) => t.id !== id));
                if (wasActive && nextTab) {
                    setActiveTabId(nextTab.id);
                    setLoading(loadingTabsRef.current.has(nextTab.id));
                    if (isLinux) {
                        if (!isBlankUrl(nextTab.url)) {
                            markTabLoading(nextTab.id, true);
                            try {
                                await invoke('navigate_to_url', { tabId: nextTab.id, url: nextTab.url });
                            } catch {
                                console.error('[diag] closeTab navigate failed');
                                markTabLoading(nextTab.id, false);
                            }
                        }
                    } else {
                        try {
                            await ensureWebview(nextTab.id, nextTab);
                        } catch {
                            console.error('[diag] closeTab switch failed');
                        }
                    }
                }
            });
        } finally {
            closingTabsRef.current.delete(id);
        }
    }, [ensureWebview, markTabLoading, enqueueLifecycle]);

    const switchTab = useCallback(async (id: number, url?: string) => {
        const seq = switchSeqRef.current + 1;
        switchSeqRef.current = seq;
        lifecycleGenRef.current += 1;
        setActiveTabId(id);
        setLoading(loadingTabsRef.current.has(id));
        await enqueueLifecycle(async () => {
            // 排队期间用户已经又点了别的标签：本次切换的 Rust 侧激活直接作废（UI active 已由最新点击设定）
            if (switchSeqRef.current !== seq) return;
            if (isLinux) {
                if (url && !isBlankUrl(url)) {
                    markTabLoading(id, true);
                    try {
                        await invoke('navigate_to_url', { tabId: id, url });
                    } catch {
                        console.error('[diag] switchTab navigate failed');
                        if (switchSeqRef.current === seq) markTabLoading(id, false);
                    }
                }
            } else {
                try {
                    await ensureWebview(id, undefined, true, () => switchSeqRef.current !== seq);
                } catch {
                    console.error('[diag] switchTab failed');
                }
            }
        });
    }, [ensureWebview, markTabLoading, enqueueLifecycle]);

    const handleAddressInputChange = useCallback((e: React.ChangeEvent<HTMLInputElement>) => {
        const id = activeTabIdRef.current;
        // 剥除换行与控制字符（拖拽/脚本写入 input 时防注入混淆 URL），长度上限 2048
        const value = e.target.value.replace(/[\r\n\x00-\x1f]/g, '').slice(0, 2048);
        setTabs((prev) =>
            prev.map((t) => (t.id === id ? { ...t, addressInput: value } : t)),
        );
    }, []);

    const handleAddressPaste = useCallback((e: React.ClipboardEvent<HTMLInputElement>) => {
        e.preventDefault();
        const text = (e.clipboardData.getData('text') || '').replace(/[\r\n\x00-\x1f]/g, '').trim().slice(0, 2048);
        const id = activeTabIdRef.current;
        setTabs((prev) => prev.map((t) => {
            if (t.id !== id) return t;
            const el = addressInputRef.current;
            const start = el?.selectionStart ?? t.addressInput.length;
            const end = el?.selectionEnd ?? t.addressInput.length;
            const next = (t.addressInput.slice(0, start) + text + t.addressInput.slice(end)).slice(0, 2048);
            return { ...t, addressInput: next };
        }));
    }, []);

    const openDevtools = useCallback(() => {
        invoke('open_devtools_tab', { tabId: activeTabIdRef.current }).catch(() => console.error('IPC invoke failed'));
    }, []);

    // 设置面板：加载当前设置 + Escape 关闭
    useEffect(() => {
        invoke<{ auto_clear_on_exit: boolean }>('get_settings').then((s) => {
            setSettings(s);
        }).catch(() => console.error('IPC invoke failed'));
        const handleEsc = (e: KeyboardEvent) => { if (e.key === 'Escape') setSettingsPanelOpen(false); };
        window.addEventListener('keydown', handleEsc);
        return () => window.removeEventListener('keydown', handleEsc);
    }, []);

    // 设置面板打开/关闭时强制更新 webview 位置（避免 webview 覆盖工具栏）
    useEffect(() => {
        if (isLinux) return;
        const el = contentRef.current;
        if (!el) return;
        requestAnimationFrame(() => {
            const rect = el.getBoundingClientRect();
            invoke('resize_content_area', {
                x: Math.round(rect.left),
                y: Math.round(rect.top),
                width: Math.round(rect.width),
                height: Math.round(rect.height),
            }).catch(() => console.error('IPC invoke failed'));
        });
    }, [settingsPanelOpen]);

    // 切换退出自动清除
    const toggleAutoClear = useCallback(async () => {
        const next = { ...settings, auto_clear_on_exit: !settings.auto_clear_on_exit };
        setSettings(next);
        try {
            await invoke('set_settings', { settings: next });
        } catch {
            console.error('[diag] set_settings failed');
        }
    }, [settings]);

    // 清除缓存：定时器句柄集中管理，连续点击时取消上一个并重置，卸载时清理
    const handleClearCache = useCallback(async () => {
        if (clearTimerRef.current) {
            clearTimeout(clearTimerRef.current);
            clearTimerRef.current = null;
        }
        setClearFeedback('clearing');
        try {
            await invoke('clear_browsing_data');
            setClearFeedback('done');
            clearTimerRef.current = setTimeout(() => {
                clearTimerRef.current = null;
                setClearFeedback('idle');
            }, 2000);
        } catch {
            console.error('[diag] clear_browsing_data failed');
            setClearFeedback('idle');
        }
    }, []);

    useEffect(() => {
        return () => {
            if (clearTimerRef.current) {
                clearTimeout(clearTimerRef.current);
                clearTimerRef.current = null;
            }
        };
    }, []);

    const clearAddress = useCallback(() => {
        const id = activeTabIdRef.current;
        setTabs((prev) =>
            prev.map((t) =>
                t.id === id ? { ...t, addressInput: '' } : t,
            ),
        );
    }, []);

    // 监听主窗口尺寸变化，检测从最小化恢复
    useEffect(() => {
        if (isLinux) return; // Linux 无需处理子 webview 恢复
        const unlisten = appWindow.onResized(async () => {
            const minimized = await appWindow.isMinimized();
            if (!minimized && activeTabIdRef.current) {
                const el = contentRef.current;
                if (!el) return;
                const rect = el.getBoundingClientRect();
                invoke('resize_content_area', {
                    x: Math.round(rect.left),
                    y: Math.round(rect.top),
                    width: Math.round(rect.width),
                    height: Math.round(rect.height),
                }).catch(() => console.error('IPC invoke failed'));
                // 恢复时确保 active tab 显示（不抢焦点，避免打断地址栏输入）
                const id = activeTabIdRef.current;
                if (id) {
                    invoke('activate_tab', { activeTabId: id, focus: false }).catch(() => console.error('IPC invoke failed'));
                }
            }
        });
        return () => { unlisten.then((f) => f()).catch(() => console.error('[diag] unlisten failed')); };
    }, []);

    // URL 变化时：保持 webview 始终可见（不隐藏），确保尺寸和位置正确
    useEffect(() => {
        if (!activeTab) {
            return;
        }
        // Linux: 没有子 webview，无需 resize/ensureWebview
        if (isLinux) return;
        const el = contentRef.current;
        if (!el) return;
        const rect = el.getBoundingClientRect();
        const tabId = activeTab.id;
        if (isBlankUrl(activeTab.url)) {
            // about:blank 时不隐藏 webview，直接 resize 保持可见
            invoke('resize_content_area', {
                x: Math.round(rect.left),
                y: Math.round(rect.top),
                width: Math.round(rect.width),
                height: Math.round(rect.height),
            }).catch(() => console.error('IPC invoke failed'));
        } else {
            let cancelled = false;
            ensureWebview(tabId, undefined, false, () => cancelled).then(() => {
                if (cancelled || activeTabIdRef.current !== tabId) return;
                const r = contentRef.current?.getBoundingClientRect();
                const rx = Math.round(r?.left ?? rect.left);
                const ry = Math.round(r?.top ?? rect.top);
                const rw = Math.round(r?.width ?? rect.width);
                const rh = Math.round(r?.height ?? rect.height);
                return invoke('resize_content_area', {
                    x: rx, y: ry, width: rw, height: rh,
                });
            }).catch(() => console.error('IPC invoke failed'));
            return () => { cancelled = true; };
        }
    }, [activeTab?.url, ensureWebview]);

    const handleAddressKeyDown = useCallback((e: React.KeyboardEvent) => {
        // IME 组合输入期间按 Enter 是选词而非确认导航，不能触发搜索
        if (e.key === 'Enter' && !e.nativeEvent.isComposing) navigate();
    }, []);

    const btnStyle: React.CSSProperties = {
        width: 28,
        height: 28,
        border: 'none',
        background: 'transparent',
        color: '#a0a0c0',
        borderRadius: '50%',
        cursor: 'pointer',
        display: 'flex',
        alignItems: 'center',
        justifyContent: 'center',
    };
    const navBtn: React.CSSProperties = { ...btnStyle, borderRadius: 6 };

    return (
        <div
            onDragOver={(e) => e.preventDefault()}
            onDrop={(e) => e.preventDefault()}
            style={{
                display: 'flex',
                flexDirection: 'column',
                height: '100vh',
                background: '#0f0f1a',
                color: '#e8e8f0',
                fontFamily: 'system-ui, sans-serif',
                userSelect: 'none',
            }}
        >
            {/* 标签栏 */}
            <div
                style={{
                    display: 'flex',
                    alignItems: 'center',
                    height: TABBAR_HEIGHT,
                    background: '#1a1a2e',
                    borderBottom: '1px solid #2d2d4a',
                    flexShrink: 0,
                }}
            >
                <div
                    style={{
                        display: 'flex',
                        flex: 1,
                        overflowX: 'auto',
                        padding: '0 8px',
                        gap: 2,
                    }}
                >
                    {tabs.map((tab) => (
                        <div
                            key={tab.id}
                            data-testid="tab"
                            className={tab.id === activeTabId ? 'active' : undefined}
                            onClick={() => switchTab(tab.id, tab.url)}
                            style={{
                                display: 'flex',
                                alignItems: 'center',
                                gap: 4,
                                padding: '4px 8px',
                                background: tab.id === activeTabId ? '#2d2d52' : 'transparent',
                                borderRadius: 6,
                                cursor: 'pointer',
                                minWidth: 100,
                                maxWidth: 180,
                                height: 28,
                            }}
                        >
                            <span style={{ fontSize: 12, flexShrink: 0 }}>🌐</span>
                            <span
                                style={{
                                    fontSize: 12,
                                    flex: 1,
                                    overflow: 'hidden',
                                    textOverflow: 'ellipsis',
                                    whiteSpace: 'nowrap',
                                }}
                            >
                                {tab.title}
                            </span>
                            <button
                                data-testid="close-tab"
                                onClick={(e) => {
                                    e.stopPropagation();
                                    closeTab(tab.id);
                                }}
                                style={{
                                    width: 18,
                                    height: 18,
                                    border: 'none',
                                    background: 'transparent',
                                    color: '#606080',
                                    borderRadius: 4,
                                    cursor: 'pointer',
                                    fontSize: 12,
                                    flexShrink: 0,
                                    display: 'flex',
                                    alignItems: 'center',
                                    justifyContent: 'center',
                                }}
                            >
                                ×
                            </button>
                        </div>
                    ))}
                </div>
                <button
                    data-testid="new-tab-button"
                    onClick={() => newTab()}
                    style={{
                        width: 26,
                        height: 26,
                        border: 'none',
                        background: 'transparent',
                        color: '#a0a0c0',
                        borderRadius: 6,
                        cursor: 'pointer',
                        flexShrink: 0,
                        marginRight: 4,
                        fontSize: 16,
                        display: 'flex',
                        alignItems: 'center',
                        justifyContent: 'center',
                    }}
                >
                    +
                </button>
            </div>

            {/* 工具栏（内含地址栏进度条） */}
            <div
                style={{
                    display: 'flex',
                    alignItems: 'center',
                    gap: 6,
                    padding: '6px 10px',
                    background: '#1a1a2e',
                    borderBottom: '1px solid #2d2d4a',
                    flexShrink: 0,
                    height: TOOLBAR_HEIGHT,
                }}
            >
                <button data-testid="back-button" onClick={goBack} style={{ ...navBtn, opacity: activeTab && activeTab.historyIndex > 0 ? 1 : 0.3 }}>
                    ←
                </button>
                <button data-testid="forward-button" onClick={goForward} style={{ ...navBtn, opacity: activeTab && activeTab.historyIndex < activeTab.history.length - 1 ? 1 : 0.3 }}>
                    →
                </button>
                <button data-testid="reload-button" onClick={reload} style={navBtn}>
                    ↻
                </button>
                <button data-testid="settings-toggle" onClick={() => setSettingsPanelOpen((v) => !v)} style={{ ...navBtn, background: settingsPanelOpen ? '#2d2d52' : 'transparent' }}>
                    🔧
                </button>
                <button data-testid="devtools-button" onClick={openDevtools} style={navBtn}>
                    🐞
                </button>

                <div
                    style={{
                        display: 'flex',
                        flex: 1,
                        alignItems: 'center',
                        gap: 6,
                        height: 32,
                        background: '#0f0f1a',
                        border: '1.5px solid #2d2d4a',
                        borderRadius: 8,
                        padding: '0 10px',
                        position: 'relative',
                        overflow: 'hidden',
                    }}
                >
                    <span style={{ color: '#606080', fontSize: 13 }}>🔒</span>
                    <input
                        ref={addressInputRef}
                        data-testid="address-bar"
                        value={activeTab?.addressInput ?? ''}
                        onChange={handleAddressInputChange}
                        onKeyDown={handleAddressKeyDown}
                        onPaste={handleAddressPaste}
                        onDragOver={(e) => e.preventDefault()}
                        onDrop={(e) => e.preventDefault()}
                        placeholder="输入网址或搜索..."
                        style={{
                            flex: 1,
                            border: 'none',
                            background: 'transparent',
                            color: '#e8e8f0',
                            fontSize: 13,
                            outline: 'none',
                        }}
                    />
                    <button
                        data-testid="go-button"
                        onClick={() => navigate()}
                        style={{
                            width: 28,
                            height: 28,
                            border: 'none',
                            background: '#6366f1',
                            color: '#fff',
                            borderRadius: 6,
                            cursor: 'pointer',
                            fontSize: 14,
                            display: 'flex',
                            alignItems: 'center',
                            justifyContent: 'center',
                        }}
                    >
                        →
                    </button>
                    {activeTab?.addressInput && (
                        <button
                            data-testid="clear-address"
                            onClick={clearAddress}
                            style={{
                                width: 18,
                                height: 18,
                                border: 'none',
                                background: '#252542',
                                color: '#606080',
                                borderRadius: '50%',
                                cursor: 'pointer',
                                fontSize: 12,
                                display: 'flex',
                                alignItems: 'center',
                                justifyContent: 'center',
                            }}
                        >
                            ×
                        </button>
                    )}
                    {loading && (
                        <div
                            style={{
                                position: 'absolute',
                                bottom: 0,
                                left: 0,
                                height: 2,
                                background: 'linear-gradient(90deg, #6366f1 0%, #818cf8 50%, #6366f1 100%)',
                                backgroundSize: '200% 100%',
                                width: '100%',
                                animation: 'progress-slide 1.2s ease-in-out infinite',
                            }}
                        />
                    )}
                </div>
            </div>

            {/* 设置面板 — 内联在工具栏和内容之间，高于内容区域且不会被 webview 遮挡 */}
            {settingsPanelOpen && (
              <div
                data-testid="settings-panel"
                style={{
                  display: 'flex',
                  alignItems: 'center',
                  gap: 14,
                  padding: '5px 12px',
                  background: '#1a1a2e',
                  borderBottom: '1px solid #2d2d4a',
                  flexShrink: 0,
                }}
              >
                <div style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
                  <span style={{ fontSize: 11, color: '#e8e8f0' }}>退出清除</span>
                  <div
                    data-testid="auto-clear-toggle"
                    onClick={toggleAutoClear}
                    style={{ width: 32, height: 18, borderRadius: 9, cursor: 'pointer', background: settings.auto_clear_on_exit ? '#6366f1' : '#2d2d4a', position: 'relative', flexShrink: 0 }}
                  >
                    <div style={{ width: 14, height: 14, borderRadius: '50%', background: '#fff', position: 'absolute', top: 2, left: settings.auto_clear_on_exit ? 16 : 2, transition: 'left 0.15s' }} />
                  </div>
                </div>
                <button data-testid="clear-cache" title="清除缓存与 Cookie 等全部浏览数据（会退出登录）" onClick={handleClearCache} style={{ padding: '4px 10px', border: 'none', borderRadius: 5, background: clearFeedback === 'done' ? '#22c55e' : '#6366f1', color: '#fff', fontSize: 11, cursor: 'pointer', opacity: clearFeedback === 'clearing' ? 0.7 : 1 }}>{clearFeedback === 'done' ? '✓ 已清除' : clearFeedback === 'clearing' ? '清除中...' : '清除浏览数据'}</button>
              </div>
            )}

            {/* 内容区域 — 嵌入的 webview 会精确覆盖此区域 */}
            <div
                ref={contentRef}
                data-testid="content-area"
                style={{
                    flex: 1,
                    marginTop: 30,
                    marginLeft: 10,
                    marginRight: 10,
                    border: activeTab && isBlankUrl(activeTab.url) ? '1px solid #2d2d4a' : 'none',
                    borderRadius: activeTab && isBlankUrl(activeTab.url) ? 8 : 0,
                    background: activeTab && isBlankUrl(activeTab.url) ? '#0f0f1a' : 'transparent',
                }}
            >
                {(!activeTab || isBlankUrl(activeTab.url)) && !loading && (
                    <div style={{
                        display: 'flex',
                        alignItems: 'center',
                        justifyContent: 'center',
                        height: '100%',
                    }}>
                        <div style={{ textAlign: 'center' }}>
                            <div style={{ fontSize: 48, opacity: 0.4, marginBottom: 16 }}>
                                🌐
                            </div>
                            <h2 style={{ fontSize: 18, fontWeight: 600, marginBottom: 8 }}>
                                迷你浏览器
                            </h2>
                            <p>输入网址开始浏览</p>
                        </div>
                    </div>
                )}
            </div>
        </div>
    );
}
