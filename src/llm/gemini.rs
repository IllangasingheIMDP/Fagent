use async_trait::async_trait;
use reqwest::Client;
use serde_json::json;
use tracing::info;

use crate::llm::{
    LlmProvider, PlanRequest, compose_user_prompt, map_http_error, parse_plan_response,
    system_prompt,
};
use crate::plan::ExecutionPlan;
use crate::{FagentError, Result};

#[derive(Debug, Clone)]
pub struct GeminiProvider {
    client: Client,
    api_key: String,
}

impl GeminiProvider {
    pub fn new(api_key: String) -> Self {
        Self {
            client: crate::llm::http_client(),
            api_key,
        }
    }
}

#[async_trait]
impl LlmProvider for GeminiProvider {
    async fn plan(&self, request: &PlanRequest) -> Result<ExecutionPlan> {
        let endpoint = format!(
            "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent",
            request.model
        );
        let payload = json!({
            "systemInstruction": {
                "parts": [{ "text": system_prompt() }]
            },
            "contents": [{
                "role": "user",
                "parts": [{ "text": compose_user_prompt(request) }]
            }],
            "generationConfig": {
                "temperature": 0,
                "responseMimeType": "application/json"
            }
        });

        info!(model = %request.model, endpoint = %endpoint, "sending Gemini request");

        let response = self
            .client
            .post(&endpoint)
            .header("x-goog-api-key", &self.api_key)
            .json(&payload)
            .send()
            .await
            .map_err(|error| map_http_error("Gemini request", error))?;
        let value: serde_json::Value = crate::llm::check_status("Gemini", response)
            .await?
            .json()
            .await
            .map_err(|error| map_http_error("Gemini response decode", error))?;

        let content = value
            .get("candidates")
            .and_then(|candidates| candidates.get(0))
            .and_then(|candidate| candidate.get("content"))
            .and_then(|content| content.get("parts"))
            .and_then(|parts| parts.get(0))
            .and_then(|part| part.get("text"))
            .and_then(|text| text.as_str())
            .ok_or_else(|| {
                FagentError::Provider("Gemini response did not include text content".into())
            })?;

        parse_plan_response(content)
    }
    async fn call(&self, request: &crate::llm::AgentRequest) -> Result<crate::llm::LlmResponse> {
        let endpoint = format!(
            "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent",
            request.model
        );
        let contents=request.messages.iter().filter(|m|m.role!="system").map(|m|json!({"role":if m.role=="assistant"{"model"}else{"user"},"parts":[{"text":if m.role == "tool" { crate::llm::observation_text(m) } else { m.content.clone() }}]})).collect::<Vec<_>>();
        let system = request
            .messages
            .iter()
            .find(|m| m.role == "system")
            .map(|m| m.content.clone())
            .unwrap_or_default();
        let payload = json!({"systemInstruction":{"parts":[{"text":system}]},"contents":contents,"tools":[{"functionDeclarations":request.tools.iter().map(|t|json!({"name":t.name,"description":t.description,"parameters":t.parameters})).collect::<Vec<_>>()}]});
        let response = self
            .client
            .post(endpoint)
            .header("x-goog-api-key", &self.api_key)
            .json(&payload)
            .send()
            .await
            .map_err(|e| map_http_error("Gemini request", e))?;
        let value: serde_json::Value = crate::llm::check_status("Gemini", response)
            .await?
            .json()
            .await
            .map_err(|e| map_http_error("Gemini response decode", e))?;
        let parts = value
            .pointer("/candidates/0/content/parts")
            .and_then(|v| v.as_array())
            .ok_or_else(|| {
                FagentError::Provider("Gemini response did not include content".into())
            })?;
        let calls = parts
            .iter()
            .filter_map(|part| part.get("functionCall"))
            .enumerate()
            .map(|(index, call)| crate::llm::ToolCallRequest {
                id: format!("gemini-{index}"),
                name: call
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .into(),
                params: call.get("args").cloned().unwrap_or_else(|| json!({})),
            })
            .collect::<Vec<_>>();
        if !calls.is_empty() {
            return Ok(crate::llm::LlmResponse::ToolCalls(calls));
        }
        Ok(crate::llm::LlmResponse::Message(
            parts
                .iter()
                .filter_map(|p| p.get("text").and_then(|v| v.as_str()))
                .collect(),
        ))
    }
}
