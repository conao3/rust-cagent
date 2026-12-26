mod error;
mod grammar;
mod output;

use std::path::{Path, PathBuf};

use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};
use serde::Serialize;
use serde_json::Value;

use crate::session::{
    self, SessionAgent, SpawnSessionOptions, fifo as session_fifo, output::TailStart,
    store as session_store,
};
use error::{Error, Result, other, parameter, target};
use output::{OutputFormat, Response};

#[derive(Parser)]
#[command(
    name = "cagent",
    version,
    about = "Local session manager for Claude, Codex and ACP with CLI and Telegram interfaces"
)]
struct Cli {
    /// Output format
    #[arg(long, global = true, help_heading = "Global Options", value_enum, default_value_t = OutputFormat::Json)]
    output: OutputFormat,
    /// Print debug logs to stderr
    #[arg(long, global = true, help_heading = "Global Options")]
    debug: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the supervisor that spawns session workers, runs cron jobs, and answers Telegram
    #[command(subcommand)]
    Server(ServerCommand),
    /// Create, list, attach to, prompt, and kill Claude, Codex and ACP sessions
    #[command(subcommand)]
    Session(SessionCommand),
    /// Store, list, and delete the cron jobs that the server runs
    #[command(subcommand, name = "cron-job", visible_alias = "cron")]
    CronJob(CronJobCommand),
}

#[derive(Subcommand)]
enum ServerCommand {
    /// Handle one RelayKit v1 event on stdin and write a JSON reply
    RelayEvent,
    /// Run the server in the foreground (Unix socket API, cron scheduler, and Telegram bot if
    /// configured) until interrupted
    #[command(name = "start-server")]
    Start,
}

#[derive(Subcommand)]
enum SessionCommand {
    /// Ask the running server to spawn a session worker and print its session ID
    #[command(name = "create-session")]
    Create(CreateSessionArgs),
    /// Run a session worker in the foreground (the server spawns this; it rarely needs to be run by hand)
    #[command(name = "run-session")]
    Run(RunSessionArgs),
    /// List the live sessions without changing any session
    #[command(name = "list-sessions")]
    List,
    /// Report local session state without starting, stopping, or cleaning up a session
    #[command(name = "inspect-session")]
    Inspect(SessionIdArgs),
    /// Kill every session and remove all session directories, or only remove those of dead ones
    #[command(name = "prune-sessions")]
    Prune(PruneSessionsArgs),
    /// Kill one session
    #[command(name = "kill-session")]
    Kill(SessionIdArgs),
    /// Stream the session's messages as JSON lines and forward standard input to the session
    #[command(name = "attach-session")]
    Attach(AttachSessionArgs),
    /// Send one prompt to the session
    #[command(name = "send-prompt")]
    SendPrompt(SendPromptArgs),
}

#[derive(Subcommand)]
enum CronJobCommand {
    /// Show upcoming local firing times and simultaneous jobs without running them
    Forecast {
        #[arg(long, value_enum, default_value = "24h")]
        horizon: Horizon,
        /// Include a proposed schedule without saving it
        #[arg(long)]
        cron_expression: Option<String>,
    },
    /// Store a cron job definition
    #[command(name = "create-cron-job")]
    Create(CreateCronJobArgs),
    /// List the stored cron job definitions
    #[command(name = "list-cron-jobs")]
    List,
    /// Delete a stored cron job definition
    #[command(name = "delete-cron-job")]
    Delete(JobIdArgs),
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
enum Agent {
    Claude,
    Codex,
    Acp,
}

impl Agent {
    fn default_command(self) -> &'static str {
        match self {
            Agent::Claude => "claude",
            Agent::Codex => "codex",
            Agent::Acp => "acp",
        }
    }

    fn to_session_agent(self) -> SessionAgent {
        match self {
            Agent::Claude => SessionAgent::Claude,
            Agent::Codex => SessionAgent::Codex,
            Agent::Acp => SessionAgent::Acp,
        }
    }
}

