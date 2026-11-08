// Config-Driven Agent Factory
//
// Creates agents based on configuration definitions instead of hardcoded functions.

use std::sync::Arc;
use anyhow::{Result, Context};

use crate::config_definition::{
    AgentDefinition, StageDefinition, StageType, IncludeContentsMode,
    global_registry,
};
use crate::instructions::*;
use crate::tools::*;
use crate::persistence::set_iteration_id;
use crate::skills::{SkillManager, SelectionPolicy};
use adk_agent::{LlmAgentBuilder, LoopAgent};
use adk_core::{Llm, Agent, IncludeContents};
use adk_skill::select_skill_prompt_block;
use adk_tool::ExitLoopTool;
use crate::llm::config::McpConfig;
use crate::tools::{create_mcp_toolsets_from_config, ConnectedMcpToolset};

/// Global MCP toolsets (initialized once at startup)
static GLOBAL_MCP_TOOLSETS: once_cell::sync::Lazy<std::sync::Mutex<Vec<ConnectedMcpToolset>>> =
    once_cell::sync::Lazy::new(|| std::sync::Mutex::new(Vec::new()));

/// Global flag to track if MCP has been initialized
static GLOBAL_MCP_INITIALIZED: once_cell::sync::Lazy<std::sync::atomic::AtomicBool> =
    once_cell::sync::Lazy::new(|| std::sync::atomic::AtomicBool::new(false));

/// Initialize MCP toolsets from configuration file
/// This should be called once at application startup after loading config
pub async fn initialize_mcp_toolsets() -> Result<usize> {
    tracing::info!("[MCP] Starting MCP initialization...");

    // Try to load config from file
    let mcp_config = match crate::llm::config::load_config() {
        Ok(config) => {
            tracing::info!("[MCP] Config loaded successfully");
            config.mcp
        }
        Err(e) => {
            tracing::warn!("[MCP] Failed to load config: {}", e);
            McpConfig::default()
        }
    };

    tracing::info!("[MCP] Config: tavily_api_key={}, deepwiki_enabled={}",
        if mcp_config.tavily_api_key.is_empty() { "empty" } else { "configured" },
        mcp_config.deepwiki_enabled);

    if !mcp_config.is_any_enabled() {
        tracing::info!("[MCP] No MCP servers enabled in config (tavily_api_key is empty and deepwiki is disabled)");
        return Ok(0);
    }

    let toolsets = create_mcp_toolsets_from_config(&mcp_config).await?;
    let count = toolsets.len();

    tracing::info!("[MCP] Created {} toolset(s) from config", count);

    if count > 0 {
        // Store in global static
        {
            let mut guard = GLOBAL_MCP_TOOLSETS.lock().unwrap();
            *guard = toolsets;
            tracing::info!("[MCP] Stored {} toolset(s) in GLOBAL_MCP_TOOLSETS", guard.len());
        }
        tracing::info!("[MCP] MCP initialization completed with {} toolset(s)", count);
        GLOBAL_MCP_INITIALIZED.store(true, std::sync::atomic::Ordering::SeqCst);
    } else {
        tracing::warn!("[MCP] MCP config enabled but no servers connected");
    }

    Ok(count)
}

/// Check if MCP has been initialized
pub fn is_mcp_initialized() -> bool {
    GLOBAL_MCP_INITIALIZED.load(std::sync::atomic::Ordering::SeqCst)
}

