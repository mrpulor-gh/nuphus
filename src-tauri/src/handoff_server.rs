//! 外部 Agent 交接门铃 HTTP server（axum，默认绑 0.0.0.0，可配置）
//!
//! 服务模式对齐 desktop-api（api/http.rs + main.rs: TcpListener::bind + axum::serve）。
//! 状态不落在这里：事件与令牌都在 nuphus lib 的 HandoffStore 全局单例中，
//! 本模块只是「HTTP → store」的薄适配层，runtime 注入侧经同一 store 被动 drain。
//!
//! 生命周期：Tauri setup 阶段 spawn；bind 失败优雅降级（warn 日志，门铃不可用，
//! 不影响应用启动）。serve 返回（极端情况）同样只记 warn。
//!
//! 路由清单：
//! - POST /handoff           —— 外部 Agent 完工/受阻上报（门铃回呼）
//! - POST /handoff/dispatch  —— Leader 派发前置（建 brief + 契约）
//! - POST /handoff/instruct —— 外部 Agent 向 Nuphus 会话注入指令（新增）
//! - GET  /handoff/config   —— 返回当前连接配置（IP/端口/令牌提示）
//! - GET  /handoff/cli-guide —— 返回 CLI 下载与使用指引
//! - GET  /handoff/health   —— 连通性自检

use std::path::Path;
use std::sync::OnceLock;

use crate::commands::config::handoff;
use axum::{
    http::{HeaderMap, StatusCode},
    response::Json,
    routing::{get, post},
    Router,
};
use serde::{Deserialize, Serialize};
use tauri::AppHandle;
use tauri::Manager;

/// done/blocked 自动唤醒用 AppHandle（模式对齐 render/commands.rs 的 APP 静态）
static APP: OnceLock<AppHandle> = OnceLock::new();

/// 可配置绑定地址（默认 0.0.0.0，允许外部 Agent 局域网访问）
static BIND_ADDR: OnceLock<String> = OnceLock::new();

/// POST /handoff 请求体
#[derive(Deserialize)]
struct HandoffPayload {
    id: String,
    status: String,
    summary: String,
    report_path: Option<String>,
}

/// POST /handoff/dispatch 请求体 —— Leader 派发前置：一次完成「建 brief + 置 status.json + 取契约」。
/// `brief` 允许为空（Leader 可后补）；`project` / `description` 可选，默认空。
#[derive(Deserialize)]
struct DispatchPayload {
    agent: String,
    task_id: String,
    brief: String,
    /// 产物子目录名（可选）：非空且合法时确保 {agent}/projects/{project}/ 存在，
    /// 对齐 read.md 约定「产物写 projects/{project}/」。
    #[serde(default)]
    project: Option<String>,
    /// agent 初始化描述（可选）：agent 目录未初始化时写入 read.md；缺省用默认描述。
    #[serde(default)]
    description: Option<String>,
    /// 目标工作区（可选，绝对路径）：外部 Agent 本轮被授权改动的仓库/目录。
    /// 给了且是 git 仓库时记录派发基线 HEAD，完工（done/blocked）时比对是否有未派发提交。
    #[serde(default)]
    workspace: Option<String>,
}

/// POST /handoff/instruct 请求体 —— 外部 Agent 向 Nuphus 会话注入指令
#[derive(Deserialize)]
struct InstructPayload {
    /// 指令文本（必填）
    message: String,
    /// 可选：会话模式（chat / agent / workflow）
    #[serde(default)]
    mode: Option<String>,
}

/// GET /handoff/config 响应体
#[derive(Serialize)]
struct ConfigResponse {
    bind_addr: String,
    port: u16,
    /// 令牌提示（不暴露完整令牌，仅显示前 8 位 + 长度）
    token_hint: String,
    /// 是否允许外部指令注入
    instruct_enabled: bool,
}

