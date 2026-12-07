use anyhow::Result;
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use color_print::cstr;
use std::path::PathBuf;

mod commands;
pub mod identifier;
mod output;
#[cfg(feature = "tui")]
mod tui;

const STYLES: clap::builder::Styles = clap::builder::Styles::styled()
    .header(clap::builder::styling::AnsiColor::Green.on_default().bold())
    .usage(clap::builder::styling::AnsiColor::Green.on_default().bold())
    .literal(clap::builder::styling::AnsiColor::Cyan.on_default().bold())
    .placeholder(clap::builder::styling::AnsiColor::Cyan.on_default());

/// Parse `--jobs`: a positive integer (0 would deadlock every operation).
fn parse_jobs(s: &str) -> Result<usize, String> {
    let n: usize = s.parse().map_err(|_| format!("`{s}` is not a number"))?;
    if n == 0 {
        return Err("must be at least 1 (omit --jobs for the default)".to_string());
    }
    Ok(n)
}

#[derive(Parser)]
#[command(
    name = "ia-cli",
    version,
    about = "Internet Archive command-line tool",
    long_about = "A command-line tool for interacting with the Internet Archive (archive.org).\n\
        Upload and download files, search for items, view and edit metadata, and list file contents.",
    styles = STYLES,
    after_long_help = cstr!(
        "<bold><underline>Examples:</underline></bold>\n\
         \n  <dim># Download all files from an item</dim>\n  <bold>$ ia download nasa</bold>\
         \n\n  <dim># Search for items in a collection</dim>\n  <bold>$ ia search \"collection:nasa\"</bold>\
         \n\n  <dim># View metadata for an item</dim>\n  <bold>$ ia metadata nasa</bold>\n"
    ),
)]
struct Cli {
    /// Path to configuration file
    #[arg(
        short = 'c',
        long = "config-file",
        global = true,
        help_heading = "Global Options"
    )]
    config: Option<PathBuf>,

    /// Enable logging
    #[arg(short = 'l', long, global = true, help_heading = "Global Options")]
    log: bool,

    /// Increase output verbosity (-v, -vv, -vvv)
    #[arg(
        short = 'v',
        long,
        global = true,
        action = clap::ArgAction::Count,
        help_heading = "Global Options",
    )]
    verbose: u8,

    /// Allow insecure (HTTP) connections
    #[arg(short = 'i', long, global = true, help_heading = "Global Options")]
    insecure: bool,

    /// Host to connect to
    ///
    /// Every request to the archive.org API uses it, from `ia config login`,
    /// `check` and `whoami` too. `ia search fts` sends to this host, except
    /// that `archive.org` uses `be-api.us.archive.org`.
    #[arg(short = 'H', long, global = true, help_heading = "Global Options")]
    host: Option<String>,

    /// Custom string to append to the default User-Agent
    #[arg(long, global = true, help_heading = "Global Options")]
    user_agent_suffix: Option<String>,

    /// Write operation results to a JSONL log file
    ///
    /// A rerun with the same --joblog skips what it records as done:
    /// finished files for upload, accepted tasks for tasks submit, finished
    /// items for every other command that takes it.
    #[arg(long, global = true, help_heading = "Global Options")]
    joblog: Option<PathBuf>,

    /// Ignore the joblog's record of finished work and process every file
    /// or item again
    #[arg(long, global = true, help_heading = "Global Options")]
    no_resume: bool,

    /// Concurrent operations (default 8; metadata export adapts to the server when omitted, metadata modify and account use 2)
    #[arg(short = 'j', long, global = true, help_heading = "Global Options", value_parser = parse_jobs)]
    jobs: Option<usize>,

    /// Suppress output (repeat for more quiet: -q summary only, -qq silent)
    #[arg(short = 'q', long, global = true, action = clap::ArgAction::Count, help_heading = "Global Options")]
    quiet: u8,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    // No doc comment here: clap would turn it into `about` and clear the
    // `long_about` set on AccountArgs. Both live on the struct.
    #[command(visible_alias = "ac")]
    Account(commands::account::AccountArgs),
    // No doc comment here: clap would turn it into `about` and clear the
    // `long_about` set on AiArgs. Both live on the struct.
    #[cfg(feature = "alpha")]
    Ai(commands::ai::AiArgs),
    // No doc comment here: clap would turn it into `about` and clear the
    // `long_about` set on CollectionArgs. Both live on the struct.
    #[command(visible_alias = "col")]
    Collection(commands::collection::CollectionArgs),
    // No doc comment here: clap would turn it into `about` and clear the
    // `long_about` set on DownloadArgs. Both live on the struct.
    #[command(visible_alias = "do")]
    Download(commands::download::DownloadArgs),
    // No doc comment here: clap would turn it into `about` and clear the
    // `long_about` set on ListArgs. Both live on the struct.
    #[command(visible_alias = "ls")]
    List(commands::list::ListArgs),
    // No doc comment here: clap would turn it into `about` and clear the
    // `long_about` set on MetadataArgs. Both live on the struct.
    #[command(visible_alias = "md")]
    Metadata(commands::metadata::MetadataArgs),
    // No doc comment here: clap would turn it into `about` and clear the
    // `long_about` set on SearchArgs. Both live on the struct.
    #[command(visible_alias = "se")]
    Search(commands::search::SearchArgs),
    // No doc comment here: clap would turn it into `about` and clear the
    // `long_about` set on SpeedtestArgs. Both live on the struct.
    Speedtest(commands::speedtest::SpeedtestArgs),
    // No doc comment here: clap would turn it into `about` and clear the
    // `long_about` set on StatusArgs. Both live on the struct.
    Status(commands::status::StatusArgs),
    // No doc comment here: clap would turn it into `about` and clear the
    // `long_about` set on TasksArgs. Both live on the struct.
    #[command(visible_alias = "ta")]
    Tasks(commands::tasks::TasksArgs),
    // No doc comment here: clap would turn it into `about` and clear the
    // `long_about` set on UploadArgs. Both live on the struct.
    #[command(visible_alias = "up")]
    Upload(commands::upload::UploadArgs),
    // No doc comment here: clap would turn it into `about` and clear the
    // `long_about` set on VerifyArgs. Both live on the struct.
    #[command(visible_alias = "ve")]
    Verify(commands::verify::VerifyArgs),
    // No doc comment here: clap would turn it into `about` and clear the
    // `long_about` set on CompletionsArgs. Both live on the struct.
    Completions(commands::completions::CompletionsArgs),

    // No doc comment here: clap would turn it into `about` and clear the
    // `long_about` set on ManArgs. Both live on the struct.
    Man(commands::man::ManArgs),
    // No doc comment here: clap would turn it into `about` and clear the
    // `long_about` set on ConfigArgs. Both live on the struct.
    #[command(visible_alias = "co")]
    Config(commands::config::ConfigArgs),
    // No doc comment here: clap would turn it into `about` and clear the
    // `long_about` set on UpdateArgs. Both live on the struct.
    Update(commands::update::UpdateArgs),
}

