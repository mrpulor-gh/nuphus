//! Nuphus Tauri application entry

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

// Shelf 退出持久化经 commands::process::shelf::persist_and_mirror（元数据行+镜像一并落盘）
use nuphus::agent::events::EventEmitter;
use std::sync::atomic::{AtomicBool, Ordering};
use tauri::{Emitter, Manager};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, ShortcutState};

mod command_conventions;
mod commands;
mod emitter;
mod ext_agent;
mod handoff_server;
mod macos_permissions;
mod mobile_server;
mod models;
mod plugin_apps;
mod preview_protocol;
mod relay_client;
mod render;
mod resource_gate;
mod shortcut;
mod speech;
mod splash;
mod stall_probe;
mod startup_guard;
mod state;
mod utils;
mod video;

/// 退出持久化只允许启动一次：窗口关闭与托盘退出可能并发触发。
static EXIT_FLUSH_STARTED: AtomicBool = AtomicBool::new(false);

/// 退出前保存当前 session（元数据行 + Shelf 磁盘镜像），再退出应用。
///
/// 序列化大快照（可达数 MB）、等待数据库连接、执行快照裁剪都可能耗时数秒；
/// 原实现直接跑在主线程上，窗口关闭/托盘退出会表现为「点了没反应」。
/// 这里放到后台线程，主线程立即返回事件循环；另起看门狗兜底，避免持久化
/// 自身卡住（DB 等待上限 30s）时应用永远退不掉。
///
/// 时序约定（2026-10-19 大王定调）：**持久化完成即退**，不等待、不延时；
/// 看门狗 8s 只是「持久化卡死」的兜底上限——正常路径 1~2s 内完成，8s
/// 已远超合理耗时，缩小残留窗口（关窗后 1~2s 内重开不撞旧进程）。
fn spawn_exit_flush_and_exit(app: tauri::AppHandle) {
    if EXIT_FLUSH_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let persist_app = app.clone();
    std::thread::spawn(move || {
        let persist = || {
            if let Some(state) = persist_app.try_state::<crate::state::AppState>() {
                // 快照保护名单先于 runtime 锁收集，避免嵌套加锁
                let protected =
                    crate::commands::process::shelf::protected_snapshot_ids(state.inner());
                if let Ok(guard) = state.runtime.lock() {
                    if let Some(rt) = guard.leader_agent.as_ref() {
                        crate::commands::process::shelf::persist_and_mirror(
                            "leader",
                            rt.session(),
                            &protected,
                        );
                    }
                    if let Some(wa) = guard.workflow_agent.as_ref() {
                        crate::commands::process::shelf::persist_and_mirror(
                            "workflow",
                            wa.session(),
                            &protected,
                        );
                    }
                }
            }
        };
        // 持久化是 best-effort：panic 也不能阻止退出
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(persist));
        persist_app.exit(0);
    });
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(8));
        app.exit(0);
    });
}

/// 桌面工具热键映射：键位（默认 `Ctrl+1/2/3`，可被覆盖改键）→ 工具模式。
///
/// 工具热键解析（按「当前覆盖」实时判定）：键位 → 工具名。
///
/// 与注册所用的默认/覆盖集合（GLOBAL_TOOL_HOTKEYS + shortcut_overrides）保持一致，
/// 改键（v1.5.1）后新旧键都能命中；比较走 normalize_hotkey，兼容库输出
/// （形如 `control+Digit4`）与存储写法（`Ctrl+4`）两类形态。
fn resolve_tool_hotkey(
    key: &str,
    overrides: &std::collections::BTreeMap<String, String>,
) -> Option<String> {
    let nk = normalize_hotkey(key);
    for (id, default_key) in crate::commands::config::preferences::GLOBAL_TOOL_HOTKEYS {
        let cur = overrides.get(id).map(String::as_str).unwrap_or(default_key);
        if normalize_hotkey(cur) == nk {
            return Some(id.rsplit('.').next().unwrap_or(id).to_string());
        }
    }
    None
}

/// 热键字符串归一：大小写 / 空格 / `ctrl|control` / `cmdorctrl` / `Digit` 前缀差异全部消掉。
fn normalize_hotkey(s: &str) -> String {
    let mut t = s.to_ascii_lowercase().replace(' ', "");
    for (from, to) in [
        ("cmdorctrl", "ctrl"),
        ("commandorcontrol", "ctrl"),
        ("control", "ctrl"),
        ("digit", ""),
    ] {
        t = t.replace(from, to);
    }
    t
}

/// Win11 系统圆角：main 窗口是无装饰窗口（tauri.conf.json `decorations: false`），
/// 四角默认裁成直角。这里向 DWM 声明圆角偏好，由系统按 Win11 规范裁剪四角。
/// Win10 及更早系统没有该属性，调用失败即保持直角（不视为错误）。
#[cfg(target_os = "windows")]
fn apply_win11_rounded_corners<R: tauri::Runtime>(window: &tauri::WebviewWindow<R>) {
    use windows_sys::Win32::Graphics::Dwm::{
        DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    };

    let Ok(hwnd) = window.hwnd() else {
        return;
    };
    // tauri hwnd() 返回 windows crate 的 HWND(pub *mut c_void)，取 .0 原始指针
    let raw: *mut core::ffi::c_void = hwnd.0;
    let preference: i32 = DWMWCP_ROUND;
    unsafe {
        let hr = DwmSetWindowAttribute(
            raw,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            &preference as *const i32 as *const core::ffi::c_void,
            std::mem::size_of::<i32>() as u32,
        );
        if hr < 0 {
            tracing::debug!("DwmSetWindowAttribute(CORNER_PREFERENCE) 未生效: {hr:#x}");
        }
    }
}

/// Windows Shell 图标缓存自愈（dev 场景专项）。
///
/// 根因（2026-10-25 实证）：`cargo build`（含 opencode 每轮 build 验证）会 in-place
/// 覆盖 nuphus.exe，Explorer 若在写入窗口期读到半写 PE，会把「白纸/空白文件图标」
/// 按「路径 + 时间戳/大小」为键写进图标缓存并长期驻留——桌面快捷方式此后一直显示
/// 空白图标，与 icon.ico / exe 内嵌资源是否完好无关（三层验证：源文件、本地 exe、
/// CI 安装包的图标提取均逐像素一致）。安装/升级/updater 链路的同类刷新见
/// src-tauri/installer-hooks.nsh。
///
/// 这里在每次 GUI 启动时对 exe 文件及其所在目录发 SHChangeNotify，促使 Explorer
/// 重取文件信息（含图标），坏条目在下次启动即自愈：
/// - SHCNE_UPDATEITEM(0x2000)：单文件属性/图标已变
/// - SHCNE_UPDATEDIR(0x1000)：目录内容已变，重读目录视图
///
/// 均为用户级通知、无返回值、失败无副作用；CLI 形态（task 子命令）不走本路径。
#[cfg(target_os = "windows")]
fn refresh_shell_icon_cache() {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::{
        SHChangeNotify, SHCNE_UPDATEDIR, SHCNE_UPDATEITEM, SHCNF_PATH,
    };

    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let Some(dir) = exe.parent() else {
        return;
    };
    let mut exe_wide: Vec<u16> = exe.as_os_str().encode_wide().collect();
    exe_wide.push(0);
    let mut dir_wide: Vec<u16> = dir.as_os_str().encode_wide().collect();
    dir_wide.push(0);

    // SAFETY: shell32!SHChangeNotify 为稳定公开 API；dwItem1 传以 NUL 结尾的宽路径
    // （SHCNF_PATH 语义），dwItem2 为空；调用不转移内存所有权、无返回值。
    unsafe {
        SHChangeNotify(
            SHCNE_UPDATEITEM as i32,
            SHCNF_PATH,
            exe_wide.as_ptr().cast(),
            std::ptr::null(),
        );
        SHChangeNotify(
            SHCNE_UPDATEDIR as i32,
            SHCNF_PATH,
            dir_wide.as_ptr().cast(),
            std::ptr::null(),
        );
    }
}

#[cfg(not(target_os = "windows"))]
fn refresh_shell_icon_cache() {}

