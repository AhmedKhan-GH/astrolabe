//! Live local agent activity tracking: process tree, session linking,
//! transcript readers, and inter-agent coordination messages.

pub mod coord;
pub mod link;
pub mod model;
pub mod process;
pub mod readers;
pub mod tracker;

pub use model::{
    ActivitySnapshot, AgentId, AgentKind, AgentMessage, AgentNode, AgentRunState, FeedItem, FeedKind, LinkState,
    MessageKind, TokenUsage,
};
pub use tracker::{ActivityEnv, ActivityHandle, ActivityPipeline, ActivityTracker};
