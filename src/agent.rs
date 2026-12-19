use serde::Deserialize;
use serde_json::{Value, json};

use crate::executor::{Executor, RollbackStatus};
use crate::llm::{AgentRequest, LlmProvider, LlmResponse, ToolCallRequest, stage_tool_spec};
use crate::memory::AgentMemory;
use crate::plan::{ExecutionPlan, PlannedAction, ValidatedPlan, validate_plan};
use crate::security::WorkspacePolicy;
use crate::tools::{ToolRegistry, ToolResult, ToolSpec};
use crate::ui::AgentUi;
use crate::{FagentError, Result};

const INSPECTION_TOOLS: &[&str] = &["list_directory", "read_file", "search_paths"];
const MAX_INSPECTIONS: usize = 8;

#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub max_turns: usize,
    pub max_tool_retries: usize,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            max_turns: 30,
            max_tool_retries: 1,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentOutcome {
    Done { summary: String },
    MaxTurns,
}

enum Step {
    AskModel,
    Inspect(Vec<ToolCallRequest>),
    Review(Stage),
    Execute(Stage),
    Done(String),
}

struct Stage {
    name: String,
    objective: String,
    completes_goal: bool,
    plan: ValidatedPlan,
}

#[derive(Deserialize)]
struct Proposal {
    name: String,
    objective: String,
    #[serde(default)]
    completes_goal: bool,
    actions: Vec<Value>,
}

impl Stage {
    fn parse(params: Value, policy: &WorkspacePolicy) -> Result<Self> {
        let proposal: Proposal = serde_json::from_value(params)?;
        let actions = proposal
            .actions
            .into_iter()
            .enumerate()
            .map(|(index, raw)| {
                let Value::Object(mut fields) = raw else {
                    return Err(FagentError::Validation(
                        "stage actions must be objects".into(),
                    ));
                };
                fields.insert("id".into(), json!(format!("stage-{}", index + 1)));
                Ok(serde_json::from_value::<PlannedAction>(Value::Object(
                    fields,
                ))?)
            })
            .collect::<Result<Vec<_>>>()?;
        let plan = validate_plan(
            ExecutionPlan {
                workspace_root: None,
                warnings: vec![],
                actions,
            },
            policy,
        )?;
        Ok(Self {
            name: proposal.name,
            objective: proposal.objective,
            completes_goal: proposal.completes_goal,
            plan,
        })
    }
}

pub struct Agent {
    pub provider: Box<dyn LlmProvider>,
    pub tools: ToolRegistry,
    pub memory: AgentMemory,
    pub policy: WorkspacePolicy,
    pub model: String,
    pub config: AgentConfig,
}

impl Agent {
    pub fn new(
        provider: Box<dyn LlmProvider>,
        goal: String,
        policy: WorkspacePolicy,
        model: String,
        config: AgentConfig,
    ) -> Self {
        Self {
            provider,
            tools: ToolRegistry::standard(),
            memory: AgentMemory::new(goal, 5_000),
            policy,
            model,
            config,
        }
    }

    pub fn inspect_workspace(&mut self, depth: usize) -> Result<()> {
        let snapshot =
            crate::context::scan_workspace(self.policy.root(), depth)?.into_prompt_json(8_000)?;
        self.memory.push_tool_result(
            "initial workspace snapshot".into(),
            ToolResult::ok(snapshot),
        );
        Ok(())
    }

    pub async fn run(&mut self, ui: &dyn AgentUi) -> Result<AgentOutcome> {
        let mut state = Step::AskModel;
        let mut turns = 0;
        let mut plain_responses = 0;
        let tools = self.agent_tools();
        loop {
            state = match state {
                Step::AskModel => {
                    if turns == self.config.max_turns {
                        return Err(FagentError::Execution(format!(
                            "agent stopped after {turns} turns"
                        )));
                    }
                    turns += 1;
                    ui.print_turn_header(turns);
                    let response = self
                        .provider
                        .call(&AgentRequest {
                            messages: self.memory.messages(),
                            tools: tools.clone(),
                            model: self.model.clone(),
                        })
                        .await?;
                    match response {
                        LlmResponse::TaskComplete { summary } => Step::Done(summary),
                        LlmResponse::ToolCalls(calls) => {
                            plain_responses = 0;
                            self.next_step(calls, ui)?
                        }
                        LlmResponse::Message(text) => {
                            if plain_responses >= self.config.max_tool_retries {
                                return Err(FagentError::Provider(
                                    "agent model did not return a tool call".into(),
                                ));
                            }
                            plain_responses += 1;
                            ui.print_message(&text);
                            self.memory.push_assistant_message(text);
                            self.memory.push_user_message("Continue using a tool. Use ask_user for clarification or task_complete for a completed result.".into());
                            Step::AskModel
                        }
                    }
                }
                Step::Inspect(calls) => {
                    self.inspect(calls, ui).await;
                    Step::AskModel
                }
                Step::Review(stage) => {
                    if ui.should_approve_stage(&stage.name, &stage.objective, &stage.plan)? {
                        Step::Execute(stage)
                    } else {
                        self.memory.push_user_message(format!("The user declined stage '{}'. Revise the proposal or ask for clarification.", stage.name));
                        Step::AskModel
                    }
                }
                Step::Execute(stage) => self.execute(stage, ui).await?,
                Step::Done(summary) => {
                    ui.print_summary(&summary);
                    return Ok(AgentOutcome::Done { summary });
                }
            };
        }
    }

