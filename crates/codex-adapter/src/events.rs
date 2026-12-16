//! Native notification parsing is confined to the versioned adapter.
use remote_codex_core::session::{
    ApprovalDecision, ApprovalsReviewer, PermissionPreset, SessionEvent, SessionSettings,
    TurnOutcome,
};
use remote_codex_protocol::Fault;
use serde_json::{Value, json};

pub struct Approval {
    pub request_id: String,
    pub thread: String,
    pub environment: String,
    pub turn: String,
    pub item: String,
    pub argv: Vec<String>,
    pub cwd: String,
}

pub enum Notice {
    Approval(Approval),
    Completed {
        item: Option<String>,
        turn: Option<String>,
    },
    Permissions {
        thread: String,
        full_access: bool,
    },
    Closed(Option<Fault>),
    Other,
}

pub fn notice(event: &mut Value, restrict_commands: bool) -> Result<Notice, Fault> {
    let text = |pointer: &str| {
        event
            .pointer(pointer)
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    match event["method"].as_str() {
        Some("item/completed" | "turn/completed") => Ok(Notice::Completed {
            item: text("/params/item/id"),
            turn: text("/params/turn/id"),
        }),
        Some("thread/settings/updated") => Ok(Notice::Permissions {
            thread: text("/params/threadId").ok_or_else(invalid)?,
            full_access: event
                .pointer("/params/threadSettings/sandboxPolicy/type")
                .and_then(Value::as_str)
                == Some("dangerFullAccess"),
        }),
        Some("remoteCodex/engineClosed") => Ok(Notice::Closed(
            event
                .pointer("/params/fault")
                .filter(|v| !v.is_null())
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .map_err(|_| invalid())?,
        )),
        Some("item/commandExecution/requestApproval") if restrict_commands => {
            if event
                .pointer("/params/kind")
                .and_then(Value::as_str)
                .is_some_and(|kind| kind != "command")
            {
                return Ok(Notice::Other);
            }
            let approval = Approval {
                request_id: event.get("id").ok_or_else(invalid)?.to_string(),
                thread: text("/params/threadId").ok_or_else(invalid)?,
                environment: text("/params/environmentId").ok_or_else(invalid)?,
                turn: text("/params/turnId").ok_or_else(invalid)?,
                item: text("/params/itemId").ok_or_else(invalid)?,
                argv: shlex::split(&text("/params/command").ok_or_else(invalid)?)
                    .filter(|v| !v.is_empty())
                    .ok_or_else(invalid)?,
                cwd: remote_codex_core::path::file_url(&text("/params/cwd").ok_or_else(invalid)?)
                    .map_err(|_| invalid())?
                    .to_string(),
            };
            event["params"]["availableDecisions"] = json!(["accept", "cancel"]);
            event["params"]["proposedExecpolicyAmendment"] = Value::Null;
            Ok(Notice::Approval(approval))
        }
        _ => Ok(Notice::Other),
    }
}

pub fn thread_id(event: &Value) -> Option<&str> {
    event
        .pointer("/params/threadId")
        .or_else(|| event.pointer("/params/thread/id"))
        .and_then(Value::as_str)
}

/// Child requests are shared with the frontend; child lifecycle and settings are not.
pub fn session_event(event: &Value, thread: &str) -> Option<SessionEvent> {
    if thread_id(event).is_some_and(|id| id != thread)
        && event.get("id").is_none()
        && event["method"] != "serverRequest/resolved"
    {
        return None;
    }
    public_event(event)
}

pub fn public_event(event: &Value) -> Option<SessionEvent> {
    let text = |pointer| {
        event
            .pointer(pointer)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    if let (Some(id), Some(method)) = (event.get("id"), event["method"].as_str()) {
        return Some(
            if matches!(
                method,
                "item/commandExecution/requestApproval" | "item/fileChange/requestApproval"
            ) {
                SessionEvent::ApprovalRequested {
                    request_id: id.to_string(),
                    description: event
                        .pointer("/params/command")
                        .or_else(|| event.pointer("/params/reason"))
                        .and_then(Value::as_str)
                        .unwrap_or("Codex requests approval")
                        .into(),
                }
            } else {
                SessionEvent::InteractionRequested {
                    request_id: id.to_string(),
                    interaction: crate::interactions::project(event),
                }
            },
        );
    }
    if let Some(event) = crate::status::event(event).or_else(|| crate::goals::event(event)) {
        return Some(event);
    }
    if let Some(method @ ("item/started" | "item/completed")) = event["method"].as_str()
        && let Some(mut item) = crate::desktop::tool(&event["params"]["item"])
    {
        if item.status.is_empty() {
            item.status = if method == "item/started" {
                "inProgress"
            } else {
                "completed"
            }
            .into();
        }
        return Some(SessionEvent::ToolChanged {
            item,
            turn_id: text("/params/turnId"),
        });
    }
    match event["method"].as_str()? {
        "warning" | "error" => Some(SessionEvent::Warning {
            message: event["params"]["message"]
                .as_str()
                .or_else(|| event["params"]["error"]["message"].as_str())
                .unwrap_or("Codex reported an error.")
                .into(),
        }),
        "serverRequest/resolved" => Some(SessionEvent::InteractionResolved {
            request_id: event["params"]["requestId"].to_string(),
        }),
        "item/started" | "item/completed" if event["params"]["item"]["type"] == "userMessage" => {
            Some(SessionEvent::UserMessage {
                item_id: text("/params/item/id"),
                client_id: event["params"]["item"]["clientId"]
                    .as_str()
                    .map(str::to_owned),
                turn_id: text("/params/turnId"),
                text: crate::thread::history::item_text(&event["params"]["item"]),
            })
        }
        "item/agentMessage/delta" => Some(SessionEvent::Message {
            delivery: None,
            questions: Vec::new(),
            turn_id: text("/params/turnId"),
            phase: event["params"]["item"]["phase"].as_str().map(str::to_owned),
            item_id: text("/params/itemId"),
            text: text("/params/delta"),
            complete: false,
        }),
        "item/completed"
            if event.pointer("/params/item/type").and_then(Value::as_str)
                == Some("agentMessage") =>
        {
            Some(SessionEvent::Message {
                delivery: event["params"]["item"]["delivery"]
                    .as_str()
                    .map(str::to_owned),
                questions: crate::thread::history::questions(&event["params"]["item"]),
                turn_id: text("/params/turnId"),
                phase: event["params"]["item"]["phase"].as_str().map(str::to_owned),
                item_id: text("/params/item/id"),
                text: text("/params/item/text"),
                complete: true,
            })
        }
        "item/commandExecution/outputDelta" => Some(SessionEvent::ToolOutput {
            turn_id: text("/params/turnId"),
            item_id: text("/params/itemId"),
            text: text("/params/delta"),
        }),
        "turn/started" => Some(SessionEvent::TurnStarted {
            timing: crate::status::timing(&event["params"]["turn"]),
            id: text("/params/turn/id"),
        }),
        "turn/completed" => Some(SessionEvent::TurnCompleted {
            timing: crate::status::timing(&event["params"]["turn"]),
            id: text("/params/turn/id"),
            outcome: match event.pointer("/params/turn/status").and_then(Value::as_str) {
                Some("completed") => TurnOutcome::Completed,
                Some("interrupted") => TurnOutcome::Interrupted,
                _ => TurnOutcome::Failed {
                    message: event
                        .pointer("/params/turn/error/message")
                        .and_then(Value::as_str)
                        .unwrap_or("native turn failed")
                        .into(),
                },
            },
        }),
        "thread/settings/updated" => Some(SessionEvent::SettingsChanged {
            settings: crate::desktop::settings(&event["params"]["threadSettings"]),
        }),
        _ => None,
    }
}

pub fn approval_response(id: &str, decision: ApprovalDecision) -> Result<Value, Fault> {
    let id: Value = serde_json::from_str(id).map_err(|_| invalid())?;
    Ok(
        json!({"id":id,"result":{"decision":match decision {ApprovalDecision::AcceptOnce=>"accept",ApprovalDecision::Cancel=>"cancel"}}}),
    )
}

pub fn decision(response: &Value) -> Result<bool, Fault> {
    match response.pointer("/result/decision").and_then(Value::as_str) {
        Some("accept") => Ok(true),
        Some("cancel" | "decline") | None => Ok(false),
        _ => Err(Fault::new(
            "UNSUPPORTED_APPROVAL_SCOPE",
            "approve this command once or cancel it",
        )),
    }
}

pub fn settings(thread: &str, options: SessionSettings) -> Value {
    let mut value = json!({"threadId":thread});
    if let Some(model) = options.model {
        value["model"] = json!(model);
    }
    if let Some(effort) = options.effort {
        value["effort"] = json!(effort);
    }
    if let Some(tier) = options.service_tier {
        value["serviceTier"] = json!(tier);
    }
    if let Some(preset) = options.permissions {
        let (permissions, approval) = match preset {
            PermissionPreset::Workspace => (":workspace", "on-request"),
            PermissionPreset::FullAccess => (":danger-full-access", "never"),
        };
        value["permissions"] = json!(permissions);
        value["approvalPolicy"] = json!(approval);
    }
    if let Some(reviewer) = options.reviewer {
        value["approvalsReviewer"] = json!(match reviewer {
            ApprovalsReviewer::User => "user",
            ApprovalsReviewer::AutoReview => "auto_review",
            ApprovalsReviewer::GuardianSubagent => "guardian_subagent",
        });
    }
    value
}

pub fn prompt(thread: &str, text: &str) -> Value {
    json!({"threadId":thread,"input":[{"type":"text","text":text}]})
}
pub fn interrupt(thread: &str, turn: &str) -> Value {
    json!({"threadId":thread,"turnId":turn})
}

/// The owning native backend has been stopped; close its visible turn before
/// a replacement backend emits a new turn for the same stable thread.
pub fn interrupted(thread: &str, turn: &str) -> Value {
    json!({"method":"turn/completed","params":{"threadId":thread,"turn":{"id":turn,"items":[],"status":"interrupted","error":null}}})
}

/// A stopped backend cannot finish its own turn after recovery is exhausted.
pub fn failed(thread: &str, turn: &str, message: &str) -> Value {
    json!({"method":"turn/completed","params":{"threadId":thread,"turn":{"id":turn,"items":[],"status":"failed","error":{"message":message,"codexErrorInfo":"other","additionalDetails":null}}}})
}

pub fn warning(thread: &str, message: &str) -> Value {
    json!({"method":"warning","params":{"threadId":thread,"message":message}})
}

pub fn resolved(thread: &str, id: &str) -> Result<Value, Fault> {
    let id: Value = serde_json::from_str(id).map_err(|_| invalid())?;
    Ok(json!({"method":"serverRequest/resolved","params":{"threadId":thread,"requestId":id}}))
}
fn invalid() -> Fault {
    Fault::new(
        "INVALID_NATIVE_EVENT",
        "Codex emitted an invalid session event",
    )
}