/// Add MCP toolsets to an agent builder if they are available
pub fn add_mcp_toolsets_to_builder(builder: LlmAgentBuilder) -> LlmAgentBuilder {
    tracing::info!("[MCP] add_mcp_toolsets_to_builder called, attempting to acquire lock...");

    // Wait for lock (blocks if MCP is initializing)
    let guard = match GLOBAL_MCP_TOOLSETS.lock() {
        Ok(g) => {
            tracing::info!("[MCP] Lock acquired, toolsets count: {}", g.len());
            g
        }
        Err(e) => {
            tracing::error!("[MCP] Failed to acquire MCP lock: {}", e);
            return builder;
        }
    };

    if guard.is_empty() {
        tracing::warn!("[MCP] GLOBAL_MCP_TOOLSETS is empty! This is unexpected if MCP was configured.");
        tracing::warn!("[MCP] MCP initialized flag: {}", GLOBAL_MCP_INITIALIZED.load(std::sync::atomic::Ordering::SeqCst));
        return builder;
    }

    // Add all MCP toolsets to the agent using .toolset() method
    let mut current_builder = builder;
    for connected in guard.iter() {
        tracing::info!("[MCP] Adding MCP toolset '{}' to agent", connected.name);
        current_builder = current_builder.toolset(connected.toolset.clone());
    }

    tracing::info!("[MCP] Successfully added {} MCP toolset(s) to agent", guard.len());
    current_builder
}

/// Get a list of configured MCP server names (for injecting into agent instructions)
pub fn get_mcp_server_names() -> Vec<String> {
    match GLOBAL_MCP_TOOLSETS.lock() {
        Ok(guard) => guard.iter().map(|t| t.name.clone()).collect(),
        Err(_) => Vec::new(),
    }
}

/// Default max characters to inject from skill body
const DEFAULT_MAX_SKILL_CHARS: usize = 6400;

/// Build a skill context string for injection into agent instructions
///
/// Selects relevant skills based on agent metadata (tags, description, stage type)
/// and returns a formatted context block to prepend to instructions.
fn build_skill_context(definition: &AgentDefinition, stage_type: Option<&StageType>) -> Option<String> {
    // Try to load skills from current directory
    let manager = match SkillManager::for_project(".") {
        Ok(m) => m,
        Err(_) => return None, // No skills available
    };

    if manager.is_empty() {
        return None;
    }

    // Build query from agent metadata
    let query = build_skill_query(definition, stage_type);

    // Select matching skill
    let policy = SelectionPolicy::default();
    let (skill_match, prompt_block) = select_skill_prompt_block(
        manager.index(),
        &query,
        &policy,
        DEFAULT_MAX_SKILL_CHARS,
    )?;

    tracing::info!(
        "Injected skill '{}' into agent '{}' (score: {:.2})",
        skill_match.skill.name,
        definition.id,
        skill_match.score
    );

    Some(prompt_block)
}

/// Build a query string for skill matching based on agent metadata
fn build_skill_query(definition: &AgentDefinition, stage_type: Option<&StageType>) -> String {
    let mut parts = Vec::new();

    // Add agent description
    if let Some(desc) = &definition.description {
        parts.push(desc.clone());
    }

    // Add tags
    parts.extend(definition.tags.clone());

    // Add stage type context
    if let Some(st) = stage_type {
        let stage_str = match st {
            StageType::Simple => "simple execution",
            StageType::ActorCritic => "iterative refinement actor critic",
        };
        parts.push(stage_str.to_string());
    }

    // Join all parts
    parts.join(" ")
}

/// Create an agent from configuration definition
pub fn create_agent_from_config(
    definition: &AgentDefinition,
    model: Arc<dyn Llm>,
    iteration_id: String,
) -> Result<Arc<dyn Agent>> {
    create_agent_from_config_with_stage(definition, model, iteration_id, None)
}

/// Create an agent from configuration definition with optional stage context for skill matching
pub fn create_agent_from_config_with_stage(
    definition: &AgentDefinition,
    model: Arc<dyn Llm>,
    iteration_id: String,
    stage_type: Option<&StageType>,
) -> Result<Arc<dyn Agent>> {
    // Resolve instruction from reference
    let base_instruction = resolve_instruction(&definition.instruction, &iteration_id)?;

    // Build skill context and combine with base instruction
    let instruction = if let Some(skill_context) = build_skill_context(definition, stage_type) {
        format!(
            "## Relevant Skills\n\n{}\n\n---\n\n## Agent Instructions\n\n{}",
            skill_context,
            base_instruction
        )
    } else {
        base_instruction
    };

    // Create agent builder
    let mut builder = LlmAgentBuilder::new(&definition.id)
        .instruction(&instruction)
        .model(model);
    builder = apply_model_settings(builder, &definition.model, &definition.id);

    // Add tools based on tool references
    for tool_ref in &definition.tools {
        let tool = create_tool_from_reference(&tool_ref.tool_id, &iteration_id)?;
        builder = builder.tool(tool);
    }

    // Add MCP toolsets if available
    builder = add_mcp_toolsets_to_builder(builder);

    // Set content inclusion mode from config
    let include_contents = include_contents_mode_to_adk(&definition.include_contents);
    builder = builder.include_contents(include_contents);

    // Build the agent
    let agent = builder.build()
        .with_context(|| format!("Failed to build agent: {}", definition.id))?;

    Ok(Arc::new(agent))
}

