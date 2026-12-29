use anyhow::Result;
use clap::Parser;
use skipper::{
    auth,
    backend::Backend,
    eprintln,
    options::{Options, Subcommand},
    println,
    protocol::{self, Trace},
};
use std::{io::IsTerminal, process::ExitCode};

async fn run(mut opts: Options) -> Result<()> {
    opts.load_session_config()?;
    opts.validate()?;
    if let Some(Subcommand::Mcp) = opts.command {
        return skipper::mcp::serve(opts).await;
    }
    if opts.demo {
        return skipper::demo::run(&opts).await;
    }
    if opts.print_context {
        let backend = Backend::open(&opts).await?;
        let session = backend
            .screen
            .prepare_session(&opts, &backend.capture)
            .await?;
        println!("{}", session["context"].as_str().unwrap_or_default());
        return Ok(());
    }
    opts.accounts = auth::Accounts::load(opts.account.as_deref(), opts.login)?;
    if opts.login {
        return auth::login_for(&opts.accounts).await;
    }
    if opts.probe {
        return protocol::probe_for(&opts.accounts).await;
    }
    if opts.reset_task_memory {
        if protocol::reset_task_memory(&opts).await? {
            println!("Removed local task memory for the selected account.");
        } else {
            println!("No local task memory for the selected account.");
        }
        return Ok(());
    }
    if opts.planner_prepare {
        let trace = Trace::open(opts.trace.as_deref())?;
        println!(
            "{}",
            skipper::session::prepare_planner(&opts, &trace).await?
        );
        return Ok(());
    }
    if opts.bar {
        return skipper::panel::run(opts).await;
    }
    if opts.wake_word_enabled() {
        let tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
        auth::ensure_cli_auth(&opts.accounts, tty).await?;
        return skipper::wake::run_headless(opts).await;
    }
    let trace = Trace::open(opts.trace.as_deref())?;
    let backend = Backend::open(&opts).await?;
    skipper::native::run(&opts, backend, trace).await
}

#[tokio::main(worker_threads = 3)]
async fn main() -> ExitCode {
    let mut opts = Options::parse();
    if std::env::args_os().len() == 1 {
        opts.bar = true;
    }
    if opts.bar {
        skipper::output::enable_bar_mode();
    }
    if opts.command.is_some() {
        skipper::output::reserve_stdout();
    }
    match run(opts).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("skipper: {e:#}");
            ExitCode::FAILURE
        }
    }
}
