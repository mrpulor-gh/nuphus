//! workflow_agent.rs — WorkflowAgent: 独立的工作流设计执行器
//!
//! mode=Workflow 时 Runtime 系统层直接路由到 WorkflowAgent，不经过 Leader。
//! WorkflowAgent 有独立身份提示词、独立 session（跨轮次持久）、复用 Runtime 全部基础设施。
//!
//! 与 SubTaskRunner 的关键区别：
//! - 多轮次持久（不是一次性 exec），session 在多次 run() 调用间存在
//! - 事件 source 用 "workflow" 而非 "exec"
//! - 工具集：排除 Leader 专属工具（planner_*/task_dispatch/leader_memory_update 等）
//! - 包含 desktop_*/browser_* 自动化工具（workflow 探索阶段需要）

use crate::agent::distill;
use crate::agent::events::{EventEmitter, NuphusEvent, StepOutput};
use crate::agent::exec_tool;
use crate::agent::pause::PauseDecision;
use crate::agent::reminders::{ReminderCategory, ReminderPriority, ReminderQueue};
use crate::runtime::protection::ProtectionGuard;
use crate::runtime::tool_lifecycle::ToolEndGuard;
use crate::runtime::RunKind;
use crate::{
    api::{ApiClient, AssistantEvent, MessageRequest},
    session::{ContentBlock, PromptSnapshot, Session},
    tools::ToolRegistry,
    AgentOutput, ToolCall, ToolResult,
};
use serde_json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// WorkflowAgent 配置
pub struct WorkflowAgentConfig {
    pub max_iterations: usize,
}

impl Default for WorkflowAgentConfig {
    fn default() -> Self {
        Self {
            // 每轮对话（一次 run()）的迭代上限：**与 Leader / ExecAgent 同一来源**。
            //
            // 2026-09-25 修正：此前这里是独立的 `180`（由外部 PR 夹带引入，提交标题还是
            // 「接入可选增强判断模型」），导致 WorkflowAgent 独自被压低 —— 一个长工作流
            // 跑到一半就被静默掐断，且与其他执行体口径不一致。
            //
            // 为什么直接引用 GoalType::MAX_ITERATIONS 而不是再抄一个数字：上限必须只有
            // 一个真相源。抄第二份就一定会再漂移一次（180 就是这么来的）。失控防护也不
            // 依赖这个值 —— `runtime::protection::ProtectionGuard` 独立负责死循环检测
            // （同工具+同参数连续 5 次、连续错误 2 次、同文件连续读 3/5/7 级），
            // 它才是防失控的机制；max_iterations 只是失控保险丝（1000 轮对真实任务
            // 实质等同不设限）。
            max_iterations: crate::agent::goal_types::GoalType::MAX_ITERATIONS,
        }
    }
}

/// WorkflowAgent — 独立的工作流设计执行器
///
/// 生命周期由 Runtime 管理：创建后存于 Runtime::workflow_agent，
/// mode=Workflow 时反复使用（跨轮次保持 session），mode 切走时冻结。
pub struct WorkflowAgent {
    pub(crate) llm: Arc<dyn ApiClient>,
    pub(crate) tools: ToolRegistry,
    pub(crate) config: WorkflowAgentConfig,
    /// 独立 session，跨轮次持久
    pub(crate) session: Session,
    pub(crate) emitter: Option<Arc<dyn EventEmitter>>,
    pub(crate) pause_flag: Option<Arc<AtomicBool>>,
    /// L0 prompt cache (stable for API prefix match)
    pub(crate) cached_prompt: Option<String>,
    /// Tool schemas cache (stable across iterations)
    pub(crate) cached_tools: Option<Vec<crate::api::ToolDefinition>>,
    /// Last round output text
    pub(crate) last_output: Option<String>,
    /// Sequential tool call counter (per round)
    pub(crate) tool_call_count: usize,
    /// Tool names used in current turn (for automatic memory storage)
    pub(crate) tools_used_this_turn: Vec<String>,
    /// Execution steps collected in current turn (for automatic memory storage)
    pub(crate) execution_steps: Vec<crate::memory::entry::PersistedStep>,
    /// Safety consecutive failure breaker
    pub(crate) safety_failures: u32,
    /// Reminder queue (persistent deviation reminders)
    pub(crate) reminders: ReminderQueue,
    /// Progressive warning level
    pub(crate) max_warning_injected: usize,
    /// Protection detection state
    pub(crate) protection: ProtectionGuard,
    /// Pending warnings buffer
    pub(crate) pending_warnings: Vec<String>,
    /// User requested stop via pause→terminate
    pub(crate) user_terminated: bool,
    /// Execution start time (per round)
    pub(crate) execution_started_at: std::time::Instant,
    /// 本轮元数据累加器（耗时 / token / 步数）——与 ReactAgent/SubTaskRunner
    /// 同一结构与口径，完成时作为 ExecutionCompleted.meta 下发。
    pub(crate) turn_meta: crate::agent::turn_meta::TurnMeta,
    /// Session refine counter（turn-end maybe_refine_session 分档计数用；
    /// in-loop 注入不再计数——整体替换后 token 清零、消息归 1，天然不循环）
    pub(crate) refine_count: u32,
    /// 执行身份（Task / Refine）。
    ///
    /// Refine 轮复用 `run()` 执行一次提炼，但整段跳过上下文预算（含 85% 硬止损）
    /// 与 per-turn 计数重置——否则会形成 `refine_in_loop → run → 迭代循环 →
    /// refine_in_loop` 的无界嵌套，每层实占一个栈帧，撑爆 tokio worker 栈。
    pub(crate) run_kind: RunKind,
    /// Refine threshold (inherited from Runtime config, same as Leader)
    pub(crate) large_force_threshold: f64,
    /// Model label for prompt building
    pub(crate) model_label: String,
    /// 主模型是否原生支持视觉（来自 ModelDef.supports_vision）。
    /// 决定 to_api_messages 是否以 image_url 直发主模型（supports_vision=false 时
    /// 图片保存为临时 BMP + 路径注入，Agent 按需调 desktop_vision，禁止把 image_url 发给不支持视觉的主模型）。
    pub(crate) supports_vision: bool,
    /// Custom user label for address rule (e.g. "大王")
    pub(crate) user_label: String,
    /// Custom assistant name (e.g. "丞相")
    pub(crate) assistant_name: String,
    /// Current tool permissions (inherited from Runtime, synced before each run)
    pub(crate) tool_permissions: crate::permissions::ToolPermissions,
    /// Workflow engine reference (injected by Runtime for workflow_run tool)
    pub(crate) workflow_engine: Option<Arc<tokio::sync::RwLock<crate::workflow::WorkflowEngine>>>,
    /// Message source marker ("desktop" | "mobile"), stamped on ExecutionStarted
    pub(crate) source: String,
    /// 内部流程标记（refine 用）：本轮 input 以 internal user 消息入 session（前端不显示），
    /// 且不重复 push（调用方已手动 push_user_internal）。
    pub(crate) internal_input: bool,
    /// 提炼轮禁工具开关（**代码级**）：true 时请求不携带 tools、tool_use 块被
    /// 剔除——in-loop refine 的提炼轮只能输出摘要（与 Leader ReactAgent 同构）。
    pub(crate) tools_suppressed: bool,
}

impl WorkflowAgent {
    /// Create a new WorkflowAgent
    pub fn new(
        llm: Arc<dyn ApiClient>,
        tools: ToolRegistry,
        emitter: Option<Arc<dyn EventEmitter>>,
        pause_flag: Option<Arc<AtomicBool>>,
        model_label: String,
        user_label: String,
        assistant_name: String,
        tool_permissions: crate::permissions::ToolPermissions,
        large_force_threshold: f64,
    ) -> Self {
        Self {
            llm,
            tools,
            config: WorkflowAgentConfig::default(),
            session: Session::new(),
            emitter,
            pause_flag,
            cached_prompt: None,
            cached_tools: None,
            last_output: None,
            tool_call_count: 0,
            tools_used_this_turn: Vec::new(),
            execution_steps: Vec::new(),
            safety_failures: 0,
            reminders: ReminderQueue::new(),
            max_warning_injected: 0,
            protection: ProtectionGuard::new(),
            pending_warnings: Vec::new(),
            user_terminated: false,
            execution_started_at: std::time::Instant::now(),
            turn_meta: crate::agent::turn_meta::TurnMeta::started(crate::utils::now_unix_ms()),
            refine_count: 0,
            run_kind: RunKind::Task,
            large_force_threshold,
            model_label,
            supports_vision: false,
            user_label,
            assistant_name,
            tool_permissions,
            workflow_engine: None,
            source: "desktop".to_string(),
            internal_input: false,
            tools_suppressed: false,
        }
        .apply_supports_vision()
    }

    /// 构造后用 model_label 初始化 supports_vision（与 set_model_label 同源）
    fn apply_supports_vision(mut self) -> Self {
        self.supports_vision =
            Self::resolve_supports_vision(&self.model_label, self.llm.provider_name());
        self
    }

    /// Set message source marker ("desktop" | "mobile"), called before each message round.
    /// Default "desktop"; the mobile HTTP entry sets "mobile" so events carry the origin.
    pub fn set_source(&mut self, source: &str) {
        self.source = source.to_string();
    }

    /// Emit event through shared emitter
    pub(crate) fn emit(&self, event: NuphusEvent) {
        if let Some(ref emitter) = self.emitter {
            emitter.emit(event);
        }
    }

    /// Set pause flag (shared from Runtime)
    pub fn set_pause_flag(&mut self, flag: Option<Arc<AtomicBool>>) {
        self.pause_flag = flag;
    }

    /// Set event emitter
    pub fn set_emitter(&mut self, emitter: Option<Arc<dyn EventEmitter>>) {
        self.emitter = emitter;
    }

    /// Take event emitter (refine 等内部流程临时静默用，run 后 restore)
    pub fn take_emitter(&mut self) -> Option<Arc<dyn EventEmitter>> {
        self.emitter.take()
    }

    /// 标记本轮 input 为内部流程（refine）：input 以 internal user 消息入 session（前端不显示），
    /// 且 run 内不再重复 push（调用方已手动 push_user_internal）。
    pub fn set_internal_input(&mut self, internal: bool) {
        self.internal_input = internal;
    }

