mod bundle;
mod changelog;
mod commands;
mod completion;
mod config;
mod git;
mod github;
mod gleam;
mod hex;
mod json;
mod lockfile;
mod manifest;
mod rewrite;
mod runner;
mod tag_namespace;
mod term;
mod tools;
mod update_check;
mod workspace;

use anyhow::Result;
use clap::{Parser, Subcommand};
use commands::changelog::CheckFormat;
use commands::doctor::DoctorFormat;
use commands::graph::GraphFormat;
use commands::run::Target;
use config::Strictness;
use std::path::PathBuf;
use std::process::ExitCode;
use term::{ColorChoice, Verbosity};
use workspace::Workspace;

/// Trellis itself could not run: unparseable config, not a git repository, a
/// missing `gleam`, no GitHub token, Hex unreachable after retries. Distinct
/// from 1, which means the command ran and found problems.
const EXIT_INTERNAL_ERROR: u8 = 3;

/// Crate version, with `git describe` output appended for builds that aren't
/// a clean release tag.
fn version() -> String {
    let base = env!("CARGO_PKG_VERSION");
    match option_env!("VERGEN_GIT_DESCRIBE") {
        Some(describe) if describe != format!("v{base}") => {
            format!("{base} ({describe})")
        }
        _ => base.to_string(),
    }
}

