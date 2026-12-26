use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use rand::RngExt;
use serde::{Deserialize, Serialize};

use crate::session::SessionAgent;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CronJob {
    pub id: String,
    pub cron: String,
    pub prompt: String,
    /// `None` follows `agent` in config.toml.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<SessionAgent>,
    /// `None` uses a session of the job's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// `None` uses the working directory of the server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

impl CronJob {
    /// Session that receives the prompt. It is the same for every run, so a schedule never
    /// accumulates sessions.
    pub fn target_session_id(&self) -> String {
        self.session_id
            .clone()
            .unwrap_or_else(|| format!("cron-{}", self.id))
    }
}

pub struct NewCronJob {
    pub cron: String,
    pub prompt: String,
    pub agent: Option<SessionAgent>,
    pub session_id: Option<String>,
    pub cwd: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Default)]
struct CronStore {
    jobs: Vec<CronJob>,
}

fn storage_path() -> anyhow::Result<PathBuf> {
    Ok(crate::config_dir::cagent_config_dir()?.join("cron.json"))
}

fn load_at(path: &Path) -> anyhow::Result<CronStore> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|err| anyhow::anyhow!("invalid cron store at {}: {err}", path.display())),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(CronStore::default()),
        Err(err) => Err(anyhow::anyhow!("failed to read {}: {err}", path.display())),
    }
}

// Persist replaces cron.json, so writers must lock a separate, stable inode.
fn lock_writer(path: &Path) -> anyhow::Result<fs::File> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let lock = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(path.with_added_extension("lock"))?;
    lock.lock()?;
    Ok(lock)
}

fn save_at(path: &Path, store: &CronStore) -> anyhow::Result<()> {
    crate::state_file::write_json(path, store)
}

fn generate_id(store: &CronStore) -> String {
    let mut rng = rand::rng();
    loop {
        let id = format!("{:08x}", rng.random::<u32>());
        if !store.jobs.iter().any(|j| j.id == id) {
            return id;
        }
    }
}

pub fn add_at(path: &Path, new: NewCronJob) -> anyhow::Result<CronJob> {
    let _lock = lock_writer(path)?;
    let mut store = load_at(path)?;
    let job = CronJob {
        id: generate_id(&store),
        cron: new.cron,
        prompt: new.prompt,
        agent: new.agent,
        session_id: new.session_id,
        cwd: new.cwd,
    };
    store.jobs.push(job.clone());
    save_at(path, &store)?;
    Ok(job)
}

pub fn add(new: NewCronJob) -> anyhow::Result<CronJob> {
    add_at(&storage_path()?, new)
}

pub fn list_at(path: &Path) -> anyhow::Result<Vec<CronJob>> {
    Ok(load_at(path)?.jobs)
}

pub fn list() -> anyhow::Result<Vec<CronJob>> {
    list_at(&storage_path()?)
}

#[derive(Debug)]
pub(crate) struct JobNotFound(String);

impl std::fmt::Display for JobNotFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "job not found: {}", self.0)
    }
}

impl std::error::Error for JobNotFound {}

pub fn remove_at(path: &Path, job_id: &str) -> anyhow::Result<()> {
    let _lock = lock_writer(path)?;
    let mut store = load_at(path)?;
    let len_before = store.jobs.len();
    store.jobs.retain(|j| j.id != job_id);
    if store.jobs.len() == len_before {
        anyhow::bail!(JobNotFound(job_id.to_owned()));
    }
    save_at(path, &store)?;
    Ok(())
}

pub fn remove(job_id: &str) -> anyhow::Result<()> {
    remove_at(&storage_path()?, job_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_job() -> NewCronJob {
        NewCronJob {
            cron: "*/5 * * * *".to_string(),
            prompt: "hello".to_string(),
            agent: Some(SessionAgent::Codex),
            session_id: Some("-42:8".to_string()),
            cwd: Some("/work".to_string()),
        }
    }

    #[test]
    fn add_list_remove_roundtrip_with_8_digit_hex_id() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("cagent/cron.json");

        let job = add_at(&path, new_job()).expect("add");
        assert_eq!(job.id.len(), 8);
        assert!(job.id.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(job.target_session_id(), "-42:8");
        assert_eq!(list_at(&path).expect("list"), std::slice::from_ref(&job));

        remove_at(&path, &job.id).expect("remove");
        let jobs = list_at(&path).expect("list after remove");
        assert!(jobs.is_empty());
    }

    #[test]
    fn concurrent_writers_preserve_each_change() {
        let tmp = tempfile::tempdir().unwrap();
        let path = &tmp.path().join("cagent/cron.json");
        let old = add_at(path, new_job()).unwrap();
        let start = std::sync::Barrier::new(5);
        let mut added = std::thread::scope(|scope| {
            let writers: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        add_at(path, new_job()).unwrap()
                    })
                })
                .collect();
            start.wait();
            remove_at(path, &old.id).unwrap();
            writers
                .into_iter()
                .map(|w| w.join().unwrap())
                .collect::<Vec<_>>()
        });
        let mut stored = list_at(path).unwrap();
        stored.sort_by_key(|job| job.id.clone());
        added.sort_by_key(|job| job.id.clone());
        assert_eq!(stored, added);
    }

    #[test]
    fn definitions_without_a_target_use_a_session_of_their_own() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("cron.json");
        fs::write(
            &path,
            r#"{"jobs":[{"id":"0a1b2c3d","cron":"0 9 * * *","prompt":"status"}]}"#,
        )
        .unwrap();
        let jobs = list_at(&path).expect("list");
        assert_eq!(jobs[0].agent, None);
        assert_eq!(jobs[0].cwd, None);
        assert_eq!(jobs[0].target_session_id(), "cron-0a1b2c3d");
    }

    #[test]
    fn remove_missing_job_returns_error() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("cagent/cron.json");

        let err = remove_at(&path, "no-such-job").expect_err("must fail");
        assert!(err.to_string().contains("job not found"));
    }

    #[test]
    fn corrupt_cron_json_returns_error_and_preserves_original_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("cron.json");
        let damaged = b"{corrupt json without closing brace";
        fs::write(&path, damaged).unwrap();

        assert!(list_at(&path).is_err());
        assert!(add_at(&path, new_job()).is_err());
        assert!(remove_at(&path, "12345678").is_err());
        assert_eq!(fs::read(&path).unwrap(), damaged);
    }
}