    /// Set model label (for prompt building)
    pub fn set_model_label(&mut self, label: String) {
        // label 只影响展示；视觉能力判定的实例身份以持有的 client 为准
        self.supports_vision = Self::resolve_supports_vision(&label, self.llm.provider_name());
        self.model_label = label;
    }

    /// Current model label (for change detection across turns)
    pub fn model_label(&self) -> &str {
        &self.model_label
    }

    /// Replace the underlying LLM client + model label when agent-level model changes.
    /// Keeps session (cross-turn context), invalidates prompt/tool caches
    /// (prompt content is model-dependent).
    pub fn set_llm(&mut self, llm: Arc<dyn ApiClient>, model_label: String) {
        self.supports_vision = Self::resolve_supports_vision(&model_label, llm.provider_name());
        self.llm = llm;
        self.model_label = model_label;
        self.drop_prompt_prefix_cache();
        self.session.clear_prompt_snapshot();
    }

    /// Enable or disable the enhanced decision layer for this WorkflowAgent.
    /// Semantic UIA tools stay available in both modes; only the enhanced
    /// `desktop_agent_step` schema is added or removed.
    pub fn set_enhanced_mode(&mut self, enabled: bool) {
        if self.tools.enhanced_mode() != enabled {
            self.tools.set_enhanced_mode(enabled);
            // 工具集变化 → 旧快照的 tools/system_prompt 均不再成立；
            // 由 prepare_session_prompt_snapshot 的 tools 比对兜底拒绝。
            self.drop_prompt_prefix_cache();
        }
    }

    pub fn enhanced_mode(&self) -> bool {
        self.tools.enhanced_mode()
    }

    /// 从 model registry 解析主模型是否原生支持视觉（与 RuntimeBuilder 同源逻辑）。
    ///
    /// provider 取自 client 自带身份（`ApiClient::provider_name`，段名）——
    /// 当前生效实例的权威；不查 `[last_model]` 影子表反查。
    fn resolve_supports_vision(model_label: &str, provider: &str) -> bool {
        let provider = if provider.is_empty() {
            None
        } else {
            Some(provider)
        };
        crate::config::load_registry()
            .ok()
            .map(|r| {
                crate::config::resolve_capability(
                    &r,
                    provider,
                    model_label,
                    |m| m.supports_vision,
                    false,
                )
            })
            .unwrap_or(false)
    }

    fn current_vision_model(&self) -> Option<String> {
        match crate::config::resolve_vision_strategy() {
            crate::config::VisionStrategy::Capability(name) => Some(name),
            crate::config::VisionStrategy::Main => Some(self.model_label.clone()),
            crate::config::VisionStrategy::None => None,
        }
    }

    fn snapshot_matches(
        &self,
        snapshot: &PromptSnapshot,
        tools: &[crate::api::ToolDefinition],
    ) -> bool {
        snapshot.provider == self.llm.provider_name()
            && snapshot.model == self.model_label
            && snapshot.mode == "workflow"
            && snapshot.project_path == crate::utils::active_project().map(|(_, dir)| dir)
            && snapshot.supports_vision
                == Self::resolve_supports_vision(&self.model_label, self.llm.provider_name())
            && snapshot.vision_model == self.current_vision_model()
            && snapshot.tools == tools
    }

    /// 只丢弃内存里的运行时构建缓存（不动会话快照）。
    pub fn drop_prompt_prefix_cache(&mut self) {
        self.cached_prompt = None;
        self.cached_tools = None;
    }

    pub(crate) fn prepare_session_prompt_snapshot(&mut self) {
        let Some(snapshot) = self.session.prompt_snapshot().cloned() else {
            return;
        };
        let tools = self.get_filtered_schemas();
        if !self.snapshot_matches(&snapshot, &tools) {
            self.drop_prompt_prefix_cache();
            self.session.clear_prompt_snapshot();
            return;
        }
        self.cached_prompt = Some(snapshot.system_prompt);
        self.cached_tools = Some(snapshot.tools);
        tracing::info!("[PromptSnapshot] restored workflow prompt prefix");
    }

    pub(crate) fn capture_session_prompt_snapshot(&mut self) {
        if self.session.prompt_snapshot().is_some() {
            return;
        }
        let (Some(system_prompt), Some(tools)) =
            (self.cached_prompt.clone(), self.cached_tools.clone())
        else {
            return;
        };
        self.session.set_prompt_snapshot(PromptSnapshot {
            system_prompt,
            tools,
            provider: self.llm.provider_name().to_string(),
            model: self.model_label.clone(),
            mode: "workflow".to_string(),
            project_path: crate::utils::active_project().map(|(_, dir)| dir),
            // workflow 无 Custom 卡片概念，恒为 None
            custom_agent_id: None,
            supports_vision: Self::resolve_supports_vision(
                &self.model_label,
                self.llm.provider_name(),
            ),
            vision_model: self.current_vision_model(),
            tenets_section: crate::agent::prompt::tenets_section(),
        });
        tracing::info!("[PromptSnapshot] captured workflow prompt prefix");
    }

    pub(crate) fn inject_tenet_update(&mut self) -> bool {
        let current = crate::agent::prompt::tenets_section();
        let previous = match self.session.prompt_snapshot() {
            Some(snapshot) => snapshot.tenets_section.clone(),
            None => return false,
        };
        if previous == current {
            return false;
        }
        self.session
            .push_user_internal(crate::agent::prompt::format_tenet_update(&current));
        self.session.set_prompt_snapshot_tenets(current);
        tracing::info!(
            "[PromptSnapshot] injected workflow tenet update ({} -> {} chars)",
            previous.len(),
            self.session
                .prompt_snapshot()
                .map(|s| s.tenets_section.len())
                .unwrap_or(0)
        );
        true
    }

    /// Drop the cached system prompt (project-scoped tenets/memory changed).
    pub fn invalidate_prompt_cache(&mut self) {
        self.drop_prompt_prefix_cache();
        self.session.clear_prompt_snapshot();
    }

    pub fn invalidate_prompt_cache_for_project(&mut self, project: Option<&str>) {
        self.drop_prompt_prefix_cache();
        let unchanged = self
            .session
            .prompt_snapshot()
            .map(|snapshot| snapshot.project_path.as_deref() == project)
            .unwrap_or(false);
        if !unchanged {
            self.session.clear_prompt_snapshot();
        }
    }
    /// Update user/assistant names and invalidate prompt cache
    pub fn set_names(&mut self, user_label: String, assistant_name: String) {
        if self.user_label != user_label || self.assistant_name != assistant_name {
            self.drop_prompt_prefix_cache();
            self.session.clear_prompt_snapshot();
        }
        self.user_label = user_label;
        self.assistant_name = assistant_name;
    }

    /// Sync tool permissions from Runtime (called before each run)
    pub fn set_tool_permissions(&mut self, perms: crate::permissions::ToolPermissions) {
        self.tool_permissions = perms;
    }

    /// Inject workflow engine for workflow_run tool support
    pub fn set_workflow_engine(
        &mut self,
        engine: Arc<tokio::sync::RwLock<crate::workflow::WorkflowEngine>>,
    ) {
        self.workflow_engine = Some(engine);
    }

    /// Get a reference to the WorkflowAgent's session
    pub fn session(&self) -> &Session {
        &self.session
    }

    /// Get a mutable reference to the WorkflowAgent's session
    pub fn session_mut(&mut self) -> &mut Session {
        &mut self.session
    }

    /// Get the refine count
    pub fn refine_count(&self) -> u32 {
        self.refine_count
    }

    /// Increment the refine count
    pub fn inc_refine_count(&mut self) {
        self.refine_count += 1;
    }

    /// Sync emitter, names, tool permissions, and workflow engine before run
    pub fn sync_before_run(
        &mut self,
        emitter: Option<Arc<dyn EventEmitter>>,
        user_label: &str,
        assistant_name: &str,
        tool_permissions: crate::permissions::ToolPermissions,
        workflow_engine: Option<Arc<tokio::sync::RwLock<crate::workflow::WorkflowEngine>>>,
    ) {
        self.set_emitter(emitter);
        self.set_names(user_label.to_string(), assistant_name.to_string());
        self.set_tool_permissions(tool_permissions);
        if let Some(engine) = workflow_engine {
            self.set_workflow_engine(engine);
        }
    }

    /// Inject workflow memory tail from workflow-memory.md（append 日志，最新条目）
    pub fn inject_memory_snapshot(&mut self) {
        if self.session.is_empty() {
            let wmem_path = crate::utils::nuphus_data_dir().join("workflow-memory.md");
            if wmem_path.exists() {
                if let Ok(content) = std::fs::read_to_string(&wmem_path) {
                    // append 日志：只注入最新条目 tail（≤2000 字符），与 Leader memory journal 注入一致
                    let tail = crate::utils::memory_journal_tail(&content, 2000);
                    let trimmed = tail.trim();
                    if !trimmed.is_empty() {
                        self.session.push_user_internal(format!(
                            "=== 历史工作流记忆（来自 workflow-memory.md，追加式日志，最新即所读）===\n{trimmed}\n\n当前 session id：{}\n记忆快照文件：read {}（追加式日志，tail 即最新）\n> 更新用 workflow_memory_update；跨会话检索用 memory_search / memory_recent",
                            self.session.id,
                            wmem_path.display()
                        ));
                        tracing::info!("[WORKFLOW-MEMORY] Injected workflow-memory.md snapshot");
                    }
                }
            }
        }
    }

    /// Session refinement check — called from spawned-task post-processing
    /// after the agent has been put back to state.runtime.
    pub async fn maybe_refine_session(
        &mut self,
        context_window: usize,
        large_force_threshold: f64,
        emitter: Option<&dyn EventEmitter>,
    ) {
        distill::maybe_refine_session(
            &mut self.session,
            context_window,
            large_force_threshold,
            emitter,
            &mut self.refine_count,
        )
        .await;
    }

    /// Build tool schemas — WorkflowAgent 的工具集已在构造时由 ToolRegistry::work_agent() 过滤，
    /// 此处直接取全量，无需二次过滤（LEADER_ONLY 工具本就不在其中）。
    fn get_filtered_schemas(&self) -> Vec<crate::api::ToolDefinition> {
        self.tools.get_schemas()
    }

