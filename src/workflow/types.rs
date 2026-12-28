//! types.rs — Nuphus Workflow data model
//!
//! Streamlined type system: removed multi-turn dialogue, multi-step state machines,
//! self-healing, and simulation types. Adopted "single-pass planning → deterministic execution."

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

// ── Declarative external inputs ──

/// 外部输入类型声明：供启动交互与契约校验使用；执行层校验类型但不做隐式转换。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum InputKind {
    #[default]
    String,
    Number,
    Boolean,
    Path,
    Json,
    /// 档位选择（如模拟方式/输出格式）：JSON 形态 `{"type":"enum","options":["a","b"]}`。
    /// 校验语义 = String + 白名单；启动表单渲染为下拉框。旧数据无此类型，serde 缺省不影响兼容。
    Enum,
}

impl InputKind {
    /// enum 档位的白名单选项（仅 Enum 类型有意义；随 InputSpec.options 字段承载）。
    pub fn is_enum(self) -> bool {
        matches!(self, Self::Enum)
    }
}

/// 工作流外部输入声明（workflow.inputs[]）
///
/// 变量池语义：声明项在启动时解析（显式提供 > default > 非必填缺省则不注入），
/// 同时写入 `variables["inputs"]`（支持 `{{inputs.x}}`）与变量池顶层（支持 `{{x}}`）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InputSpec {
    pub name: String,
    #[serde(rename = "type", default)]
    pub kind: InputKind,
    #[serde(default)]
    pub required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub sensitive: bool,
    /// enum 档位白名单（仅 type=enum 时有效且必填非空）；其它类型忽略。
    /// 值为字符串档位名，运行时校验输入值 ∈ options。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<String>>,
}

// ── Workflow definition ──

/// Complete workflow definition
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Workflow {
    pub id: String,
    pub name: String,
    /// 创建时间；旧数据缺失时为 None，store 层 load 后补填
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<DateTime<Utc>>,
    /// 更新时间；旧数据缺失时为 None，store 层 load 后补填
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<DateTime<Utc>>,
    pub status: WorkflowStatus,
    pub steps: Vec<Step>,
    pub doc: Option<String>, // Plan document (embedded markdown)
    pub schedule: Option<ScheduleConfig>,
    /// 运行历史（最近在前，最多保留 10 条）
    #[serde(default)]
    pub run_history: Vec<RunRecord>,
    /// 工作流级超时（秒），None 无限制。超时后工作流整体失败
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    /// 外部输入声明（旧数据无该字段 → 空 vec；空 vec 不序列化，保持旧文件形状）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<InputSpec>,
    /// dry-run：仅编译校验，不执行步骤
    #[serde(default)]
    pub dry_run: bool,
}

impl Workflow {
    pub fn new(name: &str) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            name: name.to_string(),
            created_at: Some(Utc::now()),
            updated_at: Some(Utc::now()),
            status: WorkflowStatus::Draft,
            steps: Vec::new(),
            doc: None,
            schedule: None,
            run_history: Vec::new(),
            timeout_secs: None,
            inputs: Vec::new(),
            dry_run: false,
        }
    }

    /// 获取最近一次运行记录
    pub fn last_run(&self) -> Option<&RunRecord> {
        self.run_history.first()
    }

    /// 获取最近一次运行记录（可变）
    pub fn last_run_mut(&mut self) -> Option<&mut RunRecord> {
        self.run_history.first_mut()
    }

    /// 推入新运行记录（保留最近 3 条）
    pub fn push_run(&mut self, run: RunRecord) {
        const MAX_HISTORY: usize = 3;
        self.run_history.insert(0, run);
        self.run_history.truncate(MAX_HISTORY);
    }
}

/// Workflow lifecycle state
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum WorkflowStatus {
    Draft,     // Plan generated
    Ready,     // Ready to execute (all steps prepared)
    Running,   // Executing
    Completed, // Execution complete
    Error,     // Error
}

// ── Visual anchors ──

/// Screenshot annotation anchor
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VisualAnchor {
    pub id: String,
    pub screenshot_path: String,
    pub region: Rect,
    pub label: String,
    pub ocr_result: Option<String>,
    pub dict_config: Option<OcrDictConfig>,
}

/// Rectangle region (screenshot pixel coordinates)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Word-level dictionary for multi-match region recognition
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OcrDictConfig {
    pub words: Vec<String>,
    #[serde(default = "default_true")]
    pub case_sensitive: bool,
    #[serde(default = "default_ocr_max_error")]
    pub max_error_rate: f64,
}

