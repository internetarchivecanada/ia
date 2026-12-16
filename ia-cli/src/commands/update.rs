use anyhow::{Context, Result};
use clap::{Args, Subcommand};
use color_print::cstr;
use console::style;

#[derive(Args)]
#[command(
    about = "Update ia-cli to a specific or latest version",
    long_about = "Check for updates, list available versions, or install a specific version of ia-cli. \
        Requests to GitHub are retried up to three times on a 5xx, a 429 or a connection failure, \
        waiting a random time up to a cap that doubles from 1 s to 30 s, or what a Retry-After \
        header says. A 429 waits at least 1 s, and one whose Retry-After is over 10 minutes is \
        not retried.\n\n\
        The new binary replaces the one that is running; when it was started through a \
        symlink, the file the link points to is replaced and the link kept. Write access to \
        that file's folder is checked before anything is fetched: if it is missing (as in \
        /usr/local/bin), the update stops and names the folder; run it with the rights to \
        write there (sudo; the command is printed) or move the binary to a folder you \
        own. In a locked folder or on a read-only file system, move it. --check and list need no \
        write access. If ia-cli came from a package manager, update it with that tool instead.\n\n\
        Assets are checked against the release's SHA256SUMS before they are installed. \
        Releases older than 0.23.0 have no SHA256SUMS and install with a warning.\n\n\
        --json may also go before list or install, and is used there. --check before \
        either is refused.",
    after_long_help = cstr!(
        "<bold><underline>Examples:</underline></bold>\n\
         \n  <dim># Update to the latest version</dim>\n  <bold>$ ia-cli update</bold>\
         \n\n  <dim># Check for updates without installing</dim>\n  <bold>$ ia-cli update --check</bold>\
         \n\n  <dim># List available versions</dim>\n  <bold>$ ia-cli update list</bold>\
         \n\n  <dim># Install a specific version</dim>\n  <bold>$ ia-cli update install 0.32.0</bold>\
         \n\n  <dim># Machine-readable output</dim>\n  <bold>$ ia-cli update --check --json</bold>\n"
    ),
)]
pub struct UpdateArgs {
    /// Only check for updates, don't install
    #[arg(long)]
    pub check: bool,

    /// Output results as JSON
    #[arg(long)]
    pub json: bool,

    #[command(subcommand)]
    pub subcommand: Option<UpdateSubcommand>,
}

#[derive(Subcommand)]
pub enum UpdateSubcommand {
    /// List available versions
    #[command(
        long_about = "List available versions of ia-cli from GitHub Releases.\n\n\
            Shows the 5 most recent versions by default. Use --all to see all versions \
            above the minimum installable version.",
        after_long_help = cstr!(
            "<bold><underline>Examples:</underline></bold>\n\
             \n  <dim># List recent versions</dim>\n  <bold>$ ia-cli update list</bold>\
             \n\n  <dim># List all versions</dim>\n  <bold>$ ia-cli update list --all</bold>\
             \n\n  <dim># JSON output</dim>\n  <bold>$ ia-cli update list --json</bold>\n"
        ),
    )]
    List(ListArgs),

    /// Install a specific version
    #[command(
        long_about = "Install a specific version of ia-cli by version number.\n\n\
            Downloads the release from GitHub and replaces the current binary. \
            Cannot install versions below the minimum supported version.",
        after_long_help = cstr!(
            "<bold><underline>Examples:</underline></bold>\n\
             \n  <dim># Install a specific version</dim>\n  <bold>$ ia-cli update install 0.32.0</bold>\
             \n\n  <dim># JSON output</dim>\n  <bold>$ ia-cli update install 0.32.0 --json</bold>\n"
        ),
    )]
    Install(InstallArgs),
}

#[derive(Args)]
pub struct ListArgs {
    /// Show all versions (not just the 5 most recent)
    #[arg(long)]
    pub all: bool,