fn main() {
    // 外部 Agent 上报 CLI：`nuphus.exe task <verb> ...`（方案 A——旁车 bin nuphus-task
    // 已废止，上报逻辑并入 lib 的 nuphus::handoff::cli，本进程以 `task` 子命令直接承载）。
    // 必须位于一切 Tauri 初始化之前：CLI 形态只发一次门铃 POST 随即退出，不建窗口、
    // 不拉第二个桌面实例（派发契约 [5] 红线：Agent 不得启动桌面主程序的 GUI 形态）。
    // 注意：release 下 windows_subsystem="windows" 无控制台，CLI 的 stderr 输出不可见
    // ——既有约束，保持现状（上报的退出码对调用方始终可见）。
    let argv: Vec<String> = std::env::args().collect();
    if argv.get(1).map(String::as_str) == Some("task") {
        let code = nuphus::handoff::run_task_cli(&argv[1..]);
        // std 未提供 ExitCode → i32 的取值口（ExitCode 设计上只作 main 返回类型）；
        // SUCCESS/FAILURE 即本入口仅有的两种返回，显式映射为 0/1，与并入前旁车 bin 的退出码逐一致。
        std::process::exit(if code == std::process::ExitCode::SUCCESS {
            0
        } else {
            1
        });
    }
    // Windows：启动即自愈 Shell 图标缓存坏条目（构建覆盖 exe 后被 Explorer
    // 缓存的「白纸图标」）。放在 CLI 分支之后——task 形态不建窗口、无需刷新。
    refresh_shell_icon_cache();

    // Inject the persisted external-browser CDP endpoint into the process env so
    // future BrowserClient::new() picks it up; any MCP server child process
    // spawned later inherits it.
    let prefs = nuphus::config::UserPreferences::load();
    if let Some(url) = &prefs.browser_cdp_url {
        if !url.is_empty() {
            std::env::set_var("NUPHUS_MCP_BROWSER_CDP_URL", url);
            // Identity envs power attach self-healing in BrowserClient::new()
            // (fingerprint windows reopen on a new random debug port).
            if let Some(id) = &prefs.browser_identity {
                std::env::set_var("NUPHUS_BROWSER_NAME", &id.name);
                std::env::set_var("NUPHUS_BROWSER_EXE_PATH", &id.exe_path);
                if let Some(dir) = &id.user_data_dir {
                    std::env::set_var("NUPHUS_BROWSER_USER_DATA_DIR", dir);
                }
            }
        }
    }

    // Install panic hook to persist panic info to file (preserved even if terminal closes)
    let panic_path = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from("."))
        .join(".nuphus")
        .join("panic.log");
    std::panic::set_hook(Box::new(move |info| {
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            s.to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "unknown panic payload".to_string()
        };
        let location = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_else(|| "unknown location".to_string());
        let msg = format!(
            "[{}] PANIC at {}\n  payload: {}\n",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f"),
            location,
            payload
        );
        let _ = std::fs::create_dir_all(panic_path.parent().unwrap_or(std::path::Path::new(".")));
        let _ = std::fs::write(&panic_path, msg);
    }));

    // Initialize logging (tracing + file output)
    nuphus::utils::init_logging();

    // ── 单实例守卫（默认开启）──────────────────────────────────────────────
    // 上面的 `task` 子命令分支已提前 return，不会走到这里；其余启动形态（快捷方式、
    // 开始菜单、托盘重开）一律受守卫约束。
    //
    // dev / 自动化需要两个实例并存时设 NUPHUS_ALLOW_MULTI_INSTANCE=1 绕过，默认拦截。
    // 拦截不是静默退出：第二实例的 argv/cwd 交给第一实例，回调里还原并聚焦主窗
    // （用户感知为「点图标 = 打开已有窗口」，与托盘「显示」同一套动作）。
    let allow_multi_instance = std::env::var("NUPHUS_ALLOW_MULTI_INSTANCE")
        .map(|v| v.trim() == "1")
        .unwrap_or(false);
    if allow_multi_instance {
        tracing::warn!(
            "[SingleInstance] NUPHUS_ALLOW_MULTI_INSTANCE=1，本次允许多开（调试用，勿用于发布）"
        );
    }

    let mut builder =
        preview_protocol::register(tauri::Builder::default()).manage(state::AppState::default());

    // 必须是**第一个** plugin（官方硬要求）：插件按注册顺序执行，第二实例要在其余
    // setup 之前被裁掉——否则会先建 splash/主窗、抢全局热键、抢 18771 门铃端口。
    if !allow_multi_instance {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, argv, cwd| {
            // 主窗在 setup 里被 hide()（splash 期间），此时 show 会露出尚未渲染的白页；
            // 启动未完成就什么都不做——finish_startup 自己会 show + set_focus。
            if !crate::commands::toolbar::STARTUP_FINISHED.load(Ordering::SeqCst) {
                tracing::info!(
                    "[SingleInstance] 已有实例正在启动中，第二实例退出（splash 继续；argv={argv:?}, cwd={cwd}）"
                );
                return;
            }
            match app.get_webview_window("main") {
                Some(window) => {
                    // 与托盘「显示」/ 托盘左键同一套动作：先还原再显示，最后抢焦点
                    let _ = window.unminimize();
                    let _ = window.show();
                    let _ = window.set_focus();
                    tracing::info!("[SingleInstance] 已有实例在运行，已唤醒主窗并退出第二实例");
                }
                None => tracing::warn!(
                    "[SingleInstance] 已有实例在运行，但 main 窗口缺失，无法唤醒（argv={argv:?}, cwd={cwd}）"
                ),
            }
        }));
    }

    let app = builder
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, shortcut, event| {
                    if event.state == ShortcutState::Pressed {
let key = shortcut.to_string();
                        // ── 桌面工具热键：唤起主窗并交给前端执行对应工具 ──
                        // 与工作流控制热键（Ctrl+Q / Ctrl+Shift+Q）分流：工具热键不依赖
                        // 运行中的工作流，任何时候都该可用。键位按「当前覆盖」实时解析
                        // （v1.5.1 改键后新旧键都必须命中，见 resolve_tool_hotkey）。
                        let overrides = nuphus::config::UserPreferences::load().shortcut_overrides;
                        if let Some(tool) = resolve_tool_hotkey(&key, &overrides) {
                            tracing::info!("[Hotkey] {} 唤起桌面工具: {}", key, tool);
                            if let Some(main) = app.get_webview_window("main") {
                                let _ = main.show();
                                let _ = main.unminimize();
                                let _ = main.set_focus();
                            }
                            if let Err(e) = app.emit(
                                "desktop-tool-hotkey",
                                serde_json::json!({ "tool": tool, "source": "global-shortcut" }),
                            ) {
                                tracing::warn!("[Hotkey] 派发工具热键失败: {e}");
                            }
                            return;
                        }

                        let state = app.state::<crate::state::AppState>();
                        let engine = state.workflow_engine.clone();
                        let signals = state.signals.clone();
                        let app = app.clone();
                        tauri::async_runtime::spawn(async move {
                            let active_id = nuphus::workflow::hud_control::active_id(&signals);
                            // 旧实现是 `if let Some(id) = active_id { ... }` 且**没有 else**：
                            // 取不到活动工作流时两个快捷键都静默失效，用户按了毫无反馈
                            // （active_id 由执行器 set_active/clear_active 维护）。
                            let Some(id) = active_id else {
                                tracing::warn!("[Hotkey] {} 无活动工作流，已忽略", key);
                                crate::commands::hud::show(
                                    &app,
                                    "当前没有正在运行的工作流",
                                    "warning",
                                    0,
                                );
                                return;
                            };
                            {
                                let engine = engine.read().await;
                                // Ctrl+Q = 暂停/继续切换
                                if key.contains('Q') && !key.contains("Shift") {
                                    if engine.is_paused(&id).await {
                                        engine.resume_workflow(&id).await;
                                        tracing::info!("[Hotkey] Ctrl+Q 恢复: {}", id);
                                    } else {
                                        engine.pause_workflow(&id).await;
                                        tracing::info!("[Hotkey] Ctrl+Q 暂停: {}", id);
                                    }
                                }
                                // Ctrl+Shift+Q = 终止
                                else if key.contains('Q') && key.contains("Shift") {
                                    engine.cancel_workflow(&id).await;
                                    nuphus::workflow::hud_control::mark_user_cancelled();
                                    tracing::info!("[Hotkey] Ctrl+Shift+Q 终止: {}", id);
                                }
                            }
                        });
                    }
                })
                .build(),
        )
        .invoke_handler(tauri::generate_handler![
            commands::list_memories,
            commands::update_memory,
            commands::delete_memory,
            commands::toggle_mark_memory,
            commands::configure_llm,
            commands::clear_provider_api_key,
            commands::get_jev_config,
            commands::save_jev_config,
            commands::clear_jev_api_key,
            commands::test_jev_connection,
            commands::get_laya_config,
            commands::save_laya_config,
            commands::clear_laya_api_key,
            commands::test_laya_connection,
            commands::get_workflow_enhanced_mode,
            commands::set_workflow_enhanced_mode,
            commands::switch_model,
            commands::set_model_context_window,
            commands::set_model_transport,
            commands::set_relation,
            commands::get_agent_models,
            commands::get_effective_model,
            commands::get_provider_context,
            commands::set_agent_model,
            commands::send_message_cmd,
            commands::preload_model,
            commands::preload_ocr,
            models::bootstrap::vision_models_status,
            models::bootstrap::splash_bootstrap_status,
            commands::approve_once_security,
            commands::approve_session_security,
            commands::reject_security,
            commands::get_tools,
            commands::execute_tool,
            commands::get_memory_stats,
            commands::get_timeline_index_stats,
            commands::get_memory_overview,
            commands::get_session_history,
            commands::get_session_detail,
            commands::get_desktop_status,
            commands::get_hooks_status,
            commands::get_knowledge_items,
            commands::delete_knowledge_item,
            commands::search_knowledge,
            commands::list_knowledge,
            commands::list_knowledge_tags,
            commands::delete_knowledge,
            commands::get_session_info,
            commands::get_chat_history,
            commands::get_current_config,
            commands::is_llm_configured,
            commands::get_tool_permissions,
            commands::get_browser_cdp_url,
            commands::set_browser_cdp_url,
            commands::get_browser_connection,
            commands::test_browser_cdp_url,
            commands::detect_cdp_browsers,
            // -- 数据目录（只读列举；路径解析 + 存在性判定）--
            commands::list_data_dirs,
            commands::interrupt,
            // -- 后台任务（跨工具调用存活的子进程）--
            commands::list_background_tasks,
            commands::kill_background_task,
            commands::count_retained_background_tasks,
            commands::pause_execution,
            commands::continue_execution,
            commands::append_instruction,
            commands::terminate_execution,
            commands::graceful_stop,
            commands::force_reset,
            commands::set_mode,
            commands::get_current_mode,
            commands::is_busy,
            commands::get_execution_state,
            commands::get_append_queue,
            commands::remove_append_queue_item,
            commands::list_custom_agents,
            commands::save_custom_agent,
            commands::delete_custom_agent,
            commands::get_active_custom_agent,
            commands::set_active_custom_agent,
            commands::agent_init,
            commands::handoff_ensure,
            commands::agent_status,
            commands::list_agent_statuses,
            commands::list_agent_deliverables,
            commands::delete_agent_deliverable,
            commands::notify_ext_agent_removed,
            commands::list_shelf_sessions,
            commands::switch_session,
            commands::new_chat_session_cmd,
            commands::create_project_chat,
            commands::rename_session_cmd,
            commands::archive_session,
            commands::has_resume_candidate,
            commands::resume_latest_session,
            commands::current_context_usage,
            commands::list_external_agents,
            commands::upsert_external_agent,
            commands::delete_external_agent,
            commands::extract_agent_icon,
            commands::set_tool_permissions,
            commands::retry_agent,
            commands::list_models,
            commands::get_default_model,
            commands::test_llm_connection,
            commands::list_provider_models,
            commands::refresh_provider_models,
            commands::get_provider_base_url,
            commands::add_provider_model,
            commands::clear_provider_models,
            commands::get_supported_providers,
            commands::create_custom_provider,
            commands::update_custom_provider,
            commands::remove_custom_provider,
            commands::chatgpt_accounts,
            commands::chatgpt_login,
            commands::chatgpt_cancel_login,
            commands::chatgpt_models,
            commands::chatgpt_logout,
            commands::oauth_begin,
            commands::oauth_status,
            commands::oauth_logout,
            commands::get_capabilities,
            macos_permissions::get_macos_permission_status,
            macos_permissions::request_macos_permission,
            macos_permissions::open_macos_permission_settings,
            commands::set_capability,
            commands::set_capability_binding,
            commands::get_vision_resolution,
            commands::test_vision_model,
            commands::set_model_supports_vision,
            commands::set_model_supports_image_generation,
            commands::get_context_limit,
            commands::get_reasoning_effort,
            commands::set_reasoning_effort,
            commands::get_language,
            commands::set_language,
            commands::get_general_settings,
            commands::set_close_action,
            commands::set_chat_font_size,
            commands::set_hud_enabled,
commands::set_raise_on_done,
            commands::get_shortcut_overrides,
            commands::set_shortcut_overrides,
            commands::get_project_dir,
            commands::set_project_dir,
            commands::get_project_bookmarks,
            commands::set_project_bookmarks,
            commands::set_project_folder_archived,
            commands::set_session_group_collapsed_limit,
            commands::set_session_sort_prefs,
            commands::set_pinned_sessions,
            commands::execute_session_refine,
            commands::refine_skip,
            // -- 移动端局域网 server（默认关闭，设置页开关）--
            mobile_server::mobile_server_start,
            mobile_server::mobile_server_stop,
            mobile_server::mobile_server_status,
            mobile_server::mobile_server_ensure,
            mobile_server::mobile_token_regenerate,
            mobile_server::mobile_password_set,
            relay_client::relay_client_status,
            relay_client::relay_client_set_enabled,
            relay_client::relay_client_update_node,
            relay_client::relay_client_reset_official,
            relay_client::relay_caller_token_rotate,
            commands::get_session_refine_config,
            commands::set_session_refine_config,
            commands::submit_execution_rating,
            commands::approve_pending,
            commands::reject_pending,
            commands::get_pending_details,
            commands::submit_user_input,
            commands::reject_user_input,
            commands::get_tenets,
            commands::add_tenet,
            commands::update_tenet,
            commands::delete_tenet,
            commands::skill_install,
            commands::skill_install_git,
            commands::skill_remove,
            commands::skill_list,
            // -- 临时对话（Side Chat：复用 ExecAgent，用完即弃，不落库/不写记忆）--
            commands::side_chat_send,
            // Leader 派发伙伴的后端通道（不经前端；壳由 Rust 侧选）
            commands::side_chat_dispatch,
            commands::side_chat_append,
            commands::side_chat_prepare,
            commands::side_chat_remove_append_item,
            commands::side_chat_state,
            commands::side_chat_cancel,
            commands::side_chat_close,
            commands::side_chat_reset,
            commands::side_chat_save,
            commands::side_chat_history_list,
            commands::side_chat_history_delete,
            // -- MCP 管理（只读） --
            commands::list_mcp_servers,
            commands::list_mcp_tools,
            // -- App Plugin（应用插件体系：安装器 + KV + 主题快照）--
            plugin_apps::plugin_app_install,
            #[cfg(feature = "market")]
            plugin_apps::plugin_market_install,
            plugin_apps::plugin_app_list,
            plugin_apps::plugin_app_uninstall,
            plugin_apps::plugin_app_set_enabled,
            plugin_apps::plugin_app_pack,
            plugin_apps::plugin_kv_get,
            plugin_apps::plugin_kv_set,
            plugin_apps::plugin_kv_delete,
            plugin_apps::plugin_kv_keys,
            plugin_apps::plugin_agent_chat,
            plugin_apps::plugin_workflow_list,
            plugin_apps::plugin_workflow_run,
            plugin_apps::plugin_export_sample,
            plugin_apps::theme_snapshot_save,
            // -- Workflow --
            commands::wf_list,
            commands::wf_delete,
            commands::wf_stop,
            commands::wf_pause,
            commands::wf_resume,
            commands::wf_validate,
            commands::wf_save,
            commands::wf_run,
            commands::workflow_edit::wf_propose_scoped_edit,
            commands::wf_debug_run,
            commands::wf_debug_control,
            commands::wf_trace_list,
            commands::wf_trace_read,
            commands::wf_schedule_get,
            commands::wf_schedule_preview,
            commands::wf_schedule_set,
            commands::wf_schedule_remove,
            commands::wf_schedule_history_list,
            commands::wf_schedule_history_get,
            commands::wf_schedule_history_delete,
            commands::wf_gate_status,
            commands::wf_tools,
            commands::wf_layout_get,
            commands::wf_layout_save,
            // -- Annotation --
            commands::get_annotations,
            commands::add_annotation,
            commands::update_annotation,
            commands::remove_annotation,
            // -- Chat Agent --
            commands::chat_agent_list,
            commands::chat_agent_save,
            commands::chat_agent_delete,
            commands::chat_agent_set_active,
            commands::chat_agent_get_active,
            commands::chat_agent_list_inline,
            commands::chat_agent_update_inline,
            // -- Desktop 工具直通命令 --
            commands::desktop::desktop_mouse_position,
            commands::desktop::desktop_register_application,
            commands::desktop::desktop_clipboard_read_file_paths,
            commands::desktop::desktop_clipboard_write,
            // -- 字典 OCR 命令 --
            commands::dict_ocr::dict_ocr_analyze,
            commands::dict_ocr::dict_ocr_binarize_preview,
            commands::dict_ocr::dict_ocr_extract,
            commands::dict_ocr::dict_ocr_recognize,
            commands::dict_ocr::dict_ocr_save_char,
            commands::dict_ocr::dict_ocr_auto_gaps,
            commands::dict_ocr::dict_ocr_auto_match,
            commands::dict_ocr::dict_ocr_list_dicts,
            commands::dict_ocr::dict_ocr_identify_segments,
            commands::dict_ocr::dict_remove_char,
            commands::dict_ocr::save_temp_image,
            commands::dict_ocr::read_image_base64,
            commands::dropped_files::begin_dropped_file,
            commands::dropped_files::append_dropped_file,
            commands::dropped_files::abort_dropped_file,
            commands::dict_ocr::dict_list,
            commands::dict_ocr::dict_load,
            commands::dict_ocr::dict_delete,
            commands::finish_startup,
            commands::splash_status_update,
            commands::splash_skip_download,
            // -- 全屏遮罩覆盖窗截图 --
            commands::start_overlay_mask,
            commands::overlay_magnifier_region,
            commands::overlay_capture_confirm,
            commands::overlay_capture_done,
            commands::overlay_capture_save_only,
            commands::overlay_capture_cancel,
            commands::overlay_pick_color,
            commands::take_capture_result,
            // -- HUD overlay --
            commands::hud::hud_update,
            commands::hud::hud_hide,
            commands::hud::hud_pause,
            commands::hud::hud_resume,
            commands::hud::hud_stop,
            commands::export_error_log,
            commands::file_ops::copy_file_as,
            // -- Speech-to-text --
            speech::commands::stt_start,
            speech::commands::stt_stop,
            speech::commands::stt_cancel,
            speech::commands::stt_status,
            speech::commands::stt_recognize_file,
            speech::download::stt_download_model,
            // -- Video subtitle extraction --
            video::commands::video_extract_subtitles,
            // -- 文件预览（AI 回复路径点击） --
            commands::read_file,
            commands::read_file_base64,
            commands::open_path,
            commands::reveal_path,
            // -- 用户图片入库（皮肤背景/头像：复制进应用数据目录，前端只存路径）--
            commands::save_user_image,
            // -- 内置工具命令（PDF/图片/视频；内部机制，非 agent 工具调用项） --
            commands::tools::pdf::pdf_merge,
            commands::tools::pdf::pdf_compress,
            commands::tools::pdf::pdf_page_count,
            commands::tools::pdf::pdf_extract_text,
            commands::tools::pdf::pdf_images_to_pdf,
            commands::tools::pdf::pdf_extract_pages,
            commands::tools::pdf::pdf_rotate,
            commands::tools::image::image_compress,
            commands::tools::image::image_convert,
            commands::tools::image::image_resize,
            commands::tools::image::image_info,
            commands::tools::image::image_stitch,
            commands::tools::image::image_compress_batch,
            commands::tools::image::image_convert_batch,
            commands::tools::image::image_resize_batch,
            commands::tools::video::video_compress,
            commands::tools::video::video_extract_audio,
            commands::tools::video::video_extract_frames,
            commands::tools::video::video_info,
            commands::tools::video::video_to_gif,
            commands::tools::video::video_cut,
            commands::tools::video::audio_convert,
            commands::tools::doc::doc_extract_text,
            commands::tools::voice::voice_clone,
            // -- 外链：桌面端 WebView 不处理 target="_blank"，交系统浏览器 --
            commands::open_external,
            // -- Agent 浏览器窗口：把 CDP 那个 Chrome 提到前台（人要看/要示范时）--
            commands::browser_show_window,
                        commands::browser_open_url,
            // -- Document render service (pdf.js in main webview) --
            render::commands::pdf_render_done,
            render::commands::pdf_render_error,
            // -- CHANGELOG（编译期嵌入，离线可读；版本与更新页展示本版改动）--
            commands::get_changelog,
        ])
        .setup(|app| {
            let desktop_state = app.state::<state::AppState>();
            nuphus::tools::desktop_approval::install_host(
                &desktop_state.signals,
                std::sync::Arc::new(emitter::CompoundEmitter::new(app.handle().clone(), &desktop_state)),
                desktop_state.cancel_flag.clone(),
            );
            // ── 便携模式桌面快捷方式自建 ──
            // npm 一键安装 / 手工拷贝的便携 exe 不经安装器 → 无桌面图标，用户找不到。
            // 仅便携模式且 .lnk 不存在时创建一次；NSIS/Program Files 安装自动跳过。
            crate::shortcut::ensure_portable_desktop_shortcut();

            // ── wry 拖放注册修复 ──
            // main 窗口必须以 visible=true 创建，否则 WebView2 内部子窗口未就绪，
            // wry 的 RegisterDragDrop 失败 → 文件拖放失效（禁止光标）。
            // 这里创建后立即隐藏，保持 splash→main 启动流程不变
            // （见 tauri issue #14643 / wry issue #1639）。
            if let Some(main) = app.get_webview_window("main") {
                // 窗口阴影**保持关闭**（2026-10-09 二次定案，勿再打开）：
                // · 打开 = Tao 在 WM_NCCALCSIZE 按 inset 收紧客户区、由 DWM 画投影，同时必然
                //   带来一条 1px 深色边框线（浅色主题下尤其刺眼）。大王的裁决：**偶尔找不到
                //   窗口边，好过一直有这条令人难受的黑边**。
                // · 关闭的代价：无投影——窗口压在白色背景上时边界不显眼。取舍已知且已接受。
                // 若将来要「有边界感但不要黑边」，正确做法是 CSS 侧一圈**主题化内描边**（不碰
                // DWM），而不是重新打开这个开关。
                #[cfg(target_os = "windows")]
                if let Err(error) = main.set_shadow(false) {
                    tracing::warn!("Failed to disable main window shadow: {error}");
                }
                // 无边框窗口的四角按系统圆角规范裁剪（Win11+；更早系统自动保持直角）
                #[cfg(target_os = "windows")]
                apply_win11_rounded_corners(&main);
                let _ = main.hide();
            }

            // splash 同为无装饰窗口（配置与 main 一致）：四角同样走系统圆角，
            // 否则启动画面是唯一一个直角窗口，视觉上不统一。
            #[cfg(target_os = "windows")]
            if let Some(splash) = app.get_webview_window("splash") {
                apply_win11_rounded_corners(&splash);
            }

            // Register video subtitle pipeline into the nuphus lib tool bridge
            // (single process, fn-pointer injection — no IPC).
            crate::video::commands::init_bridge(app.handle());

            // Register the PDF render service (main-webview pdf.js) into the
            // nuphus lib render bridge — same injection pattern as video.
            crate::render::commands::init_bridge(app.handle());

            // Register agent_dispatch orchestration into the nuphus lib bridge
            // (fn-pointer injection — same pattern as video/render).
            crate::ext_agent::init_bridge(app.handle());
            // side_chat_dispatch 工具执行桥（Leader 派发伙伴，模式同 ext_agent）
            commands::side_chat::init_dispatch_bridge(app.handle());

            // 注：capture_overlay（WebView 截图遮罩）**不再启动预创建**。
            // Windows 截图已走原生遮罩链路（`commands/capture/`，Win32 分层窗口），
            // 这个 WebView 只有在「非 Windows 且未被原生实现接管」的兜底链路上才用得到；
            // 启动即创建只会让 WebView2 进程常驻（任务管理器可见，2026-10-05 大王要求按需加载）。
            // 真正走到旧链路时由 `start_overlay_mask` → `ensure_overlay` 按需创建。

            // HUD 窗口由 tauri.conf.json 声明（label="hud"，visible=false），
            // **不走 `hud::create()`** —— 但拖动检测与初始定位必须在这里挂上：
            //   · 不挂 `observe_user_drag`：`HUD_USER_MOVED` 永远为 false，用户拖完
            //     下一次 show() 又会被弹回右下角（表现为"拖不动"）；
            //   · 不定位：窗口会停在 macOS 给的默认位置（实测屏幕中部），只是在
            //     children 可见前没人发现；首次 show() 虽然也会定位，但启动即就位更稳。
            match app.get_webview_window("hud") {
                Some(hud) => {
                    commands::hud::observe_user_drag(&hud);
                    commands::hud::position_bottom_right(&hud);
                }
                None => {
                    tracing::warn!("HUD 窗口缺失：tauri.conf.json 应声明 label=\"hud\" 的窗口")
                }
            }

            // ── 注册工作流全局快捷键（不依赖鼠标）──
            {
                let gs = app.global_shortcut();
                for key in ["Ctrl+Q", "Ctrl+Shift+Q"] {
                    gs.register(key).unwrap_or_else(|e| {
                        tracing::warn!("Failed to register global shortcut {}: {}", key, e);
                    });
                }
// 桌面工具热键：默认 Ctrl+1 截图 / Ctrl+2 选区 / Ctrl+3 取色；
            // 用户可在「通用 → 快捷键」改键（shortcut_overrides，v1.5.1 起可编辑），
            // 启动时按覆盖注册；单独注册并逐个告警：某个被占用不影响其余两个。
            {
                let overrides = nuphus::config::UserPreferences::load().shortcut_overrides;
                for (id, default_key) in crate::commands::config::preferences::GLOBAL_TOOL_HOTKEYS {
                    let key = overrides.get(id).map(String::as_str).unwrap_or(default_key);
                    gs.register(key).unwrap_or_else(|e| {
                        tracing::warn!(
                            "Failed to register desktop tool shortcut {} ({}): {}",
                            key, id, e
                        );
                    });
                }
            }
                tracing::info!(
                    "Global shortcuts: Ctrl+Q(pause/resume) Ctrl+Shift+Q(stop) Ctrl+1(截图) Ctrl+2(选区) Ctrl+3(取色)"
                );
            }

            // ── 随包只读资产落盘 ──
            // 内置技能 / ui-maps 示例 / mcp 示例配置 / 经验样例在编译期内嵌，此处落盘到
            // 可写的 plugin 根。必须在 WorkflowEngine init 与技能加载之前——否则首启
            // 会看到"内置技能一个都没有"（安装包版的历史缺口，见 issue #8）。
            {
                let report = nuphus::utils::seed_plugin_assets(env!("CARGO_PKG_VERSION"));
                if report.is_notable() {
                    tracing::info!(
                        "plugin assets: 新增 {} 覆盖 {} 跳过 {} 失败 {} (plugin root: {})",
                        report.copied,
                        report.refreshed,
                        report.skipped,
                        report.failed,
                        nuphus::utils::plugin_root().display()
                    );
                }
            }

            // Load workflows at startup
            let wf_event_rx = {
                let state = app.state::<crate::state::AppState>();
                tauri::async_runtime::block_on(async {
                    let engine = state.workflow_engine.write().await;
                    match engine.init().await {
                        Ok(()) => {
                            // 成功日志必须在 Ok 分支内：此前它无条件打印，init 失败
                            // 也照样输出 "initialized"，是排障时的主要误导源。
                            tracing::info!(
                                "WorkflowEngine initialized at startup (plugin root: {})",
                                nuphus::utils::plugin_root().display()
                            );
                        }
                        Err(e) => {
                            tracing::error!(
                                "WorkflowEngine init 失败: {} (plugin root: {} — 可用 NUPHUS_WORKSPACE / \
                                 NUPHUS_PLUGIN_DIR 覆盖)",
                                e,
                                nuphus::utils::plugin_root().display()
                            );
                        }
                    }
                    // Get event receiver (for forwarding to frontend)
                    engine.event_bus().subscribe()
                })
            };
            // Update splash status (事件推送；旧 eval+内联 setStatus 被 CSP 拦从未生效)
            crate::splash::emit_splash_progress(app.handle(), None, "正在启动引擎…");

            // ── 一次性迁移：回填 conversation 条目空 intent/summary（历史 bug 导致
            // 对话全文已存但 FTS/检索命中不到）。幂等，启动时执行一次。──
            match nuphus::store::memory::backfill_conversation_index_fields() {
                Ok(n) if n > 0 => {
                    tracing::info!("conversation 索引字段回填完成: {} 条", n)
                }
                Ok(_) => {}
                Err(e) => tracing::warn!("conversation 索引字段回填失败（降级跳过）: {}", e),
            }

            // ── Eager-load LLM config from disk ──
            // This ensures runtime has the API key in memory and
            // providers.toml is synced for send_message_cmd to find.
            {
                let state = app.state::<crate::state::AppState>();
                commands::config::load_llm_config_from_disk(&state);
            }

            // ── 启动后台校准：OpenRouter 权威库 → 激活模型上下文窗口 ──
            // stale-while-revalidate：读缓存判断 TTL → 过期/缺失则后台拉取更新
            // 缓存 → lookup 当前激活 provider+model → 权威窗口与运行时不同则校准
            // runtime.model_context_window 并 emit SessionInfo 让前端刷新。
            // 全程异步、静默失败（warn 日志），启动同步路径零网络等待。
            {
                let app_handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    commands::config::llm::startup_model_calibration(&app_handle).await;
                });
            }

            // Update splash status
            crate::splash::emit_splash_progress(app.handle(), None, "准备模型…");

            // ── Inject LLM client into WorkflowEngine (required for ChatAgent Talk steps) ──
            {
                let state = app.state::<crate::state::AppState>();
                let llm_config = state.runtime.lock()
                    .ok()
                    .and_then(|g| g.llm_config.clone())
                    .filter(|c| {
                        !c.model.is_empty()
                            && (!c.api_key.is_empty()
                                || commands::config::llm::oauth_segment(&c.provider)
                                || commands::config::llm::provider_allows_no_key(&c.provider))
                    });

                if let Some(cfg) = llm_config {
                    let registry = nuphus::config::ModelRegistry::from_single(
                        cfg.model.clone(),
                        cfg.provider.clone(),
                        cfg.api_key.clone(),
                        cfg.base_url.clone(),
                        cfg.reasoning_effort.clone(),
                    );
                    let factory = nuphus::llm::ClientFactory::new(registry);
                    let client = if commands::config::llm::oauth_segment(&cfg.provider) {
                        nuphus::llm::ClientFactory::live().create_client_for(&cfg.provider, &cfg.model)
                    } else {
                        factory.create_main_client()
                    };
                    match client {
                        Ok(client) => {
                            tauri::async_runtime::block_on(async {
                                let mut engine = state.workflow_engine.write().await;
                                engine.set_llm_client(client);
                                engine.set_tools(std::sync::Arc::new(state.tools.clone()));
                                // 完整 registry 工厂（实时源）：chat 步骤 with.model 按模型 ID
                                // 路由专属 provider，且每次按当前配置解析 —— 新建/修改
                                // provider 后无需重启即可路由到新模型。
                                engine.set_client_factory(nuphus::llm::ClientFactory::live());
                            });
                            tracing::info!("[STARTUP] LLM client + ToolRegistry injected into WorkflowEngine for ChatAgent");
                        }
                        Err(e) => {
                            tracing::warn!("[STARTUP] Failed to create WorkflowEngine LLM client: {}", e);
                        }
                    }
                } else {
                    tracing::warn!("[STARTUP] No LLM config, ChatAgent Talk steps will fail");
                }
            }

            // Wire schedule execution callback (cron → execute_workflow)
            {
                let state = app.state::<crate::state::AppState>();
                let app_handle = app.handle().clone();

                let exec_cb: nuphus::workflow::ScheduleExecCallback = std::sync::Arc::new(move |workflow_id: String, inputs: std::collections::HashMap<String, serde_json::Value>| {
                    let app_handle = app_handle.clone();
                    Box::pin(async move {
                        let state = app_handle.state::<crate::state::AppState>();
                        let tools = state.tools.clone();

                        // ── 资源门：定时触发的 workflow 同样是执行体 ──
                        // 与 Agent 轮次 / 录制会话 / 手动工具互斥（同一把资源锁，非新的状态源）。
                        // 拿不到即**明确跳过本次**（不排队、不等下一 tick 的隐式重试），记 warn。
                        // 注：cron 注册与每次触发都只拦"会停下来等人"的构造
                        // （human_blocker_with_calls），界面自动化步骤不受限制；
                        // 此处互斥的是「执行体并行」本身。
                        let (gate_lease, execution_owner) = match crate::resource_gate::acquire_execution_body_with_owner(
                            &state.automation_gate,
                            &format!("schedule_run:{workflow_id}"),
                        ) {
                            Ok(result) => result,
                            Err(e) => {
                                tracing::warn!(
                                    "[Scheduler] 本次定时执行跳过（资源被占用）workflow={} : {e}",
                                    workflow_id
                                );
                                return;
                            }
                        };

                        let tool_exec = move |tool: String, params: serde_json::Value| {
                            let tools = tools.clone();
                            async move {
                                // browser_ 工具需走异步入口（ToolRegistry::execute 会拒绝）
                                let result = if tool.starts_with("browser_") {
                                    tools.execute_browser_tool(&tool, &params).await
                                } else {
                                    tools.execute(&tool, &params).await
                                }
                                .map_err(|e| e.to_string())?;
                                result.into_exec_result()
                            }
                        };

                        let engine = state.workflow_engine.read().await;
                        let Some(workflow) = engine.store.get(&workflow_id).await else {
                            tracing::error!("[Scheduler] Workflow {} no longer exists", workflow_id);
                            return;
                        };
                        if let Err(error) = nuphus::workflow::inputs::resolve_declared_only(&workflow.inputs, &inputs) {
                            tracing::error!("[Scheduler] Input validation failed for {}: {}", workflow_id, error);
                            let now = chrono::Utc::now();
                            let run = nuphus::workflow::types::RunRecord {
                                run_id: uuid::Uuid::new_v4().to_string(),
                                started_at: now,
                                finished_at: Some(now),
                                status: nuphus::workflow::types::RunStatus::Error(error.to_string()),
                                steps: Vec::new(),
                                error: Some(error.to_string()),
                                variables_snapshot: std::collections::HashMap::new(),
                            };
                            let _ = engine.scheduler.record_schedule_run(
                                nuphus::workflow::scheduler::ScheduleRunRecord::from_workflow(
                                    &workflow,
                                    &run,
                                ),
                            ).await;
                            return;
                        }
                        // 定时执行无外部 tool_schemas，传 None 让 execute_workflow 的
                        // registry 兜底生效（engine.tools 已在 setup 中 set_tools 注入，
                        // 时序上先于任何 cron 触发）。chat 步骤的白名单过滤在
                        // step_chat_agent 内完成，与 UI/Agent 源共用同一安全边界。
                        let previous_run_id = workflow.run_history.first().map(|run| run.run_id.clone());
                        let started_at = chrono::Utc::now();
                        let schedule_run_id = uuid::Uuid::new_v4().to_string();
                        let running = nuphus::workflow::types::RunRecord {
                            run_id: schedule_run_id.clone(),
                            started_at,
                            finished_at: None,
                            status: nuphus::workflow::types::RunStatus::Running,
                            steps: Vec::new(),
                            error: None,
                            variables_snapshot: std::collections::HashMap::new(),
                        };
                        let _ = engine.scheduler.record_schedule_run(
                            nuphus::workflow::scheduler::ScheduleRunRecord::from_workflow(
                                &workflow,
                                &running,
                            ),
                        ).await;
                        let workflow_id_for_exec = workflow_id.clone();
                        let execution = nuphus::automation_gate::with_execution_owner(execution_owner, async move {
                            let _gate_lease = gate_lease;
                            engine
                                .execute_workflow(
                                    &workflow_id_for_exec,
                                    tool_exec,
                                    None,
                                    None,
                                    (!inputs.is_empty()).then_some(inputs),
                                    // 定时触发恒从头执行（force_fresh=true）：
                                    // 上一次 run 的断点（已跳过步骤 + 变量快照）属于上一次的
                                    // 运行环境（浏览器页面/登录态都已消失），无人值守时接管
                                    // 只会秒失败或整段空转（issue #127）。续跑语义只留给
                                    // 画布「运行」与 Agent workflow_run 的交互式重试。
                                    true,
                                    nuphus::workflow::WorkflowRunSource::Schedule,
                                )
                                .await
                        })
                        .await;
                        if let Err(e) = &execution {
                            tracing::error!("[Scheduler] Cron-triggered workflow {} failed: {}", workflow_id, e);
                        }
                        let engine_after = state.workflow_engine.read().await;
                        let new_run = engine_after.store.get(&workflow_id).await
                            .and_then(|wf| wf.run_history.first().cloned())
                            .filter(|run| Some(&run.run_id) != previous_run_id.as_ref());
                        let run = new_run.unwrap_or_else(|| {
                            let error = execution
                                .as_ref()
                                .err()
                                .map(ToString::to_string)
                                .unwrap_or_else(|| "定时运行未生成执行记录".to_string());
                            nuphus::workflow::types::RunRecord {
                                run_id: uuid::Uuid::new_v4().to_string(),
                                started_at,
                                finished_at: Some(chrono::Utc::now()),
                                status: nuphus::workflow::types::RunStatus::Error(error.clone()),
                                steps: Vec::new(),
                                error: Some(error),
                                variables_snapshot: std::collections::HashMap::new(),
                            }
                        });
                        let mut history = nuphus::workflow::scheduler::ScheduleRunRecord::from_workflow(
                            &workflow,
                            &run,
                        );
                        history.run_id = schedule_run_id;
                        let _ = engine_after.scheduler.record_schedule_run(history).await;
                    })
                });

                let engine = state.workflow_engine.blocking_write();
                engine.set_schedule_exec_callback(exec_cb);
                // 全局执行闸门：注入 Agent 执行态读取器（读 state.busy）——
                // Ui/Schedule/Plugin 在 Agent 跑任务时禁止再启动 workflow
                let busy_flag = state.busy.clone();
                engine.set_busy_provider(std::sync::Arc::new(move || {
                    busy_flag.load(std::sync::atomic::Ordering::SeqCst)
                }));
                drop(engine);

                // schedule_cron runs in the registry's blocking executor. A Weak engine handle
                // avoids a ToolRegistry ↔ WorkflowEngine ownership cycle while allowing changes
                // to take effect immediately.
                let weak_engine = std::sync::Arc::downgrade(&state.workflow_engine);
                state.tools.set_schedule_tool_callback(std::sync::Arc::new(move |params| {
                    let Some(engine) = weak_engine.upgrade() else {
                        return Ok(nuphus::ToolResult::failure(
                            "调度引擎已关闭".to_string(),
                        ));
                    };
                    let params = params.clone();
                    tauri::async_runtime::block_on(async move {
                        engine.read().await.handle_schedule_tool(&params).await
                    })
                }));

                // 恢复持久化的调度任务（在 tokio runtime 上异步执行）
                let wf_engine = state.workflow_engine.clone();
                tauri::async_runtime::spawn(async move {
                    let engine = wf_engine.read().await;
                    engine.restore_schedules().await;
                });
            }
            tracing::info!("Schedule execution callback wired");

            // ── 外部 Agent 交接门铃（HTTP server，仅 127.0.0.1）──
            // 事件驱动：POST 到达即入 HandoffStore，轮次边界由 react_loop 被动 drain，无轮询。
            // 启动失败内部优雅降级（warn 日志），不阻塞应用启动。
            crate::handoff_server::spawn(app.handle().clone());

            // ── Session Shelf 预热：旧镜像迁移 → SQLite 快照装回内存展示台，rail 列表立即可用 ──
            {
                let state = app.state::<crate::state::AppState>();
                // 旧磁盘镜像（sessions/{id}.json）幂等导入 SQLite（保留文件不删），
                // 必须在 warm_from_disk 之前执行，保证列表/恢复立即可用
                crate::commands::process::shelf::migrate_legacy_mirrors();
                // 历史会话归属回填（一次性、幂等）：旧库归属行只有 project_tag、缺
                // project_path，用 tag 与「已知候选目录」（书签 / 当前项目目录 / 已登记过的
                // 归属路径）精确匹配补齐，避免 rail 把有项目目录的老对话堆进「未分组」；
                // 匹配不上保持无归属（不猜测）。放在预热/首轮列表读取之前：列表分组读的
                // 就是这批归属数据，先回填才能一次显示正确分组。失败只 warn 不阻断启动。
                match nuphus::store::session::backfill_session_project_paths() {
                    Ok(n) if n > 0 => tracing::info!("[Shelf] 历史会话项目归属回填 {n} 条"),
                    Ok(_) => {}
                    Err(e) => {
                        tracing::warn!("[Shelf] 历史会话项目归属回填失败（降级跳过）: {e}")
                    }
                }
                let shelf_locked = state.shelf.lock();
                if let Ok(mut shelf) = shelf_locked {
                    crate::commands::process::shelf::warm_from_disk(&mut shelf);
                    let n = shelf.len();
                    tracing::info!("[Shelf] 预热完成，装载 {n} 个镜像会话");
                }
                // 启动恢复 current_mode：有镜像则跟随镜像 mode（leader/workflow/custom
                // 三态均支持），无镜像默认 leader。UI 仍停在欢迎页（不自动进入会话），
                // 用户点「继续对话」/会话台/手动 chip 后按选择覆盖。
                if let Some((mode, _)) = crate::commands::process::shelf::load_latest_mirror() {
                    if let Ok(mut cm) = state.current_mode.write() {
                        *cm = mode.clone();
                    }
                    tracing::info!("[MODE] 启动恢复 current_mode from 镜像: {}", mode);
                }
            }

            // ── 外部 Agent handoff 旧根迁移（exe 旁 / cwd / data_dir 嵌套坑的
            //    历史布局 → plugin_root() 派生的新根，agent 目录级合并）──
            // 必须在状态清零之前：清零读的是新根，先迁移才能让迁来的真实
            // status.json 参与本轮生命周期判定（否则首启即永久空白）。
            crate::commands::config::handoff::migrate_legacy_handoff_roots();

            // ── 外部 Agent 状态清零：上一轮生命周期的 status.json 一律作废，
            //    状态栏仅显示本轮真实启动且经门铃上报验证过的 agent ──
            crate::commands::config::handoff::reset_all_statuses_at_startup();

            // ── 自定义服务端：当前官方中继暂时下线，仅按用户显式配置启动 ──
            // ensure_default_config 会清退旧版官方地址并保留自建 relay-server 配置；
            // 未配置服务端的用户只使用本地 mobile_server / 无线局域网直连。
            crate::relay_client::ensure_default_config();
            crate::relay_client::spawn_relay_loops(app.handle().clone());

            // ── 移动端局域网 server：默认关闭，仅当持久化配置 enabled=true 时自动恢复 ──
            // （上次退出前处于开启状态 → 重启后继续提供服务；token/端口随配置恢复）
            {
                let app_handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    let cfg = crate::mobile_server::load_config();
                    if cfg.enabled {
                        let state = app_handle.state::<crate::state::AppState>();
                        match crate::mobile_server::start_server(&app_handle, &state, cfg.port).await {
                            Ok(status) => tracing::info!("[Mobile] 配置 enabled=true，已自动恢复启动（端口 {}）", status.port),
                            Err(e) => tracing::warn!("[Mobile] 自动恢复启动失败（优雅降级，不影响应用）: {e}"),
                        }
                    }
                });
            }

            // ── 后台预热：embed 模型（Candle）→ STT 识别器 ──
            // 合并为一条独立 OS 线程顺序执行（先 embed 后 STT），避免启动时 CPU/IO 争抢。
            // 不用 tauri::async_runtime::spawn：Embedder::get() 与 recognizer 加载都是
            // 重阻塞调用，跑在 tokio worker 上会阻塞异步调度；且 embed.rs 注释指出模型
            // 未下载场景下 debug 构建会在 reqwest 内部 wait::enter() panic。
            {
                // 预热目标必须是 state.speech.cache 同一实例：先 clone Arc 再 move 进线程
                let stt_cache = std::sync::Arc::clone(
                    &app.state::<crate::state::AppState>().speech.cache,
                );
                let spawn_result = std::thread::Builder::new()
                    .name("preload".to_string())
                    .spawn(move || {
                        // 注意：嵌入模型（bge-small-zh）与视觉模型（OCR/YOLO）不在后台
                        // 线程预热——改由前端 preload_model / preload_ocr 命令阻塞触发，
                        // 以便 splash 展示真实下载进度（后台预热会吞掉进度回调）。

                        // STT 预热仅覆盖本地引擎场景：云端路由（capabilities.stt 可解析）
                        // 不需要本地 recognizer；模型文件未下载时静默跳过，绝不触发下载。
                        // 失败仅 warn 回退懒加载，不影响启动。
                        if crate::speech::cloud::resolve_cloud_config().is_some() {
                            tracing::info!("[Preload] STT preload skipped (cloud route, local recognizer not needed)");
                        } else if let Err(e) = crate::speech::engine::resolve_stt_paths() {
                            tracing::info!("[Preload] STT preload skipped (model not downloaded): {}", e);
                        } else {
                            match stt_cache.get_or_load(crate::speech::commands::USE_ITN) {
                                Ok(_) => tracing::info!("[Preload] STT recognizer loaded"),
                                Err(e) => tracing::warn!("[Preload] STT recognizer preload failed (will lazy-init): {}", e),
                            }
                        }
                    });
                if let Err(e) = spawn_result {
                    // 线程创建失败仅降级为懒加载，不得影响启动
                    tracing::warn!("[Preload] Failed to spawn preload thread (will lazy-init): {}", e);
                }
            }

            // Forward Workflow events to frontend in background
            let app_handle_clone = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let mut rx = wf_event_rx;
                tracing::info!("Workflow event forwarding task started");
                // Send test event to verify channel
                let test_ok = rx.try_recv().is_err(); // channel is empty -> expect TryRecvError::Empty
                tracing::info!("Workflow event channel ready (rx empty: {})", test_ok);
                loop {
                    match rx.recv().await {
                        Ok(event) => {
                            tracing::info!("Forwarding workflow event: {:?}", event);
                            // Try AppHandle::emit
                            let result = app_handle_clone.emit("workflow-event", &event);
                            if let Err(e) = result {
                                // Fallback: try sending via window
                                tracing::warn!("AppHandle emit failed: {}, trying window emit", e);
                                if let Some(window) = app_handle_clone.get_webview_window("main") {
                                    let _ = window.emit("workflow-event", &event);
                                }
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                            tracing::warn!("Workflow event channel lagged by {} messages", n);
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            tracing::error!("Workflow event channel closed");
                            break;
                        }
                    }
                }
                tracing::error!("Workflow event forwarding task ended (channel closed)");
            });
            // Create tray icon
            let icon = app.default_window_icon()
                .cloned()
                .unwrap_or_else(|| {
                    // Fallback: create a 1x1 transparent RGBA icon
                    tauri::image::Image::new_owned(vec![0, 0, 0, 0], 1, 1)
                });
            // Create right-click menu
            let menu = tauri::menu::MenuBuilder::new(app)
                .text("show", "显示")
                .separator()
                .text("quit", "退出")
                .build()?;

            tauri::tray::TrayIconBuilder::new()
                .icon(icon)
                .tooltip("Nuphus - 协同共生桌面助手")
                .menu(&menu)
                .on_menu_event(|app, event| {
                    match event.id().as_ref() {
                        "show" => {
                            if let Some(window) = app.get_webview_window("main") {
                                let _ = window.unminimize();
                                let _ = window.show();
                                let _ = window.set_focus();
                            }
                        }
                        "quit" => {
                            // 退出前保存当前 session（元数据行 + Shelf 磁盘镜像）。
                            // 持久化在后台线程执行，窗口先隐藏给用户即时反馈。
                            if let Some(window) = app.get_webview_window("main") {
                                let _ = window.hide();
                            }
                            spawn_exit_flush_and_exit(app.clone());
                        }
                        _ => {}
                    }
                })
                .on_tray_icon_event(|tray, event| {
                    use tauri::tray::{TrayIconEvent, MouseButton, MouseButtonState};
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        if let Some(window) = tray.app_handle().get_webview_window("main") {
                            let _ = window.unminimize();
                            let _ = window.show();
                            let _ = window.set_focus();
                        }
                    }
                })
                .build(app)?;

            // ── 启动看门狗：前端初始化卡死时的兜底出口 ──
            // 必须在 setup 末尾：前面各阶段的 splash:progress 都已推完，起算点
            // 从这里算。前端一直没动静（页面没起来/死在半途）满 N 秒 → 重载并
            // 强行显示主窗 + 关 splash，用户永远不会被锁在 splash 上。
            crate::startup_guard::spawn(app.handle().clone());

            // ── 后台任务看门狗（最后的保障）──
            // 每个周期强杀存活超过 MAX_TASK_LIFETIME_SECS 的后台任务（含保留项）：
            // 保障是时间驱动的，不依赖用户打开面板。
