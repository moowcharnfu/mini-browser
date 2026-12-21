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
    pickNextActiveTab,
    pushHistory,
    redactUrl,
} from './utils/tab';

const appWindow = getCurrentWindow();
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
        return () => { unlisten.then((f) => f()).catch(() => {}); };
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
            unlisten.then((f) => f()).catch(() => {});
            loadingTimeoutsRef.current.forEach((t) => clearTimeout(t));
            loadingTimeoutsRef.current.clear();
        };
    }, []);

    // 初始标签：挂载即创建，避免首帧 activeTabId 与标签 id 不一致导致地址栏不可输入
    useEffect(() => {
        const id = 1;
        nextIdRef.current = Math.max(nextIdRef.current, id + 1);
        tabCountRef.current = 1;
        console.log('[diag] init: setting state for tab', { id });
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
            console.log('[diag] sendContentSize: sending resize', { x: rect.left, y: rect.top, w: rect.width, h: rect.height });
            invoke('resize_content_area', {
                x: Math.round(rect.left),
                y: Math.round(rect.top),
                width: Math.round(rect.width),
                height: Math.round(rect.height),
            }).catch(console.error);
        };

        sendContentSize().catch(console.error);

        const observer = new ResizeObserver(() => {
            sendContentSize().catch(console.error);
        });
        observer.observe(el);
        return () => observer.disconnect();
    }, []);

    // 创建 tab 或重建被 LRU 淘汰的 WebView
    // about:blank 时不创建 webview（欢迎页和 webview 互斥），但仍通知 Rust 切换 active
    const ensureWebview = useCallback(async (tabId: number, tabOverride?: Tab, focusPage = false): Promise<boolean> => {
        // Linux 没有子 webview，所有页面在主 webview 中加载
        if (isLinux) return false;
        const tab = tabOverride ?? tabsRef.current.find((t) => t.id === tabId);
        if (!tab) {
            console.error('[diag] ensureWebview: tab not found', tabId);
            return false;
        }
        if (isBlankUrl(tab.url)) {
            console.log('[diag] ensureWebview: about:blank, activate without webview');
            await invoke('activate_tab', { activeTabId: tabId, focus: false });
            return false;
        }
        const result = await invoke<{ tab_id: number; needs_recreate: boolean }>('activate_tab', { activeTabId: tabId, focus: focusPage });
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
            await invoke('activate_tab', { activeTabId: tabId, focus: focusPage });
            return true;
        }
        return false;
    }, []);

    // 导航：地址栏输入的原始文本交给 Rust 归一化（URL / 搜索词判定只有一份实现）
    const navigate = useCallback(async (url?: string) => {
        const tabId = activeTabIdRef.current;
        const tab = tabsRef.current.find((t) => t.id === tabId);
        const raw = (url ?? tab?.addressInput ?? '').trim();
        if (!raw || !tab) return;

        markTabLoading(tabId, true);
        try {
            // Linux: 主 webview 直接导航，无需 ensureWebview
            if (!isLinux) {
                await ensureWebview(tabId);
            }
            await invoke('navigate_to_url', { tabId, url: raw });
        } catch (err) {
            // 导航失败（如达到标签上限）必须复位 loading，否则进度条永久显示
            console.error('[diag] navigate failed:', err);
            markTabLoading(tabId, false);
        }
    }, [ensureWebview, markTabLoading]);

    const reload = useCallback(async () => {
        const tabId = activeTabIdRef.current;
        const tab = tabsRef.current.find((t) => t.id === tabId);
        if (!tab || isBlankUrl(tab.url)) return;
        markTabLoading(tabId, true);
        try {
            await invoke('reload_tab', { tabId });
        } catch (err) {
            console.error('[diag] reload failed:', err);
            markTabLoading(tabId, false);
        }
    }, [markTabLoading]);

    const goBack = useCallback(async () => {
        const tabId = activeTabIdRef.current;
        const tab = tabsRef.current.find((t) => t.id === tabId);
        if (tab && tab.historyIndex > 0) {
            const fromIndex = tab.historyIndex;
            try {
                await invoke('go_back_tab', { tabId });
                setTabs((prev) =>
                    prev.map((t) =>
                        t.id === tabId && t.historyIndex === fromIndex
                            ? { ...t, historyIndex: t.historyIndex - 1 }
                            : t,
                    ),
                );
            } catch (err) {
                console.error('[diag] goBack failed:', err);
            }
        }
    }, []);

    const goForward = useCallback(async () => {
        const tabId = activeTabIdRef.current;
        const tab = tabsRef.current.find((t) => t.id === tabId);
        if (tab && tab.historyIndex < tab.history.length - 1) {
            const fromIndex = tab.historyIndex;
            try {
                await invoke('go_forward_tab', { tabId });
                setTabs((prev) =>
                    prev.map((t) =>
                        t.id === tabId && t.historyIndex === fromIndex
                            ? { ...t, historyIndex: t.historyIndex + 1 }
                            : t,
                    ),
                );
            } catch (err) {
                console.error('[diag] goForward failed:', err);
            }
        }
    }, []);

    const newTab = useCallback(async (url?: string) => {
        if (tabCountRef.current >= MAX_TABS) {
            console.warn('[diag] newTab: reached MAX_TABS', MAX_TABS);
            return;
        }
        tabCountRef.current += 1;
        const id = allocateTabId();
        if (url && !isBlankUrl(url)) {
            // 弹出窗口/新标签页：初始历史即目标 URL，避免多出一条 about:blank
            const tab: Tab = {
                ...defaultTab(id),
                url,
                addressInput: url,
                title: deriveTabTitle(url),
                history: [url],
                historyIndex: 0,
            };
            setTabs((prev) => [...prev, tab]);
            setActiveTabId(id);
            markTabLoading(id, true);
            try {
                if (isLinux) {
                    await invoke('navigate_to_url', { tabId: id, url });
                } else {
                    // 显式传入 tab，避免读取 setTabs 尚未 flush 的陈旧 tabsRef
                    const created = await ensureWebview(id, tab);
                    if (!created) {
                        await invoke('navigate_to_url', { tabId: id, url });
                    }
                }
            } catch (err) {
                console.error('[diag] newTab failed:', err);
                markTabLoading(id, false);
                // 创建失败：移除已加入的标签并回滚计数，避免配额泄漏（tag 计数与实际标签数漂移）
                setTabs((prev) => {
                    // 回退激活标签：失败标签是激活标签时切到剩余标签的第一个（初始标签 id 0 总存在）
                    if (activeTabIdRef.current === id) {
                        const remaining = prev.filter((t) => t.id !== id);
                        if (remaining.length > 0) setActiveTabId(remaining[0].id);
                    }
                    return prev.filter((t) => t.id !== id);
                });
                tabCountRef.current = Math.max(1, tabCountRef.current - 1);
            }
        } else {
            // about:blank 时不创建 webview（欢迎页和 webview 互斥），但需通知 Rust 切换 active
            const tab = defaultTab(id);
            setTabs((prev) => [...prev, tab]);
            setActiveTabId(id);
            loadingTabsRef.current.delete(id);
            setLoading(false);
            if (!isLinux) {
                try {
                    await ensureWebview(id, tab);
                } catch (err) {
                    console.error('[diag] newTab activate blank failed:', err);
                    // activate 失败同样回滚：移除标签 + 回退激活 + 恢复计数（与非 blank 路径一致）
                    setTabs((prev) => {
                        if (activeTabIdRef.current === id) {
                            const remaining = prev.filter((t) => t.id !== id);
                            if (remaining.length > 0) setActiveTabId(remaining[0].id);
                        }
                        return prev.filter((t) => t.id !== id);
                    });
                    tabCountRef.current = Math.max(1, tabCountRef.current - 1);
                }
            }
        }
    }, [ensureWebview, markTabLoading, allocateTabId]);

    // Listen for popup requests from content webviews (window.open / target=_blank)
    useEffect(() => {
        const unlisten = listen<{ url: string }>('popup://request', (e) => {
            const { url } = e.payload;
            console.log('[diag] popup://request received url=' + redactUrl(url));
            newTab(url);
        });
        return () => { unlisten.then((f) => f()).catch(() => {}); };
    }, [newTab]);

    const closeTab = useCallback(async (id: number) => {
        const currentTabs = tabsRef.current;
        if (currentTabs.length <= 1) return;
        const next = pickNextActiveTab(currentTabs, id);
        try {
            await invoke('close_tab', { tabId: id });
        } catch (err) {
            console.error('[diag] close_tab failed:', err);
        }
        loadingTabsRef.current.delete(id);
        tabCountRef.current = Math.max(1, tabCountRef.current - 1);
        setTabs((prev) => prev.filter((t) => t.id !== id));
        if (id === activeTabIdRef.current) {
            if (next) {
                setActiveTabId(next.id);
                setLoading(loadingTabsRef.current.has(next.id));
                if (isLinux) {
                    // Linux: 导航由 Rust 侧负责（Linux 上 React 界面在首次导航后已不存在）
                    if (!isBlankUrl(next.url)) {
                        markTabLoading(next.id, true);
                        try {
                            await invoke('navigate_to_url', { tabId: next.id, url: next.url });
                        } catch (err) {
                            console.error('[diag] closeTab navigate failed:', err);
                            markTabLoading(next.id, false);
                        }
                    }
                } else {
                    try {
                        await ensureWebview(next.id);
                    } catch (err) {
                        console.error('[diag] closeTab switch failed:', err);
                    }
                }
            }
        }
    }, [ensureWebview, markTabLoading]);

    const switchTab = useCallback(async (id: number, url?: string) => {
        setActiveTabId(id);
        setLoading(loadingTabsRef.current.has(id));
        if (isLinux) {
            if (url && !isBlankUrl(url)) {
                markTabLoading(id, true);
                try {
                    await invoke('navigate_to_url', { tabId: id, url });
                } catch (err) {
                    console.error('[diag] switchTab navigate failed:', err);
                    markTabLoading(id, false);
                }
            }
        } else {
            try {
                await ensureWebview(id, undefined, true);
            } catch (err) {
                console.error('[diag] switchTab failed:', err);
            }
        }
    }, [ensureWebview, markTabLoading]);

    const handleAddressInputChange = useCallback((e: React.ChangeEvent<HTMLInputElement>) => {
        const id = activeTabIdRef.current;
        setTabs((prev) =>
            prev.map((t) => (t.id === id ? { ...t, addressInput: e.target.value } : t)),
        );
    }, []);

    const openDevtools = useCallback(() => {
        invoke('open_devtools_tab', { tabId: activeTabIdRef.current }).catch(console.error);
    }, []);

    // 设置面板：加载当前设置 + Escape 关闭
    useEffect(() => {
        invoke<{ auto_clear_on_exit: boolean }>('get_settings').then((s) => {
            setSettings(s);
        }).catch(console.error);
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
            }).catch(console.error);
        });
    }, [settingsPanelOpen]);

    // 切换退出自动清除
    const toggleAutoClear = useCallback(async () => {
        const next = { ...settings, auto_clear_on_exit: !settings.auto_clear_on_exit };
        setSettings(next);
        try {
            await invoke('set_settings', { settings: next });
        } catch (err) {
            console.error('[diag] set_settings failed:', err);
        }
    }, [settings]);

    // 清除缓存
    const handleClearCache = useCallback(async () => {
        setClearFeedback('clearing');
        try {
            await invoke('clear_browsing_data');
            setClearFeedback('done');
            setTimeout(() => setClearFeedback('idle'), 2000);
        } catch (err) {
            console.error('[diag] clear_browsing_data failed:', err);
            setClearFeedback('idle');
        }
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
                }).catch(console.error);
                // 恢复时确保 active tab 显示（不抢焦点，避免打断地址栏输入）
                const id = activeTabIdRef.current;
                if (id) {
                    invoke('activate_tab', { activeTabId: id, focus: false }).catch(console.error);
                }
            }
        });
        return () => { unlisten.then((f) => f()).catch(() => {}); };
    }, []);

    // URL 变化时：保持 webview 始终可见（不隐藏），确保尺寸和位置正确
    useEffect(() => {
        if (!activeTab) {
            console.log('[diag] urlEffect: activeTab is undefined');
            return;
        }
        // Linux: 没有子 webview，无需 resize/ensureWebview
        if (isLinux) return;
        const el = contentRef.current;
        if (!el) return;
        const rect = el.getBoundingClientRect();
        const tabId = activeTab.id;
        console.log('[diag] urlEffect: url=' + redactUrl(activeTab.url) + ' rect=' + JSON.stringify({ x: Math.round(rect.left), y: Math.round(rect.top), w: Math.round(rect.width), h: Math.round(rect.height) }));
        if (isBlankUrl(activeTab.url)) {
            // about:blank 时不隐藏 webview，直接 resize 保持可见
            console.log('[diag] urlEffect: about:blank, keeping webview visible');
            invoke('resize_content_area', {
                x: Math.round(rect.left),
                y: Math.round(rect.top),
                width: Math.round(rect.width),
                height: Math.round(rect.height),
            }).catch(console.error);
        } else {
            console.log('[diag] urlEffect: ensuring webview + sending full resize for real URL');
            ensureWebview(tabId).then(() => {
                const r = contentRef.current?.getBoundingClientRect();
                const rx = Math.round(r?.left ?? rect.left);
                const ry = Math.round(r?.top ?? rect.top);
                const rw = Math.round(r?.width ?? rect.width);
                const rh = Math.round(r?.height ?? rect.height);
                return invoke('resize_content_area', {
                    x: rx, y: ry, width: rw, height: rh,
                });
            }).catch(console.error);
        }
    }, [activeTab?.url, ensureWebview]);

    const handleAddressKeyDown = useCallback((e: React.KeyboardEvent) => {
        if (e.key === 'Enter') navigate();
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
                <button data-testid="clear-cache" onClick={handleClearCache} style={{ padding: '4px 10px', border: 'none', borderRadius: 5, background: clearFeedback === 'done' ? '#22c55e' : '#6366f1', color: '#fff', fontSize: 11, cursor: 'pointer', opacity: clearFeedback === 'clearing' ? 0.7 : 1 }}>{clearFeedback === 'done' ? '✓ 已清除' : clearFeedback === 'clearing' ? '清除中...' : '清除缓存'}</button>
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
