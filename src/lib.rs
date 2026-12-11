pub mod action_items;
pub mod agent_service;
pub mod auth;
pub mod catalog_bridge;
pub mod config;
pub mod conversation_context;
pub mod conversation_protocol;
pub mod conversation_service;
pub mod conversation_store;
pub mod error;
pub mod facilitator;
pub mod memory_engine_client;
pub mod protocol;
mod room_skill_completion;
mod room_skill_dispatch;
pub mod room_skills;
pub mod room_text_turn;
mod room_text_turn_service;
pub mod rooms;
pub mod store;
pub mod ws;

pub const PRODUCT_NAME: &str = "ThoughtKhoral";
pub const SERVICE_NAME: &str = "thought-khoral-room-gateway";

pub use agent_service::{
    ClaimRequest, ContextResponse, NormalizedAgentTaskUpdate, RoomContextPacket, TaskUpdateRequest,
};
pub use auth::{Actor, ActorRole, AuthConfigurationError, AuthValidator};
pub use facilitator::{
    MemoryEngineDraftProposal, MemoryProposalValidationError, NewDecisionProposal,
    validate_memory_engine_proposal,
};
pub use protocol::{
    ChatDelivery, ChatMention, ChatMentionAlias, ChatSend, MAX_CHAT_MENTIONS, RpcError,
    ValidatedRequest, validate_request,
};
pub use rooms::{GatewayState, WebSocketPolicy, WebSocketPolicyError};
pub use store::{
    AGENT_TASK_LEASE_DURATION, AgentSkillId, AgentTaskContext, AgentTaskLease, AgentTaskRecord,
    AgentTaskStart, AgentTaskStartResult, AgentTaskState, AgentTaskStore, AgentTaskUpdate,
    NewEvent, RoomEvent, StoreError, agent_task, append_event, claim_agent_task, context_for_lease,
    events_after, record_agent_task_update,
};
pub use ws::{app, gateway_status};
