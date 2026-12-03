//! Shared OpenAI identity and resource-selection header names.

pub const CHATGPT_ACCOUNT_ID_HEADER: &str = "chatgpt-account-id";
pub const OPENAI_AGENT_ASSERTION_HEADER: &str = "x-openai-agent-assertion";
pub const OPENAI_FEDRAMP_HEADER: &str = "x-openai-fedramp";
/// Runtime auth owns these names even when it omits a header on a request.
pub const RUNTIME_AUTH_HEADERS: &[&str] = &[
    "authorization",
    OPENAI_AGENT_ASSERTION_HEADER,
    CHATGPT_ACCOUNT_ID_HEADER,
    OPENAI_FEDRAMP_HEADER,
];
pub const OPENAI_ORGANIZATION_HEADER: &str = "openai-organization";
pub const OPENAI_PROJECT_HEADER: &str = "openai-project";
