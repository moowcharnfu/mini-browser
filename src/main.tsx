import React from 'react';
import ReactDOM from 'react-dom/client';
import './index.css';

async function bootstrap() {
    // 测试 IPC 垫片只在非生产构建加载（Vite 对 import.meta.env.PROD 常量折叠 + 动态 import 分 chunk，
    // 生产主 bundle 不包含 @tauri-apps/api/mocks，也不挂 __mbCalls/__mbEmit 到 window）。
    // 注意：必须在渲染 App 之前完成，因为 App 顶层会读取 __TAURI_INTERNALS__
    if (!import.meta.env.PROD && !('__TAURI_INTERNALS__' in window)) {
        await import('./utils/browserShim');
    }
    const { default: App } = await import('./App');

    ReactDOM.createRoot(document.getElementById('root') as HTMLElement).render(
      <React.StrictMode>
        <App />
      </React.StrictMode>
    );
}

void bootstrap();