fn default_true() -> bool {
    true
}
fn default_ocr_max_error() -> f64 {
    0.1
}

// ── Scheduling ──

/// Cron-style schedule configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleConfig {
    /// Cron expression: "minute hour day month weekday"
    pub cron: String,
    /// Timezone (default "Asia/Shanghai")
    #[serde(default = "default_cron_tz")]
    pub timezone: String,
    /// Whether schedule is enabled
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Human-readable description
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Optional fixed interval in minutes. When present, this takes precedence over `cron`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval_minutes: Option<u32>,
}

fn default_cron_tz() -> String {
    "Asia/Shanghai".to_string()
}

// ── Run history ──

/// Single execution record
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRecord {
    pub run_id: String,
    pub started_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<DateTime<Utc>>,
    pub status: RunStatus,
    /// Per-step records; empty until executor starts populating
    #[serde(default)]
    pub steps: Vec<StepRunRecord>,
    /// Top-level error message when workflow fails
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Snapshot of variables at end of run
    #[serde(default)]
    pub variables_snapshot: std::collections::HashMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum RunStatus {
    Running,
    Success,
    /// 流程全部步骤都有定论，但含 `on_error: skip` 跳过的步骤。
    /// 与 Success 区分（历史/前端能看出「跑了但有跳过」），与 Error 区分（不是失败）。
    CompletedWithSkips,
    Error(String),
    Cancelled,
    Paused,
}

impl RunStatus {
    /// 旧版本把「跑完但含跳过」记成 `Error("some steps skipped")`。已落盘的旧记录仍可能
    /// 带这个文案，续跑判定必须把它当「不可续跑」，否则升级后仍会被旧记录坑一次。
    pub const LEGACY_SKIPPED_ONLY_ERROR: &'static str = "some steps skipped";

    /// 该 run 的记录能否作为断点续连基线（下一次运行跳过它的 Success/Skipped 步骤）？
    ///
    /// 只认 Paused 与真实 Error —— 续跑语义是「暂停/失败后接着做」。
    /// Success / CompletedWithSkips / Cancelled / Running 的步骤集不是「中途断点」，
    /// 拿它们当基线会让整条流程被当成已完成而空转（issue #127）。
    pub fn is_resumable(&self) -> bool {
        match self {
            RunStatus::Paused => true,
            RunStatus::Error(message) => message.as_str() != Self::LEGACY_SKIPPED_ONLY_ERROR,
            _ => false,
        }
    }
}

/// Single step execution record
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepRunRecord {
    pub step_id: String,
    pub started_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<DateTime<Utc>>,
    pub status: StepRunStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_summary: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum StepRunStatus {
    Running,
    Success,
    Skipped,
    Error(String),
}

// ── OnError ──

/// Per-step error handling strategy
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum OnError {
    /// 立即终止整个工作流（默认）
    #[default]
    Abort,
    /// 跳过该步骤继续执行
    Skip,
    /// 重试：max 次，间隔 backoff_ms 毫秒
    Retry {
        max: u32,
        #[serde(default = "default_backoff_ms")]
        backoff_ms: u64,
        #[serde(default)]
        backoff_multiplier: f64,
    },
    /// 仅允许特定退出码通过（非白名单码视为失败）
    AllowCodes {
        #[serde(default)]
        codes: Vec<i32>,
    },
}

fn default_backoff_ms() -> u64 {
    500
}

impl OnError {
    pub fn abort_default() -> Self {
        OnError::Abort
    }

    pub fn is_abort(&self) -> bool {
        matches!(self, OnError::Abort)
    }

    pub fn is_skip(&self) -> bool {
        matches!(self, OnError::Skip)
    }
}

// ── ConditionOp ──
// 仅数值比较操作（eval_condition 的 gt/lt/gte/lte 使用）；
// V1 的字符串比较操作已由 Condition untagged 12 变体承接，此处收敛为数值专用。

#[derive(Debug, Clone, Serialize, Deserialize, Copy)]
#[serde(rename_all = "snake_case")]
pub enum ConditionOp {
    /// 数值比较：var > value（value 须可解析为 f64）
    Gt,
    Lt,
    Gte,
    Lte,
}

// ═══════════════════════════════════════════════════════════════
// ── V2 Schema-First Types (the canonical Step system) ──
// ═══════════════════════════════════════════════════════════════

// ── VarRef: variable reference or literal ──

/// Variable reference or literal value
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum VarRef {
    /// {{var}}
    Var { var: String },
    /// Plain string literal (without {{}})
    Lit(String),
}

/// Unified condition expression.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Condition {
    Equals { equals: Vec<VarRef> },
    NotEquals { not_equals: Vec<VarRef> },
    Contains { contains: Vec<VarRef> },
    StartsWith { starts_with: Vec<VarRef> },
    Regex { regex: Vec<VarRef> },
    NotEmpty { not_empty: VarRef },
    Empty { empty: VarRef },
    Gt { gt: Vec<VarRef> },
    Lt { lt: Vec<VarRef> },
    Gte { gte: Vec<VarRef> },
    Lte { lte: Vec<VarRef> },
    Always { always: bool },
}

// ── LoopDef (new, from LoopV2) ──

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoopDef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub for_each: Option<ForEachDef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeat: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<Condition>,
    #[serde(default = "default_max_loop")]
    pub max: u32,
    #[serde(rename = "do")]
    pub steps: Vec<Step>,
}

