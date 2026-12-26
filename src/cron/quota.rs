//! Project llm-quota usage at reset from the average burn since period start.
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Gate {
    pub low_priority_job_ids: Vec<String>,
    threshold_percent: f64,
    binary: String,
    snapshot: Option<PathBuf>,
}

impl Gate {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.threshold_percent > 0.0
                && self.threshold_percent <= 100.0
                && !self.binary.trim().is_empty()
                && !self.low_priority_job_ids.is_empty()
                && self
                    .low_priority_job_ids
                    .iter()
                    .all(|id| !id.trim().is_empty()),
            "quota_gate requires a binary, low priority job IDs and a threshold in (0, 100]"
        );
        Ok(())
    }

    async fn read(&self) -> anyhow::Result<Vec<u8>> {
        if let Some(path) = self.snapshot.clone() {
            return Ok(tokio::task::spawn_blocking(move || std::fs::read(path)).await??);
        }
        let mut output = query(&["--format", "json"]).await?;
        if output.status.code() == Some(252) {
            // The AWS-style CLI uses a subcommand and --output for batch reports.
            output = query(&["--output", "json", "usage", "list-usages"]).await?;
        }
        anyhow::ensure!(output.status.success(), "quota command failed");
        Ok(output.stdout)
    }

    pub async fn defer(&self) -> bool {
        match tokio::time::timeout(Duration::from_secs(30), self.read()).await {
            Ok(Ok(bytes)) => match self.over_budget(&bytes, Utc::now()) {
                Some(decision) => return decision,
                None => tracing::warn!("no usable quota window, allowing cron jobs"),
            },
            _ => tracing::warn!("quota source unavailable, allowing cron jobs"),
        }
        false
    }

    fn over_budget(&self, bytes: &[u8], now: DateTime<Utc>) -> Option<bool> {
        let report: Report = serde_json::from_slice(bytes).ok()?;
        let observed = timestamp(&report.observed_at)?;
        if observed > now {
            return None;
        }
        let mut decision = None;
        for usage in report.results.iter().flatten().chain([&report.single]) {
            if usage.binary != self.binary || usage.status.as_deref().is_some_and(|s| s != "ok") {
                continue;
            }
            for window in &usage.windows {
                if let Some(projected) = window.project(observed, now) {
                    if projected > self.threshold_percent {
                        return Some(true);
                    }
                    decision = Some(false);
                }
            }
        }
        decision
    }
}

async fn query(args: &[&str]) -> std::io::Result<std::process::Output> {
    tokio::process::Command::new("llm-quota")
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Report {
    observed_at: String,
    results: Option<Vec<Usage>>,
    #[serde(flatten)]
    single: Usage,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Usage {
    #[serde(default)]
    binary: String,
    status: Option<String>,
    #[serde(default)]
    windows: Vec<Window>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Window {
    used_percent: f64,
    period_start: Option<String>,
    period_type: Option<String>,
    resets_at: Option<String>,
}

fn timestamp(value: &str) -> Option<DateTime<Utc>> {
    Some(DateTime::parse_from_rfc3339(value).ok()?.to_utc())
}

impl Window {
    fn project(&self, observed: DateTime<Utc>, now: DateTime<Utc>) -> Option<f64> {
        let reset = timestamp(self.resets_at.as_deref()?)?;
        if reset <= now || !(0.0..=100.0).contains(&self.used_percent) {
            return None;
        }
        let start = match &self.period_start {
            Some(start) => timestamp(start)?,
            None => {
                let minutes = match self.period_type.as_deref()? {
                    "five_hour" => 300,
                    kind if kind.starts_with("seven_day") || kind.ends_with("_weekly") => 10080,
                    kind => kind.rsplit('_').next()?.strip_suffix('m')?.parse().ok()?,
                };
                reset.checked_sub_signed(chrono::Duration::try_minutes(minutes)?)?
            }
        };
        let elapsed = (observed - start).num_milliseconds();
        if elapsed <= 0 {
            return None;
        }
        Some(self.used_percent * (reset - start).num_milliseconds() as f64 / elapsed as f64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn gate() -> Gate {
        Gate {
            binary: "codex.work".into(),
            threshold_percent: 90.,
            low_priority_job_ids: vec!["backup".into()],
            snapshot: None,
        }
    }

    #[test]
    fn projects_from_observation_and_expires_at_reset() {
        let now = timestamp("2026-01-01T04:00:00Z").unwrap();
        let mut report = json!({
            "ObservedAt":"2026-01-01T02:30:00Z",
            "Results":[
                {"Binary":"other", "Windows":[{"UsedPercent":99,"PeriodType":"five_hour","ResetsAt":"2026-01-01T05:00:00Z"}]},
                {"Binary":"codex.work","Status":"error"},
                {"Binary":"codex.work","Status":"ok","Windows":[
                    {"UsedPercent":99},
                    {"UsedPercent":45,"PeriodType":"primary_300m","ResetsAt":"2026-01-01T05:00:00Z"}
                ]}
            ]
        });
        let decision = |report: &serde_json::Value, time| {
            gate().over_budget(&serde_json::to_vec(report).unwrap(), time)
        };
        assert_eq!(decision(&report, now), Some(false));
        report["Results"][2]["Windows"][1]["UsedPercent"] = json!(46);
        assert_eq!(decision(&report, now), Some(true));
        assert_eq!(decision(&report, now + chrono::Duration::hours(1)), None);
        assert_eq!(decision(&report, now - chrono::Duration::hours(2)), None);
    }

    #[test]
    fn rejects_invalid_settings_and_windows() {
        let mut gate = gate();
        gate.threshold_percent = f64::NAN;
        assert!(gate.validate().is_err());
        let now = Utc::now();
        let mut window = Window {
            used_percent: 60.,
            period_type: None,
            period_start: Some(now.to_rfc3339()),
            resets_at: Some((now + chrono::Duration::hours(1)).to_rfc3339()),
        };
        assert!(window.project(now, now).is_none());
        window.period_start = None;
        window.period_type = Some("five_hour".into());
        assert_eq!(window.project(now, now), Some(75.));
        window.used_percent = -1.;
        assert!(window.project(now, now).is_none());
    }
}