/// GET /handoff/cli-guide 响应体
#[derive(Serialize)]
struct CliGuideResponse {
    /// CLI 下载地址
    download_url: String,
    /// CLI 使用示例
    examples: Vec<String>,
    /// 连接配置说明
    connection_guide: String,
}

/// 完工/进度上报入口。令牌错误 → 403，响应体不含任何提示正确令牌的信息。
async fn post_handoff(headers: HeaderMap, Json(payload): Json<HandoffPayload>) -> StatusCode {
    let token_ok = headers
        .get("X-Handoff-Token")
        .and_then(|v| v.to_str().ok())
        .map(nuphus::handoff::verify_token)
        .unwrap_or(false);
    if !token_ok {
        return StatusCode::FORBIDDEN;
    }
    let report_path = payload.report_path.clone();
    match nuphus::handoff::push_event(
        &payload.id,
        &payload.status,
        &payload.summary,
        payload.report_path,
    ) {
        Ok(()) => {
            let audit = crate::commands::update_agent_status_from_doorbell(
                &payload.id,
                &payload.status,
                &payload.summary,
                report_path.as_deref(),
            );
            if let Some(app) = APP.get() {
                crate::commands::config::handoff::revive_hidden_ext_agent_on_event(
                    &app.state::<crate::state::AppState>().signals,
                    &payload.id,
                );
            }
            if payload.status == "done" || payload.status == "blocked" {
                if let Some(app) = APP.get() {
                    let verb = if payload.status == "done" {
                        "已完成"
                    } else {
                        "受阻"
                    };
                    crate::commands::try_spawn_leader_round(
                        app.clone(),
                        format!("外部 Agent 门铃：{verb} — {}", payload.summary),
                        Some(payload.id.clone()),
                    );
                }
            }
            StatusCode::OK
        }
        Err(e) => {
            tracing::warn!("[Handoff] 拒绝非法事件: {e}");
            StatusCode::BAD_REQUEST
        }
    }
}

/// 派发端点（Leader 派发外部 Agent 的标准前置）。令牌错误 → 403；
/// agent/task_id/project 非法或落盘失败 → 400；成功 → 200 {"ok":true,"contract":"..."}。
async fn dispatch(
    headers: HeaderMap,
    Json(payload): Json<DispatchPayload>,
) -> (StatusCode, Json<serde_json::Value>) {
    let token_ok = headers
        .get("X-Handoff-Token")
        .and_then(|v| v.to_str().ok())
        .map(nuphus::handoff::verify_token)
        .unwrap_or(false);
    if !token_ok {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({ "ok": false })),
        );
    }
    match dispatch_at_root(&handoff::handoff_root(), &payload) {
        Ok(contract) => (
            StatusCode::OK,
            Json(serde_json::json!({ "ok": true, "contract": contract })),
        ),
        Err(e) => {
            tracing::warn!("[Handoff] 派发拒绝: {e}");
            (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "ok": false, "error": e })),
            )
        }
    }
}

/// 派发核心（root 注入：HTTP handler 传 handoff_root()，测试传 tmp 根）。
fn dispatch_at_root(root: &Path, payload: &DispatchPayload) -> Result<String, String> {
    handoff::validate_agent(&payload.agent)?;
    handoff::validate_task_id(&payload.task_id)?;
    let project = payload.project.as_deref().filter(|p| !p.is_empty());
    if let Some(project) = project {
        if !project
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Err("project 只能包含字母、数字、下划线、连字符".to_string());
        }
    }
    let description = payload
        .description
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("外部 Agent，按 Leader 派发的 brief 完成任务并通过门铃上报");
    handoff::init_agent_at(root, &payload.agent, description)?;
    if let Some(project) = project {
        let project_dir = root.join(&payload.agent).join("projects").join(project);
        std::fs::create_dir_all(&project_dir).map_err(|e| format!("创建产物子目录失败: {e}"))?;
    }
    handoff::ensure_handoff_at(
        root,
        &payload.agent,
        &payload.task_id,
        &payload.brief,
        payload.workspace.as_deref(),
    )
}