    /// Output results as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Args)]
pub struct InstallArgs {
    /// Version to install (e.g., 0.32.0)
    pub version: String,

    /// Output results as JSON
    #[arg(long)]
    pub json: bool,
}

/// Checks the options given before a subcommand name: `--json` is used by
/// `list` and `install` (see `run`); `--check`, which neither takes, is
/// refused before any request.
pub fn fold_before_subcommand(args: &UpdateArgs, matches: &clap::ArgMatches) -> Result<()> {
    let Some(before) = super::before_subcommand::BeforeSubcommand::of::<UpdateArgs>(matches) else {
        return Ok(());
    };
    let sub_json = match &args.subcommand {
        Some(UpdateSubcommand::List(a)) => a.json,
        Some(UpdateSubcommand::Install(a)) => a.json,
        None => return Ok(()),
    };
    super::before_subcommand::refuse(before.check(&["json"], &[]), args.json || sub_json)
}

pub async fn run(args: UpdateArgs) -> Result<()> {
    let parent_json = args.json;
    match args.subcommand {
        Some(UpdateSubcommand::List(list_args)) => run_list(list_args, parent_json).await,
        Some(UpdateSubcommand::Install(install_args)) => {
            run_install(install_args, parent_json).await
        }
        None => run_default(args).await,
    }
}

/// Original behavior: update to latest or check for updates.
async fn run_default(args: UpdateArgs) -> Result<()> {
    let current_version = ia_core::version();
    let target = env!("IA_TARGET");
    if args.check {
        return run_check(current_version, &args).await;
    }

    let current_exe = install_path_or_refuse(args.json, &["update"])?;

    if !args.json {
        println!("Checking for updates...");
    }

    let result = ia_core::update::perform_update(
        current_version,
        target,
        &current_exe,
        ia_core::update::GITHUB_API_BASE,
        false,
    )
    .await;

    match result {
        Ok(update_result) => {
            if update_result.current_version == update_result.new_version
                || !ia_core::update::is_newer(
                    &update_result.current_version,
                    &update_result.new_version,
                )
            {
                if args.json {
                    println!(
                        "{}",
                        serde_json::json!({
                            "status": "up_to_date",
                            "current_version": update_result.current_version,
                        })
                    );
                } else {
                    println!(
                        "  {} ia-cli {} is already the latest version.",
                        style("\u{2713}").green(),
                        update_result.current_version,
                    );
                }
            } else if args.json {
                println!(
                    "{}",
                    serde_json::json!({
                        "status": "updated",
                        "current_version": update_result.current_version,
                        "new_version": update_result.new_version,
                    })
                );
            } else {
                println!(
                    "  {} Updated ia-cli from {} to {}",
                    style("\u{2713}").green(),
                    style(&update_result.current_version).dim(),
                    style(&update_result.new_version).green().bold(),
                );
            }
        }
        Err(e) => {
            if args.json {
                ia_core::write_json_error(&e);
                std::process::exit(1);
            } else {
                return Err(e).context("update failed");
            }
        }
    }

    Ok(())
}

/// The file the update replaces: the running binary with symlinks followed,
/// in a folder we may write to (`ia_core::update::install_path`). Checked
/// before any request. When the folder is not writable, stops with an error
/// that names it and says what to do, as the JSON error under `--json`.
/// `command` is the update command as run (`update`, `update install 0.30.0`),
/// for the `sudo` advice.
fn install_path_or_refuse(json: bool, command: &[&str]) -> Result<std::path::PathBuf> {
    use ia_core::error::IaError;
    let exe = std::env::current_exe().context("failed to determine current executable path")?;
    let err = match ia_core::update::install_path(&exe) {
        Ok(path) => return Ok(path),
        Err(e) => e,
    };
    let argv0 = std::env::args_os()
        .next()
        .map(|a| a.to_string_lossy().into_owned())
        .unwrap_or_default();
    let invoked = program_word(&argv0, &exe);
    let file_of = |path: &str| {
        std::path::Path::new(path)
            .file_name()
            .map_or_else(|| path.to_string(), |n| n.to_string_lossy().into_owned())
    };
    let check_hint =
        format!("To look for a newer version without write access, run: {invoked} update --check");
    // The advice, line by line: text joins the lines with a newline, the
    // JSON message with a space, never touching the quoted words.
    let advice: Option<Vec<String>> = match &err {
        IaError::UpdateNotWritable { path, .. } => {
            let run: Vec<String> = command.iter().map(|a| shell_quote(a)).collect();
            Some(vec![
                format!(
                    "Run the update with the rights to write there (sudo {invoked} {}), \
                     or move {} to a folder you own and run it from there.",
                    run.join(" "),
                    file_of(path),
                ),
                check_hint,
            ])
        }
        IaError::UpdateFolderLocked { path, .. }
        | IaError::UpdateReadOnlyFilesystem { path, .. } => Some(vec![
            format!(
                "Move {} to a folder you own that allows changes and run it from there.",
                file_of(path),
            ),
            check_hint,
        ]),
        _ => None,
    };
    if json {
        let mut body = err.to_json_error();
        if let Some(advice) = &advice {
            body.error.message = format!("{}. {}", body.error.message, advice.join(" "));
        }
        if let Ok(line) = serde_json::to_string(&body) {
            eprintln!("{line}");
        }
        std::process::exit(1);
    }
    match advice {
        Some(advice) => Err(anyhow::anyhow!("{err}\n{}", advice.join("\n"))),
        None => Err(err).context("update failed"),
    }
}

/// The program as the advice names it, ready to paste: the name it was run
/// as (argv[0]), quoted for the shell; or, when that is empty or starts
/// with `-` (which sudo would read as an option), the path it runs from.
fn program_word(argv0: &str, exe: &std::path::Path) -> String {
    if argv0.is_empty() || argv0.starts_with('-') {
        shell_quote(&exe.to_string_lossy())
    } else {
        shell_quote(argv0)
    }
}

/// `s` quoted for a POSIX shell, so a command in a message pastes as given:
/// as is when every character is safe, otherwise in single quotes with each
/// `'` written `'\''`.
fn shell_quote(s: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c);
    // A leading `=` is expanded by zsh (`=cmd`), so it is quoted too.
    if !s.is_empty() && !s.starts_with('=') && s.chars().all(safe) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

async fn run_check(current_version: &str, args: &UpdateArgs) -> Result<()> {
    let check =
        ia_core::update::check_for_update(current_version, ia_core::update::GITHUB_API_BASE).await;

    match check {
        Ok(info) => {
            if args.json {
                println!(
                    "{}",
                    serde_json::json!({
                        "current_version": info.current_version,
                        "latest_version": info.latest_version,
                        "update_available": info.update_available,
                    })
                );
            } else if info.update_available {
                println!("Current version: {}", info.current_version);
                println!(
                    "Latest version:  {}",
                    style(&info.latest_version).green().bold()
                );
                println!(
                    "\nUpdate available! Run {} to install.",
                    style("ia-cli update").cyan()
                );
            } else {
                println!(
                    "  {} ia-cli {} is already the latest version.",
                    style("\u{2713}").green(),
                    info.current_version,
                );
            }
        }
        Err(e) => {
            if args.json {
                ia_core::write_json_error(&e);
                std::process::exit(1);
            } else {
                return Err(e).context("failed to check for updates");
            }
        }
    }

    Ok(())
}

async fn run_list(args: ListArgs, parent_json: bool) -> Result<()> {
    let json = args.json || parent_json;
    let current_version = ia_core::version();
    let target = env!("IA_TARGET");

    let releases =
        ia_core::update::list_releases(ia_core::update::GITHUB_API_BASE, current_version, target)
            .await;

    match releases {
        Ok(mut releases) => {
            // Default: show only the 5 most recent
            if !args.all && releases.len() > 5 {
                releases.drain(..releases.len() - 5);
            }

            if json {
                println!("{}", serde_json::to_string(&releases)?);
            } else {
                for release in &releases {
                    if release.installed {
                        println!(
                            "{} {} {}",
                            style("\u{2192}").green(),
                            style(&release.version).green().bold(),
                            style("(installed)").dim(),
                        );
                    } else if !release.has_asset {
                        println!(
                            "  {} {}",
                            release.version,
                            style("(no binary for this platform)").dim(),
                        );
                    } else {
                        println!("  {}", release.version);
                    }
                }
                if releases.is_empty() {
                    println!("No versions available.");
                }
            }
        }
        Err(e) => {
            if json {
                ia_core::write_json_error(&e);
                std::process::exit(1);
            } else {
                return Err(e).context("failed to list versions");
            }
        }
    }

    Ok(())
}

async fn run_install(args: InstallArgs, parent_json: bool) -> Result<()> {
    let json = args.json || parent_json;
    let current_version = ia_core::version();
    let target = env!("IA_TARGET");
    // Validate the version floor before printing progress — avoids a
    // misleading "Installing..." message when the version is rejected.
    let clean_version = args.version.strip_prefix('v').unwrap_or(&args.version);
    if !ia_core::update::is_at_or_above_minimum(clean_version) {
        let err = ia_core::error::IaError::UpdateBelowMinimum {
            version: clean_version.to_string(),
            minimum: ia_core::update::MIN_INSTALLABLE_VERSION.to_string(),
        };
        if json {
            ia_core::write_json_error(&err);
            std::process::exit(1);
        } else {
            return Err(err).context("install failed");
        }
    }

    let current_exe = install_path_or_refuse(json, &["update", "install", &args.version])?;

    if !json {
        println!("Installing ia-cli {}...", style(clean_version).bold());
    }

    let result = ia_core::update::install_version(
        &args.version,
        current_version,
        target,
        &current_exe,
        ia_core::update::GITHUB_API_BASE,
        false,
    )
    .await;

    match result {
        Ok(update_result) => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "status": "installed",
                        "previous_version": update_result.current_version,
                        "installed_version": update_result.new_version,
                    })
                );
            } else {
                println!(
                    "  {} Installed ia-cli {} (was {})",
                    style("\u{2713}").green(),
                    style(&update_result.new_version).green().bold(),
                    style(&update_result.current_version).dim(),
                );
            }
        }
        Err(e) => {
            if json {
                ia_core::write_json_error(&e);
                std::process::exit(1);
            } else {
                return Err(e).context("install failed");
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::shell_quote;

    #[test]
    fn shell_quote_quotes_what_a_shell_would_split_or_read() {
        assert_eq!(shell_quote("ia-cli"), "ia-cli");
        assert_eq!(shell_quote("/usr/local/bin/ia"), "/usr/local/bin/ia");
        assert_eq!(shell_quote("my links/ia"), "'my links/ia'");
        assert_eq!(shell_quote("it's/ia"), r"'it'\''s/ia'");
        assert_eq!(shell_quote("copy(1)/ia"), "'copy(1)/ia'");
        assert_eq!(shell_quote("a b'c"), r"'a b'\''c'");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("=ia"), "'=ia'");
        assert_eq!(shell_quote("a\nb"), "'a\nb'");
    }

    #[test]
    fn program_word_never_starts_with_a_dash_or_is_empty() {
        use super::program_word;
        let exe = std::path::Path::new("/usr/local/bin/ia-cli");
        assert_eq!(program_word("ia-cli", exe), "ia-cli");
        assert_eq!(program_word("-ia", exe), "/usr/local/bin/ia-cli");
        assert_eq!(program_word("", exe), "/usr/local/bin/ia-cli");
        assert_eq!(program_word("=ia", exe), "'=ia'");
        assert_eq!(program_word("./my ia", exe), "'./my ia'");
    }
}
