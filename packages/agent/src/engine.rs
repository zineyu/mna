use std::sync::Arc;
use std::time::Instant;

use anyhow::{anyhow, Result};
use mna_core::{
    default_cost_rates, now_timestamp, CancellationToken, CostRates, EnvHealth, Message,
    RuntimeEvent, SessionMetrics, SessionRecord, SessionStatus, SessionStore, ToolCall, ToolResult,
};
use mna_env::Environment;
use mna_model::{Model, ModelDelta, ModelError, ModelRequest, ModelResponse};
use tokio::sync::mpsc::{self, UnboundedSender};

use crate::config::AgentConfig;
use crate::context::prepare_model_messages;
use crate::prompts;
use crate::tools::{ToolContext, ToolExecution, ToolRegistry};

#[derive(Debug, Clone)]
pub struct TurnOutcome {
    pub status: SessionStatus,
    pub summary: String,
}

#[derive(Clone)]
pub struct AgentEngine {
    model: Arc<dyn Model>,
    env: Arc<dyn Environment>,
    tools: ToolRegistry,
    config: AgentConfig,
}

impl AgentEngine {
    pub fn new(
        model: Arc<dyn Model>,
        env: Arc<dyn Environment>,
        tools: ToolRegistry,
        config: AgentConfig,
    ) -> Self {
        Self {
            model,
            env,
            tools,
            config,
        }
    }

    pub fn model(&self) -> &Arc<dyn Model> {
        &self.model
    }

    pub fn env(&self) -> &Arc<dyn Environment> {
        &self.env
    }

    pub fn tools(&self) -> &ToolRegistry {
        &self.tools
    }

    pub fn config(&self) -> &AgentConfig {
        &self.config
    }

    pub fn effective_cost_rates(&self) -> CostRates {
        self.config
            .cost_rates
            .or_else(|| default_cost_rates(&self.model.descriptor().model_name))
            .unwrap_or_default()
    }

    fn emit(events: Option<&UnboundedSender<RuntimeEvent>>, event: RuntimeEvent) {
        if let Some(tx) = events {
            let _ = tx.send(event);
        }
    }

    fn remaining_wall_time_secs(&self, start: Instant) -> Option<u64> {
        let limit = self.config.turn_budget.wall_time_limit_secs?;
        if limit == 0 {
            return None;
        }
        Some(limit.saturating_sub(start.elapsed().as_secs()))
    }

    fn check_budgets(
        &self,
        turn_steps: usize,
        metrics: &SessionMetrics,
        start: Instant,
    ) -> Option<TurnOutcome> {
        let max_steps = self.config.turn_budget.max_steps;
        if max_steps > 0 && turn_steps >= max_steps {
            return Some(TurnOutcome {
                status: SessionStatus::LimitsExceeded,
                summary: format!("Step limit reached ({max_steps})."),
            });
        }
        if let Some(max_cost) = self.config.session_budget.max_cost_usd {
            if max_cost > 0.0 && metrics.cost_usd >= max_cost {
                return Some(TurnOutcome {
                    status: SessionStatus::LimitsExceeded,
                    summary: format!(
                        "Cost limit reached (${:.4} >= ${:.4}).",
                        metrics.cost_usd, max_cost
                    ),
                });
            }
        }
        if let Some(limit) = self.config.turn_budget.wall_time_limit_secs {
            if limit > 0
                && start.elapsed().as_secs_f64()
                    >= f64::from(u32::try_from(limit).unwrap_or(u32::MAX))
            {
                return Some(TurnOutcome {
                    status: SessionStatus::LimitsExceeded,
                    summary: format!("Wall-time limit reached ({limit}s)."),
                });
            }
        }
        None
    }

    async fn commit_message(
        session: &mut SessionRecord,
        store: Option<&Arc<dyn SessionStore>>,
        message: Message,
        update_metrics: bool,
    ) -> Result<()> {
        let seq = session.messages.len();
        session.messages.push(message);
        session.updated_at = now_timestamp();
        if let Some(store) = store {
            let metrics = update_metrics.then_some(&session.metrics);
            store
                .append_message(&session.id, seq, &session.messages[seq], metrics)
                .await?;
        }
        Ok(())
    }

