/// 中文右键菜单脚本（注入到每个 content webview）
/// Linux 上后退/前进走 Rust 协议命令（window.__mb_protocol_cmd），其余平台用 webview 自身历史
/// 右键菜单脚本：监听器句柄挂在 window.__mb_ctx_cleanup 上，支持卸载与重装（幂等）。
/// mac/win 页面从 http 导航到 file:// 或反向时，由 on_page_load 按当前页面 URL 重新判定并调用卸载/重装——
/// 避免「初始化脚本只在创建时注入一次」导致 file:// 分级在后续导航后被绕过。
pub(crate) const CTX_MENU_SCRIPT: &str = r#"(function(){
    if(window.__mb_ctx_cleanup){window.__mb_ctx_cleanup();window.__mb_ctx_cleanup=null}
    function cmd(k,v){var t=(typeof __mb_cmd_token!=='undefined')?__mb_cmd_token:'';var n=(typeof __mb_next_nonce==='function')?__mb_next_nonce():'';window.location.replace('about:blank?__mb_'+k+'='+encodeURIComponent(v==null?'':v)+(t?'&__mb_t='+encodeURIComponent(t):'')+(n?'&__mb_n='+encodeURIComponent(n):''))}
    function isProto(){return typeof __mb_env!=='undefined'&&__mb_env.protocol}
    function curTabId(){return (typeof __mb_env!=='undefined'&&__mb_env.activeId)||0}
    function back(){if(isProto()){cmd('back',curTabId())}else{window.history.back()}}
    function forward(){if(isProto()){cmd('forward',curTabId())}else{window.history.forward()}}
    function onDocClick(){var m=document.getElementById('__mb_menu');if(m)m.remove()}
    function onDocKey(e){if(e.key==='Escape')onDocClick()}
    function showMenu(e){
        if(!e.isTrusted)return;
        e.preventDefault();
        e.stopPropagation();
        var m=document.getElementById('__mb_menu');if(m)m.remove();
        var l=e.target.closest('a');var lu=l&&l.href;
        var menu=document.createElement('div');
        menu.id='__mb_menu';
        // z-index 必须与工具栏一致（工具栏用 2147483647）：菜单挂在 body 上、晚于工具栏插入，
        // 同层级时 DOM 顺序决定遮挡关系，否则在欢迎页会被铺满全屏的工具栏盖住
        menu.style.cssText='position:fixed;z-index:2147483647;background:#1a1a2e;border:1px solid #2d2d4a;border-radius:8px;padding:4px;min-width:140px;font:13px system-ui,sans-serif;color:#e8e8f0;box-shadow:0 4px 12px rgba(0,0,0,0.4)';
        function add(t,f){
            var d=document.createElement('div');
            d.textContent=t;
            d.style.cssText='padding:6px 14px;cursor:pointer;border-radius:4px;';
            d.addEventListener('mouseenter',function(){this.style.background='#2d2d52'});
            d.addEventListener('mouseleave',function(){this.style.background='transparent'});
            // 命令回调只挂事件监听器（不暴露为 .onclick 属性供页面直接调用），且校验 isTrusted 拒绝合成事件
            d.addEventListener('click',function(ev){if(!ev.isTrusted)return;ev.stopPropagation();menu.remove();f();});
            menu.appendChild(d);
        }
        if(lu){
            add('打开链接',function(){window.location.replace(lu)});
            // 新标签打开：走 window.open（原生弹窗交接路径，三平台统一；不再跳协议命令页导致上下文丢失）
            add('新标签打开链接',function(){window.open(lu,'_blank')});
            add('复制链接',function(){try{navigator.clipboard.writeText(lu)}catch(e){}});
            menu.appendChild(document.createElement('hr'));
        }
        add('后退',back);
        add('前进',forward);
        add('刷新',function(){window.location.reload()});
        add('复制',function(){try{navigator.clipboard.writeText(document.getSelection().toString())}catch(e){}});
        // 检查元素：Linux 协议模式走 devtools 命令（其余平台 webview 自带右键菜单，此脚本不注入）
        if(isProto()){add('检查元素',function(){cmd('devtools',curTabId())})}
        menu.style.left=Math.min(e.clientX,window.innerWidth-160)+'px';
        var contentH = (typeof __mb_env!=='undefined'&&__mb_env.contentH)||window.__mb_content_height||window.innerHeight;
        menu.style.top=Math.min(e.clientY, contentH - 200)+'px';
        if(document.body)document.body.appendChild(menu);
    }
    document.addEventListener('contextmenu',showMenu);
    // 标记右键菜单已安装供幂等判断
    window.__mb_ctx_installed=true;
    document.addEventListener('click',onDocClick);
    document.addEventListener('keydown',onDocKey);
    window.__mb_ctx_cleanup=function(){
        window.__mb_ctx_installed=false;
        document.removeEventListener('contextmenu',showMenu);
        document.removeEventListener('click',onDocClick);
        document.removeEventListener('keydown',onDocKey);
        onDocClick();
    };
})();"#;

