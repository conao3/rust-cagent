use chrono::{DateTime, Duration, DurationRound, SecondsFormat, TimeZone};
use serde::Serialize;

use super::expression::CronExpression;
use super::scheduler::cron_time;
use super::storage::CronJob;

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct Forecast<'a> {
    horizon_hours: i64,
    peak_concurrency: usize,
    contention_minutes: usize,
    windows: Vec<Window<'a>>,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct Window<'a> {
    time: String,
    count: usize,
    contention: bool,
    job_ids: Vec<&'a str>,
}

pub fn forecast<T: TimeZone>(
    jobs: &[CronJob],
    candidate: Option<CronExpression>,
    now: DateTime<T>,
    hours: i64,
) -> anyhow::Result<Forecast<'_>> {
    let mut schedules = Vec::new();
    for job in jobs {
        let expression = CronExpression::parse(&job.cron)
            .map_err(|e| anyhow::anyhow!("invalid schedule for job {}: {e}", job.id))?;
        schedules.push((job.id.as_str(), expression));
    }
    if let Some(expression) = candidate {
        schedules.push(("proposed", expression));
    }

    let mut report = Forecast {
        horizon_hours: hours,
        peak_concurrency: 0,
        contention_minutes: 0,
        windows: Vec::new(),
    };
    // Advance absolute minutes so local clock changes skip or repeat wall times
    // exactly as they do for the scheduler.
    let start = now.duration_trunc(Duration::minutes(1))?;
    for minute in 1..=hours * 60 {
        let at = start.clone() + Duration::minutes(minute);
        let time = cron_time(&at);
        let job_ids: Vec<_> = schedules
            .iter()
            .filter(|(_, expr)| expr.matches(&time))
            .map(|(id, _)| *id)
            .collect();
        let count = job_ids.len();
        if count == 0 {
            continue;
        }
        report.peak_concurrency = report.peak_concurrency.max(count);
        report.contention_minutes += usize::from(count > 1);
        report.windows.push(Window {
            time: at.to_rfc3339_opts(SecondsFormat::Secs, true),
            count,
            contention: count > 1,
            job_ids,
        });
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(id: &str, cron: &str) -> CronJob {
        CronJob {
            id: id.into(),
            cron: cron.into(),
            prompt: "private".into(),
            agent: None,
            session_id: None,
            cwd: None,
        }
    }

    #[test]
    fn starts_next_minute_and_includes_last_minute_across_midnight() {
        let now = DateTime::parse_from_rfc3339("2026-01-31T23:59:45+05:30").unwrap();
        let jobs = [job("a", "* * * * *"), job("b", "0 0 1 2 *")];
        let report = forecast(
            &jobs,
            Some(CronExpression::parse("0 * * * *").unwrap()),
            now,
            24,
        )
        .unwrap();
        assert_eq!(report.windows.len(), 1440);
        assert_eq!(report.windows[0].time, "2026-02-01T00:00:00+05:30");
        assert_eq!(report.windows[0].job_ids, ["a", "b", "proposed"]);
        assert_eq!(report.windows[1439].time, "2026-02-01T23:59:00+05:30");
        assert!(!report.windows[1439].contention);
        assert_eq!(report.peak_concurrency, 3);
        assert_eq!(report.contention_minutes, 24);
    }

    #[test]
    fn empty_and_invalid_schedules_do_not_produce_false_peaks() {
        let now = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z").unwrap();
        let empty = forecast(&[], None, now, 168).unwrap();
        assert_eq!(empty.peak_concurrency, 0);
        assert!(empty.windows.is_empty());
        let jobs = [job("weekly", "0 0 * * 4")];
        let report = forecast(&jobs, None, now, 168).unwrap();
        assert_eq!(report.windows.len(), 1);
        assert_eq!(report.windows[0].time, "2026-01-08T00:00:00Z");
        assert_eq!(report.contention_minutes, 0);
        assert!(forecast(&[job("broken", "invalid")], None, now, 24).is_err());
    }
}
