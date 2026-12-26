use std::sync::OnceLock;

use crate::proc::run;

pub fn version() -> Option<String> {
    static VERSION: OnceLock<Option<String>> = OnceLock::new();
    VERSION
        .get_or_init(|| {
            let output = run("xcodebuild").arg("-version").try_capture().ok()?;
            let line = output.stdout.lines().find_map(|l| l.strip_prefix("Xcode "))?;
            Some(line.trim().to_string())
        })
        .clone()
}

pub fn major() -> Option<u64> {
    version()?.split('.').next()?.parse().ok()
}
