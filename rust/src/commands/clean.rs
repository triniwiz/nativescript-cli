use std::path::{Path, PathBuf};

use anyhow::Result;
use rayon::prelude::*;
use serde_json::{Map, Value, json};
use walkdir::WalkDir;

use crate::config::{self, Js};
use crate::ctx::Ctx;
use crate::fsx;
use crate::project::Project;
use crate::ui::{self, Status};

fn human(bytes: u64) -> String {
    let mut size = bytes as f64;
    let mut unit = 0;
    let units = ["B", "KB", "MB", "GB", "TB"];
    while size >= 1024.0 && unit < units.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    format!("{size:.2} {}", units[unit])
}

fn paths(project: &Project) -> Vec<String> {
    let list = |key: &str| match project.config.at(key) {
        Some(Js::Array(items)) => Some(items.iter().map(Js::display).collect::<Vec<_>>()),
        _ => None,
    };
    let mut paths = list("cli.pathsToClean").unwrap_or_else(|| {
        vec![
            "hooks".into(),
            project.build_relative().into(),
            "node_modules".into(),
        ]
    });
    paths.extend(list("cli.additionalPathsToClean").unwrap_or_default());
    paths
}

/// The size of what was, or would be, deleted. `None` when it could not be.
fn clean_path(root: &Path, path: &str, dry: bool, sized: bool, status: Status) -> Option<u64> {
    if path.trim().is_empty() {
        return Some(0);
    }
    let prefix = if dry { ui::grey("(dry run) ") } else { String::new() };
    let target = fsx::resolve(root, path);
    let Some(inside) = target.strip_prefix(root).ok() else {
        ui::warn(format!(
            "Skipping '{}' because it is outside the project directory.",
            target.display()
        ));
        return None;
    };
    let shown = ui::yellow(&inside.display().to_string());
    if std::fs::symlink_metadata(&target).is_err() {
        status.info(&format!("{prefix}Skipping {shown} because it doesn't exist."));
        return Some(0);
    }
    let kind = if target.is_dir() { "directory" } else { "file" };
    let size = if sized { fsx::size(&target) } else { 0 };
    if dry || fsx::remove(&target).is_ok() {
        status.succeed(&format!("{prefix}Cleaned {kind} {shown}"));
        Some(size)
    } else {
        let failed = ui::red(&format!("Failed to Clean {kind}"));
        status.fail(&format!("{prefix}{failed} {shown}"));
        None
    }
}

pub fn clean_paths(root: &Path, paths: &[&str]) {
    let status = Status { silent: false };
    for path in paths {
        clean_path(root, path, false, false, status);
    }
}

fn clean_project(project: &Project, dry: bool, sized: bool, status: Status) -> (bool, Map<String, Value>) {
    let mut ok = true;
    let mut stats = Map::new();
    for path in paths(project) {
        match clean_path(&project.dir, &path, dry, sized, status) {
            Some(size) => drop(stats.insert(path, size.into())),
            None => ok = false,
        }
    }
    (ok, stats)
}

pub fn run(ctx: &Ctx) -> Result<()> {
    let (dry, json) = (ctx.flag("dryRun"), ctx.flag("json"));
    let project = ctx
        .project()
        .ok()
        .filter(|p| !p.id("ios").is_empty() && !p.id("android").is_empty());
    let Some(project) = project else {
        return clean_many(ctx, dry, json);
    };
    let status = Status { silent: json };
    status.start("Cleaning project...\n");
    let (ok, stats) = clean_project(&project, dry, json, status);
    if json {
        println!("{}", fsx::to_json(&json!({"ok": ok, "dryRun": dry, "stats": stats}), "  "));
        return Ok(());
    }
    ui::raw("\n");
    if ok {
        status.succeed("Project successfully cleaned.");
    } else {
        status.fail(&ui::red("Project unsuccessfully cleaned."));
    }
    Ok(())
}

