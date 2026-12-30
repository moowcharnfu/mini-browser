# Mini Browser

轻量级跨平台浏览器 - Tauri v2 + React + 系统原生 WebView

## 前置要求

| 平台 | 依赖 |
|------|------|
| **macOS** | Node.js 18+, Rust, Xcode Command Line Tools (`xcode-select --install`) |
| **Windows** | Node.js 18+, Rust, WebView2 (Win10 1803+ 已内置) |
| **Linux** | Node.js 18+, Rust, `sudo apt install libwebkit2gtk-4.1-dev build-essential libssl-dev libgtk-3-dev libayatana-appindicator3-dev librsvg2-dev` |

### 安装依赖

```bash
npm ci      # CI 与干净环境推荐（严格按 package-lock.json 安装）；日常也可用 npm install
```

## 开发

### 开发模式（热重载 + 增量编译）

```bash
npm run tauri dev
```

- Vite 开发服务器运行在 `http://localhost:1421`
- Rust 增量编译，修改代码后自动重启
- 首次启动较慢（编译 Rust 依赖），后续修改秒级重编

### 仅启动前端（无 Tauri）

```bash
npm run dev
```

用于单独调试 React UI 布局。非生产构建（`npm run dev`）且浏览器中没有 `__TAURI_INTERNALS__` 时，`main.tsx` 会自动动态加载 `src/utils/browserShim.ts`（IPC 垫片），`window.__mbCalls` 记录调用参数供调试断言。生产构建不加载该垫片。

## 构建

### 生产构建

```bash
npm run tauri build
```

### 仅编译 Rust 二进制

```bash
cargo build --release --manifest-path src-tauri/Cargo.toml
```

产物：`src-tauri/target/release/mini-browser`

## 测试

```bash
npm run test:unit      # 单元测试（Vitest，src/utils/tab.ts 纯逻辑与弹窗白名单）
npm run test:e2e       # E2E 测试（Playwright，自动拉起 127.0.0.1:1421 的 vite dev server）
npm run build          # 跑性能测试前先执行：性能测试的 webServer 用的是 vite preview（读 dist/）
npm run test:performance # 启动性能测试（Playwright，独立配置；需先 npm run build 且 1421 端口空闲）
npm run test          # 单元测试 + E2E（注意：不含性能测试）
```

Rust 侧单元测试（`src-tauri/src/main.rs` 底部 `#[cfg(test)]`）：

```bash
cargo test --manifest-path src-tauri/Cargo.toml
```

> `cargo test` 需要先有 `dist/`：`tauri::generate_context!` 在编译期校验 `frontendDist` 路径，
> 干净环境未执行 `npm run build` 会直接 panic。
>
> CI（`.github/workflows/main.yml`，打 `v*` tag 触发）会先跑 `test-web` 任务（`npm ci`、typecheck、单元测试、
> Playwright E2E 与性能测试、生产 bundle 无测试垫片断言），全部通过后才执行三平台打包发布。

## 构建产物

`npm run tauri build` 根据当前平台生成对应安装包：

| 平台 | 产物路径 |
|------|---------|
| macOS | `src-tauri/target/release/bundle/macos/mini-browser.app` |
| macOS | `src-tauri/target/release/bundle/dmg/mini-browser_<版本>_x64.dmg` |
| Windows | `src-tauri/target/release/bundle/msi/mini-browser_<版本>_x64.msi` |
| Windows | `src-tauri/target/release/bundle/nsis/mini-browser_<版本>_x64-setup.exe` |
| Linux | `src-tauri/target/release/bundle/deb/mini-browser_<版本>_amd64.deb` |
| Linux | `src-tauri/target/release/bundle/appimage/mini-browser_<版本>_amd64.AppImage` |

> **Linux 打包目标**：`src-tauri/tauri.linux.conf.json` 把 Linux 的 bundle `targets` 覆盖为 `["deb"]`，
> 直接 `npm run tauri build` 只产出 `.deb`；上表的 `.AppImage` 需要显式 `-- --bundles appimage` 才会生成。
> CI 上传产物时也匹配 `.deb` 及对应平台安装包。