nuphus::tools::background_tasks::start_watchdog();

            // ── 主线程停摆探针 ──
            // 15s tick：向主线程投一条空任务，>3s 未执行即记 ERROR 日志
            // （2026-10-16 主线程阻塞排查的留证工具）。只打日志、不做任何干预。
            crate::stall_probe::spawn(app.handle().clone());

            // ── 账本变更 → 双推事件（事件驱动的显示链路，2026-10-11）──
            // lib crate 的账本不能依赖 bin crate 的发射器（反向依赖会成环），
            // 故在此注入闭包：账本结构一变就广播 BackgroundTasksChanged，
            // 桌面面板与手机端各自重拉清单。重复注入以首次为准（幂等）。
{
                let app_handle = app.handle().clone();
                nuphus::tools::background_tasks::set_ledger_change_notifier(Box::new(
                    move || {
                        // State 借用 app_handle，故在闭包体内现取现用（不能提到闭包外
                        // 再 move handle —— 借用与移动互斥）。每次通知都重新构造
                        // CompoundEmitter：mobile_ws_tx 可能在这之后才启动，
                        // 构造期读取才能拿到手机端通道。
                        let state = app_handle.state::<state::AppState>();
                        crate::emitter::CompoundEmitter::new(app_handle.clone(), &state)
                            .emit(nuphus::agent::events::NuphusEvent::BackgroundTasksChanged);
                    },
                ));
            }

            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application");

    app.run(|app_handle, event| {
        // ── 退出清算：任何退出路径（窗口关闭 / 托盘退出 / 系统会话结束）都要清账 ──
        // 账本是进程级单例，随进程消失；不清算的话子进程会变成无人可管、无处可见的
        // 孤儿（重启后既不在面板里，也没有任何东西知道它还在跑）。会话切换
        // （runtime 重建）不触发这里——清理只锚定「应用是否退出」。
        if matches!(event, tauri::RunEvent::Exit) {
            let killed = nuphus::tools::background_tasks::global().kill_all();
            if !killed.is_empty() {
                tracing::info!(
                    "[BG] 退出清算：终止 {} 个后台任务（含保留项）：{:?}",
                    killed.len(),
                    killed.iter().map(|t| &t.id).collect::<Vec<_>>()
                );
            }
        }
        if let tauri::RunEvent::WindowEvent {
            label,
            event: win_event,
            ..
        } = event
        {
            if label == "main" {
                if let tauri::WindowEvent::CloseRequested { api, .. } = win_event {
                    // 关闭前保存当前 session（元数据行 + Shelf 磁盘镜像）。
                    // 拦截默认关闭，先隐藏窗口，持久化完成后由后台线程退出；
                    // 主线程不被大快照序列化/DB 等待阻塞。
                    api.prevent_close();
                    if let Some(window) = app_handle.get_webview_window("main") {
                        let _ = window.hide();
                    }
                    // 「最小化到托盘」（通用设置 close_action = "tray"）：只隐藏不退出，
                    // 进程留在托盘，托盘菜单「显示」/左键点击恢复窗口（见上方托盘段）。
                    // 默认 "quit" = 历史行为：持久化完成后由后台线程退出。
                    if nuphus::config::UserPreferences::load().close_action()
                        != nuphus::config::CLOSE_ACTION_TRAY
                    {
                        spawn_exit_flush_and_exit(app_handle.clone());
                    }
                }
            }
        }
    });
}