/// POST /handoff/instruct —— 外部 Agent 向 Nuphus 会话注入指令
///
/// 令牌校验同 /handoff；message 为空 → 400。
/// 调用共享入口 submit_user_message（source="external_agent"），
/// 与桌面端 / 手机端完全同一业务链路。
async fn instruct(
    headers: HeaderMap,
    Json(payload): Json<InstructPayload>,
) -> (StatusCode, Json<serde_json::Value>) {
    let token_ok = headers
        .get("X-Handoff-Token")
        .and_then(|v| v.to_str().ok())
        .map(nuphus::handoff::verify_token)
        .unwrap_or(false);
    if !token_ok {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({ "ok": false, "error": "token invalid" })),
        );
    }
    if payload.message.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "ok": false, "error": "message is empty" })),
        );
    }

    let app = match APP.get() {
        Some(a) => a.clone(),
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({ "ok": false, "error": "app not ready" })),
            );
        }
    };

    let state = app.state::<crate::state::AppState>();

    match crate::commands::process::submit_user_message(
        app,
        state,
        payload.message,
        None,
        None,
        None,
        payload.mode,
        None,
        None,
        Some("external_agent".to_string()),
        false,
    )
    .await
    {
        Ok(resp) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "ok": true,
                "success": resp.success,
                "appended": resp.appended,
            })),
        ),
        Err(e) => {
            tracing::warn!("[Handoff] instruct 注入失败: {e}");
            (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "ok": false, "error": e })),
            )
        }
    }
}

/// GET /handoff/config —— 返回当前连接配置（IP/端口/令牌提示）
async fn get_config() -> Json<ConfigResponse> {
    let bind_addr = BIND_ADDR.get().map(|s| s.as_str()).unwrap_or("0.0.0.0");
    let port = nuphus::handoff::doorbell_info().port;
    let token = nuphus::handoff::doorbell_info();
    let token_hint = if token.token.is_empty() {
        "未初始化".to_string()
    } else {
        let prefix_len = token.token.len().min(8);
        format!("{}…（共 {} 字符）", &token.token[..prefix_len], token.token.len())
    };
    Json(ConfigResponse {
        bind_addr: bind_addr.to_string(),
        port,
        token_hint,
        instruct_enabled: true,
    })
}

/// GET /handoff/cli-guide —— 返回 CLI 下载与使用指引
async fn cli_guide() -> Json<CliGuideResponse> {
    let download_url = "https://github.com/mrpulor-gh/nuphus/releases/latest";
    let examples = vec![
        "nuphus-cli instruct --message \"帮我重构这个模块\"".to_string(),
        "nuphus-cli instruct --message \"检查集群水位\" --mode agent".to_string(),
        "nuphus-cli handoff --id opencode::task-001 --status done --summary \"完成\"".to_string(),
    ];
    let bind = BIND_ADDR.get().map(|s| s.as_str()).unwrap_or("0.0.0.0");
    let port = nuphus::handoff::doorbell_info().port;
    let connection_guide = format!(
        "连接配置：\n  地址：{}:{}\n  令牌：从 Nuphus 设置页 → 外部控制 模块获取\n  注入指令：POST /handoff/instruct\n  完工上报：POST /handoff\n  派发前置：POST /handoff/dispatch",
        bind, port
    );
    Json(CliGuideResponse {
        download_url: download_url.to_string(),
        examples,
        connection_guide,
    })
}

/// 连通性自检，无需令牌
async fn health() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "status": "ok",
        "service": "handoff-doorbell"
    }))
}

/// 构建路由（提取为独立函数：spawn 与集成测试共用同一路由定义）
fn create_router() -> Router {
    Router::new()
        .route("/handoff", post(post_handoff))
        .route("/handoff/dispatch", post(dispatch))
        .route("/handoff/instruct", post(instruct))
        .route("/handoff/config", get(get_config))
        .route("/handoff/cli-guide", get(cli_guide))
        .route("/handoff/health", get(health))
}