/// A workspace CLI for Gleam monorepos: task fan-out, introspection, and
/// release orchestration derived entirely from gleam.toml files — the
/// workspace root's [tools.trellis] table and each member's manifest.
/// Configure nothing that can be derived; verify anything that must be
/// duplicated.
#[derive(Parser)]
#[command(name = "trellis", version = version(), about, max_term_width = 100)]
struct Cli {
    /// Run as if started in this directory.
    #[arg(
        short = 'C',
        long = "directory",
        global = true,
        value_name = "DIR",
        value_hint = clap::ValueHint::DirPath
    )]
    directory: Option<PathBuf>,

    /// When to color output. `auto` follows the terminal, `NO_COLOR`, and
    /// `CLICOLOR=0`; the other two override that detection.
    #[arg(long, global = true, value_name = "WHEN", default_value = "auto")]
    color: ColorChoice,

    /// Suppress normal-path output; JSON/report payloads and errors still print
    #[arg(short, long, global = true, conflicts_with = "verbose")]
    quiet: bool,

    /// Trace every command trellis shells out to, on stderr
    #[arg(short, long, global = true)]
    verbose: bool,

    /// Don't check whether a newer trellis release is available
    ///
    /// The check is also skipped in CI, when not attached to a terminal, and
    /// when `TRELLIS_NO_UPDATE_CHECK` or `DO_NOT_TRACK` is set.
    #[arg(long, global = true)]
    no_update_check: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List packages in topological order (dependencies first)
    List {
        /// Emit JSON instead of name/lifecycle columns
        #[arg(long)]
        json: bool,
        /// Only packages owning files changed since this git ref
        #[arg(long, value_name = "REF")]
        since: Option<String>,
        /// Add the reverse-dependency closure of the selection
        #[arg(long)]
        with_dependents: bool,
        /// Only packages whose release lifecycle is `git_only` or `hex`
        #[arg(long)]
        releasable: bool,
    },
    /// Render the dependency graph
    Graph {
        #[arg(long, value_enum, default_value = "text")]
        format: GraphFormat,
    },
    /// Show details for one package
    Info {
        #[arg(add = completion::packages())]
        package: String,
        /// Emit JSON instead of the text summary
        #[arg(long)]
        json: bool,
    },
    /// Run a task across packages, graph-parallel by default
    Run {
        /// Built-in (build, test, check, format, docs, deps, clean) or a [tools.trellis.tasks] entry
        #[arg(add = completion::tasks())]
        task: String,
        /// Packages to run in; all workspace packages when omitted
        #[arg(add = completion::packages())]
        packages: Vec<String>,
        /// Include workspace-relative member paths matching this glob (repeatable);
        /// intersects with package names and --since, and bounds --with-dependents
        #[arg(long = "path", value_name = "GLOB")]
        paths: Vec<String>,
        /// Exclude workspace-relative member paths matching this glob (repeatable);
        /// overrides named packages and added dependents
        #[arg(long = "exclude-path", value_name = "GLOB")]
        exclude_paths: Vec<String>,
        /// Only packages owning files changed since this git ref
        #[arg(long, value_name = "REF")]
        since: Option<String>,
        /// Add the reverse-dependency closure of the selection
        #[arg(long)]
        with_dependents: bool,
        /// Gleam compile target; `all` runs the task once per target
        #[arg(long, value_enum)]
        target: Option<Target>,
        /// Treat warnings as errors (build)
        #[arg(long)]
        strict: bool,
        /// Check instead of write (format)
        #[arg(long)]
        check: bool,
        /// Run one package at a time, in dependency order
        #[arg(long)]
        serial: bool,
        /// Keep scheduling packages after a failure
        #[arg(long)]
        keep_going: bool,
        /// Maximum concurrent packages (default: CPU count)
        #[arg(short, long, value_name = "N")]
        jobs: Option<usize>,
        /// Emit the `trellis.run/1` payload instead of the summary table;
        /// package output moves to stderr
        #[arg(long)]
        json: bool,
    },
    /// Run an arbitrary command in each package directory
    Exec {
        /// Packages to run in; all workspace packages when omitted
        #[arg(add = completion::packages())]
        packages: Vec<String>,
        /// Include workspace-relative member paths matching this glob (repeatable);
        /// intersects with package names and --since
        #[arg(long = "path", value_name = "GLOB")]
        paths: Vec<String>,
        /// Exclude workspace-relative member paths matching this glob (repeatable);
        /// overrides named packages
        #[arg(long = "exclude-path", value_name = "GLOB")]
        exclude_paths: Vec<String>,
        /// Only packages owning files changed since this git ref
        #[arg(long, value_name = "REF")]
        since: Option<String>,
        /// Run one package at a time, in dependency order
        #[arg(long)]
        serial: bool,
        /// Keep scheduling packages after a failure
        #[arg(long)]
        keep_going: bool,
        /// Maximum concurrent packages (default: CPU count)
        #[arg(short, long, value_name = "N")]
        jobs: Option<usize>,
        /// Emit the `trellis.exec/1` payload instead of the summary table;
        /// package output moves to stderr
        #[arg(long)]
        json: bool,
        /// The command to run (after `--`)
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Changelog fragment management (see [tools.trellis.changelog])
    Changelog {
        #[command(subcommand)]
        command: ChangelogCommand,
    },
    /// Plan and apply version bumps from unreleased changelog fragments
    Version {
        #[command(subcommand)]
        command: VersionCommand,
    },
    /// Bootstrap a workspace: write a [tools.trellis] table at the repo root
    ///
    /// Everything trellis can derive it derives, so the table this writes is
    /// nearly empty by design — its presence is what marks the workspace root.
    /// Members stay auto-discovered from git; the comments it leaves point at
    /// what can be configured. Refuses if the repository is already a trellis
    /// workspace, and finishes by running `doctor`.
    Init,
    /// Release orchestration
    Release {
        #[command(subcommand)]
        command: ReleaseCommand,
    },
    /// Compare package versions against git tags; create what's missing
    Tag {
        #[command(subcommand)]
        command: TagCommand,
    },
    /// Publish packages to Hex, rewriting path deps or bundling private source
    Publish {
        /// A single package to publish
        #[arg(add = completion::hex_packages())]
        package: Option<String>,
        /// Resolve a pushed tag (e.g. lat_core-v1.2.0) to its package
        #[arg(long, conflicts_with = "package")]
        tag: Option<String>,
        /// Every `hex`-lifecycle package whose version isn't on Hex yet
        #[arg(long, conflicts_with_all = ["package", "tag"])]
        all_untagged: bool,
        /// Show packages, dependency rewrites, and source bundles without publishing
        #[arg(long)]
        dry_run: bool,
        /// Write Hex outcomes to a new JSON file outside package directories (relative to the workspace root). Requires HEXPM_API_KEY unless dry-running. Exit 1 for pending approval
        #[arg(long, value_name = "PATH")]
        report: Option<PathBuf>,
    },
    /// Lockfile maintenance
    Lockfile {
        #[command(subcommand)]
        command: LockfileCommand,
    },
    /// Pin git dependency refs to commit SHAs, recording the tracked ref
    ///
    /// Rewrites each symbolic `ref` in `[dependencies]` and the dev table
    /// to the commit it resolves to and records the original in a trailing
    /// `# trellis:pin <ref>` comment, ratchet-style: the dependency becomes
    /// reproducible without losing what to bump it to. Following the ref
    /// again is a deliberate, reviewable `--update` diff instead of a silent
    /// re-resolution; deleting the comment simply stops updates.
    Pin {
        /// Packages whose git dependencies to pin; all packages when omitted
        #[arg(add = completion::packages())]
        packages: Vec<String>,
        /// Re-resolve every recorded `# trellis:pin` ref and rewrite the SHAs
        /// that moved
        #[arg(long, conflicts_with_all = ["check", "unpin"])]
        update: bool,
        /// Verify each pinned SHA is still reachable from its tracked ref;
        /// non-zero exit on drift (for CI)
        #[arg(long, conflicts_with = "unpin")]
        check: bool,
        /// Restore the symbolic refs and remove the pin comments
        #[arg(long)]
        unpin: bool,
    },
    /// Validate workspace invariants; non-zero exit on any error
    Doctor {
        /// Apply the mechanically-fixable findings (seed changelog stubs,
        /// patch stale locked versions), then re-report what remains
        #[arg(long)]
        fix: bool,
        /// List the fixes `--fix` would apply without writing anything
        #[arg(long)]
        dry_run: bool,
        /// How to report findings: prose, the `trellis.doctor/1` JSON payload,
        /// or GitHub Actions annotations that land on the file in a PR
        #[arg(long, value_enum, default_value = "text")]
        format: DoctorFormat,
    },
    /// Structured output for CI
    Ci {
        #[command(subcommand)]
        command: CiCommand,
    },
    /// Print the shell snippet that enables tab-completion
    ///
    /// The snippet asks trellis for candidates on each tab-press, so completions
    /// offer real package and task names from the surrounding workspace and can
    /// never drift from the flags you have. Evaluate it on shell startup rather
    /// than saving it to a completions directory — it talks to trellis over an
    /// interface that changes between releases, so an `eval` stays in sync where
    /// a saved copy goes stale. For zsh, in ~/.zshrc after compinit:
    ///
    ///     eval "$(trellis completions zsh)"
    Completions {
        /// Shell to emit a registration snippet for
        #[arg(value_enum)]
        shell: clap_complete::aot::Shell,
    },
    /// Print the full command reference as Markdown (used to regenerate the
    /// website's CLI reference page; hidden from normal help)
    #[command(hide = true)]
    MarkdownHelp,
    /// Write the man page tree (used to regenerate assets/man; hidden from
    /// normal help)
    #[command(hide = true)]
    Man {
        /// Directory to write `trellis.1` and the per-subcommand pages into
        #[arg(long, value_name = "DIR", value_hint = clap::ValueHint::DirPath)]
        out: PathBuf,
    },
}

