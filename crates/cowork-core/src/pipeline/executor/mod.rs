// Iteration Executor - Single entry point for all development cycles

mod interaction_ext;
mod knowledge;
mod workspace;

use std::sync::Arc;

use crate::domain::{IterationStatus, Project};
use crate::interaction::{InteractiveBackend, MessageContext, ProgressInfo};
use crate::llm::{set_execution_llm, clear_execution_llm, create_llm_client};
use crate::llm::config::load_config;
use crate::persistence::{IterationStore, ProjectStore};

use super::{PipelineContext, StageResult, get_stages_from_flow, get_flow_config, is_critical_stage};

pub use interaction_ext::{ConfirmationAction, InteractionExt};

/// Iteration Executor - Manages the complete iteration lifecycle
pub struct IterationExecutor {
    project_store: ProjectStore,
    iteration_store: IterationStore,
    interaction: Arc<dyn InteractiveBackend>,
}

impl IterationExecutor {
    pub fn new(interaction: Arc<dyn InteractiveBackend>) -> Self {
        // HITL tools (review_with_feedback_content, ask_user) reach the backend
        // through a process-wide slot, because adk-core's ToolContext offers no
        // way to carry one down to a tool invocation. Registering it here means
        // every stage of this iteration can ask the user a question.
        crate::tools::set_interaction_backend(interaction.clone());
        Self {
            project_store: ProjectStore::new(),
            iteration_store: IterationStore::new(),
            interaction,
        }
    }

    /// Create a new Genesis iteration (first iteration)
    pub fn create_genesis_iteration(
        &self,
        project: &mut Project,
        title: impl Into<String>,
        description: impl Into<String>,
    ) -> anyhow::Result<crate::domain::Iteration> {
        let iteration = crate::domain::Iteration::create_genesis(project, title.into(), description.into());

        self.iteration_store.save(&iteration)?;
        self.project_store
            .add_iteration(project, iteration.to_summary())?;

        Ok(iteration)
    }

    /// Create a new Evolution iteration (based on previous iteration).
    ///
    /// `inheritance` controls what files are copied from the base iteration.
    /// Use `InheritanceMode::Partial` for typical incremental feature work
    /// (copies code, not artifacts) and `InheritanceMode::Full` when you want
    /// to start from an exact snapshot of the base iteration.
    pub fn create_evolution_iteration(
        &self,
        project: &mut Project,
        title: impl Into<String>,
        description: impl Into<String>,
        base_iteration_id: impl Into<String>,
        inheritance: crate::domain::InheritanceMode,
    ) -> anyhow::Result<crate::domain::Iteration> {
        let iteration = crate::domain::Iteration::create_evolution(
            project,
            title.into(),
            description.into(),
            base_iteration_id.into(),
            inheritance,
        );

        self.iteration_store.save(&iteration)?;
        self.project_store
            .add_iteration(project, iteration.to_summary())?;

        Ok(iteration)
    }

    /// Execute an iteration
    pub async fn execute(
        &self,
        project: &mut Project,
        iteration_id: &str,
        resume_stage: Option<String>,
        model: Option<Arc<dyn adk_core::Llm>>,
    ) -> anyhow::Result<()> {
        // 执行互斥：同一时刻只允许一个迭代执行；冲突时报可读错误，
        // 不覆盖 CURRENT_ITERATION_ID / GOTO_STAGE_SIGNAL / 执行 LLM 等全局单例。
        // continue_iteration / retry_iteration 委托本入口，一并受保护。
        let _guard = crate::execution_guard::ExecutionGuard::try_acquire("pipeline", iteration_id)?;

        // A cancel flag left over from a previous run must not abort this one.
        // It is cleared exactly once here — never inside a stage, where doing so
        // would swallow a stop request that arrived between stages.
        crate::cancellation::reset_cancel();

        let mut iteration = self.iteration_store.load(iteration_id)?;

        let model = match model {
            Some(m) => m,
            None => {
                let llm_config = load_config()?;
                create_llm_client(&llm_config.llm)?
            }
        };
        set_execution_llm(model.clone());

        let result = self.execute_inner(project, &mut iteration, resume_stage, model).await;
        
        clear_execution_llm();
        result
    }