impl From<SessionAgent> for Agent {
    fn from(agent: SessionAgent) -> Self {
        match agent {
            SessionAgent::Claude => Agent::Claude,
            SessionAgent::Codex => Agent::Codex,
            SessionAgent::Acp => Agent::Acp,
        }
    }
}

#[derive(Args)]
struct AgentArgs {
    /// Agent that runs in the session
    #[arg(long, value_enum)]
    agent: Agent,
    /// Command that starts the agent (defaults to the agent name)
    #[arg(long)]
    agent_command: Option<String>,
    /// CLAUDE_CONFIG_DIR of the Claude session (claude only)
    #[arg(long)]
    claude_config_dir: Option<String>,
    /// Prompt sent when the session starts
    #[arg(long, allow_hyphen_values = true)]
    initial_prompt: Option<String>,
    /// Working directory of the session (defaults to current directory)
    #[arg(long)]
    cwd: Option<PathBuf>,
}

impl AgentArgs {
    fn agent_command(&self) -> &str {
        self.agent_command
            .as_deref()
            .unwrap_or_else(|| self.agent.default_command())
    }

    fn validate(&self) -> Result<()> {
        if self.agent != Agent::Claude && self.claude_config_dir.is_some() {
            return Err(parameter(
                "--claude-config-dir applies only to --agent claude",
            ));
        }
        if self.agent_command().trim().is_empty() {
            return Err(parameter("--agent-command must not be blank"));
        }
        if let Some(ref cwd) = self.cwd {
            if cwd.as_os_str().is_empty() {
                return Err(parameter("--cwd must not be empty"));
            }
            if cwd.to_string_lossy().contains('\0') {
                return Err(parameter("--cwd must not contain a NUL byte"));
            }
        }
        for (option, value) in [
            ("--agent-command", self.agent_command.as_deref()),
            ("--claude-config-dir", self.claude_config_dir.as_deref()),
            ("--initial-prompt", self.initial_prompt.as_deref()),
        ] {
            if value.is_some_and(|value| value.contains('\0')) {
                return Err(parameter(format!("{option} must not contain a NUL byte")));
            }
        }
        Ok(())
    }

    fn resolve_cwd(&self) -> Result<PathBuf> {
        resolve_cwd(self.cwd.as_deref())
    }
}

fn resolve_cwd(cwd: Option<&Path>) -> Result<PathBuf> {
    let dir = match cwd {
        Some(dir) => dir.to_path_buf(),
        None => std::env::current_dir().map_err(|e| other(e.to_string()))?,
    };
    if !dir.is_dir() {
        return Err(parameter(format!(
            "--cwd is not an existing directory: {}",
            dir.display()
        )));
    }
    Ok(dir)
}

#[derive(Args)]
struct CreateSessionArgs {
    #[command(flatten)]
    agent: AgentArgs,
    /// Session ID to use (a random 8-digit hex ID when omitted)
    #[arg(long, allow_hyphen_values = true)]
    session_id: Option<String>,
    /// Validate the request without starting a session
    #[arg(long)]
    dry_run: bool,
}

#[derive(Args)]
struct RunSessionArgs {
    #[command(flatten)]
    agent: AgentArgs,
    /// Session ID whose directory and FIFOs the worker uses
    #[arg(long, allow_hyphen_values = true)]
    session_id: String,
}

#[derive(Args)]
struct SessionIdArgs {
    /// Session ID
    #[arg(long, allow_hyphen_values = true)]
    session_id: String,
}

#[derive(Args)]
struct PruneSessionsArgs {
    /// Keep live sessions and remove only the directories of sessions whose process has exited
    #[arg(long)]
    stale_only: bool,
}

#[derive(Args)]
struct AttachSessionArgs {
    /// Session ID
    #[arg(long, allow_hyphen_values = true)]
    session_id: String,
    /// Skip the output recorded before attaching
    #[arg(long)]
    from_end: bool,
}