#[derive(Subcommand)]
enum ChangelogCommand {
    /// Add an unreleased changelog fragment
    New {
        /// The package the change belongs to (optional when the workspace
        /// has exactly one releasable package)
        #[arg(long, add = completion::releasable_packages())]
        package: Option<String>,
        /// Change kind (see [tools.trellis.changelog] kinds; defaults include Added,
        /// Fixed, Breaking, …)
        #[arg(long, add = completion::changelog_kinds())]
        kind: String,
        /// Change category, grouping entries above the kind headings (see
        /// [tools.trellis.changelog] categories; none are configured by default)
        #[arg(long, add = completion::changelog_categories())]
        category: Option<String>,
        /// The changelog entry text
        #[arg(long)]
        body: String,
    },
    /// Verify changed packages have changelog fragments; non-zero exit if not
    Check {
        /// Base ref of the change range
        #[arg(long)]
        base: String,
        /// Head ref of the change range
        #[arg(long, default_value = "HEAD")]
        head: String,
        /// How to report: prose, the `trellis.changelog_check/2` JSON payload
        /// (including a Markdown `preview` for a PR comment), or `key=value`
        /// lines for $GITHUB_OUTPUT
        #[arg(long, value_enum, default_value = "text")]
        format: CheckFormat,
        /// Override the workspace's changelog.strictness for this run: fail on
        /// a missing entry, report it advisorily, or don't check
        #[arg(long, value_enum)]
        strictness: Option<Strictness>,
        #[command(flatten)]
        overrides: VersionOverrideArgs,
    },
}

#[derive(Subcommand)]
enum VersionCommand {
    /// Dry-run: show what `version apply` would bump
    Plan {
        #[command(flatten)]
        overrides: VersionOverrideArgs,
        /// Emit JSON instead of text
        #[arg(long)]
        json: bool,
    },
    /// Bump versions, render changelogs, patch manifest.toml locked versions
    Apply {
        #[command(flatten)]
        overrides: VersionOverrideArgs,
        /// Emit JSON listing every bump and patched lockfile
        #[arg(long)]
        json: bool,
    },
}

