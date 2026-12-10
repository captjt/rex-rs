//! The traits that tie a params struct to its method name and result type.

use serde::Serialize;
use serde::de::DeserializeOwned;

/// A core server method, such as `session.view`.
///
/// Every params struct in [`crate::api`] implements this, so a call is
/// `client.call(api::session::View { session_id }).await?`.
pub trait Method: Serialize + Send + Sync {
    /// The method's name on the wire.
    const NAME: &'static str;
    /// Whether the server runs this method one at a time, in arrival order, with the other
    /// ordered methods on the connection.
    const ORDERED: bool;
    /// What the method returns.
    type Output: DeserializeOwned + Send + 'static;
}

/// A method that a block provides, such as `com.superlogical.terminal.write`.
///
/// The params struct holds the method's own arguments. The client wraps them with the block's
/// `session_id` and `block_id`.
pub trait BlockMethod: Serialize + Send + Sync {
    /// The creator whose blocks provide the method, such as `com.superlogical.terminal`.
    const CREATOR: &'static str;
    /// The method's full name, such as `com.superlogical.terminal.write`.
    const NAME: &'static str;
    /// The method's short name, such as `write`.
    const SHORT_NAME: &'static str;
    /// What the method returns.
    type Output: DeserializeOwned + Send + 'static;
}