    async fn execute_inner(
        &self,
        project: &mut Project,
        iteration: &mut crate::domain::Iteration,
        resume_stage: Option<String>,
        _model: Arc<dyn adk_core::Llm>,
    ) -> anyhow::Result<()> {

        // Prepare workspace
        let workspace = workspace::prepare_workspace(
            &self.iteration_store,
            &self.interaction,
            &iteration,
        ).await?;

        // Determine starting stage
        let start_stage = if let Some(stage) = resume_stage {
            stage
        } else if let Some(ref current) = iteration.current_stage {
            current.clone()
        } else {
            iteration.determine_start_stage()
        };

        let stages = get_stages_from_flow(&start_stage);
        let flow_config = get_flow_config();

        tracing::info!(
            "[Executor] Using Flow config: stop_on_failure={}, memory_scope={:?}",
            flow_config.stop_on_failure, flow_config.memory_scope
        );

        // Start iteration
        iteration.start();
        self.iteration_store.save(&iteration)?;
        self.project_store
            .set_current_iteration(project, iteration.id.clone())?;

        // Ensure iteration memory exists
        let memory_store = crate::persistence::MemoryStore::new();
        if let Err(e) = memory_store.ensure_iteration_memory(&iteration.id) {
            tracing::warn!("[Executor] Failed to create iteration memory: {}", e);
        }

        tracing::info!(
            "[Executor] Iteration '{}' started, will execute {} stages starting from '{}'",
            iteration.title,
            stages.len(),
            start_stage
        );

        self.interaction
            .show_message_with_context(
                crate::interaction::MessageLevel::Info,
                format!(
                    "Starting iteration '{}' from stage '{}'",
                    iteration.title, start_stage
                ),
                MessageContext::new("Pipeline Controller"),
            )
            .await;

        // Evolution iteration: Inject project knowledge
        if iteration.base_iteration_id.is_some() {
            if let Err(e) = knowledge::inject_project_knowledge(&self.iteration_store, &iteration).await {
                tracing::warn!("[Executor] Failed to inject project knowledge: {}", e);
            }
        }

        tracing::info!("[Executor] Starting stage execution loop...");
        self.execute_stages_from(project, iteration, stages, workspace, flow_config, 0).await
    }

