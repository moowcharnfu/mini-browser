fn main() {
    // 为自定义 #[tauri::command] 启用 ACL 清单：生成 allow-<cmd> 权限并在 capabilities 中显式授权。
    // 一旦存在 app manifest，tauri 会对本地与远程 origin 的自定义命令都执行 ACL 检查
    // （见 tauri-2.11.2 src/webview/mod.rs 的 has_app_manifest 分支）——
    // 远程页面即便意外获得 IPC 通道，也无法调用未授权命令。
    let attrs = tauri_build::Attributes::new().app_manifest(
        tauri_build::AppManifest::new().commands(&[
            "create_tab",
            "activate_tab",
            "close_tab",
            "navigate_to_url",
            "reload_tab",
            "go_back_tab",
            "go_forward_tab",
            "open_devtools_tab",
            "resize_content_area",
            "get_settings",
            "set_settings",
            "clear_browsing_data",
        ]),
    );
    tauri_build::try_build(attrs).expect("failed to run tauri build script");
}