    /// Build system prompt (cached)
    fn build_system_prompt(&mut self) -> String {
        if self.cached_prompt.is_none() {
            // prompt 内的工具段只渲染「分组 + 工具名」（与 Leader 同一契约）：
            // 完整 schema 只由请求的 API tools 字段下发一次。此处传本体 schema
            // 切片，既供名字渲染，也供桌面能力探测（不能传已渲染的字符串）。
            let tools = self.get_filtered_schemas();
            // Check vision availability: capabilities.vision > main model supports_vision > none
            let vision_model = self.current_vision_model();
            // 主模型 supports_vision：统一消歧入口（经 resolve_supports_vision 同源）
            let main_supports_vision =
                Self::resolve_supports_vision(&self.model_label, self.llm.provider_name());
            self.cached_prompt = Some(crate::agent::prompt::build_workagent_prompt(
                &self.model_label,
                Some(self.llm.provider_name()),
                main_supports_vision,
                &tools,
                &self.user_label,
                &self.assistant_name,
                vision_model.as_deref(),
            ));
        }
        self.cached_prompt
            .as_ref()
            .expect("cached_prompt set to Some just above in this function")
            .clone()
    }
}

// ── Execution loop ──

impl WorkflowAgent {
    /// Run WorkflowAgent on user input (multi-round: appends to existing session)
    ///
    /// Returns AgentOutput with success status and result message.
    pub async fn run(
        &mut self,
        input: &str,
        images: &Option<Vec<String>>,
        cancel_flag: &AtomicBool,
    ) -> crate::Result<AgentOutput> {
        self.execution_started_at = std::time::Instant::now();
        self.tool_call_count = 0;
        self.tools_used_this_turn.clear();
        self.execution_steps.clear();
        // ── 执行态：进入主循环 → Running（追加指令可被本轮迭代边界 drain）──
        // Worker（workflow 模式）顶层主循环；Finalizing 由轮次所有者（process.rs）在
        // run() 返回后、收尾工作之前置位。转换规则见 nuphus::state::ExecutionStage。
        crate::state::SignalState::set_execution_stage(
            self.tools.signals(),
            crate::state::ExecutionStage::Running,
        );
        // 新任务开始时清空上一任务残留的追加指令队列（防跨任务泄漏，与 react_loop 入口一致）
        crate::state::SignalState::write(self.tools.signals())
            .append_queue
            .clear();
        // 首轮注入 workflow 记忆 tail（session 为空时生效，同会话仅一次）
        self.inject_memory_snapshot();
        // Advance turn counter for memory tracking (consistent with Leader)
        self.session.advance_turn();
        // refine_count 仅用于日志诊断（不设次数上限）：仅任务轮归零，保持
        // per-turn 语义；提炼内部 run 继承外层计数。
        if self.run_kind == RunKind::Task {
            self.refine_count = 0;
        }
        self.max_warning_injected = 0;
        self.user_terminated = false;
        self.pending_warnings.clear();
        self.prepare_session_prompt_snapshot();
        // 原则变更通知须排在用户提问之前入 session（顺序见 react_loop 同名注释）
        self.inject_tenet_update();

        // 1. Push user input (with optional images) to our session
        // internal_input=true（refine 内部流程）：调用方已手动 push_user_internal，此处跳过
        if !self.internal_input {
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
                        let final_url = if url.starts_with("data:image/bmp") {
                            crate::utils::convert_bmp_data_url_to_png(url).unwrap_or_else(|e| {
                                tracing::warn!("[WA] BMP→PNG 转换失败: {e}，使用原始 URL");
                                url.clone()
                            })
                        } else {
                            url.clone()
                        };
                        blocks.push(ContentBlock::Image { url: final_url });
                    }
                    self.session.push_user_blocks(blocks);
                } else {
                    self.session.push_user(input.to_string());
                }
            } else {
                self.session.push_user(input.to_string());
            }
            // 对齐 Runtime.run()（loop.rs:668）：user 消息广播供手机端 pending 确认 + 桌面端气泡渲染。
            // 置于 if !self.internal_input 块内：refine 内部流程（internal_input=true）不发——
            // refine 消息不显示在前端历史，与 extract_history 过滤 internal 一致
            self.emit(NuphusEvent::UserMessageReceived {
                content: input.to_string(),
                source: self.source.clone(),
                images: images.clone().unwrap_or_default(),
            });
        }

        // 2. Emit lifecycle events
        // 轮次开始：记下起点与「开始时上下文占用」，结束时才算得出本轮增量
        // （会话是新建的，此刻占用≈0；内部 refine  resume 时则带上既有占用）
        let turn_start = crate::utils::now_unix_ms();
        self.turn_meta = crate::agent::turn_meta::TurnMeta::started(turn_start);
        self.turn_meta
            .set_context_start(self.session.context_occupancy());
        self.emit(NuphusEvent::ExecutionStarted {
            step_index: 0,
            goal: input.chars().take(120).collect(),
            tools: self.tools.tool_names(),
            source: self.source.clone(),
            mode: "workflow".to_string(),
            session_id: Some(self.session.id.clone()),
            turn_id: Some(self.session.turn_count.to_string()),
            started_at_ms: Some(crate::utils::now_unix_ms()),
        });

        let mut user_requested_stop = false;
        // ── 跨迭代 text 边界分隔 ──
        // 与 leader 共用 agent::common::TextBoundary 唯一实现：前端对
        // llm_text_delta 纯字符串拼接，迭代边界只能由后端补。禁止另写一套。
        let text_boundary = crate::agent::common::TextBoundary::new();

        for iteration in 0..self.config.max_iterations {
            if cancel_flag.load(Ordering::SeqCst) {
                self.emit(NuphusEvent::Error {
                    code: "cancelled".to_string(),
                    message: "任务已被用户中断".to_string(),
                    retryable: false,
                    from_subtask: false,
                });
                // 封口未配对的 ToolUse 再落记忆：下一轮模型据此知道手停在哪一步、
                // 那一步没有产出，不会在「我做过但历史上没有」的错位上继续推理。
                self.session.seal_interrupted_tools();
                self.store_turn_memory(input, "任务已被用户中断", false);
                return Ok(AgentOutput {
                    success: false,
                    message: "任务已被用户中断".to_string(),
                    steps: vec![],
                    retry_session: None,
                });
            }

            // ── Immediate append queue: WorkflowAgent is the active consumer ──
            let active_appends = {
                let mut signals = crate::state::SignalState::write(self.tools.signals());
                std::mem::take(&mut signals.append_queue)
            };
            if !active_appends.is_empty() {
                self.session.push_user_internal(
                    crate::mobile_append::format_mobile_append_section(&active_appends),
                );
                // 最新用户意图高于旧探索计划。清掉可能继续推动旧路径的提醒，并把
                // 本次追加作为最近、持续两轮的最高优先级纠偏注入。
                self.reminders.clear_all();
                self.reminders.enqueue(
                    crate::mobile_append::format_mobile_append_priority(&active_appends),
                    2,
                    ReminderPriority::Critical,
                    ReminderCategory::DeviationCorrect,
                );
                self.emit(crate::agent::events::NuphusEvent::AppendQueueUpdated {
                    messages: vec![],
                });
            }

            // ── Pause check ──
            if let Some(ref pause_flag) = self.pause_flag {
                if pause_flag.load(Ordering::SeqCst) {
                    let action_id = crate::agent::pause::get_pause_action_id(self.tools.signals())
                        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                    let skip_emit =
                        crate::agent::pause::peek_pause_decision(self.tools.signals(), &action_id)
                            .is_some();
                    if !skip_emit {
                        self.emit(NuphusEvent::ExecutionPaused {
                            action_id: action_id.clone(),
                        });
                    }
                    let decision = crate::agent::pause::wait_for_pause_decision_global(
                        self.tools.signals(),
                        &action_id,
                        cancel_flag,
                    )
                    .await;
                    pause_flag.store(false, Ordering::SeqCst);
                    match decision {
                        PauseDecision::Continue => {
                            tracing::info!("[WORKFLOW-PAUSE] User chose to continue");
                        }
                        PauseDecision::Append(instr) => {
                            tracing::info!("[WORKFLOW-PAUSE] User appended instruction");
                            // 对齐 leader react_loop 追加语义：追加指令以 [APPEND] internal
                            // 段进 LLM 上下文（不显示为 user 气泡、不切割对话流），
                            // 与迭代边界 append_queue drain 同一格式（session.rs 过滤规则一致）。
                            self.session.push_user_internal(
                                crate::mobile_append::format_mobile_append_section(&[instr]),
                            );
                        }
                        PauseDecision::Terminate => {
                            tracing::info!("[WORKFLOW-PAUSE] User chose to terminate");
                            self.session.push_user_internal(
                                "⚠ 用户要求立即停止当前操作。请立即整理已有成果，输出你已完成的内容和当前状态。不要继续执行任何工具调用。".to_string()
                            );
                            user_requested_stop = true;
                            self.user_terminated = true;
                        }
                    }
                }
            }

            self.session.strip_incomplete_tools();

            // 统一共享追加队列：每轮只从 SignalState::append_queue 取一次。
            let active_appends = {
                let mut signals = crate::state::SignalState::write(self.tools.signals());
                std::mem::take(&mut signals.append_queue)
            };
            if !active_appends.is_empty() {
                self.session.push_user_internal(
                    crate::mobile_append::format_mobile_append_section(&active_appends),
                );
                self.reminders.clear_all();
                self.reminders.enqueue(
                    crate::mobile_append::format_mobile_append_priority(&active_appends),
                    2,
                    ReminderPriority::Critical,
                    ReminderCategory::DeviationCorrect,
                );
            }

            // ── 上下文预算：执行中防溢出（两级，与 Leader 同机制，2026-10-25 定权）──
            // 1) force 线（分档 75/80/50–80 可调）：渐进警告 + 软劝导——模型
            //    自己收敛，本轮结束即 turn-end 正常 refine（**不接力**；
            //    turn-end 的 50%（50%–80% 可设）强制 refine 是独立且正常的
            //    既有链路，本检查点不替代、不影响它）；
            // 2) 85% 绝对硬线：唯一保命线与**唯一接力点**——当场提炼（代码级
            //    禁工具）、accumulate 压缩后本迭代继续，任务从摘要接续。
            // 未越线维持原有渐进警告（inject_context_warning）与 FORBID break 语义。
            // 提炼轮（RunKind::Refine）整段跳过上下文预算：提炼本身就在高水位下
            // 产出摘要，若参与 85% 硬止损会再次触发提炼自己 → 无界嵌套 → 栈溢出。
            if self.run_kind == RunKind::Task {
                if let Some(ctx_window) = crate::agent::goal_types::try_get_context_window_for(
                    self.llm.model_name(),
                    Some(self.llm.provider_name()),
                ) {
                    // 判据水位与界面 ctx / Leader 检查点同口径（2026-10-31）：
                    // 官方 input + output（`context_watermark`），无官方读数才回落估算。
                    let usage = self.session.context_watermark();
                    if usage > 0 {
                        let ratio = usage as f64 / ctx_window as f64;
                        // 不设提炼次数上限：RunKind::Refine 已从结构上禁止嵌套。
                        if ratio >= 0.85 {
                            // 85% 硬止损：当场提炼 + 压缩 + 就地续跑（唯一接力点）。
                            // 提炼失败 → 降级渐进警告 / FORBID break（衔接老语义）。
                            tracing::warn!(
                                "[REFINE] workflow 85% hard stop: {}/{} ({:.1}%) — in-loop refine",
                                usage,
                                ctx_window,
                                ratio * 100.0
                            );
                            if !self.refine_in_loop(cancel_flag).await {
                                if self.inject_context_warning() {
                                    // Forbidden warning injected, give LLM one more chance
                                } else if self.max_warning_injected >= 4 {
                                    tracing::warn!(
                                        "[WORKFLOW-FORBID] Context watermark exceeded limit"
                                    );
                                    break;
                                }
                            }
                        } else if self.inject_context_warning() {
                            // 渐进警告（60/75/88/95% 四档劝导文案）——force 线以内
                            // 各档软劝导由它承担，给模型自己收敛的机会，不接力。
                        } else if self.max_warning_injected >= 4 {
                            tracing::warn!("[WORKFLOW-FORBID] Context watermark exceeded limit");
                            break;
                        }
                    }
                }
            }

            // ── LLM call with real-time streaming ──
            let mut timing = StreamTiming::default();
            let events = self
                .llm_stream_with_streaming(cancel_flag, &text_boundary, &mut timing)
                .await?;
            if cancel_flag.load(Ordering::SeqCst) {
                continue; // Report cancellation at the next loop boundary; do not dispatch.
            }

            let assistant_blocks = self.process_events(events, &timing);

            // Text and reasoning already emitted in real-time during streaming
            // (TextDelta via process_text_delta, Reasoning via direct forward).
            // Only emit_exec preview for final text block.

            self.emit(NuphusEvent::ExecutionProgress {
                iteration: iteration as u32 + 1,
                max_iterations: self.config.max_iterations as u32,
                tool_calls_so_far: crate::state::SignalState::execution_tool_calls(
                    self.tools.signals(),
                ),
            });
            if cancel_flag.load(Ordering::SeqCst) {
                continue;
            }

            if assistant_blocks.is_empty() {
                continue;
            }

            // 提炼轮（tools_suppressed）代码级禁工具第二道保险：请求已不带
            // tools，仍可能从 XML content tag 产生 tool_use——按空 tool_calls
            // 处理（下方 filtered_blocks 自动剔除全部 ToolUse 块），只留文本。
            let tool_calls = if self.tools_suppressed {
                Vec::new()
            } else {
                crate::agent::common::extract_tool_calls(&assistant_blocks)
            };

            let valid_ids: std::collections::HashSet<&str> =
                tool_calls.iter().map(|c| c.id.as_str()).collect();
            let filtered_blocks: Vec<ContentBlock> = assistant_blocks
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::ToolUse { id, .. } if !valid_ids.contains(id.as_str()) => None,
                    _ => Some(b.clone()),
                })
                .collect();

            // ── No tool calls → return result ──
            if tool_calls.is_empty() {
                self.session.push_assistant(filtered_blocks);
                let text = assistant_blocks
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::Text { text, .. } => Some(text.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("");
                let result_msg = text.trim().to_string();
                let result_msg = if result_msg.is_empty() && self.tool_call_count > 0 {
                    format!("任务完成，共执行 {} 次工具调用", self.tool_call_count)
                } else {
                    result_msg
                };
                let total_duration = self.execution_started_at.elapsed().as_millis() as u64;
                let total_tool_calls =
                    crate::state::SignalState::execution_tool_calls(self.tools.signals());
                self.last_output = Some(result_msg.clone());
                self.emit(NuphusEvent::ExecutionCompleted {
                    step_index: 0,
                    output: StepOutput {
                        step_index: 0,
                        result_message: result_msg.clone(),
                        artifacts: vec![],
                        tool_calls_count: total_tool_calls,
                    },
                    total_duration_ms: total_duration,
                    total_calls: total_tool_calls,
                    meta: Some({
                        let mut m = self.turn_meta.clone();
                        m.finish(
                            total_duration,
                            total_tool_calls,
                            self.session.context_occupancy(),
                        );
                        m
                    }),
                });
                self.store_turn_memory(input, &result_msg, true);
                return Ok(AgentOutput {
                    success: true,
                    message: result_msg,
                    steps: vec![],
                    retry_session: None,
                });
            }

            // User requested stop + LLM still returns tools → skip execution
            if user_requested_stop {
                self.session.push_assistant(filtered_blocks);
                let text = assistant_blocks
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::Text { text, .. } => Some(text.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("");
                let result_msg = if text.trim().is_empty() {
                    "操作已停止".to_string()
                } else {
                    text.trim().to_string()
                };
                let total_duration = self.execution_started_at.elapsed().as_millis() as u64;
                let total_tool_calls =
                    crate::state::SignalState::execution_tool_calls(self.tools.signals());
                self.last_output = Some(result_msg.clone());
                self.emit(NuphusEvent::ExecutionCompleted {
                    step_index: 0,
                    output: StepOutput {
                        step_index: 0,
                        result_message: result_msg.clone(),
                        artifacts: vec![],
                        tool_calls_count: total_tool_calls,
                    },
                    total_duration_ms: total_duration,
                    total_calls: total_tool_calls,
                    meta: Some({
                        let mut m = self.turn_meta.clone();
                        m.finish(
                            total_duration,
                            total_tool_calls,
                            self.session.context_occupancy(),
                        );
                        m
                    }),
                });
                // ── Session distillation before user stop exit ──
                if let Some(ctx_window) = crate::agent::goal_types::try_get_context_window_for(
                    self.llm.model_name(),
                    Some(self.llm.provider_name()),
                ) {
                    distill::maybe_refine_session(
                        &mut self.session,
                        ctx_window,
                        self.large_force_threshold,
                        self.emitter.as_deref(),
                        &mut self.refine_count,
                    )
                    .await;
                }
                self.store_turn_memory(input, &result_msg, true);
                return Ok(AgentOutput {
                    success: true,
                    message: result_msg,
                    steps: vec![],
                    retry_session: None,
                });
            }

            // ── Has tool calls: push to session, then execute ──
            self.session.push_assistant(assistant_blocks);

            // ── Sequential tool execution (workflow design is deliberation-heavy) ──
            let mut protection_warnings: Vec<String> = Vec::new();

            for call in &tool_calls {
                if cancel_flag.load(Ordering::SeqCst) {
                    break;
                }
                self.tool_call_count += 1;
                // 步数由后端累加（SignalState），前端只读快照、绝不自己数
                crate::state::SignalState::inc_execution_tool_calls(self.tools.signals());
                self.emit(NuphusEvent::ToolCallStart {
                    call_id: call.id.clone(),
                    tool_name: call.tool.clone(),
                    params: call.params.clone(),
                    iteration: iteration as u32,
                    from_task: false,
                });
                // Start 之后立刻挂守卫：本 call 的任何早退（含下方 continue 与
                // 提前 return）都由 Drop 补一条 stub End，HUD 活跃集不泄漏。
                let mut end_guard = ToolEndGuard::arm(
                    self.emitter.as_ref(),
                    &call.id,
                    &call.tool,
                    std::time::Instant::now(),
                );

                // Protection check
                let alert = self.protection.check_pre_call(call);
                if let Some(ref a) = alert {
                    tracing::warn!("[WORKFLOW-PROTECT] {}: tool={}", a.label(), call.tool);
                    protection_warnings.push(a.to_session_warning());
                }

                // Safety check (permissions + security guard)
                if let Some(err_result) = self.check_tool_safety(call, cancel_flag).await {
                    self.emit(NuphusEvent::ToolCallEnd {
                        call_id: call.id.clone(),
                        tool_name: call.tool.clone(),
                        success: false,
                        duration_ms: 0,
                        output_preview: String::new(),
                        output_full_size: 0,
                        is_truncated: false,
                        error: err_result.error.clone(),
                        from_task: false,
                    });
                    end_guard.disarm(); // 上面已发真实 End，勿再补

                    match exec_tool::breaker_check(self.safety_failures) {
                        exec_tool::BreakerAction::Halt => {
                            tracing::error!(
                                "[WORKFLOW-BREAKER] {} consecutive safety failures, aborting",
                                self.safety_failures
                            );
                            self.session.strip_incomplete_tools();
                            // 失败必须发收敛事件（同最大迭代出口模式）：前端依赖
                            // execution_error 复位执行态；仅落 output 会让界面停在执行中。
                            self.emit(NuphusEvent::ExecutionError {
                                step_index: 0,
                                error: format!(
                                    "执行中止: 连续 {} 次安全检查未通过",
                                    self.safety_failures
                                ),
                            });
                            return Ok(AgentOutput {
                                success: false,
                                message: format!(
                                    "执行中止: 连续 {} 次安全检查未通过",
                                    self.safety_failures
                                ),
                                steps: vec![],
                                retry_session: None,
                            });
                        }
                        exec_tool::BreakerAction::Warn | exec_tool::BreakerAction::Restrict => {
                            if let Some(msg) = exec_tool::breaker_message(self.safety_failures) {
                                // 系统安全警告走 internal（与 react_loop 对齐）：
                                // 进 LLM 上下文，但不显示为用户气泡、不切割流式气泡
                                self.session.push_user_internal(msg);
                            }
                        }
                        exec_tool::BreakerAction::None => {}
                    }

                    if let Some(ref a) = self.protection.check_post_call(call) {
                        protection_warnings.push(a.to_session_warning());
                    }
                    self.session.push_tool_result(
                        call.id.clone(),
                        err_result.error.clone().unwrap_or_default(),
                        true,
                    );
                    continue;
                }

                // ── Execute tool ──
                let start = std::time::Instant::now();

                // Inject session_id for workflow_memory_update
                let exec_params = if call.tool == "workflow_memory_update" {
                    let mut p = call.params.clone();
                    if let serde_json::Value::Object(ref mut map) = p {
                        map.insert(
                            "session_id".to_string(),
                            serde_json::Value::String(self.session.id.clone()),
                        );
                    }
                    p
                } else {
                    call.params.clone()
                };

                // ── workflow_validate: 静态编译检查 ──
                let mut result = if call.tool == "workflow_validate" {
                    let raw_id = call.params.get("id").and_then(|v| v.as_str()).unwrap_or("");
                    match self.workflow_engine.as_ref() {
                        Some(engine) => {
                            // 热刷新
                            {
                                if let Err(e) = engine.read().await.store.load_all().await {
                                    tracing::warn!("workflow_validate 热刷新失败: {}", e);
                                }
                            }
                            let engine_r = engine.read().await;
                            let tools_schemas = self.tools.get_schemas();
                            match engine_r.store.get(raw_id).await {
                                Some(wf) => {
                                    let report = crate::workflow::compiler::Compiler::validate_workflow_with_tools(&wf, &tools_schemas);
                                    let json = serde_json::json!({
                                        "passed": report.passed,
                                        "errors": report.errors,
                                        "warnings": report.warnings,
                                    });
                                    crate::ToolResult::success(json.to_string())
                                }
                                None => crate::ToolResult::failure(
                                    engine_r
                                        .store
                                        .validation_load_error(raw_id)
                                        .await
                                        .unwrap_or_else(|| {
                                            format!("Workflow '{}' not found", raw_id)
                                        }),
                                ),
                            }
                        }
                        None => {
                            crate::ToolResult::failure("workflow_engine not injected".to_string())
                        }
                    }
                // ── workflow_run: delegate to WorkflowEngine ──
                } else if call.tool == "workflow_run" {
                    let raw_id = call.params.get("id").and_then(|v| v.as_str()).unwrap_or("");
                    let inputs: Option<std::collections::HashMap<String, serde_json::Value>> = call
                        .params
                        .get("inputs")
                        .and_then(|v| v.as_object())
                        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect());
                    match self.workflow_engine.as_ref() {
                        Some(engine) => {
                            // 热刷新：确保最新工作流被加载
                            {
                                if let Err(e) = engine.read().await.store.load_all().await {
                                    tracing::warn!("workflow_run 热刷新失败: {}", e);
                                }
                            }
                            let workflow_id = {
                                let engine_r = engine.read().await;
                                let summaries = engine_r.store.list().await;
                                if summaries.iter().any(|s| s.id == raw_id) {
                                    raw_id.to_string()
                                } else {
                                    let matched: Vec<_> = summaries
                                        .iter()
                                        .filter(|s| s.id.contains(raw_id))
                                        .collect();
                                    if matched.len() == 1 {
                                        matched[0].id.clone()
                                    } else if matched.len() > 1 {
                                        let err_msg = format!("workflow_run: ambiguous id '{}' matches {} workflows: {}",
                                            raw_id, matched.len(),
                                            matched.iter().map(|s| s.id.as_str()).collect::<Vec<_>>().join(", "));
                                        self.store_turn_memory(input, &err_msg, false);
                                        return Ok(AgentOutput {
                                            success: false,
                                            message: err_msg,
                                            steps: vec![],
                                            retry_session: None,
                                        });
                                    } else {
                                        raw_id.to_string()
                                    }
                                }
                            };
                            // Inject LLM client + ToolRegistry for ChatAgent step support (write lock briefly)
                            {
                                let mut engine_w = engine.write().await;
                                engine_w.set_llm_client(self.llm.clone());
                                engine_w.set_tools(Arc::new(self.tools.clone()));
                            }
                            // Acquire read lock for execution (allows concurrent pause/cancel)
                            let engine_r = engine.read().await;
                            let tool_schemas = engine_r.tools().map(|t| t.get_schemas());
                            let tool_exec = |tool: String, params: serde_json::Value| {
                                let tools = &self.tools;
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
                                    if result.success {
                                        Ok(result.output.unwrap_or_default())
                                    } else {
                                        Err(result.error.unwrap_or_default())
                                    }
                                }
                            };
                            let exec_result = engine_r
                                .execute_workflow(
                                    &workflow_id,
                                    tool_exec,
                                    tool_schemas,
                                    self.emitter.as_deref(),
                                    inputs,
                                    false,
                                    crate::workflow::WorkflowRunSource::Agent {
                                        owner: crate::runtime::Mode::Workflow,
                                    },
                                )
                                .await;
                            // ── 用户主动终止检测（与 react_loop 对齐）──
                            let was_user_cancelled =
                                crate::workflow::hud_control::take_user_cancelled();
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
                                self.pending_warnings.push(
                                    "用户已终止工作流的执行。请直接向用户报告结果并结束当前任务，不要重新调用 workflow_run。".to_string(),
                                );
                                if let Some(ref emitter) = self.emitter {
                                    emitter.emit(NuphusEvent::HudUpdate {
                                        text: "工作流已由用户终止".into(),
                                        phase: "warning".into(),
                                        step_kind: None,
                                    });
                                }
                            }
                            crate::ToolResult {
                                success,
                                output,
                                error,
                                exit_code: None,
                            }
                        }
                        None => crate::ToolResult::failure(
                            "workflow_engine not injected to WorkflowAgent".to_string(),
                        ),
                    }
                } else {
                    crate::agent::exec_tool::execute_tool_only(
                        &self.tools,
                        &call.tool,
                        &exec_params,
                        None,
                        self.emitter.as_deref(),
                    )
                    .await
                };

                // ── Post-exec: request_user_input → emit UserInputRequest + wait for user ──
                if call.tool == "request_user_input" && result.success {
                    if let Some(ref output) = result.output {
                        if let Some(action_id) = crate::agent::exec_tool::extract_action_id(output)
                        {
                            if let Some(pending) =
                                crate::security::user_input::get(self.tools.signals(), &action_id)
                            {
                                self.emit(NuphusEvent::UserInputRequest {
                                    action_id: pending.action_id.clone(),
                                    title: pending.title.clone(),
                                    prompt: pending.prompt.clone(),
                                    sensitive: pending.sensitive,
                                    input_type: pending.input_type.clone(),
                                    icon_path: pending.icon_path.clone(),
                                    default_name: pending.default_name.clone(),
                                    default_shortcut: pending.default_shortcut.clone(),
                                    rel_x: pending.rel_x,
                                    rel_y: pending.rel_y,
                                    default_note: pending.default_note.clone(),
                                    default_stage: pending.default_stage.clone(),
                                });
                            }
                            let value = crate::agent::exec_tool::wait_for_user_input_async(
                                self.tools.signals(),
                                &action_id,
                                cancel_flag,
                                self.emitter.as_deref(),
                            )
                            .await;
                            match value {
                                Some(v) => {
                                    let parsed: serde_json::Value = serde_json::from_str(&v)
                                        .unwrap_or(serde_json::Value::String(v));
                                    result = crate::ToolResult::success(parsed.to_string());
                                }
                                None => {
                                    result = crate::ToolResult::failure(
                                        "用户未提供输入或操作已取消".to_string(),
                                    );
                                }
                            }
                        }
                    }
                }

                let duration_ms = start.elapsed().as_millis() as u64;

                let output_str = result
                    .output
                    .as_deref()
                    .or(result.error.as_deref())
                    .unwrap_or("");
                tracing::debug!(
                    "[WORKFLOW] tool result: tool={}, success={}",
                    call.tool,
                    result.success,
                );

                // ── Automatic memory: collect tool execution data ──
                if !self.tools_used_this_turn.contains(&call.tool) {
                    self.tools_used_this_turn.push(call.tool.clone());
                }
                self.execution_steps
                    .push(crate::memory::entry::PersistedStep::new(
                        call.tool.clone(),
                        &call.params,
                        if result.success {
                            Some(output_str)
                        } else {
                            let err_msg = result.error.as_deref().unwrap_or(output_str);
                            Some(err_msg)
                        },
                        result.success,
                        Some(duration_ms),
                    ));

                let preview_limit = 2000;
                self.emit(NuphusEvent::ToolCallEnd {
                    call_id: call.id.clone(),
                    tool_name: call.tool.clone(),
                    success: result.success,
                    duration_ms,
                    output_preview: output_str.chars().take(preview_limit).collect(),
                    output_full_size: output_str.len(),
                    is_truncated: output_str.chars().count() > preview_limit,
                    error: result.error.clone(),
                    from_task: false,
                });
                end_guard.disarm(); // 正常路径：真实 End 已发

                // External content: sanitize + injection scan + untrusted boundary (unified entry)
                let filtered = crate::filter::ToolOutputFilter::apply(&call.tool, output_str);
                let filtered = crate::security::injection::process_external_output(
                    &call.tool,
                    Some(&call.params),
                    &filtered,
                );
                let truncated = crate::utils::truncate_tool_output(&filtered, 8000, &call.tool);
                self.session
                    .push_tool_result(call.id.clone(), truncated, !result.success);

                if !result.success {
                    if let Some(ref a) = self.protection.check_post_call(call) {
                        protection_warnings.push(a.to_session_warning());
                    }
                } else {
                    self.safety_failures = 0;
                    self.protection.reset_consecutive_errors();
                }

                if cancel_flag.load(Ordering::SeqCst) {
                    break;
                }
            }

            // Flush warnings into ReminderQueue
            for w in protection_warnings.drain(..) {
                self.reminders.enqueue(
                    w,
                    3,
                    ReminderPriority::High,
                    ReminderCategory::DeviationCorrect,
                );
            }
            for w in self.pending_warnings.drain(..) {
                self.reminders.enqueue(
                    w,
                    3,
                    ReminderPriority::High,
                    ReminderCategory::DeviationCorrect,
                );
            }
        }

        // Max iterations reached
        let result_msg = format!(
            "达到最大迭代次数（已执行 {} 次工具调用）",
            self.tool_call_count
        );
        self.emit(NuphusEvent::ExecutionError {
            step_index: 0,
            error: "达到最大迭代次数".to_string(),
        });
        // ── Session distillation before max iterations exit ──
        if let Some(ctx_window) = crate::agent::goal_types::try_get_context_window_for(
            self.llm.model_name(),
            Some(self.llm.provider_name()),
        ) {
            distill::maybe_refine_session(
                &mut self.session,
                ctx_window,
                self.large_force_threshold,
                self.emitter.as_deref(),
                &mut self.refine_count,
            )
            .await;
        }
        self.store_turn_memory(input, &result_msg, false);
        Ok(AgentOutput {
            success: false,
            message: result_msg,
            steps: vec![],
            retry_session: None,
        })
    }

    /// ── Automatic turn memory storage ──
    ///
    /// Stores the current turn's execution data to SQLite memory_entries.
    /// Called at every exit point of run(), ensuring every turn is recorded
    /// regardless of success/failure/cancellation.
    fn store_turn_memory(&self, input: &str, result_msg: &str, success: bool) {
        use crate::memory::entry::{
            build_entry_id, normalize_tags, tool_category_tags, truncate, AgentType, MemoryEntry,
            MemoryKind,
        };

        if input.is_empty() && self.tools_used_this_turn.is_empty() {
            return; // Nothing meaningful to store
        }

        let turn_id = self.session.turn_count.to_string();
        let mut entry = MemoryEntry::new(
            build_entry_id(AgentType::WorkAgent, &self.session.id, &turn_id, 0),
            self.session.id.clone(),
            turn_id.clone(),
            AgentType::WorkAgent,
            MemoryKind::TaskTrace,
        );

        entry.intent = truncate(input, 200);
        entry.summary = if !result_msg.is_empty() {
            truncate(result_msg, 300)
        } else if !self.tools_used_this_turn.is_empty() {
            let names = self.tools_used_this_turn.join(", ");
            truncate(
                &format!(
                    "Called {} tool(s): {}",
                    self.tools_used_this_turn.len(),
                    names
                ),
                300,
            )
        } else {
            "no tools executed".to_string()
        };
        entry.user_message = truncate(input, 2000);
        entry.assistant_message = truncate(result_msg, 2000);
        entry.tools_used = self.tools_used_this_turn.clone();
        entry.success = success;
        // 紧凑轨迹最多保留最后 20 步（与 entry_from_exec_steps 一致）
        let keep_from = self.execution_steps.len().saturating_sub(20);
        entry.execution_steps = self.execution_steps[keep_from..].to_vec();
        entry.goal_type = Some("workflow_turn".to_string());

        let mut tags = vec![
            "workflow_turn".to_string(),
            if success { "success" } else { "failure" }.to_string(),
        ];
        tags.extend(tool_category_tags(&entry.tools_used));
        entry.tags = normalize_tags(&tags);

        if let Err(e) = crate::store::memory::insert_entry(&entry) {
            tracing::warn!("[WORKFLOW-MEMORY] Failed to store turn entry: {}", e);
        } else {
            tracing::info!(
                "[WORKFLOW-MEMORY] Stored turn turn={} session={} tools={} success={}",
                turn_id,
                &entry.session_id[..8.min(entry.session_id.len())],
                self.tools_used_this_turn.len(),
                success
            );
            // 同步 sessions 表：确保 WorkflowAgent session 出现在历史列表中
            let now = chrono::Utc::now().to_rfc3339();
            let existing = crate::store::session::get_session(&entry.session_id)
                .ok()
                .flatten();
            let row = crate::store::session::SessionRow {
                id: entry.session_id.clone(),
                parent_id: existing.as_ref().and_then(|r| r.parent_id.clone()),
                depth: existing.as_ref().map(|r| r.depth).unwrap_or(0),
                created_at: existing
                    .as_ref()
                    .map(|r| r.created_at.clone())
                    .unwrap_or_else(|| now.clone()),
                updated_at: now,
                message_count: existing.as_ref().map(|r| r.message_count + 1).unwrap_or(1),
                token_count: 0,
                summary: if !result_msg.is_empty() {
                    crate::memory::entry::truncate(result_msg, 200)
                } else {
                    crate::memory::entry::truncate(input, 200)
                },
            };
            let _ = crate::store::session::upsert_session(&row);
        }
    }

    /// LLM call with real-time streaming to frontend + network retry.
    async fn llm_stream_with_streaming(
        &mut self,
        cancel_flag: &AtomicBool,
        text_boundary: &crate::agent::common::TextBoundary,
        timing: &mut StreamTiming,
    ) -> crate::Result<Vec<AssistantEvent>> {
        const MAX_RETRIES: u32 = 2;

        // 本迭代边界句柄（与 leader 同一共享实现，禁止复制状态机）。
        let iteration_break = text_boundary.begin_iteration();

        // Tool schemas cached（提炼轮 tools_suppressed：不构建、不携带——代码级禁工具）
        let tools = if self.tools_suppressed {
            Vec::new()
        } else {
            if self.cached_tools.is_none() {
                self.cached_tools = Some(self.get_filtered_schemas());
            }
            self.cached_tools
                .as_ref()
                .expect("cached_tools set to Some just above")
                .clone()
        };

        // System prompt cached
        let base = self.build_system_prompt();

        for attempt in 0..=MAX_RETRIES {
            // 计时起点：每次 attempt 重置（重试退避的等待不计入解码速度）
            let attempt_start = std::time::Instant::now();
            let first_token_at: std::sync::Arc<std::sync::Mutex<Option<std::time::Instant>>> =
                std::sync::Arc::new(std::sync::Mutex::new(None));
            let first_token_for_stream = first_token_at.clone();
            // Push reminders as internal user message to keep system_prompt stable
            // （与 react_loop.rs 同一写法：internal 标记让前端历史过滤，不显示为用户气泡）
            if let Some(rem) = self.reminders.format_for_prompt() {
                if !rem.is_empty() {
                    self.session.push_user_internal(rem);
                }
            }
            // 待注入提示（状态变化类：项目目录切换等）：与 reminders 同一注入位，
            // 轮次边界 drain 一次即消费（执行中写入的提示同样能带到本轮）。
            let pending_notices = {
                let mut signals = crate::state::SignalState::write(self.tools.signals());
                std::mem::take(&mut signals.pending_notices)
            };
            for notice in pending_notices {
                if !notice.is_empty() {
                    self.session.push_user_internal(notice);
                }
            }
            let messages = self.session.to_api_messages(self.supports_vision);
            let mut request = MessageRequest::new("", messages).with_system(base.clone());
            // 提炼轮禁工具：请求体完全不携带 tools 字段（代码级，与 Leader 同构）。
            if !self.tools_suppressed {
                request = request.with_tools(tools.clone());
            }
            self.capture_session_prompt_snapshot();

            // Collect events while streaming text deltas to frontend in real-time
            // AtomicU32 tracks nesting depth to prevent premature close when
            // LLM discusses `` tags within thinking content.
            let in_think = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
            let tool_state =
                std::sync::Arc::new(std::sync::Mutex::new(crate::utils::ToolXmlFilter::default()));
            let collected = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let collected_clone = collected.clone();
            let stream_emitter = self.emitter.clone();
            let think_state = in_think.clone();
            let tool_state = tool_state.clone();
            // Provider-declared content tool tags. Hoisted before the stream
            // emitter so per-chunk TextDelta cleaning uses the same tag set as
            // the terminal normalizer in process_events().
            let content_tool_tags = crate::config::registry::ProviderRegistry::builtin()
                .get(self.llm.provider_kind().as_str())
                .map(|p| p.quirks().content_tool_tags)
                .unwrap_or(&[]);
            // 每次 attempt 各自持句柄 clone：closure 是 move，不能把外层句柄移走
            let iteration_break = iteration_break.clone();
            let emitter = Box::new(move |event: crate::api::AssistantEvent| {
                if let crate::api::AssistantEvent::TextDelta(text) = &event {
                    // 首个 text delta 到达时刻 = TTFT 终点（reasoning/思考不算，与
                    // react_loop 同口径：只认正文首 token）
                    if let Ok(mut slot) = first_token_for_stream.lock() {
                        if slot.is_none() {
                            *slot = Some(std::time::Instant::now());
                        }
                    }
                    // 跨迭代边界：本迭代首个 TextDelta 前补一个换行
                    iteration_break.before_delta(stream_emitter.as_deref(), false);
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
                        stream_emitter.as_deref(),
                    ) {
                        iteration_break.mark_emitted();
                    }
                }
                if matches!(event, crate::api::AssistantEvent::MessageStop) {
                    if crate::agent::common::finish_stream_text(
                        &tool_state,
                        content_tool_tags,
                        false,
                        stream_emitter.as_deref(),
                    ) {
                        iteration_break.mark_emitted();
                    }
                }
                if let crate::api::AssistantEvent::Reasoning(text) = &event {
                    // DeepSeek thinking mode: reasoning_content deltas arrive as
                    // Reasoning events (not TextDelta). Forward in real-time so
                    // thinking appears BEFORE text in the frontend timeline.
                    if let Some(ref em) = stream_emitter {
                        em.emit(NuphusEvent::LlmTextDelta {
                            text: text.clone(),
                            is_thinking: true,
                            from_task: false,
                        });
                    }
                }
                collected_clone
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(event);
            });

            match self
                .llm
                .stream_with_emitter(request, cancel_flag, emitter)
                .await
            {
                Ok(()) => {
                    // 计时写回：供 process_events 计算 speed / ttft
                    timing.gen_elapsed = Some(attempt_start.elapsed());
                    timing.ttft = first_token_at
                        .lock()
                        .ok()
                        .and_then(|guard| *guard)
                        .map(|at| at.saturating_duration_since(attempt_start));
                    return Ok(std::mem::take(
                        &mut *collected.lock().unwrap_or_else(|e| e.into_inner()),
                    ));
                }
                Err(e) => {
                    let err_str = e.to_string();
                    if attempt == MAX_RETRIES || !crate::agent::common::is_network_error(&err_str) {
                        return Err(e);
                    }
                    tracing::info!(
                        "LLM network error, retry {}/{}: {}",
                        attempt + 1,
                        MAX_RETRIES + 1,
                        err_str,
                    );
                    self.emit(NuphusEvent::Warning {
                        code: "llm_network_retry".to_string(),
                        message: format!(
                            "Network connection timeout, retrying ({}/{})",
                            attempt + 1,
                            MAX_RETRIES + 1,
                        ),
                        attempt: Some(attempt + 1),
                        max_attempts: Some(MAX_RETRIES + 1),
                    });
                    tokio::time::sleep(std::time::Duration::from_secs(2u64.pow(attempt))).await;
                }
            }
        }
        // All paths inside the loop return, but this is a defense-in-depth fallback
        Err(crate::NuphusError::LLM(
            crate::LLMError::RetryLoopExhausted {
                last_error:
                    "LLM stream retry loop exhausted without returning — unexpected control flow"
                        .to_string(),
            },
        ))
    }

    /// Process streaming events: extract blocks + emit token usage events
    fn process_events(
        &mut self,
        events: Vec<AssistantEvent>,
        timing: &StreamTiming,
    ) -> Vec<ContentBlock> {
        let content_tool_tags = crate::config::registry::ProviderRegistry::builtin()
            .get(self.llm.provider_kind().as_str())
            .map(|p| p.quirks().content_tool_tags)
            .unwrap_or(&[]);
        let result = crate::agent::common::process_events(events, content_tool_tags);
        if let Some((input, output)) = &result.usage {
            self.session.update_api_input_tokens(*input as u64);
            self.session.update_api_output_tokens(*output as u64);
            // 解码速度 / 首 token 延迟：算法与 react_loop.rs:1015-1035 同口径。
            // 此前 workflow 路径两者恒为 None，ctx 弹窗的 speed / ttft 两行永久缺失。
            let gen_tps = match (timing.gen_elapsed, timing.ttft) {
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
            let ttft_ms = timing.ttft.map(|d| d.as_secs_f64() * 1000.0);
            // Per-call consumption for exec tracking (shows "XX tok" in status bar)
            // source 必须是 "exec"：前端 useEvents 只吸收 main / exec 两个源，
            // 旧值 "workflow" 被直接丢弃 → ctx 弹窗的缓存 / 速度 / 首字整组无读数。
            self.emit(NuphusEvent::TokenUsage {
                input_tokens: *input,
                output_tokens: *output,
                cache_hit_tokens: result.cache_hit_tokens,
                source: "exec".to_string(),
                gen_tps,
                ttft_ms,
            });
            // Cumulative session usage for context bar (like Leader's "main" source)
            // 同 Leader：分母用官方口径占用（input+output），不用字符估算。
            // main 源只承载上下文占用，速度 / 首字恒 None（与 react_loop 一致）。
            self.emit(NuphusEvent::TokenUsage {
                input_tokens: self.session.context_occupancy() as u32,
                output_tokens: 0,
                cache_hit_tokens: result.cache_hit_tokens,
                source: "main".to_string(),
                gen_tps: None,
                ttft_ms: None,
            });
        }
        result.blocks
    }

    /// Inject progressive warnings based on context watermark
    /// WorkflowAgent 无压缩机制，上下文用完后会直接截断，必须提前预警
    fn inject_context_warning(&mut self) -> bool {
        const WARN_REMIND: f64 = 0.60;
        const WARN_EMPHASIS: f64 = 0.75;
        const WARN_REDLINE: f64 = 0.88;
        const WARN_FORBID: f64 = 0.95;

        let usage = self.session.estimate_token_usage();
        let Some(ctx_window) = crate::agent::goal_types::try_get_context_window_for(
            self.llm.model_name(),
            Some(self.llm.provider_name()),
        ) else {
            return false;
        };
        if usage == 0 {
            return false;
        }
        let ratio = usage as f64 / ctx_window as f64;

        let level = if ratio >= WARN_FORBID {
            4
        } else if ratio >= WARN_REDLINE {
            3
        } else if ratio >= WARN_EMPHASIS {
            2
        } else if ratio >= WARN_REMIND {
            1
        } else {
            0
        };

        if level <= self.max_warning_injected {
            return false;
        }
        self.max_warning_injected = level;

        let pct = (ratio * 100.0) as u32;
        match level {
             1 => self.reminders.enqueue(
                format!("上下文使用量已达 {}%（{}/{}）。Workflow 模式无自动压缩，需主动控制上下文用量。如已收集足够信息请停止探索输出结果。", pct, usage, ctx_window),
                2, ReminderPriority::Normal, ReminderCategory::DeviationCorrect,
            ),
             2 => self.reminders.enqueue(
                format!("上下文使用量已达 {}%（{}/{}）。请尽快输出结果，避免后续截断。", pct, usage, ctx_window),
                2, ReminderPriority::High, ReminderCategory::DeviationCorrect,
            ),
            3 => self.reminders.enqueue(
                format!("上下文使用量已达 {}%（{}/{}），即将达到上限。必须立即输出最终结果。", pct, usage, ctx_window),
                2, ReminderPriority::Critical, ReminderCategory::DeviationCorrect,
            ),
             4 => {
                self.reminders.enqueue(
                    format!("上下文已达上限（{}/{}），工具调用将被关闭，立即产出回复。", usage, ctx_window),
                    2, ReminderPriority::Critical, ReminderCategory::DeviationCorrect,
                );
            }
            _ => {}
        }
        level >= 4
    }

    /// 执行中提炼（in-loop refine）——与 Leader（Runtime::refine_in_loop）
    /// **同机制同构件**（2026-10-25 定权：WorkflowAgent 与 Leader 走一致机制；
    /// 85% 是唯一硬止损线与**唯一接力点**，force 线只软劝导不接力）。
    ///
    /// 就地完成 refine：push 未闭合提示词 → run 跑一轮提炼（`tools_suppressed`
    /// **代码级**禁工具）→ 摘要 commit（accumulate_distill：对话全清、旧摘要
    /// 不累加 + 归档）→ 本迭代继续，任务从摘要接续（不硬杀、不丢任务）。
    ///
    /// 失败（超时 / API 错 / 空输出）：truncate 回滚提示词消息，session 原样
    /// 不动，返回 false 由调用方降级到渐进警告（inject_context_warning）兜底。
    /// 不设次数上限：提炼轮身份已从结构上禁止嵌套。
    ///
    /// 为什么必须在 85% 当场动作（而不是注入提示词等下一轮收敛）：注入依赖
    /// 下一次请求被读到，若上下文已逼近上限，该请求可能直接 TooLong（不可
    /// 重试）——85% 留出的 15% 余量正是提炼请求 + 摘要输出的安全空间。
    async fn refine_in_loop(&mut self, cancel_flag: &AtomicBool) -> bool {
        use crate::agent::distill::{
            commit_in_loop_refine, RefineStreamFilter, REFINE_PROMPT_UNFINISHED,
        };

        // 计数器仅用于日志诊断，不再作为闸门（无次数上限）。
        self.refine_count += 1;

        let before = self.session.messages().len();
        self.session
            .push_user_internal(REFINE_PROMPT_UNFINISHED.to_string());
        // 代码级禁工具：请求不携带 tools（llm_stream_with_streaming）+
        // tool_use 块被剔除（run 的 iterate 处）——双保险。
        self.tools_suppressed = true;
        // internal_input=true 让 run 跳过重复 push_user（同 turn-end workflow
        // refine 路径）；过滤器静默 ExecutionStarted 等生命周期事件、放行
        // LlmTextDelta 供前端提炼气泡流式渲染。
        self.set_internal_input(true);
        let saved = self.take_emitter();
        if let Some(ref e) = saved {
            self.set_emitter(Some(Arc::new(RefineStreamFilter { inner: e.clone() })));
        }
        // 提炼轮身份：run 内整段跳过上下文预算/85% 硬止损，从结构上禁止嵌套提炼。
        let prev_kind = self.run_kind;
        self.run_kind = RunKind::Refine;
        // Box::pin 仅用于让 async fn 递归通过 Sized 检查，不消除运行时栈帧；
        // 递归不会无界的原因是 RunKind::Refine 让提炼轮跳过 85% 硬止损。
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(300),
            Box::pin(self.run(REFINE_PROMPT_UNFINISHED, &None, cancel_flag)),
        )
        .await
        .map_err(|_| "提炼超时（300s）".to_string())
        .and_then(|r| r.map_err(|e| e.to_string()));
        self.run_kind = prev_kind;
        self.set_internal_input(false);
        self.tools_suppressed = false;
        let _ = self.take_emitter();
        self.set_emitter(saved);

        match result {
            Ok(output) if output.success && !output.message.trim().is_empty() => {
                let summary = output.message.trim().to_string();
                if commit_in_loop_refine(
                    &mut self.session,
                    &summary,
                    // workflow refine 归档归 WorkAgent（与既有 workflow 提炼
                    // 路径的 save_refine_entry 归属一致）。
                    crate::memory::entry::AgentType::WorkAgent,
                ) {
                    tracing::info!(
                        "[REFINE] workflow in-loop done: {} chars compacted (refine_count={})",
                        summary.len(),
                        self.refine_count
                    );
                    true
                } else {
                    self.session.truncate_messages(before);
                    false
                }
            }
            Ok(_) => {
                self.session.truncate_messages(before);
                tracing::warn!("[REFINE] workflow in-loop: empty output, rolled back");
                false
            }
            Err(reason) => {
                self.session.truncate_messages(before);
                tracing::warn!(
                    "[REFINE] workflow in-loop failed ({}), session rolled back; warning degraded",
                    reason
                );
                false
            }
        }
    }

    /// Safety check: session authorization → permissions → SecurityGuard
    async fn check_tool_safety(
        &mut self,
        call: &ToolCall,
        cancel_flag: &AtomicBool,
    ) -> Option<ToolResult> {
        // Use permissions inherited from Runtime (synced before each run via set_tool_permissions)
        let policy = crate::permissions::PermissionPolicy::new(self.tool_permissions)
            .with_categories(self.tools.all_tool_categories());

        let emitter: Option<&dyn EventEmitter> = self.emitter.as_deref();

        crate::agent::exec_tool::check_tool_security(
            self.tools.signals(),
            &call.tool,
            &call.params,
            &policy,
            emitter,
            cancel_flag,
            Some(&self.tool_permissions),
            &mut self.safety_failures,
            &mut self.pending_warnings,
        )
        .await
    }
}

