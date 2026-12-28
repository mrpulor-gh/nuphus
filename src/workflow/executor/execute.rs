//! 工作流入口执行
use super::*;
use crate::workflow::inputs::resolve_declared_inputs;

impl Executor {
    /// 执行工作流入口
    ///
    /// 将 store 中的 Step 树递归执行。
    pub async fn execute_v2<F, Fut>(
        &self,
        workflow_id: &str,
        store: &WorkflowStore,
        events: &EventBus,
        tool_exec: F,
        llm: Option<&dyn ApiClient>,
        emitter: Option<&dyn EventEmitter>,
        tool_schemas: Option<&[ToolDefinition]>,
        inputs: Option<std::collections::HashMap<String, serde_json::Value>>,
        force_fresh: bool,
    ) -> Result<String>
    where
        F: Fn(String, serde_json::Value) -> Fut + Send + Sync,
        Fut: std::future::Future<Output = std::result::Result<String, String>> + Send,
    {
        let wf = store.get(workflow_id).await.ok_or_else(|| {
            crate::NuphusError::Agent(crate::AgentError::NotFound {
                what: "Workflow".to_string(),
                id: workflow_id.to_string(),
            })
        })?;

        // Compiler 静态验证（含工具注册表校验；未提供工具表时降级为基础校验）
        let report = match tool_schemas {
            Some(schemas) => Compiler::validate_workflow_with_tools(&wf, schemas),
            None => Compiler::validate_workflow(&wf),
        };
        if !report.passed {
            return Err(crate::NuphusError::agent(format!(
                "Workflow validation failed: {:?}",
                report.errors
            )));
        }
        for w in &report.warnings {
            tracing::warn!("[compiler] {}", w);
        }

        // Call 目标存在性 + 循环调用链静态检测
        let call_errors = Compiler::validate_calls(&wf, store).await;
        if !call_errors.is_empty() {
            return Err(crate::NuphusError::agent(format!(
                "Workflow call validation failed: {:?}",
                call_errors
            )));
        }

        // ── 初始化取消标志 ──
        // B1：总是插入新条目（非 debug 新建 false；debug 复用 session.cancelled），
        // 覆盖可能残留的旧条目——上次运行被取消且 future 被 drop 时 guard 未及清理
        // 的极端下，残留 true 不得毒化本次运行。全局执行闸门保证同 id 无并发 run，
        // 覆盖无竞态；debug 会话也因此总能拿到自己的 cancelled Arc。
        self.cancel_flags.write().await.insert(
            workflow_id.to_string(),
            crate::workflow::debug::current()
                .map(|session| session.cancelled.clone())
                .unwrap_or_else(|| Arc::new(AtomicBool::new(false))),
        );
        // B1：per-run 状态守卫——Ok/Err/panic unwind/future 被 drop 全路径都会
        // remove cancel_flags/pause_notifies/sensitive_values（只删条目，不动 Arc 内部值）
        let _run_state_guard = RunStateGuard {
            executor: self,
            workflow_id: workflow_id.to_string(),
        };

        // ── dry-run：仅编译校验，不执行 ──
        if wf.dry_run {
            return Ok(format!("工作流 '{}' 编译校验通过 (dry-run)", wf.name));
        }

        // ── 声明式 inputs 解析（fail-fast：早于 RunRecord / RunStarted）──
        // 语义：显式提供 > 声明 default > 非必填缺省（该键不注入）；
        // required 且无 default 且未提供 → 立即报错，不产生空 run。
        // 位置在 dry-run 之后：dry-run 只做编译校验，不要求运行期输入。
        let provided_inputs = inputs.unwrap_or_default();
        let declared_inputs = resolve_declared_inputs(&wf.inputs, &provided_inputs)?;
        // sensitive 声明的输入名：日志只打掩码（值不进日志/事件/错误文本）
        let sensitive_inputs: std::collections::HashSet<String> = wf
            .inputs
            .iter()
            .filter(|s| s.sensitive)
            .map(|s| s.name.clone())
            .collect();
        let sensitive_values: Vec<String> = wf
            .inputs
            .iter()
            .filter(|spec| spec.sensitive)
            .filter_map(|spec| declared_inputs.get(&spec.name))
            .flat_map(|value| {
                let mut forms = vec![value.to_string()];
                if let Some(text) = value.as_str() {
                    forms.push(text.to_string());
                }
                forms
            })
            .filter(|value| !value.is_empty())
            .collect();
        self.sensitive_values
            .write()
            .await
            .insert(workflow_id.to_string(), sensitive_values.clone());

        // ── 断点续连：跳过已完成步骤（Success + Skipped）──
        // force_fresh=true（画布失败后「运行」、定时触发）→ completed_ids 置空，跳过逻辑整体失效
        // 续跑基线只认 `RunStatus::is_resumable()`（Paused / 真实 Error）：
        // CompletedWithSkips 的步骤集已经是「跑完的成品」，拿来续跑会整段空转（issue #127）
        let completed_ids: std::collections::HashSet<String> = if force_fresh {
            std::collections::HashSet::new()
        } else {
            wf.last_run()
                .filter(|r| r.status.is_resumable())
                .map(|r| {
                    r.steps
                        .iter()
                        .filter(|s| {
                            s.status == StepRunStatus::Success || s.status == StepRunStatus::Skipped
                        })
                        .map(|s| s.step_id.clone())
                        .collect()
                })
                .unwrap_or_default()
        };

        // 恢复/重试时继承上次已完成步骤记录，保持本次 run_record 视图完整
        // （对应步骤经 completed_ids 跳过不再执行，故无重复记录）
        let seed_steps: Vec<StepRunRecord> = if completed_ids.is_empty() {
            Vec::new()
        } else {
            wf.last_run()
                .map(|r| {
                    r.steps
                        .iter()
                        .filter(|s| {
                            s.status == StepRunStatus::Success || s.status == StepRunStatus::Skipped
                        })
                        .cloned()
                        .collect()
                })
                .unwrap_or_default()
        };

        // ── ChatAgent 会话生命周期 ──
        // 全新执行（非恢复/非重试）→ 清理旧会话，确保干净开始
        // 暂停恢复 / 失败重试 → 保留会话，维持上下文连续性
        let is_resume = !completed_ids.is_empty();
        let resume_snapshot = if is_resume {
            wf.last_run().map(|r| r.variables_snapshot.clone())
        } else {
            None
        };
        if !is_resume {
            let mut sessions = self.chat_sessions.write().await;
            sessions.retain(|k, _| !k.starts_with(&format!("{}:", workflow_id)));
        }

        let mut run_record = RunRecord {
            run_id: crate::workflow::debug::current()
                .map(|session| session.run_id.clone())
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            started_at: chrono::Utc::now(),
            finished_at: None,
            status: RunStatus::Running,
            steps: seed_steps,
            error: None,
            variables_snapshot: std::collections::HashMap::new(),
        };

        let debug_session = crate::workflow::debug::current();
        let recorder = if let Some(session) = &debug_session {
            Some(session.recorder.clone())
        } else {
            match crate::workflow::trace::TraceRecorder::create(
                store.root(),
                &wf,
                &run_record.run_id,
                false,
                sensitive_values,
            )
            .await
            {
                Ok(recorder) => Some(recorder),
                Err(error) => {
                    tracing::warn!("Workflow evidence storage unavailable: {error}");
                    None
                }
            }
        };

        // Emit workflow-event: run_started — 前端据此设置 workflowRunId
        events.emit(WorkflowEvent::RunStarted {
            run_id: run_record.run_id.clone(),
            workflow_id: workflow_id.to_string(),
        });

        // 标记 run 开始：之后所有 save() 只第一次会写备份
        store.begin_run_backup_window().await;

        let total_steps = wf.steps.len();

        let active_steps: Vec<Step> = if completed_ids.is_empty() {
            wf.steps
        } else {
            wf.steps
                .into_iter()
                .filter(|s| !completed_ids.contains(&s.id()))
                .collect()
        };

        let root = Step::new_seq(workflow_id, &wf.name, active_steps);

        let mut variables = HashMap::new();

        // ── 加载 params.json 固化参数到变量池（兑现 {params.xxx} 引用）──
        // 路径约定：plugin/workflows/{wf.id}/params.json
        if debug_session.is_none() {
            let params_path = crate::utils::workspace_root()
                .join("plugin")
                .join("workflows")
                .join(&wf.id)
                .join("params.json");
            match tokio::fs::read_to_string(&params_path).await {
                Ok(content) => match serde_json::from_str::<serde_json::Value>(&content) {
                    Ok(v) => {
                        variables.insert("params".to_string(), v);
                    }
                    Err(e) => tracing::warn!(
                        "[executor] params.json 解析失败，{{params.xxx}} 引用将不可用: {}",
                        e
                    ),
                },
                Err(_) => {
                    // 文件不存在属正常情况（后台工作流无 params.json）
                }
            }
        }

        // ── 注入 inputs：声明项双写（命名空间 + 顶层），未声明的运行时输入仅顶层 ──
        if !declared_inputs.is_empty() {
            variables.insert(
                "inputs".to_string(),
                serde_json::Value::Object(declared_inputs.clone()),
            );
        }
        for (k, v) in &declared_inputs {
            log_input_value(k, v, sensitive_inputs.contains(k));
            variables.insert(k.clone(), v.clone());
        }
        for (k, v) in &provided_inputs {
            if !declared_inputs.contains_key(k) {
                // 未声明的运行时输入：未在 IR 中声明 → 敏感度未知，仅记键名（不记值）
                tracing::debug!("[executor] inputs.{}（未声明，仅顶层注入）", k);
                variables.insert(k.clone(), v.clone());
            }
        }

        // ── 断点续连：从快照恢复变量池 ──
        if let Some(snapshot) = &resume_snapshot {
            for (k, v) in snapshot {
                variables.insert(k.clone(), v.clone());
            }
            tracing::info!(
                "[executor] Restored {} variables from pause snapshot",
                snapshot.len()
            );
        }
        if let Some(session) = &debug_session {
            variables.extend(session.variables.clone());
            // Runtime input form values have precedence over historical/manual snapshots.
            if !declared_inputs.is_empty() {
                variables.insert(
                    "inputs".into(),
                    serde_json::Value::Object(declared_inputs.clone()),
                );
                variables.extend(declared_inputs.clone());
            }
            variables.extend(provided_inputs.clone());
        }

        // ── HUD: register active workflow ──
        crate::workflow::hud_control::set_active(&self.signals, workflow_id);

        // Emit HUD: workflow started
        if let Some(emitter) = emitter {
            emitter.emit(NuphusEvent::HudUpdate {
                text: format!("工作流: {} — 执行中", wf.name),
                phase: "workflow".into(),
                step_kind: None,
            });
        }

        // ── 将当前 run 写入 store（Running）──
        // 执行期间 step_seq 节流保存会同步步骤进度；pause 快照（check_pause）也写入本记录
        if let Some(mut store_wf) = store.get(workflow_id).await {
            step_seq::sync_run_record(&mut store_wf, &run_record);
            let _ = store.save(&store_wf).await;
        }

        // ── 工作流级超时 ──
        let exec_future = self.execute_step(
            &root,
            0,
            store,
            events,
            &tool_exec,
            &mut variables,
            workflow_id,
            llm,
            emitter,
            tool_schemas,
            &completed_ids,
            &mut run_record,
        );
        let cancellable = async {
            if let Some(session) = &debug_session {
                tokio::select! {
                    biased;
                    _ = session.cancelled() => Err(crate::NuphusError::agent("debug_cancelled")),
                    result = exec_future => result,
                }
            } else {
                exec_future.await
            }
        };
        let execution = async {
            if let Some(timeout) = wf.timeout_secs {
                match tokio::time::timeout(std::time::Duration::from_secs(timeout), cancellable)
                    .await
                {
                    Ok(r) => r,
                    Err(_) => {
                        // 超时：清理 chat_sessions 避免残留
                        {
                            let mut sessions = self.chat_sessions.write().await;
                            sessions.retain(|k, _| !k.starts_with(&format!("{}:", workflow_id)));
                        }
                        Err(crate::NuphusError::agent(format!(
                            "工作流 '{}' 超时（{}秒）",
                            wf.name, timeout
                        )))
                    }
                }
            } else {
                cancellable.await
            }
        };
        let result = if let Some(recorder) = &recorder {
            crate::workflow::trace::CURRENT
                .scope(recorder.clone(), execution)
                .await
        } else {
            execution.await
        };
        let result = if result.is_ok()
            && debug_session.as_ref().is_some_and(|session| {
                session.mode == crate::workflow::debug::DebugMode::Through
                    && !session.target_reached()
            }) {
            Err(crate::NuphusError::agent(
                "debug_target_not_reached: the execution path did not reach the selected node",
            ))
        } else {
            result
        };
        if let Some(recorder) = &recorder {
            let cancelled = debug_session
                .as_ref()
                .is_some_and(|session| session.cancelled.load(Ordering::Relaxed));
            if let Err(error) = &result {
                recorder.error(error.to_string()).await;
            }
            let skipped = run_record
                .steps
                .iter()
                .any(|step| step.status == StepRunStatus::Skipped);
            recorder
                .complete(if cancelled {
                    "cancelled"
                } else if result.is_err() {
                    "error"
                } else if skipped {
                    "completed_with_skips"
                } else {
                    "success"
                })
                .await;
        }

        // Emit HUD: workflow done/error
        if let Some(emitter) = emitter {
            let (phase, desc) = match &result {
                Ok(_) => ("done", "完成"),
                Err(_) => ("error", "失败"),
            };
            emitter.emit(NuphusEvent::HudUpdate {
                text: format!("工作流: {} — {}", wf.name, desc),
                phase: phase.into(),
                step_kind: None,
            });
        }

        // ── B4/B5：运行结果定稿（单一真相源）──
        // 先把最终 status / error 写入 run_record，再发 RunCompleted——事件与落盘
        // 从同一份 run_record 取值。旧顺序：事件先用「execution failed」硬编码文案
        // 发射，落盘才写 redacted error → 前端收到的失败原因与持久化记录不一致，
        // 且 run_record.error 字段从不赋值，失败原因永远不持久化。
        //
        // Cancelled：取消检测复用 executor 自己的 cancel_flags（与 check_cancel
        // 同一数据源，不消耗 hud_control 的 one-shot 全局信号——该信号归
        // react_loop 的「用户已终止」提示链路所有）。取消的失败路径在此显式
        // 定稿为 RunStatus::Cancelled（此前该变体全仓库无产生点，事件与落盘
        // 都把取消谎报为 Error）。Paused 仍无产生点（暂停是步骤间阻塞态，
        // run 未终态），保持不参与定稿。
        let trace_root = crate::workflow::trace::current()
            .map(|trace| trace.workflow_id.clone())
            .unwrap_or_else(|| workflow_id.to_string());
        let cancelled_run = debug_session
            .as_ref()
            .is_some_and(|session| session.cancelled.load(Ordering::Relaxed))
            || self
                .cancel_flags
                .read()
                .await
                .get(&trace_root)
                .is_some_and(|flag| flag.load(Ordering::Relaxed));
        let final_error_text = match &result {
            Ok(_) => None,
            Err(e) => Some(self.redact_run_text(workflow_id, &e.to_string()).await),
        };
        run_record.finished_at = Some(chrono::Utc::now());
        run_record.error = final_error_text.clone();
        run_record.status = match (&result, cancelled_run) {
            // 取消优先于错误分类：用户主动终止不是执行故障
            (_, true) => RunStatus::Cancelled,
            (Ok(_), false) => {
                let has_skipped = run_record
                    .steps
                    .iter()
                    .any(|s| s.status == StepRunStatus::Skipped);
                if has_skipped {
                    // 跑完但含 on_error:skip 跳过的步骤：独立状态，不算失败。
                    // 旧实现记为 Error("some steps skipped") → 被下次触发当「失败断点」续跑，
                    // 顶层步骤全被跳过、整条流程空转（issue #127）。
                    RunStatus::CompletedWithSkips
                } else {
                    RunStatus::Success
                }
            }
            (Err(_), false) => {
                RunStatus::Error(final_error_text.unwrap_or_else(|| "execution failed".into()))
            }
        };

        // Emit workflow-event: run_completed — 前端据此重置 isWorkflowPaused 并标记剩余步骤 completed
        // ── 与落盘 run_record 同源（B4）：同 status 同 error 文本 ──
        events.emit(WorkflowEvent::RunCompleted {
            run_id: run_record.run_id.clone(),
            status: run_record.status.clone(),
        });

        crate::workflow::hud_control::clear_active(&self.signals);

        // ── 保存运行记录 ──
        // 统一：将当前 run 定稿（Success/Error）后同步回 store。
        // 成功/失败都产生新记录（含本次 steps），不修改上一条（可能成功）记录。
        match &result {
            Ok(_) => {
                // ── ChatAgent 会话清理：工作流成功完成，清除所有会话 ──
                {
                    let mut sessions = self.chat_sessions.write().await;
                    sessions.retain(|k, _| !k.starts_with(&format!("{}:", workflow_id)));
                }

                // ── 完成时保存变量快照（B9：sensitive 声明项剔除后落盘，明文不进 workflow.json）──
                run_record.variables_snapshot =
                    super::variables::strip_sensitive_from_snapshot(&variables, &sensitive_inputs);
                if let Some(mut wf) = store.get(workflow_id).await {
                    step_seq::sync_run_record(&mut wf, &run_record);
                    let _ = store.save(&wf).await;
                }
            }
            Err(_) => {
                // 失败：定稿为新 Error/Cancelled 记录并同步（push_run 语义，绝不改动上一次成功记录）
                // status/error 已在上方单一真相源处写入 run_record（B4/B5）
                // ── 失败时同样保存变量快照（B9：sensitive 声明项剔除后落盘）──
                run_record.variables_snapshot =
                    super::variables::strip_sensitive_from_snapshot(&variables, &sensitive_inputs);
                if let Some(mut wf) = store.get(workflow_id).await {
                    step_seq::sync_run_record(&mut wf, &run_record);
                    let _ = store.save(&wf).await;
                }
            }
        }

        let final_error = run_record.error.clone();

        // ── 清理 debug 会话的 ChatAgent 会话（B1：cancel_flags/pause_notifies/
        // sensitive_values 由 RunStateGuard 接管，此处不再手工 remove）──
        if let Some(session) = &debug_session {
            let prefix = format!("debug:{}:", session.run_id);
            self.chat_sessions
                .write()
                .await
                .retain(|key, _| !key.starts_with(&prefix));
        }

        let completed_on_error: Vec<String> = if result.is_err() {
            run_record
                .steps
                .iter()
                .filter(|s| s.status == StepRunStatus::Success)
                .map(|s| s.step_id.clone())
                .collect()
        } else {
            vec![]
        };

        result
            .map(|_msg| format!("工作流完成，共 {} 步", total_steps))
            .map_err(|_| {
                // ── 结构化错误 ──
                // resume_hint 显式引导调用方：解决阻塞后重调 workflow_run 同 id 即断点续连
                let err_msg = final_error.unwrap_or_else(|| "execution failed".to_string());
                crate::NuphusError::agent(format!(
                    "{{\"failed\":true,\"error\":{},\"completed_steps\":{},\"resume_hint\":{}}}",
                    serde_json::to_string(&err_msg).unwrap_or_else(|_| "\"unknown\"".into()),
                    serde_json::to_string(&completed_on_error).unwrap_or_else(|_| "[]".into()),
                    serde_json::to_string("解决阻塞后调用 workflow_run 传同一 id 即可断点续连（自动跳过已完成步骤，从失败步骤继续）").unwrap_or_else(|_| "\"\"".into())
                ))
            })
    }
}

/// 声明式 inputs 解析：逐条声明取 `provided[name]` → `default` → 非必填缺省（该键不注入）；
/// `required && default.is_none() && 未提供` → 错误。
///
/// 纯函数（无 IO / 无状态）：调用方须在产生 RunRecord、发 RunStarted 之前调用，
/// 保证缺必填输入时工作流「执行前即失败」且不留下空 run。
/// 输入值日志：sensitive 声明完全不写日志；普通输入仅写 debug 日志。
fn log_input_value(name: &str, value: &serde_json::Value, sensitive: bool) {
    if sensitive {
        return;
    }
    tracing::debug!("[executor] inputs.{} = {:?}", name, value);
}
