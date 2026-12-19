mod anthropic;
mod gemini;
mod ollama;
mod openai;
mod router;

use async_trait::async_trait;

use crate::config::{ProviderKind, ResolvedConfig};
use crate::plan::ExecutionPlan;
use crate::tools::ToolSpec;
use crate::{FagentError, Result};

pub use anthropic::AnthropicProvider;
pub use gemini::GeminiProvider;
pub use ollama::OllamaProvider;
pub use openai::OpenAiProvider;
pub use router::build_routed_provider;

#[derive(Debug, Clone)]
pub struct PlanRequest {
    pub instruction: String,
    pub model: String,
    pub workspace_root: String,
    pub scan_depth: usize,
    pub workspace_context_json: String,
    pub allow_global: bool,
    pub permanent_delete: bool,
}

impl PlanRequest {
    pub fn new(
        instruction: String,
        model: String,
        workspace_root: String,
        scan_depth: usize,
        workspace_context_json: String,
        allow_global: bool,
        permanent_delete: bool,
    ) -> Self {
        Self {
            instruction,
            model,
            workspace_root,
            scan_depth,
            workspace_context_json,
            allow_global,
            permanent_delete,
        }
    }
}

#[async_trait]
pub trait LlmProvider: Send + Sync {
    async fn plan(&self, request: &PlanRequest) -> Result<ExecutionPlan>;
    async fn call(&self, request: &AgentRequest) -> Result<LlmResponse>;
}

#[derive(Debug, Clone)]
pub struct Message {
    pub role: String,
    pub content: String,
    pub tool_name: Option<String>,
    pub is_error: bool,
}
impl Message {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: "system".into(),
            content: content.into(),
            tool_name: None,
            is_error: false,
        }
    }
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".into(),
            content: content.into(),
            tool_name: None,
            is_error: false,
        }
    }
    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: "assistant".into(),
            content: content.into(),
            tool_name: None,
            is_error: false,
        }
    }
    pub fn tool(name: impl Into<String>, content: impl Into<String>, is_error: bool) -> Self {
        Self {
            role: "tool".into(),
            content: content.into(),
            tool_name: Some(name.into()),
            is_error,
        }
    }
}
#[derive(Debug, Clone)]
pub struct AgentRequest {
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
    pub model: String,
}
#[derive(Debug, Clone)]
pub struct ToolCallRequest {
    pub id: String,
    pub name: String,
    pub params: serde_json::Value,
}
#[derive(Debug, Clone)]
pub enum LlmResponse {
    ToolCalls(Vec<ToolCallRequest>),
    TaskComplete { summary: String },
    Message(String),
}

pub fn stage_tool_spec() -> ToolSpec {
    ToolSpec {
        name: "execute_stage".into(),
        description: "Submit one ordered filesystem stage for approval. Use the supplied workspace snapshot and inspect further only when needed. Set completes_goal when successful execution would finish the entire task.".into(),
        parameters: serde_json::json!({
            "type":"object", "required":["name", "objective", "actions"],
            "properties": {
                "name":{"type":"string"}, "objective":{"type":"string"},
                "completes_goal":{"type":"boolean"},
                "actions":{"type":"array", "minItems":1, "items":{"type":"object", "required":["kind"], "properties":{
                    "kind":{"type":"string","enum":["create_dir","create_file","move_file","rename_path","zip_path","unzip_archive","delete_path"]},
                    "source":{"type":"string"}, "destination":{"type":"string"}, "content":{"type":"string"}, "rationale":{"type":"string"}
                }}}
            }
        }),
    }
}
pub(crate) fn openai_messages(messages: &[Message]) -> Vec<serde_json::Value> {
    messages
        .iter()
        .map(|m| {
            if m.role == "tool" {
                serde_json::json!({"role":"user","content":observation_text(m)})
            } else {
                serde_json::json!({"role":m.role,"content":m.content})
            }
        })
        .collect()
}

pub(crate) fn observation_text(message: &Message) -> String {
    format!(
        "Tool result for {} (is_error={}):\n{}",
        message.tool_name.as_deref().unwrap_or("tool"),
        message.is_error,
        message.content
    )
}
pub(crate) fn parse_openai_response(value: &serde_json::Value) -> Result<LlmResponse> {
    let m = value
        .get("choices")
        .and_then(|v| v.get(0))
        .and_then(|v| v.get("message"))
        .ok_or_else(|| {
            FagentError::Provider("provider response did not include a message".into())
        })?;
    if let Some(calls) = m.get("tool_calls").and_then(|v| v.as_array()) {
        let calls = calls
            .iter()
            .map(|c| {
                let f = c.get("function").unwrap_or(c);
                Ok(ToolCallRequest {
                    id: c
                        .get("id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("tool-call")
                        .into(),
                    name: f
                        .get("name")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| FagentError::Provider("tool call is missing name".into()))?
                        .into(),
                    params: match f.get("arguments") {
                        Some(serde_json::Value::String(arguments)) => {
                            serde_json::from_str(arguments)?
                        }
                        Some(value) => value.clone(),
                        None => serde_json::json!({}),
                    },
                })
            })
            .collect::<Result<Vec<_>>>()?;
        return Ok(LlmResponse::ToolCalls(calls));
    }
    Ok(LlmResponse::Message(
        m.get("content")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .into(),
    ))
}

