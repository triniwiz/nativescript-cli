use std::path::PathBuf;

use regex::Regex;

use super::{Connection, Info, NOT_RUNNING};
use crate::native::Platform;
use crate::proc::run;

pub const VENDOR: &str = "Genymotion";

pub fn made(manufacturer: &str, product: &str) -> bool {
    manufacturer.to_lowercase().starts_with("genymotion") || product.to_lowercase().contains("vbox")
}

fn first_existing(paths: Vec<PathBuf>) -> Option<PathBuf> {
    paths.into_iter().find(|path| path.exists())
}

fn program_files(path: &str) -> Vec<PathBuf> {
    ["PROGRAMFILES", "PROGRAMFILES(X86)"]
        .iter()
        .filter_map(|name| Some(PathBuf::from(std::env::var_os(name)?).join(path)))
        .collect()
}

fn player_paths() -> Vec<PathBuf> {
    if cfg!(windows) {
        program_files(r"Genymobile\Genymotion\player.exe")
    } else if cfg!(target_os = "macos") {
        vec![
            "/Applications/Genymotion.app/Contents/MacOS/player.app/Contents/MacOS/player".into(),
            "/Applications/Genymotion.app/Contents/MacOS/player".into(),
        ]
    } else {
        vec![crate::settings::home().join("genymotion/player")]
    }
}

pub fn player() -> PathBuf {
    first_existing(player_paths()).unwrap_or_else(|| "player".into())
}

fn player_problem() -> Option<String> {
    let output = run(player()).try_capture().ok()?;
    if output.stderr.is_empty() || output.stderr.contains("Logging activities to file") {
        return None;
    }
    let paths = player_paths();
    Some(format!(
        "Unable to find the Genymotion player in the following location{}:\n{}\nIn case you have installed Genymotion in a different location, please add the path to player executable to your PATH environment variable.",
        if paths.len() > 1 { "s" } else { "" },
        paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join("\n")
    ))
}

fn virtual_box() -> Option<PathBuf> {
    first_existing(if cfg!(windows) {
        program_files(r"Oracle\VirtualBox\VBoxManage.exe")
    } else if cfg!(target_os = "macos") {
        vec!["/usr/local/bin/VBoxManage".into()]
    } else {
        ["/opt", "/opt/local", "/usr", "/usr/local", "/usr/bin"]
            .iter()
            .map(|dir| PathBuf::from(dir).join("VBoxManage"))
            .collect()
    })
}

fn parse_machines(list: &str) -> Vec<(String, String)> {
    let machine = Regex::new(r#"(?m)^"(.+)" \{(.+)\}\s*$"#).unwrap();
    machine.captures_iter(list).map(|m| (m[1].to_string(), m[2].to_string())).collect()
}

pub fn images() -> (Vec<Info>, Vec<String>) {
    let Some(manager) = virtual_box() else {
        return (vec![], vec![]);
    };
    let Ok(list) = run(&manager).args(["list", "vms"]).try_capture() else {
        return (vec![], vec![]);
    };
    if !list.stderr.is_empty() {
        return (vec![], vec![list.stderr]);
    }
    let machines = parse_machines(&list.stdout);
    let problem = if machines.is_empty() { None } else { player_problem() };
    let version = Regex::new(r"Name: android_version, value: ([^,\s]+)").unwrap();
    let found = machines.into_iter().filter_map(|(name, id)| {
        let output = run(&manager).args(["guestproperty", "enumerate", &id]).try_capture().ok()?;
        output.stdout.contains("genymotion").then(|| Info {
            identifier: None,
            image: Some(id),
            model: name.clone(),
            name,
            version: version.captures(&output.stdout).map(|v| v[1].to_string()),
            vendor: VENDOR.into(),
            platform: Platform::Android,
            status: NOT_RUNNING.into(),
            error_help: problem.clone(),
            tablet: false,
            kind: "Emulator",
            connections: vec![Connection::Local],
            color: None,
            architecture: None,
        })
    });
    (found.collect(), vec![])
}

pub fn image_called(name: &str) -> Option<String> {
    images().0.into_iter().find(|image| image.name.eq_ignore_ascii_case(name))?.image
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn machines_have_a_name_and_an_id() {
        let list = "\"Google Pixel - 9\" {1f-2a}\n\"b\" {3c}\n";
        assert_eq!(
            parse_machines(list),
            [("Google Pixel - 9".into(), "1f-2a".into()), ("b".into(), "3c".to_string())]
        );
    }
}