pub(crate) const CTX_MENU_REMOVE_SCRIPT: &str =
    r#"try{if(window.__mb_ctx_cleanup){window.__mb_ctx_cleanup();window.__mb_ctx_cleanup=null}var m=document.getElementById('__mb_menu');if(m)m.remove()}catch(e){}"#;

/// Popup 处理脚本（仅主 frame）：
/// 不包装 window.open（原生 window.open 自带浏览器用户手势拦截，包装反而会破坏或干扰原生语义），
/// 只接收子 frame 经 postMessage 中继的**真实用户点击** popup 请求。
/// 授权校验：来源必须是本窗口直接子 frame、origin 非 opaque（about:blank/srcdoc 转发不可信直接拒）、
/// 携带子 frame 自己产生的随机 token 且一次性消费（内存上限防刷爆），URL 只放行 http/https。
pub(crate) const POPUP_SCRIPT: &str = r#"(function(){
    if(window.__mb_popup)return;window.__mb_popup=true;
    var seen=new Set();
    window.addEventListener('message',function(e){
        if(!e.source||e.source.parent!==window)return;
        if(!e.origin||e.origin==='null')return;
        var d=e.data||{};
        if(d.type!=='__mb_popup'||typeof d.url!=='string'||typeof d.nonce!=='string')return;
        if(d.nonce.length>64||seen.has(d.nonce))return;
        var u=null;
        try{u=new URL(d.url)}catch(err){return}
        if(u.protocol!=='http:'&&u.protocol!=='https:')return;
        seen.add(d.nonce);
        if(seen.size>256){var it=seen.values().next();if(!it.done)seen.delete(it.value)}
        // 走原生 window.open 触发 on_new_window（由 Rust 频控与白名单把关）；不使用被包装过的 window.open
        window.open(u.href,'_blank');
    });
})();"#;

/// 注入所有 frame 的轻量脚本：iframe 内的 target=_blank **真实用户点击** → postMessage 到父 frame。
/// 主 frame 中跳过；**不包装 iframe 的 window.open**（包装会把原本受 WebKit 手势约束的 window.open
/// 无条件转成 postMessage 中继，反而让跨域 iframe 绕过弹窗拦截）。
pub(crate) const POPUP_IFRAME_SCRIPT: &str = r#"(function(){
    if(window.__mb_ifr)return;window.__mb_ifr=true;
    try{if(window.self===window.top)return}catch(e){}
    document.addEventListener('click',function(e){
        // 只中继真实用户点击：合成 click 不劫持（交还原生弹窗拦截）
        if(!e.isTrusted)return;
        var a=e.target.closest('a');if(!a||a.target!=='_blank'||!a.href)return;
        var u=a.href;
        // opaque origin（sandbox 无 allow-same-origin / srcdoc）父页按安全策略不接收中继，
        // 非 http(s) 也非父页白名单范围——这两类必须交还原生点击（含原生弹窗拦截），
        // 不能先 preventDefault 再丢弃导致「点了没反应」。
        if(!location.origin||location.origin==='null')return;
        if(u.startsWith('about:'))return;
        if(!u.startsWith('http://')&&!u.startsWith('https://'))return;
        var tok=Math.random().toString(36).slice(2)+Math.random().toString(36).slice(2);
        e.preventDefault();e.stopPropagation();
        try{window.parent.postMessage({type:'__mb_popup',url:u,origin:location.origin,nonce:tok},'*')}catch(err){}
    },true);
})();"#;