#[derive(Args)]
struct SendPromptArgs {
    /// Session ID
    #[arg(long, allow_hyphen_values = true)]
    session_id: String,
    /// Prompt text (file:///dev/stdin reads standard input)
    #[arg(long, allow_hyphen_values = true)]
    prompt: String,
}

#[derive(Clone, Copy, ValueEnum)]
enum Horizon {
    #[value(name = "24h")]
    Day,
    #[value(name = "7d")]
    Week,
}

#[derive(Args)]
struct CreateCronJobArgs {
    /// Schedule as `minute hour day-of-month month day-of-week` in the server's local time
    #[arg(long)]
    cron_expression: String,
    /// Prompt to send on schedule
    #[arg(long, allow_hyphen_values = true)]
    prompt: String,
    /// Agent that runs the session (defaults to `agent` in config.toml)
    #[arg(long, value_enum)]
    agent: Option<Agent>,
    /// Session that receives the prompt, started when it is not running (defaults to
    /// `cron-<job ID>`)
    #[arg(long, allow_hyphen_values = true)]
    session_id: Option<String>,
    /// Working directory of a session that the job starts (defaults to current directory)
    #[arg(long)]
    cwd: Option<PathBuf>,
}

#[derive(Args)]
struct JobIdArgs {
    /// Cron job ID
    #[arg(long)]
    job_id: String,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct CreateSessionOutput {
    session_id: String,
    agent: Agent,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct DryRunOutput {
    dry_run: bool,
    session_id: Option<String>,
    agent: Agent,
    initial_prompt_provided: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct SessionsOutput<T> {
    sessions: Vec<T>,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct KillSessionOutput {
    session_id: String,
    pid: u32,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct SendPromptOutput {
    session_id: String,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct CronJob {
    job_id: String,
    cron_expression: String,
    prompt: String,
    /// `None` follows `agent` in config.toml.
    agent: Option<Agent>,
    session_id: String,
    cwd: Option<String>,
}

impl From<crate::cron::storage::CronJob> for CronJob {
    fn from(job: crate::cron::storage::CronJob) -> Self {
        Self {
            session_id: job.target_session_id(),
            job_id: job.id,
            cron_expression: job.cron,
            prompt: job.prompt,
            agent: job.agent.map(Agent::from),
            cwd: job.cwd,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct CronJobOutput {
    cron_job: CronJob,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct CronJobsOutput {
    cron_jobs: Vec<CronJob>,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct DeleteCronJobOutput {
    job_id: String,
}

fn to_value<T: Serialize>(value: &T) -> Result<Value> {
    serde_json::to_value(value).map_err(|error| other(error.to_string()))
}

fn failed(error: anyhow::Error) -> Error {
    other(format!("{error:#}"))
}

fn validate_session_id(session_id: &str) -> Result<()> {
    session_store::validate_session_id(session_id).map_err(|error| parameter(error.to_string()))
}

fn require_session(session_id: &str) -> Result<()> {
    validate_session_id(session_id)?;
    if session_store::session_exists(session_id).map_err(failed)? {
        Ok(())
    } else {
        Err(target(format!("session not found: {session_id}")))
    }
}

fn require_server() -> Result<()> {
    match crate::server::running_server_pid() {
        Some(_) => Ok(()),
        None => Err(target(
            "server is not running. start it with `cagent server start-server`",
        )),
    }
}

pub(crate) fn validate_spawn_argv(argv: &[String]) -> std::result::Result<Option<PathBuf>, String> {
    if argv.len() < 2 || argv[0] != "session" || argv[1] != "run-session" {
        return Err("only `session run-session` is allowed".to_string());
    }
    let full_argv = std::iter::once("cagent".to_string()).chain(argv.iter().cloned());
    let cli = Cli::try_parse_from(full_argv)
        .map_err(|error| format!("invalid run-session arguments: {error}"))?;
    match cli.command {
        Command::Session(SessionCommand::Run(args)) => {
            validate_session_id(&args.session_id).map_err(|e| e.to_string())?;
            args.agent.validate().map_err(|e| e.to_string())?;
            if let Some(ref cwd) = args.agent.cwd
                && !cwd.is_dir()
            {
                return Err(format!(
                    "working directory is not an existing directory: {}",
                    cwd.display()
                ));
            }
            Ok(args.agent.cwd)
        }
        _ => Err("only `session run-session` is allowed".to_string()),
    }
}

pub fn debug_requested() -> bool {
    let mut root = Cli::command();
    root.build();
    grammar::debug_requested_in(&root, std::env::args_os())
}

pub async fn main() -> i32 {
    match run().await {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("error: {error}");
            error.exit_code()
        }
    }
}

async fn run() -> Result<()> {
    let mut root = Cli::command();
    root.build();
    let argv = grammar::prepare(&root, std::env::args_os().collect())?;
    let cli = match Cli::try_parse_from(&argv) {
        Ok(cli) => cli,
        Err(error) => {
            let code = if error.use_stderr() { 252 } else { 0 };
            let _ = error.print();
            std::process::exit(code);
        }
    };
    tracing::debug!("parsed CLI command");

    let (name, value) = match cli.command {
        Command::Server(ServerCommand::RelayEvent) => {
            let config = crate::config::load().map_err(failed)?;
            crate::relaykit::run(&config.relaykit)
                .await
                .map_err(failed)?;
            return Ok(());
        }
        Command::Server(ServerCommand::Start) => {
            crate::server::run_server().await.map_err(failed)?;
            return Ok(());
        }
        Command::Session(command) => match command {
            SessionCommand::Create(args) if args.dry_run => {
                args.agent.validate()?;
                if let Some(id) = &args.session_id {
                    validate_session_id(id)?;
                }
                if args.agent.cwd.is_some() {
                    let _ = args.agent.resolve_cwd()?;
                }
                (
                    "create-session",
                    to_value(&DryRunOutput {
                        dry_run: true,
                        session_id: args.session_id,
                        agent: args.agent.agent,
                        initial_prompt_provided: args.agent.initial_prompt.is_some(),
                    })?,
                )
            }
            SessionCommand::Create(args) => {
                args.agent.validate()?;
                if let Some(id) = &args.session_id {
                    validate_session_id(id)?;
                }
                let cwd = std::path::absolute(args.agent.resolve_cwd()?)
                    .map_err(|error| other(error.to_string()))?;
                require_server()?;
                let agent = &args.agent;
                let opts = SpawnSessionOptions {
                    agent: agent.agent.to_session_agent(),
                    agent_command: agent.agent_command(),
                    claude_config_dir: agent.claude_config_dir.as_deref(),
                    initial_prompt: agent.initial_prompt.as_deref(),
                    cwd: &cwd,
                };
                let session_id = match args.session_id.as_deref() {
                    Some(session_id) => session::launch_session_with_id(session_id, &opts),
                    None => session::launch_session(&opts),
                }
                .map_err(failed)?;
                (
                    "create-session",
                    to_value(&CreateSessionOutput {
                        session_id,
                        agent: agent.agent,
                    })?,
                )
            }
            SessionCommand::Run(args) => {
                validate_session_id(&args.session_id)?;
                args.agent.validate()?;
                let cwd = args.agent.resolve_cwd()?;
                let agent = &args.agent;
                match agent.agent {
                    Agent::Claude => {
                        crate::agent::claude::run::run_server(
                            &args.session_id,
                            agent.agent_command(),
                            agent.claude_config_dir.as_deref(),
                            agent.initial_prompt.as_deref(),
                            &cwd,
                        )
                        .await
                    }
                    Agent::Acp => {
                        crate::agent::acp::run_server(
                            &args.session_id,
                            agent.agent_command(),
                            agent.initial_prompt.as_deref(),
                            &cwd,
                        )
                        .await
                    }
                    Agent::Codex => {
                        crate::agent::codex::run::run_server(
                            &args.session_id,
                            agent.agent_command(),
                            agent.initial_prompt.as_deref(),
                            &cwd,
                        )
                        .await
                    }
                }
                .map_err(failed)?;
                return Ok(());
            }
            SessionCommand::List => (
                "list-sessions",
                to_value(&SessionsOutput {
                    sessions: session_store::list_sessions().map_err(failed)?,
                })?,
            ),
            SessionCommand::Prune(args) => {
                let scope = if args.stale_only {
                    session_store::PruneScope::Stale
                } else {
                    session_store::PruneScope::All
                };
                (
                    "prune-sessions",
                    to_value(&SessionsOutput {
                        sessions: session_store::prune_sessions(scope).map_err(failed)?,
                    })?,
                )
            }
            SessionCommand::Inspect(args) => {
                validate_session_id(&args.session_id)?;
                let inspection = session_store::inspect_session(&args.session_id)
                    .map_err(failed)?
                    .ok_or_else(|| target(format!("session not found: {}", args.session_id)))?;
                ("inspect-session", to_value(&inspection)?)
            }
            SessionCommand::Kill(args) => {
                require_session(&args.session_id)?;
                if !session_store::session_dir(&args.session_id)
                    .map_err(failed)?
                    .join("meta.json")
                    .exists()
                {
                    return Err(target(format!("session not found: {}", args.session_id)));
                }
                let pid = session_store::kill_session(&args.session_id).map_err(failed)?;
                (
                    "kill-session",
                    to_value(&KillSessionOutput {
                        session_id: args.session_id,
                        pid,
                    })?,
                )
            }
            SessionCommand::Attach(args) => {
                require_session(&args.session_id)?;
                let start = if args.from_end {
                    TailStart::End
                } else {
                    TailStart::Beginning
                };
                session_fifo::attach_session(&args.session_id, start)
                    .await
                    .map_err(failed)?;
                return Ok(());
            }
            SessionCommand::SendPrompt(args) => {
                require_session(&args.session_id)?;
                session_fifo::send_prompt(&args.session_id, &args.prompt).map_err(
                    |err| match err {
                        session_fifo::SendPromptError::TargetNotRunning(msg) => target(msg),
                        session_fifo::SendPromptError::Other(err) => failed(err),
                    },
                )?;
                (
                    "send-prompt",
                    to_value(&SendPromptOutput {
                        session_id: args.session_id,
                    })?,
                )
            }
        },
        Command::CronJob(command) => match command {
            CronJobCommand::Forecast {
                horizon,
                cron_expression,
            } => {
                let candidate = cron_expression
                    .as_deref()
                    .map(crate::cron::expression::CronExpression::parse)
                    .transpose()
                    .map_err(|error| parameter(format!("invalid --cron-expression: {error}")))?;
                let jobs = crate::cron::storage::list().map_err(failed)?;
                let hours = match horizon {
                    Horizon::Day => 24,
                    Horizon::Week => 168,
                };
                let forecast =
                    crate::cron::forecast::forecast(&jobs, candidate, chrono::Local::now(), hours)
                        .map_err(failed)?;
                ("forecast", to_value(&forecast)?)
            }
            CronJobCommand::Create(args) => {
                crate::cron::expression::CronExpression::parse(&args.cron_expression)
                    .map_err(|error| parameter(format!("invalid --cron-expression: {error}")))?;
                if let Some(id) = &args.session_id {
                    validate_session_id(id)?;
                }
                // The server resolves the path later from its own directory.
                let cwd = std::path::absolute(resolve_cwd(args.cwd.as_deref())?)
                    .map_err(|error| other(error.to_string()))?;
                let job = crate::cron::storage::add(crate::cron::storage::NewCronJob {
                    cron: args.cron_expression,
                    prompt: args.prompt,
                    agent: args.agent.map(Agent::to_session_agent),
                    session_id: args.session_id,
                    cwd: Some(cwd.to_string_lossy().into_owned()),
                })
                .map_err(failed)?;
                (
                    "create-cron-job",
                    to_value(&CronJobOutput {
                        cron_job: job.into(),
                    })?,
                )
            }
            CronJobCommand::List => {
                let cron_jobs = crate::cron::storage::list()
                    .map_err(failed)?
                    .into_iter()
                    .map(CronJob::from)
                    .collect();
                ("list-cron-jobs", to_value(&CronJobsOutput { cron_jobs })?)
            }
            CronJobCommand::Delete(args) => {
                crate::cron::storage::remove(&args.job_id).map_err(|error| {
                    if error.is::<crate::cron::storage::JobNotFound>() {
                        target(format!("cron job not found: {}", args.job_id))
                    } else {
                        failed(error)
                    }
                })?;
                (
                    "delete-cron-job",
                    to_value(&DeleteCronJobOutput {
                        job_id: args.job_id,
                    })?,
                )
            }
        },
    };
    print!(
        "{}",
        output::render(
            &grammar::pascal_case(name),
            Response { value, text: None },
            cli.output
        )?
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(args).expect("parse")
    }

    #[test]
    fn parser_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parses_start_server() {
        let cli = parse(&["cagent", "server", "start-server"]);
        assert!(matches!(cli.command, Command::Server(ServerCommand::Start)));
    }

    #[test]
    fn parses_send_prompt() {
        let cli = parse(&[
            "cagent",
            "session",
            "send-prompt",
            "--session-id",
            "-100123:0",
            "--prompt",
            "hello",
        ]);
        match cli.command {
            Command::Session(SessionCommand::SendPrompt(args)) => {
                assert_eq!(args.session_id, "-100123:0");
                assert_eq!(args.prompt, "hello");
            }
            _ => panic!("unexpected command"),
        }
    }

    #[test]
    fn parses_run_session_as_spawned_by_the_server() {
        let cli = parse(&[
            "cagent",
            "session",
            "run-session",
            "--agent",
            "codex",
            "--session-id",
            "1234abcd",
            "--agent-command",
            "codex",
            "--cwd",
            "/tmp",
            "--initial-prompt",
            "hi",
        ]);
        match cli.command {
            Command::Session(SessionCommand::Run(args)) => {
                assert!(args.agent.agent == Agent::Codex);
                assert_eq!(args.session_id, "1234abcd");
                assert_eq!(args.agent.agent_command(), "codex");
                assert_eq!(
                    args.agent.cwd.as_deref(),
                    Some(std::path::Path::new("/tmp"))
                );
                assert_eq!(args.agent.initial_prompt.as_deref(), Some("hi"));
            }
            _ => panic!("unexpected command"),
        }
    }

    #[test]
    fn agent_command_defaults_to_the_agent_name() {
        let cli = parse(&["cagent", "session", "create-session", "--agent", "claude"]);
        match cli.command {
            Command::Session(SessionCommand::Create(args)) => {
                assert_eq!(args.agent.agent_command(), "claude");
                assert!(args.session_id.is_none());
            }
            _ => panic!("unexpected command"),
        }
    }

    #[test]
    fn codex_rejects_claude_config_dir() {
        let cli = parse(&[
            "cagent",
            "session",
            "create-session",
            "--agent",
            "codex",
            "--claude-config-dir",
            "/tmp/x",
        ]);
        match cli.command {
            Command::Session(SessionCommand::Create(args)) => {
                assert_eq!(args.agent.validate().unwrap_err().exit_code(), 252);
            }
            _ => panic!("unexpected command"),
        }
    }

    #[test]
    fn initial_prompt_accepts_hyphen_leading_values() {
        let cli = parse(&[
            "cagent",
            "session",
            "create-session",
            "--agent",
            "claude",
            "--initial-prompt",
            "- list tasks and --flags",
            "--dry-run",
        ]);
        match cli.command {
            Command::Session(SessionCommand::Create(args)) => {
                assert_eq!(
                    args.agent.initial_prompt.as_deref(),
                    Some("- list tasks and --flags")
                );
            }
            _ => panic!("unexpected command"),
        }
    }
}