    /// Execute stages starting from a given list.
    ///
    /// `goto_depth` tracks how many times we have jumped backwards via
    /// `goto_stage`. It protects against unbounded recursion when a fix does
    /// not resolve the underlying issue (e.g. Check -> Coding -> Check loop).
    async fn execute_stages_from(
        &self,
        project: &mut Project,
        iteration: &mut crate::domain::Iteration,
        stages: Vec<Box<dyn crate::pipeline::Stage>>,
        workspace: std::path::PathBuf,
        flow_config: crate::config_definition::flow_definition::FlowConfig,
        goto_depth: u32,
    ) -> anyhow::Result<()> {
        const MAX_STAGE_RETRIES: u32 = 3;
        const RETRY_DELAY_MS: u64 = 5000;
        const MAX_FEEDBACK_LOOPS: u32 = 5;
        const MAX_GOTO_DEPTH: u32 = 10;
        
        let total_stages = stages.len();
        let ctx = PipelineContext::new(project.clone(), iteration.clone(), workspace.clone());
        
        crate::persistence::set_iteration_id(iteration.id.clone());

        for (stage_idx, stage) in stages.into_iter().enumerate() {
            // 阶段心跳：长任务与确认门期间保持跨进程租约有效。
            crate::execution_lease::touch(&iteration.id);
            let stage_name = stage.name().to_string();
            let stage_num = stage_idx + 1;

            iteration.set_stage(&stage_name);
            self.iteration_store.save(&iteration)?;

            tracing::info!("[Executor] Stage updated: {} (iteration: {})", stage_name, iteration.id);

            self.interaction
                .show_message_with_context(
                    crate::interaction::MessageLevel::Info,
                    format!(
                        "🚀 [{}/{}] Starting stage: {}",
                        stage_num,
                        total_stages,
                        stage.description()
                    ),
                    MessageContext::new("Pipeline Controller").with_stage(&stage_name),
                )
                .await;

            // Stage-level progress tick (not per-chunk): the frontend shows a
            // stable "step N of M" bar that does not jitter with LLM tokens.
            self.interaction
                .show_progress(
                    format!("pipeline:{}", iteration.id),
                    ProgressInfo::stage(
                        stage_num as u32,
                        total_stages as u32,
                        format!("Starting stage: {}", stage.description()),
                        stage.name(),
                    ),
                )
                .await;

            let mut last_error = None;
            let mut success = false;

            for attempt in 0..MAX_STAGE_RETRIES {
                if attempt > 0 {
                    tracing::info!(
                        "[Executor] Retrying stage '{}' (attempt {}/{})",
                        stage_name, attempt + 1, MAX_STAGE_RETRIES
                    );
                    self.interaction
                        .show_message_with_context(
                            crate::interaction::MessageLevel::Warning,
                            format!(
                                "Retrying stage '{}' (attempt {}/{})",
                                stage_name, attempt + 1, MAX_STAGE_RETRIES
                            ),
                            MessageContext::new("Pipeline Controller").with_stage(&stage_name),
                        )
                        .await;
                    tokio::time::sleep(tokio::time::Duration::from_millis(RETRY_DELAY_MS)).await;
                }

                // Load stored feedback for this stage
                let mut current_feedback: Option<String> = None;
                let mut feedback_loop_count: u32 = 0;

                if let Ok(feedback_history) = crate::persistence::load_feedback_history() {
                    if let Some(fb) = feedback_history
                        .feedbacks
                        .iter()
                        .filter(|f| f.stage == stage_name)
                        .max_by_key(|f| f.timestamp)
                    {
                        tracing::info!("[Executor] Found stored feedback for stage '{}': {}",
                            stage_name, fb.details.chars().take(100).collect::<String>());
                        current_feedback = Some(fb.details.clone());
                        // Consume the feedback immediately so it is not re-applied on a
                        // later attempt or a subsequent run of this stage.
                        if let Err(e) = crate::persistence::clear_stage_feedback(&stage_name) {
                            tracing::warn!("Failed to clear consumed feedback for stage '{}': {}", stage_name, e);
                        }
                    }
                }

                loop {
                    let result = if let Some(ref feedback) = current_feedback {
                        stage
                            .execute_with_feedback(&ctx, self.interaction.clone(), feedback)
                            .await
                    } else {
                        stage.execute(&ctx, self.interaction.clone()).await
                    };

                    match result {
                        StageResult::GotoStage(target_stage, reason) => {
                            self.interaction
                                .show_message_with_context(
                                    crate::interaction::MessageLevel::Warning,
                                    format!(
                                        "🔄 Stage jump requested: {} → {}\nReason: {}",
                                        stage_name, target_stage, reason
                                    ),
                                    MessageContext::new("Pipeline Controller").with_stage(&stage_name),
                                )
                                .await;

                            // The feedback stored by goto_stage is for the target
                            // stage; it will be consumed when that stage starts.
                            // We no longer clear the current stage's feedback here.

                            if goto_depth >= MAX_GOTO_DEPTH {
                                anyhow::bail!(
                                    "Maximum goto stage depth ({}) reached. Stage '{}' keeps requesting jumps to '{}'. Last reason: {}",
                                    MAX_GOTO_DEPTH, stage_name, target_stage, reason
                                );
                            }

                            iteration.set_stage(&target_stage);
                            self.iteration_store.save(&iteration)?;

                            let new_stages = get_stages_from_flow(&target_stage);

                            self.interaction
                                .show_message_with_context(
                                    crate::interaction::MessageLevel::Info,
                                    format!(
                                        "Restarting pipeline from '{}' stage with {} stages to execute (goto depth {}/{})",
                                        target_stage,
                                        new_stages.len(),
                                        goto_depth + 1,
                                        MAX_GOTO_DEPTH
                                    ),
                                    MessageContext::new("Pipeline Controller"),
                                )
                                .await;

                            return Box::pin(self.execute_stages_from(
                                project,
                                iteration,
                                new_stages,
                                workspace.clone(),
                                flow_config.clone(),
                                goto_depth + 1,
                            )).await;
                        }
                        StageResult::Success(artifact_path) => {
                            let artifact_exists = if let Some(ref path) = artifact_path {
                                std::path::Path::new(path).exists()
                            } else {
                                workspace::check_artifact_exists(&stage_name, &workspace).await
                            };

                            if !artifact_exists {
                                last_error = Some(format!("Artifacts not generated for stage '{}'", stage_name));

                                self.interaction
                                    .show_message_with_context(
                                        crate::interaction::MessageLevel::Error,
                                        format!("❌ Stage '{}' completed but artifacts not found. Will retry...", stage_name),
                                        MessageContext::new("Pipeline Controller").with_stage(&stage_name),
                                    )
                                    .await;
                                break;
                            }

                            if let Err(e) = crate::persistence::clear_stage_feedback(&stage_name) {
                                tracing::warn!("Failed to clear feedback for stage '{}': {}", stage_name, e);
                            }

                            iteration.complete_stage(&stage_name, artifact_path.clone());
                            self.iteration_store.save(&iteration)?;

                            let progress_msg = if feedback_loop_count > 0 {
                                format!(
                                    "✅ [{}/{}] Stage '{}' completed (revision {})",
                                    stage_num, total_stages, stage_name, feedback_loop_count
                                )
                            } else if attempt > 0 {
                                format!(
                                    "✅ [{}/{}] Stage '{}' completed (after {} retries)",
                                    stage_num, total_stages, stage_name, attempt
                                )
                            } else {
                                format!("✅ [{}/{}] Stage '{}' completed", stage_num, total_stages, stage_name)
                            };

                            self.interaction
                                .show_message_with_context(
                                    crate::interaction::MessageLevel::Success,
                                    progress_msg,
                                    MessageContext::new("Pipeline Controller").with_stage(&stage_name),
                                )
                                .await;

                            self.interaction
                                .show_progress(
                                    format!("pipeline:{}", iteration.id),
                                    ProgressInfo::stage(
                                        stage_num as u32,
                                        total_stages as u32,
                                        format!("Stage '{}' completed", stage_name),
                                        stage.name(),
                                    ),
                                )
                                .await;

                            if is_critical_stage(&stage_name) {
                                iteration.pause();
                                self.iteration_store.save(&iteration)?;

                                let artifact_type = match stage_name.as_str() {
                                    "idea" => "idea",
                                    "prd" => "requirements",
                                    "design" => "design",
                                    "plan" => "plan",
                                    "coding" => "code",
                                    _ => "artifacts",
                                };

                                // Progress before the gate: the user must see
                                // which stage is waiting for a decision.
                                self.interaction
                                    .show_progress(
                                        format!("pipeline:{}", iteration.id),
                                        ProgressInfo::stage(
                                            stage_num as u32,
                                            total_stages as u32,
                                            format!("Waiting for confirmation at stage '{}'", stage_name),
                                            stage.name(),
                                        ),
                                    )
                                    .await;

                                let action = self.interaction
                                    .request_confirmation_with_feedback(
                                        &format!(
                                            "Stage '{}' completed. Please review the generated {} document.{}",
                                            stage_name,
                                            stage_name.to_uppercase(),
                                            if feedback_loop_count > 0 {
                                                format!(" (Revision {})", feedback_loop_count)
                                            } else {
                                                String::new()
                                            }
                                        ), 
                                        artifact_type
                                    )
                                    .await;

                                let pause_reason = match &action {
                                    ConfirmationAction::Cancelled { reason } => reason.clone(),
                                    ConfirmationAction::Paused { reason } => reason.clone(),
                                    _ => "user_cancelled".to_string(),
                                };

                                match action {
                                    ConfirmationAction::Continue => {
                                        iteration.resume();
                                        self.iteration_store.save(&iteration)?;
                                        success = true;
                                        break;
                                    }
                                    ConfirmationAction::ViewArtifact => {
                                        current_feedback = None;
                                        continue;
                                    }
                                    ConfirmationAction::ProvideFeedback(feedback) => {
                                        if feedback_loop_count >= MAX_FEEDBACK_LOOPS {
                                            self.interaction
                                                .show_message_with_context(
                                                    crate::interaction::MessageLevel::Warning,
                                                    format!("Maximum revision attempts ({}) reached. Proceeding...", MAX_FEEDBACK_LOOPS),
                                                    MessageContext::new("Pipeline Controller").with_stage(&stage_name),
                                                )
                                                .await;
                                            iteration.resume();
                                            self.iteration_store.save(&iteration)?;
                                            success = true;
                                            break;
                                        }

                                        feedback_loop_count += 1;
                                        current_feedback = Some(feedback);
                                        self.interaction
                                            .show_message_with_context(
                                                crate::interaction::MessageLevel::Info,
                                                format!("Revising stage '{}' based on feedback...", stage_name),
                                                MessageContext::new("Pipeline Controller").with_stage(&stage_name),
                                            )
                                            .await;
                                        continue;
                                    }
                                    // C01/Q1: a declined, cancelled or timed-out
                                    // confirmation is a *pause with everything
                                    // kept*, never a stage failure. Returning
                                    // `Err` here used to make the GUI emit
                                    // `iteration_failed` while the iteration
                                    // file said `Paused`.
                                    ConfirmationAction::Cancel
                                    | ConfirmationAction::Cancelled { .. }
                                    | ConfirmationAction::Paused { .. } => {
                                        iteration.pause();
                                        self.iteration_store.save(&iteration)?;
                                        self.interaction
                                            .show_message_with_context(
                                                crate::interaction::MessageLevel::Warning,
                                                format!(
                                                    "⏸ 本轮已暂停，未丢失：{}。可在迭代页点击 Continue 恢复，或 Retry 重跑本阶段。",
                                                    pause_reason
                                                ),
                                                MessageContext::new("Pipeline Controller")
                                                    .with_stage(&stage_name),
                                            )
                                            .await;
                                        return Ok(());
                                    }
                                }
                            } else {
                                success = true;
                                break;
                            }
                        }
                        StageResult::Failed(e) => {
                            last_error = Some(e.clone());
                            tracing::error!("[Executor] Stage '{}' failed: {}", stage_name, e);
                            self.interaction
                                .show_message_with_context(
                                    crate::interaction::MessageLevel::Error,
                                    format!("❌ Stage '{}' failed: {}", stage_name, e),
                                    MessageContext::new("Pipeline Controller").with_stage(&stage_name),
                                )
                                .await;
                            break;
                        }
                        StageResult::Paused => {
                            iteration.pause();
                            self.iteration_store.save(&iteration)?;
                            self.interaction
                                .show_message_with_context(
                                    crate::interaction::MessageLevel::Info,
                                    format!("⏸️ Stage '{}' paused by user", stage_name),
                                    MessageContext::new("Pipeline Controller").with_stage(&stage_name),
                                )
                                .await;
                            return Ok(());
                        }
                        StageResult::NeedsRevision(e) => {
                            last_error = Some(e.clone());
                            self.interaction
                                .show_message_with_context(
                                    crate::interaction::MessageLevel::Warning,
                                    format!("🔄 Stage '{}' needs revision: {}", stage_name, e),
                                    MessageContext::new("Pipeline Controller").with_stage(&stage_name),
                                )
                                .await;
                            break;
                        }
                        StageResult::Cancelled(reason) => {
                            // A stop request is not a stage failure: do not retry
                            // (the next attempt would cancel immediately and burn
                            // another retry budget), pause the iteration instead.
                            iteration.pause();
                            self.iteration_store.save(&iteration)?;
                            self.interaction
                                .show_message_with_context(
                                    crate::interaction::MessageLevel::Warning,
                                    format!(
                                        "⏹ Iteration paused: stage '{}' was cancelled ({})",
                                        stage_name, reason
                                    ),
                                    MessageContext::new("Pipeline Controller").with_stage(&stage_name),
                                )
                                .await;
                            return Ok(());
                        }
                    }
                }

                if success {
                    break;
                }
            }

            if !success {
                if flow_config.stop_on_failure {
                    iteration.fail();
                    self.iteration_store.save(&iteration)?;

                    return Err(anyhow::anyhow!(
                        "Stage '{}' failed after {} retries: {}",
                        stage_name,
                        MAX_STAGE_RETRIES,
                        last_error.unwrap_or_else(|| "Unknown error".to_string())
                    ));
                } else {
                    self.interaction
                        .show_message_with_context(
                            crate::interaction::MessageLevel::Warning,
                            format!("Skipping failed stage '{}' and continuing...", stage_name),
                            MessageContext::new("Pipeline Controller").with_stage(&stage_name),
                        )
                        .await;
                }
            }
        }

        // Complete iteration
        iteration.complete();
        self.iteration_store.save(&iteration)?;

        // Promote iteration insights to project decisions
        if let Err(e) = crate::persistence::MemoryStore::new().promote_insights_to_decisions(&iteration.id) {
            tracing::warn!("[Executor] Failed to promote insights: {}", e);
        }

        project.current_iteration_id = Some(iteration.id.clone());
        self.project_store.save(project)?;

        self.interaction
            .show_message_with_context(
                crate::interaction::MessageLevel::Success,
                format!("Iteration '{}' completed successfully!", iteration.title),
                MessageContext::new("Pipeline Controller"),
            )
            .await;

        Ok(())
    }