/// Apply the sampling parameters declared in the agent definition.
///
/// These fields were parsed from the JSON configs but never reached the model:
/// every agent ran with the provider default, so a critic configured at
/// `temperature: 0.3` actually sampled at whatever the provider decided (1.0 for
/// OpenAI). The knobs existed only on paper.
///
/// `adk-agent` maps `generate_content_config.temperature/top_p/max_output_tokens`
/// onto the provider request (`adk-model` reads them when building the body), so
/// setting them here is the whole fix.
fn apply_model_settings(
    mut builder: LlmAgentBuilder,
    settings: &crate::config_definition::ModelConfig,
    agent_id: &str,
) -> LlmAgentBuilder {
    let (temperature, top_p, max_tokens) = resolve_sampling(settings);

    if let Some(temperature) = temperature {
        builder = builder.temperature(temperature);
    }
    if let Some(top_p) = top_p {
        builder = builder.top_p(top_p);
    }
    if let Some(max_tokens) = max_tokens {
        builder = builder.max_output_tokens(max_tokens);
    } else if settings.max_tokens.is_some() {
        tracing::warn!(
            "[AgentFactory] Ignoring invalid max_tokens={:?} for agent '{}'",
            settings.max_tokens,
            agent_id
        );
    }

    builder
}

/// Normalise the declared sampling parameters into values a provider accepts.
///
/// Providers reject out-of-range input, so a typo in a JSON file would fail the
/// whole stage. Clamping keeps the run alive; the log tells us the config is off.
fn resolve_sampling(
    settings: &crate::config_definition::ModelConfig,
) -> (Option<f32>, Option<f32>, Option<i32>) {
    let temperature = settings.temperature.map(|t| t.clamp(0.0, 2.0));
    let top_p = settings.top_p.map(|p| p.clamp(0.0, 1.0));
    let max_tokens = settings
        .max_tokens
        .and_then(|tokens| i32::try_from(tokens).ok())
        .filter(|tokens| *tokens > 0);

    (temperature, top_p, max_tokens)
}

/// Create a loop agent (Actor-Critic) from stage definition
pub fn create_loop_agent_from_config(
    stage_definition: &StageDefinition,
    model: Arc<dyn Llm>,
    iteration_id: String,
) -> Result<Arc<dyn Agent>> {
    let (workflow, _actor) = create_actor_critic_from_config(stage_definition, model, iteration_id)?;
    Ok(workflow)
}

/// Build the actor-critic pair plus the loop that runs them.
///
/// Returns `(workflow, actor)`. The actor is returned separately because the
/// stage executor sometimes has to address one agent rather than the whole loop
/// — notably when the artifact was described but never written.
fn create_actor_critic_from_config(
    stage_definition: &StageDefinition,
    model: Arc<dyn Llm>,
    iteration_id: String,
) -> Result<(Arc<dyn Agent>, Arc<dyn Agent>)> {
    let actor_critic = stage_definition.actor_critic.as_ref()
        .with_context(|| format!("Stage {} is ActorCritic type but has no actor_critic config", stage_definition.id))?;

    // Get actor definition from registry
    let registry = global_registry();
    let actor_def = registry.get_agent(&actor_critic.actor)
        .with_context(|| format!("Actor agent not found: {}", actor_critic.actor))?;
    let critic_def = registry.get_agent(&actor_critic.critic)
        .with_context(|| format!("Critic agent not found: {}", actor_critic.critic))?;

    // Create actor agent with skill injection
    let actor = create_simple_agent_from_config_with_stage(
        &actor_def,
        model.clone(),
        iteration_id.clone(),
        Some(&StageType::ActorCritic)
    )?;

    // Create critic agent with skill injection
    let critic = create_simple_agent_from_config_with_stage(
        &critic_def,
        model,
        iteration_id,
        Some(&StageType::ActorCritic)
    )?;

    // Create loop agent
    let max_iterations = actor_critic.max_iterations;
    let mut loop_agent = LoopAgent::new(
        &stage_definition.id,
        vec![actor.clone(), critic],
    );
    loop_agent = loop_agent.with_max_iterations(max_iterations);

    Ok((Arc::new(loop_agent), actor))
}

