#[path = "helpers_native.rs"]
mod native;

use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HelperCase {
    Inventory,
    PrepareAndMatch,
    AdmitRegexes,
    WriteScope,
    CredentialPaths,
    SessionScope,
    Capabilities,
    DeclaredPaths,
    AssistantResponse,
    DefinitionPins,
    ReadDefinition,
    PosixCommand,
    RemoteFetch,
    LaunchAuthority,
    DeliveryTool,
    PendingMessages,
    SyncDescription(DescriptionSite),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DescriptionSite {
    Input,
    Normalized,
    Restore,
    Update,
    Create,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    Unavailable,
    UnavailableReader,
    Syntax,
    Tokenization,
    Depth,
    Resource,
    Opaque,
    Matcher,
    VerboseFlag,
    LaunchDepth,
    UnexpectedEvaluation,
}

#[derive(Debug, PartialEq)]
pub enum Invocation {
    Compile(Value),
    Search(Value),
    CheckoutPaths(Value),
    Session(Value),
    Definition(Value),
    HasPendingMessages(Value),
    PendingMessageCount(Value),
    Read(Value),
}

pub type Outcome = Result<Value, Failure>;
pub type Seam<'a> = &'a mut dyn FnMut(Invocation) -> Outcome;
pub type Evaluator<'a> = &'a mut dyn FnMut(&str) -> Outcome;

// Green binds each case to its production entry point. Scripted seam replies
// are inputs to that implementation, and never serve as driver outputs.
pub fn run(case: HelperCase, input: Value, seam: Seam<'_>, _evaluate: Evaluator<'_>) -> Outcome {
    native::bound(case, &input, seam).unwrap_or(Err(Failure::Unavailable))
}