pub fn build_provider(config: &ResolvedConfig) -> Result<Box<dyn LlmProvider>> {
    provider_client(
        &config.provider,
        config.api_key.clone(),
        &config.ollama_base_url,
    )
}

fn provider_client(
    provider: &ProviderKind,
    api_key: Option<String>,
    ollama_base_url: &str,
) -> Result<Box<dyn LlmProvider>> {
    match provider {
        ProviderKind::OpenAi => {
            Ok(Box::new(OpenAiProvider::new(api_key.ok_or_else(|| {
                FagentError::Config("missing OpenAI API key".into())
            })?)))
        }
        ProviderKind::Groq => Ok(Box::new(OpenAiProvider::new_groq(
            api_key.ok_or_else(|| FagentError::Config("missing Groq API key".into()))?,
        ))),
        ProviderKind::Anthropic => Ok(Box::new(AnthropicProvider::new(
            api_key.ok_or_else(|| FagentError::Config("missing Anthropic API key".into()))?,
        ))),
        ProviderKind::Gemini => {
            Ok(Box::new(GeminiProvider::new(api_key.ok_or_else(|| {
                FagentError::Config("missing Gemini API key".into())
            })?)))
        }
        ProviderKind::Ollama => Ok(Box::new(OllamaProvider::new(ollama_base_url.to_owned()))),
    }
}

pub fn system_prompt() -> String {
    r#"You are Fagent, a filesystem planning model.

Return only valid JSON matching this schema:
{
  "workspace_root": "string or null",
  "warnings": ["string", "..."],
  "actions": [
    {
      "id": "string",
            "kind": "create_dir | create_file | move_file | rename_path | zip_path | unzip_archive | delete_path",
      "source": "string or null",
      "destination": "string or null",
            "content": "string or null",
      "rationale": "string or null"
    }
  ]
}

Rules:
- Prefer relative paths within the provided workspace.
- Do not invent files that are not present in the workspace context.
- Use delete_path only when the instruction clearly asks for deletion.
- Never delete the workspace root.
- Never delete repository metadata directories such as .git, .hg, .svn, or .jj.
- Avoid deleting hidden or security-sensitive paths unless the instruction explicitly names them.
- For delete_path, always set source to the file or directory path to delete, and set destination to null.
- For rename_path, always set both source and destination (source is old path, destination is new path).
- For move_file, always set both source and destination, and source must refer to a file path.
- For zip_path, always set source (file or directory to archive) and destination (zip file path).
- For unzip_archive, always set source (zip file path) and destination (directory where files should be extracted).
- Use create_file to create text files (for example .txt, .bat, .md, .json, .rs) and always include a content string (empty string is allowed).
- Include create_dir before writing into a new directory when that makes the plan clearer.
- Keep the action list minimal and sequential.
- Never include explanations outside the JSON payload."#
        .into()
}

pub fn compose_user_prompt(request: &PlanRequest) -> String {
    format!(
        "Instruction:\n{}\n\nWorkspace root:\n{}\n\nScan depth:\n{}\n\nPolicy:\n- allow_global: {}\n- permanent_delete: {}\n\nWorkspace context JSON:\n{}",
        request.instruction,
        request.workspace_root,
        request.scan_depth,
        request.allow_global,
        request.permanent_delete,
        request.workspace_context_json
    )
}

pub fn parse_plan_response(response: &str) -> Result<ExecutionPlan> {
    let trimmed = response.trim();
    let candidates = [
        trimmed.to_string(),
        trimmed
            .strip_prefix("```json")
            .and_then(|value| value.strip_suffix("```"))
            .map(str::trim)
            .unwrap_or(trimmed)
            .to_string(),
        trimmed
            .strip_prefix("```")
            .and_then(|value| value.strip_suffix("```"))
            .map(str::trim)
            .unwrap_or(trimmed)
            .to_string(),
    ];

    for candidate in candidates {
        if let Ok(plan) = serde_json::from_str::<ExecutionPlan>(&candidate) {
            return Ok(plan);
        }
    }

    Err(FagentError::Provider(
        "model response did not contain a valid execution plan JSON object".into(),
    ))
}