/// Create a simple (non-loop) agent from config with optional stage context for skill matching
fn create_simple_agent_from_config_with_stage(
    definition: &AgentDefinition,
    model: Arc<dyn Llm>,
    iteration_id: String,
    stage_type: Option<&StageType>,
) -> Result<Arc<dyn Agent>> {
    // Resolve instruction
    let base_instruction = resolve_instruction(&definition.instruction, &iteration_id)?;

    // Build skill context and combine with base instruction
    let instruction = if let Some(skill_context) = build_skill_context(definition, stage_type) {
        format!(
            "## Relevant Skills\n\n{}\n\n---\n\n## Agent Instructions\n\n{}",
            skill_context,
            base_instruction
        )
    } else {
        base_instruction
    };

    // Create agent builder
    let mut builder = LlmAgentBuilder::new(&definition.id)
        .instruction(&instruction)
        .model(model);
    builder = apply_model_settings(builder, &definition.model, &definition.id);

    // Add tools
    for tool_ref in &definition.tools {
        let tool = create_tool_from_reference(&tool_ref.tool_id, &iteration_id)?;
        builder = builder.tool(tool);
    }

    // Add MCP toolsets if available
    builder = add_mcp_toolsets_to_builder(builder);

    // Set content inclusion mode:
    // - Actor agents use Default to see Critic feedback across LoopAgent iterations
    //   (they explicitly set "include_contents": "default" in JSON configs).
    // - Critic agents use None to avoid paying for Actor's full conversation history;
    //   Critics load artifacts via tools (load_prd_doc, get_plan, etc.) rather than
    //   reading conversation history, which significantly reduces token usage.
    // - Single-role stages (idea / check / delivery) also use Default now: their
    //   session is scoped to that one stage, so the history is their own previous
    //   turn — which is exactly what the "save your artifact" follow-up needs in
    //   order to reach the document it just wrote.
    let include_contents = match &definition.include_contents {
        IncludeContentsMode::None => IncludeContents::None,
        IncludeContentsMode::Default => IncludeContents::Default,
        IncludeContentsMode::All => IncludeContents::Default,
        IncludeContentsMode::Selected(_) => IncludeContents::Default,
    };
    builder = builder.include_contents(include_contents);

    let agent = builder.build()
        .with_context(|| format!("Failed to build agent: {}", definition.id))?;

    Ok(Arc::new(agent))
}

/// Resolve instruction from reference string
fn resolve_instruction(reference: &str, iteration_id: &str) -> Result<String> {
    if let Some(content) = reference.strip_prefix("inline://") {
        Ok(content.replace("{ITERATION_ID}", iteration_id))
    } else if let Some(path) = reference.strip_prefix("file://") {
        // Load from file
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to load instruction file: {}", path))?;
        Ok(content.replace("{ITERATION_ID}", iteration_id))
    } else if let Some(name) = reference.strip_prefix("builtin://") {
        // Use built-in instruction
        let instruction = get_builtin_instruction(name)
            .with_context(|| format!("Unknown built-in instruction: {}", name))?;
        Ok(instruction.replace("{ITERATION_ID}", iteration_id))
    } else {
        // Treat as built-in by default (backward compatibility)
        if let Some(instruction) = get_builtin_instruction(reference) {
            Ok(instruction.replace("{ITERATION_ID}", iteration_id))
        } else {
            Ok(reference.replace("{ITERATION_ID}", iteration_id))
        }
    }
}