> **注意**：打包必须在**项目根目录**执行 `npm run tauri build`。在 `src-tauri/` 目录里直接跑
> `npx tauri build` 会因 `src-tauri/package.json` 的 build 脚本指向 `tauri build` 而无限递归
> （该脚本已改为防递归守卫，会直接报错退出）。

注意：平台打包必须在该平台上执行，不支持交叉编译。

## 架构

Mini Browser 按平台分两条**页面渲染路径**（外加三平台共同的 Rust 主窗口创建流程）：

- **macOS / Windows**：React 工具栏常驻主 WebView + 每个标签一个嵌入子 WebView
- **Linux**：唯一主 WebView 直接加载页面 + 注入式工具栏（React 首次导航后不再存在）

三条执行路径如下：

### 三平台共同：主窗口由 Rust 创建

`tauri.conf.json` 的窗口配置为 `create: false`，`setup()` 里用 `WebviewWindowBuilder::from_config()`
创建主窗口（**不区分平台**，macOS / Windows / Linux 同一条路径）。原因：

- 必须设置 User-Agent（`user_agent()` 仅 macOS/Linux 返回带 `Version/… Safari/…` 的标识以修正旧内核误判；
  Windows 返回 `None` 使用 WebView2 原生默认 UA，避免 UA 字符串版本与 `sec-ch-ua`/`userAgentData` 不一致被风控站点拒绝）
- 必须拦截 `on_new_window`，把 `window.open` 转成应用内新标签：Linux 直接由 Rust 建标签页，
  macOS / Windows 通过 `popup://request` 事件交给 React 建标签（子 webview 语义下需要前端参与）

### macOS / Windows：嵌入 WebView 方案

每个标签页是嵌入主窗口的 `tauri::Webview`（通过 `Window::add_child()` 创建）：

- 所有标签页与 React UI 在同一 OS 窗口内
- 坐标直接使用 viewport 坐标（`getBoundingClientRect()`），无需屏幕坐标转换
- 内容 div 使用 CSS `margin` + `border` + `border-radius` 实现留白效果
- 标签切换时 `webview.hide()`/`webview.show()` + 重设位置
- LRU 淘汰：默认阈值 10（与 `MAX_TABS=10` 相等，默认配置下不触发淘汰）；设置环境变量 `MINI_BROWSER_LRU_THRESHOLD=3` 时最多保留 3 个 webview（含当前活跃标签），超限销毁最久未使用的（销毁前先显式 `close_devtools()`）

### Linux (Ubuntu/WebKitGTK)：工具栏注入方案

Linux 上 GTK 子 webview 有兼容性问题 + `__TAURI_INTERNALS__.invoke()` 在外部页面不可用，使用完全不同的架构：

- **不创建子 webview**，只有一个主 webview 直接显示页面；React 界面在首次导航后即被页面替换
- 工具栏通过 `tauri::plugin::Builder::on_page_load` 注入，并有 **2 秒周期的兜底重注入线程**
  （部分站点 load 事件不触发 Finished；页面自行清空 body 时也能自愈）。注入入口统一为
  `inject_toolbar(app, page_url, force)`，URL 由调用点显式传入，scheme 分级也在此判定；
  非强制调用会按标签/设置/URL 签名短路，状态未变时不重发 nonce、不重复 eval
