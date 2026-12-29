# AGENTS.md

Guidance for agents working in this repository. See [docs/DESIGN.md](docs/DESIGN.md)
for what trellis is and why.

## Product-name capitalization

Use **trellis** in running text and **Trellis** at the start of a sentence and
in document titles. Use sentence case for headings: "Installing trellis", not
"Installing Trellis". This keeps the existing convention without rewriting
CLI output or generated documentation.

- Keep the visual wordmark lowercase: **trellis**.
- Preserve literal spelling in commands (`trellis doctor`), binary and crate
  names, paths, URLs, config keys (`[tools.trellis]`), schema names
  (`trellis.doctor/1`), and environment variables (`TRELLIS_NO_UPDATE_CHECK`).
  Do not capitalize a command just because it starts a sentence or heading.
- Leave published release notes and quoted historical output unchanged.

## Naming: snake_case for everything we control

**Every identifier trellis defines is snake_case.** That covers:

- `[tools.trellis]` config keys — `tag_format`, `needs_deps`, `series_tag_format`
- `--json` object keys — `exit_code`, `duration_ms`, `auto_members`
- `--json` enum values — `member_glob`, `seed_changelog`, `up_to_date`
- `schema` payload names — `trellis.changelog_check/1`, `trellis.version_plan/1`
- `trellis ci outputs` GitHub Actions output names — `version_files`, `series_tags`

The config table lives inside `gleam.toml`, which spells its own settings
`internal_modules`, and snake_case is the Gleam convention generally. One rule
for everything we emit means nobody has to remember which surface uses which.

Two exclusions, both formats trellis does not own:

- **Gleam manifest keys.** Gleam accepts the dev table as `dev-dependencies`
  or `dev_dependencies` (`gleam new` writes the second); trellis reads both —
  see `DEV_DEPENDENCY_TABLES` in `src/gleam.rs`.
- **CLI long flags.** `--no-update-check`, not `--no_update_check`. Kebab is the
  universal convention there and clap's default.

Free-form table keys (`exclude`, `tasks`, `publish.package_tags_overrides`) are the
user's to name; a hyphen in one is not a violation, and `doctor` says nothing
about them.

Config keys released through v0.7.0 keep their kebab-case spelling as a
`#[serde(alias)]`, reported by `doctor` as a deprecation. These come out at 1.0;
new keys never get one.

## Changelog fragments

**Only user-facing product changes need a changelog fragment.** Documentation,
tests, CI, infrastructure, and internal maintenance do not need one unless they
also change user-facing product behavior.

For a product change, add a YAML file in `.changes/unreleased/` named
`<Kind>-<YYYYMMDD>-<slug>.yaml`, with `component`, `kind`, `body`, and `time`.
The audience is a stranger reading the release notes, not the reviewer of your PR.

**This section is about trellis's own changelog, which changie manages — not
about the fragments trellis writes.** The two formats are different and easy to
confuse: changie fragments are YAML keyed on `component`, while trellis's native
engine reads TOML keyed on `package`, `kind`, an optional `category`, and `body`
(`src/changelog.rs`). Everything below applies to this repository's
`.changes/unreleased/`; a Gleam workspace consuming trellis uses the TOML shape,
documented on the [changelog page](website/src/content/docs/docs/changelog.mdx).

Write the body as a `|-` block scalar with a **bolded lead-in sentence**, then
paragraphs:

```yaml
component: completions
kind: Added
body: |-
  **`trellis completions` generates tab-completion for five shells.** Candidates are computed by the binary as you type, so completion offers real package, task, and changelog-kind names from the surrounding workspace.

    Release archives also ship man pages under `man/`.
time: 2026-07-25T18:01:19.474540769-07:00
```

**One line per paragraph. Never hard-wrap a body**, however long the line gets —
the shipped entries run to 500+ characters. cargo-dist copies the version's
CHANGELOG.md section verbatim into the GitHub release body, and GitHub renders
release notes the way it renders comments: every single newline becomes a `<br>`,
unlike a `.md` file in the repo, where it collapses to a space. A body wrapped at
80 columns reads fine in CHANGELOG.md and arrives in the release notes as a
ragged column of short lines. Wrap only *between* paragraphs, with a blank line.

`component` is the subcommand the change belongs to, and renders as a `###`
heading above the `####` kind headings, so a reader can find what changed in
`doctor` without reading the whole release. The list and its render order live in
`.changie.yaml`; `changie new` prompts from it.

**`trellis` is the catch-all,** for a change that genuinely isn't scoped to one
subcommand: the exit-code contract, the global flags, a rule that holds for every
`--json` payload. It sorts first, ahead of the per-command sections.

Reach for it last. A change landing on two or three subcommands wants two or
three fragments, one per command, each saying what that command's payload or flag
actually does — not one `trellis` entry. Splitting usually sharpens the copy,
because the caveats differ per command: `run --json` documents `exit_code` naming
the failed command of a `needs_deps` task, which `exec --json` has no equivalent
of. Used as a bucket for "more than one command", `trellis` stops meaning
anything.

Two ways to get this wrong, neither of which fails the batch:

