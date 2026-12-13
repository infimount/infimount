use infimount_hosted::{config::HostedConfig, error::HostedError};
use std::path::PathBuf;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .json()
        .with_env_filter("infimount_hosted=info")
        .with_writer(std::io::stderr)
        .init();
    if let Err(error) = run().await {
        eprintln!("{error}");
        std::process::exit(2);
    }
}

async fn run() -> Result<(), HostedError> {
    let mut args = std::env::args().skip(1);
    let command = args.next().ok_or(HostedError::Config(
        "usage: infimount-hosted <check|serve|init-state|migrate-state> [--config FILE]",
    ))?;
    if !matches!(
        command.as_str(),
        "check" | "serve" | "init-state" | "migrate-state"
    ) {
        return Err(HostedError::Config(
            "expected check, serve, init-state or migrate-state command",
        ));
    }
    let path = match args.next().as_deref() {
        Some("--config") => PathBuf::from(
            args.next()
                .ok_or(HostedError::Config("--config requires a path"))?,
        ),
        None => PathBuf::from(std::env::var_os("INFIMOUNT_HOSTED_CONFIG").ok_or(
            HostedError::Config("an explicit configuration file is required"),
        )?),
        Some(_) => return Err(HostedError::Config("unexpected command argument")),
    };
    if args.next().is_some() {
        return Err(HostedError::Config("unexpected command argument"));
    }
    let config = HostedConfig::from_file(&path)?;
    if command == "check" {
        println!("Hosted configuration validated. No listener started.");
        return Ok(());
    }
    if command == "migrate-state" {
        if config.replication.is_some() {
            return Err(HostedError::Config("migrate-state preserves the standalone transfer protocol, not replicated workspace state"));
        }
        if config.state.is_sqlite() {
            infimount_hosted::state::migrate_to_sqlite(&config).await?;
            println!("Hosted state migrated to SQLite. No listener started.");
        } else {
            infimount_hosted::state::migrate_to_postgres(&config).await?;
            println!("Hosted state migrated to PostgreSQL. No listener started.");
        }
        return Ok(());
    }
    if command == "init-state" {
        let storage = infimount_hosted::storage::StoragePlane::new(std::sync::Arc::new(config))?;
        storage.initialize_replicated_state().await?;
        println!("Replicated workspace state initialized. No listener started.");
        return Ok(());
    }
    infimount_hosted::transport::serve(config).await
}
