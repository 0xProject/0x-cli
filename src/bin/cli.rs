use clap::Parser;
use std::io::IsTerminal;
use std::time::Instant;
use zero_x_cli::cli::{Cli, Commands, ConfigAction, SkillAction};
use zero_x_cli::output::envelope::Metadata;
use zero_x_cli::output::OutputHandler;
use zero_x_cli::telemetry::{self, CommandEvent};
use zero_x_cli::{cli::OutputFormat, commands, error, GlobalOpts};

#[tokio::main]
async fn main() {
    let cli = Cli::parse();

    init_tracing(cli.verbose);

    let format = OutputFormat::detect(cli.output);
    let color = !cli.no_color
        && std::env::var("NO_COLOR").is_err()
        && std::io::stdout().is_terminal()
        && matches!(format, OutputFormat::Human);

    let output = OutputHandler::new(format, color, cli.quiet);
    let global = GlobalOpts::from(&cli);

    // Set up telemetry before running the command so its background flush of
    // any queued events overlaps the command's own network work. `None` (and
    // a no-op) whenever telemetry is disabled or no key is compiled in.
    let telemetry = telemetry::init();

    let started = Instant::now();
    let result = run_command(&cli, &output, &global).await;
    let duration = started.elapsed();

    // Capture the stable error code before `output.error` borrows the error.
    let error_code = result.as_ref().err().map(|err| err.code().as_str());
    let exit_code = match &result {
        Ok(code) => *code,
        Err(err) => output.error(cli.command.name(), err, Metadata::default()),
    };

    if let Some(telemetry) = telemetry {
        let event = CommandEvent::from_cli(&cli, exit_code, error_code, duration, format);
        telemetry.record(event).await;
    }

    std::process::exit(exit_code);
}

fn init_tracing(verbose: bool) {
    use tracing_subscriber::{fmt, EnvFilter};

    // Honor RUST_LOG when set; otherwise default to "warn" (or "debug" with --verbose).
    // CLI logs go to stderr so they don't pollute the JSON envelope on stdout.
    let default_level = if verbose { "debug" } else { "warn" };
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_level));
    let _ = fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_target(false)
        .try_init();
}

async fn run_command(
    cli: &Cli,
    output: &OutputHandler,
    global: &GlobalOpts,
) -> Result<i32, Box<error::CliError>> {
    match &cli.command {
        Commands::Config { action } => match action {
            ConfigAction::Init { browser } => commands::config_cmd::run_init(output, *browser),
            ConfigAction::Set {
                key,
                value,
                plaintext,
            } => commands::config_cmd::run_set(key, value, *plaintext, output),
            ConfigAction::Get { key } => commands::config_cmd::run_get(key, output),
            ConfigAction::Unset { key } => commands::config_cmd::run_unset(key, output),
            ConfigAction::Use { name } => commands::config_cmd::run_use(name, output),
            ConfigAction::Show => commands::config_cmd::run_show(output),
            ConfigAction::Path => commands::config_cmd::run_path(output),
        },
        Commands::Price(args) => commands::price::run(args, output, global).await,
        Commands::Swap(args) => commands::swap::run(args, output, global).await,
        Commands::CrossChain(args) => commands::cross_chain::run(args, output, global).await,
        Commands::Status(args) => commands::status::run(args, output, global).await,
        Commands::Chains => commands::chains::run(output),
        Commands::Completions { shell } => {
            let mut cmd = <Cli as clap::CommandFactory>::command();
            clap_complete::generate(*shell, &mut cmd, "0x", &mut std::io::stdout());
            Ok(0)
        }
        Commands::Skill { action } => match action {
            SkillAction::Print { topic } => commands::skill::run_print(*topic),
            SkillAction::Install { dir } => commands::skill::run_install(dir.as_deref()),
        },
    }
    .map_err(Box::new)
}