/// Get built-in instruction by name
fn get_builtin_instruction(name: &str) -> Option<&'static str> {
    match name {
        // Idea agent
        "idea_agent" => Some(IDEA_AGENT_INSTRUCTION),

        // PRD agents
        "prd_actor" => Some(PRD_ACTOR_INSTRUCTION),
        "prd_critic" => Some(PRD_CRITIC_INSTRUCTION),

        // Design agents
        "design_actor" => Some(DESIGN_ACTOR_INSTRUCTION),
        "design_critic" => Some(DESIGN_CRITIC_INSTRUCTION),

        // Plan agents
        "plan_actor" => Some(PLAN_ACTOR_INSTRUCTION),
        "plan_critic" => Some(PLAN_CRITIC_INSTRUCTION),

        // Coding agents
        "coding_actor" => Some(CODING_ACTOR_INSTRUCTION),
        "coding_critic" => Some(CODING_CRITIC_INSTRUCTION),

        // Other agents
        "check_agent" => Some(CHECK_AGENT_INSTRUCTION),
        "delivery_agent" => Some(DELIVERY_AGENT_INSTRUCTION),
        "summary_agent" => Some(SUMMARY_AGENT_INSTRUCTION),
        "knowledge_gen_agent" => Some(KNOWLEDGE_GEN_AGENT_INSTRUCTION),
        "project_manager" => Some(PROJECT_MANAGER_AGENT_INSTRUCTION),

        _ => None,
    }
}

/// Create a tool instance from a tool reference
fn create_tool_from_reference(tool_id: &str, iteration_id: &str) -> Result<Arc<dyn adk_tool::Tool>> {
    // Map tool IDs to tool instances
    let tool: Arc<dyn adk_tool::Tool> = match tool_id {
        // Idea tools
        "save_idea" => Arc::new(SaveIdeaTool),

        // Data tools
        "create_requirement" => Arc::new(CreateRequirementTool),
        "update_requirement" => Arc::new(UpdateRequirementTool),
        "delete_requirement" => Arc::new(DeleteRequirementTool),
        "get_requirements" => Arc::new(GetRequirementsTool),
        "add_feature" => Arc::new(AddFeatureTool),
        "update_feature" => Arc::new(UpdateFeatureTool),
        "update_feature_status" => Arc::new(UpdateFeatureStatusTool),
        "create_task" => Arc::new(CreateTaskTool),
        "update_task_status" => Arc::new(UpdateTaskStatusTool),
        "get_design" => Arc::new(GetDesignTool),

        // File tools
        "read_file" => Arc::new(ReadFileTool),
        "write_file" => Arc::new(WriteFileTool),
        "edit_file" => Arc::new(EditFileTool),
        "list_files" => Arc::new(ListFilesTool),
        "run_command" => Arc::new(RunCommandTool),
        "read_file_truncated" => Arc::new(ReadFileTruncatedTool),

        // Search tools
        "grep" => Arc::new(GrepTool),
        "glob" => Arc::new(GlobTool),

        // Document tools
        "load_idea" => Arc::new(LoadIdeaTool),
        "load_prd_doc" => Arc::new(LoadPrdDocTool),
        "load_design_doc" => Arc::new(LoadDesignDocTool),
        "load_plan_doc" => Arc::new(LoadPlanDocTool),
        "save_prd_doc" => Arc::new(SavePrdDocTool),
        "save_design_doc" => Arc::new(SaveDesignDocTool),
        "save_plan_doc" => Arc::new(SavePlanDocTool),
        "save_delivery_report" => Arc::new(SaveDeliveryReportTool),
        "save_check_report" => Arc::new(SaveCheckReportTool),

        // Design tools
        "create_design_component" => Arc::new(CreateDesignComponentTool),
        "add_component" => Arc::new(CreateDesignComponentTool), // Alias for backward compatibility

        // Plan tools
        "get_plan" => Arc::new(GetPlanTool),
        "get_implementation_plan" => Arc::new(GetPlanTool), // Alias for backward compatibility

        // Validation tools
        "check_feature_coverage" => Arc::new(CheckFeatureCoverageTool),
        "check_task_dependencies" => Arc::new(CheckTaskDependenciesTool),
        "check_tests" => Arc::new(CheckTestsTool),
        "check_lint" => Arc::new(CheckLintTool),
        "check_data_format" => Arc::new(CheckDataFormatTool),

        // HITL tools
        "provide_feedback" => Arc::new(ProvideFeedbackTool),
        "load_feedback_history" => Arc::new(LoadFeedbackHistoryTool),
        "review_with_feedback_content" => Arc::new(ReviewWithFeedbackContentTool),
        "request_human_review" => Arc::new(RequestHumanReviewTool),
        "ask_user" => Arc::new(AskUserTool),

        // Memory tools
        "query_memory" => Arc::new(QueryMemoryTool::new(iteration_id.to_string())),
        "save_insight" => Arc::new(SaveInsightTool::new(iteration_id.to_string())),
        "save_issue" => Arc::new(SaveIssueTool::new(iteration_id.to_string())),
        "save_learning" => Arc::new(SaveLearningTool::new(iteration_id.to_string())),
        "promote_to_decision" => Arc::new(PromoteToDecisionTool::new(iteration_id.to_string())),
        "promote_to_pattern" => Arc::new(PromoteToPatternTool::new(iteration_id.to_string())),

        // Deployment tools
        "copy_workspace_to_project" => Arc::new(CopyWorkspaceToProjectTool),

        // Flow control tools
        "exit_loop" => Arc::new(NotifiedTool::new(ExitLoopTool::new(), "exit_loop")),
        "goto_stage" => Arc::new(GotoStageTool),

        // PM tools (require iteration_id)
        "pm_goto_stage" => Arc::new(PMGotoStageTool::new(iteration_id.to_string())),
        "pm_create_iteration" => Arc::new(PMCreateIterationTool::new(iteration_id.to_string())),
        "pm_respond" => Arc::new(PMRespondTool),
        "pm_save_decision" => Arc::new(PMSaveDecisionTool::new(iteration_id.to_string())),

        _ => return Err(anyhow::anyhow!("Unknown tool: {}", tool_id)),
    };

    Ok(tool)
}

