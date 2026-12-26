use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;

use super::android::Android;
use super::apple::Apple;
use super::files::Local;
use crate::ctx::Ctx;
use crate::devices::{Device, Launch};
use crate::native::{Job, Platform};

pub const PATIENCE: Duration = Duration::from_secs(60);

/// The device to sync, the app to sync to it, and how.
pub struct Order<'a> {
    pub ctx: &'a Ctx,
    pub job: &'a Job,
    pub device: &'a Device,
    pub launch: Launch,
    pub debugging: bool,
    /// The contents of dev-server.json, for apps that get their code from a dev server.
    pub origin: Option<String>,
    pub force: bool,
    /// How long the app may take to connect.
    pub patience: Duration,
}

#[derive(Debug, Default)]
pub struct Synced {
    pub files: Vec<Local>,
    pub full: bool,
    pub refreshed: bool,
}

pub trait Syncer {
    fn everything(&mut self, order: &Order) -> Result<Synced>;
    fn changes(&mut self, order: &Order, files: &[PathBuf], removed: &[PathBuf]) -> Result<Synced>;
    /// Brings what the app package does not contain.
    fn after_install(&mut self, order: &Order) -> Result<()>;
    fn needs_restart(&self, order: &Order, synced: &Synced) -> bool;
    fn refresh(&mut self, order: &Order, synced: &Synced) -> bool;
    fn restart(&mut self, order: &Order) -> Result<()>;
    /// Points the app at another dev server. Says whether that is possible.
    fn write_origin(&mut self, _: &Order) -> Result<bool> {
        Ok(false)
    }
}

pub fn syncer(platform: Platform) -> Box<dyn Syncer> {
    match platform {
        Platform::Android => Box::new(Android::default()),
        _ => Box::new(Apple::default()),
    }
}

/// Whether the running app can take these files without starting over.
pub fn is_fast(job: &Job, files: &[Local]) -> bool {
    let own: &[&str] = match job.platform {
        Platform::Android => &["jpg", "gif", "png", "bmp", "webp"],
        _ => &["tiff", "tif", "jpg", "jpeg", "gif", "png", "bmp", "BMPf", "ico", "cur", "xbm"],
    };
    let fast = |file: &Local| {
        file.path.extension().is_some_and(|extension| {
            let extension = extension.to_string_lossy();
            ["css", "xml", "html"].contains(&&*extension) || own.contains(&&*extension)
        })
    };
    job.hmr || files.iter().all(fast)
}
