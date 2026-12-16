//! Options given before a subcommand name (#155, #199).
//!
//! `ia-cli search`, `ia-cli update`, `ia-cli upload`, `ia-cli tasks` and `ia-cli metadata`
//! declare their bare form's options on the parent command, so clap accepts
//! them before a subcommand name too. The rule there: an option the
//! subcommand also takes, with the same meaning, is used as if given after
//! the name; anything else given before the name is refused before any
//! request, with an error naming it. Each command lists what its
//! subcommands use and moves those values across; this module finds what
//! was given and words the refusal.
//!
//! "Given" means clap's value source is the command line: an option left at
//! its default value (`ia-cli upload --retries` is 10) was not given, on either
//! side.

use anyhow::Result;
use clap::parser::ValueSource;
use clap::{ArgMatches, Args, Command};

/// One argument of the parent command given before the subcommand name.
struct GivenArg {
    id: String,
    /// How the error names it: `-p/--parameters`, `--json`, or the
    /// positional's value in quotes.
    spelling: String,
    positional: bool,
}

/// What was given before a subcommand name, and the subcommand's own
/// arguments.
pub(crate) struct BeforeSubcommand<'a> {
    given: Vec<GivenArg>,
    /// The subcommand's name as clap knows it (never an alias).
    name: &'a str,
    sub: &'a ArgMatches,
}

/// True when `id` was given on the command line in `matches`.
fn on_command_line(matches: &ArgMatches, id: &str) -> bool {
    // `value_source` is only asked of ids clap holds a value for, so an id
    // the subcommand does not declare is "not given" rather than a panic.
    matches.ids().any(|i| i.as_str() == id)
        && matches.value_source(id) == Some(ValueSource::CommandLine)
}

impl<'a> BeforeSubcommand<'a> {
    /// The arguments of `A` (the parent's own arguments, not the global
    /// ones) given on the command line in `matches`, the parent command's
    /// matches; `None` when no subcommand was given.
    pub(crate) fn of<A: Args>(matches: &'a ArgMatches) -> Option<Self> {
        let (name, sub) = matches.subcommand()?;
        let own = A::augment_args(Command::new("parent"));
        let given = own
            .get_arguments()
            .filter(|a| on_command_line(matches, a.get_id().as_str()))
            .map(|a| {
                let id = a.get_id().as_str().to_string();
                let positional = a.is_positional();
                let spelling = if positional {
                    let values: Vec<String> = matches
                        .get_raw(&id)
                        .map(|vs| vs.map(|v| v.to_string_lossy().into_owned()).collect())
                        .unwrap_or_default();
                    format!("'{}'", values.join(" "))
                } else {
                    match (a.get_short(), a.get_long()) {
                        (Some(s), Some(l)) => format!("-{s}/--{l}"),
                        (None, Some(l)) => format!("--{l}"),
                        (Some(s), None) => format!("-{s}"),
                        (None, None) => id.clone(),
                    }
                };
                GivenArg {
                    id,
                    spelling,
                    positional,
                }
            })
            .collect();
        Some(Self { given, name, sub })
    }

    /// The subcommand's name.
    pub(crate) fn name(&self) -> &str {
        self.name
    }

    /// True when the parent argument `id` was given before the name.
    pub(crate) fn has(&self, id: &str) -> bool {
        self.given.iter().any(|g| g.id == id)
    }

    /// True when the subcommand's argument `id` was given after the name.
    pub(crate) fn given_after(&self, id: &str) -> bool {
        on_command_line(self.sub, id)
    }

    /// How the error names the parent argument `id`.
    pub(crate) fn spelling<'s>(&'s self, id: &'s str) -> &'s str {
        self.given
            .iter()
            .find(|g| g.id == id)
            .map_or(id, |g| g.spelling.as_str())
    }

    /// One message for each argument given before the name that the
    /// subcommand does not use (its id is not in `used`), and for each one
    /// in `single` (options that take one value) given on both sides.
    pub(crate) fn check(&self, used: &[&str], single: &[&str]) -> Vec<String> {
        let name = self.name;
        let mut problems = Vec::new();
        for g in &self.given {
            if g.positional {
                problems.push(format!(
                    "{} was given before the subcommand '{name}'; \
                     arguments go after the subcommand name",
                    g.spelling
                ));
            } else if !used.contains(&g.id.as_str()) {
                problems.push(format!(
                    "{} was given before the subcommand '{name}', which does not \
                     use it; give the subcommand's own options after its name",
                    g.spelling
                ));
            } else if single.contains(&g.id.as_str()) && self.given_after(&g.id) {
                problems.push(format!(
                    "{} was given more than once (before and after the subcommand '{name}')",
                    g.spelling
                ));
            }
        }
        problems
    }
}

/// Moves values given before the subcommand name in front of the
/// subcommand's own, keeping command-line order.
pub(crate) fn prepend<T>(before: &[T], after: &mut Vec<T>)
where
    T: Clone,
{
    if before.is_empty() {
        return;
    }
    let mut all = before.to_vec();
    all.append(after);
    *after = all;
}

/// Refuses the command when there are problems: under `--json` (given on
/// either side) the JSON error `invalid_argument` on stderr and exit 1,
/// otherwise a plain error.
pub(crate) fn refuse(problems: Vec<String>, json: bool) -> Result<()> {
    if problems.is_empty() {
        return Ok(());
    }
    let message = problems.join("; ");
    if json {
        ia_core::write_json_error(&ia_core::error::IaError::InvalidArgument(message));
        std::process::exit(1);
    }
    Err(anyhow::anyhow!(message))
}