/// Create an agent for a stage using configuration
pub fn create_agent_for_stage(
    stage_id: &str,
    model: Arc<dyn Llm>,
    iteration_id: String,
) -> Result<Arc<dyn Agent>> {
    Ok(create_agents_for_stage(stage_id, model, iteration_id)?.main)
}

/// The agents one stage run needs.
pub struct StageAgentBundle {
    /// What the stage runs: the single agent, or the actor-critic loop.
    pub main: Arc<dyn Agent>,
    /// Who is asked to save an artifact that `main` described but never wrote.
    ///
    /// For an actor-critic stage this is the actor, not the loop. Sending the
    /// save turn into the loop also runs the critic, which reviews an artifact
    /// that still does not exist, repeats its finding, and burns the turn that
    /// was meant to produce the file.
    pub writer: Arc<dyn Agent>,
}

/// Create every agent a stage needs, keeping the actor addressable.
pub fn create_agents_for_stage(
    stage_id: &str,
    model: Arc<dyn Llm>,
    iteration_id: String,
) -> Result<StageAgentBundle> {
    // Set iteration ID for data tools
    set_iteration_id(iteration_id.clone());

    // Get stage definition from registry
    let registry = global_registry();
    let stage = registry.get_stage(stage_id)
        .with_context(|| format!("Stage not found: {}", stage_id))?;

    // Create agent based on stage type
    match &stage.stage_type {
        StageType::Simple => {
            let agent_id = stage.agent.as_ref()
                .with_context(|| format!("Simple stage {} has no agent reference", stage_id))?;
            let agent_def = registry.get_agent(agent_id)
                .with_context(|| format!("Agent not found: {}", agent_id))?;
            let agent = create_agent_from_config_with_stage(&agent_def, model, iteration_id, Some(&stage.stage_type))?;
            Ok(StageAgentBundle {
                writer: agent.clone(),
                main: agent,
            })
        }
        StageType::ActorCritic => {
            let (workflow, actor) = create_actor_critic_from_config(&stage, model, iteration_id)?;
            Ok(StageAgentBundle {
                main: workflow,
                writer: actor,
            })
        }
    }
}

