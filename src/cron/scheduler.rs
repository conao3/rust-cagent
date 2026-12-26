use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Datelike, Local, Timelike};

use crate::config::AgentDefaults;
use crate::session::{self, SessionDispatchPlan, fifo, store};

use super::expression::{CronExpression, CronTime};
use super::quota::Gate;
use super::storage::{self, CronJob};

const MINUTE: Duration = Duration::from_secs(60);

pub(super) fn cron_time<T: Datelike + Timelike>(time: &T) -> CronTime {
    CronTime {
        minute: time.minute(),
        hour: time.hour(),
        day: time.day(),
        month: time.month(),
        weekday: time.weekday().num_days_from_sunday(),
    }
}

fn epoch_minute(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        / 60
}

fn until_next_minute(time: SystemTime) -> Duration {
    let since_epoch = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let elapsed = Duration::from_secs(since_epoch.as_secs() % 60)
        + Duration::from_nanos(since_epoch.subsec_nanos().into());
    MINUTE - elapsed
}

/// Selects the jobs for one minute, reporting each invalid stored expression once.
fn select_jobs(
    jobs: Vec<CronJob>,
    time: &CronTime,
    reported: &mut HashSet<String>,
    gate: Option<&Gate>,
    pending: &HashSet<String>,
) -> (Vec<CronJob>, Vec<CronJob>) {
    jobs.into_iter()
        .filter(|job| match CronExpression::parse(&job.cron) {
            Ok(expression) => expression.matches(time) || pending.contains(&job.id),
            Err(error) => {
                if reported.insert(job.id.clone()) {
                    tracing::warn!(job_id = %job.id, "skipping cron job: {error}");
                }
                false
            }
        })
        .partition(|job| gate.is_none_or(|gate| !gate.low_priority_job_ids.contains(&job.id)))
}

fn dispatch(job: &CronJob, agents: &AgentDefaults) -> anyhow::Result<()> {
    let session_id = job.target_session_id();
    let inspection = store::inspect_session(&session_id)?;
    if session::plan_dispatch(inspection.as_ref()) == SessionDispatchPlan::ReuseRunning {
        // A worker that is still starting accepts prompts a moment later.
        fifo::wait_until_ready(&session_id);
        fifo::send_prompt(&session_id, &job.prompt)?;
        return Ok(());
    }

    let cwd = match &job.cwd {
        Some(cwd) => PathBuf::from(cwd),
        None => std::env::current_dir()?,
    };
    let opts = agents.spawn_options(
        job.agent.unwrap_or(agents.agent),
        Some(&job.prompt),
        Path::new(&cwd),
    );
    session::respawn_session(&session_id, &opts)?;
    // Another job for the same session must find it running instead of replacing it.
    anyhow::ensure!(
        fifo::wait_until_ready(&session_id),
        "session worker did not become ready in time"
    );
    Ok(())
}

/// Runs due jobs one at a time so that jobs sharing a session cannot race.
async fn run_dispatcher(
    agents: AgentDefaults,
    mut due: tokio::sync::mpsc::UnboundedReceiver<CronJob>,
) -> anyhow::Result<()> {
    let agents = Arc::new(agents);
    while let Some(job) = due.recv().await {
        let agents = agents.clone();
        tokio::task::spawn_blocking(move || {
            // The prompt is private and must not be logged.
            match dispatch(&job, &agents) {
                Ok(()) => tracing::info!(job_id = %job.id, "cron job dispatched"),
                Err(error) => tracing::warn!(job_id = %job.id, "cron job failed: {error:#}"),
            }
        })
        .await?;
    }
    Ok(())
}

/// Queues the due jobs of every minute from the next one on. Minutes that pass while the host is
/// suspended are skipped, and a clock set back does not repeat a minute.
async fn run_clock(
    gate: Option<Gate>,
    due: tokio::sync::mpsc::UnboundedSender<CronJob>,
) -> anyhow::Result<()> {
    let mut pending = HashSet::new();
    let mut last_minute = epoch_minute(SystemTime::now());
    let mut reported = HashSet::new();
    loop {
        let now = SystemTime::now();
        let minute = epoch_minute(now);
        if minute <= last_minute {
            tokio::time::sleep(until_next_minute(now)).await;
            continue;
        }
        last_minute = minute;
        let jobs = match storage::list() {
            Ok(jobs) => jobs,
            Err(error) => {
                tracing::warn!("skipping cron jobs: {error:#}");
                continue;
            }
        };
        let time = cron_time(&DateTime::<Local>::from(now));
        let (regular, low) = select_jobs(jobs, &time, &mut reported, gate.as_ref(), &pending);
        enqueue(regular, low, gate.as_ref(), &mut pending, &due).await?;
    }
}