    /// Continue a paused iteration
    ///
    /// 前置校验只读磁盘，不写状态。`execute()` 取得 ExecutionGuard 后由
    /// `execute_inner` 统一 `start() + save()`；若本次因排队被拒，迭代仍保持
    /// `Paused`，不会出现「磁盘 Running、界面 Failed」的僵尸状态。
    pub async fn continue_iteration(
        &self,
        project: &mut Project,
        iteration_id: &str,
        model: Option<Arc<dyn adk_core::Llm>>,
    ) -> anyhow::Result<()> {
        let iteration = self.iteration_store.load(iteration_id)?;

        tracing::info!(
            "[Executor] Continuing iteration '{}' (status: {:?}, current_stage: {:?})",
            iteration_id, iteration.status, iteration.current_stage
        );

        if iteration.status != IterationStatus::Paused {
            return Err(anyhow::anyhow!("Iteration is not paused"));
        }

        let resume_stage = iteration.current_stage.clone();
        tracing::info!("[Executor] Resuming from stage: {:?}", resume_stage);

        self.execute(project, iteration_id, resume_stage, model).await
    }

    /// Retry a failed iteration
    ///
    /// 同 `continue_iteration`：状态写入一律发生在取得执行槽之后。
    pub async fn retry_iteration(
        &self,
        project: &mut Project,
        iteration_id: &str,
        model: Option<Arc<dyn adk_core::Llm>>,
    ) -> anyhow::Result<()> {
        let iteration = self.iteration_store.load(iteration_id)?;

        tracing::info!(
            "[Executor] Retrying failed iteration '{}' (status: {:?}, current_stage: {:?})",
            iteration_id, iteration.status, iteration.current_stage
        );

        if iteration.status != IterationStatus::Failed {
            return Err(anyhow::anyhow!("Iteration is not failed"));
        }

        let retry_stage = if let Some(ref current) = iteration.current_stage {
            current.clone()
        } else {
            tracing::warn!("[Executor] No current_stage found, defaulting to 'check' for retry");
            "check".to_string()
        };

        self.execute(project, iteration_id, Some(retry_stage), model).await
    }

