//! Keys (#RUST-48): one end-to-end encrypted credential store as a core
//! module, with swappable providers. Spec: `docs/spec/09-keys.md`; the
//! fixtures in `fixtures/ekeys/` are the spec.
//!
//! - [`item`]: the item model, metadata and the secret [`Value`].
//! - [`policy`]: key × who × where.
//! - [`audit`]: one record per attempt.
//! - [`provider`]: the provider interface (`get`, `put`, `list`, `watch`),
//!   and the [`provider::Memory`] provider.
//! - [`Keys`]: the core and the consumer interface: the router across
//!   providers in lookup order, the policy check, the sealed prompt, the
//!   audit. It keeps no value between calls.
//! - [`vault`]: the local vault, end-to-end encrypted, synced P2P as the
//!   signed team log of `identity`.
//! - [`keepassxc`]: logins from a running KeePassXC, read-only, through
//!   its browser-integration protocol.
//! - [`consumers`]: a git credential helper and an ssh-agent.
//!
//! Secrets are used, never read: a consumer asks the core to use a key for
//! one host, one signature, one code or one sink. Only `reveal` returns a
//! value, to a person, behind the sealed prompt.

pub mod audit;
pub mod consumers;
mod hex;
pub mod item;
pub mod keepassxc;
mod keys;
pub mod policy;
pub mod provider;
pub mod totp;
pub mod vault;

pub use audit::{Audit, MemoryAudit, Outcome, Record};
pub use item::{Draft, ItemId, ItemRef, Kind, Meta, Scope, TotpParams, Value};
pub use keys::{Answer, Ask, Error, Keys, Question, SealedPrompt, Sink};
pub use policy::{Action, Decision, Policy, Reason, Rule, Where, Who};
pub use provider::{Change, Info, Memory, Provider, ProviderError, Put, Watch};
pub use vault::LocalVault;
