//! `trellis lockfile refresh` — runs `gleam deps download` scoped to one
//! package at a time, to avoid rate limits from refreshing the whole
//! workspace at once.

use crate::tools;
use crate::workspace::{SelectionFilter, Workspace};
use anyhow::Result;

mod pr;
pub use pr::run as create_pr;

pub fn refresh(workspace: &Workspace, package: Option<&str>) -> Result<bool> {
    workspace.refuse_under_adapter("lockfile refresh")?;
    let targets = workspace.select(&SelectionFilter {
        names: package.map(str::to_string).into_iter().collect(),
        ..SelectionFilter::default()
    })?;

    let retry = &workspace.config.publish.retry;
    for idx in targets {
        let member = &workspace.members[idx];
        tools::download_deps(
            &member.path,
            &member.name,
            retry,
            std::process::Command::output,
        )?;
    }
    Ok(true)
}
