use super::super::transport_base::StreamEvent;
use super::config::ChatCompletionsConfig;
use super::schema_fix::sanitize_tool_name;
use crate::api::AssistantEvent;
use crate::Result;
use async_trait::async_trait;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// 流式请求的**有界反馈**阈值（并列提取，便于统一调整）。
///
/// 二者都只约束「无数据」的时长，不约束请求总时长——持续有 chunk 产出的慢速生成
/// （实测 2.97 tok/s 的上游）不会被误杀：
/// - `FIRST_CHUNK_TIMEOUT`：请求发出 → 收到响应头；超时即判定上游无响应；
/// - `CHUNK_TIMEOUT`：已开流 → 下一个 chunk（idle 超时）；超时即判定流卡死。
///
/// 任一超时都会向前端推送 `ConnectionStatus` 可见提示（仅在确实要重试时）并进入下一次尝试。
const FIRST_CHUNK_TIMEOUT: Duration = Duration::from_secs(60);
const CHUNK_TIMEOUT: Duration = Duration::from_secs(60);

/// 内容级静默告警阈值：连接活着（chunk 持续到达——心跳/保活字节也算），
/// 但**没有任何真实内容**（文本 / 推理 / 工具调用 / 图片）超过该时长时，
/// 向前端推送「上游模型 N 秒无内容输出」提示。到点只告警、不杀流。
/// 首次告警后每过一个阈值时长重复一次——持续等待时用户需要周期性确认
/// 「系统还在等」而不是「又死了」。
///
/// 为什么不能只靠 `CHUNK_TIMEOUT`：它按**字节**计时，而中转网关普遍每秒
/// 发 keep-alive 空行保活——每个字节都重置 idle 计时器。线上实测（2026-10-11）：
/// 上游 19 分钟不发一个内容块，60s idle 超时一次都没触发，用户侧只见
/// 「执行中」、无任何反馈。本阈值按**内容**计时，心跳 reset 不了它；
/// 真正的断流判定仍归 `CHUNK_TIMEOUT`（字节无流动 60s 才杀）。
const CONTENT_STALL_WARN: Duration = Duration::from_secs(60);

/// finish_reason 之后等待 usage 尾帧的容差。
///
/// 协议依据（OpenAI 兼容 / 阿里云百炼文档，2026-09-18 版）：
/// `stream_options.include_usage=true` 时「**最后一个**返回的数据块包含 Token 消耗信息」，
/// 且该 chunk 的 **choices 字段为空列表**。据此可确定两件事：
///   1. usage 块与携带 finish_reason 的内容块是**两个不同的块**（一个 choices 非空、
///      一个为空），不是同一帧；
///   2. usage 被协议定位为**最后一块**——内容在 finish_reason 时已生成完毕、token 数已确定，
///      服务端只需写出统计数字，因此正常为毫秒级到达。
///
/// 所以这个容差的性质是「**协议尾帧的到达窗口**」，不是「流是否卡死」的判断。
/// 后者由 `CHUNK_TIMEOUT`(60s) 承担——那需要覆盖慢上游的生成停顿，语义不同、
/// 数值不可复用。正常路径在收到 usage 后**立即** break，永不触及此超时；
/// 它只在「上游既不发 usage 也不断连」的异常路径兜底，且此时内容已完整，
/// 损失的仅是 token 统计。
const USAGE_GRACE: Duration = Duration::from_secs(3);

/// 自动采集的 `max_output_tokens` 是**模型能力上限**（且可能来自 OpenRouter 目录
/// 的 90% 窗口启发值），不是每次请求的输出预算。未手写 `max_tokens` 时，请求侧
/// 最多按 64K 下发：既保留长 thinking 空间，又不会把 943,718 之类的能力值直接
/// 写进 `max_tokens` 挤掉输入额度（1,048,576 窗口只剩 104,858 输入）。
/// 需要更高输出时由用户在 providers.toml 显式写 `max_tokens`（本上限不覆盖用户意图）。
const AUTO_OUTPUT_REQUEST_CAP: u32 = 65_536;

/// Chat Completions 的窗口余量（tokens）：`input_tokens_hint` 是上一轮成功请求的
/// `input + output`，看不到之后追加的工具结果，且上游 tokenizer 口径可能略大。
/// 8K 预留覆盖典型工具结果批次，避免 `input + max_tokens` 仍然越窗。
const CHAT_WINDOW_HEADROOM_TOKENS: usize = 8_192;

/// 流终止原因——`send_chat_stream` 读循环的唯一收敛出口。
///
/// 之所以需要它：OpenAI 兼容协议有**三个**合法的正常结束点——
/// `data: [DONE]`、`finish_reason`（任意非空值）、以及对端关闭连接。
/// 原实现只把「连接关闭」当正常结束，`[DONE]` 被 `continue` 掉、
/// `finish_reason` 只识别 `"length"`，于是上游只要**发完内容不断连**
/// （中转网关的常见行为），Nuphus 就空等 idle 超时 → 误判「流卡死」
/// → 走断流 salvage → 前端收到 `stream_truncated`、消息被标记为传输中断
/// ⇒ 用户看到「句子没说完直接停止」，而内容其实早已完整。
///
/// 现在：三个协议事件一律收敛为 `Clean`，传输切断才收敛为 `Interrupted`。
/// 超时 (`CHUNK_TIMEOUT`) 退回为纯诊断指标，不再承担「判断流是否结束」的职责。
#[derive(Debug, Clone, PartialEq, Eq)]
enum StreamEnd {
    /// 协议层面的正常结束，内容已完整，直接正常收尾。
    Clean,
    /// 传输被切断。`error` 供日志与重试兜底，`silent` 区分「上游无响应」
    /// 与「读错误」——前端只在前者时提示正在重试。
    Interrupted { error: String, silent: bool },
}

/// 整体请求超时（reqwest client 的 total timeout，覆盖到响应体读完为止）。
///
/// 本地端点（本机 / 局域网推理服务）走**下限**语义：
/// `max(配置的 timeout_secs, LOCAL_TIMEOUT_FLOOR_SECS)`（下限 900s）——本地 prefill
/// 由硬件决定，云端那套 300s 会把长上下文请求掐死；配置配得更高时以配置为准。
/// 云端端点原样返回配置值。
///
/// 调用点：`send_chat_request`（必须读完整响应体的路径）。**流式路径刻意不加总超时**——
/// reqwest 的 `.timeout()` 是「开始连接 → 响应体读完」的总时长，会误杀合法的长流式
/// 回答（见 `send_chat_stream` 内注释），那里改由首包 / 块间两个「无数据」界限兜底。
fn request_timeout(config: &ChatCompletionsConfig) -> Duration {
    Duration::from_secs(crate::config::provider::effective_timeout_secs(
        &config.base_url,
        config.provider_kind,
        config.timeout_secs,
    ))
}

/// 流式请求的最大尝试次数（含首次）。
/// 提示文案「（第 n/N 次）」与该值同源，改这里两处一起生效。
const MAX_STREAM_ATTEMPTS: usize = 4;

/// 非流式请求的最大尝试次数（含首次），与 `send_chat_request` 的循环上界同源——
/// 诊断行的 `attempt=n/N` 取同一常量，改这里不会与循环脱节。
const MAX_REQUEST_ATTEMPTS: usize = 4;

/// 上游静默（无响应头 / 无新 chunk）导致重试时的前端提示文案。
///
/// `attempt` 为 0-based 轮次，展示用 `attempt + 1`（1-based），
/// 让用户知道系统仍在推进，而不是「静默卡死」。
fn silence_retry_notice(timeout: Duration, attempt: usize) -> String {
    format!(
        "服务端 {}s 无响应，正在重试（第 {}/{} 次）",
        timeout.as_secs(),
        attempt + 1,
        MAX_STREAM_ATTEMPTS
    )
}

/// 按**字符边界**截断展示文本（至多 `max` 字节）。
///
/// 为什么存在：`&s[..s.len().min(N)]` 的字节切片在 N 落在多字节字符中间时直接
/// panic。线上事故（2026-10-11）：上游 429 错误响应体含中文，`[..500]` 正好切在
/// 「或」字中间（bytes 499..502）→ task panic → `send_message_cmd` 整条 IPC 失败，
/// 前端只看到 "Task panicked: end byte index 500 is not a char boundary"。
/// 错误体 / 日志摘要 / 展示位的一切截断必须走这里，不得再裸切字节。
fn truncate_display(s: &str, max: usize) -> &str {
    &s[..crate::utils::floor_char_boundary(s, max)]
}

/// 内容级静默（连接活着、字节在走，但没有真实内容）的前端提示文案。
///
/// 措辞面向普通用户：说「上游模型」而非 provider / 网关 / host，
/// 并 explicitly 说明「连接保持中，仍在等待」——这是等待提示不是故障警报，
/// 不能让人以为应用死了而手动终止。
fn content_stall_notice(idle: Duration) -> String {
    format!(
        "上游模型 {} 秒无内容输出（连接保持中，仍在等待）…",
        idle.as_secs()
    )
}