fn default_max_loop() -> u32 {
    100
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForEachDef {
    pub items: VarRef,
    #[serde(rename = "as")]
    pub item_var: String,
}

// ── IfDef (new, from IfV2) ──

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IfDef {
    pub condition: Condition,
    #[serde(rename = "then")]
    pub then: Vec<Step>,
    #[serde(default, rename = "else")]
    pub else_branch: Vec<Step>,
}

// ── ChatOpts (new, from ChatWithV2) ──

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ChatOpts {
    /// 引用的 ChatAgentConfig ID（加载对应配置文件）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub screenshot: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_steps: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub knowledge: Option<Vec<String>>,
    /// 内联模型 ID。与 provider 一起构成持久化的精确路由绑定。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// 内联模型所属 provider。缺失时仅对 registry 中唯一的模型候选执行兼容推断。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// 内联模型显示名称
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_display: Option<String>,
    /// 内联 temperature
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    /// 内联 max_tokens
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    /// 内联 system prompt 覆盖
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    /// 内联 persona（用户自定义人设）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persona: Option<String>,
    /// 内联 goal（任务目标覆盖）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<String>,
    /// 内联 constraints（约束条件覆盖）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub constraints: Option<Vec<String>>,
    /// 内联 requirements（操作规范覆盖）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requirements: Option<Vec<String>>,
    /// 内联 max_iterations（ReAct 最大轮数）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_iterations: Option<u32>,
}

// ── ModelOpts (new, from DoModel) ──

/// model 节点的生成模态：text=文案, image=图片, video=视频。
/// schema 侧 `with.kind` 缺省即 text（与 `#[derive(Default)]` 的 Text 对齐）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ModelKind {
    /// 单轮 LLM 文案生成（缺省）
    #[default]
    Text,
    /// 图片生成
    Image,
    /// 视频生成
    Video,
}

impl ModelKind {
    /// schema / 导出文案用的规范名（与 serde rename_all 一致）
    pub fn as_str(&self) -> &'static str {
        match self {
            ModelKind::Text => "text",
            ModelKind::Image => "image",
            ModelKind::Video => "video",
        }
    }
}

/// do.model 的 with 配置：一次模型调用（文案 / 图片 / 视频）。
/// model/provider 只作当次覆盖，与 do.model 的任务描述分离。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ModelOpts {
    /// 生成模态，缺省 text
    #[serde(default)]
    pub kind: ModelKind,
    /// 当次覆盖的模型 ID（与 provider 一起精确路由；不填用绑定能力或运行时默认）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// 当次覆盖的模型所属 provider（与 model 成对精确路由）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// text 专用：系统提示词覆盖（缺省用中性系统提示）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    /// text 专用：采样温度
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    /// text 专用：max_tokens
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    /// 画面比例（image/video 适用）；执行时进入语义生成请求，请求体键名由生成协议决定
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ratio: Option<String>,
    /// image 一次生成张数（1–4）；执行时进入语义生成请求，请求体键名由生成协议决定
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u32>,
    /// video 时长（秒，仅 5/6/8/10）；执行时进入语义生成请求，请求体键名由生成协议决定
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<u32>,
    /// video 首帧图引用（支持 `{{变量}}`；空 = 文生视频）。
    /// 本地路径在生成语义层自动转 data URI，公网 URL / data URI 原样透传；
    /// 执行时进入语义生成请求，请求体键名由生成协议决定
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_frame: Option<String>,
    /// image/video 专用：提供商特定附加参数，键名与取值由生成协议决定
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<serde_json::Value>,
    /// video 专用：轮询超时秒数，缺省 300
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
}

