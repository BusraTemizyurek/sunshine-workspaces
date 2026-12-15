//! Azure plumbing shared by the Azure-backed crates: Entra ID tokens and REST retry timing.

mod credential;
mod retry;

pub use credential::{credential_for, TokenCredential};
pub use retry::{backoff, retry_after, RetryPolicy};