#[cfg(test)]
mod snapshot_tests {
    use super::WorkflowAgent;
    use crate::api::{ApiClient, MessageRequest, ProviderKind};
    use crate::tools::ToolRegistry;
    use async_trait::async_trait;
    use std::sync::Arc;

    /// 快照逻辑不发起真实请求，只需满足 WorkflowAgent::new 签名。
    struct NoopApiClient;

    #[async_trait]
    impl ApiClient for NoopApiClient {
        async fn stream(
            &self,
            _request: MessageRequest,
        ) -> crate::Result<Vec<crate::api::AssistantEvent>> {
            Ok(vec![])
        }

        fn model_name(&self) -> &str {
            "mock-model"
        }

        fn provider_kind(&self) -> ProviderKind {
            ProviderKind::MiniMax
        }

        fn provider_name(&self) -> &str {
            "provider-a"
        }
    }

    fn agent() -> WorkflowAgent {
        WorkflowAgent::new(
            Arc::new(NoopApiClient),
            ToolRegistry::work_agent(),
            None,
            None,
            "model-1".to_string(),
            "用户".to_string(),
            "Nuphus".to_string(),
            crate::permissions::ToolPermissions::default(),
            0.5,
        )
    }

    /// 先让 agent 具备可捕获的 prompt/tools 缓存，再捕获快照。
    fn agent_with_snapshot() -> WorkflowAgent {
        let mut wa = agent();
        wa.session_mut().push_user("hi".to_string());
        let tools = wa.get_filtered_schemas();
        wa.cached_prompt = Some("SNAP".to_string());
        wa.cached_tools = Some(tools);
        wa.capture_session_prompt_snapshot();
        assert!(wa.session().prompt_snapshot().is_some());
        wa
    }