/// What `-j` means for `ia download`, in its help only: the other commands
/// keep the global text.
const DOWNLOAD_JOBS_HELP: &str = "Files downloaded at once across all servers (default 8). \
     Any one server gets at most 6 connections, so files on the same server may wait.";

/// The program's name as clap shows it in usage lines: the file name it was
/// run as (`ia`, `ia-cli`), else `ia-cli`.
fn bin_name() -> String {
    std::env::args_os()
        .next()
        .and_then(|a| {
            std::path::Path::new(&a)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "ia-cli".to_string())
}

/// Usage lines clap cannot derive, for commands whose bare form and
/// subcommand form take different arguments before the subcommand name
/// (#155, #199). Built here rather than in `override_usage` attributes so
/// they name the program as it was run, as clap's own usage lines do.
fn usage_lines(bin: &str) -> [(&'static str, String); 4] {
    // Continuation lines line up under the first, after "Usage: ".
    let pad = "\n       ";
    [
        (
            "search",
            format!(
                "{bin} search [OPTIONS] <QUERY>{pad}\
                 {bin} search [OPTIONS] <COMMAND> <QUERY> [OPTIONS]"
            ),
        ),
        (
            "upload",
            format!(
                "{bin} upload [OPTIONS] <IDENTIFIER> <FILES>...{pad}\
                 {bin} upload [OPTIONS] --spreadsheet <FILE>{pad}\
                 {bin} upload <COMMAND> [OPTIONS]"
            ),
        ),
        (
            "tasks",
            format!(
                "{bin} tasks [OPTIONS] [IDENTIFIER]{pad}\
                 {bin} tasks <COMMAND> [OPTIONS]"
            ),
        ),
        (
            "metadata",
            format!(
                "{bin} metadata [OPTIONS] [--] [IDENTIFIERS]...{pad}\
                 {bin} metadata <COMMAND> [OPTIONS]"
            ),
        ),
    ]
}

/// The CLI's clap command, derived from its argument struct, with `ia download`'s own help for `-j`.
///
/// A global argument has one help text, copied to every subcommand when the
/// command is built, except one that already has an argument of that id.
/// So `download` gets its own copy of `-j`, the global one with download's
/// help, before the build; a value given after `download` still reaches
/// `Cli::jobs`, as for any global.
pub fn command() -> clap::Command {
    command_named(&bin_name())
}

/// [`command`], with the usage lines of its own (see `usage_lines`) naming
/// the program `bin`. `ia man` builds its pages from this with the page
/// name, so they do not depend on the file name the binary was run as.
pub fn command_named(bin: &str) -> clap::Command {
    let mut cmd = Cli::command();
    for (sub, usage) in usage_lines(bin) {
        cmd = cmd.mut_subcommand(sub, |c| c.override_usage(usage));
    }
    let jobs = cmd
        .get_arguments()
        .find(|a| a.get_id() == "jobs")
        .cloned()
        .map(|a| a.help(DOWNLOAD_JOBS_HELP).long_help(DOWNLOAD_JOBS_HELP));
    match jobs {
        Some(jobs) => cmd.mut_subcommand("download", |download| download.arg(jobs)),
        None => cmd,
    }
}

/// Derive the list of global flags that consume the next argv element as a value
/// directly from clap's parser. This keeps the compound-args pre-scanner in sync
/// with Cli's actual global options — no hardcoded list to maintain.
fn value_taking_global_flags() -> Vec<String> {
    Cli::command()
        .get_arguments()
        .filter(|a| a.is_global_set() && a.get_action().takes_values())
        .flat_map(|a| {
            let mut flags = Vec::new();
            if let Some(l) = a.get_long() {
                flags.push(format!("--{l}"));
            }
            if let Some(s) = a.get_short() {
                flags.push(format!("-{s}"));
            }
            flags
        })
        .collect()
}

/// Restore the default `SIGPIPE` disposition.
///
/// Rust ignores `SIGPIPE` by default, which turns a closed downstream pipe
/// (e.g. `ia metadata export ... | head`) into an I/O error that `println!`
/// then panics on ("failed printing to stdout: Broken pipe"). Resetting to
/// `SIG_DFL` lets the process terminate quietly on `SIGPIPE` like a
/// conventional Unix CLI.
#[cfg(unix)]
fn reset_sigpipe() {
    // SAFETY: called once at startup before any output is written; installing
    // the default handler for SIGPIPE has no memory-safety implications.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

#[cfg(not(unix))]
fn reset_sigpipe() {}

/// Options given before a subcommand name: use the ones the subcommand
/// takes, refuse the rest, before any configuration is read or request
/// made (#199). `ia search` does the same in its `run`.
fn fold_options_before_subcommand(
    cli: &mut Cli,
    matches: &clap::ArgMatches,
    compound_continuations: &Option<commands::metadata::CompoundFromArgv>,
    raw_args: &[String],
) -> Result<()> {
    if let Some((_, sub)) = matches.subcommand() {
        match &mut cli.command {
            Commands::Update(args) => commands::update::fold_before_subcommand(args, sub)?,
            Commands::Upload(args) => commands::upload::fold_before_subcommand(args, sub)?,
            Commands::Tasks(args) => commands::tasks::fold_before_subcommand(args, sub)?,
            Commands::Metadata(args) => {
                // Words after a bare `--` are identifiers whatever they say.
                let parsed = match compound_continuations {
                    Some(split) => &split.filtered_argv,
                    None => raw_args,
                };
                let after_double_dash = parsed
                    .iter()
                    .position(|a| a == "--")
                    .map_or(0, |i| parsed.len() - i - 1);
                commands::metadata::fold_before_subcommand(args, sub, after_double_dash)?
            }
            _ => {}
        }
    }
    Ok(())
}

/// The production host, whose full-text search API is served from
/// [`PRODUCTION_FTS_HOST`] rather than from the host itself.
const PRODUCTION_HOST: &str = "archive.org";

/// Host of the full-text search API for [`PRODUCTION_HOST`].
const PRODUCTION_FTS_HOST: &str = "be-api.us.archive.org";

/// Full-text search host for a host given with `-H/--host`: `archive.org`
/// keeps its service host, any other host serves the API itself.
fn fts_host_for(host: &str) -> String {
    if host == PRODUCTION_HOST {
        PRODUCTION_FTS_HOST.to_string()
    } else {
        host.to_string()
    }
}

/// Whether a configured host string (`name` or `name:port`) names a
/// loopback address: `localhost`, `127.0.0.1` or `[::1]`, any port.
fn is_loopback_host(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    let authority = host.split('/').next().unwrap_or_default();
    if let Some(rest) = authority.strip_prefix("[::1]") {
        return rest.is_empty() || rest.starts_with(':');
    }
    let name = authority.split(':').next().unwrap_or_default();
    matches!(name, "localhost" | "127.0.0.1")
}

/// Apply the global command-line options that override the config file:
/// `--insecure`, `-H/--host` (which also sets the full-text search host,
/// see [`fts_host_for`]) and `--user-agent-suffix`.
fn apply_global_overrides(
    config: &mut ia_core::IaConfig,
    insecure: bool,
    host: Option<&str>,
    user_agent_suffix: Option<&str>,
) {
    if insecure {
        config.general.secure = false;
    }
    if let Some(host) = host {
        config.general.host = host.to_string();
        config.general.fts_host = Some(fts_host_for(host));
    }
    if let Some(suffix) = user_agent_suffix {
        config.general.user_agent_suffix = Some(suffix.to_string());
    }
}

/// Run the CLI: parse argv, load config, and dispatch to the chosen command.
///
/// This is the whole program. `main` is a thin wrapper so the CLI can also be
/// driven in-process — integration tests can call this instead of spawning the
/// binary, which is faster and yields real backtraces.
///
/// Restores the default `SIGPIPE` disposition as its first act, so piping
/// output into a command that exits early terminates quietly instead of
/// panicking.
pub async fn run() -> Result<()> {
    reset_sigpipe();

    // Pre-scan argv for compound metadata operations (+ separator)
    // before clap parsing, since clap would choke on bare + tokens.
    let raw_args: Vec<String> = std::env::args().collect();
    let value_flags = value_taking_global_flags();
    let compound_continuations =
        commands::metadata::extract_compound_from_argv(&raw_args, &value_flags)?;
    let (matches, mut cli) = if let Some(ref split) = compound_continuations {
        let matches = command().try_get_matches_from(&split.filtered_argv)?;
        let cli = Cli::from_arg_matches(&matches)?;
        (matches, cli)
    } else {
        let matches = command().get_matches();
        let cli =
            Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.format(&mut command()).exit());
        (matches, cli)
    };

    fold_options_before_subcommand(&mut cli, &matches, &compound_continuations, &raw_args)?;

    // Handle commands that don't need IA config/client
    match cli.command {
        Commands::Completions(args) => {
            let mut cmd = command();
            return commands::completions::run(args, &mut cmd);
        }
        Commands::Man(args) => {
            return commands::man::run(args, command_named);
        }
        Commands::Update(args) => {
            return commands::update::run(args).await;
        }
        Commands::Config(args) => {
            // Config command handles its own config/client creation
            // because some subcommands (login) don't require existing credentials
            let is_login = matches!(args.command, commands::config::ConfigCommand::Login(_));
            let config = if let Some(path) = &cli.config {
                if path.exists() {
                    ia_core::IaConfig::load_from_file(path)?
                } else if is_login {
                    // login creates the config file — use defaults if it doesn't exist yet
                    ia_core::IaConfig::default()
                } else {
                    ia_core::IaConfig::load_from_file(path)?
                }
            } else {
                ia_core::IaConfig::load()?
            };
            // The subcommands that send requests honour the global
            // overrides; `show` and the `print-*` subcommands print the
            // file's values.
            let mut config = config;
            if is_login && cli.insecure {
                let host = cli.host.as_deref().unwrap_or(&config.general.host);
                if !is_loopback_host(host) {
                    anyhow::bail!(
                        "ia config login sends the password only over https, except to a \
                         loopback host (localhost, 127.0.0.1, [::1]); --insecure refused for host {host}"
                    );
                }
            }
            if matches!(
                args.command,
                commands::config::ConfigCommand::Login(_)
                    | commands::config::ConfigCommand::Check(_)
                    | commands::config::ConfigCommand::Whoami(_)
            ) {
                apply_global_overrides(
                    &mut config,
                    cli.insecure,
                    cli.host.as_deref(),
                    cli.user_agent_suffix.as_deref(),
                );
            }
            return commands::config::run(args, config, cli.config.clone(), cli.quiet).await;
        }
        _ => {}
    }

    // Initialize logging
    // Suppress tracing output during dashboard mode to prevent stderr writes
    // from interfering with the raw-mode TUI (causes diagonal scrolling text).
    let dashboard_active = matches!(&cli.command, Commands::Download(ref args) if args.dashboard)
        || matches!(&cli.command, Commands::Upload(ref args) if args.dashboard);
    let log_level = if dashboard_active {
        "off"
    } else {
        match cli.verbose {
            0 if cli.log => "info",
            0 => "warn",
            1 => "info",
            2 => "debug",
            _ => "trace",
        }
    };

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(log_level)),
        )
        .with_target(false)
        .with_writer(std::io::stderr)
        .init();

    // Load config
    let mut config = if let Some(path) = &cli.config {
        ia_core::IaConfig::load_from_file(path)?
    } else {
        ia_core::IaConfig::load()?
    };

    apply_global_overrides(
        &mut config,
        cli.insecure,
        cli.host.as_deref(),
        cli.user_agent_suffix.as_deref(),
    );

    let client = ia_core::IaClient::from_config_with_verbosity(config, cli.verbose)?;

    // Default for commands that don't support adaptive concurrency.
    let jobs = cli.jobs.unwrap_or(8);

    match cli.command {
        Commands::Account(args) => {
            commands::account::run(
                &client,
                args,
                cli.quiet,
                cli.jobs,
                cli.joblog,
                cli.no_resume,
            )
            .await?
        }
        #[cfg(feature = "alpha")]
        Commands::Ai(args) => {
            commands::ai::run(&client, args, cli.quiet, jobs, cli.joblog, cli.no_resume).await?
        }
        Commands::Collection(args) => {
            commands::collection::run(&client, args, cli.quiet, jobs, cli.joblog, cli.no_resume)
                .await?
        }
        Commands::Download(args) => {
            commands::download::run(&client, args, cli.quiet, jobs, cli.joblog, cli.no_resume)
                .await?
        }
        Commands::List(args) => commands::list::run(&client, args, cli.quiet).await?,
        Commands::Metadata(args) => {
            let conts = compound_continuations.map(|c| c.continuations);
            commands::metadata::run(
                &client,
                args,
                conts,
                cli.quiet,
                cli.jobs, // pass Option<usize> for adaptive support
                cli.joblog.clone(),
                cli.no_resume,
            )
            .await?
        }
        Commands::Search(args) => commands::search::run(&client, args, cli.quiet).await?,
        Commands::Speedtest(args) => commands::speedtest::run(&client, args, cli.quiet).await?,
        Commands::Status(args) => commands::status::run(args, cli.quiet).await?,
        Commands::Tasks(args) => {
            commands::tasks::run(&client, args, cli.quiet, jobs, cli.joblog, cli.no_resume).await?
        }
        Commands::Upload(args) => {
            commands::upload::run(&client, args, cli.quiet, jobs, cli.joblog, cli.no_resume).await?
        }
        Commands::Verify(args) => commands::verify::run(&client, args, cli.quiet, jobs).await?,
        Commands::Completions(_) => unreachable!("handled above"),
        Commands::Man(_) => unreachable!("handled above"),
        Commands::Config(_) => unreachable!("handled above"),
        Commands::Update(_) => unreachable!("handled above"),
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_loopback_host_accepts_only_loopback_names() {
        for host in [
            "localhost",
            "127.0.0.1",
            "127.0.0.1:8080",
            "[::1]",
            "[::1]:80",
            "LOCALHOST:1",
        ] {
            assert!(is_loopback_host(host), "{host}");
        }
        for host in [
            "archive.org",
            "localhost.example",
            "127.0.0.1.example",
            "[::1]x",
            "[::2]:80",
        ] {
            assert!(!is_loopback_host(host), "{host}");
        }
    }

    #[test]
    fn fts_host_for_maps_only_the_production_host() {
        assert_eq!(fts_host_for("archive.org"), "be-api.us.archive.org");
        assert_eq!(fts_host_for("www-dev.archive.org"), "www-dev.archive.org");
        assert_eq!(fts_host_for("127.0.0.1:8080"), "127.0.0.1:8080");
    }

    fn jobs_of(argv: &[&str]) -> Result<Option<usize>, clap::Error> {
        let matches = command().try_get_matches_from(argv)?;
        Ok(Cli::from_arg_matches(&matches)?.jobs)
    }

    #[test]
    fn download_jobs_reach_the_global_value_wherever_given() {
        assert_eq!(
            jobs_of(&["ia", "download", "-j", "3", "x"]).unwrap(),
            Some(3)
        );
        assert_eq!(
            jobs_of(&["ia", "-j", "3", "download", "x"]).unwrap(),
            Some(3)
        );
        assert_eq!(
            jobs_of(&["ia", "download", "x", "--jobs", "5"]).unwrap(),
            Some(5)
        );
        assert_eq!(jobs_of(&["ia", "download", "x"]).unwrap(), None);
        assert_eq!(
            jobs_of(&["ia", "upload", "x", "f", "-j", "2"]).unwrap(),
            Some(2)
        );
        assert!(jobs_of(&["ia", "download", "-j", "0", "x"]).is_err());
    }

    #[test]
    fn only_download_has_its_own_jobs_help() {
        let cmd = command();
        let help_of = |sub: &str| {
            cmd.find_subcommand(sub)
                .and_then(|c| c.get_arguments().find(|a| a.get_id() == "jobs"))
                .and_then(|a| a.get_help())
                .map(ToString::to_string)
        };
        assert_eq!(help_of("download").as_deref(), Some(DOWNLOAD_JOBS_HELP));
        assert_eq!(help_of("upload"), None, "global, copied in at build");
        let mut built = command();
        built.build();
        let upload_help = built
            .find_subcommand("upload")
            .and_then(|c| c.get_arguments().find(|a| a.get_id() == "jobs"))
            .and_then(|a| a.get_help())
            .map(ToString::to_string)
            .unwrap_or_default();
        assert!(
            upload_help.starts_with("Concurrent operations"),
            "{upload_help}"
        );
        command().debug_assert();
    }

    /// Split one example line into words, honouring single and double quotes.
    /// An unquoted `|`, `&&` or `>` comes back as a word of its own.
    fn example_words(line: &str) -> Vec<String> {
        let mut words = Vec::new();
        let mut cur = String::new();
        let mut in_word = false;
        let mut quote: Option<char> = None;
        for c in line.chars() {
            match quote {
                Some(q) if c == q => quote = None,
                Some(_) => cur.push(c),
                None if c == '\'' || c == '"' => {
                    quote = Some(c);
                    in_word = true;
                }
                None if c.is_whitespace() => {
                    if in_word {
                        words.push(std::mem::take(&mut cur));
                        in_word = false;
                    }
                }
                None => {
                    cur.push(c);
                    in_word = true;
                }
            }
        }
        if in_word {
            words.push(cur);
        }
        words
    }

    /// The text of every example-bearing help field of every command, hidden
    /// ones included: `after_long_help`, `long_about` and `after_help`.
    fn help_texts(cmd: &clap::Command, out: &mut Vec<(String, String)>) {
        let name = cmd.get_name().to_string();
        if let Some(t) = cmd.get_after_long_help() {
            out.push((name.clone(), t.to_string()));
        }
        if let Some(t) = cmd.get_long_about() {
            out.push((name.clone(), t.to_string()));
        }
        if let Some(t) = cmd.get_after_help() {
            // One long line of prose ending in `: ia ...`; keep the command.
            let t = t.to_string();
            if let Some((_, example)) = t.rsplit_once(": ia ") {
                out.push((name.clone(), format!("ia {example}")));
            }
        }
        for sub in cmd.get_subcommands() {
            help_texts(sub, out);
        }
    }

    /// Every `ia ...` example in every command's help (`$ ia ...` or a bare
    /// `ia ...` line, in `after_long_help`, `long_about` and `after_help`;
    /// hidden commands too) is accepted the way `run` accepts it: the
    /// compound `+` split, the argument parser, then the refusal of options
    /// given before a subcommand name. Each side of a pipe is checked;
    /// redirects are dropped.
    ///
    /// This stops at what `run` decides before it reads configuration or
    /// sends a request. A check made later, while the command runs, is not
    /// covered: for instance `ia tasks --completed-only` without an
    /// identifier parses and is refused only by `run_list`. `ia search`'s
    /// own refusal of options before a subcommand name also happens in its
    /// `run`. The `ia ai` examples are parsed only when the tests are built
    /// with `--features alpha`, which CI does not do.
    #[test]
    fn every_help_example_parses() {
        let mut blocks = Vec::new();
        help_texts(&command(), &mut blocks);

        let value_flags = value_taking_global_flags();
        let command_words: Vec<String> = command()
            .get_subcommands()
            .flat_map(|c| std::iter::once(c.get_name()).chain(c.get_all_aliases()))
            .map(str::to_string)
            .collect();
        let mut checked = 0;
        let mut failures = Vec::new();
        for (name, text) in blocks {
            let mut lines = text.lines().map(str::trim).peekable();
            while let Some(line) = lines.next() {
                // `ia config` writes its examples without the dollar prefix.
                let first = match line.strip_prefix("$ ") {
                    Some(rest) => rest,
                    // A bare line counts only when a command name follows:
                    // prose can start with the word `ia` too.
                    None if line
                        .strip_prefix("ia ")
                        .and_then(|rest| rest.split_whitespace().next())
                        .is_some_and(|word| command_words.iter().any(|w| w == word)) =>
                    {
                        line
                    }
                    None => continue,
                };
                let mut joined = first.to_string();
                while joined.ends_with('\\') {
                    joined.pop();
                    joined.push(' ');
                    joined.push_str(lines.next().unwrap_or(""));
                }
                let joined = joined.replace("$FINAL_SIZE_BYTES", "1000");
                let mut segments: Vec<Vec<String>> = vec![Vec::new()];
                let mut redirected = false;
                for word in example_words(&joined) {
                    match word.as_str() {
                        "|" | "&&" => {
                            segments.push(Vec::new());
                            redirected = false;
                        }
                        ">" => redirected = true,
                        _ if redirected => {}
                        _ => segments.last_mut().unwrap().push(word),
                    }
                }
                for seg in segments {
                    if seg.first().map(String::as_str) != Some("ia") {
                        continue;
                    }
                    let mut argv = seg.clone();
                    argv[0] = "ia-cli".to_string();
                    if argv.get(1).map(String::as_str) == Some("metadata")
                        && argv.get(2).map(String::as_str) == Some("export")
                        && argv.iter().skip(3).any(|a| a == "-")
                    {
                        failures.push(format!(
                            "{name}: `{joined}`: `ia metadata export` reads piped identifiers on its own; a `-` is taken as a file name"
                        ));
                    }
                    let compound =
                        match commands::metadata::extract_compound_from_argv(&argv, &value_flags) {
                            Ok(compound) => compound,
                            Err(e) => {
                                failures.push(format!("{name}: `{joined}`: {e}"));
                                continue;
                            }
                        };
                    let parse_argv = compound.as_ref().map_or(&argv, |c| &c.filtered_argv);
                    checked += 1;
                    let matches = match command().try_get_matches_from(parse_argv) {
                        Ok(m) => m,
                        Err(e) => {
                            failures.push(format!("{name}: `{joined}`: {e}"));
                            continue;
                        }
                    };
                    let mut cli = match Cli::from_arg_matches(&matches) {
                        Ok(cli) => cli,
                        Err(e) => {
                            failures.push(format!("{name}: `{joined}`: {e}"));
                            continue;
                        }
                    };
                    if let Err(e) =
                        fold_options_before_subcommand(&mut cli, &matches, &compound, &argv)
                    {
                        failures.push(format!("{name}: `{joined}`: {e}"));
                    }
                }
            }
        }
        assert!(checked > 200, "found only {checked} examples");
        assert!(
            failures.is_empty(),
            "help examples that do not parse:\n{}",
            failures.join("\n")
        );
    }
}
