import { describe, it, expect } from 'vitest';
import {
    BLANK_URL,
    defaultTab,
    deriveTabTitle,
    isBlankUrl,
    isPopupUrlAllowed,
    nextTabId,
    pickNextActiveTab,
    pushHistory,
    urlsEquivalent,
    type Tab,
} from '../../src/utils/tab';

function tab(id: number, url = BLANK_URL): Tab {
    return { ...defaultTab(id), url, title: deriveTabTitle(url) };
}

describe('标签页工具', () => {
    describe('isBlankUrl / deriveTabTitle', () => {
        it('应识别空白页', () => {
            expect(isBlankUrl(BLANK_URL)).toBe(true);
            expect(isBlankUrl('https://example.com')).toBe(false);
        });

        it('空白页标题为「新标签页」，其余为 URL', () => {
            expect(deriveTabTitle(BLANK_URL)).toBe('新标签页');
            expect(deriveTabTitle('https://example.com')).toBe('https://example.com');
        });
    });

    describe('nextTabId', () => {
        it('空列表从 1 开始', () => {
            expect(nextTabId([])).toBe(1);
        });

        it('取当前最大 ID + 1', () => {
            expect(nextTabId([tab(1), tab(7), tab(3)])).toBe(8);
        });
    });

    describe('urlsEquivalent', () => {
        it('忽略大小写、末尾斜杠与 fragment', () => {
            expect(urlsEquivalent('https://a.com/', 'https://a.com')).toBe(true);
            expect(urlsEquivalent('https://a.com/x#frag', 'https://a.com/x')).toBe(true);
            expect(urlsEquivalent('HTTPS://A.COM', 'https://a.com')).toBe(true);
        });

        it('协议不同则不等价', () => {
            expect(urlsEquivalent('http://a.com', 'https://a.com')).toBe(false);
        });

        it('路径大小写敏感（/Path 与 /path 是两个页面）', () => {
            expect(urlsEquivalent('https://a.com/Path', 'https://a.com/path')).toBe(false);
            expect(urlsEquivalent('https://a.com/?k=V', 'https://a.com/?k=v')).toBe(false);
        });
    });

    describe('pushHistory', () => {
        it('新 URL 应入栈并推进游标', () => {
            const r = pushHistory(['about:blank'], 0, 'https://a.com');
            expect(r.history).toEqual(['about:blank', 'https://a.com']);
            expect(r.historyIndex).toBe(1);
        });

        it('与当前条目相同的 URL 不重复入栈', () => {
            const r = pushHistory(['https://a.com'], 0, 'https://a.com');
            expect(r.history).toEqual(['https://a.com']);
            expect(r.historyIndex).toBe(0);
        });

        it('仅 fragment/尾斜杠变化的 URL 不新增条目，就地更新当前项保留 hash', () => {
            const r = pushHistory(['https://a.com'], 0, 'https://a.com/#x');
            expect(r.history).toEqual(['https://a.com/#x']);
            expect(r.historyIndex).toBe(0);
        });

        it('A→B 后真实新导航 A 与 Rust record 对齐：pushHistory 对新导航压栈', () => {
            // 前端地址栏导航不乐观预压栈：A→B 的 url-changed 入栈后，A→B→A 的相邻游标移动
            // 仍兼容 goBack 乐观回退场景（由前端 goBack 的 fromIndex 守卫配合，见 App.tsx）
            const ab = pushHistory(['https://a.com'], 0, 'https://b.com');
            expect(ab).toEqual({ history: ['https://a.com', 'https://b.com'], historyIndex: 1 });
        });

        it('后退后新导航应截断前向分支', () => {
            const r = pushHistory(['https://a.com', 'https://b.com'], 0, 'https://c.com');
            expect(r.history).toEqual(['https://a.com', 'https://c.com']);
            expect(r.historyIndex).toBe(1);
        });

        it('命中前一条视为后退，不追加新条目', () => {
            const r = pushHistory(['https://a.com', 'https://b.com'], 1, 'https://a.com');
            expect(r.history).toEqual(['https://a.com', 'https://b.com']);
            expect(r.historyIndex).toBe(0);
        });

        it('命中后一条视为前进，不追加新条目', () => {
            const r = pushHistory(['https://a.com', 'https://b.com'], 0, 'https://b.com');
            expect(r.history).toEqual(['https://a.com', 'https://b.com']);
            expect(r.historyIndex).toBe(1);
        });

        it('A→B→A 导航与 Rust TabState::record 游标一致（压栈语义）', () => {
            const ab = pushHistory(['https://a.com'], 0, 'https://b.com');
            const aba = pushHistory(ab.history, ab.historyIndex, 'https://a.com');
            expect(aba.history).toEqual(['https://a.com', 'https://b.com']);
            expect(aba.historyIndex).toBe(0);
        });

        it('超过最大长度时裁剪最旧条目并同步游标', () => {
            const history = Array.from({ length: 100 }, (_, i) => `https://e.com/${i}`);
            const r = pushHistory(history, 99, 'https://e.com/new');
            expect(r.history).toHaveLength(100);
            expect(r.history[0]).toBe('https://e.com/1');
            expect(r.history[99]).toBe('https://e.com/new');
            expect(r.historyIndex).toBe(99);
        });
    });

    describe('pickNextActiveTab', () => {
        it('关闭中间的标签应选前一个', () => {
            const tabs = [tab(1), tab(2), tab(3)];
            expect(pickNextActiveTab(tabs, 2)?.id).toBe(1);
        });

        it('关闭第一个标签应选后一个', () => {
            const tabs = [tab(1), tab(2), tab(3)];
            expect(pickNextActiveTab(tabs, 1)?.id).toBe(2);
        });

        it('只剩一个标签时不返回', () => {
            expect(pickNextActiveTab([tab(1)], 1)).toBeUndefined();
        });
    });

    describe('isPopupUrlAllowed（弹窗白名单）', () => {
        it('放行 http / https / about:blank（含大小写 scheme）', () => {
            expect(isPopupUrlAllowed('https://example.com/a?x=1')).toBe(true);
            expect(isPopupUrlAllowed('HTTP://example.com')).toBe(true);
            expect(isPopupUrlAllowed('about:blank')).toBe(true);
        });

        it('拒绝 file://、javascript:、data:、about:config 与无 scheme 输入', () => {
            expect(isPopupUrlAllowed('file:///etc/passwd')).toBe(false);
            expect(isPopupUrlAllowed('FILE:///etc/passwd')).toBe(false);
            expect(isPopupUrlAllowed('javascript:alert(1)')).toBe(false);
            expect(isPopupUrlAllowed('data:text/html,<h1>x</h1>')).toBe(false);
            expect(isPopupUrlAllowed('about:config')).toBe(false);
            expect(isPopupUrlAllowed('example.com')).toBe(false);
        });
    });
});