    /// 切走再切回：运行时缓存被清空后，快照应把系统提示前缀还原回来。
    #[test]
    fn workflow_snapshot_restores_prefix_after_cache_drop() {
        let mut wa = agent_with_snapshot();
        wa.drop_prompt_prefix_cache();
        assert!(wa.cached_prompt.is_none());
        assert!(wa.cached_tools.is_none());

        // 切走不清快照（切换会话路径只丢运行时缓存）
        assert!(wa.session().prompt_snapshot().is_some());

        wa.prepare_session_prompt_snapshot();
        assert_eq!(wa.cached_prompt.as_deref(), Some("SNAP"));
        assert!(wa.cached_tools.is_some());
        assert!(wa.session().prompt_snapshot().is_some(), "命中后快照应保留");
    }

    /// 模型变更 → `set_llm` 主动丢缓存 + 丢快照，不得还原旧前缀。
    #[test]
    fn workflow_set_llm_drops_snapshot() {
        let mut wa = agent_with_snapshot();
        wa.set_llm(Arc::new(NoopApiClient), "model-2".to_string());
        assert!(
            wa.session().prompt_snapshot().is_none(),
            "换模型应主动清快照"
        );
        assert!(wa.cached_prompt.is_none());
        assert!(wa.cached_tools.is_none());
    }