/// Overrides for the version a plan would otherwise derive from fragment kinds.
///
/// Shared by `changelog check`, `version plan`, `version apply`, and `release pr`.
#[derive(clap::Args)]
struct VersionOverrideArgs {
    /// Override the derived bump level, workspace-wide (`--bump major`) or for
    /// one package (`--bump lat_core=major`). Repeatable.
    #[arg(long, value_name = "LEVEL|PKG=LEVEL", add = completion::bump_levels())]
    bump: Vec<String>,
    /// Pin a package's next version exactly (`--set lat_core=1.0.0`).
    /// Repeatable.
    #[arg(long, value_name = "PKG=VERSION")]
    set: Vec<String>,
    /// Cut or continue a prerelease cycle (`--pre rc`).
    /// New cycles start at `<label>.0`; repeating the label increments the counter.
    /// Applying a candidate archives its new fragments.
    /// `--pre none` selects promotion to the final version; applying it rolls up
    /// the archived candidates.
    #[arg(long, value_name = "LABEL")]
    pre: Option<String>,
}

impl VersionOverrideArgs {
    fn parse(&self) -> Result<commands::version_override::Overrides> {
        commands::version_override::Overrides::parse(&self.bump, &self.set, self.pre.as_deref())
    }
}

#[derive(Subcommand)]
enum ReleaseCommand {
    /// Create or update the release PR: version apply on a branch, push,
    /// open or refresh the PR via the GitHub API
    Pr {
        #[command(flatten)]
        overrides: VersionOverrideArgs,
        /// Base branch the PR targets
        #[arg(long, default_value = "main")]
        base: String,
        /// Branch the release commit is force-pushed to
        #[arg(long, default_value = "release/pending")]
        branch: String,
        /// Refresh the pending PR from current fragments, keeping explicit targets and candidate mode
        #[arg(long, conflicts_with = "no_resume")]
        resume: bool,
        /// Disable configured resumption of pending release intent
        #[arg(long)]
        no_resume: bool,
        /// Continue committed candidate labels when no mode was supplied or resumed
        #[arg(long, conflicts_with = "no_auto_pre")]
        auto_pre: bool,
        /// Disable configured automatic candidate continuation
        #[arg(long)]
        no_auto_pre: bool,
        /// Skip commit and push when release content, versions, and intent have not changed
        #[arg(long, conflicts_with = "no_skip_unchanged")]
        skip_unchanged: bool,
        /// Disable configured content skipping (automatic mode still guards unchanged candidates)
        #[arg(long)]
        no_skip_unchanged: bool,
        /// Prepare even when content is unchanged; does not bypass validation
        #[arg(long)]
        force: bool,
        /// Run a shell command at the workspace root before committing; also validates unchanged releases
        #[arg(long, value_name = "COMMAND")]
        prepare_command: Option<String>,
        /// Emit the preparation outcome and package plan as JSON
        #[arg(long, conflicts_with = "github_output")]
        json: bool,
        /// Emit key=value records suitable for $GITHUB_OUTPUT
        #[arg(long)]
        github_output: bool,
    },
    /// Report whether every released version has its tags on origin
    ///
    /// A version counts as released once its changelog section is rendered, so
    /// a newly added package is not reported. Use it to hold back the next
    /// release until the last one has finished.
    Status {
        /// Also require a published GitHub Release per exact tag (needs a
        /// GitHub token)
        #[arg(long)]
        github_release: bool,
        /// Exit 1 when a release is incomplete
        #[arg(long)]
        check: bool,
        /// Emit JSON instead of text
        #[arg(long, conflicts_with = "github_output")]
        json: bool,
        /// Emit key=value records suitable for $GITHUB_OUTPUT
        #[arg(long)]
        github_output: bool,
    },
    /// Describe the published packages that are not tagged yet, as JSON
    ///
    /// This is the input of a `ci.finalize` workflow. Digests are read from
    /// Hex, so a rerun describes the original upload. Needs a GitHub token.
    Handoff {
        /// Emit `packages=<json>` suitable for $GITHUB_OUTPUT
        #[arg(long)]
        github_output: bool,
    },
    /// Tag published packages and keep finalization evidence on their GitHub
    /// Releases
    ///
    /// Attaches the files in <DIR>/<package>/ and a record of them, then
    /// publishes each release. Fails before the first tag if a package has no
    /// evidence or differs from the handoff.
    Finalize {
        /// The `packages` value from `release handoff`
        #[arg(long, value_name = "JSON")]
        packages: String,
        /// Directory with one subdirectory of files per package
        #[arg(long, value_name = "DIR")]
        evidence: PathBuf,
    },
    /// Reconcile tags against current manifest versions — no version bump,
    /// no unreleased changelog fragments required
    ///
    /// An alias for `tag create`, for adopting trellis on a repository that
    /// already has the package versions and changelogs it wants, but no tags
    /// yet.
    Bootstrap {
        #[command(flatten)]
        args: TagCreateArgs,
    },
}