- 所有 tab 操作通过 URL 参数传递（不用 IPC）：
  `__mb_nav/__mb_back/__mb_forward/__mb_switch/__mb_close/__mb_new/__mb_devtools/__mb_clear_cache/__mb_autoclear/__mb_popup`
  （均需附带会话 token `__mb_t` 和一次性 nonce `__mb_n`，见「安全机制」）。Linux 在插件 `on_navigation`
  阶段拦截并返回 `false` 取消 `about:blank` 加载（当前页面不卸载），经一次性 nonce 校验后投递到单条 FIFO
  工作线程 `handle_linux_command` 执行；`on_page_load` 仅作未触发 `on_navigation` 时的兜底（依赖 nonce 原子消费防重）。
  纯旁路命令（开发者工具、退出自动清除开关、关闭非当前标签）只重注入工具栏 DOM，**不再刷新当前网页**；
  清缓存命令先跳 `about:blank` 停页、同步等待原生清理完成后再恢复当前 URL。`on_navigation` 同时拒绝非精确
  `about:blank` 的 `about:*` 协议跳板 URL。
- macOS / Windows 的 `browser://url-changed` 事件携带 Rust 权威 `history` / `history_index` 快照，
  前端 `applyHistorySnapshot` 直接应用，不再用 `pushHistory` 猜测后退/前进；后退/前进按钮按
  `historyIndex` 真实禁用，`about:blank` 导航关闭子 webview 由主窗口承接。
- 历史由 Rust 侧按标签维护（`TabState`：`history` 栈 + 游标），不依赖 webview 全局历史——
  避免协议跳转残留导致后退死循环、以及多标签共用一个 webview 时的历史串台
- 导航归属用 `active_load`（配合 `interrupted_loads`）绑定：页面加载事件到达时可能已切换标签，按归属标签记账
- 状态每次注入时作为闭包局部参数 `__mb_toolbar_state` 传给工具栏脚本（**不写入 window**，标签 URL 已去掉 query/fragment），脚本按签名比对决定是否重建
- Tab ID 使用 Rust 原子计数器（起始 1000，避免与 React IPC ID 冲突）
- 应用自身页面（dev server / 自定义协议）按精确 URL 前缀识别，避免把 `localhost:PORT` 本地站点误判
  （若误判，该页面将不注入工具栏、不记历史、兜底线程也跳过 → 整页不可用）

## 安全机制

- **协议命令 token + 一次性 nonce（防重放）**：Linux 的 tab 操作走 `about:blank?__mb_xxx=…`，外部页面若能自行导航到该 URL
  即可伪造命令。因此每条命令必须携带会话 token（`__mb_t`，CSPRNG 128 位随机值，常量时间比较）与
  **一次性 nonce**（`__mb_n`，每次注入下发一批闭包内池，Rust 端 `consume_command_nonce` 原子消费）：
  即使页面拿到完整命令 URL 重放第二次也会被拒绝。token/nonce/state 均不写入 `window` 全局。
  Rust 端 nonce 池容量上限 `MAX_PENDING_NONCES=512`（每批 `NONCE_BATCH_SIZE=32`），满池时按 FIFO 驱逐
  最旧未消费项腾位，`issue_command_nonces` 每次必定签发独立新 nonce，杜绝满池后返回空批次导致命令静默失效。
  校验失败 → 取消该次导航（不离开当前页）；旁路命令不再触发当前页 `location.replace` 恢复，因此不会把页面回退到旧状态。
  熵源不可用时 token 为 `None`，校验**恒失败**（fail-closed）。
- **合成事件防护（Linux 注入 UI）**：token 只防「URL 伪造」，不防页面脚本驱动工具栏 DOM。
  因此注入工具栏与右键菜单的命令回调统一校验 `e.isTrusted`（拒绝 `element.click()` /
  `dispatchEvent` 合成事件），只用 `addEventListener` 绑定（不把命令闭包暴露为 `.onclick` 属性），
  子 frame 弹窗中继与 `_blank` 链接拦截同样只处理 `isTrusted` 点击。
  **残余风险（未闭环）**：工具栏仍在远程页面 JS realm 的 DOM 内——页面脚本仍可读取工具栏 DOM（地址栏输入内容）、
  覆盖透明元素诱导真实用户点击（clickjacking，`isTrusted=true`）、或伪造工具栏外观钓鱼。彻底隔离需把工具栏
  移出远程页面 DOM（原生独立窗口/原生菜单栏），属于后续结构性变更。