/// Read cache hit tokens from usage JSON, using provider-specific field name.
/// Falls back to OpenAI standard `prompt_tokens_details.cached_tokens` when field is empty.
fn read_cache_hit(usage: &serde_json::Value, field: &str) -> u32 {
    if field.is_empty() {
        // Try OpenAI standard path
        usage
            .get("prompt_tokens_details")
            .and_then(|d| d.get("cached_tokens"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as u32
    } else {
        usage.get(field).and_then(|v| v.as_u64()).unwrap_or(0) as u32
    }
}

/// SSE 字节级行缓冲：跨传输分片累积原始字节，只在完整行边界解码。
///
/// 为什么必须按字节缓冲：HTTP/TCP 的分片边界与 UTF-8 字符边界无关。逐分片调用
/// `String::from_utf8_lossy` 时，被切开的汉字两半各自解码失败，会被静默替换成
/// U+FFFD 拼进正文并持久化——属结构性数据丢失，重试与事后修复都无法还原。
/// `\n`（0x0A）不可能出现在 UTF-8 多字节序列中（续字节恒在 0x80..=0xBF），
/// 因此按字节定位行边界是安全的帧切分，解码只发生在拿到完整行之后。
#[derive(Debug, Default)]
struct SseByteBuffer {
    buf: Vec<u8>,
    /// 已扫描水位：下一次找 `\n` 从该处继续，避免每个分片重扫整段历史
    scanned: usize,
}

impl SseByteBuffer {
    fn new() -> Self {
        Self::default()
    }

    /// 追加一个传输分片，返回其中已完整的行（空白未裁剪，交由调用方 trim）。
    ///
    /// 完整行本身不是合法 UTF-8 时：记 warn 并跳过该行。此处刻意不做 lossy 替换——
    /// 宁可丢一行并留下可诊断日志，也不把替换字符写进用户数据；流不中断，后续行照常解析。
    fn feed(&mut self, chunk: &[u8]) -> Vec<String> {
        self.buf.extend_from_slice(chunk);

        let mut lines = Vec::new();
        let mut line_start = 0usize;
        let mut pos = self.scanned.min(self.buf.len());
        while let Some(rel) = self.buf[pos..].iter().position(|b| *b == b'\n') {
            let end = pos + rel;
            match std::str::from_utf8(&self.buf[line_start..end]) {
                Ok(line) => lines.push(line.to_string()),
                Err(e) => tracing::warn!(
                    valid_up_to = e.valid_up_to(),
                    line_bytes = end - line_start,
                    "SSE 行含非法 UTF-8，已跳过该行（不使用替换字符）"
                ),
            }
            line_start = end + 1;
            pos = line_start;
        }

        // 消费已产出的完整行，只保留最后一段未完成内容
        if line_start > 0 {
            self.buf.drain(..line_start);
        }
        self.scanned = self.buf.len();
        lines
    }
}

/// Chat Completions Transport implementation
#[derive(Debug, Clone)]
pub struct ChatCompletionsTransport {
    config: ChatCompletionsConfig,
    /// 内容静默告警阈值覆写——仅测试注入小值用；生产恒为 `None`
    /// （取常量 `CONTENT_STALL_WARN`）。
    content_stall_warn_override: Option<Duration>,
}

impl ChatCompletionsTransport {
    pub fn new(config: ChatCompletionsConfig) -> Self {
        Self {
            config,
            content_stall_warn_override: None,
        }
    }

    pub fn with_model(mut self, model: &str) -> Self {
        self.config.model = model.to_string();
        self
    }

    /// 首包阈值（请求发出 → 收到响应头）
    ///
    /// 本地端点例外：prefill 由本地硬件决定（实测 20 万 token 上下文要一两分钟），
    /// 拿 60s 量会误杀长上下文请求 → 直接取该端点的整体请求超时（下限 900s）。
    /// 云端仍是「60s 无响应即判定上游挂掉」。判据见 `provider::is_local_endpoint`。
    fn first_chunk_timeout(&self) -> Duration {
        if crate::config::provider::is_local_endpoint(
            &self.config.base_url,
            self.config.provider_kind,
        ) {
            request_timeout(&self.config)
        } else {
            FIRST_CHUNK_TIMEOUT
        }
    }

    /// idle 阈值（已开流 → 下一个 chunk）
    fn idle_chunk_timeout(&self) -> Duration {
        CHUNK_TIMEOUT
    }

    /// 内容级静默告警阈值（见 `CONTENT_STALL_WARN` 文档）。
    /// 测试可经 `with_content_stall_warn` 覆写为小值。
    fn content_stall_warn(&self) -> Duration {
        self.content_stall_warn_override
            .unwrap_or(CONTENT_STALL_WARN)
    }

    /// 测试专用：覆写内容静默阈值（生产路径不调用）。
    #[cfg(test)]
    pub(crate) fn with_content_stall_warn(mut self, warn: Duration) -> Self {
        self.content_stall_warn_override = Some(warn);
        self
    }

    /// 判断错误是否为网络连接层错误（TCP/DNS/TLS），而非 HTTP 服务端错误
    fn is_connection_error(error: &reqwest::Error) -> bool {
        error.is_connect() || error.is_timeout() || error.is_request()
    }

    /// Send chat.completions request with retry on transient errors.
    /// Retried: 529/503/502 status codes (4 attempts, backoff 2s/4s/8s),
    /// and connection errors (3 attempts, backoff 1s/2s).
    /// When cancel_flag is provided, the response body is streamed chunk-by-chunk
    /// so cancellation can interrupt an in-flight response.
    async fn send_chat_request(
        &self,
        body: serde_json::Value,
        cancel_flag: Option<&AtomicBool>,
    ) -> Result<String> {
        let url = self.config.endpoint();
        // 诊断用主机名（解析事实按 host 归属；URL 非法时回落 "unknown"）
        let host = crate::utils::net_diag::host_of(&url);
        let mut last_error = String::new();
        let proxy_url = crate::utils::proxy::detect_proxy_url();
        let mut use_proxy = false;
        let mut connection_errors = 0u32;
        let max_connection_retries: u32 = 2;
        let mut last_error_is_connection = false;

        // Log summary
        if let Some(messages) = body.get("messages").and_then(|m| m.as_array()) {
            let asst_count = messages
                .iter()
                .filter(|m| m.get("role").and_then(|r| r.as_str()) == Some("assistant"))
                .count();
            tracing::info!(
                "[REQ] {} total messages, {} assistant, to {}",
                messages.len(),
                asst_count,
                url
            );
        }

        for attempt in 0..MAX_REQUEST_ATTEMPTS {
            if let Some(flag) = cancel_flag {
                if flag.load(Ordering::SeqCst) {
                    return Err(crate::NuphusError::LLM(crate::LLMError::Cancelled));
                }
            }

            if attempt > 0 {
                let delay: u64 = if last_error_is_connection {
                    connection_errors as u64 // 1s, 2s
                } else {
                    2u64.pow(attempt as u32) // 2s, 4s, 8s
                };
                let preview: String = last_error.chars().take(80).collect();
                tracing::warn!("Retry {}/3 after {}s ({})", attempt, delay, preview);
                tokio::time::sleep(Duration::from_secs(delay)).await;
            }

            // 网络诊断（只观测，不改连接行为）：本轮解析事实挂在 resolver 上，
            // 失败时由下方错误分支取回。挂载不改变解析源与顺序（同源 getaddrinfo）。
            let diag = crate::utils::net_diag::DiagResolver::new_arc();
            let mut client_builder = reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .timeout(request_timeout(&self.config))
                .pool_max_idle_per_host(0)
                .dns_resolver(diag.clone());

            // 先直连，连不上再 fallback 到代理
            if use_proxy {
                if let Some(ref url) = proxy_url {
                    tracing::info!("[PROXY] Fallback to proxy: {}", url);
                    if let Some(proxy) = crate::utils::proxy::build_reqwest_proxy(url) {
                        client_builder = client_builder.proxy(proxy);
                    } else {
                        tracing::warn!("[PROXY] Invalid proxy URL: {}", url);
                    }
                }
            } else {
                tracing::debug!("[PROXY] Direct connection (attempt {})", attempt);
            }

            // Custom User-Agent from Provider quirks (e.g. Kimi Code API requires a specific one)
            if let Some(ua) = &self.config.quirks.user_agent {
                client_builder = client_builder.user_agent(*ua);
            }

            let client = match client_builder.build() {
                Ok(c) => c,
                Err(e) => {
                    last_error = format!("HTTP client build error: {}", e);
                    continue;
                }
            };

            // 空 auth_header（local 等未声明鉴权方案的 Provider）会被 http crate
            // 判为非法头名，reqwest 只会抛一句难定位的 builder error；统一走
            // resolve_auth 解析（详见其文档）。
            let auth = crate::config::provider::resolve_auth(
                &self.config.auth_header,
                &self.config.auth_prefix,
                &self.config.api_key,
            );
            tracing::debug!(
                "[REQ] Auth: header={}, key_len={}",
                self.config.auth_header,
                self.config.api_key.len()
            );
            let mut req = client.post(&url).header("Content-Type", "application/json");
            if let Some((h, v)) = &auth {
                req = req.header(h.as_str(), v.as_str());
            }
            // quirks.extra_headers 静态请求头（如 opencode-go 网关要求的
            // x-opencode-session）。其他 provider extra_headers 为空 → 循环零生效。
            for (k, v) in &self.config.quirks.extra_headers {
                if !k.eq_ignore_ascii_case(&self.config.auth_header) {
                    req = req.header(k, v);
                }
            }
            // 本轮耗时取样点：与请求发出同点，失败诊断里的 elapsed 由此起算
            let started = std::time::Instant::now();
            let response = match req.json(&body).send().await {
                Ok(r) => r,
                Err(e) => {
                    let is_connect_err = Self::is_connection_error(&e);
                    last_error_is_connection = is_connect_err;
                    // 诊断只观测：原有前缀 `Request failed: ` 保持不变，摘要作为 `; ` 后缀追加
                    let line = crate::utils::net_diag::format_diag(
                        &host,
                        diag.last().as_ref(),
                        crate::utils::net_diag::classify(&e),
                        &crate::utils::net_diag::error_chain(&e),
                        started.elapsed().as_millis(),
                        attempt + 1,
                        MAX_REQUEST_ATTEMPTS,
                    );
                    tracing::warn!(target: "nuphus::net", "{}", line);
                    last_error = format!("Request failed: {e}; {line}");
                    if e.is_timeout() {
                        tracing::warn!(
                            timeout_s = self.config.timeout_secs,
                            "LLM API request timeout"
                        );
                    }
                    if is_connect_err {
                        connection_errors += 1;
                        if connection_errors > max_connection_retries {
                            break;
                        }
                        // 直连失败 → fallback 到代理重试
                        if !use_proxy && proxy_url.is_some() && is_connect_err {
                            tracing::info!(
                                "[PROXY] Direct connection failed, falling back to proxy"
                            );
                            use_proxy = true;
                        }
                    }
                    continue;
                }
            };

            let status = response.status().as_u16();

            // Stream response body chunk-by-chunk so cancellation can interrupt mid-response
            let mut body_bytes = Vec::new();
            let stream_start = std::time::Instant::now();
            let mut total_chunks = 0u64;
            let mut last_bytes_len = 0usize;
            const CHUNK_TIMEOUT: Duration = Duration::from_secs(60);
            {
                let mut stream = response.bytes_stream();
                use futures_util::StreamExt;
                loop {
                    // Check cancel flag BEFORE waiting for next chunk
                    if let Some(flag) = cancel_flag {
                        if flag.load(Ordering::SeqCst) {
                            return Err(crate::NuphusError::LLM(crate::LLMError::Cancelled));
                        }
                    }
                    // Per-chunk timeout: prevents hang when server pauses between SSE chunks
                    let timed = tokio::time::timeout(CHUNK_TIMEOUT, stream.next()).await;
                    let chunk = match timed {
                        Ok(Some(Ok(b))) => b,
                        Ok(Some(Err(e))) => {
                            last_error = format!("Failed to read chunk (HTTP {}): {}", status, e);
                            tracing::error!(error = %e, status = status, "LLM stream read error");
                            break;
                        }
                        Ok(None) => break, // stream ended
                        Err(_elapsed) => {
                            last_error = format!(
                                "Chunk read timeout after {}s (HTTP {})",
                                CHUNK_TIMEOUT.as_secs(),
                                status
                            );
                            tracing::error!(
                                timeout_s = CHUNK_TIMEOUT.as_secs(),
                                status = status,
                                "LLM stream chunk timeout"
                            );
                            break;
                        }
                    };
                    body_bytes.extend_from_slice(&chunk);
                    total_chunks += 1;
                    // Log progress every 50 chunks or >1MB growth
                    let new_len = body_bytes.len();
                    if total_chunks.is_multiple_of(50) || new_len - last_bytes_len > 1_000_000 {
                        last_bytes_len = new_len;
                        let elapsed = stream_start.elapsed().as_secs();
                        tracing::debug!(
                            "[STREAM] chunk={}, bytes={}, elapsed={}s",
                            total_chunks,
                            new_len,
                            elapsed
                        );
                    }
                }
            }
            let stream_elapsed = stream_start.elapsed().as_millis();
            tracing::debug!(
                "[STREAM] complete: {} chunks, {} bytes, {}ms",
                total_chunks,
                body_bytes.len(),
                stream_elapsed
            );

            // If chunk reading failed, the error was set in last_error → retry
            if !last_error.is_empty() {
                continue;
            }

            // 严格 UTF-8 校验：字节流损坏（网关转码缺陷/上游异常）必须显式失败并重试，
            // 禁止 from_utf8_lossy 静默替换成 U+FFFD——那会把乱码写进工具参数与用户文件
            let resp_body = match String::from_utf8(body_bytes) {
                Ok(s) => s,
                Err(e) => {
                    last_error = format!("invalid utf-8 in stream response: {e}");
                    tracing::warn!(
                        "[STREAM] invalid utf-8 ({} bytes), retrying",
                        e.utf8_error().valid_up_to()
                    );
                    continue;
                }
            };

            if status == 200 {
                if attempt > 0 {
                    tracing::info!(attempt = attempt + 1, url = %url, "LLM API retry succeeded");
                }
                return Ok(resp_body);
            }

            tracing::warn!(status = status, url = %url, "LLM API returned non-200");
            // Retry on transient server errors
            if status == 529 || status == 503 || status == 502 {
                last_error = format!(
                    "API error {}: {}",
                    status,
                    resp_body.chars().take(200).collect::<String>()
                );
                continue;
            }

            // For auth errors, include diagnostic info
            if status == 401 {
                tracing::warn!(
                    "[AUTH] 401 from {} (key length {})",
                    url,
                    self.config.api_key.len()
                );
                return Err(crate::NuphusError::LLM(crate::LLMError::ApiError {
                    status: 401,
                    body: resp_body.chars().take(300).collect::<String>(),
                }));
            }

            return Err(crate::NuphusError::LLM(crate::LLMError::ApiError {
                status,
                body: resp_body.chars().take(500).collect::<String>(),
            }));
        }

        Err(crate::NuphusError::LLM(
            crate::LLMError::RetryLoopExhausted { last_error },
        ))
    }

    /// Streaming send: callback emitter after reading each SSE line (for real-time TextDelta push)
    /// Parse SSE while reading, avoiding full buffering
    async fn send_chat_request_streaming(
        &self,
        body: serde_json::Value,
        cancel_flag: Option<&AtomicBool>,
        emitter: Box<dyn Fn(AssistantEvent) + Send>,
    ) -> Result<()> {
        let url = self.config.endpoint();
        // 诊断用主机名（与代理块的 `url` 遮蔽无关：此处已解出主机名）
        let host = crate::utils::net_diag::host_of(&url);
        let mut last_error = String::new();
        let proxy_url = crate::utils::proxy::detect_proxy_url();
        let mut use_proxy = false;
        let mut connection_errors = 0u32;
        let max_connection_retries: u32 = 2;
        // 上一轮失败是否由「上游静默」（无响应头 / 无 chunk）导致。
        // 静默不计入连接错误封顶计数——它已含 60s 前置等待，不应再缩短尝试次数。
        let mut last_error_was_silence = false;
        let mut last_error_is_connection = false;

        for attempt in 0..MAX_STREAM_ATTEMPTS {
            if let Some(flag) = cancel_flag {
                if flag.load(Ordering::SeqCst) {
                    return Err(crate::NuphusError::LLM(crate::LLMError::Cancelled));
                }
            }

            // 本次失败后是否还有下一次尝试：最后一轮不发「正在重试」提示（文案不符）。
            let will_retry = attempt + 1 < MAX_STREAM_ATTEMPTS;

            if attempt > 0 {
                let is_conn_err = !last_error_was_silence && last_error_is_connection;
                // 分类只消费一次，进入本轮前复位
                last_error_was_silence = false;
                last_error_is_connection = false;
                let delay: u64 = if is_conn_err {
                    connection_errors as u64 // 1s, 2s
                } else {
                    2u64.pow(attempt as u32) // 2s, 4s, 8s
                };
                let preview: String = last_error.chars().take(80).collect();
                tracing::warn!(
                    "[STREAM] attempt {}/{} after {}s ({})",
                    attempt + 1,
                    MAX_STREAM_ATTEMPTS,
                    delay,
                    preview
                );
                tokio::time::sleep(Duration::from_secs(delay)).await;
            }

            // 无 `.timeout()` 总时长超时：reqwest 的 `.timeout()` 语义是
            // 「开始连接 → 响应体读完」的**总超时**，会误杀合法的长流式回答
            // （慢上游 3 tok/s 生成 1000 tokens 需 ~337s，必然撞上 300s 被杀 → 重试 → 用户看到「卡住后重来」）。
            // 有界性改由两个「无数据」超时保证：FIRST_CHUNK_TIMEOUT（响应头）+ CHUNK_TIMEOUT（chunk 间隔）。
            // 网络诊断（只观测，不改连接行为）：与 URL 上的 host 同源，解析事实按轮次记录
            let diag = crate::utils::net_diag::DiagResolver::new_arc();
            let mut client_builder = reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(10))
                .pool_max_idle_per_host(0)
                .dns_resolver(diag.clone());

            // 先直连，连不上再 fallback 到代理
            if use_proxy {
                if let Some(ref url) = proxy_url {
                    tracing::info!("[PROXY-STREAM] Fallback to proxy: {}", url);
                    if let Some(proxy) = crate::utils::proxy::build_reqwest_proxy(url) {
                        client_builder = client_builder.proxy(proxy);
                    } else {
                        tracing::warn!("[PROXY-STREAM] Invalid proxy URL: {}", url);
                    }
                }
            } else {
                tracing::debug!("[PROXY-STREAM] Direct connection (attempt {})", attempt);
            }

            // Custom User-Agent from Provider quirks (e.g. Kimi Code API requires a specific one)
            if let Some(ua) = &self.config.quirks.user_agent {
                client_builder = client_builder.user_agent(*ua);
            }

            let client = match client_builder.build() {
                Ok(c) => c,
                Err(e) => {
                    last_error = format!("HTTP client build error: {}", e);
                    continue;
                }
            };

            let auth = crate::config::provider::resolve_auth(
                &self.config.auth_header,
                &self.config.auth_prefix,
                &self.config.api_key,
            );
            let mut req = client.post(&url).header("Content-Type", "application/json");
            if let Some((h, v)) = &auth {
                req = req.header(h.as_str(), v.as_str());
            }
            // quirks.extra_headers 静态请求头（如 opencode-go 网关要求的
            // x-opencode-session）。其他 provider extra_headers 为空 → 循环零生效。
            for (k, v) in &self.config.quirks.extra_headers {
                if !k.eq_ignore_ascii_case(&self.config.auth_header) {
                    req = req.header(k, v);
                }
            }
            // 本轮耗时取样点：与请求发出同点，失败诊断里的 elapsed 由此起算
            let started = std::time::Instant::now();
            let response = match tokio::time::timeout(
                self.first_chunk_timeout(),
                req.json(&body).send(),
            )
            .await
            {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => {
                    let is_connect_err = Self::is_connection_error(&e);
                    last_error_is_connection = is_connect_err;
                    // 诊断只观测：原有前缀 `Request failed: ` 保持不变，摘要作为 `; ` 后缀追加
                    let line = crate::utils::net_diag::format_diag(
                        &host,
                        diag.last().as_ref(),
                        crate::utils::net_diag::classify(&e),
                        &crate::utils::net_diag::error_chain(&e),
                        started.elapsed().as_millis(),
                        attempt + 1,
                        MAX_STREAM_ATTEMPTS,
                    );
                    tracing::warn!(target: "nuphus::net", "{}", line);
                    last_error = format!("Request failed: {e}; {line}");
                    if e.is_timeout() {
                        tracing::warn!(
                            timeout_s = self.first_chunk_timeout().as_secs(),
                            "LLM API streaming request timeout"
                        );
                    }
                    if is_connect_err {
                        connection_errors += 1;
                        if connection_errors > max_connection_retries {
                            break;
                        }
                        emitter(AssistantEvent::ConnectionStatus(format!(
                            "正在连接服务器...（第{}次重试）",
                            connection_errors
                        )));
                        // 直连失败 → fallback 到代理重试
                        if !use_proxy && proxy_url.is_some() && is_connect_err {
                            tracing::info!(
                                "[PROXY-STREAM] Direct connection failed, falling back to proxy"
                            );
                            use_proxy = true;
                        }
                    }
                    continue;
                }
                Err(_) => {
                    // 首字节超时是 wrapper `timeout`（不带 reqwest 错误，故无 error chain）：
                    // 「TCP 已建连但上游无数据」的形态正是 IPv6 半通/链路黑洞的典型信号，
                    // 与 class=connect（连不上）是两类根因 → 有解析事实就一并回显。
                    // 只观测：不改超时数值、不改重试与退避。
                    let line = crate::utils::net_diag::format_diag(
                        &host,
                        diag.last().as_ref(),
                        "first-chunk-timeout",
                        "",
                        started.elapsed().as_millis(),
                        attempt + 1,
                        MAX_STREAM_ATTEMPTS,
                    );
                    tracing::warn!(target: "nuphus::net", "{}", line);
                    last_error = format!(
                        "First response timeout after {}s; {line}",
                        self.first_chunk_timeout().as_secs()
                    );
                    tracing::error!(
                        timeout_s = self.first_chunk_timeout().as_secs(),
                        provider = %self.config.name,
                        url = %self.config.endpoint(),
                        "LLM API first response timeout"
                    );
                    if will_retry {
                        emitter(AssistantEvent::ConnectionStatus(silence_retry_notice(
                            self.first_chunk_timeout(),
                            attempt,
                        )));
                    }
                    continue;
                }
            };

            let status = response.status().as_u16();
            if status != 200 {
                let body_text = response.text().await.unwrap_or_default();
                if status == 529 || status == 503 || status == 502 {
                    last_error = format!(
                        "API error {}: {}",
                        status,
                        truncate_display(&body_text, 200)
                    );
                    continue;
                }
                return Err(crate::NuphusError::LLM(crate::LLMError::ApiError {
                    status,
                    body: truncate_display(&body_text, 500).to_string(),
                }));
            }

            // Stream reading, parse SSE chunk by chunk
            let mut sse_buffer = SseByteBuffer::new();
            let mut current_text = String::new();
            let mut current_reasoning = String::new();
            let mut tool_calls_map: std::collections::HashMap<usize, (String, String, String)> =
                std::collections::HashMap::new();
            let mut tool_id_order: Vec<usize> = Vec::new();
            let mut final_usage: Option<StreamEvent> = None;
            // finish_reason=length → response hit the max_tokens ceiling mid-stream.
            // Reasoning models commonly spend the whole budget on thinking, leaving
            // text/tool_calls behind the cut. Downstream must distinguish this from a
            // clean MessageStop (previously a fake-success / empty-delivery source).
            let mut finish_reason_length = false;
            // 本 chunk 是否携带 finish_reason（内容生成完毕）。在此 chunk 的
            // delta / tool_calls / usage 全部处理完之后，据此跳出读循环。
            let mut saw_finish = false;
            // 流终止原因——唯一真相源。协议事件（[DONE] / finish_reason / 对端关闭）
            // 导出 Clean；读错误与「无 finish_reason 的 idle 超时」导出 Interrupted。
            // 后续只按这个值分流：Clean → 正常收尾；Interrupted → salvage 决策。
            // 取代原先「last_error 是否为空」+「stream_was_silent」两套隐式判断。
            let mut stream_end = StreamEnd::Clean;
            // 内容时钟：最后一次收到**真实内容**（文本/推理/工具/图片）的时刻。
            // 与字节时钟分开——心跳保活只推进字节，内容时钟到点即向前端告警
            // （content_stall_notice）。流打开即起算：首内容前的等待由
            // FIRST_CHUNK_TIMEOUT 负责兜底，这里覆盖的是「开了流却不出内容」。
            let mut last_content_at = std::time::Instant::now();
            let mut stall_last_notice: Option<std::time::Instant> = None;

            {
                use futures_util::StreamExt;
                let mut stream = response.bytes_stream();

                'sse: loop {
                    if let Some(flag) = cancel_flag {
                        if flag.load(Ordering::SeqCst) {
                            return Err(crate::NuphusError::LLM(crate::LLMError::Cancelled));
                        }
                    }

                    // 内容级静默巡检（每圈一次，成本 = 两次 Instant 比较）：
                    // 连接活着但不出内容超过阈值 → 推送等待提示；此后每过一个
                    // 阈值时长重复一次（生产 60s/次）。只告警、不杀流——
                    // 断流判定仍归下面的 idle_chunk_timeout（字节 60s 无流动）。
                    let content_idle = last_content_at.elapsed();
                    let stall_warn = self.content_stall_warn();
                    if content_idle >= stall_warn
                        && !saw_finish
                        && stall_last_notice.is_none_or(|t| t.elapsed() >= stall_warn)
                    {
                        stall_last_notice = Some(std::time::Instant::now());
                        tracing::warn!(
                            content_idle_s = content_idle.as_secs(),
                            model = %self.config.model,
                            url = %self.config.endpoint(),
                            "[STREAM] content stall: connection alive, no content — notifying frontend"
                        );
                        emitter(AssistantEvent::ConnectionStatus(content_stall_notice(
                            content_idle,
                        )));
                    }

                    // saw_finish 之后只需等协议指定的最后一个 usage 块，
                    // 用短容差而非 60s idle（后者是「流卡死」判据，语义不同）。
                    let idle = if saw_finish {
                        USAGE_GRACE
                    } else {
                        self.idle_chunk_timeout()
                    };
                    let timed = tokio::time::timeout(idle, stream.next()).await;
                    let chunk = match timed {
                        Ok(Some(Ok(b))) => b,
                        Ok(Some(Err(e))) => {
                            stream_end = StreamEnd::Interrupted {
                                error: format!("Failed to read chunk: {}", e),
                                silent: false,
                            };
                            tracing::error!(error = %e, "LLM stream read error");
                            break;
                        }
                        // 对端关闭连接 = 协议允许的正常结束点之一
                        Ok(None) => break,
                        Err(_) => {
                            // saw_finish 时内容已完整，仅 usage 尾帧未在容差内到达
                            //（上游既不发 usage 也不断连的异常路径）
                            // ⇒ 仍按正常结束收尾，损失的仅是 token 统计。
                            if saw_finish {
                                tracing::warn!(
                                    "[STREAM] usage frame not received within {}s after finish_reason — token stats missing",
                                    USAGE_GRACE.as_secs()
                                );
                                break;
                            }
                            // 无 finish_reason 的空闲才是真断流。
                            // error 串带 provider/url：归因「哪家抽风」不能只靠
                            // 请求日志的时间线对齐（线上事故的教训）。
                            stream_end = StreamEnd::Interrupted {
                                error: format!(
                                    "Chunk read timeout after {}s (provider={}, url={})",
                                    self.idle_chunk_timeout().as_secs(),
                                    self.config.name,
                                    self.config.endpoint()
                                ),
                                silent: true,
                            };
                            tracing::error!(
                                timeout_s = self.idle_chunk_timeout().as_secs(),
                                provider = %self.config.name,
                                url = %self.config.endpoint(),
                                "LLM stream chunk timeout"
                            );
                            break;
                        }
                    };

                    // 字节级累积，只在完整行边界解码（见 SseByteBuffer 文档）
                    let lines = sse_buffer.feed(&chunk);

                    for line in &lines {
                        let line = line.trim();
                        if line.is_empty() {
                            continue;
                        }

                        let data = match line.strip_prefix("data:") {
                            Some(d) => d.trim(),
                            None => continue,
                        };

                        if data == "[DONE]" {
                            // SSE 正式终止哨兵 = 协议正常结束点之一。
                            // 注意：此处位于行解析循环内，必须带标签跳出读循环，
                            // 否则会继续等下一个 chunk（正是原 bug 的成因）。
                            break 'sse;
                        }

                        let json: serde_json::Value = match serde_json::from_str(data) {
                            Ok(v) => v,
                            Err(_) => continue,
                        };

                        // finish_reason detection — 内容生成完毕 = 协议正常结束点之一。
                        // 原先只识别 "length"，其余值（stop / tool_calls / ...）被忽略，
                        // 导致读循环继续等下一个 chunk。
                        //
                        // 只置标志、不在此 break：本 chunk 的 delta / tool_calls / usage
                        // 必须**先处理完**。模型常把最后一段内容与 finish_reason 打在同一个
                        // chunk 里，提前 break 会直接丢弃那段内容（已实测踩坑）。
                        if let Some(reason) = json
                            .pointer("/choices/0/finish_reason")
                            .and_then(|v| v.as_str())
                            .filter(|r| !r.is_empty())
                        {
                            if reason == "length" {
                                finish_reason_length = true;
                            }
                            saw_finish = true;
                        }

                        // Parse delta
                        if let Some(delta) = json.pointer("/choices/0/delta") {
                            // reasoning_content → emit Reasoning immediately (streaming, real-time)
                            if let Some(r) = delta.get("reasoning_content").and_then(|c| c.as_str())
                            {
                                if !r.is_empty() {
                                    current_reasoning.push_str(r);
                                    last_content_at = std::time::Instant::now();
                                    emitter(AssistantEvent::Reasoning(r.to_string()));
                                }
                            }

                            // content → emit TextDelta immediately (string form)
                            //        or parse array form for image_url parts
                            if let Some(text) = delta.get("content").and_then(|c| c.as_str()) {
                                if !text.is_empty() {
                                    current_text.push_str(text);
                                    last_content_at = std::time::Instant::now();
                                    emitter(AssistantEvent::TextDelta(text.to_string()));
                                }
                            } else if let Some(parts) =
                                delta.get("content").and_then(|c| c.as_array())
                            {
                                // Multimodal content array: e.g. [{"type":"text","text":"..."}, {"type":"image_url","image_url":{"url":"..."}}]
                                for part in parts {
                                    if let Some(t) = part.get("type").and_then(|v| v.as_str()) {
                                        match t {
                                            "text" => {
                                                if let Some(txt) =
                                                    part.get("text").and_then(|v| v.as_str())
                                                {
                                                    if !txt.is_empty() {
                                                        current_text.push_str(txt);
                                                        last_content_at = std::time::Instant::now();
                                                        emitter(AssistantEvent::TextDelta(
                                                            txt.to_string(),
                                                        ));
                                                    }
                                                }
                                            }
                                            "image_url" => {
                                                if let Some(url) = part
                                                    .pointer("/image_url/url")
                                                    .and_then(|v| v.as_str())
                                                {
                                                    if !url.is_empty() {
                                                        tracing::info!(
                                                            "[IMAGE] model generated image: {}",
                                                            url
                                                        );
                                                        last_content_at = std::time::Instant::now();
                                                        emitter(AssistantEvent::ImageAttachment {
                                                            url: url.to_string(),
                                                        });
                                                    }
                                                }
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                            } else if let Some(text) = delta.get("text").and_then(|c| c.as_str()) {
                                if !text.is_empty() {
                                    current_text.push_str(text);
                                    last_content_at = std::time::Instant::now();
                                    emitter(AssistantEvent::TextDelta(text.to_string()));
                                }
                            }

                            // tool_calls → accumulate
                            if let Some(tool_calls) =
                                delta.get("tool_calls").and_then(|t| t.as_array())
                            {
                                for tool_call in tool_calls {
                                    let index = tool_call
                                        .get("index")
                                        .and_then(|v| v.as_u64())
                                        .unwrap_or(0)
                                        as usize;
                                    let id =
                                        tool_call.get("id").and_then(|v| v.as_str()).unwrap_or("");
                                    let name = tool_call
                                        .get("function")
                                        .and_then(|f| f.get("name"))
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("");
                                    let args = tool_call
                                        .get("function")
                                        .and_then(|f| f.get("arguments"))
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("");

                                    let entry = tool_calls_map.entry(index).or_insert_with(|| {
                                        tool_id_order.push(index);
                                        (String::new(), String::new(), String::new())
                                    });
                                    // 工具调用的 id / name / args 增量都是真实内容
                                    // （参数流常被网关拆成几十个小帧）——推进内容时钟，
                                    // 别把"正在吐参数"误报成无内容。
                                    if !id.is_empty() {
                                        entry.0 = id.to_string();
                                        last_content_at = std::time::Instant::now();
                                    }
                                    if !name.is_empty() {
                                        entry.1 = name.to_string();
                                        last_content_at = std::time::Instant::now();
                                    }
                                    if !args.is_empty() {
                                        entry.2.push_str(args);
                                        last_content_at = std::time::Instant::now();
                                    }
                                }
                            }
                        }

                        // reasoning_content from /choices/0/message (end-of-stream).
                        // Only emit if deltas didn't already cover it — prevents duplicate emission.
                        if let Some(msg) = json.pointer("/choices/0/message") {
                            if let Some(r) = msg.get("reasoning_content").and_then(|c| c.as_str()) {
                                if current_reasoning.is_empty() {
                                    last_content_at = std::time::Instant::now();
                                    emitter(AssistantEvent::Reasoning(r.to_string()));
                                }
                                current_reasoning.push_str(r);
                            }
                        }

                        // usage
                        // 必须过滤 null：vLLM/SGLang 系网关（opencode zen、CodeBuddy 等）
                        // 会在中间 chunk 里序列化成 `"usage": null`。若不挡掉，
                        // `json.get("usage")` 对 null 也返回 Some(Value::Null)，
                        // 下面取值全落 unwrap_or(0)，final_usage 被提前锁成 Some(0,0,0)，
                        // 紧接着的收尾判据就会在 finish_reason 帧后立刻 break，
                        // 真正携带 token 的 usage 尾帧永远读不到（ctx 显示 -- / 0 tok）。
                        if let Some(usage) = json.get("usage").filter(|u| u.is_object()) {
                            let prompt_tokens = usage
                                .get("prompt_tokens")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0)
                                as u32;
                            let cache_hit =
                                read_cache_hit(usage, self.config.quirks.cache_hit_field);
                            let output_tokens = usage
                                .get("completion_tokens")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0)
                                as u32;
                            final_usage = Some(StreamEvent::Usage {
                                input_tokens: prompt_tokens,
                                output_tokens,
                                cache_hit_tokens: cache_hit,
                            });
                        }
                    }
                    // 本 chunk 已带 finish_reason 且内容已全部处理。
                    // 收尾判据：**非空 usage 尾帧已到手**（协议规定的最后一块）⇒ 收；
                    // 若尚未到手，继续读——它按协议是紧随其后的毫秒级帧，
                    // 由 USAGE_GRACE 短容差兜底，不会退化成 60s 空等。
                    //
                    // 判据要求 usage 非零而非 `is_some()`：上游若真给了全 0
                    // （部分网关在未统计时如此），也应继续等真正的尾帧。
                    let usage_ready = matches!(
                        final_usage,
                        Some(StreamEvent::Usage {
                            input_tokens,
                            output_tokens,
                            ..
                        }) if input_tokens > 0 || output_tokens > 0
                    );
                    if saw_finish && usage_ready {
                        break 'sse;
                    }
                }
            }

            match stream_end {
                // 内容已完整 → 正常收尾，不进入 salvage 分支
                StreamEnd::Clean => {}
                // 传输被切断 → salvage 决策
                StreamEnd::Interrupted { error, silent } => {
                    last_error = error;
                    let salvageable_tools: Vec<(String, String, String)> = tool_id_order
                        .iter()
                        .filter_map(|idx| tool_calls_map.get(idx))
                        .filter(|t| {
                            // 工具调用必须完整才可 salvage：name 非空且 args 是合法 JSON
                            // （流可能在 arguments 字符串中间断掉，截断的 JSON 不可执行）
                            !t.1.is_empty()
                                && (t.2.is_empty()
                                    || serde_json::from_str::<serde_json::Value>(&t.2).is_ok())
                        })
                        .cloned()
                        .collect();
                    let dropped_tools = tool_id_order.len() - salvageable_tools.len();
                    let text_len = current_text.chars().count();

                    // 抢救判据：**有内容就保，没内容才重来**。
                    //
                    // 原判据是 `text_len >= 100`——一个 v0.1.0 初始提交里写死的字面量，
                    // 无出处、无测试、不可配置。它把「空响应」和「有价值响应」混为一谈：
                    // 模型只打算回「好的」两字却遇传输中断 → text_len=2 → 不满足 100 →
                    // 已收到的可用内容被整体丢弃，重试若再中断则重复最多 4 次后才报错。
                    //
                    // salvage 机制存在的真正动机（见上方注释）是防「什么都没收到就重试」
                    // 的空转，对应判据本就是「有没有内容」而非「内容够不够多」。
                    // 故阈值取 0：保留一切已收到内容，只在零产出时才重试。
                    if !salvageable_tools.is_empty() || text_len > 0 {
                        tracing::warn!(
                            "[STREAM] Salvaging partial response after transport error \
                         (text={} chars, tools={}, dropped_incomplete={}, err={})",
                            text_len,
                            salvageable_tools.len(),
                            dropped_tools,
                            last_error
                        );
                        let tools_salvaged = salvageable_tools.len();
                        for (id, name, args) in salvageable_tools {
                            let final_args = if args.is_empty() {
                                "{}".to_string()
                            } else {
                                args
                            };
                            emitter(AssistantEvent::ToolUse {
                                id,
                                name,
                                input: final_args,
                            });
                        }
                        emitter(AssistantEvent::StreamTruncated {
                            text_chars: text_len,
                            tools_salvaged,
                        });
                        if let Some(StreamEvent::Usage {
                            input_tokens,
                            output_tokens,
                            cache_hit_tokens,
                        }) = final_usage.take()
                        {
                            emitter(AssistantEvent::Usage {
                                input_tokens,
                                output_tokens,
                                cache_hit_tokens,
                            });
                        }
                        emitter(AssistantEvent::MessageStop);
                        return Ok(());
                    }
                    if silent {
                        last_error_was_silence = true;
                        if will_retry {
                            emitter(AssistantEvent::ConnectionStatus(silence_retry_notice(
                                self.idle_chunk_timeout(),
                                attempt,
                            )));
                        }
                    }
                    continue;
                }
            }

            // Reasoning already emitted in real-time via delta path above.
            // current_reasoning is kept only for message-path fallback detection.

            for &idx in &tool_id_order {
                if let Some((ref id, ref name, ref args)) = tool_calls_map.get(&idx) {
                    if !name.is_empty() {
                        let final_args = if args.is_empty() {
                            "{}".to_string()
                        } else {
                            args.clone()
                        };
                        emitter(AssistantEvent::ToolUse {
                            id: id.clone(),
                            name: name.clone(),
                            input: final_args,
                        });
                    }
                }
            }

            if let Some(StreamEvent::Usage {
                input_tokens,
                output_tokens,
                cache_hit_tokens,
            }) = final_usage.take()
            {
                emitter(AssistantEvent::Usage {
                    input_tokens,
                    output_tokens,
                    cache_hit_tokens,
                });
            }

            // finish_reason=length: the stream hit the max_tokens ceiling. If no
            // text and no tool call made it out (pure-thinking truncation), warn
            // loudly — upstream's reasoning-only guard then asks for a formal
            // reply instead of reporting a fake success.
            if finish_reason_length {
                if current_text.is_empty() && tool_id_order.is_empty() {
                    tracing::warn!(
                        "[STREAM] finish_reason=length with NO text/tool output — \
                         thinking exhausted max_tokens. Consider raising the model's \
                         max_tokens in providers.toml (ModelEntry.max_tokens)."
                    );
                } else {
                    tracing::debug!(
                        "[STREAM] finish_reason=length (text={} chars, tools={})",
                        current_text.chars().count(),
                        tool_id_order.len()
                    );
                }
            }

            emitter(AssistantEvent::MessageStop);
            return Ok(());
        }

        Err(crate::NuphusError::LLM(
            crate::LLMError::RetryLoopExhausted { last_error },
        ))
    }

    /// Resolve the effective per-request `max_tokens` (None = omit the field).
    ///
    /// 1. `request.max_tokens` / config `max_tokens` = explicit intent, preserved;
    ///    auto-discovered `max_output_tokens` = capability ceiling, capped to
    ///    [`AUTO_OUTPUT_REQUEST_CAP`] so it cannot eat the prompt budget;
    /// 2. clamp the result to `context_window - input_tokens_hint - headroom`
    ///    (same guard the Anthropic transport applies).
    fn effective_max_tokens(
        budget: Option<crate::config::OutputBudget>,
        hint: Option<u32>,
        window: Option<usize>,
        model: &str,
    ) -> Option<u32> {
        budget.map(|b| {
            let cap = if b.user_explicit {
                b.cap
            } else {
                b.cap.min(AUTO_OUTPUT_REQUEST_CAP)
            };
            crate::transports::output_budget::clamp_output_to_window(
                cap,
                hint,
                window,
                CHAT_WINDOW_HEADROOM_TOKENS,
                "chat-completions",
                model,
            )
        })
    }

    pub(crate) fn build_request_body(
        &self,
        request: &crate::api::MessageRequest,
    ) -> serde_json::Value {
        let model = if request.model.is_empty() {
            self.config.model.clone()
        } else {
            request.model.clone()
        };
        let mut messages = Vec::new();
        // merged system prompt (L0+L2+L1 as single message) — built once per session
        if let Some(ref merged) = request.merged_system {
            messages.push(serde_json::json!({
                "role": "system",
                "content": merged,
            }));
        } else {
            // fallback: legacy separate system + system_messages
            if let Some(system_content) = &request.system {
                messages.push(serde_json::json!({
                    "role": "system",
                    "content": system_content,
                }));
            }
            for sys_msg in &request.system_messages {
                messages.push(serde_json::json!({
                    "role": "system",
                    "content": sys_msg,
                }));
            }
        }
        // history conversation + current input
        messages.extend(request.messages.clone());
        // ── reasoning_content consistency fix ──
        // DeepSeek / Kimi / MiMo thinking mode requires reasoning_content on
        // EVERY assistant message. If ANY assistant message omits it, the API
        // rejects with 400 "thinking is enabled but reasoning_content is missing".
        //
        // Strategy:
        // ── reasoning_content consistency fix ──
        // Driven by Provider quirks embedded in ChatCompletionsConfig at
        // construction time. No string matching needed.
        let needs_thinking_pad = self.config.quirks.requires_reasoning_echo;
        let mut padded_count = 0u32;
        if needs_thinking_pad {
            for msg in &mut messages {
                if msg.get("role").and_then(|r| r.as_str()) == Some("assistant")
                    && msg.get("reasoning_content").is_none()
                {
                    if let Some(obj) = msg.as_object_mut() {
                        obj.insert("reasoning_content".to_string(), serde_json::json!(" "));
                        padded_count += 1;
                    }
                }
            }
            if padded_count > 0 {
                tracing::info!(
                    "[REQ] Padded {} assistant messages with reasoning_content placeholder for thinking-mode provider",
                    padded_count
                );
            }
        }

        // max_tokens：显式配置才写字段；未配置不带——让服务端用官方默认上限。
        // ⚠️ 历史教训（e22542c 回归）：曾把 None 兜底为 8192，导致长 thinking 流
        // （reasoning 模型，如 deepseek-v4 1M 上下文）被 8K 输出预算截断——
        // thinking 占满预算后 text/tool_call 无法生成 → Exec/Leader 空交付。
        // 不带字段 = 服务端官方默认（远大于 8K），是「不做限制」的正确语义。
        //
        // ⚠️ 反向教训：自动采集的 `max_output_tokens`（如 943,718）不能原样当
        // 每次请求的 `max_tokens`，否则窗口余量只剩约 10 万输入，新会话跑到
        // ~100K 就必然触发上游 `input + max_tokens > context_window` 400。
        // effective_max_tokens 负责能力值封顶 + 窗口余量 clamp。
        let segment = (!self.config.provider_segment.is_empty())
            .then_some(self.config.provider_segment.as_str());
        let budget = match request.max_tokens {
            Some(cap) => Some(crate::config::OutputBudget {
                cap,
                user_explicit: true,
            }),
            None => crate::config::resolve_output_budget(&model, segment),
        };
        let window = crate::agent::goal_types::try_get_context_window_for(&model, segment);
        let max_tokens =
            Self::effective_max_tokens(budget, request.input_tokens_hint, window, &model);
        let mut body = serde_json::json!({
            "model": model,
            "messages": messages,
            "stream": request.stream,
        });
        if let Some(max_tokens) = max_tokens {
            body["max_tokens"] = serde_json::json!(max_tokens);
        }
        // Sampling temperature — only when explicitly set (provider default otherwise)
        if let Some(temperature) = request.temperature {
            body["temperature"] = serde_json::json!(temperature);
        }
        // Include usage info in streaming requests (DeepSeek / OpenAI support)
        if request.stream {
            body["stream_options"] = serde_json::json!({"include_usage": true});
        }
        // Include tools — sanitization driven by Provider quirks.
        // Tool names must match ^[a-zA-Z0-9_-]+$ (OpenAI specification),
        // so always apply lightweight name sanitize (:: → _) across all models.
        // Providers that need JSON Schema subset cleanup set `sanitize_tools`
        // in their quirks (e.g. Kimi/Moonshot).
        if let Some(tools) = &request.tools {
            let tools_for_body = if let Some(sanitize) = self.config.quirks.sanitize_tools {
                sanitize(tools)
            } else {
                // Lightweight name sanitize to prevent :: chars causing 400
                tools
                    .iter()
                    .map(|t| {
                        let sanitized_name = sanitize_tool_name(&t.function.name);
                        if sanitized_name != t.function.name {
                            let mut new_tool = t.clone();
                            new_tool.function.name = sanitized_name;
                            new_tool
                        } else {
                            t.clone()
                        }
                    })
                    .collect()
            };
            body["tools"] = serde_json::json!(tools_for_body);
        }

        // Explicitly set thinking mode for providers that support it.
        // Skip when tools are present — thinking mode interferes with function calling.
        if needs_thinking_pad && request.tools.is_none() {
            body["thinking"] = serde_json::json!({"type": "enabled"});
        }

        // Reasoning depth — effort control for providers that accept it.
        // Gated by quirks.supports_reasoning_effort so the other Providers never
        // receive an unknown field; the value comes from `config.toml
        // [[providers]] reasoning_effort`. effort_excludes_tools (no builtin
        // provider sets it now — DeepSeek officially accepts tools +
        // reasoning_effort together, Thinking Mode · Tool Calls sample) would
        // additionally suppress the field on tool-carrying requests; Kimi k3
        // verified live with tools.
        if self.config.quirks.supports_reasoning_effort
            && (request.tools.is_none() || !self.config.quirks.effort_excludes_tools)
        {
            if let Some(effort) = &self.config.reasoning_effort {
                body["reasoning_effort"] = serde_json::json!(effort);
            }
        }

        if matches!(
            self.config.quirks.max_tokens_field,
            crate::config::provider::MaxTokensField::MaxCompletionTokens
        ) {
            if let Some(value) = body
                .as_object_mut()
                .expect("request object")
                .remove("max_tokens")
            {
                body["max_completion_tokens"] = value;
            }
        }
        for field in self.config.quirks.forbidden_request_fields {
            body.as_object_mut().expect("request object").remove(*field);
        }
        body
    }
}

#[async_trait]
impl super::super::Transport for ChatCompletionsTransport {
    async fn stream(&self, request: crate::api::MessageRequest) -> Result<Vec<StreamEvent>> {
        let is_streaming = request.stream;
        let body = self.build_request_body(&request);
        tracing::info!(
            "[REQ] model={}, {} messages, stream={}",
            self.config.model,
            body["messages"].as_array().map(|a| a.len()).unwrap_or(0),
            is_streaming
        );
        static ALWAYS_FALSE: std::sync::atomic::AtomicBool =
            std::sync::atomic::AtomicBool::new(false);
        let body_text = self.send_chat_request(body, Some(&ALWAYS_FALSE)).await?;
        if is_streaming {
            Self::parse_sse(&body_text, self.config.quirks.cache_hit_field)
        } else {
            Self::parse_non_streaming(&body_text, self.config.quirks.cache_hit_field)
        }
    }

    async fn stream_with_cancellation(
        &self,
        request: crate::api::MessageRequest,
        cancel_flag: &AtomicBool,
    ) -> Result<Vec<StreamEvent>> {
        let is_streaming = request.stream;
        let body = self.build_request_body(&request);
        tracing::info!(
            "[REQ] model={}, {} messages, stream={}",
            self.config.model,
            body["messages"].as_array().map(|a| a.len()).unwrap_or(0),
            is_streaming
        );
        let body_text = self.send_chat_request(body, Some(cancel_flag)).await?;
        if is_streaming {
            Self::parse_sse_with_cancellation(
                &body_text,
                cancel_flag,
                self.config.quirks.cache_hit_field,
            )
        } else {
            Self::parse_non_streaming(&body_text, self.config.quirks.cache_hit_field)
        }
    }

    async fn stream_with_emitter(
        &self,
        request: crate::api::MessageRequest,
        cancel_flag: &AtomicBool,
        emitter: Box<dyn Fn(AssistantEvent) + Send>,
    ) -> Result<()> {
        let body = self.build_request_body(&request);
        tracing::info!(
            "[REQ-STREAMING] provider={}, model={}, {} messages, url={}",
            self.config.name,
            self.config.model,
            body["messages"].as_array().map(|a| a.len()).unwrap_or(0),
            self.config.endpoint()
        );
        self.send_chat_request_streaming(body, Some(cancel_flag), emitter)
            .await
    }

    fn provider_name(&self) -> &str {
        &self.config.name
    }

    /// providers.toml 段名（非协议 id）：段级配置解析的唯一绑定。
    fn provider_segment(&self) -> &str {
        &self.config.provider_segment
    }

    fn model(&self) -> &str {
        &self.config.model
    }

    fn provider_kind(&self) -> Option<crate::api::ProviderKind> {
        self.config.provider_kind
    }
}

impl ChatCompletionsTransport {
    /// Parse SSE-formatted chat.completions response
    pub(crate) fn parse_sse(body: &str, cache_hit_field: &str) -> Result<Vec<StreamEvent>> {
        let mut events = Vec::new();
        let mut current_text = String::new();
        let mut current_reasoning = String::new();
        let mut image_urls: Vec<String> = Vec::new();
        // Accumulate tool call parameters by index, avoid premature emission of intermediate state
        let mut tool_calls_map: std::collections::HashMap<usize, (String, String, String)> =
            std::collections::HashMap::new();
        let mut tool_id_order: Vec<usize> = Vec::new();

        for line in body.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }

            let data = match line.strip_prefix("data:") {
                Some(d) => d.trim(),
                None => continue,
            };

            if data == "[DONE]" {
                continue;
            }

            let json: serde_json::Value = match serde_json::from_str(data) {
                Ok(v) => v,
                Err(_) => continue,
            };

            // Parse choices[0].delta
            if let Some(delta) = json.pointer("/choices/0/delta") {
                // Reasoning/thinking content (DeepSeek thinking mode, needs to be sent back in next round)
                if let Some(r) = delta.get("reasoning_content").and_then(|c| c.as_str()) {
                    current_reasoning.push_str(r);
                }

                // Text delta (string form or array form)
                if let Some(text) = delta.get("content").and_then(|c| c.as_str()) {
                    current_text.push_str(text);
                } else if let Some(parts) = delta.get("content").and_then(|c| c.as_array()) {
                    for part in parts {
                        match part.get("type").and_then(|v| v.as_str()) {
                            Some("text") => {
                                if let Some(txt) = part.get("text").and_then(|v| v.as_str()) {
                                    current_text.push_str(txt);
                                }
                            }
                            Some("image_url") => {
                                if let Some(url) =
                                    part.pointer("/image_url/url").and_then(|v| v.as_str())
                                {
                                    image_urls.push(url.to_string());
                                }
                            }
                            _ => {}
                        }
                    }
                } else if let Some(text) = delta.get("text").and_then(|c| c.as_str()) {
                    current_text.push_str(text);
                }

                // Tool calls — accumulate independently by index, emit only once at end of stream
                if let Some(tool_calls) = delta.get("tool_calls").and_then(|t| t.as_array()) {
                    if !tool_calls.is_empty() {
                        tracing::debug!(
                            "[SSE] tool_calls in delta: {}",
                            serde_json::to_string(tool_calls).unwrap_or_default()
                        );
                    }
                    for tool_call in tool_calls {
                        let index =
                            tool_call.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                        let id = tool_call.get("id").and_then(|v| v.as_str()).unwrap_or("");
                        let name = tool_call
                            .get("function")
                            .and_then(|f| f.get("name"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let args = tool_call
                            .get("function")
                            .and_then(|f| f.get("arguments"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("");

                        let entry = tool_calls_map.entry(index).or_insert_with(|| {
                            tool_id_order.push(index);
                            (String::new(), String::new(), String::new())
                        });
                        if !id.is_empty() {
                            entry.0 = id.to_string();
                        }
                        if !name.is_empty() {
                            entry.1 = name.to_string();
                        }
                        entry.2.push_str(args);
                    }
                }
            }

            // Parse usage (also pick up reasoning_content from /choices/0/message for some APIs)
            if let Some(msg) = json.pointer("/choices/0/message") {
                if let Some(r) = msg.get("reasoning_content").and_then(|c| c.as_str()) {
                    current_reasoning.push_str(r);
                }
            }
            // 过滤 null：`"usage": null` 不是有效统计，推 0 值只会污染下游
            // 取"最后一个 Usage 事件"的逻辑（common.rs 按 last-wins 归一）。
            if let Some(usage) = json.get("usage").filter(|u| u.is_object()) {
                let prompt_tokens = usage
                    .get("prompt_tokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as u32;
                let cache_hit = read_cache_hit(usage, cache_hit_field);
                let output_tokens = usage
                    .get("completion_tokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as u32;
                events.push(StreamEvent::Usage {
                    input_tokens: prompt_tokens,
                    output_tokens,
                    cache_hit_tokens: cache_hit,
                });
            }
        }

        // Emit reasoning content (DeepSeek thinking mode)
        if !current_reasoning.is_empty() {
            let preview: String = current_reasoning.chars().take(80).collect();
            tracing::info!(
                "[SSE] Reasoning captured ({} chars): {}...",
                current_reasoning.len(),
                preview
            );
            events.push(StreamEvent::Reasoning(std::mem::take(
                &mut current_reasoning,
            )));
        } else {
            tracing::info!("[SSE] No reasoning_content in response");
        }

        // Emit remaining text
        if !current_text.is_empty() {
            let text = current_text.trim().to_string();
            if !text.is_empty() {
                tracing::debug!(
                    "[SSE] TextDelta ({} chars): {}...",
                    text.len(),
                    text.chars().take(80).collect::<String>()
                );
                events.push(StreamEvent::TextDelta(text));
            }
        }

        // Emit all tool calls (parameters fully accumulated, no intermediate state)
        for &idx in &tool_id_order {
            if let Some((ref id, ref name, ref args)) = tool_calls_map.get(&idx) {
                if !name.is_empty() {
                    let final_args = if args.is_empty() {
                        "{}".to_string()
                    } else {
                        args.clone()
                    };
                    tracing::debug!(
                        "[SSE] ToolUse: name={}, args_len={}, args_preview={}",
                        name,
                        final_args.len(),
                        final_args.chars().take(100).collect::<String>()
                    );
                    events.push(StreamEvent::ToolUse {
                        id: id.clone(),
                        name: name.clone(),
                        arguments: final_args,
                    });
                }
            }
        }

        // Emit image URLs collected from multimodal content
        for url in image_urls {
            tracing::info!("[SSE] ImageUrl: {}", url);
            events.push(StreamEvent::ImageUrl(url));
        }

        events.push(StreamEvent::Done);
        let tool_use_count = events
            .iter()
            .filter(|e| matches!(e, StreamEvent::ToolUse { .. }))
            .count();
        tracing::debug!(
            "[SSE] parse_sse done: {} total events, {} ToolUse events",
            events.len(),
            tool_use_count
        );
        Ok(events)
    }

    /// Parse SSE-formatted chat.completions response (with cancellation support)
    pub(crate) fn parse_sse_with_cancellation(
        body: &str,
        cancel_flag: &AtomicBool,
        cache_hit_field: &str,
    ) -> Result<Vec<StreamEvent>> {
        let mut events = Vec::new();
        let mut current_text = String::new();
        let mut current_reasoning = String::new();
        // Accumulate tool call parameters by index, avoid premature emission of intermediate state
        let mut tool_calls_map: std::collections::HashMap<usize, (String, String, String)> =
            std::collections::HashMap::new();
        let mut tool_id_order: Vec<usize> = Vec::new();

        for line in body.lines() {
            // Periodically check cancel flag
            if cancel_flag.load(Ordering::SeqCst) {
                return Err(crate::NuphusError::LLM(crate::LLMError::Cancelled));
            }

            let line = line.trim();
            if line.is_empty() {
                continue;
            }

            let data = match line.strip_prefix("data:") {
                Some(d) => d.trim(),
                None => continue,
            };

            if data == "[DONE]" {
                continue;
            }

            let json: serde_json::Value = match serde_json::from_str(data) {
                Ok(v) => v,
                Err(_) => continue,
            };

            // Parse choices[0].delta
            if let Some(delta) = json.pointer("/choices/0/delta") {
                // Reasoning/thinking content (DeepSeek thinking mode, needs to be sent back in next round)
                if let Some(r) = delta.get("reasoning_content").and_then(|c| c.as_str()) {
                    current_reasoning.push_str(r);
                }

                // Text delta
                if let Some(text) = delta.get("content").and_then(|c| c.as_str()) {
                    current_text.push_str(text);
                } else if let Some(text) = delta.get("text").and_then(|c| c.as_str()) {
                    current_text.push_str(text);
                }

                // Tool calls — accumulate independently by index, emit only once at end of stream
                if let Some(tool_calls) = delta.get("tool_calls").and_then(|t| t.as_array()) {
                    if !tool_calls.is_empty() {
                        tracing::debug!(
                            "[SSE] tool_calls in delta: {}",
                            serde_json::to_string(tool_calls).unwrap_or_default()
                        );
                    }
                    for tool_call in tool_calls {
                        let index =
                            tool_call.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                        let id = tool_call.get("id").and_then(|v| v.as_str()).unwrap_or("");
                        let name = tool_call
                            .get("function")
                            .and_then(|f| f.get("name"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let args = tool_call
                            .get("function")
                            .and_then(|f| f.get("arguments"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("");

                        let entry = tool_calls_map.entry(index).or_insert_with(|| {
                            tool_id_order.push(index);
                            (String::new(), String::new(), String::new())
                        });
                        if !id.is_empty() {
                            entry.0 = id.to_string();
                        }
                        if !name.is_empty() {
                            entry.1 = name.to_string();
                        }
                        entry.2.push_str(args);
                    }
                }
            }

            // Parse usage (also pick up reasoning_content from /choices/0/message for some APIs)
            if let Some(msg) = json.pointer("/choices/0/message") {
                if let Some(r) = msg.get("reasoning_content").and_then(|c| c.as_str()) {
                    current_reasoning.push_str(r);
                }
            }
            // 过滤 null：同 parse_sse，`"usage": null` 不产生统计事件
            if let Some(usage) = json.get("usage").filter(|u| u.is_object()) {
                let prompt_tokens = usage
                    .get("prompt_tokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as u32;
                let cache_hit = read_cache_hit(usage, cache_hit_field);
                let output_tokens = usage
                    .get("completion_tokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as u32;
                events.push(StreamEvent::Usage {
                    input_tokens: prompt_tokens,
                    output_tokens,
                    cache_hit_tokens: cache_hit,
                });
            }
        }

        // Emit reasoning content (DeepSeek thinking mode)
        if !current_reasoning.is_empty() {
            let preview: String = current_reasoning.chars().take(80).collect();
            tracing::info!(
                "[SSE-Cancel] Reasoning captured ({} chars): {}...",
                current_reasoning.len(),
                preview
            );
            events.push(StreamEvent::Reasoning(std::mem::take(
                &mut current_reasoning,
            )));
        } else {
            tracing::info!("[SSE-Cancel] No reasoning_content in response");
        }

        // Emit remaining text
        if !current_text.is_empty() {
            let text = current_text.trim().to_string();
            if !text.is_empty() {
                tracing::debug!(
                    "[SSE] TextDelta ({} chars): {}...",
                    text.len(),
                    text.chars().take(80).collect::<String>()
                );
                events.push(StreamEvent::TextDelta(text));
            }
        }

        // Emit all tool calls (parameters fully accumulated, no intermediate state)
        for &idx in &tool_id_order {
            if let Some((ref id, ref name, ref args)) = tool_calls_map.get(&idx) {
                if !name.is_empty() {
                    let final_args = if args.is_empty() {
                        "{}".to_string()
                    } else {
                        args.clone()
                    };
                    tracing::debug!(
                        "[SSE] ToolUse: name={}, args_len={}, args_preview={}",
                        name,
                        final_args.len(),
                        final_args.chars().take(100).collect::<String>()
                    );
                    events.push(StreamEvent::ToolUse {
                        id: id.clone(),
                        name: name.clone(),
                        arguments: final_args,
                    });
                }
            }
        }

        events.push(StreamEvent::Done);
        let tool_use_count = events
            .iter()
            .filter(|e| matches!(e, StreamEvent::ToolUse { .. }))
            .count();
        tracing::debug!(
            "[SSE] parse_sse done: {} total events, {} ToolUse events",
            events.len(),
            tool_use_count
        );
        Ok(events)
    }

    /// Parse non-streaming JSON response (stream=false)
    ///
    /// Non-streaming response format:
    /// ```json
    /// {
    ///   "choices": [{
    ///     "message": {
    ///       "content": "...",
    ///       "reasoning_content": "...",
    ///       "tool_calls": [{"id": "...", "type": "function", "function": {"name": "...", "arguments": "..."}}]
    ///     }
    ///   }],
    ///   "usage": {"prompt_tokens": 0, "completion_tokens": 0}
    /// }
    /// ```
    pub(crate) fn parse_non_streaming(
        body: &str,
        cache_hit_field: &str,
    ) -> Result<Vec<StreamEvent>> {
        let mut events = Vec::new();
        let json: serde_json::Value = serde_json::from_str(body).map_err(|e| {
            crate::NuphusError::LLM(crate::LLMError::Other(format!(
                "Non-streaming response JSON parse failed: {}",
                e
            )))
        })?;

        // Check for API error
        if let Some(err) = json.get("error") {
            let msg = err
                .get("message")
                .and_then(|m| m.as_str())
                .unwrap_or("unknown error");
            return Err(crate::NuphusError::LLM(crate::LLMError::ApiError {
                status: 0,
                body: msg.to_string(),
            }));
        }

        // Extract content from choices[0].message
        if let Some(msg) = json.pointer("/choices/0/message") {
            // Text content
            if let Some(content) = msg.get("content").and_then(|c| c.as_str()) {
                if !content.is_empty() {
                    events.push(StreamEvent::TextDelta(content.to_string()));
                }
            }

            // Reasoning/thinking content (DeepSeek thinking mode)
            if let Some(reasoning) = msg.get("reasoning_content").and_then(|c| c.as_str()) {
                if !reasoning.is_empty() {
                    let preview: String = reasoning.chars().take(80).collect();
                    tracing::info!(
                        "[NonStream] Reasoning captured ({} chars): {}...",
                        reasoning.len(),
                        preview
                    );
                    events.push(StreamEvent::Reasoning(reasoning.to_string()));
                }
            }

            // Tool calls (full tool_calls, no fragmentation issues)
            if let Some(tool_calls) = msg.get("tool_calls").and_then(|t| t.as_array()) {
                for tc in tool_calls {
                    let id = tc
                        .get("id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("call_unknown");
                    let name = tc
                        .get("function")
                        .and_then(|f| f.get("name"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown");
                    let args = tc
                        .get("function")
                        .and_then(|f| f.get("arguments"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("{}");
                    events.push(StreamEvent::ToolUse {
                        id: id.to_string(),
                        name: name.to_string(),
                        arguments: args.to_string(),
                    });
                }
            }
        }

        // usage
        // 过滤 null：非流式响应同样可能带 `"usage": null`（网关转发重序列化）
        if let Some(usage) = json.get("usage").filter(|u| u.is_object()) {
            let prompt_tokens = usage
                .get("prompt_tokens")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as u32;
            let cache_hit = read_cache_hit(usage, cache_hit_field);
            let output_tokens = usage
                .get("completion_tokens")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as u32;
            events.push(StreamEvent::Usage {
                input_tokens: prompt_tokens,
                output_tokens,
                cache_hit_tokens: cache_hit,
            });
        }

        events.push(StreamEvent::Done);
        Ok(events)
    }
}

#[cfg(test)]
mod salvage_tests {
    //! 断流 salvage 测试：用真实 TCP 服务器模拟「SSE 流写到一半连接被掐断」
    //! （Content-Length 虚报后提前关连接 → reqwest 报 error decoding response body，
    //! 与生产日志中的错误路径一致）。
    use super::*;
    use crate::api::AssistantEvent;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn test_config(port: u16) -> ChatCompletionsConfig {
        ChatCompletionsConfig {
            name: "test".into(),
            provider_segment: String::new(), // 测试/直构：无段绑定
            api_key: "sk-test".into(),
            base_url: format!("http://127.0.0.1:{}", port),
            model: "test-model".into(),
            timeout_secs: 30,
            auth_header: "authorization".into(),
            auth_prefix: "Bearer ".into(),
            provider_kind: None,
            quirks: crate::config::provider::ProviderQuirks::default(),
            reasoning_effort: None,
        }
    }

    /// 启动一次性假服务器：接收请求后写出 SSE 半截流并立即断开。
    /// 返回 (port, 连接计数器)。
    async fn spawn_truncating_server(sse_payload: String) -> (u16, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits2 = hits.clone();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                hits2.fetch_add(1, AtomicOrdering::SeqCst);
                let payload = sse_payload.clone();
                tokio::spawn(async move {
                    // 读完请求头（不等 body，够真实即可）
                    let mut buf = [0u8; 8192];
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_secs(2),
                        sock.read(&mut buf),
                    )
                    .await;
                    // 虚报 Content-Length：写到一半直接断连，模拟传输被掐
                    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 999999\r\n\r\n";
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(payload.as_bytes()).await;
                    let _ = sock.flush().await;
                    // drop(sock) → 连接提前关闭，body 不完整
                });
                // 只服务一次（salvage 路径不应触发重试）
            }
        });
        (port, hits)
    }

    fn collect_events() -> (
        Arc<Mutex<Vec<AssistantEvent>>>,
        Box<dyn Fn(AssistantEvent) + Send>,
    ) {
        let events = Arc::new(Mutex::new(Vec::new()));
        let events2 = events.clone();
        let emitter: Box<dyn Fn(AssistantEvent) + Send> =
            Box::new(move |e| events2.lock().unwrap().push(e));
        (events, emitter)
    }

    /// 已有完整用例覆盖半截流（见 salvaging_partial_text_on_transport_break）。
    /// 这里补「**finish_reason 后上游不发 [DONE] 也不断连**」——生产里千问 3.8-max
    /// 正是这个形态：内容早已完整，Nuphus 却用 60s idle 判成「流卡死」→ 走断流
    /// salvage → 前端弹 `stream_truncated`、消息被标记为传输中断。
    ///
    /// 期望：宽限到期按**正常结束**收尾 —— Ok、MessageStop、文本完整、**没有**
    /// StreamTruncated / 不重试。
    #[tokio::test]
    async fn test_finish_reason_then_silent_upstream_ends_cleanly() {
        let text =
            "这是一次已经完整生成的回复，上游正常发送 finish_reason 后保持连接不再推送任何数据。";
        let payload = format!(
            "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{}\"}},\"finish_reason\":\"stop\"}}]}}\n\n",
            text
        );
        // 上游把整个流写完，然后**真正挂起**：不发 [DONE]、chunked 不终止、不断连。
        // 这正是中转网关（opencode-go 之类）的真实形态。
        let (port, hits) = spawn_server_hang_no_end(payload).await;

        let transport = ChatCompletionsTransport::new(test_config(port));
        let (events, emitter) = collect_events();
        let started = std::time::Instant::now();
        let result = transport
            .send_chat_request_streaming(request_body(), None, emitter)
            .await;
        let elapsed = started.elapsed();

        assert!(
            result.is_ok(),
            "clean end 应返回 Ok，实际: {:?}",
            result.err()
        );
        let events = events.lock().unwrap();
        let full_text: String = events
            .iter()
            .filter_map(|e| match e {
                AssistantEvent::TextDelta(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(full_text, text, "内容应完整保留");
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AssistantEvent::MessageStop)),
            "应以 MessageStop 正常收尾"
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, AssistantEvent::StreamTruncated { .. })),
            "内容完整的流不得标记为传输截断（前端不会看到假中断）"
        );
        assert_eq!(hits.load(AtomicOrdering::SeqCst), 1, "不得重试（重复生成）");
        // 关键：不得空等 idle 超时（60s）。协议事件一到就必须收敛。
        assert!(
            elapsed < std::time::Duration::from_secs(10),
            "不得空等 idle 超时，实际耗时 {:?}",
            elapsed
        );
    }

    /// `data: [DONE]` 到达后上游仍挂起不断连 → 必须立即收敛为正常结束。
    /// （`[DONE]` 位于行解析循环内，只 `break` 不跳标签会继续等下一个 chunk。）
    #[tokio::test]
    async fn test_done_sentinel_then_silent_upstream_ends_cleanly() {
        let text = "好的，这是完整回复。";
        let payload = format!(
            "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{}\"}}}}]}}\n\ndata: [DONE]\n\n",
            text
        );
        let (port, hits) = spawn_server_hang_no_end(payload).await;
        let transport = ChatCompletionsTransport::new(test_config(port));
        let (events, emitter) = collect_events();
        let started = std::time::Instant::now();
        let result = transport
            .send_chat_request_streaming(request_body(), None, emitter)
            .await;

        assert!(result.is_ok(), "应返回 Ok，实际: {:?}", result.err());
        let events = events.lock().unwrap();
        let full_text: String = events
            .iter()
            .filter_map(|e| match e {
                AssistantEvent::TextDelta(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(full_text, text);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AssistantEvent::MessageStop)),
            "应以 MessageStop 正常收尾"
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, AssistantEvent::StreamTruncated { .. })),
            "[DONE] 后挂起不得标记为传输截断"
        );
        assert_eq!(hits.load(AtomicOrdering::SeqCst), 1, "不得重试");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "[DONE] 一到必须立即收敛，不得空等 idle 超时"
        );
    }

    /// usage 是**独立于 finish_reason** 的最后一个块（文档：该 chunk choices 为空列表）。
    /// 上游把它单独发出后挂起 → 必须收到 usage 再收尾，token 统计不丢，
    /// 且不得退化成 60s 空等。
    #[tokio::test]
    async fn test_usage_frame_after_finish_reason_is_awaited_not_dropped() {
        let text = "这是回复正文。";
        let payload = format!(
            "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{}\"}},\"finish_reason\":\"stop\"}}]}}\n\n\
             data: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":42,\"completion_tokens\":87}}}}\n\n",
            text
        );
        // 写完 content+finish_reason+usage 后挂起：不发 [DONE]、不终止 chunked、不断连
        let (port, hits) = spawn_server_hang_no_end(payload).await;
        let transport = ChatCompletionsTransport::new(test_config(port));
        let (events, emitter) = collect_events();
        let started = std::time::Instant::now();
        let result = transport
            .send_chat_request_streaming(request_body(), None, emitter)
            .await;

        assert!(result.is_ok(), "应返回 Ok，实际: {:?}", result.err());
        let events = events.lock().unwrap();
        let full_text: String = events
            .iter()
            .filter_map(|e| match e {
                AssistantEvent::TextDelta(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(full_text, text, "与 finish_reason 同 chunk 的正文必须保留");
        assert!(
            events.iter().any(|e| matches!(
                e,
                AssistantEvent::Usage {
                    input_tokens: 42,
                    output_tokens: 87,
                    ..
                }
            )),
            "独立成帧的 usage 必须被收到，不能丢 token 统计"
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AssistantEvent::MessageStop)),
            "应以 MessageStop 正常收尾"
        );
        assert_eq!(hits.load(AtomicOrdering::SeqCst), 1, "不得重试");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "收到 usage 应立即收尾，不得空等，实际 {:?}",
            started.elapsed()
        );
    }

    /// finish_reason 之后上游**既不发 usage 也不断连**：内容已完整，
    /// 由 USAGE_GRACE 短容差兜底收敛 —— 不得伪装成断流、不得重试。
    #[tokio::test]
    async fn test_no_usage_frame_after_finish_reason_still_ends_clean() {
        let text = "只有正文，没有 usage 尾帧。";
        let payload = format!(
            "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{}\"}},\"finish_reason\":\"stop\"}}]}}\n\n",
            text
        );
        let (port, hits) = spawn_server_hang_no_end(payload).await;
        let transport = ChatCompletionsTransport::new(test_config(port));
        let (events, emitter) = collect_events();
        let result = transport
            .send_chat_request_streaming(request_body(), None, emitter)
            .await;

        assert!(
            result.is_ok(),
            "内容完整时不得因缺 usage 就报错，实际: {:?}",
            result.err()
        );
        let events = events.lock().unwrap();
        let full_text: String = events
            .iter()
            .filter_map(|e| match e {
                AssistantEvent::TextDelta(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(full_text, text, "正文必须完整保留");
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, AssistantEvent::StreamTruncated { .. })),
            "不得标记为传输截断"
        );
        assert_eq!(hits.load(AtomicOrdering::SeqCst), 1, "不得重试");
    }

    /// 无 `finish_reason` 的上游静默 = 真实中断：idle 超时后进入 salvage。
    /// 新判据「有内容就保」：短文本（<100 字符）也必须被保留 —— 原判据
    /// `text_len >= 100` 会把这种合法短回复整体丢弃、返回零内容。
    #[tokio::test]
    async fn test_interrupted_short_text_is_salvaged_not_dropped() {
        let short = "好的。";
        assert!(
            short.chars().count() < 100,
            "本用例专测原 100 阈值丢弃的短回复"
        );
        let payload = format!(
            "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{}\"}}}}]}}\n\n",
            short
        );
        let (port, _hits) = spawn_server_hang_no_end(payload).await;
        let transport = ChatCompletionsTransport::new(test_config(port));
        let (events, emitter) = collect_events();
        let result = transport
            .send_chat_request_streaming(request_body(), None, emitter)
            .await;

        assert!(
            result.is_ok(),
            "有内容的断流必须 salvage 成功，不能因内容少就丢弃；实际: {:?}",
            result.err()
        );
        let events = events.lock().unwrap();
        let full_text: String = events
            .iter()
            .filter_map(|e| match e {
                AssistantEvent::TextDelta(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(full_text, short, "短文本必须原样保留，不得被 100 阈值丢弃");
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AssistantEvent::StreamTruncated { .. })),
            "真实中断仍须标记截断（前端可感知）"
        );
    }

    /// 零内容的中断：什么都没收到 → 重试而非伪装成功。
    ///
    /// 注意：必须用「有字节但无 content」的 SSE 帧。若 payload 为空字符串，
    /// chunked 编码会写成 `0\r\n\r\n`——那恰好是 chunked 的**合法终止块**，
    /// reqwest 会视为 body 正常结束（Ok(None)），根本测不到中断。
    #[tokio::test]
    async fn test_interrupted_with_zero_content_retries() {
        let payload = "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n";
        let (port, _hits) = spawn_server_hang_no_end(payload.to_string()).await;
        let transport = ChatCompletionsTransport::new(test_config(port));
        let (events, emitter) = collect_events();
        let result = transport
            .send_chat_request_streaming(request_body(), None, emitter)
            .await;

        assert!(
            result.is_err(),
            "零产出必须报错，不得伪装成功（不能把空响应当成功交付）"
        );
        // 注：helper 为一次性 listener，重试的第 2..N 次连接无人 accept，
        // 故 hits 恒为 1。这里只钉「不得成功」这一契约，重试次数由
        // MAX_STREAM_ATTEMPTS 与上方的 retry 逻辑覆盖。
        let events = events.lock().unwrap();
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, AssistantEvent::MessageStop)),
            "零产出不得发 MessageStop"
        );
    }

    /// 内容级静默的提示文案：普通用户措辞（「上游模型」而非 provider/网关），
    /// 且必须显式说明「连接保持中，仍在等待」——这是等待提示，不是故障警报。
    #[test]
    fn content_stall_notice_uses_plain_language() {
        let notice = content_stall_notice(Duration::from_secs(60));
        assert!(
            notice.contains("上游模型"),
            "必须用普通用户能看懂的「上游模型」措辞: {notice}"
        );
        assert!(
            notice.contains("60 秒无内容输出"),
            "必须报告无内容时长: {notice}"
        );
        assert!(
            notice.contains("连接保持中") && notice.contains("仍在等待"),
            "必须说明连接未断、仍在等待，避免被误判为卡死: {notice}"
        );
    }

    /// 展示截断不得切坏 UTF-8：`&s[..n]` 落在多字节字符中间会 panic。
    /// 线上事故（2026-10-11）：上游 429 中文错误体，`[..500]` 切在「或」字
    /// 中间（bytes 499..502）→ task panic → send_message_cmd IPC 失败。
    #[test]
    fn truncate_display_never_splits_utf8() {
        // 构造字节边界必定落点在汉字中间的中文串：>500 字节、且第 500 字节不是边界。
        let mut zh =
            String::from("{\"code\":14003,\"msg\":\"too many requests\",\"displayMsg\":{\"zh\":\"");
        while zh.len() < 600 {
            zh.push('或'); // 3 字节字符，把 500 钉进字符内部
        }
        zh.push_str("\"}");
        assert!(zh.len() > 500);
        assert!(!zh.is_char_boundary(500), "用例前提：500 必须落在字符中间");

        let cut = truncate_display(&zh, 500);
        assert!(
            cut.len() < 500 + 3,
            "截断结果不得越过字符边界: len={}",
            cut.len()
        );
        assert!(zh.starts_with(cut), "截断必须是原串前缀");
        assert!(zh.is_char_boundary(cut.len()), "切口必须是字符边界");
        // 短串 / 边界正好：原样返回
        assert_eq!(truncate_display("短错误", 500), "短错误");
    }

    /// 事故本体重放：流式请求收到 **429 + 长中文错误体**，必须正常收敛为
    /// ApiError（含前缀 body），而不是在截断处 panic 把 IPC 打挂。
    #[tokio::test]
    async fn http_error_with_chinese_body_does_not_panic() {
        // 形态对齐线上负载：智谱风格 displayMsg 多语言错误 JSON，>500 字节。
        let body = "{\"code\":14003,\"msg\":\"too many requests\",\"requestId\":\"df46c7db\",\
\"retry_policy\":{\"retry\":true},\"displayMsg\":{\"en\":\"Too many requests. Please retry later.\",\
\"zh\":\"请求过于频繁，请稍后重试。请求过于频繁，请稍后重试。请求过于频繁，请稍后重试。\
请求过于频繁，请稍后重试。请求过于频繁，请稍后重试。请求过于频繁，请稍后重试。\",\
\"zh-hant\":\"請求過於頻繁，請稍後重試。\"}}";
        let (port, _hits) = spawn_status_body_server("HTTP/1.1 429 Too Many Requests", body).await;

        let transport = ChatCompletionsTransport::new(test_config(port));
        let (events, emitter) = collect_events();
        let result = transport
            .send_chat_request_streaming(request_body(), None, emitter)
            .await;

        match result {
            Err(crate::NuphusError::LLM(crate::LLMError::ApiError { status, body })) => {
                assert_eq!(status, 429, "应透出上游状态码");
                assert!(!body.is_empty(), "错误体应保留可诊断内容");
                assert!(
                    body.starts_with("{\"code\":14003"),
                    "body 应保留原始 JSON 前缀: {body}"
                );
                assert!(
                    body.len() < 500 + 4,
                    "body 截断必须落在字符边界上: len={}",
                    body.len()
                );
            }
            other => panic!("429 应收敛为 ApiError，实际: {other:?}"),
        }
        // 不得产生任何流式内容事件（错误路径）
        let events = events.lock().unwrap();
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, AssistantEvent::TextDelta(_))),
            "429 错误不得产出内容"
        );
    }

    /// 一次性假服务器：直接返回指定状态行 + body（Content-Length 精确，无 chunked）。
    async fn spawn_status_body_server(status_line: &str, body: &str) -> (u16, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits2 = hits.clone();
        let status_line = status_line.to_string();
        let body = body.to_string();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                hits2.fetch_add(1, AtomicOrdering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0u8; 8192];
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_secs(2),
                        sock.read(&mut buf),
                    )
                    .await;
                    let head = format!(
                        "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(body.as_bytes()).await;
                    let _ = sock.flush().await;
                });
            }
        });
        (port, hits)
    }

    /// 心跳保活下的内容级静默：上游只发 SSE 注释帧（`: keep-alive`，解析层
    /// 静默丢弃）拖延时间，**一个内容块都不发**——字节在走，60s idle 被
    /// 反复重置（线上事故：19 分钟无内容也不触发）。期望：
    /// 内容时钟独立计时，到点向前端推送「上游模型 N 秒无内容输出」，
    /// 并按重复间隔持续提醒；不误发 TextDelta、不中断流。
    #[tokio::test]
    async fn heartbeat_only_stream_warns_content_stall() {
        // 每 300ms 一个心跳帧，共发 10 个（约 3s）后关闭连接。
        let (port, _hits) = spawn_heartbeat_server(10, 300).await;
        let transport = ChatCompletionsTransport::new(test_config(port))
            .with_content_stall_warn(Duration::from_millis(700));
        let (events, emitter) = collect_events();

        // 整体 10s 上限：即便断言写错也必须是「失败」而不是「挂住」。
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            transport.send_chat_request_streaming(request_body(), None, emitter),
        )
        .await
        .expect("heartbeat stream must terminate (server closes) — test would hang");

        // 对端最终关闭连接 = 协议允许的正常结束点。
        assert!(result.is_ok(), "clean close 应 Ok: {:?}", result.err());
        let events = events.lock().unwrap();

        let stall_notices: Vec<&String> = events
            .iter()
            .filter_map(|e| match e {
                AssistantEvent::ConnectionStatus(m) if m.contains("上游模型") => Some(m),
                _ => None,
            })
            .collect();
        assert!(
            stall_notices.len() >= 2,
            "内容静默须至少告警两次（首次 + 一次重复），实际 {} 次: {:?}",
            stall_notices.len(),
            stall_notices
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, AssistantEvent::TextDelta(_))),
            "纯心跳流不得产生任何内容事件"
        );
    }

    /// 启动一次性假服务器：只发 SSE **注释帧**（`: keep-alive`）保活——
    /// 对 SSE 解析层是空行（`data:` 前缀都没有），一个内容帧都不发。
    /// `rounds × interval_ms` 后以 chunked 终止块**干净关闭**（正常结束点），
    /// 避免非干净断连把测试拖进重试路径。
    async fn spawn_heartbeat_server(rounds: usize, interval_ms: u64) -> (u16, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits2 = hits.clone();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                hits2.fetch_add(1, AtomicOrdering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0u8; 8192];
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_secs(2),
                        sock.read(&mut buf),
                    )
                    .await;
                    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n";
                    let _ = sock.write_all(head.as_bytes()).await;
                    for _ in 0..rounds {
                        tokio::time::sleep(std::time::Duration::from_millis(interval_ms)).await;
                        // SSE 注释帧：以 ':' 开头，协议规定忽略；且不带 data: 前缀，
                        // 解析层 continue——客户端收到字节（重置 idle 计时器）但零内容。
                        let frame = ": keep-alive\n\n";
                        let chunk = format!("{:x}\r\n{}\r\n", frame.len(), frame);
                        let _ = sock.write_all(chunk.as_bytes()).await;
                        let _ = sock.flush().await;
                    }
                    // chunked 合法终止块 → 客户端 Ok(None) = Clean 结束点
                    // （非干净断连会走读错误 → 零内容重试路径，把测试拖超时）
                    let _ = sock.write_all(b"0\r\n\r\n").await;
                    let _ = sock.flush().await;
                    drop(sock);
                });
            }
        });
        (port, hits)
    }

    /// 启动一次性假服务器：写完整 SSE 流后**真正挂起**——body 用 chunked 编码
    /// 但**不写终止块**，也不关闭连接。
    ///
    /// 为什么必须这样：若用 `Content-Length: N`，reqwest 读到 N 字节即认为
    /// body 读完并返回 `Ok(None)`，读循环会走「对端关闭」的 Clean 路径——
    /// 那样**根本测不到「上游发完内容不断连」**（中转网关的真实形态），
    /// 只是一次假绿。chunked 无终止块下，body 永不结束，读循环只能依赖
    /// idle 超时或协议事件才能退出。
    async fn spawn_server_hang_no_end(sse_payload: String) -> (u16, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits2 = hits.clone();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                hits2.fetch_add(1, AtomicOrdering::SeqCst);
                let payload = sse_payload.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 8192];
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_secs(2),
                        sock.read(&mut buf),
                    )
                    .await;
                    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n";
                    let _ = sock.write_all(head.as_bytes()).await;
                    // chunked: <hex len>\r\n<data>\r\n —— 只写数据块，不写 0\r\n\r\n 终止块
                    let body = format!("{:x}\r\n{}\r\n", payload.len(), payload);
                    let _ = sock.write_all(body.as_bytes()).await;
                    let _ = sock.flush().await;
                    // 挂着：既不发 data: [DONE]，也不终止 chunked，也不关连接。
                    // 直到测试进程退出前，客户端永远读不到 body 终点。
                    tokio::time::sleep(std::time::Duration::from_secs(120)).await;
                });
            }
        });
        (port, hits)
    }

    fn request_body() -> serde_json::Value {
        serde_json::json!({
            "model": "test-model",
            "stream": true,
            "messages": [{"role": "user", "content": "hi"}]
        })
    }

    /// 长文本（≥100 字符）半截流 → 应 salvage：Ok + 原文保留 + 截断标记 + MessageStop，不重试
    #[tokio::test]
    async fn test_salvage_partial_text_on_transport_break() {
        let long_text = "这是一段足够长的流式输出文本，用来模拟 ExecAgent 长时间生成后连接被中间链路掐断的场景。这是一段足够长的流式输出文本，用来模拟 ExecAgent 长时间生成后连接被中间链路掐断的场景。补足一百字符。";
        assert!(long_text.chars().count() >= 100);
        let payload = format!(
            "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{}\"}}}}]}}\n\n",
            long_text
        );
        let (port, hits) = spawn_truncating_server(payload).await;
        let transport = ChatCompletionsTransport::new(test_config(port));
        let (events, emitter) = collect_events();

        let result = transport
            .send_chat_request_streaming(request_body(), None, emitter)
            .await;

        assert!(
            result.is_ok(),
            "salvage 应返回 Ok，实际: {:?}",
            result.err()
        );
        let events = events.lock().unwrap();
        let full_text: String = events
            .iter()
            .filter_map(|e| match e {
                AssistantEvent::TextDelta(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            full_text.contains(long_text),
            "已收文本应保留: {}",
            full_text
        );
        assert!(
            !full_text.contains("传输中断被截断"),
            "截断标记不得嵌入文本内容: {}",
            full_text
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AssistantEvent::StreamTruncated { .. })),
            "应以 StreamTruncated 信号标记截断（不落文本）"
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AssistantEvent::MessageStop)),
            "应以 MessageStop 正常收尾"
        );
        assert_eq!(
            hits.load(AtomicOrdering::SeqCst),
            1,
            "salvage 不应触发重试（重复生成）"
        );
    }

    /// 完整工具调用 salvage + 截断 JSON 的不完整调用被丢弃
    #[tokio::test]
    async fn test_salvage_complete_tool_call_and_drop_incomplete() {
        // index 0：完整工具调用（args 为合法 JSON，一次性到达）
        // index 1：arguments 字符串写到一半断流（JSON 不完整，不可执行）
        let mut payload = String::new();
        payload.push_str(r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"web_search","arguments":"{\"query\":\"rust async\"}"}}]}}]}"#);
        payload.push_str("\n\n");
        payload.push_str(r#"data: {"choices":[{"delta":{"tool_calls":[{"index":1,"id":"call_2","function":{"name":"web_search","arguments":"{\"query\":\"abc"}}]}}]}"#);
        payload.push_str("\n\n");
        let (port, _) = spawn_truncating_server(payload).await;
        let transport = ChatCompletionsTransport::new(test_config(port));
        let (events, emitter) = collect_events();

        let result = transport
            .send_chat_request_streaming(request_body(), None, emitter)
            .await;

        assert!(
            result.is_ok(),
            "salvage 应返回 Ok，实际: {:?}",
            result.err()
        );
        let events = events.lock().unwrap();
        let tool_uses: Vec<&AssistantEvent> = events
            .iter()
            .filter(|e| matches!(e, AssistantEvent::ToolUse { .. }))
            .collect();
        assert_eq!(tool_uses.len(), 1, "只有完整的工具调用可被 salvage");
        match tool_uses[0] {
            AssistantEvent::ToolUse { id, name, input } => {
                assert_eq!(id, "call_1");
                assert_eq!(name, "web_search");
                let parsed: serde_json::Value = serde_json::from_str(input).unwrap();
                assert_eq!(parsed["query"], "rust async");
            }
            _ => unreachable!(),
        }
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AssistantEvent::MessageStop)),
            "应以 MessageStop 正常收尾"
        );
    }

    /// 启动一次性假服务器：正常响应，但把 SSE 字节按 `drip` 逐段 flush 写出
    /// （制造跨分片的多字节字符）。注意 TCP 仍可能合并相邻小片，故这不是确定性
    /// 复现手段——确定性护栏是 `sse_byte_buffer_*` 字节级单测。
    async fn spawn_drip_server(payload: Vec<u8>, drip: usize) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 8192];
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_secs(2),
                        sock.read(&mut buf),
                    )
                    .await;
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n",
                        payload.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    for piece in payload.chunks(drip.max(1)) {
                        if sock.write_all(piece).await.is_err() {
                            break;
                        }
                        let _ = sock.flush().await;
                        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
                    }
                    // 保持连接片刻，确保客户端读完响应体
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                });
            }
        });
        port
    }

    /// 传输分片切开的汉字不得变成替换字符（`那` = E9 82 A3 分三片到达）
    #[test]
    fn sse_byte_buffer_keeps_multibyte_char_split_across_chunks() {
        let mut buf = SseByteBuffer::new();
        let mut lines: Vec<String> = Vec::new();
        lines.extend(buf.feed(b"data: {\"choices\":[{\"delta\":{\"content\":\"\xe9"));
        lines.extend(buf.feed(b"\x82"));
        lines.extend(buf.feed(b"\xa3\"}}]}\r\ndata: [DONE]\r\n"));

        assert_eq!(lines.len(), 2, "只应解析出两条完整行: {lines:?}");
        assert!(
            lines[0].contains('那'),
            "被切开的多字节字符必须完整还原: {:?}",
            lines[0]
        );
        assert!(
            !lines[0].contains('\u{fffd}'),
            "不得出现替换字符: {:?}",
            lines[0]
        );
        assert_eq!(lines[1].trim(), "data: [DONE]");
    }

    /// 一个分片含多行 / CRLF / 跨分片行尾：按字节判定行边界，空白交给调用方 trim
    #[test]
    fn sse_byte_buffer_handles_multi_line_chunk_and_crlf() {
        let mut buf = SseByteBuffer::new();
        let first = buf.feed(b"data: one\r\ndata: two\r\ndata: th");
        assert_eq!(first.len(), 2, "未完成行不得产出: {first:?}");
        assert_eq!(first[0].trim(), "data: one");
        assert_eq!(first[1].trim(), "data: two");

        let rest = buf.feed(b"ree\r\n");
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].trim(), "data: three");
    }

    /// 完整行本身非法 UTF-8：跳过该行、不产出替换字符，且不影响后续行
    #[test]
    fn sse_byte_buffer_skips_invalid_utf8_line_without_replacement() {
        let mut buf = SseByteBuffer::new();
        let lines = buf.feed(b"data: \xff\xfe\n\ndata: ok\n");

        assert_eq!(lines.len(), 2, "非法行被丢弃，其余行照常产出: {lines:?}");
        assert!(
            !lines.iter().any(|l| l.contains('\u{fffd}')),
            "非法字节不得被替换字符顶替: {lines:?}"
        );
        assert_eq!(lines[0].trim(), "");
        assert_eq!(lines[1].trim(), "data: ok");
    }

    /// 端到端：慢速分片投递的中文流式内容必须完整无损（真实 reqwest 流式路径）
    #[tokio::test]
    async fn test_streaming_multibyte_text_survives_chunked_delivery() {
        let text = "那么说明这是一段中文流式输出";
        let payload = format!(
            "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{}\"}}}}]}}\n\ndata: [DONE]\n\n",
            text
        )
        .into_bytes();
        let port = spawn_drip_server(payload, 3).await;
        let transport = ChatCompletionsTransport::new(test_config(port));
        let (events, emitter) = collect_events();

        let result = transport
            .send_chat_request_streaming(request_body(), None, emitter)
            .await;
        assert!(result.is_ok(), "应正常收尾: {:?}", result.err());

        let events = events.lock().unwrap();
        let full_text: String = events
            .iter()
            .filter_map(|e| match e {
                AssistantEvent::TextDelta(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(full_text, text, "分片投递不得损坏多字节字符");
        assert!(!full_text.contains('\u{fffd}'));
    }
}

/// issue #9 RC1 的**最终报文**护栏。
///
/// llama.cpp 的 Jinja 模板硬检查 `System message must be at the beginning`——只要发出去的
/// 报文里存在 **index ≥ 1 的 system 消息**就必然确定性 HTTP 500（云端各家模板会静默合并多条
/// system，所以只在本地后端暴露）。
///
/// 这里直接断言真实构造出的请求体，**不需要部署任何本地模型**：该判定是报文形状属性，
/// 与模型行为无关。提炼后会话内会留一条 System（摘要），叠加传输层前置的系统提示词，
/// 修复前本报文是 [system(主提示), system(摘要), user…] → 本测试会失败。
#[cfg(test)]
mod wire_shape_tests {
    use super::*;

    fn reported(cap: u32) -> Option<crate::config::OutputBudget> {
        Some(crate::config::OutputBudget {
            cap,
            user_explicit: false,
        })
    }

    fn user(cap: u32) -> Option<crate::config::OutputBudget> {
        Some(crate::config::OutputBudget {
            cap,
            user_explicit: true,
        })
    }

    /// Regression pin for the opencode-go 400: a catalog-reported 943,718 cap
    /// must not be sent verbatim as the per-request output budget (it left only
    /// 104,858 input tokens and failed at ~103.58K context).
    #[test]
    fn reported_cap_is_capped_to_safe_request_budget() {
        assert_eq!(
            ChatCompletionsTransport::effective_max_tokens(
                reported(943_718),
                Some(0),
                Some(1_048_576),
                "deepseek-v4.1-flash",
            ),
            Some(65_536),
            "auto-discovered max_output_tokens is a capability, not a request budget"
        );
        // Small reported caps are preserved.
        assert_eq!(
            ChatCompletionsTransport::effective_max_tokens(
                reported(8_192),
                Some(0),
                Some(1_048_576),
                "m",
            ),
            Some(8_192),
        );
        // Without hint/window the auto cap still applies.
        assert_eq!(
            ChatCompletionsTransport::effective_max_tokens(reported(943_718), None, None, "m",),
            Some(65_536),
        );
    }

    #[test]
    fn chat_max_tokens_clamps_to_window_remainder() {
        // 1,048,576 - 990,000 - 8,192 = 50,384 < 65,536 auto cap.
        assert_eq!(
            ChatCompletionsTransport::effective_max_tokens(
                reported(943_718),
                Some(990_000),
                Some(1_048_576),
                "m",
            ),
            Some(50_384),
        );
        // Explicit user max_tokens is preserved at a fresh session...
        assert_eq!(
            ChatCompletionsTransport::effective_max_tokens(
                user(943_718),
                Some(0),
                Some(1_048_576),
                "m",
            ),
            Some(943_718),
        );
        // ...but still clamped when the window gets tight
        // 1,000,000 - 103,577 - 8,192 = 888,231.
        assert_eq!(
            ChatCompletionsTransport::effective_max_tokens(
                user(943_718),
                Some(103_577),
                Some(1_000_000),
                "m",
            ),
            Some(888_231),
        );
        // Never zero the budget: floor applies when the window is full.
        assert_eq!(
            ChatCompletionsTransport::effective_max_tokens(
                reported(65_536),
                Some(1_048_576),
                Some(1_048_576),
                "m",
            ),
            Some(256),
        );
        // No configured/reported budget -> keep omitting max_tokens.
        assert_eq!(
            ChatCompletionsTransport::effective_max_tokens(None, Some(1_000), Some(200_000), "m"),
            None
        );
    }

    #[test]
    fn declared_budget_field_and_forbidden_fields_are_applied() {
        let mut cfg = config();
        cfg.quirks.max_tokens_field = crate::config::provider::MaxTokensField::MaxCompletionTokens;
        cfg.quirks.forbidden_request_fields = &["temperature"];
        let transport = ChatCompletionsTransport::new(cfg);
        let mut request = crate::api::MessageRequest::new("model", vec![]);
        request.max_tokens = Some(123);
        request.temperature = Some(0.3);
        let body = transport.build_request_body(&request);
        assert_eq!(body["max_completion_tokens"], 123);
        assert!(body.get("max_tokens").is_none());
        assert!(body.get("temperature").is_none());
    }

    fn config() -> ChatCompletionsConfig {
        ChatCompletionsConfig {
            name: "wire-shape".into(),
            provider_segment: String::new(), // 测试/直构：无段绑定
            api_key: "sk-test".into(),
            base_url: "http://127.0.0.1:1".into(),
            model: "test-model".into(),
            timeout_secs: 30,
            auth_header: "authorization".into(),
            auth_prefix: "Bearer ".into(),
            provider_kind: None,
            quirks: crate::config::provider::ProviderQuirks::default(),
            reasoning_effort: None,
        }
    }

    #[test]
    fn request_body_keeps_system_only_at_index_zero() {
        let transport = ChatCompletionsTransport::new(config());

        // 复刻 issue #9 的会话状态：提炼后仅剩摘要，随后跟一条真实用户消息
        let mut session = crate::session::Session::new();
        session.push_user("earlier question".to_string());
        session.replace_with_distill("DISTILLED-SUMMARY-TEXT");
        session.push_user("next question".to_string());

        let request = crate::api::MessageRequest::new("test-model", session.to_api_messages(false))
            .with_merged_system("MERGED-SYSTEM-PROMPT");

        let body = transport.build_request_body(&request);
        let msgs = body["messages"].as_array().expect("messages 应为数组");

        // 真系统提示词在首位（传输层前置）
        assert_eq!(msgs[0]["role"], "system", "系统提示词应在 index 0");
        // llama.cpp 的前置条件：其后不得再出现 system
        for (i, m) in msgs.iter().enumerate().skip(1) {
            assert_ne!(
                m["role"], "system",
                "index {i} 出现 system 消息 → llama.cpp 模板必报 500（issue #9 RC1 回归）"
            );
        }
        // 摘要内容必须真的送达（Anthropic 适配器曾把它替换成占位串）
        let serialized = serde_json::to_string(&body).unwrap();
        assert!(
            serialized.contains("DISTILLED-SUMMARY-TEXT"),
            "摘要内容必须在报文里，而不是被占位串替换"
        );
    }

    /// 旧分支（Exec / Workflow agent 走 `with_system`，没有 merged_system）同样必须满足
    /// 「system 只在 index 0」。这两条链路是 issue #9 场景的另一半：强制 refine 也可能发生
    /// 在 workflow agent 上，且安全警告 / 分裂锚点是另一类会话内 System 注入源。
    #[test]
    fn request_body_legacy_system_path_keeps_system_only_at_index_zero() {
        let transport = ChatCompletionsTransport::new(config());

        let mut session = crate::session::Session::new();
        session.push_system("SAFETY-NOTE-TEXT".to_string());
        session.push_user("question".to_string());

        let request = crate::api::MessageRequest::new("test-model", session.to_api_messages(false))
            .with_system("BASE-SYSTEM-PROMPT");

        let body = transport.build_request_body(&request);
        let msgs = body["messages"].as_array().expect("messages 应为数组");

        assert_eq!(
            msgs[0]["content"], "BASE-SYSTEM-PROMPT",
            "系统提示词应在 index 0"
        );
        for (i, m) in msgs.iter().enumerate().skip(1) {
            assert_ne!(
                m["role"], "system",
                "index {i} 出现 system 消息 → llama.cpp 模板必报 500"
            );
        }
        let serialized = serde_json::to_string(&body).unwrap();
        assert!(
            serialized.contains("SAFETY-NOTE-TEXT"),
            "会话内安全警告内容必须送达（不得被丢弃）"
        );
    }

    /// StepFun 缓存命中字段接线 + 线型解析（2026-11-03「主对话缓存命中恒 0%」根因）：
    /// 官方 usage 形态是顶层 `cached_tokens`，不在 OpenAI 标准位
    /// `prompt_tokens_details.cached_tokens`。字段从内置注册表现场取（不写字面量）——
    /// 谁把 stepfun 的 cache_hit_field 改回 ""，这个测试直接红。
    #[test]
    fn stepfun_cached_tokens_is_parsed_as_cache_hit() {
        let field = crate::config::registry::ProviderRegistry::builtin()
            .get("stepfun")
            .expect("stepfun 应在内置注册表")
            .quirks()
            .cache_hit_field;
        assert_eq!(
            field, "cached_tokens",
            "StepFun 缓存命中字段必须指向 usage.cached_tokens（留空=标准位兜底=恒 0）"
        );

        // 复刻 StepFun 流式收尾：内容帧 → finish 帧 → usage 尾帧（choices 为空数组）
        let body = concat!(
            "data: {\"id\":\"x\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hi\"},\"finish_reason\":null}]}\n",
            "data: {\"id\":\"x\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n",
            "data: {\"id\":\"x\",\"choices\":[],\"usage\":{\"prompt_tokens\":591,\"completion_tokens\":120,\"total_tokens\":711,\"cached_tokens\":512}}\n",
            "data: [DONE]\n",
        );
        let events = ChatCompletionsTransport::parse_sse(body, field).expect("parse_sse 应成功");
        let usage = events
            .iter()
            .find_map(|e| match e {
                StreamEvent::Usage {
                    input_tokens,
                    output_tokens,
                    cache_hit_tokens,
                } => Some((*input_tokens, *output_tokens, *cache_hit_tokens)),
                _ => None,
            })
            .expect("应产出 Usage 事件");
        assert_eq!(
            usage,
            (591, 120, 512),
            "StepFun cached_tokens 必须进 cache_hit_tokens"
        );
    }

    /// 对照：OpenAI 标准位字段不受影响（留空字段时仍走 prompt_tokens_details 兜底）。
    #[test]
    fn openai_standard_cached_tokens_still_parses_with_empty_field() {
        let body = concat!(
            "data: {\"id\":\"x\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n",
            "data: {\"id\":\"x\",\"choices\":[],\"usage\":{\"prompt_tokens\":1000,\"completion_tokens\":50,\"prompt_tokens_details\":{\"cached_tokens\":800}}}\n",
            "data: [DONE]\n",
        );
        let events = ChatCompletionsTransport::parse_sse(body, "").expect("parse_sse 应成功");
        let cache_hit = events
            .iter()
            .find_map(|e| match e {
                StreamEvent::Usage {
                    cache_hit_tokens, ..
                } => Some(*cache_hit_tokens),
                _ => None,
            })
            .expect("应产出 Usage 事件");
        assert_eq!(cache_hit, 800);
    }
}