    async fn commit_tool_result(
        session: &mut SessionRecord,
        store: Option<&Arc<dyn SessionStore>>,
        events: Option<&UnboundedSender<RuntimeEvent>>,
        call_id: &str,
        tool_name: &str,
        result: ToolResult,
    ) -> Result<()> {
        let msg = Message::tool(call_id, tool_name, result.clone(), now_timestamp());
        Self::commit_message(session, store, msg, false).await?;
        Self::emit(
            events,
            RuntimeEvent::ToolCallFinished {
                call_id: call_id.to_string(),
                tool_name: tool_name.to_string(),
                result,
            },
        );
        Ok(())
    }

    async fn execute_tool_calls(
        &self,
        calls: &[ToolCall],
        session: &mut SessionRecord,
        store: Option<&Arc<dyn SessionStore>>,
        events: Option<&UnboundedSender<RuntimeEvent>>,
        start: Instant,
        cancel: &CancellationToken,
    ) -> Result<Option<TurnOutcome>> {
        let mut finished: Option<TurnOutcome> = None;

        for tc in calls {
            if finished.is_some() {
                let skipped =
                    ToolResult::error("Skipped: task was already submitted in this turn.");
                Self::commit_tool_result(session, store, events, &tc.id, &tc.name, skipped).await?;
                continue;
            }

            Self::emit(
                events,
                RuntimeEvent::ToolCallStarted {
                    call_id: tc.id.clone(),
                    tool_name: tc.name.clone(),
                    arguments: tc.arguments.clone(),
                },
            );

            let Some(tool) = self.tools.get(&tc.name) else {
                let available = self
                    .tools
                    .names()
                    .into_iter()
                    .map(|n| format!("`{n}`"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let err_res = ToolResult::error(format!(
                    "Unknown tool `{}`. Available tools: {available}.",
                    tc.name
                ));
                Self::commit_tool_result(session, store, events, &tc.id, &tc.name, err_res).await?;
                continue;
            };

            let ctx = ToolContext {
                call_id: tc.id.clone(),
                env: Arc::clone(&self.env),
                max_output_chars: self.config.context.max_output_chars,
                remaining_wall_time_secs: self.remaining_wall_time_secs(start),
                events: events.cloned(),
                cancel: cancel.clone(),
            };

            match tool.execute(&ctx, tc.arguments.clone()).await {
                ToolExecution::Output(result) => {
                    if let mna_core::ToolMetadata::Shell {
                        env_warning: None, ..
                    } = &result.metadata
                    {
                        Self::emit(events, RuntimeEvent::EnvHealthChanged(EnvHealth::Healthy));
                    }
                    Self::commit_tool_result(session, store, events, &tc.id, &tc.name, result)
                        .await?;
                }
                ToolExecution::Finish {
                    status,
                    summary,
                    result,
                } => {
                    if let mna_core::ToolMetadata::Shell {
                        env_warning: None, ..
                    } = &result.metadata
                    {
                        Self::emit(events, RuntimeEvent::EnvHealthChanged(EnvHealth::Healthy));
                    }
                    Self::commit_tool_result(session, store, events, &tc.id, &tc.name, result)
                        .await?;
                    finished = Some(TurnOutcome { status, summary });
                }
                ToolExecution::Cancelled => {
                    return Ok(Some(TurnOutcome {
                        status: SessionStatus::Cancelled,
                        summary: "Interrupted by signal.".to_string(),
                    }));
                }
                ToolExecution::Fatal(err) => return Err(err),
            }
        }

        Ok(finished)
    }

    async fn call_model_with_forwarding(
        &self,
        request: &ModelRequest<'_>,
        events: Option<&UnboundedSender<RuntimeEvent>>,
        cancel: CancellationToken,
    ) -> Result<ModelResponse, ModelError> {
        let (delta_tx, forward_handle) = if let Some(ev_tx) = events.cloned() {
            let (dtx, mut drx) = mpsc::unbounded_channel::<ModelDelta>();
            let handle = tokio::spawn(async move {
                while let Some(delta) = drx.recv().await {
                    let ev = match delta {
                        ModelDelta::RequestStarted { attempt } => {
                            RuntimeEvent::ModelRequestStarted { attempt }
                        }
                        ModelDelta::Retrying {
                            attempt,
                            delay_ms,
                            reason,
                        } => RuntimeEvent::ModelRetrying {
                            attempt,
                            delay_ms,
                            reason,
                        },
                        ModelDelta::Text(t) => RuntimeEvent::AssistantTextDelta(t),
                        ModelDelta::Reasoning(r) => RuntimeEvent::AssistantReasoningDelta(r),
                    };
                    if ev_tx.send(ev).is_err() {
                        break;
                    }
                }
            });
            (Some(dtx), Some(handle))
        } else {
            (None, None)
        };

        let model_res = self
            .model
            .generate(request, delta_tx.as_ref(), cancel)
            .await;
        // Ensure all streamed deltas reach consumers before AssistantMessage is emitted.
        drop(delta_tx);
        if let Some(handle) = forward_handle {
            let _ = handle.await;
        }
        model_res
    }

    pub async fn run_turn(
        &self,
        session: &mut SessionRecord,
        store: Option<&Arc<dyn SessionStore>>,
        events: Option<&UnboundedSender<RuntimeEvent>>,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome> {
        let start = Instant::now();
        let rates = self.effective_cost_rates();
        let tool_defs = self.tools.definitions();
        let mut turn_steps = 0usize;
        let mut last_prompt_tokens = session
            .messages
            .iter()
            .rev()
            .find_map(|m| match m {
                Message::Assistant { usage: Some(u), .. } => Some(u.prompt_tokens),
                _ => None,
            })
            .unwrap_or(0);

        let desc = self.model.descriptor();
        if session.metrics.provider.is_empty() {
            session.metrics.provider.clone_from(&desc.provider);
        }
        if session.metrics.model_name.is_empty() {
            session.metrics.model_name.clone_from(&desc.model_name);
        }

        loop {
            if cancel.is_cancelled() {
                return Ok(TurnOutcome {
                    status: SessionStatus::Cancelled,
                    summary: "Interrupted by signal.".to_string(),
                });
            }
            if let Some(outcome) = self.check_budgets(turn_steps, &session.metrics, start) {
                return Ok(outcome);
            }

            let prepared_messages =
                prepare_model_messages(&session.messages, &self.config.context, last_prompt_tokens);
            let request = ModelRequest {
                messages: &prepared_messages,
                tools: &tool_defs,
            };

            let resp = match self
                .call_model_with_forwarding(&request, events, cancel.clone())
                .await
            {
                Ok(resp) => resp,
                Err(ModelError::Cancelled) => {
                    return Ok(TurnOutcome {
                        status: SessionStatus::Cancelled,
                        summary: "Interrupted by signal.".to_string(),
                    });
                }
                Err(ModelError::Request(msg)) => {
                    return Err(anyhow!("model request failed: {msg}"))
                }
            };

            turn_steps += 1;
            last_prompt_tokens = resp.usage.prompt_tokens;
            session.metrics.record_call(resp.usage, &rates);

            let assistant_msg = Message::assistant(
                resp.content.clone(),
                resp.reasoning.clone(),
                resp.thought_signatures,
                resp.tool_calls.clone(),
                Some(resp.usage),
                now_timestamp(),
            );
            Self::commit_message(session, store, assistant_msg, true).await?;
            Self::emit(
                events,
                RuntimeEvent::MetricsUpdated(session.metrics.clone()),
            );
            Self::emit(
                events,
                RuntimeEvent::AssistantMessage {
                    content: resp.content,
                    reasoning: resp.reasoning,
                    tool_calls: resp.tool_calls.clone(),
                },
            );

            if resp.tool_calls.is_empty() {
                let err_msg = Message::user(prompts::render_format_error(), now_timestamp());
                Self::commit_message(session, store, err_msg, false).await?;
                Self::emit(
                    events,
                    RuntimeEvent::Warning(prompts::render_format_error()),
                );
                continue;
            }

            if let Some(outcome) = self
                .execute_tool_calls(&resp.tool_calls, session, store, events, start, &cancel)
                .await?
            {
                return Ok(outcome);
            }
        }
    }
}
