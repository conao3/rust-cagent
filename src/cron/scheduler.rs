use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Datelike, Local, Timelike};

use crate::config::AgentDefaults;
use crate::session::{self, SessionDispatchPlan, fifo, store};

use super::expression::{CronExpression, CronTime};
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
fn due_jobs(jobs: Vec<CronJob>, time: &CronTime, reported: &mut HashSet<String>) -> Vec<CronJob> {
    jobs.into_iter()
        .filter(|job| match CronExpression::parse(&job.cron) {
            Ok(expression) => expression.matches(time),
            Err(error) => {
                if reported.insert(job.id.clone()) {
                    tracing::warn!(job_id = %job.id, "skipping cron job: {error}");
                }
                false
            }
        })
        .collect()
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
async fn run_clock(due: tokio::sync::mpsc::UnboundedSender<CronJob>) -> anyhow::Result<()> {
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
        for job in due_jobs(jobs, &time, &mut reported) {
            due.send(job)?;
        }
    }
}

pub async fn run(agents: AgentDefaults) -> anyhow::Result<()> {
    let (due_tx, due_rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::try_join!(run_clock(due_tx), run_dispatcher(agents, due_rx))?;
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
        let due = due_jobs(
            vec![
                job("due", "30 9 * * 4"),
                job("other-day", "30 9 * * 5"),
                job("other-minute", "31 9 * * *"),
                job("invalid", "every minute"),
            ],
            &cron_time(&time),
            &mut reported,
        );
        assert_eq!(due, [job("due", "30 9 * * 4")]);
        assert_eq!(reported, HashSet::from(["invalid".to_string()]));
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
