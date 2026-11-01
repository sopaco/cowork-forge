// Configuration Definition Module
//
// This module provides data-driven configuration for Agents, Stages, Flows,
// and Integrations. It enables the transition from hardcoded definitions
// to configurable, extensible system architecture.
//
// Skills are now handled by the `skills` module using adk-skill (agentskills.io standard).

pub mod agent_definition;
pub mod stage_definition;
pub mod flow_definition;
pub mod integration_definition;
pub mod registry;
pub mod validator;
pub mod builtin;
pub mod agent_factory;

pub use agent_definition::*;
pub use stage_definition::*;
pub use flow_definition::*;
pub use integration_definition::*;
pub use registry::*;
pub use validator::*;
pub use builtin::load_builtin_configs;
pub use agent_factory::{create_agent_for_stage, create_agents_for_stage, StageAgentBundle, create_agent_from_config, initialize_config_registry, initialize_mcp_toolsets, is_mcp_initialized};