pub fn extract_text_from_content_array(value: &serde_json::Value) -> Option<String> {
    value.as_array().and_then(|parts| {
        let mut text = String::new();
        for part in parts {
            if let Some(chunk) = part.get("text").and_then(|item| item.as_str()) {
                text.push_str(chunk);
            }
        }
        (!text.is_empty()).then_some(text)
    })
}

pub(crate) fn map_http_error(stage: &str, error: reqwest::Error) -> FagentError {
    if error.is_timeout() || error.is_connect() {
        return FagentError::ProviderTransport(stage.into());
    }
    let category = if error.is_request() {
        "request"
    } else if error.is_status() {
        "status"
    } else if error.is_body() {
        "body"
    } else if error.is_decode() {
        "decode"
    } else {
        "http"
    };

    let status = error
        .status()
        .map(|code| code.as_u16().to_string())
        .unwrap_or_else(|| "n/a".to_string());

    FagentError::Provider(format!(
        "{stage} failed (category={category}, status={status})"
    ))
}

pub(crate) async fn check_status(
    stage: &str,
    mut response: reqwest::Response,
) -> Result<reqwest::Response> {
    if response.status().is_success() {
        return Ok(response);
    }
    let status = response.status().as_u16();
    let mut retry_after = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok())
        .map(std::time::Duration::from_secs);
    if stage == "Gemini" && matches!(status, 400 | 403 | 429 | 503) {
        let mut body = Vec::new();
        while let Ok(Some(chunk)) = response.chunk().await {
            if body.len() + chunk.len() > 16_384 {
                break;
            }
            body.extend_from_slice(&chunk);
        }
        if let Ok(body) = serde_json::from_slice::<serde_json::Value>(&body) {
            if matches!(status, 400 | 403)
                && body
                    .pointer("/error/details")
                    .and_then(|details| details.as_array())
                    .is_some_and(|details| {
                        details.iter().any(|detail| {
                            matches!(
                                detail.get("reason").and_then(|v| v.as_str()),
                                Some("API_KEY_INVALID" | "API_KEY_EXPIRED")
                            )
                        })
                    })
            {
                return Err(FagentError::ProviderCredentials(stage.into()));
            }
            retry_after = retry_after.max(gemini_retry_delay(&body));
        }
    }
    Err(FagentError::ProviderStatus {
        stage: stage.into(),
        status,
        retry_after,
    })
}

fn gemini_retry_delay(body: &serde_json::Value) -> Option<std::time::Duration> {
    let details = body.pointer("/error/details")?.as_array()?;
    let retry = details.iter().find_map(|detail| {
        let seconds = detail
            .get("retryDelay")?
            .as_str()?
            .strip_suffix('s')?
            .parse()
            .ok()?;
        std::time::Duration::try_from_secs_f64(seconds).ok()
    });
    let daily_quota = details
        .iter()
        .filter_map(|detail| detail.get("violations")?.as_array())
        .flatten()
        .filter_map(|violation| violation.get("quotaId")?.as_str())
        .any(|id| id.to_ascii_lowercase().contains("perday"));
    if daily_quota {
        return retry.max(Some(std::time::Duration::from_secs(86_400)));
    }
    retry
}

pub(crate) fn http_client() -> reqwest::Client {
    use std::time::Duration;
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(45))
        .build()
        .expect("default HTTP client")
}

#[cfg(test)]
mod tests {
    use crate::plan::ActionKind;

    use super::parse_plan_response;

    #[test]
    fn gemini_uses_retry_info_and_cools_down_longer_on_daily_limits() {
        use std::time::Duration;

        let retry = serde_json::json!({"error":{"details":[{"retryDelay":"8.5s"}]}});
        assert_eq!(
            super::gemini_retry_delay(&retry),
            Some(Duration::from_millis(8500))
        );

        let daily = serde_json::json!({"error":{"details":[
            {"retryDelay":"8.5s"},
            {"violations":[{"quotaId":"GenerateRequestsPerDayPerProjectPerModel-FreeTier"}]}
        ]}});
        assert_eq!(
            super::gemini_retry_delay(&daily),
            Some(Duration::from_secs(86_400))
        );
    }

    #[test]
    fn parses_json_code_fence() {
        let response = r#"```json
{"workspace_root":null,"warnings":[],"actions":[{"id":"1","kind":"create_dir","source":null,"destination":"docs","rationale":"prepare folder"}]}
```"#;

        let plan = parse_plan_response(response).unwrap();
        assert_eq!(plan.actions.len(), 1);
        assert_eq!(plan.actions[0].kind, ActionKind::CreateDir);
    }
}