    pub async fn rollback(&self) -> crate::executor::RollbackReport {
        self.memory
            .journal
            .rollback(&Executor::new(self.policy.clone()))
            .await
    }

    fn agent_tools(&self) -> Vec<ToolSpec> {
        let mut names = INSPECTION_TOOLS.to_vec();
        names.push("task_complete");
        let mut tools = self.tools.specs_named(&names);
        tools.push(stage_tool_spec());
        tools.push(ToolSpec {
            name: "inspect_paths".into(),
            description: "Batch up to eight read-only operations: list_directory, read_file, or search_paths.".into(),
            parameters: json!({"type":"object","required":["operations"],"properties":{
                "operations":{"type":"array","minItems":1,"maxItems":8,"items":{
                    "type":"object","required":["tool"],"properties":{
                        "tool":{"type":"string","enum":INSPECTION_TOOLS},"path":{"type":"string"},
                        "depth":{"type":"integer"},"max_bytes":{"type":"integer"},
                        "pattern":{"type":"string"},"max_results":{"type":"integer"}
                    }
                }}
            }}),
        });
        tools.push(ToolSpec {
            name: "ask_user".into(),
            description: "Ask the user for missing information that workspace inspection cannot answer.".into(),
            parameters: json!({"type":"object","required":["question"],"properties":{"question":{"type":"string"}}}),
        });
        tools
    }

    fn next_step(&mut self, calls: Vec<ToolCallRequest>, ui: &dyn AgentUi) -> Result<Step> {
        if calls.is_empty() || calls.len() > MAX_INSPECTIONS {
            return Ok(self.reject("tool calls", "Send between one and eight tool calls.", ui));
        }
        if calls
            .iter()
            .all(|call| INSPECTION_TOOLS.contains(&call.name.as_str()))
        {
            return Ok(Step::Inspect(calls));
        }
        let [call] = calls.as_slice() else {
            return Ok(self.reject(
                "tool calls",
                "Send read-only tools together. Send a stage, a question, or task_complete alone.",
                ui,
            ));
        };
        Ok(match call.name.as_str() {
            "inspect_paths" => match inspection_batch(&call.params) {
                Some(batch) => Step::Inspect(batch),
                None => self.reject(
                    &call.name,
                    "Supply one to eight supported read-only operations.",
                    ui,
                ),
            },
            "execute_stage" => match Stage::parse(call.params.clone(), &self.policy) {
                Ok(stage) => Step::Review(stage),
                Err(error) => self.reject(&call.name, &error.to_string(), ui),
            },
            "ask_user" => match call.params.get("question").and_then(Value::as_str) {
                Some(question) if !question.trim().is_empty() => {
                    ui.print_message(question);
                    self.memory.push_assistant_message(question.into());
                    self.memory.push_user_message(ui.prompt_user()?);
                    Step::AskModel
                }
                _ => self.reject(&call.name, "A question is required.", ui),
            },
            "task_complete" => match call.params.get("summary").and_then(Value::as_str) {
                Some(summary) if !summary.trim().is_empty() => Step::Done(summary.into()),
                _ => self.reject(&call.name, "A completion summary is required.", ui),
            },
            _ => self.reject(
                &call.name,
                "This tool is unavailable. Submit changes via execute_stage.",
                ui,
            ),
        })
    }

    fn reject(&mut self, tool: &str, message: &str, ui: &dyn AgentUi) -> Step {
        let result = ToolResult::error(message);
        ui.print_tool_result(tool, &result);
        self.memory.push_tool_result(tool.into(), result);
        Step::AskModel
    }

