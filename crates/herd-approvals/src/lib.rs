//! Auto-approve policy and the store-backed approval broker.

pub mod broker;
pub mod policy;

pub use broker::StoreBroker;
pub use policy::Policy;
