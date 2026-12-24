//! Bridge synchronous MiniJinja calls to the current async rule pass.

use std::sync::Arc;

use minijinja::{Error, ErrorKind, Value as TemplateValue};
use serde_json::{Map, Value};
use tokio::sync::{mpsc, oneshot};

use super::{HelperError, RenderError, Templates, sandbox};
use crate::condition::{Args, HelperError as ScopeError, Scope};
use crate::normalize::ToolInputError;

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
        tool_input_error: Option<ToolInputError>,
        scope: &mut dyn Scope,
    ) -> Result<String, RenderError> {
        // The template VM raises an invalid value's error only when it looks up the name.
        let unavailable = tool_input_error.map(|error| {
            let detail = format!(
                "tool input unavailable ({} in {})",
                error.code.as_str(),
                error.field
            );
            let marker = sandbox::Marker::ToolInputUnavailable(detail.clone());
            (
                "tool_input",
                TemplateValue::from(
                    Error::new(ErrorKind::InvalidOperation, detail).with_source(marker),
                ),
            )
        });
        let mut names = self
            .rule
            .template_from_str(source)
            .map(|template| template.undeclared_variables(false))
            .unwrap_or_default()
            .into_iter()
            .filter(|name| scope.has_function(name))
            .collect::<Vec<_>>();
        if names.is_empty() {
            return self.render_rule_checked(source, || {
                sandbox::context_with_bindings(&context, unavailable)
            });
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
            templates.render_rule_checked(&source, || {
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
                sandbox::context_with_bindings(&context, bindings.chain(unavailable))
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
            .map_err(|_| RenderError::Template("JoinError".into()))?
    }
}
