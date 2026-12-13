//! Bridge synchronous MiniJinja calls to the current async rule pass.

use std::sync::Arc;

use serde_json::{Map, Value};
use tokio::sync::{mpsc, oneshot};

use super::{HelperError, RenderError, TemplateMode, Templates, sandbox};
use crate::condition::{Args, HelperError as ScopeError, Scope};

struct Call {
    name: Arc<str>,
    args: Args,
    reply: oneshot::Sender<Result<Value, HelperError>>,
}

impl Templates {
    pub(crate) async fn render_rule_with_scope(
        self: &Arc<Self>,
        source: &str,
        context: Map<String, Value>,
        scope: &mut dyn Scope,
    ) -> Result<String, RenderError> {
        let mut names = self
            .rule
            .template_from_str(source)
            .map(|template| template.undeclared_variables(false))
            .unwrap_or_default()
            .into_iter()
            .filter(|name| scope.has_function(name))
            .collect::<Vec<_>>();
        if names.is_empty() {
            return self.render(TemplateMode::Rule, source, &context);
        }
        names.sort_unstable();

        // MiniJinja evaluates each call in order on a blocking worker. Dropping the
        // pass closes both the request channel and any in-flight reply.
        let (sender, mut receiver) = mpsc::channel::<Call>(1);
        let templates = Arc::clone(self);
        let source = source.to_owned();
        let render = tokio::task::spawn_blocking(move || {
            if sender.is_closed() {
                return Err(RenderError::DeadlineExceeded);
            }
            templates.render_rule(&source, || {
                let bindings = names.iter().map(|name| {
                    let sender = sender.clone();
                    let call_name: Arc<str> = Arc::from(name.as_str());
                    let callable = sandbox::scoped_helper(move |args| {
                        let (reply, result) = oneshot::channel();
                        sender
                            .blocking_send(Call {
                                name: Arc::clone(&call_name),
                                args,
                                reply,
                            })
                            .map_err(|_| HelperError::DeadlineExceeded)?;
                        result
                            .blocking_recv()
                            .map_err(|_| HelperError::DeadlineExceeded)?
                    });
                    (name.as_str(), callable)
                });
                sandbox::context_with_bindings(&context, bindings)
            })
        });

        while let Some(Call { name, args, reply }) = receiver.recv().await {
            let result = scope.call(&name, args).await.map(|value| value.to_json());
            let result = result.map_err(|error| match error {
                ScopeError::Deadline | ScopeError::Cancelled => HelperError::DeadlineExceeded,
                ScopeError::Exception | ScopeError::Seam | ScopeError::UnavailableReader => {
                    HelperError::Failed("rule template helper failed".into())
                }
            });
            if reply.send(result).is_err() {
                break;
            }
        }
        render
            .await
            .map_err(|error| RenderError::Template(error.to_string()))?
    }
}
