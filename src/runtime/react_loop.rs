//! react_loop — ReAct main loop (moved from agent::ReactAgent into Runtime)
//!
//! ReactAgent::run()'s ~630 line loop body is inlined here;
//! Runtime truly owns the execution loop, ReactAgent degrades to a pure state container.

use super::tool_lifecycle::ToolEndGuard;
use super::RunKind;
use crate::agent::events::NuphusEvent;
use crate::agent::prompt;
use crate::agent::reminders::{ReminderCategory, ReminderPriority};
use crate::runtime::protection::{ProtectionAlert, ProtectionGuard};
use crate::workflow::compiler::Compiler;
use crate::{session::ContentBlock, ExecutionStep, StepStatus};

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

// ══════════════════════════════════════════════════════════════════════════
// 轮中增量快照持久化
// ══════════════════════════════════════════════════════════════════════════
//
// 事故背景（0.3.1「执行中崩溃 + 吞两个对话」）：会话消息体只在进程内存，落盘
// 仅任务完成后 flush_active_mirror——执行中崩溃（panic / webview 崩 / OOM /
// 强杀）= 内存态全丢、DB 零痕迹。本机制在 ReAct 循环内周期性把当前会话完整
// 快照写入 sessions.snapshot 列，崩溃最多丢失「当前迭代」的增量而非整个对话。
//
// 死锁安全：执行期间 agent 被 take() 出 runtime ctx（process.rs），runtime 锁
// 只在任务开始/完成短暂持有——循环内 flush 只拿 DB 连接，不获取任何 state 锁。

// 工具调用生命周期守卫（ToolEndGuard）：实现见 runtime/tool_lifecycle.rs，
// 与 workflow_agent 共用。早退路径的 Start/End 配对由它的 Drop 兜底。

/// 轮中快照落盘判定（纯函数）：迭代数达 10 的倍数，或距上次落盘 ≥ 30 秒。
///
/// 与 IO 分离便于单测——测试不需要真跑满 30 秒。
/// iteration 0 亦命中倍数条件：恰好为「进入循环前的首刷失败」提供即时重试。
fn should_flush(iteration: usize, elapsed: Duration) -> bool {
    iteration % 10 == 0 || elapsed >= Duration::from_secs(30)
}

/// best-effort 落盘核心：序列化失败与写盘失败同一语义——只 warn，绝不 panic/中断。
///
/// 与 Shelf::write_mirror（src-tauri/src/commands/process/shelf.rs）同构，但
/// **不做 prune**：快照保留策略只由完成路径 flush_active_mirror 做。
/// 泛型序列化入口使「序列化失败路径不 panic」可用强制失败的 Serialize 替身
/// 直接单测——Session 全为纯数据（String/整数/布尔），正常输入永不触发失败。
fn write_snapshot_best_effort<T: serde::Serialize>(id: &str, mode: &str, value: &T) {
    match serde_json::to_string(value) {
        Ok(json) => {
            if let Err(e) = crate::store::session::upsert_snapshot(id, mode, &json) {
                tracing::warn!("[Snapshot] 写快照失败 id={id}: {e}");
            }
        }
        Err(e) => tracing::warn!("[Snapshot] 序列化快照失败 id={id}: {e}"),
    }
}