/// Linux 工具栏脚本：在主 webview 上覆盖浏览器控件。
/// 状态通过闭包参数 `__mb_toolbar_state` 传入（不写 window），脚本按 `data-mb-sig` 签名判断是否重建 DOM：
/// - 签名未变且工具栏 DOM 已存在时不拆 DOM 重建（只更新外层闭包 nonce 重绑定由下次非 force 或状态变化触发）
/// - 状态变化重建时保留设置面板展开状态、地址栏草稿与焦点，避免点「退出时清除数据」开关后设置面板自动收起
/// - 文档尚未就绪时轮询等待 body，避免页面慢加载时工具栏丢失
///
/// 不使用 IPC 调用（外部页面 IPC 不可用），改用 URL 导航模式
pub(crate) const TOOLBAR_SCRIPT: &str = r#";(function(){
    try{
    var L=window.location.href;
    var state=__mb_toolbar_state;
    // 应用自身页面（dev server / 自定义协议）不注入工具栏：按精确前缀判断，
    // 不能用 http://localhost 前缀，否则浏览本地站点时会被误判
    var appUrls=state.app_urls||[];
    for(var ai=0;ai<appUrls.length;ai++){
        var p=appUrls[ai];
        if(!L||!p)continue;
        if(L===p)return;
        if(L.indexOf(p)===0){var c=L.charAt(p.length);if(c==='/'||c==='?'||c==='#')return}
    }
    var sig=state.sig||JSON.stringify([state.tabs,state.active,state.settings]);
    var de=document.documentElement;
    var old=document.getElementById('__mb_tb');
    var oldPanel=document.getElementById('__mb_settings');
    var keepPanelOpen=!!(oldPanel&&oldPanel.style.display!=='none');
    // 签名一致且工具栏仍在 DOM：不拆 DOM 重建（保持事件闭包，nonce 由正常命令消费触发签名变化后的注入补齐）
    if(old&&de&&de.getAttribute('data-mb-sig')===sig){
        return;
    }
    var env={protocol:true,activeId:state.active||0,basePad:undefined,syncIv:null};
    var blankHook=!!state.blank_hook;
    // 每次注入先解绑上一批全局监听器（旧闭包 nonce 池可能已耗尽），再绑定持有最新闭包 nonce 池的新监听器
    if(de&&de.__mbTbTeardown){try{de.__mbTbTeardown()}catch(e){}de.__mbTbTeardown=null}
    // 仅在非原生弹窗回滚模式（__mb_blank_hook=true）下拦截左键、无修饰键的 http(s) target=_blank 点击；
    // 默认原生弹窗开启时不挂 onBlankClick，让 <a target=_blank> 原生走 on_new_window → open_native_popup_window，绝不替换当前页。
    function onBlankClick(e){
        if(!e.isTrusted||e.button!==0||e.ctrlKey||e.metaKey||e.shiftKey||e.altKey)return;
        var a=e.target.closest('a');if(!a||a.target!=='_blank'||!a.href)return;
        if(a.href.indexOf('http://')!==0&&a.href.indexOf('https://')!==0)return;
        e.preventDefault();cmd('popup',a.href);
    }
    if(blankHook)document.addEventListener('click',onBlankClick,true);
    if(de){
        de.__mbTbTeardown=function(){
            document.removeEventListener('click',onBlankClick,true);
            if(env.syncIv){clearInterval(env.syncIv);env.syncIv=null}
        };
        de.setAttribute('data-mb-sig',sig);
    }
    var oldInput=document.querySelector('#__mb_tb input');
    var keepValue=oldInput?oldInput.value:'';
    var keepFocus=!!(oldInput&&document.activeElement===oldInput);
    var oldTb=document.getElementById('__mb_tb');if(oldTb)oldTb.remove();
    var oldMenu=document.getElementById('__mb_menu');if(oldMenu)oldMenu.remove();
    var tabs=state.tabs||[];
    var activeId=state.active||0;
    var settings=state.settings||{auto_clear_on_exit:false};
    // 命令通过 about:blank 协议回传 Rust；用 location.replace 不在 webview 历史里留痕。
    // 每次携带从闭包 nonce 池 shift 出的一次性 __mb_n（重放同一 URL 第二次必被 Rust 拒绝）
    function cmd(k,v){var t=(typeof __mb_cmd_token!=='undefined')?__mb_cmd_token:'';var n=(typeof __mb_next_nonce==='function')?__mb_next_nonce():'';window.location.replace('about:blank?__mb_'+k+'='+encodeURIComponent(v==null?'':v)+(t?'&__mb_t='+encodeURIComponent(t):'')+(n?'&__mb_n='+encodeURIComponent(n):''))}
    function mount(){
        try{
        if(document.getElementById('__mb_tb'))return true;
        if(!document.body)return false;
        buildUI(tabs,activeId,settings);
        return true;
        }catch(e){return false}
    }
    if(!mount()){var tries=0;var iv=setInterval(function(){tries++;if(mount()||tries>=50)clearInterval(iv)},100);}
    function buildUI(tabs,activeId,settings){
    // 所有命令回调统一用 addEventListener 绑定（不把带 token 的命令闭包暴露为 .onclick/.onkeydown 属性，
    // 页面脚本拿不到函数引用直调），且入口统一校验 e.isTrusted：element.click()/dispatchEvent 的
    // 合成事件 isTrusted=false，不会把用户会话 token 借给页面脚本（防混淆代理）。
    // 已知残余：clickjacking（覆盖透明元素诱导真实用户点击）仍会产出 isTrusted=true 的事件，需结构性方案。
    var d=document.createElement('div');d.id='__mb_tb';d.style.cssText='position:fixed;top:0;left:0;right:0;z-index:2147483647;background:#1a1a2e;border-bottom:1px solid #2d2d4a;font:13px system-ui,sans-serif;color:#e8e8f0;box-shadow:0 2px 8px rgba(0,0,0,0.4);';
    // Tab bar
    var tb=document.createElement('div');tb.style.cssText='display:flex;align-items:center;gap:2px;padding:2px 8px;border-bottom:1px solid #2d2d4a;';
    tabs.forEach(function(t){
        var t2=document.createElement('div');t2.style.cssText='display:flex;align-items:center;gap:4px;padding:4px 6px;border-radius:6px;cursor:pointer;min-width:60px;max-width:140px;height:26px;font-size:12px;flex-shrink:0;color:#e8e8f0;background:'+(t.id===activeId?'#2d2d52':'transparent')+';';
        t2.addEventListener('mouseenter',function(){this.style.background='#2d2d52'});
        t2.addEventListener('mouseleave',function(){this.style.background=t.id===activeId?'#2d2d52':'transparent'});
        t2.addEventListener('click',function(e){if(e.isTrusted&&t.id!==activeId)cmd('switch',t.id)});
        var sp=document.createElement('span');sp.style.cssText='overflow:hidden;text-overflow:ellipsis;white-space:nowrap;flex:1;';sp.textContent=t.url&&t.url!=='about:blank'?t.url:'新标签页';
        t2.appendChild(sp);
        var cx=document.createElement('span');cx.textContent='×';cx.style.cssText='width:16px;height:16px;border-radius:4px;display:flex;align-items:center;justify-content:center;font-size:12px;color:#606080;cursor:pointer;flex-shrink:0;';
        cx.addEventListener('mouseenter',function(){this.style.background='#3d3d62'});cx.addEventListener('mouseleave',function(){this.style.background='transparent'});
        cx.addEventListener('click',function(e){if(!e.isTrusted)return;e.stopPropagation();cmd('close',t.id)});
        t2.appendChild(cx);tb.appendChild(t2);
    });
    var nt=document.createElement('button');nt.textContent='+';nt.style.cssText='width:24px;height:24px;border:none;background:transparent;color:#a0a0c0;border-radius:6px;cursor:pointer;font-size:16px;display:flex;align-items:center;justify-content:center;flex-shrink:0;margin-left:2px;';
    nt.addEventListener('mouseenter',function(){this.style.background='#2d2d52'});nt.addEventListener('mouseleave',function(){this.style.background='transparent'});
    nt.addEventListener('click',function(e){if(e.isTrusted)cmd('new',Date.now())});
    tb.appendChild(nt);d.appendChild(tb);
    // Navigation bar
    var nb=document.createElement('div');nb.style.cssText='display:flex;align-items:center;gap:4px;padding:6px 10px;';
    var act=null;for(var i=0;i<tabs.length;i++){if(tabs[i].id===activeId)act=tabs[i]}
    function bt(t,f,disabled){
        var b=document.createElement('button');b.textContent=t;b.style.cssText='width:28px;height:28px;border:none;background:transparent;color:#a0a0c0;border-radius:6px;cursor:pointer;font-size:14px;display:flex;align-items:center;justify-content:center;flex-shrink:0;'+(disabled?'opacity:0.3;':'');
        b.addEventListener('mouseenter',function(){this.style.background='#2d2d52'});b.addEventListener('mouseleave',function(){this.style.background='transparent'});
        b.addEventListener('click',function(e){if(e.isTrusted&&!disabled)f()});return b;
    }
    nb.appendChild(bt('←',function(){cmd('back',activeId)},!act||!act.can_back));
    nb.appendChild(bt('→',function(){cmd('forward',activeId)},!act||!act.can_forward));
    nb.appendChild(bt('↻',function(){window.location.reload()}));
    var u=document.createElement('input');u.style.cssText='flex:1;height:32px;border:1.5px solid #2d2d4a;border-radius:8px;background:#0f0f1a;color:#e8e8f0;padding:0 10px;font-size:13px;outline:none;min-width:0;';u.value=L.startsWith('about:blank')?'':L;
    u.placeholder='输入网址或搜索...';
    u.addEventListener('focus',function(){this.select()});
    // 粘贴/拖拽防线：粘贴剥掉换行与控制字符并限长 2048，阻止 drop 直接改输入框值或把链接/本地文件拖进窗口导航
    u.addEventListener('paste',function(e){
        if(!e.isTrusted)return;
        e.preventDefault();
        var txt=(e.clipboardData&&e.clipboardData.getData('text')||'').replace(/[\r\n\u0000-\u001f]/g,'').trim().slice(0,2048);
        if(txt){u.value=txt}
    });
    u.addEventListener('dragover',function(e){if(e.isTrusted)e.preventDefault()});
    u.addEventListener('drop',function(e){if(e.isTrusted)e.preventDefault()});
    // 用户输入缓冲：程序化回填 u.value 不触发 input 事件，缓冲值不会被地址栏同步覆盖
    // （点「→」按钮会让输入框失焦，失焦瞬间同步会把 u.value 重置回当前 URL，导致点击时读到旧值）
    if(keepFocus)u.value=keepValue;
    u.addEventListener('keydown',function(e){if(e.isTrusted&&e.key==='Enter'&&!e.isComposing){var v=u.value.trim();if(v)cmd('nav',v)}});
    nb.appendChild(u);
    var gb=document.createElement('button');gb.textContent='→';gb.style.cssText='width:28px;height:28px;border:none;background:#6366f1;color:#fff;border-radius:6px;cursor:pointer;font-size:14px;display:flex;align-items:center;justify-content:center;flex-shrink:0;';
    // 点击按钮会让输入框先失焦，失焦瞬间地址栏同步会把输入值重置回当前 URL，
    // 因此在 mousedown（失焦之前）先快照用户输入的值
    var snap='';
    gb.addEventListener('mousedown',function(e){if(e.isTrusted)snap=u.value});
    gb.addEventListener('click',function(e){if(!e.isTrusted)return;var v=(snap||u.value).trim();if(v)cmd('nav',v)});
    nb.appendChild(gb);
    nb.appendChild(bt('🐞',function(){cmd('devtools',activeId)}));
    nb.appendChild(bt('⚙',function(){var panel=document.getElementById('__mb_settings');if(panel){panel.style.display=panel.style.display==='none'?'flex':'none';p()}}));
    d.appendChild(nb);
    // Settings panel: 退出自动清除 / 清除缓存
    var sp2=document.createElement('div');sp2.id='__mb_settings';sp2.style.cssText=(keepPanelOpen?'display:flex':'display:none')+';align-items:center;gap:14px;padding:6px 12px;border-top:1px solid #2d2d4a;background:#151527;font:12px system-ui,sans-serif;color:#e8e8f0;';
    var row=document.createElement('span');row.textContent='退出时清除数据';
    var tg=document.createElement('div');tg.style.cssText='width:32px;height:18px;border-radius:9px;cursor:pointer;flex-shrink:0;background:'+(settings.auto_clear_on_exit?'#6366f1':'#2d2d4a')+';position:relative;';
    tg.innerHTML='<div style="width:14px;height:14px;border-radius:50%;background:#fff;position:absolute;top:2px;left:'+(settings.auto_clear_on_exit?16:2)+';transition:left .15s"></div>';
    tg.addEventListener('click',function(e){if(e.isTrusted)cmd('autoclear','1')});
    var clr=document.createElement('button');clr.textContent='清除浏览数据';clr.title='清除缓存与 Cookie 等全部浏览数据（会退出登录）';clr.style.cssText='padding:3px 10px;border:none;border-radius:5px;background:#6366f1;color:#fff;font-size:11px;cursor:pointer;';
    clr.addEventListener('click',function(e){if(e.isTrusted)cmd('clear_cache','1')});
    sp2.appendChild(row);sp2.appendChild(tg);sp2.appendChild(clr);
    d.appendChild(sp2);
    // Welcome page for about:blank (including about:blank?__mb_new=... and __mb_close=...)
    if(L.startsWith('about:blank')){
        var w=document.createElement('div');w.id='__mb_welcome';w.style.cssText='display:flex;align-items:center;justify-content:center;height:calc(100vh - 80px);background:#0f0f1a;';
        var wc=document.createElement('div');wc.style.cssText='text-align:center;color:#606080;';
        wc.innerHTML='<div style="font-size:48px;opacity:0.4;margin-bottom:16px;">🌐</div><h2 style="font-size:18px;font-weight:600;margin-bottom:8px;color:#e8e8f0;">迷你浏览器</h2><p>输入网址开始浏览</p>';
        w.appendChild(wc);d.appendChild(w);
    }
    document.body.prepend(d);
    if(keepFocus){try{u.focus();u.setSelectionRange(u.value.length,u.value.length)}catch(e){}}
    var p=function(){
        var e=document.getElementById('__mb_tb');
        if(!e)return;
        if(env&&env.basePad===undefined){env.basePad=parseInt(getComputedStyle(document.body).paddingTop)||0}
        var base=env?(env.basePad||0):(parseInt(getComputedStyle(document.body).paddingTop)||0);
        document.body.style.paddingTop=(base+e.offsetHeight)+'px';
    };
    setTimeout(p,50);
    // 地址栏同步：仅在输入框未聚焦时回填，避免覆盖用户正在输入的内容（interval 句柄放闭包共享 env，不写 window）
    var syncIv=function(){
        if(env&&env.syncIv){clearInterval(env.syncIv);env.syncIv=null}
        var id=setInterval(function(){if(!document.body.contains(u)){clearInterval(id);if(env&&env.syncIv===id)env.syncIv=null;return}if(document.activeElement===u)return;var b=window.location.href;if(b&&!b.startsWith('about:blank')&&u.value!==b)u.value=b},500);
        if(env)env.syncIv=id;
    };
    syncIv();
    } // buildUI end
    }catch(e){}
})();"#;


