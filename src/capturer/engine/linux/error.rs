use std::sync::PoisonError;

use pipewire::spa::pod::serialize::GenError;
use thiserror::Error;

/// Every failure the Linux (portal + PipeWire) engine can produce.
///
/// Derived: `Display` is `#[error("{0}")]` on every variant, i.e. exactly the
/// message string the engine used to build by hand (`e.to_string()` into
/// `LinCapError::new`), so user-visible text is unchanged. `#[from]` keeps the
/// `?` sites in `portal.rs`/`mod.rs` working and additionally exposes the
/// underlying error through `source()`.
#[derive(Debug, Error)]
pub enum LinCapError {
    /// Free-form message produced by this engine's own checks.
    #[error("{0}")]
    Message(String),

    #[error("{0}")]
    PipeWire(#[from] pipewire::Error),

    #[error("{0}")]
    Dbus(#[from] dbus::Error),

    #[error("{0}")]
    PodSerializer(#[from] GenError),

    /// Handshake with `LinuxCapturer::new` (a `bool` readiness ping).
    #[error("{0}")]
    ReadyChannel(#[from] std::sync::mpsc::SendError<bool>),

    /// A mutex was poisoned by a panic on another thread.
    #[error("{0}")]
    Lock(String),
}

impl LinCapError {
    pub fn new(msg: String) -> Self {
        Self::Message(msg)
    }
}

impl<T> From<PoisonError<T>> for LinCapError {
    /// `PoisonError<T>` is generic, so `#[from]` cannot express it; the impl is
    /// kept by hand (and its message is still `PoisonError`'s own `Display`).
    fn from(e: PoisonError<T>) -> Self {
        Self::Lock(e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn displays_the_wrapped_message() {
        let err = LinCapError::new(String::from("User cancelled the interaction"));
        assert_eq!(err.to_string(), "User cancelled the interaction");
    }
}