// ── ScriptDef (new, from ScriptV2) ──

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScriptDef {
    pub runtime: String,
    pub code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

// ── AssertDef (new, from AssertV2) ──

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssertDef {
    pub condition: Condition,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

// ── McpDef (new, from McpV2) ──

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpDef {
    pub server: String,
    pub tool: String,
    #[serde(default)]
    pub with: serde_json::Value,
}

// ── Action: the "do" payload ──

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Action {
    Tool {
        tool: String,
        #[serde(default)]
        with: serde_json::Value,
    },
    Seq {
        seq: Vec<Step>,
    },
    Loop {
        #[serde(rename = "loop")]
        def: LoopDef,
    },
    If {
        #[serde(rename = "if")]
        def: IfDef,
    },
    Call {
        call: String,
        #[serde(default)]
        with: serde_json::Value,
    },
    Wait {
        wait: String,
        #[serde(default)]
        auto: Vec<Step>,
    },
    Chat {
        chat: String,
        #[serde(default)]
        with: ChatOpts,
    },
    Model {
        model: String,
        #[serde(default)]
        with: ModelOpts,
    },
    Script {
        script: ScriptDef,
    },
    Assert {
        assert: AssertDef,
    },
    Mcp {
        mcp: McpDef,
    },
    Sleep {
        sleep: f64,
    },
    Break {
        #[serde(rename = "break")]
        _break: bool,
    },
    Continue {
        #[serde(rename = "continue")]
        _continue: bool,
    },
    Custom(serde_json::Value),
}

// ── Step: the unified step type ──

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Step {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "OnError::abort_default")]
    pub on_error: OnError,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    #[serde(rename = "do")]
    pub action: Action,
}

impl Step {
    pub fn id(&self) -> String {
        self.id.clone()
    }

    pub fn name(&self) -> String {
        self.name.clone()
    }

    pub fn kind_str(&self) -> &'static str {
        match &self.action {
            Action::Tool { .. } => "tool",
            Action::Seq { .. } => "seq",
            Action::Loop { .. } => "loop",
            Action::If { .. } => "if",
            Action::Call { .. } => "call",
            Action::Wait { .. } => "wait",
            Action::Chat { .. } => "chat_agent",
            Action::Model { .. } => "model",
            Action::Script { .. } => "script",
            Action::Assert { .. } => "assert",
            Action::Mcp { .. } => "mcp",
            Action::Sleep { .. } => "tool",
            Action::Break { .. } => "break",
            Action::Continue { .. } => "continue",
            Action::Custom(_) => "tool",
        }
    }

    pub fn on_error_strategy(&self) -> &OnError {
        &self.on_error
    }

    /// Convenience: create a Seq container step
    pub fn new_seq(id: &str, name: &str, children: Vec<Step>) -> Self {
        Self {
            id: id.to_string(),
            name: name.to_string(),
            description: String::new(),
            on_error: OnError::Abort,
            capture: None,
            timeout_secs: None,
            action: Action::Seq { seq: children },
        }
    }
}

impl Default for Step {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            description: String::new(),
            on_error: OnError::Abort,
            capture: None,
            timeout_secs: None,
            action: Action::Custom(serde_json::Value::Null),
        }
    }
}

// ── WorkflowSummary type ──

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowSummary {
    pub id: String,
    pub name: String,
    pub status: WorkflowStatus,
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
    pub step_count: usize,
    pub last_run: Option<DateTime<Utc>>,
    pub last_status: Option<RunStatus>,
}

impl From<&Workflow> for WorkflowSummary {
    fn from(wf: &Workflow) -> Self {
        let last = wf.run_history.first();
        Self {
            id: wf.id.clone(),
            name: wf.name.clone(),
            status: wf.status.clone(),
            created_at: wf.created_at,
            updated_at: wf.updated_at,
            step_count: wf.steps.len(),
            last_run: last.and_then(|r| r.finished_at),
            last_status: last.map(|r| r.status.clone()),
        }
    }
}