/// 在 tauri async runtime 上启动门铃 server。
/// 默认端口冲突 → 退化绑 0 由 OS 分配；再失败 → warn 后优雅降级。
pub fn spawn(app: AppHandle) {
    let _ = APP.set(app);
    tauri::async_runtime::spawn(async {
        let app = create_router();

        let listener = match bind_with_fallback().await {
            Some(l) => l,
            None => return,
        };
        let port = match listener.local_addr() {
            Ok(addr) => addr.port(),
            Err(e) => {
                tracing::warn!("[Handoff] 读取监听地址失败，门铃降级不可用: {e}");
                return;
            }
        };
        nuphus::handoff::set_bound_port(port);
        let bind = BIND_ADDR.get().map(|s| s.as_str()).unwrap_or("0.0.0.0");
        tracing::info!(
            "[Handoff] 门铃 server 监听 http://{}:{}/handoff（外部 Agent 可通过此地址注入指令）",
            bind, port
        );

        if let Err(e) = axum::serve(listener, app).await {
            tracing::warn!("[Handoff] 门铃 server 异常退出: {e}");
        }
    });
}

/// 设置绑定地址（供设置页 UI 调用）。默认 "0.0.0.0"（允许局域网访问）。
pub fn set_bind_addr(addr: &str) {
    let _ = BIND_ADDR.set(addr.to_string());
}

/// 获取当前绑定地址
pub fn get_bind_addr() -> &'static str {
    BIND_ADDR.get().map(|s| s.as_str()).unwrap_or("0.0.0.0")
}

/// 可配置绑定地址：默认 0.0.0.0 → 失败退化 127.0.0.1 → 再失败退化 OS 分配端口。
async fn bind_with_fallback() -> Option<tokio::net::TcpListener> {
    let default = nuphus::handoff::DEFAULT_DOORBELL_PORT;
    let bind = BIND_ADDR.get().map(|s| s.as_str()).unwrap_or("0.0.0.0");

    match tokio::net::TcpListener::bind((bind, default)).await {
        Ok(l) => Some(l),
        Err(e) => {
            tracing::warn!("[Handoff] 配置地址 {bind}:{default} 绑定失败（{e}），退化为 127.0.0.1");
            match tokio::net::TcpListener::bind(("127.0.0.1", default)).await {
                Ok(l) => Some(l),
                Err(e2) => {
                    tracing::warn!("[Handoff] 127.0.0.1:{default} 绑定失败（{e2}），退化为 OS 分配端口");
                    match tokio::net::TcpListener::bind((bind, 0)).await {
                        Ok(l) => Some(l),
                        Err(e3) => {
                            tracing::warn!("[Handoff] 门铃 server 启动失败，优雅降级（不影响应用）: {e3}");
                            None
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_doorbell_end_to_end() {
        tokio_test::block_on(async {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .unwrap();
            let port = listener.local_addr().unwrap().port();
            tokio::spawn(async move {
                let _ = axum::serve(listener, create_router()).await;
            });
            let base = format!("http://127.0.0.1:{port}");
            let token = nuphus::handoff::doorbell_info().token;
            let client = reqwest::Client::builder().no_proxy().build().unwrap();

            // health 无需令牌 → 200 ok
            let r = client
                .get(format!("{base}/handoff/health"))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 200);
            assert!(r.text().await.unwrap().contains("ok"));

            // config 无需令牌 → 200 返回配置
            let r = client
                .get(format!("{base}/handoff/config"))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 200);

            // cli-guide 无需令牌 → 200 返回指引
            let r = client
                .get(format!("{base}/handoff/cli-guide"))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 200);

            let payload = serde_json::json!({
                "id": "e2e-01", "status": "done",
                "summary": "完成重构", "report_path": ".nuphus/handoff/e2e-01-report.md"
            });
            let r = client
                .post(format!("{base}/handoff"))
                .header("X-Handoff-Token", &token)
                .json(&payload)
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 200);
        });
    }
}