impl super::Runtime {
    pub(super) async fn react_loop(
        &mut self,
        input: &str,
        images: &Option<Vec<String>>,
        cancel_flag: &AtomicBool,
        resume: bool,
        kind: RunKind,
    ) -> crate::Result<crate::AgentOutput> {
        tracing::info!(
            "Agent starting task: {} (resume={}, kind={:?})",
            input,
            resume,
            kind
        );

        if let Some(factory) = &self.agent.client_factory {
            let registry = factory.registry()?;
            let supports_vision = crate::config::resolve_capability(
                &registry,
                Some(&self.agent.config.provider),
                &self.agent.config.model,
                |model| model.supports_vision,
                false,
            );
            let vision_model = if !registry.capabilities.vision.is_empty() {
                Some(registry.capabilities.vision.clone())
            } else if supports_vision {
                Some(self.agent.config.model.clone())
            } else {
                None
            };
            if self.agent.config.supports_vision != supports_vision
                || self.agent.config.vision_model != vision_model
            {
                self.agent.config.supports_vision = supports_vision;
                self.agent.config.vision_model = vision_model;
                self.agent.cached_l1_prompt = None;
                self.agent.cached_merged_system_prompt = None;
            }
        }

        let loop_start = std::time::Instant::now();

        // ── 执行态：进入主循环 → Running（追加指令可被本轮迭代边界 drain）──
        // 转换规则见 nuphus::state::ExecutionStage。react_loop 是 Leader/Custom 的
        // 顶层主循环（子任务走 sub_task_loop，不嵌套本函数），故此处无条件声明 Running。
        // Finalizing 不在此处置位：顶层「主循环退出」发生在轮次所有者（process.rs /
        // retry.rs 调用 run/resume 返回之后），那里才是收尾工作之前的唯一点。
        crate::state::SignalState::set_execution_stage(
            self.agent.tools.signals(),
            crate::state::ExecutionStage::Running,
        );

        // resume（断点续跑）时跳过新回合初始化：
        // - steps 保留（失败回合的进度计入本轮 tools_used / total_calls）
        // - 不触发 session_start hook（不是新会话）
        // - 不 pop 孤儿 user 消息（session 末尾的 user 消息/工具结果就是断点本身）
        if !resume {
            // Clear previous round's steps (already returned via AgentOutput.steps clone)
            self.agent.steps.clear();

            // 轮次元数据清零并记下「本轮起点 + 开始时上下文占用」。
            // 此前 turn_meta 自 agent 构造起只累加重置——input/output 会变成
            // **会话生命周期总量**（同一段上下文每轮被反复计入），气泡令牌因此
            // 显示 11.2M 这种无意义数。现在是轮次级累加器。
            // 起点与 SignalState 同源（react_loop 入口刚写的那个值），不另取时钟。
            let turn_start =
                crate::state::SignalState::execution_started_at_ms(self.agent.tools.signals())
                    .unwrap_or_else(crate::utils::now_unix_ms);
            self.agent.turn_meta = crate::agent::turn_meta::TurnMeta::started(turn_start);
            self.agent
                .turn_meta
                .set_context_start(self.agent.session.context_occupancy());

            // 0. Session Start Hook
            if let Some(ref hooks) = self.agent.hooks {
                hooks.run_session_start(&self.agent.session.id, input);
            }

            // 0.5 Clean up orphan user messages left from last round's interruption
            self.agent.session.pop_last_user_if_orphan();

            // 0.5b 新任务开始时清空上一任务残留的追加指令队列：
            // 追加指令语义 =「发送时正在执行的任务内生效」，任务结束后残留若不清空，
            // 会在本任务首轮 drain 时被注入——跨任务泄漏（刷新/重连后重复指令的根因之一）。
            // 清空上一任务残留，避免追加指令跨任务泄漏；当前任务的新消息在此之后入队。
            crate::state::SignalState::write(self.agent.tools.signals())
                .append_queue
                .clear();
        }

        // 0.6 Reset this round's safety check counter
        self.agent.safety_consecutive_failures = 0;

        // 0.6 Drain the single runtime append queue at the active agent's iteration boundary.
        // The queue is populated directly by append_instruction while busy, so this does not
        // wait for Leader/task_dispatch to return. The current loop is the actual consumer.
        let active_appends = {
            let mut signals = crate::state::SignalState::write(self.agent.tools.signals());
            std::mem::take(&mut signals.append_queue)
        };
        if !active_appends.is_empty() {
            self.agent.session.push_user_internal(
                crate::mobile_append::format_mobile_append_section(&active_appends),
            );
            if let Some(ref emitter) = self.agent.exec_emitter {
                emitter.emit(crate::agent::events::NuphusEvent::AppendQueueUpdated {
                    messages: vec![],
                });
            }
        }
        if cancel_flag.load(Ordering::SeqCst) {
            tracing::info!("[INTERRUPT] Cancelled after context retrieval");
            self.agent.emit_exec("// interrupted");
            if let Some(ref emitter) = self.agent.exec_emitter {
                emitter.emit(NuphusEvent::HudUpdate {
                    text: "已中断".into(),
                    phase: "done".into(),
                    step_kind: None,
                });
                // 中断必须发收敛事件：前端 useEvents 依赖 execution_error 复位
                // isProcessing/completed/mood；仅 emit_exec 是纯日志，UI 会永久停在
                // thinking-indicator 执行中态（mood 卡 working）。
                emitter.emit(NuphusEvent::ExecutionError {
                    step_index: 0,
                    error: "任务已被用户中断".into(),
                });
            }
            return Ok(crate::AgentOutput {
                success: false,
                message: "任务已被用户中断".to_string(),
                steps: vec![],
                retry_session: None,
            });
        }

        // ── 提示词前缀：先校验/还原会话快照，再注入原则变更 ──
        // 顺序有含义：prepare 会丢弃失效快照，inject 若先跑就会基于作废快照误发更新。
        // 两者都必须在 push_user 之前 —— 原则更新须排在用户提问之前入 session，
        // 否则同一轮出现「提问 → 原则更新」的倒序（连续两条 user 消息）。
        self.agent
            .prepare_session_prompt_snapshot(self.config.mode.as_str());
        if !resume {
            self.agent.inject_tenet_update();
        }

        // 2. Add user input to session（resume 时跳过：断点已在 session 中，直接续跑）
        if !resume {
            if let Some(imgs) = images {
                if !imgs.is_empty() {
                    let mut blocks: Vec<ContentBlock> = Vec::new();
                    if !input.is_empty() {
                        blocks.push(ContentBlock::Text {
                            text: input.to_string(),
                            reasoning: None,
                        });
                    }
                    for url in imgs {
                        // ════════════════════════════════════════════════════════════
                        // 媒体附件入 session 原则：一旦入 session，字节流必须冻结
                        //
                        // Image: BMP→PNG 在入 session 时转换一次，后续 to_api_messages
                        //   直接用已转换的 PNG data URL，不再重新编码，确保相同图片
                        //   始终产生完全相同的 messages JSON，prompt cache 不断裂。
                        //
                        // Audio/Video（未来扩展）：同理，所有格式转换/重编码必须在
                        //   入 session 时完成。禁止在 to_api_messages 中做任何可能
                        //   产生非确定性输出的转换。文件名用内容 hash 而非时间戳。
                        // ════════════════════════════════════════════════════════════
                        let final_url = if url.starts_with("data:image/bmp") {
                            crate::utils::convert_bmp_data_url_to_png(url).unwrap_or_else(|e| {
                                tracing::warn!("[react_loop] BMP→PNG 转换失败: {e}，使用原始 URL");
                                url.clone()
                            })
                        } else {
                            url.clone()
                        };
                        blocks.push(ContentBlock::Image { url: final_url });
                    }
                    self.agent.session.push_user_blocks(blocks);
                } else {
                    self.agent.session.push_user(input.to_string());
                }
            } else {
                self.agent.session.push_user(input.to_string());
            }
            self.agent.emit_exec(&format!("> {}", input));
        }

        // 2.5 Send session start system message
        self.agent.emit_exec(&format!(
            "Session started · Model: {} · {}",
            self.agent.config.model,
            chrono::Local::now().format("%H:%M:%S")
        ));

        // 4. Build request
        // Custom mode whitelist narrows the prompt-visible tool list.
        let tool_schemas = match &self.agent.custom_tool_whitelist {
            Some(wl) => self.agent.tools.render_tools_for_prompt_filtered(wl),
            None => self.agent.tools.render_tools_for_prompt(),
        };
        let _model_label = format!(
            "{} ({})",
            self.agent.config.model, self.agent.config.provider
        );

        // ── Build merged system prompt (L0+L2+L1) — once per session ──
        let merged_system = self.agent.cached_merged_system_prompt.get_or_insert_with(|| {
            // L0: resolved identity prompt
            let l0_raw = self.agent.cached_base_prompt.get_or_insert_with(|| {
                let stable = prompt::build_leader_base_prompt(&self.agent.leader_ctx);
                tracing::info!("[PromptCache] L0 Kernel built ({} chars), cached for session", stable.len());
                stable
            }).clone();

            let user_label = self.agent.leader_ctx.relation.as_ref()
                .and_then(|r| if r.user_label.is_empty() { None } else { Some(r.user_label.as_str()) })
                .unwrap_or("用户");
            let assistant_name = self.agent.leader_ctx.relation.as_ref()
                .and_then(|r| if r.assistant_name.is_empty() { None } else { Some(r.assistant_name.as_str()) })
                .unwrap_or("Nuphus");
            let resolved_l0 = if user_label != "用户" || assistant_name != "Nuphus" {
                prompt::resolve_placeholders(&l0_raw, user_label, assistant_name)
            } else {
                l0_raw
            };

            // L1: L2 + tools + tenets + cross_session + env + skills
            let l1_items = self.agent.cached_l1_prompt.get_or_insert_with(|| {
                let mut l1_buf: Vec<String> = Vec::new();
                // Custom mode: L2 fully replaced by the active custom card's free text.
                // L0 (above) and the L1 system sections (below) always stay intact.
                if self.config.mode == crate::runtime::Mode::Custom {
                    let custom_l2 = crate::custom_agents::CustomAgentStore::get_active()
                        .map(|c| c.l2_prompt)
                        .filter(|s| !s.trim().is_empty());
                    match custom_l2 {
                        Some(l2) => l1_buf.push(l2),
                        // No active card or empty L2 → fall back to Leader L2 so the
                        // agent never runs without any behavioral guidance.
                        None => l1_buf.push(prompt::build_l2_leader()),
                    }
                } else {
                    l1_buf.push(prompt::build_l2_leader());
                }
                // Custom knowledge 绑定（目录/文件 → 读取注入）。位于 get_or_insert_with
                // 内 → 仅在首次构建时读取，session 内编辑卡片不重读（同 session 不变，
                // 与 save_custom_agent 缓存纪律一致）；换卡 invalidate 后随新卡片重注入。
                if self.config.mode == crate::runtime::Mode::Custom {
                    if let Some(cfg) = crate::custom_agents::CustomAgentStore::get_active() {
                        if !cfg.knowledge.is_empty() {
                            let ks = prompt::custom_knowledge_section(&cfg.knowledge);
                            if !ks.is_empty() {
                                l1_buf.push(ks);
                            }
                        }
                    }
                }
                l1_buf.push(prompt::tool_schemas_section(&tool_schemas));
                let tenets = prompt::tenets_section();
                if !tenets.is_empty() {
                    l1_buf.push(format!("## 用户原则\n{}", tenets));
                }
                // WorkflowAgent 不注入 Leader 记忆（cross_session_context 含 Leader 记忆日志 +
                // 蒸馏标题）：其跨会话记忆由 workflow-memory.md 专属注入承载
                //（workflow_agent::inject_memory_snapshot，已含 session id 与记忆文件导航），
                // 避免 Leader 发布/CI 等记忆混入工作流设计上下文。
                if self.config.mode != crate::runtime::Mode::Workflow {
                    if let Some(md) = crate::agent::ReactAgent::load_cross_session_context(Some(&self.agent.session.id)) {
                        l1_buf.push(format!("## 跨阶段上下文\n{}\n\n> 以上具体记忆内容可通过 memory_search / memory_recent / memory_session_context 工具查询完整记录。\n", md));
                        tracing::debug!("[CROSS_SESSION] Injected cross-session context ({} chars)", md.len());
                    }
                }
l1_buf.push(prompt::env_info_section(&self.agent.config.model, Some(self.agent.config.provider.as_str()), None, self.agent.config.supports_vision, self.agent.config.vision_model.as_deref(), prompt::EnvAudience::Leader));
                let skill_reg = prompt::skill_registry_section();
                if !skill_reg.is_empty() {
                    l1_buf.push(skill_reg);
                }
                l1_buf.push(prompt::mcp_tools_section());
                tracing::info!("[PromptCache] L1 built ({} items, ~{} total chars), cached for session",
                    l1_buf.len(),
                    l1_buf.iter().map(|s| s.len()).sum::<usize>()
                );
                l1_buf
            }).clone();

            // Merge: L0 + L2 + L1_rest (without L2 duplicate)
            let mut parts = Vec::with_capacity(1 + l1_items.len());
            parts.push(resolved_l0);
            parts.extend(l1_items.iter().cloned());
            let merged = parts.join("\n\n");
            tracing::info!("[PromptCache] Merged system prompt built ({} chars), cached for session", merged.len());
            merged
        }).clone();

        // 5. ReAct main loop
        let mut protection = ProtectionGuard::new();
        let mut leader_should_stop = false;
        let mut has_used_write_file = false;
        let user_wants_file = crate::agent::common::wants_file_output(input);

        // Read in empty-block detection path (line 334) and reset on non-empty path (line 347);
        // compiler may not track the conditional read pattern, so allow unused_assignments.
        #[allow(unused_assignments)]
        let mut consecutive_empty = 0u32;

        // Whether we've already asked the model to produce a formal text reply
        // after it output reasoning-only (thinking without visible text).
        // Prevents infinite follow-up loops; resets each run() call.
        let mut reasoning_followup_done = false;

        // TooLong 应急截断是否已用（每轮一次）：上下文被 API 判超限且不可重试时，
        // 返回失败前尝试一次「丢弃最老工具链」的自救重发；只救一次，防死循环。
        let mut too_long_emergency_done = false;

        // ── 跨迭代 text 边界分隔（issue #66 后续）──
        // 共享实现见 agent::common::TextBoundary：一轮任务内跟踪「是否已有迭代
        // 产出过可见 text」，在下一迭代首个 TextDelta 前补一个换行，避免前端
        // 纯字符串拼接把过程性 text 塌成连续文字流。所有 runtime 共用，禁止复制。
        let text_boundary = crate::agent::common::TextBoundary::new();

        // 上下文预算：执行中防溢出（两级，2026-10-25 定权）。
        // - prompt 线（Medium 50% / Large 30%）：软预警一次，提示模型规划收敛；
        // - force 线（Small 75% / Medium 80% / Large 可调默认 50%）：软劝导一次，
        //   给模型自己收敛的机会——收敛后轮次自然结束，turn-end 正常 refine
        //   兜底，**不接力**；
        // - 85%（绝对硬线）：唯一保命线与**唯一接力点**——小上下文长任务单
        //   turn 内（上限 1000 迭代）可能一次暴涨顶爆 API；85% 保留 15% 余量
        //   给「提炼请求 + 摘要输出」，越线当场提炼、压缩后从摘要就地续跑。
        //   此线不依赖模型自觉（模型不遵守 force 劝导时它是唯一兜底）。
        // - 不设提炼次数上限：每次提炼成功、会话压缩后即进入新的上下文周期，
        //   上下文再次涨回 85% 时可继续提炼——长任务无需切换 session。
        //   `ctx_hard_stop_failed` 只用于「失败后本轮不再重试」，避免同一水位
        //   紧循环重试烧穿 300s 超时预算。
        let mut ctx_force_warned = false;
        let mut ctx_hard_stop_failed = false;

        // ── 轮中增量快照：进入循环前首刷一次 ──
        // 此刻 session 已含用户消息（上方 push_user），首次 LLM 请求尚未发出。
        // resume 场景 session 末尾即断点（见 resume() 文档），同样先落盘再进循环。
        // best-effort：失败只 warn 不中断（见 write_snapshot_best_effort）。
        self.flush_session_snapshot();
        let mut last_flush = Instant::now();

        for iteration in 0..self.agent.config.max_iterations {
            // ── 轮中增量快照：迭代数达 10 的倍数，或距上次落盘 ≥ 30 秒 ──
            // 执行中崩溃最多丢失当前迭代的增量而非整个对话。iteration 0 亦命中
            // 倍数条件——为上方首刷失败提供即时重试；UPSERT 幂等，无副作用。
            if should_flush(iteration, last_flush.elapsed()) {
                self.flush_session_snapshot();
                last_flush = Instant::now();
            }

            // 本迭代的边界句柄：此前已有可见 text 时，首个 TextDelta 前补换行。
            let iteration_break = text_boundary.begin_iteration();
            if iteration > 0 && iteration % 5 == 0 {
                let progress = crate::agent::common::render_ascii_progress(
                    iteration,
                    self.agent.config.max_iterations,
                );
                self.agent.emit_exec(&progress);
            }

            // ── Per-iteration append queue drain（执行中追加下轮即注入）──
            // react_loop 是主执行（Leader）当前任务的消费方；此前仅在函数开头 drain 一次，
            // turn 中段到达的追加会滞留队列到「下一次任务」才注入——用户体感「追加没进队列/
            // 没生效」（子任务 sub_task_loop / workflow_agent 均为每迭代 drain，此处对齐）。
            {
                let active_appends = {
                    let mut signals = crate::state::SignalState::write(self.agent.tools.signals());
                    std::mem::take(&mut signals.append_queue)
                };
                if !active_appends.is_empty() {
                    self.agent.session.push_user_internal(
                        crate::mobile_append::format_mobile_append_section(&active_appends),
                    );
                    if let Some(ref emitter) = self.agent.exec_emitter {
                        emitter.emit(crate::agent::events::NuphusEvent::AppendQueueUpdated {
                            messages: vec![],
                        });
                    }
                }
            }

            self.agent.session.strip_incomplete_tools();

            if cancel_flag.load(Ordering::SeqCst) {
                tracing::info!(
                    "[INTERRUPT] Agent loop cancelled at iteration {}",
                    iteration
                );
                self.agent.emit_exec("// interrupted");
                if let Some(ref emitter) = self.agent.exec_emitter {
                    emitter.emit(NuphusEvent::ExecutionError {
                        step_index: 0,
                        error: "任务已被用户中断".into(),
                    });
                }
                // 封口未配对的 ToolUse（写为「用户强制中断」的 ToolResult）——必须在返回前：
                // 下一轮迭代起点会跑 strip_incomplete_tools，若不先封口，痕迹会被删掉，
                // 模型就不知道自己动过手、以及手停在哪一步。
                self.agent.session.seal_interrupted_tools();
                return Ok(crate::AgentOutput {
                    success: false,
                    message: "任务已被用户中断".to_string(),
                    steps: self.agent.steps.clone(),
                    retry_session: None,
                });
            }

            // ── Pause check ──
            if let Some(ref pause_flag) = self.agent.pause_flag {
                if pause_flag.load(Ordering::SeqCst) {
                    let action_id =
                        crate::agent::pause::get_pause_action_id(self.agent.tools.signals())
                            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                    // Check if decision already pre-set (continue/append/terminate via frontend).
                    // Skip ExecutionPaused emit to prevent re-popup after user has already dismissed the pause UI.
                    let skip_emit = crate::agent::pause::peek_pause_decision(
                        self.agent.tools.signals(),
                        &action_id,
                    )
                    .is_some();
                    if !skip_emit {
                        if let Some(ref emitter) = self.agent.exec_emitter {
                            emitter.emit(NuphusEvent::ExecutionPaused {
                                action_id: action_id.clone(),
                            });
                        }
                    }
                    let decision = crate::agent::pause::wait_for_pause_decision_global(
                        self.agent.tools.signals(),
                        &action_id,
                        cancel_flag,
                    )
                    .await;
                    pause_flag.store(false, Ordering::SeqCst);
                    match decision {
                        crate::agent::pause::PauseDecision::Continue => {
                            tracing::info!("[PAUSE] User chose to continue");
                        }
                        crate::agent::pause::PauseDecision::Append(instr) => {
                            tracing::info!(
                                "[PAUSE] User appended instruction: {}",
                                instr.chars().take(80).collect::<String>()
                            );
                            // 暂停追加也写入唯一共享队列；由本轮后续统一 drain 注入。
                            crate::mobile_append::enqueue(self.agent.tools.signals(), instr);
                        }
                        crate::agent::pause::PauseDecision::Terminate => {
                            tracing::info!("[PAUSE] User chose to terminate — graceful stop");
                            leader_should_stop = true;
                            self.agent.session.push_user_internal(
                            "⚠ 用户要求立即停止当前操作。请立即整理已有成果，输出已完成内容和当前状态，不要继续执行任何工具调用。".to_string()
                        );
                            self.agent
                                .emit_exec("// user requested stop — letting LLM wrap up");
                        }
                    }
                }
            }

            tracing::debug!("Iteration {}", iteration + 1);

            // Inject active reminders as user message (doesn't break system prompt cache)
            if let Some(reminder_text) = self.agent.reminders.format_for_prompt() {
                if !reminder_text.is_empty() {
                    self.agent.session.push_user_internal(reminder_text);
                }
            }

            // 待注入提示（状态变化类：项目目录切换等）：与 reminders 同一注入位 ——
            // 轮次边界 drain 一次即消费，执行中（agent 不在槽）写入的提示也能带到本轮。
            let pending_notices = {
                let mut signals = crate::state::SignalState::write(self.agent.tools.signals());
                std::mem::take(&mut signals.pending_notices)
            };
            for notice in pending_notices {
                if !notice.is_empty() {
                    self.agent.session.push_user_internal(notice);
                }
            }

            // 门铃事件：与 reminders 同一注入位——轮次边界被动 drain，事件驱动无轮询。
            // 无事件时 drain 返回空 Vec，不注入、不产生日志。
            let handoff_events = crate::handoff::drain_for_injection();
            if !handoff_events.is_empty() {
                self.agent
                    .session
                    .push_user_internal(crate::handoff::format_doorbell_section(&handoff_events));
            }

            // ── 上下文预算：执行中防溢出（两级，2026-10-25 定权）──
            // 1) prompt 线（Medium 50% / Large 30%）：软预警一次；
            // 2) force 线（分档 75/80/50，与 turn-end maybe_refine_session
            //    同源）：软劝导一次——模型自己收敛，收敛后本轮自然结束，
            //    turn-end 正常 refine 兜底，不接力；
            // 3) 85% 绝对硬线：唯一保命线与唯一接力点——无视模型状态当场
            //    提炼（refine_in_loop：禁工具提炼 → accumulate 压缩 → 从摘要
            //    就地续跑）。模型不遵守 force 劝导继续暴涨时，此线是最后兜底；
            //    85% 留出的 15% 余量正是提炼请求 + 摘要输出的安全空间。
            // 注入走 push_user_internal，不动系统提示前缀，不影响缓存命中。
            //
            // 提炼轮（RunKind::Refine）整段跳过：提炼本身就是在高水位下产出摘要，
            // 若参与 85% 硬止损会再次触发提炼自己 → refine_in_loop 无界嵌套 →
            // 每层实占一个栈帧 → tokio worker 栈溢出。任务轮才需要上下文预算。
            if kind == RunKind::Task {
                // 窗口解析走「与显示同源」的无 fallback 查询（2026-10-28）：查不到
                // （即输入框分母 `--` 的同源场景）→ None → 跳过本块全部触发；
                // 曾被 128K 兜底误判（1M 模型 302K 水位算成 236%）→ 错乱强制提炼
                // 「中断后又执行」，宁少不错。
                let cw = crate::agent::goal_types::try_get_context_window_for(
                    &self.agent.config.model,
                    Some(&self.agent.config.provider),
                );
                // 判据水位与界面 ctx 同口径（2026-10-31）：官方 input + output
                // （`context_occupancy`），无官方读数才回落字符估算。
                // 此前这里与 turn-end 都用 `estimate_token_usage` / api_input，
                // 与界面显示差最后一次 output —— 阈值提醒恒比轮末 ctx 少一截。
                // 85% 硬线仍保留：它是立即提炼 + 就地续跑的唯一接力点。
                let tokens = self.agent.session.context_watermark();
                if let Some(cw) = cw.filter(|_| tokens > 0) {
                    let tier = crate::agent::distill::RefineTier::for_window(cw);
                    let force_ratio = tier.force_ratio(self.config.large_force_refine_threshold);
                    let ratio = tokens as f64 / cw as f64;

                    // 中断已请求：不再触发提炼大动作（马上从检查点收敛退出）——
                    // 「中断后又执行」治理（2026-10-28）。
                    if ratio >= 0.85 && !ctx_hard_stop_failed && !cancel_flag.load(Ordering::SeqCst)
                    {
                        // 85% 硬止损：当场提炼 + 压缩 + 就地续跑（唯一接力点）。
                        // 独立于 force 线——force 线已被模型无视时（或单次暴涨
                        // 直接从线下越到 85%+），此处是最后一个不依赖模型自觉
                        // 的动作点。
                        // 不设次数上限：提炼成功后复位软劝导闸门，上下文再次
                        // 涨回阈值时可继续提炼（长会话无需切换 session）。
                        ctx_force_warned = true;
                        tracing::warn!(
                            "[REFINE] 85% hard stop: {}/{} tokens ({:.1}%) — in-loop refine",
                            tokens,
                            cw,
                            ratio * 100.0
                        );
                        if self.refine_in_loop(cancel_flag).await {
                            // 提炼成功 → 会话已压缩，进入新的上下文周期。
                            // 提示水位一并归零，否则压缩后 200K..旧水位 这段不会再提示。
                            ctx_force_warned = false;
                            self.agent.context_hint_shown = false;
                            self.agent.last_memory_hint_at = 0;
                        } else {
                            // 失败/超时/空摘要：本轮不再重试（避免同一水位紧循环
                            // 烧 300s 预算），降级为一次性硬劝导；turn-end 正常
                            // refine 仍兜底。
                            ctx_hard_stop_failed = true;
                            self.agent.session.push_user_internal(format!(
                                "⚠️ 上下文用量已达 {:.0}%（约 {}/{} tokens），自动提炼未生效。\
                                 请立即停止发起新的工具调用，基于当前已获得的信息输出最终回复，结束任务。",
                                ratio * 100.0,
                                tokens,
                                cw
                            ));
                        }
                    } else if ratio >= force_ratio && !ctx_force_warned {
                        // force 线软劝导：给模型自己收敛的机会（不接力——收敛后
                        // 本轮结束，turn-end 正常 refine 处理）。
                        ctx_force_warned = true;
                        self.agent.session.push_user_internal(format!(
                            "[系统] 上下文用量已达 {:.0}%（约 {}/{} tokens），接近该模型的容量上限。\
                             请规划收敛：优先完成核心目标，非关键探索可省略，尽快输出结论。",
                            ratio * 100.0,
                            tokens,
                            cw
                        ));
                    }
                }
            }

            let request = self.agent.build_request(&merged_system);

            self.agent
                .capture_session_prompt_snapshot(self.config.mode.as_str());

            self.agent.emit_pre_llm_diag(iteration, &request.messages);

            // Provider-declared content tool tags. Hoisted before the stream
            // emitter so the per-chunk TextDelta cleaner strips exactly the set
            // the terminal normalizer uses for session storage.
            let content_tool_tags = crate::config::registry::ProviderRegistry::builtin()
                .get(&self.agent.config.provider)
                .map(|p| p.quirks().content_tool_tags)
                .unwrap_or(&[]);

            // ── LLM call span ──
            let llm_span = tracing::info_span!("llm_call", turn = iteration);
            let _llm_enter = llm_span.enter();

            // Streaming call (with cancel flag + smart retry), TextDelta emitted to frontend in real-time
            let max_llm_retries: u32 = 3;
            let mut llm_retry: u32 = 0;
            // 成功 attempt 的流式耗时（生成速度 = 输出 tokens / 该耗时）
            // 仅在下方循环 Ok 分支（break 前）初始化；失败 attempt 一律
            // return/continue，不会读到未初始化值。
            let gen_elapsed: Option<std::time::Duration>;
            // 成功 attempt 的首 token 延迟（请求发出 → 首个内容 chunk）
            let ttft_duration: Option<std::time::Duration>;
            let first_token_at: std::sync::Arc<std::sync::Mutex<Option<std::time::Instant>>> =
                std::sync::Arc::new(std::sync::Mutex::new(None));
            let events: Vec<crate::api::AssistantEvent> = loop {
                // State tracking for <think> block depth across streaming chunks.
                // AtomicU32 tracks nesting depth to prevent premature close when
                // LLM discusses `` tags within thinking content.
                let in_think = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
                let tool_state = std::sync::Arc::new(std::sync::Mutex::new(
                    crate::utils::ToolXmlFilter::default(),
                ));
                let collected = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
                let exec_emitter = self.agent.exec_emitter.clone();
                let collected_clone = collected.clone();
                let think_state = in_think.clone();
                let tool_state = tool_state.clone();
                let first_token_clone = first_token_at.clone();
                let iteration_break_clone = iteration_break.clone();
                let emitter = Box::new(move |event: crate::api::AssistantEvent| {
                    // 首 token 时间戳：首个内容/推理 chunk 到达即记录（dsh turn-metrics
                    // 的 firstTokenTime 等价物）。TTFT = 该戳 - gen_attempt_start。
                    if matches!(
                        event,
                        crate::api::AssistantEvent::TextDelta(_)
                            | crate::api::AssistantEvent::Reasoning(_)
                    ) {
                        let mut slot = first_token_clone.lock().unwrap_or_else(|e| e.into_inner());
                        if slot.is_none() {
                            *slot = Some(std::time::Instant::now());
                        }
                    }
                    if let crate::api::AssistantEvent::TextDelta(text) = &event {
                        // 迭代边界分隔（共享实现）：本迭代首个 TextDelta 前补换行
                        iteration_break_clone.before_delta(exec_emitter.as_deref(), false);
                        // Single routing entry: process_text_delta (think split +
                        // tool-XML strip with the provider tag set), then emit
                        // thinking (is_thinking=true) before content
                        // (is_thinking=false) so the frontend order is stable.
                        if crate::agent::common::route_stream_text_delta(
                            text,
                            &think_state,
                            &tool_state,
                            content_tool_tags,
                            false,
                            exec_emitter.as_deref(),
                        ) {
                            // 本轮确实产出了可见 text → 下一轮需要补分隔
                            iteration_break_clone.mark_emitted();
                        }
                    }
                    if matches!(event, crate::api::AssistantEvent::MessageStop) {
                        if crate::agent::common::finish_stream_text(
                            &tool_state,
                            content_tool_tags,
                            false,
                            exec_emitter.as_deref(),
                        ) {
                            iteration_break_clone.mark_emitted();
                        }
                    }
                    if let crate::api::AssistantEvent::Reasoning(text) = &event {
                        // DeepSeek thinking mode: reasoning_content deltas arrive as
                        // Reasoning events (not TextDelta). Forward in real-time so
                        // thinking appears BEFORE text in the frontend timeline.
                        if let Some(ref emitter) = exec_emitter {
                            emitter.emit(NuphusEvent::LlmTextDelta {
                                text: text.clone(),
                                is_thinking: true,
                                from_task: false,
                            });
                        }
                    }
                    if let crate::api::AssistantEvent::ConnectionStatus(msg) = &event {
                        if let Some(ref emitter) = exec_emitter {
                            emitter.emit(NuphusEvent::Warning {
                                code: "connection_status".to_string(),
                                message: msg.clone(),
                                attempt: None,
                                max_attempts: None,
                            });
                        }
                    }
                    if let crate::api::AssistantEvent::StreamTruncated {
                        text_chars,
                        tools_salvaged,
                    } = &event
                    {
                        // 传输截断（salvage 后）→ 及时性提示：HUD + api-health 短暂 degraded。
                        // 不落 session（common.rs process_events 忽略该变体）。
                        if let Some(ref emitter) = exec_emitter {
                            emitter.emit(NuphusEvent::Warning {
                                code: "stream_truncated".to_string(),
                                message: format!(
                                    "响应传输中断，已保留 {} 字符内容与 {} 条工具调用",
                                    text_chars, tools_salvaged
                                ),
                                attempt: None,
                                max_attempts: None,
                            });
                        }
                    }
                    if let crate::api::AssistantEvent::ImageAttachment { url } = &event {
                        if let Some(ref emitter) = exec_emitter {
                            emitter.emit(NuphusEvent::ImageGenerated { url: url.clone() });
                        }
                    }
                    collected_clone
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(event);
                });
                // 生成速度计时：从本次流式调用发起到结束（仅成功 attempt 计入，
                // 失败的 attempt 在下方 Err 分支 return/continue，不会污染读数）。
                let gen_attempt_start = std::time::Instant::now();
                // 每次 attempt 重置首 token 记录，避免沿用上一次的残留时间戳
                *first_token_at.lock().unwrap_or_else(|e| e.into_inner()) = None;
                match self
                    .agent
                    .llm
                    .stream_with_emitter(request.clone(), cancel_flag, emitter)
                    .await
                {
                    Ok(()) => {
                        gen_elapsed = Some(gen_attempt_start.elapsed());
                        ttft_duration = first_token_at
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .map(|t| t.saturating_duration_since(gen_attempt_start));
                        break std::mem::take(
                            &mut *collected.lock().unwrap_or_else(|e| e.into_inner()),
                        );
                    }
                    Err(e) => {
                        let err_str = e.to_string();
                        // 错误详情：LLMError::ApiError 的 Display 是 "API error {status}: {body}"，
                        // 含状态码与错误体。截断防刷屏（服务端可能回整页 HTML）。
                        let err_detail = crate::utils::truncate_output(&err_str, 400);
                        if cancel_flag.load(Ordering::SeqCst) {
                            // 中断优先于错误归因：封口 ToolUse 让「用户叫停」写进历史，
                            // 不要把这一轮记成 LLM 失败。
                            self.agent.session.seal_interrupted_tools();
                            let session_json =
                                serde_json::to_string(&self.agent.session).unwrap_or_default();
                            // 收敛事件：该出口曾漏发——「界面永远 connecting」类回归的
                            // 直接来源之一。前端依赖 execution_error 复位执行态并封口时长。
                            if let Some(ref emitter) = self.agent.exec_emitter {
                                emitter.emit(NuphusEvent::HudUpdate {
                                    text: "已中断".into(),
                                    phase: "done".into(),
                                    step_kind: None,
                                });
                                emitter.emit(NuphusEvent::ExecutionError {
                                    step_index: 0,
                                    error: "任务已被用户中断".into(),
                                });
                            }
                            return Ok(crate::AgentOutput {
                                message: "任务已被用户中断".to_string(),
                                success: false,
                                steps: self.agent.steps.clone(),
                                retry_session: Some(session_json),
                            });
                        }
                        if !crate::agent::common::is_retryable_llm_error(&err_str) {
                            self.agent.emit_exec(&format!(
                                "// ERROR: LLM error (non-retryable): {}",
                                err_str
                            ));
                            self.agent.session.strip_incomplete_tools();
                            let session_json =
                                serde_json::to_string(&self.agent.session).unwrap_or_default();
                            // 按类别分流指引，而不是所有非重试错误共用一句「检查配置」：
                            // 内容审核拦截时「检查配置」会把用户引向完全无关的方向
                            // （issue #92）。原始错误体始终保留 —— 关键词永远追不齐
                            // 服务商的措辞，漏匹配时用户/维护者仍能看懂真实原因。
                            let kind = crate::agent::common::classify_llm_error(&err_str);
                            // TooLong 兜底（2026-10-25）：上下文已被 API 判超限且
                            // 不可重试——返回失败之前做一次应急截断自救：丢弃最老
                            // 工具链（保留最后一条纯 User 及其后完整链 + 全部
                            // System），截断成功则重发；仍失败才如实报错。
                            // 这是 85% 硬止损估算失真窗口（如中文密集会话字符
                            // 估算偏低、单轮直越上限）的最后一道网。
                            if kind == crate::agent::common::LlmErrorKind::TooLong
                                && !too_long_emergency_done
                            {
                                too_long_emergency_done = true;
                                let removed = self.agent.session.emergency_truncate_for_overflow();
                                if removed > 0 {
                                    self.agent.session.strip_incomplete_tools();
                                    tracing::warn!(
                                        "[REFINE] TooLong emergency truncate: removed {} msgs, retrying",
                                        removed
                                    );
                                    self.agent.emit_exec(&format!(
                                        "// CONTEXT OVERFLOW: emergency truncate ({} msgs dropped), retrying",
                                        removed
                                    ));
                                    continue;
                                }
                            }
                            // 失败必须发收敛事件（同中断 / DeadLoop 的处理模式）：前端依赖
                            // execution_error 复位执行态；仅把失败写进 output/DB 会让界面
                            // 永久停在「连接中」（2026-10-28 用户侧「模型连不上」现场）。
                            if let Some(ref emitter) = self.agent.exec_emitter {
                                emitter.emit(NuphusEvent::HudUpdate {
                                    text: "执行失败".into(),
                                    phase: "error".into(),
                                    step_kind: None,
                                });
                                emitter.emit(NuphusEvent::ExecutionError {
                                    step_index: 0,
                                    error: format!("LLM请求失败：{err_detail}"),
                                });
                            }
                            return Ok(crate::AgentOutput {
                                message: format!(
                                    "LLM请求失败：{}\n该错误不可重试。{}",
                                    err_str,
                                    kind.guidance_zh()
                                ),
                                success: false,
                                steps: self.agent.steps.clone(),
                                retry_session: Some(session_json),
                            });
                        }
                        llm_retry += 1;
                        if llm_retry >= max_llm_retries {
                            self.agent.emit_exec(&format!(
                                "// ERROR: LLM error after {} retries: {}",
                                max_llm_retries, err_str
                            ));
                            self.agent.session.strip_incomplete_tools();
                            let session_json =
                                serde_json::to_string(&self.agent.session).unwrap_or_default();
                            // 失败必须发收敛事件（同中断模式）：前端依赖 execution_error 复位
                            // 执行态；重试链用尽后仅落 output/DB 会让界面持续「连接中」。
                            if let Some(ref emitter) = self.agent.exec_emitter {
                                emitter.emit(NuphusEvent::HudUpdate {
                                    text: "执行失败".into(),
                                    phase: "error".into(),
                                    step_kind: None,
                                });
                                emitter.emit(NuphusEvent::ExecutionError {
                                    step_index: 0,
                                    error: format!(
                                        "LLM请求失败（已自动重试{}次）：{}",
                                        max_llm_retries, err_detail
                                    ),
                                });
                            }
                            return Ok(crate::AgentOutput {
                                message: format!(
                                    "LLM请求失败（已自动重试{}次）：{}",
                                    max_llm_retries, err_detail
                                ),
                                success: false,
                                steps: self.agent.steps.clone(),
                                retry_session: Some(session_json),
                            });
                        }
                        let base_wait = 2u64.pow(llm_retry.min(6));
                        let jitter = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis() as u64
                            % 1000;
                        let wait_ms = base_wait * 1000 + jitter;
                        // 必须带状态码与错误体：此前只说「请求失败，X 后重试」，确定性的 4xx/5xx
                        // （如 llama.cpp 模板异常返回 500）在日志与界面上完全不可见，是排障时
                        // 最大的盲点（issue #9 RC3）。
                        self.agent.emit_exec(&format!(
                            "// LLM 请求失败，{:.1}s 后重试 ({}/{}): {}",
                            wait_ms as f64 / 1000.0,
                            llm_retry,
                            max_llm_retries,
                            err_detail
                        ));
                        if let Some(ref emitter) = self.agent.exec_emitter {
                            emitter.emit(NuphusEvent::Warning {
                                code: "llm_retry".to_string(),
                                // 原先这里写死 "Network connection timeout"——无论真实原因是什么
                                // 都报超时，会把人往网络方向带偏。改为透传真实错误。
                                message: format!(
                                    "LLM 请求失败，{:.1}s 后重试 ({}/{}): {}",
                                    wait_ms as f64 / 1000.0,
                                    llm_retry,
                                    max_llm_retries,
                                    err_detail
                                ),
                                attempt: Some(llm_retry),
                                max_attempts: Some(max_llm_retries),
                            });
                        }
                        let mut remaining = wait_ms;
                        while remaining > 0 {
                            if cancel_flag.load(Ordering::SeqCst) {
                                if let Some(ref emitter) = self.agent.exec_emitter {
                                    emitter.emit(NuphusEvent::HudUpdate {
                                        text: "已中断".into(),
                                        phase: "done".into(),
                                        step_kind: None,
                                    });
                                    emitter.emit(NuphusEvent::ExecutionError {
                                        step_index: 0,
                                        error: "任务已被用户中断".into(),
                                    });
                                }
                                return Ok(crate::AgentOutput {
                                    message: "任务已被用户中断".to_string(),
                                    success: false,
                                    steps: self.agent.steps.clone(),
                                    retry_session: None,
                                });
                            }
                            let slice = remaining.min(100);
                            tokio::time::sleep(std::time::Duration::from_millis(slice)).await;
                            remaining -= slice;
                        }
                    }
                }
            };

            if cancel_flag.load(Ordering::SeqCst) {
                tracing::info!(
                    "[INTERRUPT] Agent cancelled after LLM call at iteration {}",
                    iteration
                );
                self.agent.emit_exec("// interrupted");
                // 中断必须发收敛事件：前端依赖 execution_error 复位
                // isProcessing/completed/mood（与 L73 / L296 中断路径一致；
                // 仅 emit_exec 是纯日志，桌面端会永久停在执行中态）。
                if let Some(ref emitter) = self.agent.exec_emitter {
                    emitter.emit(NuphusEvent::HudUpdate {
                        text: "已中断".into(),
                        phase: "done".into(),
                        step_kind: None,
                    });
                    emitter.emit(NuphusEvent::ExecutionError {
                        step_index: 0,
                        error: "任务已被用户中断".into(),
                    });
                }
                return Ok(crate::AgentOutput {
                    success: false,
                    message: "任务已被用户中断".to_string(),
                    steps: self.agent.steps.clone(),
                    retry_session: None,
                });
            }

            // Process events — pass provider-specific content tool tags (hoisted
            // above) so XML-embedded tool calls (MiniMax etc.) are parsed as ToolUse
            let processed = crate::agent::common::process_events(events, content_tool_tags);
            if let Some((input, output)) = &processed.usage {
                self.agent.session.update_api_input_tokens(*input as u64);
                self.agent.session.update_api_output_tokens(*output as u64);
                // 累计到本轮元数据（token 是每次 LLM 调用发一次的增量，此处逐次累加）
                self.agent
                    .turn_meta
                    .add_usage(*input, *output, processed.cache_hit_tokens);
                tracing::info!(tokens_in = input, tokens_out = output, "LLM call completed");
                // dsh turn-metrics 口径：tok/s 只算「首 token→结束」的解码段，
                // TTFT（请求发出→首 token）单独输出。云端 API 的网络/排队时间
                // 因此不会污染速度读数，与 llama.cpp 报告的 decode 速度同口径。
                // 无首 token 时间戳（个别 provider 首个 chunk 即收尾）时退化为整体耗时。
                let gen_tps = match (gen_elapsed, ttft_duration) {
                    (Some(total), Some(ttft)) => {
                        let decode = total.saturating_sub(ttft);
                        let secs = decode.as_secs_f64();
                        if secs > f64::EPSILON {
                            Some(*output as f64 / secs)
                        } else {
                            None
                        }
                    }
                    (Some(total), None) => {
                        let secs = total.as_secs_f64();
                        if secs > f64::EPSILON {
                            Some(*output as f64 / secs)
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                let ttft_ms = ttft_duration.map(|d| d.as_secs_f64() * 1000.0);
                if let Some(tps) = gen_tps {
                    tracing::info!(
                        tps = format!("{tps:.1}"),
                        ttft_ms = format!("{:.0}", ttft_ms.unwrap_or(0.0)),
                        "LLM generation speed"
                    );
                }
                if let Some(ref emitter) = self.agent.exec_emitter {
                    // exec source: single call consumption (frontend accumulates incrementally)
                    emitter.emit(NuphusEvent::TokenUsage {
                        input_tokens: *input,
                        output_tokens: *output,
                        cache_hit_tokens: processed.cache_hit_tokens,
                        source: "exec".to_string(),
                        gen_tps,
                        ttft_ms,
                    });
                    // main source: Leader accumulated context usage (continuously updates progress bar)
                    // cache_hit_tokens 用「无数据」哨兵：本事件只承载上下文占用（进度条），
                    // 不是一次 Leader 调用；把上面那次 exec 调用的 cache 塞进 main 源，
                    // 会让前端拿到「分子=单次 exec 缓存、分母=Leader 总上下文」的废数。
                    // u32::MAX → 前端保留前值（Leader 自身调用上报的真实命中数）。
                    // 分母用官方口径的上下文占用（本次 input + 本次 output = 下一次请求的
                    // 提示词规模），不走 estimate_token_usage 的字符估算——那会让
                    // 「轮次结束后的 ctx 已用值」压过 API 真实读数。
                    let leader_ctx = self.agent.session.context_occupancy() as u32;
                    emitter.emit(NuphusEvent::TokenUsage {
                        input_tokens: leader_ctx,
                        output_tokens: 0,
                        cache_hit_tokens: u32::MAX,
                        source: "main".to_string(),
                        gen_tps: None,
                        ttft_ms: None,
                    });
                }
            }
            drop(_llm_enter);
            let assistant_blocks = processed.blocks;

            self.agent.emit_post_llm_diag(iteration, &assistant_blocks);
            let text_count = assistant_blocks
                .iter()
                .filter(|b| matches!(b, ContentBlock::Text { .. }))
                .count();
            let tool_count = assistant_blocks
                .iter()
                .filter(|b| matches!(b, ContentBlock::ToolUse { .. }))
                .count();
            if tool_count == 0 {
                let text_preview = assistant_blocks
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::Text { text, .. } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .take(120)
                    .collect::<String>();
                tracing::info!(
                    "[DIAG] iter {}: {} text blocks, 0 tool calls — text preview: {:?}",
                    iteration,
                    text_count,
                    text_preview
                );
            } else {
                tracing::info!(
                    "[DIAG] iter {}: {} text blocks, {} tool calls",
                    iteration,
                    text_count,
                    tool_count
                );
            }

            if assistant_blocks.is_empty() {
                consecutive_empty += 1;
                if consecutive_empty >= 3 {
                    tracing::warn!(
                        "[AGENT] {} consecutive empty responses, breaking",
                        consecutive_empty
                    );
                    // 失败必须发收敛事件（同中断 / DeadLoop 模式）：前端依赖 execution_error
                    // 复位执行态；空 message 还会让失败气泡落到「未知错误」文案——两处补齐。
                    if let Some(ref emitter) = self.agent.exec_emitter {
                        emitter.emit(NuphusEvent::HudUpdate {
                            text: "已终止".into(),
                            phase: "error".into(),
                            step_kind: None,
                        });
                        emitter.emit(NuphusEvent::ExecutionError {
                            step_index: 0,
                            error: "模型连续多次返回空响应，本轮已终止".into(),
                        });
                    }
                    return Ok(crate::AgentOutput {
                        success: false,
                        message: "模型连续多次返回空响应，本轮已终止".to_string(),
                        steps: self.agent.steps.clone(),
                        retry_session: Some(
                            serde_json::to_string(&self.agent.session).unwrap_or_default(),
                        ),
                    });
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                continue;
            }
            consecutive_empty = 0;

            // Extract tool calls
            // 提炼轮（tools_suppressed）代码级禁工具第二道保险：请求已不带 tools，
            // 但少数 provider 的 XML content tag 仍可能产出 tool_use 块——此处
            // 直接剔除，不执行、不落库，只留文本作为摘要。提炼轮继续调工具会
            // 让 85% 硬止损的保命动作本身膨胀上下文（19e52dee 仅靠提示词约束）。
            let (assistant_blocks, tool_calls) = if self.agent.tools_suppressed {
                let text_only: Vec<ContentBlock> = assistant_blocks
                    .into_iter()
                    .filter(|b| {
                        !matches!(
                            b,
                            ContentBlock::ToolUse { .. } | ContentBlock::ToolResult { .. }
                        )
                    })
                    .collect();
                (text_only, Vec::new())
            } else {
                let calls = crate::agent::common::extract_tool_calls(&assistant_blocks);
                (assistant_blocks, calls)
            };

            // Text and reasoning already emitted in real-time during streaming
            // (TextDelta via process_text_delta, Reasoning via direct forward).
            // Only emit_exec preview for final text block.
            for block in &assistant_blocks {
                if let ContentBlock::Text { text, .. } = block {
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        self.agent
                            .emit_exec(&trimmed.chars().take(200).collect::<String>().to_string());
                    }
                }
            }

            // === No tool calls → check if we have a real text response ===
            if tool_calls.is_empty() {
                let text = assistant_blocks
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::Text { text, .. } => Some(text.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("");
                // Empty text + non-empty reasoning → model produced thinking but no formal reply.
                // Ask the model once for a formal text reply so that memory stores the
                // user-facing text (not internal reasoning). Falls back to reasoning
                // display only if the follow-up also yields no text.
                if text.trim().is_empty() {
                    let has_reasoning = assistant_blocks.iter().any(|b| {
                        matches!(
                            b,
                            ContentBlock::Text {
                                reasoning: Some(_),
                                ..
                            }
                        )
                    });
                    if has_reasoning {
                        if !reasoning_followup_done {
                            reasoning_followup_done = true;
                            self.agent.session.push_assistant(assistant_blocks);
                            self.agent.session.push_user_internal(
                                "【系统】你刚才只输出了思考过程，没有给出正式回复。请直接输出面向用户的正式回复内容（不要重复思考过程）。".to_string()
                            );
                            tracing::info!(
                                "Model output reasoning only — requesting formal text reply"
                            );
                            continue;
                        }
                        // Follow-up also produced no text → fall back to reasoning as display output
                        let reasoning_text: String = assistant_blocks
                            .iter()
                            .filter_map(|b| match b {
                                ContentBlock::Text {
                                    reasoning: Some(r), ..
                                } => Some(r.clone()),
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        let display = if reasoning_text.is_empty() {
                            "（模型未产出有效文本回复）".to_string()
                        } else {
                            reasoning_text
                        };
                        self.agent.last_output_text = Some(display.clone());
                        self.agent.all_turn_texts.push(display.clone());
                        self.agent.session.push_assistant(assistant_blocks);
                        self.agent.emit_exec(&display);
                        tracing::info!(
                            "Model output reasoning only after follow-up, using it as final text"
                        );
                        // 提炼轮不是会话结束——不触发 session_end hook。
                        if kind == RunKind::Task {
                            if let Some(ref hooks) = self.agent.hooks {
                                hooks.run_session_end(&self.agent.session.id, true, &display);
                            }
                        }
                        // Leader completion: emit HudUpdate done + ExecutionCompleted + LeaderDone
                        if let Some(ref emitter) = self.agent.exec_emitter {
                            let total_duration = loop_start.elapsed().as_millis() as u64;
                            let tool_calls_count = crate::state::SignalState::execution_tool_calls(
                                self.agent.tools.signals(),
                            );
                            emitter.emit(NuphusEvent::HudUpdate {
                                text: "任务完成".into(),
                                phase: "done".into(),
                                step_kind: None,
                            });
                            emitter.emit(NuphusEvent::ExecutionCompleted {
                                step_index: 0,
                                output: crate::agent::events::StepOutput {
                                    step_index: 0,
                                    result_message: display.clone(),
                                    artifacts: vec![],
                                    tool_calls_count,
                                },
                                total_duration_ms: total_duration,
                                total_calls: tool_calls_count,
                                meta: Some({
                                    let mut m = self.agent.turn_meta.clone();
                                    m.finish(
                                        total_duration,
                                        tool_calls_count,
                                        self.agent.session.context_occupancy(),
                                    );
                                    m
                                }),
                            });
                            emitter.emit(NuphusEvent::LeaderDone {
                                message: "任务完成".into(),
                            });
                        }
                        return Ok(crate::AgentOutput {
                            message: display,
                            success: true,
                            steps: self.agent.steps.clone(),
                            retry_session: None,
                        });
                    }
                }
                let display = text.trim().to_string();
                self.agent.last_output_text = Some(display.clone());
                self.agent.all_turn_texts.push(display.clone());
                self.agent.session.push_assistant(assistant_blocks);
                self.agent.emit_exec(&display);
                tracing::info!("Agent finished successfully");
                // 提炼轮不是会话结束——不触发 session_end hook。
                if kind == RunKind::Task {
                    if let Some(ref hooks) = self.agent.hooks {
                        hooks.run_session_end(&self.agent.session.id, true, &display);
                    }
                }
                // Leader completion: emit HudUpdate done + ExecutionCompleted + LeaderDone
                if let Some(ref emitter) = self.agent.exec_emitter {
                    let total_duration = loop_start.elapsed().as_millis() as u64;
                    let tool_calls_count =
                        crate::state::SignalState::execution_tool_calls(self.agent.tools.signals());
                    emitter.emit(NuphusEvent::HudUpdate {
                        text: "任务完成".into(),
                        phase: "done".into(),
                        step_kind: None,
                    });
                    emitter.emit(NuphusEvent::ExecutionCompleted {
                        step_index: 0,
                        output: crate::agent::events::StepOutput {
                            step_index: 0,
                            result_message: display.clone(),
                            artifacts: vec![],
                            tool_calls_count,
                        },
                        total_duration_ms: total_duration,
                        total_calls: tool_calls_count,
                        meta: Some({
                            let mut m = self.agent.turn_meta.clone();
                            m.finish(
                                total_duration,
                                tool_calls_count,
                                self.agent.session.context_occupancy(),
                            );
                            m
                        }),
                    });
                    emitter.emit(NuphusEvent::LeaderDone {
                        message: "任务完成".into(),
                    });
                }
                return Ok(crate::AgentOutput {
                    message: display,
                    success: true,
                    steps: self.agent.steps.clone(),
                    retry_session: None,
                });
            }

            // === Path where tool_calls exist ===
            let valid_ids: std::collections::HashSet<&str> =
                tool_calls.iter().map(|c| c.id.as_str()).collect();
            let filtered_blocks: Vec<ContentBlock> = assistant_blocks
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::ToolUse { id, .. } if !valid_ids.contains(id.as_str()) => None,
                    _ => Some(b.clone()),
                })
                .collect();
            self.agent.session.push_assistant(filtered_blocks);

            // Accumulate text blocks from this iteration into all_turn_texts
            for block in &assistant_blocks {
                if let ContentBlock::Text { text, .. } = block {
                    let trimmed = text.trim().to_string();
                    if !trimmed.is_empty() {
                        self.agent.all_turn_texts.push(trimmed);
                    }
                }
            }

            let mut post_tool_warnings: Vec<String> = Vec::new();

            if leader_should_stop {
                let stop_text = assistant_blocks
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::Text { text, .. } => Some(text.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("");
                let result_msg = if stop_text.trim().is_empty() {
                    "操作已停止".to_string()
                } else {
                    stop_text.trim().to_string()
                };
                if let Some(ref emitter) = self.agent.exec_emitter {
                    if result_msg != "操作已停止" {
                        emitter.emit(NuphusEvent::DirectResponse {
                            message: result_msg.clone(),
                        });
                    }
                    emitter.emit(NuphusEvent::HudUpdate {
                        text: "任务完成".into(),
                        phase: "done".into(),
                        step_kind: None,
                    });
                    // Terminate（用户暂停时选择终止）也属正常收尾：补齐
                    // HudUpdate + ExecutionCompleted + LeaderDone 三连，否则前端
                    // 收不到执行完成事件 → 执行气泡不关闭、输入保持禁用（实测 2026-09-05）。
                    let total_duration = loop_start.elapsed().as_millis() as u64;
                    let tool_calls_count =
                        crate::state::SignalState::execution_tool_calls(self.agent.tools.signals());
                    emitter.emit(NuphusEvent::ExecutionCompleted {
                        step_index: 0,
                        output: crate::agent::events::StepOutput {
                            step_index: 0,
                            result_message: result_msg.clone(),
                            artifacts: vec![],
                            tool_calls_count,
                        },
                        total_duration_ms: total_duration,
                        total_calls: tool_calls_count,
                        meta: Some({
                            let mut m = self.agent.turn_meta.clone();
                            m.finish(
                                total_duration,
                                tool_calls_count,
                                self.agent.session.context_occupancy(),
                            );
                            m
                        }),
                    });
                    emitter.emit(NuphusEvent::LeaderDone {
                        message: "任务完成".into(),
                    });
                }
                return Ok(crate::AgentOutput {
                    message: result_msg,
                    success: true,
                    steps: self.agent.steps.clone(),
                    retry_session: None,
                });
            }

            // Extract reasoning from this iteration's assistant_blocks — shared across all tool_calls
            let iteration_reasoning: Option<String> =
                assistant_blocks.iter().find_map(|b| match b {
                    ContentBlock::Text {
                        reasoning: Some(r), ..
                    } => Some(r.clone()),
                    _ => None,
                });

            // Execute tools
            for call in tool_calls {
                let tool_start = std::time::Instant::now();
                // 步数由后端累加（SignalState）——前端只读快照，绝不自己数：
                // 刷新 / 丢事件时前端计数会与实际不符（历史缺陷源）。
                crate::state::SignalState::inc_execution_tool_calls(self.agent.tools.signals());
                if let Some(ref emitter) = self.agent.exec_emitter {
                    emitter.emit(NuphusEvent::ToolCallStart {
                        call_id: call.id.clone(),
                        tool_name: call.tool.clone(),
                        params: call.params.clone(),
                        iteration: iteration as u32,
                        from_task: false,
                    });
                }
                // Start 之后立刻挂守卫：本 call 的任何早退（含下方 continue 与
                // `?` 传播）都由 Drop 补一条 stub End，HUD 活跃集不泄漏。
                let mut end_guard = ToolEndGuard::arm(
                    self.agent.exec_emitter.as_ref(),
                    &call.id,
                    &call.tool,
                    tool_start,
                );

                // Tool name validation: intercept non-existent tool names early to prevent system prompt corruption
                if !self.agent.tools.has_tool(&call.tool) {
                    self.agent.session.push_tool_result(
                        call.id.clone(),
                        format!(
                            "未知工具「{}」。请仅使用可用工具列表中的工具名，不要编造工具名。",
                            call.tool
                        ),
                        false,
                    );
                    // HUD 仲裁按 ToolCallStart/End 配对注册/注销——此处 continue
                    // 缺 End 会让条目泄漏、活跃集永远非空。补一条 stub End。
                    if let Some(ref emitter) = self.agent.exec_emitter {
                        emitter.emit(NuphusEvent::ToolCallEnd {
                            call_id: call.id.clone(),
                            tool_name: call.tool.clone(),
                            success: false,
                            duration_ms: 0,
                            output_preview: format!("unknown tool {}", call.tool),
                            output_full_size: 0,
                            is_truncated: false,
                            error: Some(format!("unknown tool {}", call.tool)),
                            from_task: false,
                        });
                    }
                    end_guard.disarm(); // 上面已发真实 End，勿再补
                    continue;
                }

                // Protection check — check before tool execution to prevent unnecessary execution
                if let Some(alert) = protection.check_pre_call(&call) {
                    if matches!(alert, ProtectionAlert::SameFileReadOveruse { .. }) {
                        // Push dummy tool_result (doesn't modify system prompt, doesn't create dangling tool_call)
                        self.agent.session.push_tool_result(
                            call.id.clone(),
                            alert.to_session_warning(),
                            false,
                        );
                        continue;
                    }

                    // ── 死循环预警级（连续 3 次同参重复）─────────────────────────
                    // 只提醒、不拦截：exec 流给用户看，reminder 给模型下一轮看。
                    // 本次工具照常执行（预警 ≠ 终止），到第 5 次重复才由终止块处理。
                    if matches!(alert, ProtectionAlert::DeadLoopWarning { .. }) {
                        self.agent.emit_exec(&format!(
                            "// WARN: {}: {}",
                            alert.label(),
                            alert.to_session_warning()
                        ));
                        if let Some(reminder) = alert.to_force_output_reminder() {
                            self.agent.reminders.enqueue(
                                reminder.to_string(),
                                3,
                                ReminderPriority::Critical,
                                ReminderCategory::DeviationCorrect,
                            );
                        }
                        // 不 continue：落到下方照常执行本次工具（预警 ≠ 终止）
                    } else {
                        // ── 终止路径（DeadLoop：连续 5 次同参重复）────────────────
                        // 唯一例外：用户要文件但尚未产出文件 → 给模型最后一轮机会
                        // 产文件（原有语义，保留）。
                        self.agent.emit_exec(&format!(
                            "// WARN: {}: {}",
                            alert.label(),
                            alert.to_session_warning()
                        ));
                        if let Some(reminder) = alert.to_force_output_reminder() {
                            if !has_used_write_file && user_wants_file {
                                self.agent.reminders.enqueue(
                                    reminder.to_string(),
                                    3,
                                    ReminderPriority::Critical,
                                    ReminderCategory::DeviationCorrect,
                                );
                                self.agent.emit_exec("// forcing LLM to produce output now");
                                if matches!(alert, ProtectionAlert::DeadLoop { .. }) {
                                    continue;
                                }
                            }
                        }
                        // 诚实失败：这是被保护机制强制终止，不是任务完成——旧文案
                        // 「任务完成」会同时误导用户与上游台账。
                        let dead_loop_msg = alert.to_session_warning();
                        self.agent.emit_exec(&format!("// {}", dead_loop_msg));
                        // 终止必须发收敛事件（与用户中断路径同一模式）：前端 useEvents
                        // 依赖 execution_error 复位 isProcessing/completed/mood；仅
                        // emit_exec 是纯日志，UI 会永久停在执行中态。
                        if let Some(ref emitter) = self.agent.exec_emitter {
                            emitter.emit(NuphusEvent::HudUpdate {
                                text: "已终止：防死循环机制介入".into(),
                                phase: "error".into(),
                                step_kind: None,
                            });
                            emitter.emit(NuphusEvent::ExecutionError {
                                step_index: 0,
                                error: dead_loop_msg.clone(),
                            });
                        }
                        return Ok(crate::AgentOutput {
                            message: dead_loop_msg,
                            success: false,
                            steps: self.agent.steps.clone(),
                            retry_session: None,
                        });
                    }
                }

                self.agent.emit_exec(&format!(
                    "{}: {}",
                    call.tool,
                    call.params
                        .as_object()
                        .map(|obj| obj
                            .iter()
                            .map(|(k, v)| format!("{}={}", k, v))
                            .collect::<Vec<_>>()
                            .join(", "))
                        .unwrap_or_default()
                ));

                // ── Tool execution span ──
                let tool_span = tracing::info_span!("tool_exec", tool = %call.tool);
                let _tool_enter = tool_span.enter();

                let (result, goal_type) = if call.tool == "task_dispatch" {
                    let (r, gt, exec_steps) = crate::runtime::dispatch::handle_task_dispatch(
                        &mut self.agent,
                        &call,
                        cancel_flag,
                        &mut post_tool_warnings,
                    )
                    .await?;
                    self.agent.steps.extend(exec_steps);
                    (r, Some(gt))
                } else if call.tool == "workflow_validate" {
                    let raw_id = call
                        .params
                        .get("id")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| {
                            crate::NuphusError::agent("workflow_validate: missing id".to_string())
                        })?
                        .to_string();
                    let engine = self.agent.workflow_engine.as_ref().ok_or_else(|| {
                        crate::NuphusError::agent("workflow_engine not injected".to_string())
                    })?;
                    // 热刷新：确保最新工作流被加载
                    {
                        if let Err(e) = engine.read().await.store.load_all().await {
                            tracing::warn!("workflow_validate 热刷新失败: {}", e);
                        }
                    }
                    let engine_r = engine.read().await;
                    let tools_schemas = self.agent.tools.get_schemas();
                    let report = match engine_r.store.get(&raw_id).await {
                        Some(wf) => Compiler::validate_workflow_with_tools(&wf, &tools_schemas),
                        None => {
                            return Err(crate::NuphusError::agent(format!(
                                "Workflow '{}' not found",
                                raw_id
                            )));
                        }
                    };
                    let json = serde_json::json!({
                        "passed": report.passed,
                        "errors": report.errors,
                        "warnings": report.warnings,
                    });
                    (crate::ToolResult::success(json.to_string()), None)
                } else if call.tool == "workflow_run" {
                    let raw_id = call
                        .params
                        .get("id")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| {
                            crate::NuphusError::agent("workflow_run: missing id".to_string())
                        })?
                        .to_string();
                    let inputs: Option<std::collections::HashMap<String, serde_json::Value>> = call
                        .params
                        .get("inputs")
                        .and_then(|v| v.as_object())
                        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect());
                    let engine = self.agent.workflow_engine.as_ref().ok_or_else(|| {
                        crate::NuphusError::agent("workflow_engine not injected".to_string())
                    })?;
                    // 热刷新：确保最新工作流被加载
                    {
                        if let Err(e) = engine.read().await.store.load_all().await {
                            tracing::warn!("workflow_run 热刷新失败: {}", e);
                        }
                    }
                    // Fuzzy match: exact first, then suffix match
                    let workflow_id = {
                        let engine_r = engine.read().await;
                        let summaries = engine_r.store.list().await;
                        if summaries.iter().any(|s| s.id == raw_id) {
                            raw_id
                        } else {
                            let matched: Vec<_> = summaries
                                .iter()
                                .filter(|s| s.id.contains(&raw_id))
                                .collect();
                            if matched.len() == 1 {
                                matched[0].id.clone()
                            } else if matched.len() > 1 {
                                return Err(crate::NuphusError::agent(format!(
                                    "workflow_run: ambiguous id '{}' matches {} workflows: {}",
                                    raw_id,
                                    matched.len(),
                                    matched
                                        .iter()
                                        .map(|s| s.id.as_str())
                                        .collect::<Vec<_>>()
                                        .join(", ")
                                )));
                            } else {
                                raw_id // let executor report "Workflow not found"
                            }
                        }
                    };
                    // Inject LLM client + ToolRegistry for TalkStep support (write lock briefly)
                    {
                        let mut engine_w = engine.write().await;
                        engine_w.set_llm_client(self.agent.llm.clone());
                        engine_w.set_tools(Arc::new(self.agent.tools.clone()));
                        // chat 步骤 per-step 模型路由（with.model = registry 模型 ID）
                        if let Some(ref factory) = self.agent.client_factory {
                            engine_w.set_client_factory(factory.clone());
                        }
                    }
                    let engine_guard = engine.read().await;
                    let tool_exec = |tool: String, params: serde_json::Value| {
                        let tools = &self.agent.tools;
                        async move {
                            let result = if tool.starts_with("browser_") {
                                tools
                                    .execute_browser_tool(&tool, &params)
                                    .await
                                    .map_err(|e| e.to_string())?
                            } else {
                                tools
                                    .execute(&tool, &params)
                                    .await
                                    .map_err(|e| e.to_string())?
                            };
                            result.into_exec_result()
                        }
                    };
                    let tool_schemas = engine_guard.tools().map(|t| t.get_schemas());
                    let exec_result = engine_guard
                        .execute_workflow(
                            &workflow_id,
                            tool_exec,
                            tool_schemas,
                            self.agent.exec_emitter.as_deref(),
                            inputs,
                            false,
                            crate::workflow::WorkflowRunSource::Agent {
                                owner: self.config.mode,
                            },
                        )
                        .await;
                    let was_user_cancelled = crate::workflow::hud_control::take_user_cancelled();
                    let (success, mut output, error) = match exec_result {
                        Ok(msg) => (true, Some(msg), None),
                        Err(e) => (false, None, Some(e.to_string())),
                    };
                    if was_user_cancelled {
                        let note = "\n\n[用户已终止此工作流的执行]";
                        output = Some(match output {
                            Some(s) => s + note,
                            None => note.to_string(),
                        });
                        post_tool_warnings.push(
                            "用户已终止工作流的执行。请直接向用户报告结果并结束当前任务，不要重新调用 workflow_run。".to_string(),
                        );
                        if let Some(ref emitter) = self.agent.exec_emitter {
                            emitter.emit(NuphusEvent::HudUpdate {
                                text: "工作流已由用户终止".into(),
                                phase: "warning".into(),
                                step_kind: None,
                            });
                        }
                    }
                    (
                        crate::ToolResult {
                            success,
                            output,
                            error,
                            exit_code: None,
                        },
                        None,
                    )
                } else {
                    // Refresh policy from shared permissions before each tool call
                    if let Ok(fresh) = self.tool_permissions.lock() {
                        self.agent.policy.update_permissions(*fresh);
                    }
                    let r = self
                        .agent
                        .execute_tool_with_permission(&call, &mut post_tool_warnings, cancel_flag)
                        .await?;
                    (r, None)
                };

                let tool_duration = tool_start.elapsed().as_millis() as u64;
                tracing::info!(
                    duration_ms = tool_duration,
                    success = result.success,
                    "tool executed"
                );
                drop(_tool_enter);
                let output_str = result
                    .output
                    .as_deref()
                    .or(result.error.as_deref())
                    .unwrap_or("");
                let preview_limit =
                    if call.tool.starts_with("planner_") || call.tool == "task_dispatch" {
                        5000
                    } else {
                        200
                    };
                if let Some(ref emitter) = self.agent.exec_emitter {
                    emitter.emit(NuphusEvent::ToolCallEnd {
                        call_id: call.id.clone(),
                        tool_name: call.tool.clone(),
                        success: result.success,
                        duration_ms: tool_duration,
                        output_preview: output_str.chars().take(preview_limit).collect(),
                        output_full_size: output_str.len(),
                        is_truncated: output_str.chars().count() > preview_limit,
                        error: result.error.clone(),
                        from_task: false,
                    });
                }
                end_guard.disarm(); // 正常路径：真实 End 已发

                let step = ExecutionStep {
                    tool: call.tool.clone(),
                    params: call.params.clone(),
                    result: Some(result.clone()),
                    status: if result.success {
                        StepStatus::Success
                    } else {
                        StepStatus::Error
                    },
                    timestamp: chrono::Utc::now(),
                    goal_type: goal_type.map(|g| g.id().to_string()),
                    reasoning: iteration_reasoning.clone(),
                };
                self.agent.steps.push(step.clone());

                // 注意：这里**不再**因 planner_create 成功而推任务列表。
                // 计划文档是「理解传递」工件，任务列表的上墙归 dispatch 的 TaskRun 台账
                // （见 runtime::dispatch / agent::task_run）——传递层与显示层单向切开，
                // 墙不再来自文档，未派发的任务不该出现在执行面板上。

                if result.success {
                    let output_str = result.output.as_deref().unwrap_or("");
                    let display = if call.tool == "Read" {
                        let first_line = output_str.lines().next().unwrap_or("");
                        let line_count = output_str.lines().count();
                        format!("{} ({} lines)", first_line, line_count.saturating_sub(1))
                    } else {
                        output_str.to_string()
                    };
                    self.agent.emit_exec(&display);
                } else {
                    let error_str = result.error.as_deref().unwrap_or("unknown error");
                    self.agent
                        .emit_exec(&format!("// ERROR: {}: {}", call.tool, error_str));
                }

                let is_write = call.tool == "Write";
                if !result.success {
                    if let Some(alert) = protection.check_post_call(&call) {
                        post_tool_warnings.push(alert.to_session_warning());
                    }
                } else {
                    protection.reset_consecutive_errors();
                    if is_write {
                        has_used_write_file = true;
                    }
                }

                if cancel_flag.load(Ordering::SeqCst) {
                    tracing::info!(
                        "[INTERRUPT] Agent cancelled during tool execution, skipping session push"
                    );
                    // assistant 消息（含本批次全部 tool_use）已在工具循环前落库
                    // （L822 push_assistant），此处跳过 tool_result 会留下悬挂工具对
                    // → 与 L294 / L489 / L504 中断路径一致地封口而非删除：
                    // 封口保留「这个 tool_use 发过、被用户叫停」的事实，下次 LLM
                    // 调用既不会因 tool_use/tool_result 不配对而失败，模型也知道
                    // 自己的手停在哪一步。删除会把副作用痕迹一并抹掉。
                    self.agent.session.seal_interrupted_tools();
                    self.agent.emit_exec("// interrupted");
                    if let Some(ref emitter) = self.agent.exec_emitter {
                        emitter.emit(NuphusEvent::ExecutionError {
                            step_index: 0,
                            error: "任务已被用户中断".into(),
                        });
                    }
                    return Ok(crate::AgentOutput {
                        success: false,
                        message: "任务已被用户中断".to_string(),
                        steps: self.agent.steps.clone(),
                        retry_session: None,
                    });
                }

                let filtered_output = result
                    .output
                    .as_ref()
                    .map(|o| {
                        let filtered = crate::filter::ToolOutputFilter::apply(&call.tool, o);
                        // External content: sanitize + injection scan + untrusted boundary (unified entry)
                        crate::security::injection::process_external_output(
                            &call.tool,
                            Some(&call.params),
                            &filtered,
                        )
                    })
                    .unwrap_or_default();

                let filtered_result = crate::ToolResult {
                    success: result.success,
                    output: Some(filtered_output),
                    error: result.error.clone(),
                    exit_code: result.exit_code,
                };

                let result_str = serde_json::to_string(&filtered_result).unwrap_or_else(|e| {
                    tracing::warn!(
                        "Failed to serialize tool result for session: {}, tool={}",
                        e,
                        call.tool
                    );
                    String::new()
                });
                let truncated = crate::utils::truncate_tool_output(&result_str, 8000, &call.tool);

                self.agent
                    .session
                    .push_tool_result(call.id.clone(), truncated, !result.success);
            }
            for w in post_tool_warnings.drain(..) {
                self.agent.session.push_user_internal(w);
            }

            // -- Context hints (large-window models only, > 200K context) --
            let ctx_window = crate::agent::goal_types::get_context_window_for(
                &self.agent.config.model,
                Some(self.agent.config.provider.as_str()),
            );
            if ctx_window > 200_000 {
                let ctx_tokens = self.agent.session.context_occupancy();

                // Attention dilution warning — once per refine cycle.
                // 文案只给「系统给不了的信息」（上下文占用量）+ 时序要求：措辞是「在最终交付
                // 之前写入记忆」，与交付终止律（prompt.rs 的 L0_RUNTIME）对齐——旧文案的
                // 「建议立即执行」会让模型在交出最终回复之后再去调工具，把交付降级。
                if !self.agent.context_hint_shown && ctx_tokens > 200_000 {
                    self.agent.session.push_user_internal(
                        format!(
                            "[系统提示词] 上下文已使用 {}K / {}K tokens（{:.0}%）。如需跨会话保留结论，请在最终交付之前写入记忆。",
                            ctx_tokens / 1_000,
                            ctx_window / 1_000,
                            ctx_tokens as f64 / ctx_window as f64 * 100.0,
                        )
                    );
                    self.agent.context_hint_shown = true;
                    self.agent.last_memory_hint_at = ctx_tokens;
                }

                // Periodic memory save reminder — every ~100K tokens（与首次提示用同一句：
                // 同一机制出现两种措辞，等于又变成两套规则）。
                let next_milestone = ((self.agent.last_memory_hint_at / 100_000) + 1) * 100_000;
                if ctx_tokens >= next_milestone {
                    self.agent.session.push_user_internal(
                        format!(
                            "[系统提示词] 上下文已使用 {}K / {}K tokens（{:.0}%）。如需跨会话保留结论，请在最终交付之前写入记忆。",
                            ctx_tokens / 1_000,
                            ctx_window / 1_000,
                            ctx_tokens as f64 / ctx_window as f64 * 100.0,
                        )
                    );
                    self.agent.last_memory_hint_at = next_milestone;
                }
            }
        }

        tracing::warn!("Max iterations reached");

        if kind == RunKind::Task {
            if let Some(ref hooks) = self.agent.hooks {
                hooks.run_session_end(&self.agent.session.id, false, "Max iterations reached");
            }
        }
        self.agent
            .session
            .push_assistant_internal(vec![crate::session::ContentBlock::Text {
                text: "达到最大迭代次数".to_string(),
                reasoning: None,
            }]);

        // Emit completion events so frontend can finalize (mood → success → idle)
        if let Some(ref emitter) = self.agent.exec_emitter {
            let total_duration = loop_start.elapsed().as_millis() as u64;
            let tool_calls_count =
                crate::state::SignalState::execution_tool_calls(self.agent.tools.signals());
            emitter.emit(NuphusEvent::HudUpdate {
                text: "达到最大迭代次数".into(),
                phase: "done".into(),
                step_kind: None,
            });
            emitter.emit(NuphusEvent::ExecutionCompleted {
                step_index: 0,
                output: crate::agent::events::StepOutput {
                    step_index: 0,
                    result_message: "达到最大迭代次数".into(),
                    artifacts: vec![],
                    tool_calls_count,
                },
                total_duration_ms: total_duration,
                total_calls: tool_calls_count,
                meta: Some({
                    let mut m = self.agent.turn_meta.clone();
                    m.finish(
                        total_duration,
                        tool_calls_count,
                        self.agent.session.context_occupancy(),
                    );
                    m
                }),
            });
            emitter.emit(NuphusEvent::LeaderDone {
                message: "达到最大迭代次数".into(),
            });
        }

        Ok(crate::AgentOutput {
            message: "达到最大迭代次数".to_string(),
            success: false,
            steps: self.agent.steps.clone(),
            retry_session: None,
        })
    }

    /// 轮中增量快照落盘（best-effort）：把当前会话完整快照写入 `sessions.snapshot` 列。
    ///
    /// 进入循环前首刷一次（session 已含用户消息、首次 LLM 请求之前），循环内
    /// 每 10 迭代或距上次落盘 ≥ 30s 再刷。执行期间 agent 已被 take() 出 runtime
    /// ctx（process.rs），锁只在任务开始/完成短暂持有：本方法只拿 DB 连接，
    /// 不获取任何 state 锁，无死锁面。写失败只 warn 不中断，绝不 prune。
    fn flush_session_snapshot(&self) {
        write_snapshot_best_effort(
            &self.agent.session.id,
            self.config.mode.as_str(),
            &self.agent.session,
        );
    }
}

// detect_frustration removed — replaced by LLM thinking-based emotion detection.
// Trigger: src/agent/prompt.rs (build_l2_leader) instructs LLM to read plugin/knowledge/nuphus-self/emotion_guide.md when needed.

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;

    /// 轮中快照触发条件（纯函数）：10 的倍数必刷、超 30s 必刷、都不满足不刷。
    #[test]
    fn should_flush_boundaries() {
        // 迭代数达 10 的倍数：无论距上次落盘多久都刷
        assert!(should_flush(10, Duration::ZERO));
        assert!(should_flush(20, Duration::from_secs(1)));
        assert!(should_flush(30, Duration::from_secs(0)));
        // iteration 0 亦命中倍数条件——为「进入循环前的首刷失败」提供即时重试
        assert!(should_flush(0, Duration::ZERO));
        // 不足 10 轮但距上次落盘 ≥ 30s（临界含 30s）：刷
        assert!(should_flush(5, Duration::from_secs(30)));
        assert!(should_flush(9, Duration::from_secs(31)));
        // 不足 10 轮且未超时：不刷
        assert!(!should_flush(1, Duration::ZERO));
        assert!(!should_flush(5, Duration::from_secs(29)));
        assert!(!should_flush(9, Duration::from_secs(29)));
    }

    /// 序列化失败路径：只 warn 不 panic（best-effort 语义）。
    /// Session 全为纯数据永不触发 serde 失败，用强制失败的 Serialize 替身覆盖该分支。
    #[test]
    fn write_snapshot_best_effort_serialize_failure_does_not_panic() {
        /// 序列化必然失败的测试替身——直接返回 Err 覆盖 warn 分支。
        struct Unserializable;

        impl serde::Serialize for Unserializable {
            fn serialize<S: serde::Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
                use serde::ser::Error as _;
                Err(S::Error::custom("injected serialization failure"))
            }
        }

        // serde 失败路径：只 warn 记录，不 panic、不触碰 DB
        write_snapshot_best_effort("injected-serialize-failure", "leader", &Unserializable);
        // 到达此处即未 panic
    }

