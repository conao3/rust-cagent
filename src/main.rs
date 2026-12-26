mod agent;
mod cli;
mod config;
mod config_dir;
mod cron;
#[cfg(test)]
mod proof_vectors;
mod relaykit;
mod server;
mod session;
mod state_dir;
mod state_file;
mod telegram;
#[cfg(test)]
mod test_support;

#[tokio::main]
async fn main() {
    let filter = if cli::debug_requested() {
        tracing_subscriber::EnvFilter::new("debug")
    } else {
        tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into())
    }
    // Teloxide's dispatcher can include the raw update in its own error logs.
    // cagent installs categorized handlers instead.
    .add_directive("teloxide::dispatching::dispatcher=off".parse().unwrap());
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();

    std::process::exit(cli::main().await);
}