fn find_projects(root: &Path) -> Vec<PathBuf> {
    let is_project = |dir: &Path| {
        dir.join(config::CONFIG_TS).exists() || dir.join(config::CONFIG_JS).exists()
    };
    let mut found = vec![];
    let mut walk = WalkDir::new(root).sort_by_file_name().into_iter();
    while let Some(entry) = walk.next() {
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_dir() {
            continue;
        }
        if entry.file_name() == "node_modules" {
            walk.skip_current_dir();
        } else if is_project(entry.path()) {
            found.push(entry.into_path());
            walk.skip_current_dir();
        }
    }
    found
}

fn clean_many(ctx: &Ctx, dry: bool, json: bool) -> Result<()> {
    if !ui::is_interactive() || json {
        ui::warn("No project found in the current directory.");
        return Ok(());
    }
    if !ui::confirm("No project found in the current directory. Would you like to scan for all projects in sub-directories instead?", false) {
        return Ok(());
    }
    let status = Status { silent: false };
    let quiet = Status { silent: true };
    let spinner = status.spin("Scanning for projects... Please wait.");
    let found = find_projects(&fsx::absolute("."));
    drop(spinner);
    status.succeed(&format!("Found {} projects.", found.len()));

    let spinner = status.spin("Gathering cleanable sizes. This may take a while...");
    let env = ctx.config_env();
    let projects: Vec<(Project, u64)> = found
        .par_iter()
        .filter_map(|dir| Project::load(dir, None, &env).ok())
        .map(|project| {
            let (_, stats) = clean_project(&project, true, true, quiet);
            let size = stats.values().filter_map(Value::as_u64).sum();
            (project, size)
        })
        .filter(|(_, size)| *size > 0)
        .collect();
    drop(spinner);
    ui::clear_screen();

    let total: u64 = projects.iter().map(|(_, size)| size).sum();
    let labels: Vec<String> = projects
        .iter()
        .map(|(p, size)| format!("{} - {}", p.dir.display(), human(*size)))
        .collect();
    let selected = ui::multi_select(
        &format!(
            "Found {} cleanable project(s) with a total size of: {}. Select projects to clean",
            projects.len(),
            human(total)
        ),
        &labels,
    )?;
    ui::clear_screen();
    status.warn(&format!(
        "This will run \"{}\" in all the selected projects and {}!",
        ui::yellow("ns clean"),
        ui::style("31;1", "delete files from your system")
    ));
    status.warn("This action cannot be undone!");
    if !ui::confirm("Are you sure you want to clean the selected projects?", false) {
        return Ok(());
    }
    status.info("Cleaning... This might take a while...");
    let mut freed = 0;
    for index in selected {
        let (project, size) = &projects[index];
        let shown = ui::cyan(&project.dir.display().to_string());
        if clean_project(project, dry, false, quiet).0 {
            freed += size;
            status.succeed(&format!("Cleaned {shown} {}", ui::grey(&format!("- {}", human(*size)))));
        } else {
            status.fail(&format!("Failed to clean {shown} - skipped"));
        }
    }
    status.succeed(&format!(
        "Done! We've just freed up {}! Woohoo! 🎉",
        ui::green(&human(freed))
    ));
    if dry {
        status.info("Note: the \"--dry-run\" flag was used, so no files were actually deleted.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::tests::sample;

    #[test]
    fn only_paths_inside_the_project_are_deleted() {
        let (root, project) = sample(
            json!({}),
            "export default { cli: { pathsToClean: ['dist', '../outside', 'gone'] } }",
        );
        fsx::write(&project.dir.join("dist/a.js"), "12345").unwrap();
        fsx::write(&root.path().join("outside/keep"), "").unwrap();
        let quiet = Status { silent: true };
        let (ok, stats) = clean_project(&project, true, true, quiet);
        assert!(!ok && project.dir.join("dist").exists());
        assert_eq!(stats["dist"], 5);
        clean_project(&project, false, false, quiet);
        assert!(!project.dir.join("dist").exists());
        assert!(root.path().join("outside/keep").exists());
    }

    #[test]
    fn sizes_read_naturally() {
        assert_eq!(human(512), "512.00 B");
        assert_eq!(human(1536), "1.50 KB");
    }
}
