pub mod semver;

use std::io::Read;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use regex::Regex;
use serde_json::Value;

use crate::fsx;
use crate::net;
use crate::proc::{self, Run, run};
use crate::ui;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Manager {
    Npm,
    Pnpm,
    Yarn,
    Yarn2,
    Bun,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Installed {
    pub name: String,
    pub version: String,
}

pub const MANAGERS: [&str; 5] = ["npm", "pnpm", "yarn", "yarn2", "bun"];

pub fn split_spec(spec: &str) -> (&str, Option<&str>) {
    match spec.rfind('@') {
        Some(at) if at > 0 => (&spec[..at], Some(&spec[at + 1..]).filter(|v| !v.is_empty())),
        _ => (spec, None),
    }
}

fn is_registry_name(name: &str) -> bool {
    !(name.contains("://")
        || name.contains(".tgz")
        || name.starts_with(['.', '/', '~'])
        || Path::new(name).exists())
}

fn manages_own_hoisting(dir: &Path) -> bool {
    let layout = Regex::new(
        r"(?m)^\s*(shamefully-hoist|node-linker|hoist|hoist-pattern|public-hoist-pattern)(\[\])?\s*[=:]",
    )
    .unwrap();
    dir.ancestors().any(|dir| {
        dir.join("pnpm-workspace.yaml").exists()
            || std::fs::read_to_string(dir.join(".npmrc")).is_ok_and(|text| layout.is_match(&text))
    })
}

fn added_dependency(before: &Value, after: &Value) -> Option<String> {
    ["dependencies", "devDependencies", "optionalDependencies"]
        .iter()
        .flat_map(|key| {
            after[key]
                .as_object()
                .into_iter()
                .flatten()
                .filter(move |(name, version)| before[key][name.as_str()] != **version)
        })
        .map(|(name, _)| name.clone())
        .next()
}

impl Manager {
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "npm" => Self::Npm,
            "pnpm" => Self::Pnpm,
            "yarn" => Self::Yarn,
            "yarn2" => Self::Yarn2,
            "bun" => Self::Bun,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Npm => "npm",
            Self::Pnpm => "pnpm",
            Self::Yarn => "yarn",
            Self::Yarn2 => "yarn2",
            Self::Bun => "bun",
        }
    }

    pub fn global_update_command(self) -> &'static str {
        match self {
            Self::Yarn | Self::Yarn2 => "yarn global add nativescript",
            Self::Pnpm => "pnpm i -g nativescript",
            Self::Bun => "bun add --global nativescript",
            Self::Npm => "npm i -g nativescript",
        }
    }

    fn executable(self) -> &'static str {
        match self {
            Self::Yarn2 => "yarn",
            other => other.name(),
        }
    }

    fn install_command(self, package: Option<&str>, dir: &Path, flags: &[&str]) -> Run {
        let mut args: Vec<&str> = match (self, package) {
            (Self::Npm | Self::Bun, _) => vec!["install"],
            (Self::Pnpm, _) if manages_own_hoisting(dir) => vec!["i"],
            (Self::Pnpm, _) => vec!["i", "--shamefully-hoist"],
            (Self::Yarn | Self::Yarn2, Some(_)) => vec!["add"],
            (Self::Yarn | Self::Yarn2, None) => vec![],
        };
        args.extend(package);
        let skipped: &[&str] = match self {
            Self::Pnpm => &["--dev"],
            Self::Yarn2 => &["--save-dev", "--save-exact"],
            _ => &[],
        };
        args.extend(flags.iter().filter(|f| !skipped.contains(f)));
        run(self.executable()).args(args).cwd(dir)
    }

    pub fn install_all(self, dir: &Path, flags: &[&str]) -> Result<()> {
        self.install(None, dir, flags).map(drop)
    }

    pub fn install_package(self, package: &str, dir: &Path, flags: &[&str]) -> Result<Installed> {
        self.install(Some(package), dir, flags)?
            .ok_or_else(|| anyhow!("Unable to find out what installing {package} added."))
    }

    fn install(self, package: Option<&str>, dir: &Path, flags: &[&str]) -> Result<Option<Installed>> {
        let manifest = dir.join("package.json");
        let text = std::fs::read(&manifest).ok();
        let before = fsx::try_json(&manifest).unwrap_or(Value::Null);
        if let Err(error) = self.install_command(package, dir, flags).interactive() {
            if error.to_string().contains("EPEERINVALID") {
                ui::warn(error.to_string());
            } else {
                if let Some(text) = text {
                    fsx::write(&manifest, text)?;
                }
                return Err(error);
            }
        }
        let Some(package) = package else {
            return Ok(None);
        };
        let after = fsx::try_json(&manifest).unwrap_or(Value::Null);
        let name = if Path::new(package).is_dir() {
            fsx::read_json(&Path::new(package).join("package.json"))?["name"]
                .as_str()
                .map(String::from)
        } else if is_registry_name(split_spec(package).0) {
            Some(split_spec(package).0.to_string())
        } else {
            added_dependency(&before, &after)
        };
        Ok(name.map(|name| {
            let version = installed_version(&name, dir).unwrap_or_default();
            Installed { name, version }
        }))
    }

    pub fn uninstall(self, package: &str, dir: &Path, save: bool) -> Result<()> {
        let verb = if self == Self::Npm { "uninstall" } else { "remove" };
        let mut command = run(self.executable()).args([verb, package]);
        if save && self != Self::Pnpm {
            command = command.arg("--save");
        }
        command.cwd(dir).capture().map(drop)
    }

    pub fn view(self, package: &str, field: &str) -> Result<Value> {
        let command = match self {
            Self::Npm | Self::Bun => run("npm").args(["view", package, field, "--json"]),
            Self::Pnpm => run("pnpm").args(["info", package, field, "--json"]),
            Self::Yarn => run("yarn").args(["info", package, field, "--json"]),
            Self::Yarn2 => {
                run("yarn").args(["npm", "info", package, "--fields", field, "--json"])
            }
        };
        let output = command.capture()?;
        let mut json = fsx::parse_json(output.trim()).unwrap_or(Value::Null);
        // npm 12 prints a list with an item for each matching version.
        if let Value::Array(items) = &mut json
            && items.len() == 1
        {
            json = items.remove(0);
        }
        Ok(match self {
            Self::Yarn => json["data"].clone(),
            Self::Yarn2 => json[field].clone(),
            _ => match json.get(field) {
                Some(value) => value.clone(),
                None => json,
            },
        })
    }

    pub fn tag_version(self, package: &str, tag: &str) -> Option<String> {
        self.view(package, "dist-tags").ok()?[tag]
            .as_str()
            .map(Into::into)
    }

    pub fn latest_version(self, package: &str) -> Result<String> {
        self.tag_version(package, "latest")
            .ok_or_else(|| anyhow!("Unable to get the latest version of {package}."))
    }

    pub fn versions(self, package: &str) -> Result<Vec<String>> {
        Ok(match self.view(package, "versions")? {
            Value::String(only) => vec![only],
            Value::Array(all) => all
                .iter()
                .filter_map(|v| v.as_str().map(Into::into))
                .collect(),
            _ => vec![],
        })
    }

    pub fn latest_compatible(self, package: &str, reference: &str) -> Result<String> {
        let parsed = semver::parse(reference);
        let range = match &parsed {
            Some(v) if v.is_prerelease() => format!("~{reference}"),
            Some(v) => format!("~{}.{}.0", v.major(), v.minor()),
            None => format!("~{reference}"),
        };
        let latest = self.latest_version(package)?;
        if semver::satisfies(&latest, &range) {
            return Ok(latest);
        }
        let versions = self.versions(package)?;
        Ok(semver::max_satisfying(&versions, &range).unwrap_or(latest))
    }

    /// Turns a range or a tag into the version it stands for today.
    pub fn resolve(self, package: &str, wanted: &str) -> Option<String> {
        if semver::valid(wanted) {
            Some(wanted.into())
        } else if semver::range(wanted).is_some() {
            semver::max_satisfying(&self.versions(package).ok()?, wanted)
        } else {
            self.tag_version(package, wanted)
        }
    }

    pub fn is_registered(self, package: &str) -> bool {
        is_registry_name(package) && self.view(package, "name").is_ok_and(|v| v.is_string())
    }

    pub fn registry_data(self, package: &str) -> Result<Value> {
        let (program, key) = match self {
            Self::Yarn2 => ("yarn", "npmRegistryServer"),
            Self::Bun => ("npm", "registry"),
            other => (other.executable(), "registry"),
        };
        let registry = run(program).args(["config", "get", key]).capture()?;
        let url = format!("{}/{package}", registry.trim().trim_end_matches('/'));
        fsx::parse_json(&net::get_text(&url)?)
    }

    pub fn is_pnpm_like(self) -> bool {
        matches!(self, Self::Pnpm | Self::Bun)
    }
}