#[cfg(test)]
mod hotkey_tests {
    use super::{normalize_hotkey, resolve_tool_hotkey};
    use std::collections::BTreeMap;

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// 默认键（无覆盖）：三个工具热键各自命中，且互不串位（顺序即 Ctrl+1/2/3）。
    #[test]
    fn maps_default_digits_to_distinct_tools() {
        let none = map(&[]);
        assert_eq!(
            resolve_tool_hotkey("control+Digit1", &none).as_deref(),
            Some("screenshot")
        );
        assert_eq!(
            resolve_tool_hotkey("control+Digit2", &none).as_deref(),
            Some("picker")
        );
        assert_eq!(
            resolve_tool_hotkey("control+Digit3", &none).as_deref(),
            Some("color_picker")
        );
    }

    /// 改键后：新键命中、旧键不再命中（v1.5.1 覆盖语义——用户实测场景 Ctrl+1→Ctrl+4）。
    #[test]
    fn override_reroutes_hotkey() {
        let custom = map(&[("global.tool.screenshot", "Ctrl+4")]);
        assert_eq!(
            resolve_tool_hotkey("control+Digit4", &custom).as_deref(),
            Some("screenshot")
        );
        assert_eq!(
            resolve_tool_hotkey("Ctrl+4", &custom).as_deref(),
            Some("screenshot")
        );
        assert_eq!(resolve_tool_hotkey("control+Digit1", &custom), None);
    }

