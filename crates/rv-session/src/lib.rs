//! Tokio-backed VNC session for RV.

mod apple;
mod ard;
mod clipboard;
mod codec;
mod compositor;
mod encodings;
mod error;
mod rfb;
mod session;
mod vencrypt;

pub use compositor::Framebuffer;
pub use encodings::encodings_for;
pub use error::SessionError;
pub use rfb::{Encoding, Rect};
#[cfg(feature = "test-support")]
pub use session::SessionTestPeer;
pub use session::{SessionCommand, SessionEvent, SessionHandle, coalesce_frames};
pub use vencrypt::VENCRYPT_SECURITY_TYPE;

#[cfg(test)]
mod tests;