#[derive(Subcommand)]
enum TagCommand {
    /// List releasable packages whose current version has no tag yet
    Plan {
        /// Emit JSON instead of text
        #[arg(long)]
        json: bool,
        /// Adopt ancestor repository aliases that predate the anchor manifest
        #[arg(long, value_enum)]
        force: Option<commands::tag::ForceMode>,
    },
    /// Create missing tags in topological order
    Create {
        #[command(flatten)]
        args: TagCreateArgs,
    },
}

/// Flags for `tag create` and its alias `release bootstrap`.
///
/// Flattened into both so the alias can't drift: the two must accept exactly
/// the same flags or `release bootstrap` stops being `tag create`.
#[derive(clap::Args)]
struct TagCreateArgs {
    /// Push each created tag to origin
    #[arg(long)]
    push: bool,
    /// Also create a GitHub Release per exact tag, with the matching CHANGELOG
    /// section as the body (implies --push; needs a GitHub token from
    /// GITHUB_TOKEN, GH_TOKEN, or a logged-in gh CLI)
    #[arg(long)]
    github_release: bool,
    /// Reconcile only this package's exact GitHub Release at the checked-out
    /// qualified revision; leave moving tags unchanged
    #[arg(long, requires = "github_release", add = completion::packages())]
    package: Option<String>,
    /// Upload a required local file (repeatable; requires --package)
    #[arg(long, requires = "package", value_name = "FILE")]
    asset: Vec<PathBuf>,
    /// Stage the package release as a draft without publishing it
    #[arg(long, requires = "package", conflicts_with = "finalize")]
    draft: bool,
    /// Publish the package draft only after all recorded required assets match
    #[arg(long, requires = "package")]
    finalize: bool,
    /// Replace conflicting assets only after their replacements upload successfully
    #[arg(long, requires = "asset")]
    replace_assets: bool,
    /// Report every tag/push/release action without doing anything (a
    /// conflicting tag still fails the command)
    #[arg(long)]
    dry_run: bool,
    /// Adopt ancestor repository aliases that predate the anchor manifest
    #[arg(long, value_enum, conflicts_with = "package")]
    force: Option<commands::tag::ForceMode>,
}

impl TagCreateArgs {
    fn options(self) -> commands::tag::CreateOptions {
        commands::tag::CreateOptions {
            push: self.push,
            github_release: self.github_release,
            dry_run: self.dry_run,
            force: self.force,
            release: self
                .package
                .map(|package| commands::tag::PackageReleaseOptions {
                    package,
                    assets: self.asset,
                    draft: self.draft,
                    replace_assets: self.replace_assets,
                }),
        }
    }
}

#[derive(Subcommand)]
enum LockfileCommand {
    /// Run `gleam deps download`, scoped to one package (with retry/backoff)
    Refresh {
        /// Refresh only this package instead of the whole workspace
        #[arg(long, add = completion::packages())]
        package: Option<String>,
    },
    /// Refresh native lockfiles and open or resume a pull request
    Pr {
        /// Base branch for the lockfile pull request
        #[arg(long, default_value = "main")]
        base: String,
        /// Branch used only for the lockfile pull request
        #[arg(long, default_value = "release/lockfiles")]
        branch: String,
        /// Run after refreshing lockfiles and before the commit
        #[arg(long)]
        prepare_command: Option<String>,
    },
}

