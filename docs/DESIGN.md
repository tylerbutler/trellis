# Trellis — a workspace CLI for Gleam monorepos

**Status:** Phases 1–4 implemented (see §10)
**Working name:** `trellis` — a trellis is the frame a lattice grows on. Subject to bikeshedding.

## 1. Background

Gleam has no native workspace concept. `gleam build`, `gleam test`, `gleam publish`
all operate on a single package directory. A multi-package monorepo like lattice
therefore hand-builds every workspace capability out of bash loops, YAML glue, and
duplicated config. This repo is the reference example of what that costs.

### Inventory of manual wiring in lattice

| Where | What is hand-maintained | Failure mode |
|---|---|---|
| `justfile:18` | Package list, in topological order, as a space-separated string | New package silently excluded from every recipe; ordering rots |
| `justfile` (throughout) | ~15 near-identical `for pkg in {{ packages }}` bash loops | Copy-paste drift between recipes; strictly serial execution |
| `.changie.yaml:50-137` | One project block per package (label, key, changelog path, version-replacement regex) | Forgotten block means a package cannot be versioned or released |
| `.github/workflows/publish.yml:83-92` | `replace-path-deps` name→`gleam.toml` map — a hand-written mirror of the path-dependency graph | Must be updated whenever any package gains a path dep; nothing verifies it |
| `.github/workflows/release.yml:38-62` | 25 lines of inline `sed`/`grep` that patch `manifest.toml` locked versions after version bumps (to avoid `gleam update` tripping Hex rate limits) | Untestable regex logic living inside YAML |
| `.github/workflows/publish.yml:41-65` | Inline retry-with-backoff shell function for Hex rate limits, plus comments encoding *which* gleam commands are safe to run | Institutional knowledge stored in workflow comments |
| `tylerbutler/actions/read-gleam-workspace` | External action that parses `workspace.toml` into projects / version_files / tag→path outputs | Workspace semantics live in a second repo, pinned by SHA in four workflows |
| `DEV.md`, `justfile` header comment | Dependency order documented as prose | Already stale relative to the real graph |
| `examples/` | Special-cased by hand in `format`, `lint`, and its own recipes | Every new "non-package project" needs bespoke recipe edits |

Everything in that table is *derivable* from one file format that already
exists: `gleam.toml` — a `[tools.trellis]` table in the workspace root's
manifest (member globs), plus each member's manifest (name, version, path
dependencies). The design principle of this tool is therefore:

> **Configure nothing that can be derived. Verify anything that must be duplicated.**

## 2. Goals

