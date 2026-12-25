//! Rows for the observation lane; its lane pair adds them.
//!
//! Wave B (#26901): the door's observation arm and usage frame (`arm`) and the web-chat
//! lifecycle port (`lifecycle`). The attached-session voice rows (A5) need the shared
//! `attached_voice` handle and land in the post-5243/5231 window.

#[path = "observation/arm.rs"]
mod arm;

#[path = "observation/lifecycle.rs"]
mod lifecycle;