- **自定义命令 ACL 与最小 capabilities**：`build.rs` 用 `AppManifest::commands` 为 12 个自定义命令生成
  `allow-<cmd>` 权限，`capabilities/default.json` 只显式列出前端实际用到的最小权限（监听/取消监听事件、
  `is-minimized`、12 个 `allow-<cmd>`），不授予 `core:event:allow-emit`（页面无法伪造 Rust 事件）、
  不授予任何 `core:webview:*` / `core:window:*` 多余权限；ACL 开启后远程 origin 调用未授权自定义命令会被 Rust 拒绝。
- **生产环境剥离测试垫片**：`src/main.tsx` 仅在 `!import.meta.env.PROD` 时动态导入 `browserShim`，
  生产 bundle 不包含 `@tauri-apps/api/mocks` 和 `__mbCalls`/`__mbEmit`（CI 已加自动断言）。
- **注入脚本按 origin 分级**：`file://` 本地页面不注入「应用身份脚本」（右键菜单 / 弹窗拦截 /
  子 frame popup 中继），避免本地 HTML 与注入副作用互相干扰、以及把应用身份暴露给本地文档。
  判定入口只有一个 `app_scripts_allowed_for(url)`，新增注入路径必须调用它，不要在调用点自行判断。
  mac/win 初始化脚本只在创建时执行一次，后续页内跨 scheme 导航（如 http→file）由 `on_page_load` Finished
  按当前真实 URL 动态装卸右键菜单，防止 file:// 分级被后续导航绕过；`on_navigation` 统一走
  `is_navigation_url_allowed`（放行 http/https/file/about:blank，拦截 about:config/javascript:/data: 等）。
  Linux 的工具栏本体**不在豁免范围**——它是首次导航后唯一可用的 UI，整体跳过等于本地页面失去地址栏。
  历史记账与豁免无关：`file://` 页面照常记录后退/前进。
  启动期开关（非运行期回滚）：启动前设环境变量 `MINI_BROWSER_FILE_APP_SCRIPTS=1` 恢复 `file://` 注入
  （`OnceLock` 进程内只读一次，运行期改环境变量不生效）。
- **弹窗一次性授权（macOS / Windows）**：`on_new_window` 先经 `popup_target_allowed` 白名单与按来源 host 频控，
  通过后由 Rust `issue_popup_token` 签发一次性 token（绑定目标 URL）连同 `{url, source_tab_id, nav_seq, token}`
  通过 `popup://request` 发给前端；前端拒绝无 token 或来源标签已关闭的请求，并在建标签时把 token 透传给
  `create_tab`/`navigate_to_url` 的 `popup_token` 参数，由 Rust `consume_popup_token` 原子核销（重放或用换目标重试均失败）。
- **弹窗白名单与频控**：弹窗（`window.open` / `target=_blank` / 右键新标签打开）只放行
  `http` / `https` / `about:blank`——**先按原始输入 scheme 校验，再做归一化**，
  避免 `javascript:` 被降级成 Google 搜索 URL 后因 `https://` 前缀放行。
  Linux 在 `popup_target_allowed()` 拦截；macOS/Windows 经 `popup://request` 到前端 `isPopupUrlAllowed()` 拦截。
  频控按**来源页面 host** 分桶（来源无 host 时回落目标 host，都没有则进 `__no_host__` 共享桶）：10 秒窗口内单 host 最多 5 次，进程总配额 30 次兜底；桶数上限 1000 时按插入顺序 FIFO 驱逐最旧桶，不整表清空。
- **地址栏协议白名单**：只有 `http` / `https` / `file` 与精确 `about:blank`（不带 query 命令串）原样放行，其余 `about:*` 同样降级搜索；裸输入支持 `[IPv6]:端口` 与 `域名:端口`，含 `@` userinfo 或非法端口（非 1..65535）降级搜索。
  `javascript:` / `data:` 等可执行协议降级为搜索词（无手势约束下执行内联脚本有注入风险）。
  内网判定要求恰好 4 段纯数字 IPv4，防止 `127.0.0.1.evil.com` 被误判为内网而走 http。