    /// 大小写与写法兼容：库归一化串 / 用户存储写法语义相同。
    #[test]
    fn accepts_case_and_naming_variants() {
        let none = map(&[]);
        assert_eq!(
            resolve_tool_hotkey("Control+Digit2", &none).as_deref(),
            Some("picker")
        );
        assert_eq!(
            resolve_tool_hotkey("control+2", &none).as_deref(),
            Some("picker")
        );
        assert_eq!(
            resolve_tool_hotkey("CTRL+DIGIT3", &none).as_deref(),
            Some("color_picker")
        );
        assert_eq!(
            normalize_hotkey("CmdOrCtrl+DIGIT1"),
            normalize_hotkey("Ctrl+1")
        );
        assert_eq!(normalize_hotkey("Ctrl+1"), "ctrl+1");
    }

    /// 非工具键/非法组合：交回工作流控制热键处理（Ctrl+Q / Ctrl+Shift+Q 等）。
    #[test]
    fn rejects_other_combinations() {
        let none = map(&[]);
        assert_eq!(resolve_tool_hotkey("control+q", &none), None);
        assert_eq!(resolve_tool_hotkey("control+shift+q", &none), None);
        assert_eq!(resolve_tool_hotkey("control+Digit0", &none), None);
        assert_eq!(resolve_tool_hotkey("", &none), None);
    }
}
