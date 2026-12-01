//! nuphus-cli —— 外部 Agent 控制 Nuphus 的命令行工具
//!
//! 用法：
//!   nuphus-cli instruct --message "指令文本" [--mode chat|agent] [--host 0.0.0.0] [--port 18771] [--token TOKEN]
//!   nuphus-cli handoff --id "agent::task-001" --status done|blocked|progress --summary "摘要" [--report-path "路径"]
//!   nuphus-cli config [--host 0.0.0.0] [--port 18771]
//!   nuphus-cli guide

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Parser)]
#[command(
    name = "nuphus-cli",
    version,
    about = "外部 Agent 控制 Nuphus 的命令行工具",
    long_about = "nuphus-cli —— 外部 Agent 通过 HTTP 控制 Nuphus 会话的命令行工具。

使用前准备：
  1. 在 Nuphus 设置页 → 外部控制 模块获取连接地址和令牌
  2. 确保 Nuphus 已启动且 handoff_server 正在运行

快速开始：
  nuphus-cli instruct -m \"帮我重构这个模块\" --token YOUR_TOKEN
  nuphus-cli handoff -i \"opencode::task-001\" -s done -m \"完成\" --token YOUR_TOKEN
  nuphus-cli config
  nuphus-cli guide"
)]
struct Cli {
    /// Nuphus 服务地址（IP 或域名）
    #[arg(long, default_value = "0.0.0.0")]
    host: String,

    /// Nuphus 服务端口
    #[arg(long, default_value_t = 18771)]
    port: u16,

    /// 门令牌（从 Nuphus 设置页获取）
    #[arg(long)]
    token: Option<String>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// 向 Nuphus 会话注入指令
    Instruct {
        /// 指令文本
        #[arg(short, long)]
        message: String,

        /// 会话模式（chat / agent / workflow）
        #[arg(long, default_value = "chat")]
        mode: String,
    },
    /// 门铃上报（完工/受阻/进度）
    Handoff {
        /// 事件 ID（如 opencode::task-001）
        #[arg(short, long)]
        id: String,

        /// 状态（done / blocked / progress）
        #[arg(short, long)]
        status: String,

        /// 摘要
        #[arg(short, long)]
        summary: String,

        /// 报告文件路径（可选）
        #[arg(long)]
        report_path: Option<String>,
    },
    /// 获取连接配置
    Config,
    /// 显示 CLI 使用指引
    Guide,
}

#[derive(Deserialize)]
struct HandoffResponse {
    ok: bool,
}

#[derive(Deserialize)]
struct InstructResponse {
    ok: bool,
    success: bool,
}

#[derive(Deserialize)]
struct ConfigResponse {
    bind_addr: String,
    port: u16,
    token_hint: String,
    instruct_enabled: bool,
}

#[derive(Serialize)]
struct ConfigPost {
    bind_addr: String,
}

async fn instruct(
    host: &str,
    port: u16,
    token: &str,
    message: &str,
    mode: &str,
) -> Result<()> {
    let url = format!("http://{host}:{port}/handoff/instruct");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()?;
    let resp = client
        .post(&url)
        .header("X-Handoff-Token", token)
        .json(&serde_json::json!({ "message": message, "mode": mode }))
        .send()
        .await?;
    let status = resp.status();
    let body: InstructResponse = resp.json().await?;
    if status.is_success() && body.ok {
        println!("✅ 指令已注入 Nuphus 会话（mode={mode}）");
        Ok(())
    } else if status == StatusCode::FORBIDDEN {
        Err(anyhow::anyhow!(
            "❌ 令牌错误或缺失：请从 Nuphus 设置页 → 外部控制 模块获取正确 token 后重试"
        ))
    } else {
        Err(anyhow::anyhow!(
            "instruct 失败: HTTP {} — {}",
            status,
            body.ok
        ))
    }
}

async fn handoff(
    host: &str,
    port: u16,
    token: &str,
    id: &str,
    status: &str,
    summary: &str,
    report_path: Option<&str>,
) -> Result<()> {
    let url = format!("http://{host}:{port}/handoff");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()?;
    let mut payload = serde_json::json!({
        "id": id,
        "status": status,
        "summary": summary,
    });
    if let Some(rp) = report_path {
        payload["report_path"] = serde_json::Value::String(rp.to_string());
    }
    let resp = client
        .post(&url)
        .header("X-Handoff-Token", token)
        .json(&payload)
        .send()
        .await?;
    let status_code = resp.status();
    let body: HandoffResponse = resp.json().await?;
    if status_code.is_success() && body.ok {
        println!("✅ 门铃上报成功（id={id}, status={status}）");
        Ok(())
    } else if status_code == StatusCode::FORBIDDEN {
        Err(anyhow::anyhow!(
            "❌ 令牌错误或缺失：请从 Nuphus 设置页 → 外部控制 模块获取正确 token 后重试"
        ))
    } else {
        Err(anyhow::anyhow!(
            "handoff 失败: HTTP {} — ok={}",
            status_code, body.ok
        ))
    }
}

async fn config(host: &str, port: u16) -> Result<()> {
    let url = format!("http://{host}:{port}/handoff/config");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;
    let resp = client.get(&url).send().await?;
    let body: ConfigResponse = resp.json().await?;
    println!("Nuphus 连接配置：");
    println!("  地址：{}:{}", body.bind_addr, body.port);
    println!("  令牌提示：{}", body.token_hint);
    println!("  外部指令注入：{}", if body.instruct_enabled { "启用" } else { "禁用" });
    Ok(())
}

fn guide() {
    println!("nuphus-cli —— 外部 Agent 控制 Nuphus 的命令行工具\n");
    println!("用法：");
    println!("  nuphus-cli instruct -m \"指令文本\" --mode chat");
    println!("  nuphus-cli handoff -i \"opencode::task-001\" -s done -m \"完成重构\"");
    println!("  nuphus-cli config");
    println!("  nuphus-cli guide\n");
    println!("选项：");
    println!("  --host   Nuphus 服务地址（默认 0.0.0.0）");
    println!("  --port   Nuphus 服务端口（默认 18771）");
    println!("  --token  门令牌（从 Nuphus 设置页 → 外部控制 模块获取）\n");
    println!("获取令牌：");
    println!("  1. 打开 Nuphus 设置页 → 外部控制 模块");
    println!("  2. 复制显示的令牌");
    println!("  3. 通过 --token 参数传入");
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Instruct { message, mode } => {
            let token = cli
                .token
                .as_deref()
                .context("instruct 需要 --token 参数（从 Nuphus 设置页获取）")?;
            instruct(
                &cli.host,
                cli.port,
                token,
                &message,
                &mode,
            )
            .await
        }
        Commands::Handoff {
            id,
            status,
            summary,
            report_path,
        } => {
            let token = cli
                .token
                .as_deref()
                .context("handoff 需要 --token 参数（从 Nuphus 设置页获取）")?;
            handoff(
                &cli.host,
                cli.port,
                token,
                &id,
                &status,
                &summary,
                report_path.as_deref(),
            )
            .await
        }
        Commands::Config => config(&cli.host, cli.port).await,
        Commands::Guide => guide(),
    }
}