// Keep one pending run per job. Re-selecting from storage honors deletions.
async fn enqueue(
    regular: Vec<CronJob>,
    low: Vec<CronJob>,
    gate: Option<&Gate>,
    pending: &mut HashSet<String>,
    due: &tokio::sync::mpsc::UnboundedSender<CronJob>,
) -> anyhow::Result<()> {
    for job in regular {
        due.send(job)?;
    }
    pending.clear();
    if !low.is_empty()
        && let Some(gate) = &gate
        && gate.defer().await
    {
        for job in low {
            tracing::info!(job_id = %job.id, "cron job deferred by quota gate");
            pending.insert(job.id);
        }
    } else {
        for job in low {
            due.send(job)?;
        }
    }
    Ok(())
}

pub async fn run(agents: AgentDefaults, gate: Option<Gate>) -> anyhow::Result<()> {
    let (due_tx, due_rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::try_join!(run_clock(gate, due_tx), run_dispatcher(agents, due_rx))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn job(id: &str, cron: &str) -> CronJob {
        CronJob {
            id: id.to_string(),
            cron: cron.to_string(),
            prompt: "status".to_string(),
            agent: None,
            session_id: None,
            cwd: None,
        }
    }

    #[test]
    fn selects_due_jobs_and_skips_invalid_expressions() {
        // 2026-12-24 is a Thursday.
        let time = NaiveDate::from_ymd_opt(2026, 12, 24)
            .and_then(|date| date.and_hms_opt(9, 30, 5))
            .unwrap();
        let mut reported = HashSet::new();
        let (due, low) = select_jobs(
            vec![
                job("due", "30 9 * * 4"),
                job("other-day", "30 9 * * 5"),
                job("other-minute", "31 9 * * *"),
                job("invalid", "every minute"),
            ],
            &cron_time(&time),
            &mut reported,
            None,
            &HashSet::new(),
        );
        assert!(low.is_empty());
        assert_eq!(due, [job("due", "30 9 * * 4")]);
        assert_eq!(reported, HashSet::from(["invalid".to_string()]));
    }

    #[tokio::test]
    async fn defers_only_low_priority_and_retries_once_between_scheduled_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("quota.json");
        let gate: Gate = toml::from_str(&format!(
            r#"
            threshold_percent = 95
            low_priority_job_ids = ["backup", "removed"]
            binary = "claude"
            snapshot = "{}"
        "#,
            path.display()
        ))
        .unwrap();
        let now = chrono::Utc::now();
        let snapshot = |used| {
            std::fs::write(&path, serde_json::json!({
            "ObservedAt":now.to_rfc3339(), "Binary":"claude", "Windows":[{
                "UsedPercent":used, "PeriodStart":(now-chrono::Duration::hours(1)).to_rfc3339(),
                "ResetsAt":(now+chrono::Duration::hours(1)).to_rfc3339()
            }]
        }).to_string()).unwrap()
        };
        let mut pending = HashSet::new();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut time = cron_time(&now);
        time.minute = 0;
        let backup = job("backup", "0 * * * *");
        let normal = job("urgent", "0 * * * *");
        snapshot(60);
        for _ in 0..2 {
            let (regular, low) = select_jobs(
                vec![backup.clone(), normal.clone(), job("removed", "* * * * *")],
                &time,
                &mut HashSet::new(),
                Some(&gate),
                &pending,
            );
            enqueue(regular, low, Some(&gate), &mut pending, &tx)
                .await
                .unwrap();
            assert_eq!(rx.try_recv().unwrap(), normal);
            assert!(rx.try_recv().is_err());
            assert_eq!(pending.len(), 2);
        }
        time.minute = 1;
        snapshot(20);
        let (regular, low) = select_jobs(
            vec![backup.clone(), normal],
            &time,
            &mut HashSet::new(),
            Some(&gate),
            &pending,
        );
        enqueue(regular, low, Some(&gate), &mut pending, &tx)
            .await
            .unwrap();
        assert_eq!(rx.try_recv().unwrap(), backup);
        assert!(rx.try_recv().is_err());
        assert!(pending.is_empty());
        std::fs::write(path, "invalid report").unwrap();
        assert!(!gate.defer().await);
    }

    #[test]
    fn sleeps_exactly_to_the_next_minute() {
        let time = UNIX_EPOCH + Duration::from_millis(119_750);
        assert_eq!(epoch_minute(time), 1);
        assert_eq!(until_next_minute(time), Duration::from_millis(250));
        assert_eq!(
            until_next_minute(UNIX_EPOCH + Duration::from_secs(120)),
            MINUTE
        );
    }
}