    /// 落盘契约：upsert_snapshot 写入后 get_snapshot 读回且内容一致
    /// （轮中 flush 依赖的存储链路：序列化 → UPSERT → 读回 → 反序列化）。
    #[test]
    #[serial]
    fn snapshot_round_trip_upsert_get_consistent() {
        let mut session = crate::session::Session::new();
        session.push_user("轮中快照往返一致性测试".to_string());
        session.advance_turn();
        let id = session.id.clone();

        write_snapshot_best_effort(&id, "leader", &session);

        let (mode, json) = crate::store::session::get_snapshot(&id)
            .unwrap()
            .expect("快照应可读回");
        assert_eq!(mode, "leader");
        let restored: crate::session::Session =
            serde_json::from_str(&json).expect("快照 JSON 应可反序列化");
        assert_eq!(restored.id, id, "读回会话 id 应一致");
        assert_eq!(restored.len(), session.len(), "读回消息数应一致");
        assert!(
            restored
                .messages()
                .iter()
                .any(|m| m.text_content().contains("轮中快照往返一致性测试")),
            "读回内容应含用户消息"
        );
        // 恢复链可见性：列表路径应能列出该快照（shelf 预热 / 恢复依赖）
        let listed: Vec<String> = crate::store::session::list_snapshots(100)
            .unwrap()
            .into_iter()
            .map(|(id, _, _)| id)
            .collect();
        assert!(listed.contains(&id), "快照应出现在 list_snapshots");

        crate::store::session::delete_session(&id).unwrap();
    }
}