- **页面内弹窗桥（mac/win）**：跨域 iframe 的 `target=_blank` 真实用户点击经 `postMessage` 中继到主 frame；
  主 frame 校验 `e.source` 为本窗口直接子 frame、`e.origin` 非 `null`/opaque、每次点击一次性 `nonce`（Set 去重，上限 256）、
  URL 只放行 `http:`/`https:`，最后调**原生** `window.open` 由 Rust 频控与弹窗 token 把关。iframe 内的 `window.open`
  不做 JS 包装重写，保留 WebKit/WebView2 原生用户手势弹窗拦截。
- **应用页面 CSP**：`tauri.conf.json` 的 CSP 只作用于应用自身 UI 页面（内容页在各平台 WebView 中
  独立导航渲染，不继承此 CSP）。已收紧为：`script-src` 不含 `unsafe-inline`（脚本全部来自打包产物，
  Tauri 注入脚本由框架自动带 nonce/hash），**不含 `blob:`**（防 Blob 脚本加载链）；`connect-src` / `frame-src` /
  `img-src` / `style-src` 去掉了 `blob:`，只保留 `'self'`、IPC 与必要 `data:`。`style-src` 保留 `'unsafe-inline'`
  （React 内联 `style` 属性依赖，无脚本执行能力）。
- **Tauri feature 说明**：`Cargo.toml` 启用 `tauri` 的 `unstable` 与 `devtools` 是有意的：`Window::add_child`
  在 tauri 2.11 由 `unstable` 门控（去掉 mac/win 子 webview 嵌入无法编译），`open_devtools`/`close_devtools`
  由 `devtools` 门控（去掉 release 下工具栏「开发者工具」按钮失效）。
- **日志脱敏**：URL 进入日志前统一 `redact_url()`（截断 query/fragment、UTF-8 字符边界处限长 120 字节），
  不打印完整 `tabs_json` 与命令 `value`；前端对应 `redactUrl()`。调试日志由 `debug_log!` 宏限定为 debug 构建才输出。
- **下载、拖拽与粘贴防线**：所有 WebView（主窗口与子 webview）的 `on_download` 采用**扩展名白名单**：
  只放行常见文档/图片/压缩包/音视频等安全扩展名，其余一律拒绝（可执行与脚本格式同时保留扩展名黑名单校验，
  补齐 `com`/`pif`/`cpl`/`psm1`/`psd1`/`msh`/`sct`/`wsh`/`application`/`msp`/`mst`/`chm`/`reg`/`url`/`website`/`scf` 等，
  同时校验 URL path 与最终落盘 `destination.file_name()`，防 `download?id=1` 配 `Content-Disposition: filename=x.exe` 绕过，
  仍保留百分号解码；当前无下载确认弹窗 UI）。网页纯前端导出（`URL.createObjectURL(blob)` + `<a download>`）的
  `blob:` 下载在内嵌 origin 为 http(s) 时放行；Windows 通过 `additional_browser_args` 恢复 SmartScreen
  （覆盖 wry 默认关闭 `msSmartScreenProtection` 的参数，真机拦截 UI 待验证）。
  macOS 摄像头/麦克风权限由替换真实 `WKWebView` 的 `WKUIDelegate` 实例的 `requestMediaCapturePermissionForOrigin` IMP
  返回 `WKPermissionDecision::Prompt`（从 `wv.UIDelegate()` 实例取运行时类定位方法，不再按固定类名字符串猜测，
  交还系统 TCC 原生弹窗询问，替代 wry 默认直接 `Grant`；安装失败在 release 打错误日志，绝不静默回退 Grant），
  并在 `src-tauri/Info.plist`
  声明 `NSCameraUsageDescription` / `NSMicrophoneUsageDescription`、在 `src-tauri/Entitlements.plist`（经 `tauri.conf.json`
  `bundle.macOS.entitlements` 关联）声明 Hardened Runtime 下必需的 `com.apple.security.device.camera` 与
  `com.apple.security.device.audio-input`（修改后首次请求可能需重启应用生效；IMP 安装失败会输出
  `[security] ERROR media permission IMP NOT installed`）；
  页面默认拖拽落盘导航（drop 链接/文件替换当前页）被显式阻止；地址栏粘贴内容剥除换行与控制字符并限长 2048。
