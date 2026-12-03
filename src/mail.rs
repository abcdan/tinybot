mod imap;
mod message;
mod smtp;
mod wire;

pub use imap::poll;
pub use smtp::{SmtpSend, send};