/// Initialize the configuration registry with built-in configs and user configs
pub fn initialize_config_registry() -> Result<()> {
    let registry = global_registry();

    // Load built-in configs first
    let builtin_report = crate::config_definition::load_builtin_configs(&registry)?;

    tracing::info!(
        "Loaded built-in configs: {} agents, {} stages, {} flows",
        builtin_report.agents_loaded, builtin_report.stages_loaded, builtin_report.flows_loaded
    );

    if builtin_report.has_errors() {
        for error in &builtin_report.errors {
            tracing::warn!("Built-in config load error: {}", error);
        }
    }

    // Load user configs (will override built-in with same ID)
    let user_report = registry.load_user_configs()?;

    if user_report.agents_loaded > 0 || user_report.stages_loaded > 0 || user_report.flows_loaded > 0 {
        tracing::info!(
            "Loaded user configs: {} agents, {} stages, {} flows, {} integrations",
            user_report.agents_loaded, user_report.stages_loaded,
            user_report.flows_loaded, user_report.integrations_loaded
        );
    }

    if !user_report.errors.is_empty() {
        for error in &user_report.errors {
            tracing::warn!("User config load error: {}", error);
        }
    }

    let stats = registry.stats();
    tracing::info!(
        "Config registry initialized: {} agents, {} stages, {} flows total",
        stats.agents, stats.stages, stats.flows
    );

    Ok(())
}

/// Convert config IncludeContentsMode to adk_core::IncludeContents
fn include_contents_mode_to_adk(mode: &IncludeContentsMode) -> IncludeContents {
    match mode {
        IncludeContentsMode::None => IncludeContents::None,
        IncludeContentsMode::Default => IncludeContents::Default,
        IncludeContentsMode::All => IncludeContents::Default,
        IncludeContentsMode::Selected(_) => IncludeContents::Default,
    }
}

#[cfg(test)]
mod model_settings_tests {
    use super::*;
    use crate::config_definition::ModelConfig;

    fn settings(
        temperature: Option<f32>,
        top_p: Option<f32>,
        max_tokens: Option<u32>,
    ) -> ModelConfig {
        ModelConfig {
            model_id: None,
            temperature,
            top_p,
            max_tokens,
        }
    }

    #[test]
    fn declared_sampling_parameters_are_forwarded() {
        let (temperature, top_p, max_tokens) =
            resolve_sampling(&settings(Some(0.3), Some(0.9), Some(2048)));

        assert_eq!(temperature, Some(0.3));
        assert_eq!(top_p, Some(0.9));
        assert_eq!(max_tokens, Some(2048));
    }

    #[test]
    fn unset_parameters_stay_unset() {
        // "not configured" must reach the provider as "not configured", not as
        // some inherited default — that is what made the JSON knobs dead.
        let (temperature, top_p, max_tokens) = resolve_sampling(&settings(None, None, None));

        assert!(temperature.is_none());
        assert!(top_p.is_none());
        assert!(max_tokens.is_none());
    }

    #[test]
    fn out_of_range_values_are_clamped_not_rejected() {
        let (temperature, top_p, _) = resolve_sampling(&settings(Some(3.5), Some(1.4), None));

        assert_eq!(temperature, Some(2.0));
        assert_eq!(top_p, Some(1.0));

        let (temperature, _, _) = resolve_sampling(&settings(Some(-0.2), None, None));
        assert_eq!(temperature, Some(0.0));
    }

    #[test]
    fn zero_max_tokens_is_dropped() {
        // `max_output_tokens: 0` would ask the model for nothing; drop it rather
        // than send a request that can only fail.
        let (_, _, max_tokens) = resolve_sampling(&settings(None, None, Some(0)));
        assert!(max_tokens.is_none());
    }
}