    async fn inspect(&mut self, calls: Vec<ToolCallRequest>, ui: &dyn AgentUi) {
        let per_call_budget = 12_000 / calls.len();
        for mut call in calls {
            if call.name == "read_file" {
                if let Value::Object(params) = &mut call.params {
                    let max = params
                        .get("max_bytes")
                        .and_then(Value::as_u64)
                        .unwrap_or(per_call_budget as u64);
                    params.insert("max_bytes".into(), json!(max.min(per_call_budget as u64)));
                }
            }
            // Only Step::Inspect can reach the registry, and it accepts read tools only.
            let mut result = self
                .tools
                .call(&call.name, call.params.clone(), &self.policy)
                .await;
            if result.output.len() > per_call_budget {
                result
                    .output
                    .truncate(result.output.floor_char_boundary(per_call_budget));
                result.output.push_str("\n[output truncated]");
            }
            ui.print_tool_result(&call.name, &result);
            self.memory.push_tool_call(call.name.clone(), call.params);
            self.memory.push_tool_result(call.name, result);
        }
    }

    async fn execute(&mut self, stage: Stage, ui: &dyn AgentUi) -> Result<Step> {
        let executor = Executor::new(self.policy.clone());
        let report = executor
            .run_with_recovery(&stage.plan, ui.recovery_handler())
            .await;
        ui.print_stage_report(&report);
        let restored = |id: &str| {
            report.rollback.as_ref().is_some_and(|rollback| {
                rollback.rolled_back.iter().any(|action| {
                    action.action_id == id && matches!(action.status, RollbackStatus::Success(_))
                })
            })
        };
        self.memory.journal.push(
            report
                .records
                .iter()
                .filter(|record| !restored(&record.action_id))
                .cloned()
                .collect(),
        );

        if let Some(failure) = &report.failed {
            let message = format!(
                "Stage '{}' failed on {}: {}",
                stage.name, failure.action_id, failure.message
            );
            if report.rollback.is_some()
                && report
                    .records
                    .iter()
                    .all(|record| restored(&record.action_id))
            {
                return Ok(self.reject(
                    "execute_stage",
                    &format!("{message}. Completed actions in this stage were rolled back."),
                    ui,
                ));
            }
            return Err(FagentError::Execution(message));
        }

        let summary = format!(
            "Completed stage '{}' ({} actions).",
            stage.name,
            report.completed.len()
        );
        if stage.completes_goal {
            return Ok(Step::Done(summary));
        }
        let changes = stage
            .plan
            .actions
            .iter()
            .map(|action| {
                format!(
                    "{:?} {} {}",
                    action.kind,
                    action.display_source.as_deref().unwrap_or(""),
                    action.display_destination.as_deref().unwrap_or("")
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let result = ToolResult::ok(format!("{summary}\n{changes}"));
        ui.print_stage_result(&stage.name, &result);
        self.memory.push_tool_result("execute_stage".into(), result);
        Ok(Step::AskModel)
    }
}

fn inspection_batch(params: &Value) -> Option<Vec<ToolCallRequest>> {
    let operations = params.get("operations")?.as_array()?;
    if !(1..=MAX_INSPECTIONS).contains(&operations.len()) {
        return None;
    }
    operations
        .iter()
        .enumerate()
        .map(|(index, operation)| {
            let mut params = operation.as_object()?.clone();
            let tool = params.remove("tool")?;
            let name = tool.as_str()?;
            INSPECTION_TOOLS.contains(&name).then(|| ToolCallRequest {
                id: format!("inspect-{index}"),
                name: name.to_owned(),
                params: Value::Object(params),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;

    use super::*;
    use crate::llm::PlanRequest;

    struct Model(Mutex<VecDeque<LlmResponse>>);

    #[async_trait]
    impl LlmProvider for Model {
        async fn plan(&self, _: &PlanRequest) -> Result<ExecutionPlan> {
            unreachable!()
        }

        async fn call(&self, request: &AgentRequest) -> Result<LlmResponse> {
            assert!(
                request
                    .messages
                    .iter()
                    .any(|m| m.tool_name.as_deref() == Some("initial workspace snapshot"))
            );
            Ok(self
                .0
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected model request"))
        }
    }

    #[derive(Default)]
    struct Ui {
        approvals: AtomicUsize,
        blocker: Option<std::path::PathBuf>,
    }

    impl crate::executor::ExecutionRecoveryHandler for Ui {
        fn on_action_failure(
            &self,
            _: &crate::executor::ExecutionFailureContext,
        ) -> Result<crate::executor::RecoveryDecision> {
            Ok(crate::executor::RecoveryDecision::Rollback)
        }
        fn on_rollback_step(&self, _: &crate::executor::RollbackActionReport) {}
    }

    impl AgentUi for Ui {
        fn should_approve_stage(&self, _: &str, _: &str, _: &ValidatedPlan) -> Result<bool> {
            self.approvals.fetch_add(1, Ordering::SeqCst);
            if let Some(path) = &self.blocker {
                std::fs::write(path, "existing data")?;
            }
            Ok(true)
        }
        fn print_tool_result(&self, _: &str, _: &ToolResult) {}
        fn print_stage_result(&self, _: &str, _: &ToolResult) {}
        fn print_summary(&self, _: &str) {}
        fn prompt_user(&self) -> Result<String> {
            unreachable!()
        }
        fn print_turn_header(&self, _: usize) {}
        fn print_message(&self, _: &str) {}
        fn recovery_handler(&self) -> &dyn crate::executor::ExecutionRecoveryHandler {
            self
        }
    }

    fn call(name: &str, params: Value) -> LlmResponse {
        LlmResponse::ToolCalls(vec![ToolCallRequest {
            id: "test".into(),
            name: name.into(),
            params,
        }])
    }

    fn agent(root: &std::path::Path, responses: Vec<LlmResponse>) -> Agent {
        let mut agent = Agent::new(
            Box::new(Model(Mutex::new(responses.into()))),
            "write a note".into(),
            WorkspacePolicy::new(root.into(), false, false).unwrap(),
            "test-model".into(),
            AgentConfig::default(),
        );
        agent.inspect_workspace(1).unwrap();
        agent
    }

    #[tokio::test]
    async fn final_stage_finishes_with_one_model_response() {
        let dir = tempfile::tempdir().unwrap();
        let ui = Ui::default();
        let mut agent = agent(
            dir.path(),
            vec![call(
                "execute_stage",
                json!({
                    "name":"write note", "objective":"create the requested note", "completes_goal":true,
                    "actions":[{"kind":"create_file","destination":"note.txt","content":"hello"}]
                }),
            )],
        );
        assert!(matches!(
            agent.run(&ui).await.unwrap(),
            AgentOutcome::Done { .. }
        ));
        assert_eq!(ui.approvals.load(Ordering::SeqCst), 1);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("note.txt")).unwrap(),
            "hello"
        );
        assert_eq!(agent.memory.journal.completed.len(), 1);
    }

    #[tokio::test]
    async fn direct_mutation_and_mutations_inside_inspection_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let ui = Ui::default();
        let mut agent = agent(
            dir.path(),
            vec![
                call(
                    "create_file",
                    json!({"destination":"note.txt","content":"hello"}),
                ),
                call(
                    "inspect_paths",
                    json!({"operations":[{"tool":"create_file","path":"note.txt"}]}),
                ),
                call("task_complete", json!({"summary":"No changes made"})),
            ],
        );
        agent.run(&ui).await.unwrap();
        assert!(!dir.path().join("note.txt").exists());
        assert_eq!(ui.approvals.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn failed_final_stage_uses_rollback_before_requesting_another_model_turn() {
        let dir = tempfile::tempdir().unwrap();
        let ui = Ui {
            blocker: Some(dir.path().join("blocked")),
            ..Ui::default()
        };
        let mut agent = agent(
            dir.path(),
            vec![
                call(
                    "execute_stage",
                    json!({
                        "name":"write notes", "objective":"create two notes", "completes_goal":true,
                        "actions":[
                            {"kind":"create_file","destination":"note.txt","content":"first"},
                            {"kind":"create_file","destination":"blocked/note.txt","content":"second"}
                        ]
                    }),
                ),
                call("task_complete", json!({"summary":"Stage rolled back"})),
            ],
        );
        let outcome = agent.run(&ui).await.unwrap();
        assert_eq!(
            outcome,
            AgentOutcome::Done {
                summary: "Stage rolled back".into()
            }
        );
        assert_eq!(ui.approvals.load(Ordering::SeqCst), 1);
        assert!(!dir.path().join("note.txt").exists());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("blocked")).unwrap(),
            "existing data"
        );
        assert!(agent.memory.journal.is_empty());
    }
}