    /// 模型判据本身：快照 model 与当前 agent 不符时必须被拒。
    /// （上一条只覆盖 set_llm 的主动清空，不覆盖 `snapshot_matches` 的 model 分支。）
    #[test]
    fn workflow_snapshot_rejected_on_model_mismatch() {
        let mut wa = agent_with_snapshot();
        wa.session_mut().prompt_snapshot.as_mut().unwrap().model = "model-other".to_string();
        wa.prepare_session_prompt_snapshot();
        assert!(
            wa.session().prompt_snapshot().is_none(),
            "model 判据不成立应丢弃快照"
        );
        assert!(wa.cached_prompt.is_none());
    }

    /// provider 判据：换服务商但模型名相同时必须被拒（同模型名跨服务商很常见）。
    #[test]
    fn workflow_snapshot_rejected_on_provider_mismatch() {
        let mut wa = agent_with_snapshot();
        wa.session_mut().prompt_snapshot.as_mut().unwrap().provider = "provider-b".to_string();
        wa.prepare_session_prompt_snapshot();
        assert!(wa.session().prompt_snapshot().is_none());
    }

    /// 工具集变化（enhanced 开关 / work_agent 工具增减）→ 快照必须被拒。
    #[test]
    fn workflow_snapshot_rejected_on_tools_change() {
        let mut wa = agent_with_snapshot();
        wa.session_mut()
            .prompt_snapshot
            .as_mut()
            .unwrap()
            .tools
            .clear();
        wa.prepare_session_prompt_snapshot();
        assert!(
            wa.session().prompt_snapshot().is_none(),
            "判据不成立应丢弃快照"
        );
        assert!(wa.cached_prompt.is_none());
    }