- **标签关闭一致性（macOS / Windows 子 webview）**：`close_tab` 先调用子 webview `close()`，失败直接返回错误、
  不修改 Rust pool；前端收到失败后保留标签与配额计数，保证前后端状态一致。新建/切换/关闭的前端生命周期操作
  经串行队列 `enqueueLifecycle` 下发 IPC，减少快速连续操作时的状态竞态。
- **设置持久化**：`auto_clear_on_exit` 存于 `<app_data_dir>/settings.json`，启动时经 `parse_settings_json`
  严格校验（必须是布尔值，未知字段忽略）后恢复，失败回落默认值。写盘用 `settings.json.lock` 跨进程锁串行化
  （多实例防后写覆盖，锁超时/超 10s 死锁文件自动放弃或清理），临时文件以 `0600` 权限写入后原子 rename；
  启动只清理修改时间超过 10 秒的陈旧 `.tmp.<pid>`，避免误删另一实例正在写入的临时文件。
- **退出清理**：开启「退出时清除数据」后，`CloseRequested` 会 `prevent_close()`，清理与超时等待分线程执行
  （不阻塞窗口事件循环）。**三平台** 均只以**原生真实完成回调**判定成功：接口获取失败、投递失败、原生回调 `Err`
  一律回调失败，绝不把超时或失败当成功；Windows COM 失败额外回退 `main.clear_all_browsing_data()` 投递，但仍不假定成功。
  底层 `in_flight` 互斥状态**只由真实原生回调释放**（超时等待外层用 `Condvar::wait_timeout`），超时后底层互斥保持占用，
  迟到删除未落盘前不允许再次发起清理，避免抹掉用户超时后刚重新登录写入的 Cookie。
  手动清理：macOS/Windows 先关闭全部子 WebView（停止后台标签脚本回写共享 Cookie）再删除，完成后按当前真实活跃标签
  恢复视图（清理在途由前端禁用新建/切换/关闭/导航、Rust 侧 `browsing_data_clearing_ui` 标志双重拒绝）；Linux 先跳
  `about:blank` 停页（先抢到清理锁才跳转）。退出清理订阅同一次在途清理的真实完成通知，统一预算
  `锁等待 + 原生等待 <= 5s`，超时由外层打错误日志后强制 `exit(0)`（不伪报清理完成）。
  前端按钮防连点、弹出确认框并在完成或失败（含互斥占用、超时未完成）后显示结果反馈；超时返回失败并提示稍后重试。

技术栈：React + TypeScript + Vite（前端），Tauri v2 + Rust（后端），系统原生 WebView（WebKit / WebView2 / WebKitGTK）

### 图标

图标源文件及生成脚本位于 `src-tauri/icons/`：

```bash
cd src-tauri/icons
python3 generate_icons.py
```

## 常见问题

- **构建很慢** — Rust 全量编译需要 3-8 分钟。开发时用 `npm run tauri dev`（增量编译更快）。修改 `tauri.conf.json` 会触发全量重编。
- **某些网站打不开** — 网站设置了 X-Frame-Options 拒绝 iframe 嵌入，但系统原生 WebView 可通过正常导航绕过（非 iframe 方式）。
- **内容显示位置不对** — 嵌入 webview 的坐标是**窗口相对**坐标，主窗口移动时子 webview 随之移动，无需重新同步；
  只有窗口尺寸/布局变化才需要重设，此时 `ResizeObserver` 与 `onResized` 会调用 `resize_content_area` 自动跟随。
  若仍偏位，检查 DevTools/设置面板等改变布局的高度是否触发过重算。
