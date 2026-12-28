//! Compose the daemon's shared native web-chat runtime.

use std::io;
use std::sync::Arc;

use gobby_chat::lifecycle::LifecyclePort;
use gobby_chat::ws_heartbeat::ChatRuntime;
use gobby_core::family::Extensions;

/// Resolve the native chat ports from the prepared daemon services.
pub fn build(extensions: &Extensions) -> io::Result<ChatRuntime> {
    let runtime = ChatRuntime::default();
    let lifecycle = extensions.get::<Arc<dyn LifecyclePort>>();
    Ok(match lifecycle {
        Some(port) => runtime.with_lifecycle(Arc::clone(port.as_ref())),
        None => runtime,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_chat_builder_requires_the_hook_lifecycle_port() {
        let Err(error) = build(&Extensions::default()) else {
            panic!("native chat builder must refuse a missing hook lifecycle port");
        };
        assert_eq!(
            error.to_string(),
            "native chat needs the hook lifecycle port"
        );
    }
}