    /// 项目目录变更 → 快照被拒（项目原则随项目作用域注入）。
    #[test]
    fn workflow_snapshot_rejected_on_project_change() {
        let mut wa = agent_with_snapshot();
        wa.session_mut()
            .prompt_snapshot
            .as_mut()
            .unwrap()
            .project_path = Some("__other_project__".to_string());
        wa.prepare_session_prompt_snapshot();
        assert!(wa.session().prompt_snapshot().is_none());
    }

    /// mode 判据硬编码为 "workflow"：伪造别的 mode 必须被拒，
    /// 防止 Leader 快照被 Workflow 槽误用。
    #[test]
    fn workflow_snapshot_rejected_on_foreign_mode() {
        let mut wa = agent_with_snapshot();
        wa.session_mut().prompt_snapshot.as_mut().unwrap().mode = "leader".to_string();
        wa.prepare_session_prompt_snapshot();
        assert!(wa.session().prompt_snapshot().is_none());
    }

    /// 捕获幂等：快照已存在时不得覆盖（否则 tenets 基线被重置，
    /// 每轮都会重复注入原则更新）。
    #[test]
    fn workflow_capture_keeps_existing_snapshot() {
        let mut wa = agent_with_snapshot();
        wa.session_mut()
            .set_prompt_snapshot_tenets("stale-tenets".to_string());
        wa.capture_session_prompt_snapshot();
        assert_eq!(
            wa.session().prompt_snapshot().unwrap().tenets_section,
            "stale-tenets",
            "已有快照不得被二次 capture 覆盖"
        );
    }