#[derive(Subcommand)]
enum CiCommand {
    /// Emit a GitHub Actions strategy matrix: {"include":[{name,path,version},…]}
    Matrix {
        /// Only packages affected by changes since this git ref (dependents included)
        #[arg(long, value_name = "REF")]
        since: Option<String>,
        /// Only packages that participate in releases
        #[arg(long)]
        releasable: bool,
    },
    /// Emit workspace facts as key=value lines for $GITHUB_OUTPUT
    Outputs,
    /// Resolve a pushed tag (e.g. $GITHUB_REF_NAME) to its package name
    TagPackage {
        tag: String,
        /// Emit JSON with the resolved package, version, and tag kind
        #[arg(long)]
        json: bool,
    },
    /// Write the GitHub Actions workflows configured in [tools.trellis.ci]
    ///
    /// Regenerating keeps the action versions already pinned in a generated
    /// file and moves its trellis version to the one running.
    Generate {
        /// Write nothing; exit 1 if a workflow is missing or out of date
        #[arg(long)]
        check: bool,
        /// Replace a file trellis did not generate
        #[arg(long, conflicts_with = "check")]
        force: bool,
    },
    /// Collect the files in `ci.qualify.artifact_paths` for the publish job
    ///
    /// Writes the files and an inventory with the commit and their SHA-256
    /// digests. Upload the directory as one workflow artifact.
    Pack {
        /// Output directory; must be absent or empty
        dir: PathBuf,
    },
    /// Check a packed artifact and add its files to the checkout
    ///
    /// Refuses an artifact from another commit, an unexpected or missing file,
    /// and any path that already exists. Checks everything before writing.
    Unpack {
        /// Directory with the extracted artifact
        dir: PathBuf,
    },
}

fn main() -> ExitCode {
    // Answers the shell when $COMPLETE is set and exits; a normal run falls
    // through untouched. Must come before anything writes to stdout, and before
    // `Cli::parse`, since a completion request is not a valid command line.
    clap_complete::env::CompleteEnv::with_factory(<Cli as clap::CommandFactory>::command)
        .var(commands::generate::COMPLETE_VAR)
        .complete();

    let cli = Cli::parse();
    let release_machine_output = matches!(
        &cli.command,
        Command::Release {
            command: ReleaseCommand::Pr { json: true, .. }
                | ReleaseCommand::Pr {
                    github_output: true,
                    ..
                }
                | ReleaseCommand::Status { json: true, .. }
                | ReleaseCommand::Status {
                    github_output: true,
                    ..
                }
                | ReleaseCommand::Handoff { .. },
        }
    );
    // Before anything prints, so every writer sees the same resolved settings.
    term::init(
        cli.color,
        match (cli.quiet || release_machine_output, cli.verbose) {
            (true, _) => Verbosity::Quiet,
            (_, true) => Verbosity::Verbose,
            _ => Verbosity::Normal,
        },
    );
    // Machine-consumed commands never get the interactive update notice, and it
    // only prints when the command itself succeeded, so it never clutters error
    // output or corrupts structured stdout.
    let notify_update = !cli.no_update_check
        && !release_machine_output
        && !matches!(
            cli.command,
            Command::MarkdownHelp
                | Command::Man { .. }
                | Command::Completions { .. }
                | Command::Ci { .. }
                | Command::Doctor {
                    format: DoctorFormat::Json | DoctorFormat::Github,
                    ..
                }
                | Command::Run { json: true, .. }
                | Command::Exec { json: true, .. }
                | Command::Changelog {
                    command: ChangelogCommand::Check {
                        format: CheckFormat::Json | CheckFormat::Github,
                        ..
                    },
                }
        );
    let result = dispatch(cli);
    if notify_update && result.is_ok() {
        update_check::notify();
    }
    // The exit-code contract: 0 success, 1 the command ran and found problems,
    // 2 usage (clap's own), 3 trellis could not run. See the Compatibility page
    // in website/src/content/docs/docs/.
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(err) => {
            eprintln!("{} {err:#}", term::err("error:"));
            ExitCode::from(EXIT_INTERNAL_ERROR)
        }
    }
}