    // ========================================================================
    // Knowledge Generation Methods (delegated to knowledge module)
    // ========================================================================

    /// Generate summaries for iteration documents using LLM
    pub async fn generate_document_summaries(
        &self,
        iteration: &crate::domain::Iteration,
        model: Arc<dyn adk_core::Llm>,
    ) -> anyhow::Result<()> {
        knowledge::generate_document_summaries(&self.iteration_store, iteration, model).await
    }

    /// Generate iteration knowledge using LLM
    pub async fn generate_iteration_knowledge(
        &self,
        iteration: &crate::domain::Iteration,
        model: Arc<dyn adk_core::Llm>,
    ) -> anyhow::Result<()> {
        knowledge::generate_iteration_knowledge(&self.iteration_store, iteration, model).await
    }

    /// Inject project knowledge into iteration memory (for evolution iterations)
    pub async fn inject_project_knowledge(&self, iteration: &crate::domain::Iteration) -> anyhow::Result<()> {
        knowledge::inject_project_knowledge(&self.iteration_store, iteration).await
    }

    /// Regenerate knowledge for a specific iteration (for recovery)
    pub async fn regenerate_iteration_knowledge(
        &self,
        iteration_id: &str,
        model: Arc<dyn adk_core::Llm>,
    ) -> anyhow::Result<()> {
        knowledge::regenerate_iteration_knowledge(&self.iteration_store, iteration_id, model).await
    }
}