    /// 原则清单变化 → 注入一次 internal user 消息并同步基线；再次调用不重复。
    #[test]
    fn workflow_tenet_update_injected_once() {
        let mut wa = agent_with_snapshot();
        wa.session_mut()
            .set_prompt_snapshot_tenets("stale-tenets".to_string());
        let before = wa.session().len();

        assert!(wa.inject_tenet_update(), "原则已变应注入");
        assert_eq!(wa.session().len(), before + 1);
        assert!(!wa.inject_tenet_update(), "基线已同步，不得重复注入");
        assert_eq!(wa.session().len(), before + 1);
        assert_eq!(
            wa.session().prompt_snapshot().unwrap().tenets_section,
            crate::agent::prompt::tenets_section()
        );
    }

    /// 无快照时不注入原则更新（无基线可比，且 capture 尚未发生）。
    #[test]
    fn workflow_tenet_update_skipped_without_snapshot() {
        let mut wa = agent();
        let before = wa.session().len();
        assert!(!wa.inject_tenet_update());
        assert_eq!(wa.session().len(), before);
    }

    /// 注入的消息必须是 internal（前端历史过滤掉，不上屏）且声明旧清单作废。
    #[test]
    fn workflow_tenet_update_message_is_internal_and_declares_obsolete() {
        let mut wa = agent_with_snapshot();
        wa.session_mut()
            .set_prompt_snapshot_tenets("stale-tenets".to_string());
        assert!(wa.inject_tenet_update());

        let msg = wa.session().messages().last().expect("应有注入消息");
        assert!(msg.internal, "原则更新不得上屏，必须 internal");
        assert_eq!(msg.role, crate::session::MessageRole::User);
        let text = msg.text_content();
        assert!(
            text.contains("此前系统提示中的原则清单作废") || text.contains("没有生效中的用户原则"),
            "必须显式声明旧清单作废，否则模型会并存两套原则：{text}"
        );
    }
}

#[cfg(test)]
mod convergence_tests {
    use super::WorkflowAgentConfig;

    #[test]
    fn workflow_iteration_budget_matches_the_global_single_source() {
        // 上限必须与 Leader / ExecAgent 同源（GoalType::MAX_ITERATIONS）。
        // 这条断言是防回归的闸门：此前该值被外部 PR 夹带改成独立的 180，
        // 原测试还写了 `assert!((160..=200).contains(&max))` 把低值锁死，
        // 于是即使有人想改回去也会被 CI 拦下。改为同源相等断言，杜绝第二套数字。
        let max = WorkflowAgentConfig::default().max_iterations;
        assert_eq!(
            max,
            crate::agent::goal_types::GoalType::MAX_ITERATIONS,
            "WorkflowAgent 迭代上限必须与全局单一来源一致，不得出现第二套数字"
        );
    }
}

/// 一次 LLM 调用的用时指标：补齐 workflow 路径 → ctx 弹窗的 speed / ttft 两行。
///
/// 口径与 `react_loop.rs:663-780` 一致：解码段 = 首个 token → 流结束，重试按最终
/// 成功的那次 attempt 计（每次 attempt 重置计时，避免退避等待被算进解码速度）。
#[derive(Default)]
struct StreamTiming {
    /// 本次 attempt 从请求发出到流结束的总耗时
    gen_elapsed: Option<std::time::Duration>,
    /// 请求发出 → 首个 token 的延迟
    ttft: Option<std::time::Duration>,
}