fn dispatch(cli: Cli) -> Result<bool> {
    let start = match cli.directory {
        Some(dir) => dir,
        None => std::env::current_dir()?,
    };

    // Doctor loads leniently so it can report every problem instead of
    // failing on the first one.
    // Reference generation needs no workspace — it reflects on the CLI itself.
    match cli.command {
        Command::MarkdownHelp => {
            print!("{}", commands::markdown_help());
            return Ok(true);
        }
        Command::Completions { shell } => {
            commands::generate::completions(shell)?;
            return Ok(true);
        }
        Command::Man { out } => {
            commands::generate::man_pages(&out)?;
            return Ok(true);
        }
        // `init` creates the workspace root, so it cannot be found by loading
        // one — it finds the repository root itself.
        Command::Init => return commands::init::run(&start),
        Command::Doctor {
            fix,
            dry_run,
            format,
        } => {
            let root = Workspace::find_root(&start)?;
            return commands::doctor::run(
                &root,
                &commands::doctor::DoctorOptions {
                    fix,
                    dry_run,
                    format,
                },
            );
        }
        _ => {}
    }

    let workspace = Workspace::load(&start)?;
    match cli.command {
        Command::List {
            json,
            since,
            with_dependents,
            releasable,
        } => {
            commands::list::run(
                &workspace,
                &commands::list::ListOptions {
                    json,
                    since,
                    with_dependents,
                    releasable,
                },
            )?;
            Ok(true)
        }
        Command::Graph { format } => {
            commands::graph::run(&workspace, format)?;
            Ok(true)
        }
        Command::Info { package, json } => {
            commands::info::run(&workspace, &package, json)?;
            Ok(true)
        }
        Command::Run {
            task,
            packages,
            paths,
            exclude_paths,
            since,
            with_dependents,
            target,
            strict,
            check,
            serial,
            keep_going,
            jobs,
            json,
        } => commands::run::run(
            &workspace,
            &commands::run::TaskOptions {
                task,
                packages,
                paths,
                exclude_paths,
                since,
                with_dependents,
                target,
                strict,
                check,
                serial,
                keep_going,
                jobs,
                json,
            },
        ),
        Command::Exec {
            packages,
            paths,
            exclude_paths,
            since,
            serial,
            keep_going,
            jobs,
            json,
            command,
        } => commands::exec::run(
            &workspace,
            &commands::exec::ExecOptions {
                packages,
                paths,
                exclude_paths,
                command,
                since,
                serial,
                keep_going,
                jobs,
                json,
            },
        ),
        Command::Changelog { command } => match command {
            ChangelogCommand::New {
                package,
                kind,
                category,
                body,
            } => {
                commands::changelog::new_fragment(
                    &workspace,
                    package.as_deref(),
                    &kind,
                    category.as_deref(),
                    &body,
                )?;
                Ok(true)
            }
            ChangelogCommand::Check {
                base,
                head,
                format,
                strictness,
                overrides,
            } => commands::changelog::check(
                &workspace,
                &commands::changelog::CheckOptions {
                    base,
                    head,
                    format,
                    strictness,
                    overrides: overrides.parse()?,
                },
            ),
        },
        Command::Version { command } => match command {
            VersionCommand::Plan { overrides, json } => {
                commands::version::plan(&workspace, &overrides.parse()?, json)?;
                Ok(true)
            }
            VersionCommand::Apply { overrides, json } => {
                commands::version::apply(&workspace, &overrides.parse()?, json)
            }
        },
        Command::Release { command } => match command {
            ReleaseCommand::Pr {
                base,
                branch,
                overrides,
                resume,
                no_resume,
                auto_pre,
                no_auto_pre,
                skip_unchanged,
                no_skip_unchanged,
                force,
                prepare_command,
                json,
                github_output,
            } => commands::release::pr(
                &workspace,
                &commands::release::PrOptions {
                    base,
                    branch,
                    overrides: overrides.parse()?,
                    continuation: commands::release::ContinuationOptions {
                        resume: if no_resume {
                            Some(false)
                        } else {
                            resume.then_some(true)
                        },
                        auto_pre: if no_auto_pre {
                            Some(false)
                        } else {
                            auto_pre.then_some(true)
                        },
                        skip_unchanged: if no_skip_unchanged {
                            Some(false)
                        } else {
                            skip_unchanged.then_some(true)
                        },
                        force,
                    },
                    prepare_command,
                    json,
                    github_output,
                },
            ),
            ReleaseCommand::Status {
                github_release,
                check,
                json,
                github_output,
            } => commands::release::status(
                &workspace,
                &commands::release::StatusOptions {
                    github_release,
                    check,
                    json,
                    github_output,
                },
            ),
            ReleaseCommand::Handoff { github_output } => {
                commands::release_finalize::handoff(&workspace, github_output)?;
                Ok(true)
            }
            ReleaseCommand::Finalize { packages, evidence } => {
                commands::release_finalize::finalize(&workspace, &packages, &evidence)?;
                Ok(true)
            }
            ReleaseCommand::Bootstrap { args } => {
                commands::tag::create(&workspace, &args.options())?;
                Ok(true)
            }
        },
        Command::Tag { command } => match command {
            TagCommand::Plan { json, force } => {
                commands::tag::plan(&workspace, json, force)?;
                Ok(true)
            }
            TagCommand::Create { args } => {
                commands::tag::create(&workspace, &args.options())?;
                Ok(true)
            }
        },
        Command::Publish {
            package,
            tag,
            all_untagged,
            dry_run,
            report,
        } => {
            let selector = match (package, tag, all_untagged) {
                (Some(name), None, false) => commands::publish::Selector::Package(name),
                (None, Some(tag), false) => commands::publish::Selector::Tag(tag),
                (None, None, true) => commands::publish::Selector::AllUntagged,
                _ => anyhow::bail!(
                    "specify what to publish: a package name, --tag <tag>, or --all-untagged"
                ),
            };
            commands::publish::run(
                &workspace,
                &commands::publish::PublishOptions {
                    selector,
                    dry_run,
                    report,
                },
            )
        }
        Command::Lockfile { command } => match command {
            LockfileCommand::Refresh { package } => {
                commands::lockfile::refresh(&workspace, package.as_deref())
            }
            LockfileCommand::Pr {
                base,
                branch,
                prepare_command,
            } => commands::lockfile::create_pr(
                &workspace,
                &base,
                &branch,
                prepare_command.as_deref(),
            ),
        },
        Command::Pin {
            packages,
            update,
            check,
            unpin,
        } => {
            let mode = match (update, check, unpin) {
                (false, false, false) => commands::pin::Mode::Pin,
                (true, false, false) => commands::pin::Mode::Update,
                (false, true, false) => commands::pin::Mode::Check,
                (false, false, true) => commands::pin::Mode::Unpin,
                _ => unreachable!("clap conflicts prevent combining pin flags"),
            };
            commands::pin::run(&workspace, &commands::pin::PinOptions { mode, packages })
        }
        Command::Doctor { .. }
        | Command::Init
        | Command::MarkdownHelp
        | Command::Completions { .. }
        | Command::Man { .. } => unreachable!("handled above"),
        Command::Ci { command } => {
            match command {
                CiCommand::Matrix { since, releasable } => {
                    commands::ci::matrix(&workspace, since, releasable)?
                }
                CiCommand::Outputs => commands::ci::outputs(&workspace)?,
                CiCommand::TagPackage { tag, json } => {
                    commands::ci::tag_package(&workspace, &tag, json)?
                }
                CiCommand::Generate { check, force } => {
                    return commands::ci_generate::run(&workspace, check, force);
                }
                CiCommand::Pack { dir } => commands::ci_artifact::pack(&workspace, &dir)?,
                CiCommand::Unpack { dir } => commands::ci_artifact::unpack(&workspace, &dir)?,
            }
            Ok(true)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn homepage_config_uses_recognized_keys() {
        let page = include_str!("../website/src/pages/index.astro");
        let (_, sample) = page.split_once("const configSample = `").unwrap();
        let (sample, _) = sample.split_once("`;").unwrap();
        let config = config::ConfigFile::from_toml(sample).unwrap();
        assert!(config.unknown_keys.is_empty(), "{:?}", config.unknown_keys);
    }

    /// Every visible command must appear in a hand-written website docs page.
    /// reference.md is generated from the CLI itself, so it cannot count.
    #[test]
    fn every_command_is_documented_on_the_website() {
        let docs_dir =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("website/src/content/docs/docs");
        let mut pages = String::new();
        for entry in std::fs::read_dir(&docs_dir).unwrap() {
            let path = entry.unwrap().path();
            if path.file_name().is_some_and(|n| n == "reference.md") {
                continue;
            }
            if path.extension().is_some_and(|e| e == "md" || e == "mdx") {
                pages.push_str(&std::fs::read_to_string(&path).unwrap());
            }
        }
        assert!(
            !pages.is_empty(),
            "no docs pages found in {}",
            docs_dir.display()
        );

        let missing: Vec<String> = Cli::command()
            .get_subcommands()
            .filter(|c| !c.is_hide_set())
            .map(|c| c.get_name().to_string())
            .filter(|name| name != "help")
            .filter(|name| {
                [
                    format!("trellis {name}"),
                    format!("`{name}`"),
                    format!("`{name} "),
                ]
                .iter()
                .all(|needle| !pages.contains(needle))
            })
            .collect();
        assert!(
            missing.is_empty(),
            "commands with no mention in website/src/content/docs/docs \
             (reference.md is generated and does not count): {missing:?}"
        );
    }
}