pub fn installed_version(name: &str, dir: &Path) -> Option<String> {
    let manifest = fsx::resolve_package(name, dir)?.join("package.json");
    fsx::try_json(&manifest)?["version"].as_str().map(Into::into)
}

/// Unpacks a gzipped tarball without its top-level directory. Links and paths
/// that would leave `destination` are skipped, as npm does.
pub fn unpack(tarball: impl Read, destination: &Path) -> Result<()> {
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(tarball));
    for entry in archive.entries()? {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        let path: PathBuf = entry.path()?.components().skip(1).collect();
        let inside = path.components().all(|c| matches!(c, Component::Normal(_)));
        if path.as_os_str().is_empty() || !inside || !(kind.is_file() || kind.is_dir()) {
            continue;
        }
        let target = destination.join(path);
        if kind.is_dir() {
            fsx::ensure_dir(&target)?;
        } else {
            fsx::ensure_dir(target.parent().unwrap_or(destination))?;
            entry.unpack(&target)?;
        }
    }
    Ok(())
}

/// Downloads a package through npm, which applies the user's registry and
/// credentials, and unpacks it into `destination`.
pub fn extract(spec: &str, destination: &Path) -> Result<()> {
    let staging = tempfile::Builder::new().prefix("ns-package").tempdir()?;
    let local = Path::new(spec);
    let spec = if local.exists() {
        fsx::absolute(local).display().to_string()
    } else {
        spec.to_string()
    };
    if !proc::exists("npm") {
        bail!("npm is required to download {spec}.");
    }
    run("npm")
        .args(["pack", &spec, "--ignore-scripts", "--silent", "--pack-destination"])
        .arg(staging.path())
        .cwd(staging.path())
        .capture()?;
    let tarball = fsx::list(staging.path())
        .into_iter()
        .find(|name| name.ends_with(".tgz"))
        .ok_or_else(|| anyhow!("npm did not download {spec}."))?;
    let file = std::fs::File::open(staging.path().join(tarball))?;
    unpack(std::io::BufReader::new(file), destination).with_context(|| format!("Unable to unpack {spec}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn specs_split_on_the_last_at_sign() {
        assert_eq!(split_spec("@a/b@1.2.3"), ("@a/b", Some("1.2.3")));
        assert_eq!(split_spec("@a/b"), ("@a/b", None));
        assert_eq!(split_spec("x@next"), ("x", Some("next")));
    }

    #[test]
    fn finds_what_an_install_added() {
        let before = json!({"dependencies": {"a": "1"}});
        let after = json!({"dependencies": {"a": "1", "b": "file:b.tgz"}});
        assert_eq!(added_dependency(&before, &after).as_deref(), Some("b"));
        assert_eq!(added_dependency(&after, &after), None);
    }

    #[test]
    fn unpacking_strips_the_root_and_stays_inside() {
        let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
            vec![],
            flate2::Compression::fast(),
        ));
        let mut add = |name: &str| {
            let mut header = tar::Header::new_gnu();
            header.as_gnu_mut().unwrap().name[..name.len()].copy_from_slice(name.as_bytes());
            header.set_size(2);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append(&header, &b"ok"[..]).unwrap();
        };
        add("package/a/b.txt");
        add("package/../../escape.txt");
        let tarball = builder.into_inner().unwrap().finish().unwrap();

        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("x/y");
        unpack(&tarball[..], &destination).unwrap();
        assert_eq!(fsx::files(dir.path()), [destination.join("a/b.txt")]);
    }
}