- **Omitting `component`** renders the entry under an empty `### ` heading.
- **Misspelling one** invents a section rather than erroring — changie does not
  validate the value against the configured list.

changie renders each body as `- {{.Body}}`, one bullet, so every paragraph after
the first needs a 2-space indent to stay inside it. YAML takes the block's
indentation from its **first** line, so write the first paragraph at 2 spaces and
every later one at **4** — that lands as the 2-space markdown indent. A line at
6+ spaces becomes a code block; a line at 2 becomes a sibling bullet.

- The lead-in is one sentence, ≤ ~15 words, naming the command, flag, or key and
  what it now does. For a small change it is the whole entry.
- Keep what a reader acts on: the change, its user-visible consequence, the
  migration, flags and keys by name, and edge cases they can actually hit.
- Cut the design rationale — why this shape, what was rejected, how it is
  implemented. That belongs in [docs/DESIGN.md](docs/DESIGN.md) or the website
  docs. At most one "previously…" clause, where the fix makes no sense without it.
- End a `Major` entry with the concrete migration: old spelling → new, or the
  `jq` change.
- Use current spellings in prose: snake_case keys, "package" not "project".
- 40–90 words for most entries. A `Major` entry may run to ~160, because the
  migration is load-bearing and does not compress — but the extra budget buys
  old→new spellings and reachable edge cases, never rationale.

## Conventions

- **Commits** use [conventional commits](https://www.conventionalcommits.org/):
  `type(scope): description`. Include a body; skip attribution trailers.
- **Tests** come first for bug fixes and new behavior.

## Commands

```sh
just test     # cargo test
just lint     # cargo clippy -- -D warnings (CI gates on this)
just format   # cargo fmt
just docs     # regenerate website/src/content/docs/docs/reference.md and assets/man
just ci       # format, lint, test, build
```

Snapshot tests use [insta](https://insta.rs/): `cargo insta review` after any
change to `src/json.rs`, and read each diff — a snapshot accepted without
looking is a wire-format break accepted without looking.

`website/src/content/docs/docs/reference.md` and `assets/man/` are generated.
Edit the clap definitions, then run `just docs`.

## Releasing trellis

Releases are fully automated, fragment-driven, and hands-off after merge —
acme manages release preparation, while the existing publishers remain
project-owned:

1. Every user-facing product change lands with a changie fragment (`changie new`);
   documentation, tests, and infrastructure alone do not need one. Fragments
   accumulate in `.changes/unreleased/`.
2. On each push to `main`, `release-intent.yml` batches the fragments into a
   release PR that bumps `Cargo.toml`, regenerates `Cargo.lock`, and updates
   `CHANGELOG.md`.
3. Merging the release PR triggers `release-plz.yml`, which creates the
   `v{version}` tag and publishes the crate to crates.io as `trellis-gleam`
   (the `trellis` name itself is taken by an unrelated project — the `[[bin]]`
   in `Cargo.toml` keeps the installed binary named `trellis`).
4. The tag triggers the dist-generated `release.yml`: cargo-dist builds
   binaries for five targets (Linux gnu, macOS, Windows; x86_64 and aarch64),
   generates the shell/PowerShell installers and the Homebrew formula,
   attaches SLSA provenance attestations, and creates the GitHub Release.
   `publish-homebrew-tap.yml` then pushes the formula to
   `tylerbutler/homebrew-tap` using a GitHub App token.

The release workflows expect the `RELEASE_APP_ID` / `RELEASE_APP_PRIVATE_KEY`
secrets (a GitHub App with `contents:write` here and on the tap), plus a
`CARGO_REGISTRY_TOKEN` secret (a crates.io API token with publish access to
`trellis-gleam`) for `release-plz.yml` to publish the crate. After changing
`dist-workspace.toml`, regenerate the release workflow with `dist generate`
and validate with `dist plan`.

## Factory management

`factory/factory.toml` pins acme 0.14.0. Install the project tools with
`mise install`. Acme owns the files listed in `factory/managed-files.json`
and the Changie pin in `mise.toml`; change the factory config and regenerate
instead of editing managed outputs.

Intake and Build-cloud are disabled; no agent workflows are generated.
Do not enable a module only to install staged workflows.
`GH_PAT` is the expected inference and assignment secret, not a configured
credential. Activation needs separate owner approval, credential verification,
an authored `commit-types.json`, and compilation with gh-aw v1.4.8 and
actionlint >=1.7.12. The configured 5000-credit limits and future
`gpt-6.1-sol` builder do not authorize a run.

No compiler or inference credentials are needed while agent modules are off:

```sh
mise exec -- acme sync --check
mise exec -- acme sync
mise exec -- acme doctor
```

Review generated changes before applying sync. CI remains authored;
the ruleset requires its `test` check from GitHub Actions. CI selects stable
explicitly and still checks Rust 1.88. The `replacements` entry in
`.changie.yaml` bumps `Cargo.toml`. Release preparation uses the pinned
Rust toolchain to refresh `Cargo.lock`; manual release runs select the version
from fragment kinds rather than a version override.
