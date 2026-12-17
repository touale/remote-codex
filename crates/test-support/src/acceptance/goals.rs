use super::{Context, headless};
use remote_codex_client::{
    application::{GoalAction, GoalStatus},
    session::{EnvironmentState, PermissionPreset, SessionEvent, SessionSettings},
};
use remote_codex_test_support::{
    ProbeResult,
    model::{function, message},
};
use serde_json::json;
use std::time::Duration;

pub(super) async fn exercise(context: &Context) -> ProbeResult<()> {
    recover_with_changed_skill(context).await?;
    for restart in [false, true] {
        recover(context, restart).await?;
    }
    Ok(())
}

async fn recover(context: &Context, restart: bool) -> ProbeResult<()> {
    let session = headless::open(context, None, false).await?;
    session
        .settings(SessionSettings {
            permissions: Some(PermissionPreset::FullAccess),
            ..Default::default()
        })
        .await?;
    let marker = if restart {
        "goal-restart-count"
    } else {
        "goal-reconnect-count"
    };
    context.model.script([function("exec_command",json!({"cmd":format!("printf once >> {marker}; sleep 20"),"workdir":context.environment.workspace,"yield_time_ms":10000}),None)])?;
    session
        .goal(GoalAction::Set {
            objective: "Run the isolated restart marker once and verify it after recovery.".into(),
            token_budget: Some(8),
        })
        .await?;
    tokio::time::timeout(Duration::from_secs(20), async {
        while context.environment.absent(marker).await? {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    })
    .await??;
    let running = session
        .snapshot()?
        .turn
        .ok_or("goal turn was not running")?;
    session.goal(GoalAction::Pause).await?;
    session.goal(GoalAction::Resume).await?;
    if session.snapshot()?.turn.as_ref() != Some(&running) {
        return Err("manual goal resume replaced the running turn".into());
    }
    let mut events = session.events();
    if restart {
        context.environment.stop_service().await?;
    } else {
        super::ssh::interrupt_master(std::process::id()).await?;
    }
    let mut suspended = false;
    let mut resumed = false;
    let mut rejected_resume = false;
    tokio::time::timeout(Duration::from_secs(90), async {
        loop {
            match events.recv().await? {
                SessionEvent::GoalChanged { goal: Some(goal) } => match goal.status {
                    GoalStatus::Paused => suspended = true,
                    GoalStatus::Active if suspended => resumed = true,
                    GoalStatus::BudgetLimited if resumed => break,
                    _ => {}
                },
                SessionEvent::EnvironmentChanged {
                    state: EnvironmentState::ActionRequired { code, message },
                } => return Err(format!("goal recovery requires action: {code}: {message}").into()),
                SessionEvent::EnvironmentChanged {
                    state: EnvironmentState::Reconnecting { .. },
                } if !rejected_resume
                    && matches!(
                        session.snapshot()?.environment,
                        EnvironmentState::Reconnecting { .. }
                    ) =>
                {
                    let error = session
                        .goal(GoalAction::Resume)
                        .await
                        .err()
                        .ok_or("goal resumed before the environment was ready")?;
                    if error.code() != "ENVIRONMENT_NOT_READY" {
                        return Err(format!("unexpected goal recovery rejection: {error}").into());
                    }
                    rejected_resume = true;
                }
                SessionEvent::Closed { reason } => {
                    return Err(format!("goal recovery closed the session: {reason:?}").into());
                }
                _ => {}
            }
        }
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    })
    .await??;
    if !rejected_resume {
        return Err("goal recovery did not exercise a rejected resume".into());
    }
    if context.environment.read(marker).await? != "once" {
        return Err("goal recovery duplicated remote execution".into());
    }
    if session
        .snapshot()?
        .goal
        .as_ref()
        .is_none_or(|g| g.status != GoalStatus::BudgetLimited)
    {
        return Err("goal budget did not stop automatic continuation".into());
    }
    session.close().await;
    eprintln!(
        "goal recovery (restart={restart}): manual resume kept the active turn; interrupted goal resumed and stopped at budget; command ran once"
    );
    Ok(())
}

async fn recover_with_changed_skill(context: &Context) -> ProbeResult<()> {
    let skills = context.environment.home.join("skills");
    std::fs::create_dir_all(&skills)?;
    let skill = tempfile::Builder::new()
        .prefix("skill-recovery-")
        .tempdir_in(skills)?;
    let file = skill.path().join("SKILL.md");
    let header =
        "---\nname: skill-recovery\ndescription: Inspect this workspace after recovery.\n---\n";
    std::fs::write(&file, format!("{header}Baseline instructions.\n"))?;
    let session = headless::open(context, None, false).await?;
    session
        .settings(SessionSettings {
            permissions: Some(PermissionPreset::FullAccess),
            ..Default::default()
        })
        .await?;
    let objective = "Verify the updated Skill after the execution service restarts.";
    context.model.script([function("exec_command", json!({"cmd":"printf once >> skill-recovery-count; sleep 20","workdir":context.environment.workspace,"yield_time_ms":10000}),None)])?;
    session
        .goal(GoalAction::Set {
            objective: objective.into(),
            token_budget: None,
        })
        .await?;
    tokio::time::timeout(Duration::from_secs(20), async {
        while context.environment.absent("skill-recovery-count").await? {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    })
    .await??;

    let before = context.model.requests()?.len();
    let mut events = session.events();
    std::fs::write(&file, format!("{header}RECONCILED_SKILL_FIXTURE\n"))?;
    context.environment.stop_service().await?;
    let warned = tokio::time::timeout(Duration::from_secs(60), async {
        let mut warned = false;
        loop {
            match events.recv().await? {
                SessionEvent::Warning { message } => {
                    warned |= message.contains("Skill resources changed");
                }
                SessionEvent::EnvironmentChanged {
                    state: EnvironmentState::Ready,
                } => {
                    return Ok::<_, Box<dyn std::error::Error + Send + Sync>>(warned);
                }
                SessionEvent::EnvironmentChanged {
                    state: EnvironmentState::ActionRequired { code, message },
                } => {
                    return Err(format!("Skill recovery requires action: {code}: {message}").into());
                }
                _ => {}
            }
        }
    })
    .await??;
    let paused = session.snapshot()?.goal;
    if !warned
        || paused
            .is_none_or(|goal| goal.status != GoalStatus::Paused || goal.objective != objective)
        || context.model.requests()?.len() != before
    {
        return Err("Skill recovery must leave the goal paused in the open session".into());
    }
    let cache =
        super::environment::quote(&format!("{}/service/skills", context.environment.workspace))?;
    let refreshed = context
        .environment
        .command(&format!(
            "grep -Fl RECONCILED_SKILL_FIXTURE {cache}/*/SKILL.md"
        ))
        .await?;
    context.model.script([
        function("update_goal", json!({"status":"complete"}), None),
        message("The refreshed Skill goal is complete."),
    ])?;
    session.goal(GoalAction::Resume).await?;
    context.model.wait_for(before + 2).await?;
    let requests = context.model.requests()?;
    if refreshed.trim().is_empty()
        || requests.len() != before + 2
        || !requests[before].to_string().contains(refreshed.trim())
        || context.environment.read("skill-recovery-count").await? != "once"
    {
        return Err("manual goal resume did not use the refreshed Skills exactly once".into());
    }
    session.close().await;
    eprintln!("Skill recovery: updated resources loaded; the goal was paused until manual resume");
    Ok(())
}
