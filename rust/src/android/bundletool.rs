use std::path::{Path, PathBuf};

use anyhow::Result;

use super::tools;
use crate::ctx::Ctx;
use crate::errors::fail;
use crate::fsx;
use crate::native::KeyStore;
use crate::net;
use crate::proc::run;
use crate::ui;

const VERSION: &str = "1.18.2";
const SHA256: &str = "378b5434cd1378bef6b2bc527b8c7f0ff2584b273830335bce54d6d0813c8584";
const RELEASES: &str = "https://github.com/google/bundletool/releases/download";
const PATH_VARIABLE: &str = "NS_BUNDLETOOL_PATH";

fn jar(ctx: &Ctx) -> Result<PathBuf> {
    if let Some(custom) = std::env::var_os(PATH_VARIABLE).filter(|p| !p.is_empty()) {
        let path = PathBuf::from(custom);
        return match path.exists() {
            true => Ok(path),
            false => Err(fail(format!(
                "{PATH_VARIABLE} is set to \"{}\", but no file exists there.",
                path.display()
            ))),
        };
    }
    let name = format!("bundletool-all-{VERSION}.jar");
    let path = ctx.profile_dir().join("bundletool").join(&name);
    if path.exists() {
        if fsx::file_sha256(&path)? == SHA256 {
            return Ok(path);
        }
        ui::warn(format!(
            "Cached bundletool at \"{}\" does not match the expected checksum and will be downloaded again.",
            path.display()
        ));
        fsx::remove(&path)?;
    }
    let status = ui::Status { silent: false };
    let spinner = status.spin(&format!("Downloading bundletool {VERSION}"));
    let url = format!("{RELEASES}/{VERSION}/{name}");
    let result = net::download(&url, &path, Some(SHA256));
    drop(spinner);
    if let Err(error) = result {
        status.fail(&format!("Failed to download bundletool {VERSION}"));
        return Err(fail(format!(
            "Unable to download bundletool from \"{url}\". Set {PATH_VARIABLE} to the path of a local bundletool jar to skip the download. Error: {error:#}"
        )));
    }
    status.succeed(&format!("Downloaded bundletool {VERSION}"));
    Ok(path)
}

fn execute(ctx: &Ctx, args: &[String], failure: &str) -> Result<()> {
    let output = run(tools::java())
        .arg("-jar")
        .arg(jar(ctx)?)
        .args(args)
        .try_capture()?;
    if output.ok() {
        return Ok(());
    }
    Err(fail(format!("{failure} Error: {}", output.stderr)))
}

pub fn build_apks(ctx: &Ctx, aab: &Path, apks: &Path, keys: &KeyStore) -> Result<()> {
    let args = [
        "build-apks".into(),
        "--bundle".into(),
        aab.display().to_string(),
        "--output".into(),
        apks.display().to_string(),
        "--ks".into(),
        keys.path.clone(),
        "--ks-pass".into(),
        format!("pass:{}", keys.password),
        "--ks-key-alias".into(),
        keys.alias.clone(),
        "--key-pass".into(),
        format!("pass:{}", keys.alias_password),
    ];
    execute(ctx, &args, "Unable to build \"apks\" from the provided \"aab\".")
}

pub fn install_apks(ctx: &Ctx, apks: &Path, device: &str) -> Result<()> {
    let args = [
        "install-apks".into(),
        "--apks".into(),
        apks.display().to_string(),
        "--device-id".into(),
        device.into(),
    ];
    execute(ctx, &args, &format!("Unable to install \"apks\" on device \"{device}\"."))
}
