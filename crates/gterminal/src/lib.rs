//! Terminal keep-set for the Gobby `gterm` host and `gclient` workspace.
//!
//! `src/ghostty/`, `src/pane/`, and `src/pty/` compile only with the `vt-engine`
//! feature. Wire protocol, input encoding, layout, selection, and theme modules
//! stay feature-free so default-feature builds remain Zig-free. `src/host/`
//! serves Unix sockets and signals, so it and `src/ipc.rs`, its socket layer,
//! compile only on Unix.

pub mod control;
#[cfg(unix)]
pub mod direct_pane_refs;

#[cfg(feature = "vt-engine")]
pub(crate) const GTERM_ENV_VAR: &str = "GTERM_ENV";
#[cfg(feature = "vt-engine")]
pub(crate) const GTERM_ENV_VALUE: &str = "1";

#[cfg(feature = "vt-engine")]
pub mod gterm;
#[cfg(unix)]
pub mod host;
pub mod input;
#[cfg(unix)]
pub mod ipc;
pub mod layout;
pub mod platform;
pub mod protocol;
#[cfg(feature = "vt-engine")]
pub mod pty;
pub mod raw_input;
#[cfg(any(unix, feature = "vt-engine"))]
pub mod render_prof;
#[cfg(feature = "vt-engine")]
pub mod runtime;
pub mod selection;
pub mod terminal_modes;
pub mod terminal_theme;
#[cfg(all(unix, any(feature = "vt-engine", test)))]
pub(crate) mod test_seam;

#[cfg(feature = "vt-engine")]
pub mod ghostty;
#[cfg(feature = "vt-engine")]
pub mod kitty_graphics;
#[cfg(feature = "vt-engine")]
pub mod pane;