1. **One binary replaces the glue.** Task fan-out (justfile loops), workspace
   introspection (`read-gleam-workspace`), publish orchestration (`gleam-publish`
   action's path-dep rewriting), and lockfile patching (release.yml bash) become
   subcommands of a single tool that runs identically locally and in CI.
2. **The dependency graph is computed, never declared.** Topological order, publish
   order, `--since` change impact, and path-dep rewrite maps all come from parsing
   `gleam.toml` files.
3. **Generic.** Nothing lattice-specific: any repo with a `[tools.trellis]`
   table in its root `gleam.toml` and `packages/*/gleam.toml` members gets the
   same behavior. Lattice is the first consumer, not the target.
4. **CI-native.** Structured (JSON) output for GitHub Actions matrices and outputs,
   so the four workflows shrink to thin triggers.
5. **Fail loudly on drift.** A `doctor` command validates every invariant that today
   is enforced only by hope.

### Non-goals

- **Not a build system.** No caching, no incremental compilation, no artifact
  hashing. `gleam` does the building; trellis decides *where* and *in what order*
  to run it. (If Gleam ever grows native workspaces, trellis's task layer should
  become obsolete and its release layer should still work.)
- **Not a changelog engine (initially).** changie's project mode works well; we
  wrap and generate for it rather than reimplement it. See §7.
  *(Revised pre-release: trellis now IS the changelog engine — §7 explains
  why the wrap was retired before it shipped.)*
- **Not a general task runner.** Trellis fans a task out across members; it does
  not own a repo's chores. `just` remains fine for everything unrelated to the
  workspace (the justfile shrinks; it doesn't have to die). Whether tasks can
  depend on *each other* is a separate question, and an open one — see
  "Deferred" below.
- **GitHub is the only forge trellis integrates with.** This is a statement of
  what 1.0 supports, not a closed door. `release pr` and `tag create
  --github-release` talk to the GitHub REST API (a minimal client in
  `src/github.rs`; the gh CLI survives only as a fallback token source); the
  workspace, graph, version, and publish layers are forge-agnostic and never
  touch one. The dependency is confined to release orchestration — a single
  client and a handful of call sites — so another forge is a tractable
  addition rather than a rewrite. No such support is promised at 1.0.

### Deferred — decided *not yet*, not *no*

These are open questions rather than rejected ones. They are listed so that 1.0
users can tell the difference: the non-goals above are answers, and these are
not yet answered. Each would be additive if it lands, so deferring costs nothing
but the ambiguity this list removes.

- **Fixed/linked version groups.** Packages that version together — one shared
  version for the workspace, or for a named subset. Every version is currently
  computed independently from that package's own fragments. Ripple bumping
  (§5) already covers the *correctness* problem this would also solve: a
  dependent left unbumped resolving two different ways on Hex. What remains is
  the presentation property, and it has to answer for per-package changelogs
  and `{name}-v{version}` tag formats before it can ship. `fixed = [...]` would
  be additive configuration whenever it is decided.
- **Watch mode.** `trellis run test --watch`. Not covered by "not a build
  system" — that non-goal is about caching, and watching is scheduling.
  External watchers (`watchexec -- trellis run test`) compose with trellis
  today; whether trellis should grow its own is undecided.
- **Task dependency graphs.** `needs = ["build"]` — one task requiring another
  to run first. Note that the existing `needs_deps` is not a precedent for it:
  `needs_deps` is a precondition of the workspace model (dependencies have to
  be on disk before any task can run in that package), not an edge between two
  tasks. The line between task fan-out and task running is exactly what is
  undecided here.

## 3. Design overview

```
      gleam.toml [tools.trellis]       packages/*/gleam.toml
                  │                            │
                  └────────┬───────────────────┘
                           ▼
                  ┌─────────────────┐
                  │ workspace model │  members, graph, versions
                  └────────┬────────┘
        ┌──────────┬───────┼─────────┬──────────────┐
        ▼          ▼       ▼         ▼              ▼
     run/exec   list/graph  version  publish      doctor
     (tasks)    (introspect) (bump+  (rewrite,    (invariant
                             lockfix) order,retry) checks)
```

A single Rust binary (`trellis`, see §9 for the language decision). Every command
starts by loading the **workspace model**:

1. Find the workspace root by walking up from the current directory to the
   first `gleam.toml` with a `[tools.trellis]` table (so commands work from
   inside a package, like `git` or `cargo` — member manifests along the way
   are skipped, and a `[tools.trellis]` table in a member manifest is a
   doctor error because it would hijack this walk). When no manifest up the
   tree has the table, trellis runs configless: the enclosing git repository
   root becomes the workspace root with an entirely defaulted configuration.
   An unparseable ancestor manifest blocks this fallback — it may be the
   intended root hiding behind a syntax error, and guessing would silently
   change discovery modes.
2. Expand `members` into package directories. Literal entries resolve directly;
   wildcard entries use repository-aware traversal and retain only directories
   containing `gleam.toml`. When `members` is omitted (or there is no config at
   all), members are auto-discovered instead: every non-gitignored `gleam.toml`
   in the repository — tracked or untracked, outside `build/` — marks a member.
   Parse each manifest for `name`, `version`, and dependencies. The reserved
   `@members` exclusion key removes directories from membership entirely
   (committed test fixtures, say, which gitignore cannot hide). A config-only
   root manifest (no `name`) is never itself a member.
3. Build the dependency graph from path dependencies between members. Reject cycles
   and path deps that point outside the workspace with a clear error.
4. Compute the topological order once; every other command consumes it.

## 4. Configuration

The `[tools.trellis]` table of the root `gleam.toml` is the single source of
configured truth, and stays small. There is no separate config file: the
workspace marker lives in the manifest format the ecosystem already uses
(the root manifest may be config-only or also a regular package). The table
itself is optional — configuration is a graduated ladder: no config at all
(git-inferred root, auto-discovered members), a table without `members`
(auto-discovery plus exclusions, tasks, and release settings), or explicit
`members` globs pinning the set down. Schema (everything optional, with the
defaults shown; omitting `members` auto-discovers, an explicitly empty list
is an error):

```toml
# gleam.toml at the workspace root
[tools.trellis]
members = ["packages/lattice_*", "examples/*"]
# Glob arrays matched against member paths and scoped by task. The reserved
# @release key covers changelog, versioning, tagging, and publishing; the @
# prefix keeps special keys from ever colliding with a task name.
exclude = { docs = ["examples/*"], "@release" = ["examples/*"] }

# Custom tasks, available to `trellis run <name>`. Built-in verbs (build, test,
# check, format, docs, deps, clean) need no declaration.
[tools.trellis.tasks.lint]
command = "gleam run -m glinter"
needs_deps = true            # run `gleam deps download` first if not cached

[tools.trellis.publish]
# Which tags a release maintains per package, one entry per tag. `exact` keeps
# the whole version and is immutable; `major` (v1) and `minor` (v1.2) truncate
# it and move, re-pointed at each release in the series. Levels, not templates:
# the closed vocabulary is what keeps a tag invertible in `ci tag-package` and
# two entries from colliding at an unreleased version. The overrides map picks
# the list per member, as globs matched against member paths.
package_tags = ["exact"]
package_tags_overrides = { "packages/lattice_cli" = ["exact", "minor"] }
# `exact` substitutes into the first, every series level into the second.
# {version} and {series} are derived, never written by hand. series_tag_format
# requires {name}; use repository_tag_* for a repository-wide tag.
exact_tag_format = "{name}-v{version}"    # lattice_core-v1.1.0
series_tag_format = "{name}-v{series}"    # lattice_core-v1.2, lattice_cli-v0.4
# Optional repository-wide moving tag, anchored to one package's version.
# All three keys are required together, or left out together.
repository_tag_package = "lattice_cli"
repository_tag_format = "v{series}"
repository_tags = ["minor"]
# How a path dep is rewritten to a Hex requirement at publish time, from the
# dependency's current version X.Y.Z:
#   minor  → ">= X.Y.Z and < (X+1).0.0"   (default)
#   patch  → ">= X.Y.Z and < X.(Y+1).0"
#   exact  → "== X.Y.Z"
path_dep_requirement = "minor"
retry = { attempts = 5, initial_delay = "30s", multiplier = 2 }
# Per-package release lifecycle (§4.1): which of changelog/version, git
# tags/releases, and Hex publish a member participates in.
[tools.trellis.publish.lifecycle]
default = "hex"
packages = { "packages/experimental/**" = "workspace", "packages/providers/**" = "git_only" }

[tools.trellis.changelog]
# Native engine (§7): fragments in <dir>/unreleased/, version sections in
# <dir>/<package>/, per-package CHANGELOG.md assembled from them. All
# format values are minijinja templates. Everything below is the default.
dir = ".changes"
header_format = "# {{ name }} changelog"
version_format = "## v{{ version }} - {{ date }}"
kind_format = "### {{ kind }}"
change_format = "- {{ body }}"
kinds = [
  { label = "Initial Release", bump = "major" },
  { label = "Breaking", bump = "major" },
  { label = "Removed", bump = "major" },
  { label = "Added", bump = "minor" },
  { label = "Changed", bump = "minor" },
  { label = "Deprecated", bump = "minor" },
  { label = "Fixed", bump = "patch" },
  { label = "Performance", bump = "patch" },
  { label = "Security", bump = "patch" },
  { label = "Dependencies", bump = "patch" },
]
# The kind given to the entries generated when a workspace dependency bumps,
# and the template for one such entry's body. The kind must name one of `kinds`.
dependency_kind = "Dependencies"
dependency_body = "Updated {{ dependency }} to {{ dependency_version }}"
# A second grouping axis, rendered above `kinds` and carrying no bump — the
# sections of a package, such as the subcommands of a CLI. Empty (the default)
# switches it off. With it on, kind headings drop to `####` unless `kind_format`
# says otherwise, and entries naming no category trail under
# `uncategorized_label`.
categories = []
category_format = "### {{ category }}"
uncategorized_label = "Other"
```

### 4.1 Release lifecycle

A member's release lifecycle decides how much of the release pipeline it
participates in — resolved to one of three states, from least to most
capable:

| Lifecycle | Changelog/version | Git tags/releases | Hex publish |
| --- | --- | --- | --- |
| `workspace` | no | no | no |
| `git_only` | yes | yes | no |
| `hex` | yes | yes | yes |

Resolution, per member, in order:

1. Start from `publish.lifecycle.default` (itself defaulting to `hex`).
2. Apply the legacy `exclude.@release` mapping to `workspace`, when the member
   matches one of those globs — the same boundary trellis has always drawn,
   read as the lifecycle model's most restrictive state.
3. Apply an explicit `publish.lifecycle.packages` glob, when matched — this
   takes precedence over both of the above, which is what lets a package
   graduate from `workspace` to `git_only` to `hex` without moving directories
   or rewriting exclusions. A member matched by explicit globs resolving to
   more than one distinct lifecycle is a deterministic `doctor` error;
   matching several globs that agree on the same lifecycle is fine.

`Member.lifecycle` is the resolved value; `Member.releasable` remains a
derived compatibility boolean (`lifecycle != workspace`) so the existing
changelog/version/tag/release call sites, and the `--releasable` selection
filter, need no change — `git_only` and `hex` both count. `publish` alone
needs the finer distinction, since only `hex` ever reaches Hex; it selects
`lifecycle == hex` directly, and the path-dependency rewrite's version map is
built from `hex` members only, so a Hex package referencing a non-Hex runtime
dependency fails safely rather than publishing something unresolvable.

**Dependency availability** replaces the old binary "no releasable member
depends on an unreleasable one" rule with an ordered capability check on
runtime (`[dependencies]`, not `[dev-dependencies]`) path deps: a dependency
must be at least as capable as its dependent — `hex` may depend only on `hex`;
`git_only` may depend on `git_only` or `hex`; `workspace` may depend on
anything. Dev-only path deps are exempt, since a dev dependency never ships in
any distribution regardless of lifecycle. `doctor`'s `release_boundary` check
keeps its identifier, reporting both packages' lifecycles and why the
dependency would be unavailable in the dependent's distribution.

Wildcard discovery honors repository `.gitignore` files at every level and
`.git/info/exclude`, but only when the workspace is in a Git repository. It
ignores global `core.excludesFile` rules, for reproducibility, and generic
`.ignore` files; hidden paths are traversed, symlinks are followed, and
the `.git` directory itself is skipped. Literal member entries (those without
`*`, `?`, or `[`) bypass ignore status and are resolved directly.
`[tools.trellis.exclude]` is separate: task and `@release` exclusions filter
the discovered member set afterward and never prune traversal.

Notably absent, because derived: package lists, dependency order, per-package
changelog wiring, version-file maps, path-dep rewrite maps, tag→package
mappings.

### 4.2 The manifest seam

Trellis reads exactly four things out of a member's manifest:

1. **Membership** — the file's presence is what makes a directory a member.
2. **Identity** — its name.
3. **Version** — the field a bump rewrites.
4. **Dependency edges** — path deps, which become the graph.

Everything else trellis does is computed from those four, and is therefore
language-agnostic: the changelog engine, `version plan`/`apply`, exact and
series tags, GitHub Releases, `release pr`, the scheduler, `ci matrix` and
`ci outputs`. The `git_only` lifecycle already *is* the publishing model for a
registry-less package type — changelog → version → tag → GitHub Release.

`[tools.trellis.adapter]` redefines the first three for a different manifest
format, and deliberately leaves the fourth undefined:

```toml
[tools.trellis.adapter]
manifest = ".claude-plugin/plugin.json"   # membership; extension picks format
name = "name"                             # identity, dotted field path
version = "version"                       # bump target, dotted field path
```

No `deps` key means a flat graph, and every consumer of the graph degrades
cleanly rather than specially: topological order is member order, ripple bumps
never fire, and the path-dep rewrite is unreachable. That is the whole reason
the adapter is four keys rather than a subsystem — declaring dependency edges
in an arbitrary manifest format is the expensive half, and no motivating
repository needs it yet.

Two consequences follow from the seam rather than from configuration. A
workspace whose members are not Gleam packages usually has no `gleam.toml` for
the `[tools.trellis]` table to live in, so a root `trellis.toml` is a second
config home. The native Gleam backend requires its configuration in `gleam.toml`;
`trellis.toml` without an adapter is a load error, including in `doctor`.
The selected backend determines this rule, not the presence of an unrelated
Gleam manifest. Both files carrying the table remains an error, and configless
Gleam discovery is unchanged. And the lifecycle ladder tops out one rung lower: `hex` under
an adapter is a configuration error, not a runtime refusal, so it is caught
once at load rather than at each of `publish`'s four gates.

The write side is where the seam costs something real. A `gleam.toml` bump has
always been surgical — `toml_edit` with the original value's decor cloned onto
the replacement — because a manifest is a file its owner reads. That promise
has to hold for JSON and YAML too, and neither has a `toml_edit`. `src/manifest.rs`
gets it from the fact that YAML 1.2 is a strict superset of JSON: one
`saphyr-parser` event walk locates the target scalar's span in both formats,
and the edit is a byte splice. Two of that parser's guarantees do not survive
contact — `Marker::index` is a char index despite its doc comment, and a quoted
scalar's `span.end` in block context runs to end-of-line, comment included — so
only the start marker and the scalar style are trusted, and the extent is
re-lexed from there.

## 5. Command surface

### Introspection

```
trellis list [--json] [--since <ref>] [--with-dependents] [--releasable]
trellis graph [--format text|dot|mermaid|json]
trellis info <package> [--json]
```

- `list` prints members in topological order — this alone replaces `justfile:18`.
  Text output is two columns, name and resolved lifecycle; `--releasable`
  filters to `git_only` and `hex` members, i.e. the set that
  changelog/version/tag commands operate on (`publish` narrows further, to
  `hex` alone).
- `--since origin/main` filters to packages owning changed files (diff paths mapped
  to package directories); `--with-dependents` adds the reverse-dependency closure.
  This is the primitive behind "only test what a PR touched."
- `graph --format mermaid` keeps DEV.md's dependency diagram generated instead of
  hand-drawn.

### Task running

```
trellis run <task> [pkgs...] [--since <ref>] [--target erlang|javascript|all]
                   [--strict] [--serial] [--keep-going]
trellis exec [pkgs...] -- <command...>
```

- Built-in tasks map 1:1 onto gleam verbs: `build`, `test`, `check`, `format`
  (`--check` variant), `docs`, `deps`, `clean`. Custom tasks come from `[tasks]`.
  Any built-in or custom task may have a same-named entry under
  `[tools.trellis.exclude]`; excluded member-path globs are removed after normal
  CLI package selection. The reserved `exclude.@release` key defines the
  releasable set; its `@` prefix keeps it from ever colliding with a task name
  (task names may not start with `@`).
- Scheduling is **graph-parallel by default**: a package runs as soon as its
  workspace deps have finished, up to `--jobs N`. Output is streamed with a
  `pkg ▏` prefix. Interactive terminals keep active packages in live progress
  rows and use stable, hash-derived colors for package names; pipes and CI keep
  the plain prefixed stream. A summary table follows. The justfile's serial
  loops become the `--serial` fallback.
- `--target all` runs the task once per target, replacing the `*-js` recipe
  duplication (`test-js`, `build-strict-js`, …).
- Compound flows stay in just as one-liners, e.g.
  `ci: trellis run format --check && trellis run check && trellis run lint && trellis run test && trellis run build --strict`.

What this replaces: every bash loop in the justfile (~180 of its 240 lines).

### Changelog & versioning

```
trellis changelog new [--package <pkg>] --kind <kind> --body <text>
trellis changelog check --base <sha> --head <sha> [--format text|json|github]
trellis version plan [--json]                     # dry-run: what would be bumped
trellis version apply                             # batch + merge + lockfile patch
```

- The engine is native (§7). Fragments are TOML files in
  `.changes/unreleased/` (`package`, `kind`, `body`, and an optional
  `category`); `changelog new` writes one non-interactively. There is no
  per-package changelog wiring to generate or keep in sync — the lattice
  failure mode of "forgotten config block means a package cannot be released"
  has no equivalent, because there is no config block.
- `changelog check` replaces the changie-check glue: map the base..head diff to
  packages, decide which need fragments, emit JSON (`has_entries`, `needs_entry`,
  `preview`, per-package detail) for the PR workflow's sticky comment. Invalid
  fragments (unknown package, kind, or category, empty body) fail the check.
- `version apply` is the release step: per pending package, compute the next
  version from the fragments' kinds (largest bump wins), render the version
  section (minijinja), store it under `.changes/<package>/`, reassemble the
  package's CHANGELOG.md newest-first, bump `gleam.toml` with a surgical
  toml_edit patch (no regex replacements), then **patch `manifest.toml` locked
  versions of workspace-internal deps directly** — the exact logic of release.yml's
  `post-batch-command`, but implemented as tested code with a TOML parser instead
  of `sed`, and still zero Hex network calls (that constraint is load-bearing:
  `gleam update` per package trips Hex rate limits on shared runners).
- **A bump ripples to the reverse-dependency closure.** A path dep carries no
  version in the repo; it becomes a Hex requirement only at publish time,
  derived from the dependency's version *then* (§5, publish). So a dependent
  left unbumped would let one published version resolve two different ways
  depending on when it was fetched. Dependents bump by the `dependency_kind`
  bump (patch by default) and get a generated entry of that kind; a package's
  own larger bump still wins. The sweep is one forward pass over the
  topologically ordered member list, so transitivity is free and a ripple
  naturally stops at an `@release`-excluded member rather than skipping it.
  The generated entries are ordinary `Fragment` values that never touch disk —
  modelling them as fragments means `next_version` and `render_section` need no
  special case at all.
- **CHANGELOG.md is generated, so adoption has to be explicit.** Reassembling
  from `.changes/<package>/` alone would delete the history of any package that
  had a changelog before trellis. On a package's first release the body below
  the header is captured verbatim as one section, dated by the newest version
  its headings mention. Verbatim and once-only: no heading parsing to get wrong,
  and afterwards the file is fully generated. `doctor` surfaces the pending
  capture (check 6) so it never lands unannounced mid-release.

### Release & publish

```
trellis release bootstrap [--dry-run] [--push] [--github-release]
trellis tag plan [--json]        # packages whose gleam.toml version has no tag yet
trellis tag create [--push] [--github-release] [--dry-run]
trellis publish <pkg | --tag <tag> | --all-untagged> [--dry-run] [--report <path>]
trellis lockfile refresh [--package <pkg>]
```

- **`release bootstrap`** is `tag create` under the release umbrella, for the
  repository *adopting* trellis: versions and CHANGELOGs are already right,
  only the tags (and, pre-1.0, the accompanying GitHub Releases) are missing.
  Where `release pr` → `tag create --github-release` is the steady-state loop
  (bump from fragments, then tag what the PR merged), bootstrap skips straight
  to the tagging step — no version bump, no unreleased changelog fragments:

  ```sh
  trellis release bootstrap --dry-run --github-release   # preview every tag + release
  trellis release bootstrap --github-release             # create and push them
  ```

  From then on, `release pr` and `tag create --github-release` (§6) take over;
  bootstrap has nothing left to reconcile once every current version is
  tagged.
- `tag plan/create` replaces the auto-tag workflow's core: compare each
  releasable member's
  `gleam.toml` version against existing `{name}-v{version}` tags, create missing
  tags in topological order, optionally create GitHub Releases with the matching
  CHANGELOG section as the body. `--dry-run` walks the same code path and prints
  `would tag/push/…` at each mutation point instead of mutating. When pushing,
  every planned exact tag is checked for a local/remote conflict before any of
  them are touched — one package's immutable tag disagreeing with origin fails
  the whole run rather than half-tagging the rest, in dry-run or for real.
- A member may instead (or also) carry a **series tag** — `{name}-v{series}`,
  where the series is the version truncated at each level `package_tags` lists:
  `major` to one part, `minor` to two. It is the one ref trellis rewrites: each release in the series
  force-moves it to the release commit and force-pushes it, so consumers can
  pin a series rather than chase patch tags. Divergence between local and
  origin is the normal state for a moving tag, so the divergence check that
  guards exact tags does not apply. Three consequences fall out of a tag that
  names no particular version: it never carries a GitHub Release (which would
  silently retarget), `publish --tag` refuses it (`ci tag-package` still
  resolves it, so CI can route on it), and a `series`-only workspace releases
  through `--all-untagged` rather than a tag-push trigger. A series tag moves
  only when its own package's manifest version changes, so one package's
  release never drags another's forward. `package_tags` sets the list for the
  workspace; `package_tags_overrides` sets it per member.
- A **repository tag** is separate repository metadata, anchored to one
  releasable package and independent of every package's list. Its current series
  comes from the anchor's stable manifest version. An existing tag moves only
  when that manifest version differs from the anchor manifest stored at the
  tag; exact package tags are not a release signal. Entering a new series
  creates a new tag and preserves the old one. Repository tags are mutable,
  get no GitHub Release, and never participate in `publish --tag` or
  `ci tag-package` resolution. `series_tag_format` requires `{name}`; use the
  repository tag keys for a repository-wide series tag.
- `publish` performs, per package:
  1. **Idempotency check** — skip the exact version if it is public. Report mode
     also checks staged uploads and public docs. Absence from the public index
     does not rule out a staged release.
  2. **Validate** — `gleam format --check`, `gleam deps download`,
     `gleam build --warnings-as-errors`, `gleam test`. Only the download
     can retry, so a flaky test cannot pass on a second attempt.
  3. **Rewrite path deps** — for each workspace-internal path dep, substitute the
     Hex requirement derived from that dep's *current* `gleam.toml` version per
     `path_dep_requirement`. The rewrite map is computed from the graph — the
     hand-maintained `replace-path-deps` list in publish.yml disappears.
  4. **Publish** — download dependencies again if the rewrite changed them,
     then run `gleam publish --yes` once. Only `--report` can retry an
     upload, and only after confirming it did not take effect.
  5. **Restore** — undo the `gleam.toml` rewrite and return `manifest.toml` to
     its state before validation, removing it if Gleam created it.
- `--report <path>` records a content match, not authorship. Gleam can exit
  successfully without uploading, and Hex can stage an upload. Require native
  package and docs milestones plus a public release with docs. Verify the
  downloaded tarball against the release's outer SHA-256 and its contents
  against the uploading child's inner checksum. Do not rebuild the archive
  or add a marker. Retry a write only after a transient spawn failure or an
  explicit rate-limit rejection of that step. A lost response permits reads
  only, even if the version is still absent.
- Report mode uses Gleam's `HEXPM_API_KEY` to check release and docs stages
  before writes and after native calls. A pending release blocks dependents,
  including dependencies rewritten through a bundle. Pending docs on a public
  release do not. Continue independent packages. Exit 1 for pending work or
  3 for any failure or uncertainty. On rerun, check Hex again rather than
  trusting an earlier report. Approved uploads must be public; rejected or
  expired stages require intervention. Serialize publishers and reuse the key:
  Hex can hide other credentials' stages, and reads cannot lock a later write.
- `--tag lattice_core-v1.2.0` resolves a pushed tag to (package, path, version) and
  refuses to publish if the tag version ≠ `gleam.toml` version — this replaces
  `read-gleam-workspace`'s tag mapping *and* adds the missing validation.
- `--all-untagged` publishes every package whose version isn't on Hex yet, in
  topological order — enables collapsing per-tag publishes into one run (§8).
- `lockfile refresh` scopes `gleam deps download` to the just-published package,
  encoding the "don't refresh the whole workspace or you'll get rate-limited"
  rule from publish.yml:124-133 as behavior instead of a comment.

### Publish-time source bundling

`publish.bundle` maps a releasable package's exact name to its direct
non-Hex runtime dependencies. Owners may be `hex` or `git_only`, never
`workspace`. The runtime workspace graph determines the transitive private
closure. Hex dependencies remain external requirements. Bundling does not
change package discovery, development builds, release lifecycles, or module names.

Opted-in Hex publishers validate and publish an owned temporary package rather
than rewriting the checkout. The combined manifest removes bundled
dependencies, merges identical external requirements, and preserves effective
internal-module patterns and required Erlang applications. Differing
requirements, source/module collisions, or visibility changes are errors;
trellis neither solves requirement intersections nor rewrites source imports.
Native Erlang and JavaScript sources retain their relative paths. OTP startup
modules and private `priv` resources require a separate package identity and
are rejected. Attributed licence notices use a standard `LICENCE` filename
because Gleam's exporter excludes arbitrary per-package notice filenames.

For Hex owners, `doctor` applies the same preparation checks without producing an artifact.
`changelog check` maps bundled-source changes to every containing publisher,
whose fragments determine its release. This preserves the existing fragment
and version contracts without adding releases for workspace-only packages.
The ordinary, unconfigured publish path stays unchanged.

Git-only bundles retain repository paths and package identities. They require
explicit selection of direct `workspace` runtime dependencies; independently
released Git-only and Hex dependencies remain available without bundling.
Doctor validates graph coverage, not a flattened Hex package, so Hex-only
source-merging and application-identity restrictions do not apply. The
containing Git-only owner receives changelog attribution for bundled changes,
but workspace dependencies remain outside independent versioning and tagging.
Artifact creation stays with the repository's release workflow, which must
preserve every required dependency path. All publish selectors remain
Hex-only; bundle membership never grants publication capability.

Preserved names can conflict when a consumer installs independently bundled
packages with overlapping modules. Real archive tests compile an extracted
Hex package through a fresh consumer on Erlang and JavaScript; they do not
claim to predict another consumer's dependency graph or dynamic OTP lookups.

### Dependency pinning

```
trellis pin [pkgs...]            # resolve symbolic git refs to SHAs, record intent
trellis pin --update [pkgs...]   # re-resolve each recorded intent to its latest SHA
trellis pin --check [pkgs...]    # fail if a pinned SHA is not reachable from its tracked ref
trellis pin --unpin [pkgs...]    # restore the symbolic refs
```

The consumer half of series tags. A release force-moves `{name}-v{series}`
tags so that consumers can track a series (§4); `pin` gives those consumers
the ratchet workflow for gleam git dependencies. A mutable ref (`ref =
"lattice_core-v1"`) is readable but not reproducible: the tag moves, and a
re-resolve follows it silently. An immutable ref (`ref = "a1b2c3d"`) is
auditable but loses the intent, so nobody knows what to bump it to. `pin`
keeps both in `gleam.toml`, in the same style as
[ratchet](https://github.com/sethvargo/ratchet) does for GitHub Actions:

```toml
[dependencies]
lattice_core = { git = "https://github.com/x/lattice", ref = "4f2a9c81…", path = "packages/lattice_core" } # trellis:pin lattice_core-v1
```

- `pin` scans `[dependencies]` and `[dev_dependencies]` (or `[dev-dependencies]`) of the selected
  members for git requirements whose `ref` is not a full commit SHA. It
  resolves each with `git ls-remote <url> <ref>` — no clone, any host,
  authentication through git's own credential machinery — then rewrites `ref`
  to the SHA and appends the `# trellis:pin <ref>` comment. `toml_edit`
  preserves the rest of the file byte for byte, the same surgical approach as
  the `manifest.toml` version patching (§9).
- The comment is the record of intent. It lives on the dependency's own line,
  so it survives copy-paste between manifests and needs no separate table
  that could orphan when a dependency is removed. A pinned dependency whose
  comment is deleted simply stops updating — safe by default.
- `--update` re-resolves every `# trellis:pin` comment and rewrites the SHAs
  that moved. The result is a plain `gleam.toml` diff to review, which is the
  point: following a series becomes a deliberate, visible bump instead of a
  silent re-resolution.
- `--check` verifies that each pinned SHA is an ancestor of (or equal to) the
  commit its tracked ref points at now. A SHA no longer reachable from its
  ref means the tag or branch was force-moved past it — the supply-chain
  signal this exists to catch. `doctor` runs the same check as a warning;
  `pin --check` exits non-zero for use as a CI step.
- After a rewrite, the locked commit in `manifest.toml` is stale. `pin`
  patches it surgically rather than running `gleam update`, consistent with
  the rate-limit posture of `lockfile refresh`.
- Prerelease refs and semver-range tracking (`v1.*`) are out of scope: series
  tags already give every level a stable name to track.

### CI glue

```
trellis ci matrix [--since <ref>] [--json]   # {"include":[{"name","path","version"},…]}
trellis ci outputs                            # packages/version_files/etc. as GHA outputs
trellis ci generate [--check] [--force]       # write the [tools.trellis.ci] workflows
trellis ci pack|unpack <dir>                  # hand qualified files to the publish job
```

Emits the exact structures workflows consume, replacing every
`read-gleam-workspace` call site. `--since` gives affected-only CI matrices
for free.

### Validation

```
trellis doctor
```

Checks, each of which is an unenforced invariant in lattice today:

1. Member globs resolve to ≥1 directory; every member has a parseable `gleam.toml`.
2. Every path dep between members stays inside the workspace; graph is acyclic.
3. Unreleased changelog fragments parse and reference a releasable package and
   a configured kind. (Originally ".changie.yaml projects are current, --fix
   regenerates" — the native engine deleted the generated file entirely.)
4. Each releasable member's `gleam.toml` version ≥ its latest CHANGELOG version,
   and each has a changelog file where expected.
5. `manifest.toml` locked versions of workspace-internal deps match those deps'
   actual `gleam.toml` versions (catches a missed lockfile patch).
6. Every task exclusion glob and `publish.lifecycle.packages` glob matches at
   least one member (catches typos), and every member's runtime
   (`[dependencies]`) path deps are available at its release lifecycle: a
   dependency must be at least as capable as its dependent (§4.1) — a `hex`
   package cannot require a package that will never exist on Hex, and neither
   `hex` nor `git_only` may depend on a `workspace`-only one.
7. Tag-format collisions (two members whose names would produce ambiguous
   tags), for series tags as well as exact ones. `series_tag_format` requires
   `{name}`, so every package series tag remains invertible.

`doctor` is the CI tripwire for the duplication that can't be eliminated. Today,
publish.yml's `replace-path-deps` being one package short would only be discovered
when a published package fails to resolve on Hex; under trellis the list doesn't
exist, and everything that still must be duplicated is checked on every PR.

### Scaffolding

```
trellis new <name> [--template lib]
```

Creates `packages/<name>` with a `gleam.toml` pre-filled from workspace metadata
(licence, repository, gleam constraint copied from siblings), a stub test, and
runs `changelog sync`. Adding a package becomes one command instead of edits to
five files.

> `trellis new` shipped as designed here but was removed before 1.0: it saw
> no real use, and `gleam new` plus `doctor --fix` covers the workflow. It
> can return post-1.0 if real scenarios appear.

## 6. The release pipeline, before and after

Current flow (five workflows, two external action repos):

```
PR merge → release.yml:  read-gleam-workspace → changie-release action
                          → 25 lines of inline bash to patch manifests
         → release PR
PR merge → auto-tag.yml:  external reusable workflow reads workspace.toml,
                          creates per-package tags, waits on Publish runs
tag push → publish.yml:   read-gleam-workspace maps tag→path,
                          inline retry bash validates,
                          gleam-publish action rewrites hand-listed path deps,
                          lockfile-refresh job opens a follow-up PR
```

With trellis, each workflow keeps its trigger and becomes a few commands:

```yaml
# release.yml (on push to main)
- run: trellis version apply            # batch, merge, patch lockfiles — no bash
- run: trellis release pr               # create-or-update the release PR via the GitHub API

# auto-tag.yml (on release-PR merge)
- run: trellis tag create --github-release

# publish.yml (on tag push '*-v*')
- run: trellis publish --tag "$GITHUB_REF_NAME"
- run: trellis lockfile refresh --package "$(trellis ci tag-package)"
```

An alternative worth considering once trellis exists: drop per-package tags as the
publish *trigger* entirely — on release-PR merge, run `trellis publish
--all-untagged` (idempotent, topologically ordered, one workflow run instead of N),
then `trellis tag create --github-release` to record what shipped. Tags become an
artifact of publishing rather than its trigger, and the auto-tag "wait for the
Publish workflow" coupling disappears. This is a policy change for lattice, not a
requirement of the tool; both shapes are supported.

### Candidate publication in Gleam workspaces

The generated publish workflow implements the publish-then-tag shape for
Gleam/Hex, separately from trellis's own Cargo pipeline. `release pr` shares
the version override parser and uses the same overrides for planning and
application. Each candidate is regenerated from its selected base. Source
fragments move into immutable candidate archives; promotion rolls up the
archives for the current stable target and any new unreleased fragments.

Release preparation can opt into pending-request resumption, committed
candidate-mode continuation, and unchanged-content skipping. Successful
preparations remove obsolete `<changelog.dir>/release.toml` metadata.
The pending PR's manifests supply the candidate mode and proposed versions.
The release commit records which targets are fixed, not their version numbers
or original bump rules. Automatic targets and dependency bumps are recalculated
from the full current fragment set on the selected base. For older heads without
this record, an exact replay from the common ancestor identifies automatic
plans; a mismatch keeps the old targets. An old explicit override that matches
the replay cannot be distinguished from a derived target.

Explicit package overrides replace matching targets; a new workspace-wide bump
recalculates them all. Resuming a workspace-wide bump keeps its proposed targets
but does not apply the old rule to new packages. Promotion retains targets for
stable joining packages. An automatic candidate can change its stable target
under the same label before it merges. Committed candidate series and explicit
retargeting remain subject to the existing series guards.
Only same-repository open PRs can supply pending versions.
The selected immutable head, its common ancestor with the base, and source
versions are validated before replacement. Release-input identities are
computed from Git trees instead of stored in a generated file.

Automatic continuation never promotes and never advances from unchanged
release inputs. Candidates use verified parsed-manifest and release-section history,
with a separate baseline per package. Comparisons use post-application trees
so archive consumption and generated versions are not new release input.
Relevant fragments, source/runtime files, and release configuration count;
bundle ownership is resolved on both baseline and current trees. Missing
history or inconsistent versions is an error, not an inferred mode or no-op.
An explicit pin changes the pending request even if its version matches the
automatic plan, so the unchanged check includes target provenance.

`release pr --json` and `--github-output` report `prepared`, `unchanged`, or
`no_changes`, with the package plan and available PR identity. They do not
authorize publication or replace workflow concurrency/publication gates.

`release pr --prepare-command` is a CLI-only generation and validation boundary.
It runs a caller-supplied shell command at the workspace root after version
application and before staging or committing. Its output goes to stderr;
failure prevents trellis from committing, pushing, or mutating a PR.
Selected versions and detached HEAD must remain unchanged by the command.
Local files remain available for inspection after failure.

Unchanged native inputs do not prove external generated files are valid.
With a prepare command, the unchanged path validates the selected pending
head directly instead of reapplying versions or regenerating from the base.
Repairs become a commit on that head, preserving its other files and PR identity.
A clean result needs no commit or remote mutation. Both paths retain the
remote SHA captured before command execution; PR checks and the explicit
push lease reject concurrent changes. An unchanged merged candidate without
a pending PR validates the base but requires explicit `--force` preparation
if files need repair. No eligible release plan means no command execution.
This boundary does not add a persisted preparation marker or generator cache.

### Generated workflows and release completion

`ci generate` writes two workflows and nothing else: the PR gate, which hardly
varies between repositories, and the release pipeline, which is easy to get
wrong. Build and test CI varies too much to own. The files carry no package
names, for the same reason the workspace has no member list: they would drift.

**Pins belong to the file.** Dependabot and ratchet edit action pins in place,
so drift detection renders the template with the pins already in the file. The
trellis version is treated the same way, which lets `doctor` agree between a
developer's newer trellis and the version CI pins. Only a real regeneration
moves it. `doctor` reports drift as a warning; the generated PR workflow runs
`--check`, where the version always matches.

**mise installs every tool.** It reads both `mise.toml` and `.tool-versions`, so
the generator needs no setup action per format, and a trellis pin applies to
developers and CI alike. A repository without that pin gets `TRELLIS_VERSION`
in the file. mise does not add rebar3 to Erlang, so the generator refuses a
publishing workspace whose lockfiles need it without a pin; otherwise the gap
would show only after the release PR merges.

**The YAML holds no release logic.** An earlier example kept about 200 lines of
inline JavaScript that recorded release completion and manual requests as
commit statuses. Both are now derived:

- *Completion.* Tags are the last thing a release writes, so a released version
  without its tags is an unfinished release. "Released" means that
  `version apply` rendered a section for the version; a missing tag alone would
  also match every newly added package. A series tag at a newer version counts
  as done, so rerunning an old release cannot move it backward. This makes
  publish-before-tag a fixed rule of the generated workflow.
- *Pending intent.* The release PR records it (`--resume`), and the committed
  manifests carry the candidate label (`--auto-pre`). The one case this gives
  up is a manual request that fails before its PR exists: it leaves no record
  and must be repeated.

One concurrency group serializes preparation and publication without
cancellation. Publication checks the head and base of the merged PR and pins
checkout to `merge_commit_sha`, including on reruns. Preparation checks out the
current base branch instead of the event's commit.

**Extension points are contracts, not YAML.** Repositories need to add files to
the release PR, publish files built elsewhere, and sign what was published.
Arbitrary steps or a configurable job graph would hand them the credentials and
the ordering, so there are three fixed points instead:

- `prepare_command` is the existing `release pr --prepare-command`. The generated
  script clears the App token from its environment. It is not a sandbox: a
  process in the same job can still reach the token.
- `qualify` can return files. `ci pack` records the commit and digests, and
  `ci unpack` accepts only allowed, untracked paths built from the checked-out
  commit. The workflow fetches the artifact by ID and digest from the called
  workflow's outputs, so a same-named artifact cannot replace it.
- `finalize` runs between publishing and tagging. Its input has digests read back
  from Hex, not from the build, so a rerun describes the original upload.

Called workflows get no secrets, and only permissions that cannot change the
repository. Publishing and tagging are separate jobs, so the job with the Hex
key cannot write to the repository.

**A tag does not prove that signing finished.** With `finalize` configured,
completion also needs `trellis-finalization.json` on the published GitHub
Release, with every asset that the release recorded. It is stored there because
workflow artifacts expire. The configuration at the tag decides whether the
record is required, so adopting `finalize` does not invalidate older releases.
Conflicting evidence is an error, never a replacement.

Exact candidate tags remain immutable; candidate versions do not move package
or repository series tags. GitHub prerelease classification comes from the
manifest's semantic version, not the configurable tag spelling. Existing
GitHub releases are not rewritten on retry.

## 7. Interop decisions

**Changie is subsumed, not wrapped.** The original decision was "wrap changie,
don't replace it (initially)", with a native fragment engine as the escape
hatch if the two-tool dependency chafed. It chafed before it ever shipped:
the wrap needed a generated `.changie.yaml` projects section plus a doctor
drift-check whose only purpose was telling changie things trellis already
knew; `changie next`'s output had to be parsed defensively; version bumps ran
through user-supplied regex "replacements" where trellis has a real TOML
editor; and every consuming workspace had to install a second binary in CI.
Since trellis was pre-release, the native engine slotted in behind the same
`trellis changelog`/`version` commands with no compatibility burden:

- Fragments are TOML (`package`, `kind`, `body`) in `.changes/unreleased/` —
  consistent with everything else trellis reads, and validated by `doctor`
  on every PR (an invalid fragment can't hide until release time).
- Version bumps derive from the kinds' configured `bump` (largest wins);
  `gleam.toml` is bumped with toml_edit, not regex.
- `kinds` answers "how big is this change", the axis a version bump needs;
  `categories` answers "which part of the package changed" and carries no bump,
  so it groups above kinds without touching version derivation. Kept separate
  rather than overloading kinds with scopes. Off by default.
- Rendered version sections live under `.changes/<package>/`; each package's
  CHANGELOG.md is a generated file reassembled from them, newest first.
- All formats are minijinja templates with a small context, so rendering
  stays user-configurable without a second tool or a Go-template engine.

**Entry source context is optional, not release evidence.** `change_format`
receives `commit` (a full object ID or null) and `issues` (structured reference
records or an empty array). The commit added the fragment, not necessarily
the code. Reference extraction reads Git's subject only and recognizes bare
numbers, repository-qualified references, and GitHub.com issue/PR URLs.
Records retain first-occurrence order, deduplicate by owner/repository/number,
and acquire a type from the first explicit URL. Bare references remain separate.
Templates construct URLs; trellis does not resolve remotes or call an API.

The history walker starts at the relevant ref (`--head` for check, `HEAD` for
apply), verifies that the path exists in its tree, and walks every parent.
Commit IDs, parent lists, and subjects are read in one `git log` call.
Parent edges are read in one `diff-tree --stdin --always -r -M50% --name-status -z`
call; its explicit headers keep empty diffs and separate merge parents
aligned with the input. For each edge, a detected rename maps to its earlier
path. Batch input uses a temporary file so large input and output cannot
deadlock on pipe buffers.

An addition has no predecessor on its parent edge;
other entries keep the path. A commit with no predecessor is an origin,
including a root commit or a merge that first adds the file. Traversal stops
at each origin rather than crossing a deleted/recreated path's lifetime.
All traversed histories must agree on one origin; different additions or
any encountered shallow boundary leave the source unresolved. A squash's
surviving addition is the source. Git rename detection remains heuristic.
Commit subjects, parent lists, and parent diffs are cached across fragments;
the Git command count does not grow with the number of intervening commits.
Reference extraction is cached by source commit. Git access stays outside
rendering and disables lazy fetching.

Enrichment failures warn on stderr without changing fragment counts, bump
computation, JSON schemas, or release success. Core validation and write
errors remain fatal. Uncommitted additions and generated dependency entries
have no metadata. Prerelease archives store optional extracted records apart
from the strict user-fragment schema; promotion reuses them after fragment
consumption. Old archives load without source context. Optional serialization
or metadata-validation failures warn and omit the record, while malformed
required archive fields remain errors.

(This applies to the workspaces trellis manages. Trellis's own repo releases
via the changie-release/release-plz/cargo-dist pipeline, which is a separate
concern and unaffected.)

**The justfile survives as an interface, not an implementation.** Recipes become
one-line delegations (`test *ARGS: (trellis run test {{ARGS}})`), preserving muscle
memory and `just --list` discoverability while deleting the loops. Repo-level
chores that aren't workspace fan-out stay pure just.

**`read-gleam-workspace` / `gleam-publish` actions are superseded.** The reusable
CI workflow (`gleam-workspace-ci.yml`) can be reduced to setup + `trellis run …`,
which also fixes today's asymmetry where local runs are serial-bash and CI runs are
a separately-implemented matrix. The composite setup action gains a
`taiki-e/install-action`-style step that installs the trellis release binary.

## 8. CI matrix example

```yaml
jobs:
  plan:
    runs-on: ubuntu-latest
    outputs:
      matrix: ${{ steps.plan.outputs.matrix }}
    steps:
      - uses: actions/checkout@…
      - id: plan
        run: echo "matrix=$(trellis ci matrix --since origin/main)" >> "$GITHUB_OUTPUT"

  test:
    needs: plan
    strategy:
      matrix: ${{ fromJSON(needs.plan.outputs.matrix) }}
    steps:
      - uses: actions/checkout@…
      - run: trellis run test ${{ matrix.name }} --target all
```

## 9. Implementation notes

**Language: Rust.** The tool must install in CI in ~1s and run with zero runtime
deps, which means prebuilt static binaries — the same distribution model as `just`,
`changie`, and `ratchet` already in this stack. Rust additionally gives first-class
TOML round-tripping (`toml_edit`, needed for surgical `gleam.toml`/`manifest.toml`
patches that don't reformat the file), a mature graph crate (`petgraph`), and easy
parallel subprocess management. The romantic alternative — writing it in Gleam —
founders on distribution: a Gleam CLI needs an Erlang VM or Node on the machine
before the workspace tool that sets up the toolchain can run.

Key crates: `clap` (CLI), `toml_edit` (lossless TOML), `petgraph` (graph +
toposort + cycle detection), `globset`, `serde_json` (CI output), `ureq` or
`reqwest` (Hex API for idempotency checks).

**Hex interaction budget** is a first-class design constraint (three workflow
comment blocks in this repo exist because of it): trellis never runs a
Hex-resolving gleam command when it can edit a TOML file locally, batches what it
must, and backs off on transient dependency download failures.

**Exit codes / output contract:** human-readable to TTY, `--json` everywhere for
scripting; non-zero exit on any package failure with a final summary table naming
failures (the current bash loops abort on first failure with no summary).

**Testing:** the workspace model and rewrite/patch logic are pure functions over
TOML fixtures — unit-testable, unlike their current YAML-embedded equivalents. An
end-to-end suite runs against a fixture workspace with a mocked Hex API.

## 10. Rollout in lattice

1. **Phase 1 — introspection + tasks.** `list`, `graph`, `run`, `exec`, `doctor`.
   Justfile recipes delegate. CI keeps its shape but drops the reusable-workflow
   matrix plumbing. Low risk; immediately deletes the hardcoded package list.
   **Status: implemented in this repo** (plus `info` and `ci matrix`/`ci outputs`,
   which fall out of the workspace model for free). Deviations from this document:
   the graph layer uses a hand-rolled Kahn's algorithm with an alphabetical
   tie-break instead of `petgraph` (deterministic output, one less dependency),
   and the read-only phase uses `toml` for parsing — `toml_edit` enters with the
   first command that patches files (phase 2's lockfile patch).
2. **Phase 2 — changelog + version.** `changelog check/new`, `version
   plan/apply`. Deletes `.changie.yaml` hand-maintenance, release.yml's inline
   bash, and the changie-check glue.
   **Status: implemented, then revised.** The first implementation wrapped
   changie (generated `.changie.yaml` projects, shelled out to
   `next`/`batch`/`merge`, `TRELLIS_CHANGIE_BIN` override for tests). Before
   release, the wrap was replaced by the native engine described in §7:
   `changelog sync` and its doctor drift-check ceased to exist (nothing left
   to generate), fragments became TOML, bumps derive from configured kinds,
   rendering is minijinja, and `gleam.toml` is bumped with `toml_edit`.
   `version apply` still verifies after batching that every `gleam.toml`
   received its new version, then patches lockfiles with `toml_edit` — zero
   Hex calls, formatting preserved. Invalid fragments fail
   `plan`/`apply`/`check` (and `doctor`) loudly.
3. **Phase 3 — release + publish.** `tag`, `publish`, `lockfile refresh`,
   `ci matrix/outputs`. Retires `read-gleam-workspace` and `gleam-publish` call
   sites. Optionally move to the tags-after-publish flow (§6).
   **Status: implemented.** Notes: the Hex idempotency check uses `ureq`
   (one GET per package, base URL overridable via `TRELLIS_HEX_API_URL` — the
   e2e suite runs against a local mock). Publish validation runs against the
   *original* manifest (path deps intact); the rewrite is computed up front so
   an unpublishable package fails before validation wastes time. If `gleam.toml`
   changes during validation, trellis refuses to rewrite it. The guard protects
   the lockfile from the start of validation and `gleam.toml` from the first
   write. On interruption, trellis stops the Gleam process group on Unix or
   the direct child on Windows before restoring files. `SIGKILL` bypasses
   cleanup. Dev-only path deps to unreleasable members are left alone (Hex
   doesn't ship dev deps); a
   `[dependencies]` path dep to an unreleasable member refuses to publish.
   `tag create --github-release` implies pushing the tag first and creates
   the release through the GitHub REST API (token from GITHUB_TOKEN, GH_TOKEN,
   or `gh auth token`; TRELLIS_GITHUB_API_URL and TRELLIS_GITHUB_REPO
   overridable, which the e2e suite uses to aim at a local mock), with the
   release body extracted from the member's CHANGELOG section for that
   version. `ci tag-package`
   (used in §6's publish workflow sketch) resolves `$GITHUB_REF_NAME` to a
   package name. `publish.retry` sets the backoff for Hex checks, transient
   dependency download errors and safe `--report` retries. The gleam binary is
   `TRELLIS_GLEAM_BIN`-overridable, which the e2e suite uses to drive publish
   end-to-end with a fake gleam.
4. **Extract.** Once stable in lattice, move to its own repo and publish binaries;
   lattice pins a version in `.tool-versions` like every other tool.
   **Status: implemented** (trellis was built in its own repo from the start,
   so extraction reduces to distribution). The publishing pipeline mirrors
   tylerbutler/repoverlay's: changie fragments (`.changes/unreleased/`) →
   acme-managed `release-intent.yml` opens a release PR bumping `Cargo.toml` +
   `CHANGELOG.md` + `Cargo.lock` on every push to main → merging it triggers
   `release-plz.yml`, which creates the `v{version}` tag and publishes the
   crate to crates.io as `trellis-gleam` (the `trellis` name itself is taken
   by an unrelated 2016 crate — §11's naming question, answered by the
   registry) → the tag triggers the dist-generated `release.yml`, where
   cargo-dist builds five targets, generates shell/PowerShell installers and
   a Homebrew formula, attaches SLSA provenance attestations, and creates the
   GitHub Release → `publish-homebrew-tap.yml` (a custom dist publish-job)
   pushes the formula to tylerbutler/homebrew-tap with a GitHub App token.
   Consuming workspaces install via `cargo install trellis-gleam`, the dist
   shell installer, or a pin in `.tool-versions` through mise/asdf's ubi
   backend. Requires the shared `RELEASE_APP_ID` / `RELEASE_APP_PRIVATE_KEY`
   secrets plus a `CARGO_REGISTRY_TOKEN` for crates.io publishing.
   repoverlay's SBOM/attestation workflow (`release-sbom.yml`) is not adopted
   yet — it depends on that repo's local composite actions.

Beyond the numbered phases, the rest of the §5 command surface is also
implemented: `trellis release pr` (see question 2 in §11) and `trellis
release bootstrap` (§5) — added after adoption on a repository with correct
versions but no tags exposed a gap between `tag create`, which reconciles
tags, and the fragment-driven `version`/`release pr` path, which assumes a
bump is wanted. Bootstrap is an alias for `tag create`, which grew `--dry-run`
and the batch conflict preflight alongside it — one code path, so the preview
can never show or allow something execution wouldn't do. Two pre-release
revisions of this
document's original proposals are recorded in place: changie subsumed by the
native changelog engine (§7), and the separate `workspace.toml` replaced by
the `[tools.trellis]` table in the root `gleam.toml` (§4).

## 11. Open questions — resolved

1. **Name.** ~~`trellis` may collide with Roots' WordPress tool; alternatives:
   `gws`, `latwork`, `gleamspace`.~~
   **Resolved: keep `trellis` as the binary/repo name.** The crates.io crate
   name is taken by an unrelated 2016 project, so the package publishes to
   crates.io as `trellis-gleam` (`publish = true` in `release-plz.toml`) while
   a `[[bin]]` entry in `Cargo.toml` keeps the installed binary named
   `trellis`. Distribution also continues via cargo-dist binaries, the
   Homebrew tap, and mise/asdf's ubi backend.
2. **Scope of `version apply` vs. the `changie-release` action.** ~~Keep PR
   management in the action, or absorb into `trellis release pr`?~~
   **Resolved: absorbed.** `trellis release pr` computes the plan, runs
   `version apply` on a release branch, force-pushes it (create-or-update
   semantics), and opens or refreshes the PR through the GitHub REST API,
   with a bump table and
   per-package CHANGELOG sections in the body. (With the native changelog
   engine of §7, `trellis release pr` is the only release-PR path for gleam
   workspaces — the changie-release action drives changie, which trellis no
   longer uses.)
3. **Affected-only CI as default.**
   **Resolved: full fan-out stays the default.** `--since` is opt-in for
   `list`/`run`/`exec`/`ci matrix` — the safety trade-off (implicit coupling
   between packages that the path-dep graph can't see) shouldn't be silent.
   A repo that wants affected-only CI writes `--since origin/main` into its
   workflow explicitly.
4. **Should trellis own `.tool-versions` awareness?**
   **Resolved: advisory only.** `doctor` warns when `.tool-versions` pins a
   gleam version different from the gleam on PATH, but never errors —
   installing and enforcing toolchains remains mise/asdf's job.
