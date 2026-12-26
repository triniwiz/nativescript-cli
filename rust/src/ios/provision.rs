use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use plist::{Dictionary, Value};
use regex::Regex;

use super::plists::string;
use crate::ctx::Ctx;
use crate::fsx;
use crate::proc::run;
use crate::settings::home;
use crate::ui;

const FOLDERS: [&str; 2] = [
    "Library/Developer/Xcode/UserData/Provisioning Profiles",
    "Library/MobileDevice/Provisioning Profiles",
];

/// How much of a certificate is compared to tell which it is.
const PEM_HEAD: usize = 60;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    Development,
    AdHoc,
    Distribution,
    Enterprise,
}

impl Kind {
    pub fn export_method(self) -> &'static str {
        match self {
            Self::Development => "development",
            Self::AdHoc => "ad-hoc",
            Self::Distribution => "app-store",
            Self::Enterprise => "enterprise",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Profile {
    pub uuid: String,
    pub name: String,
    pub team: String,
    pub team_ids: Vec<String>,
    pub kind: Kind,
    pub app_id: String,
    devices: Vec<String>,
    certificates: Vec<String>,
    created: Option<plist::Date>,
    expires: Option<plist::Date>,
}

fn strings(dictionary: &Dictionary, key: &str) -> Vec<String> {
    dictionary
        .get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_string().map(String::from))
        .collect()
}

impl Profile {
    /// Reads the property list signed into a `.mobileprovision` file.
    pub fn read(path: &Path) -> Option<Self> {
        let bytes = std::fs::read(path).ok()?;
        let start = memchr::memmem::find(&bytes, b"<plist")?;
        let end = memchr::memmem::find(&bytes, b"</plist>")? + "</plist>".len();
        let plist: Dictionary = plist::from_bytes(bytes.get(start..end)?).ok()?;
        let entitlements = plist.get("Entitlements").and_then(Value::as_dictionary);
        let allowed = |key: &str| {
            entitlements.and_then(|e| e.get(key)?.as_boolean()) == Some(true)
        };
        let devices = strings(&plist, "ProvisionedDevices");
        let everywhere = plist.get("ProvisionsAllDevices").and_then(Value::as_boolean);
        let kind = match everywhere {
            Some(true) => Kind::Enterprise,
            _ if devices.is_empty() => Kind::Distribution,
            _ if allowed("get-task-allow") => Kind::Development,
            _ => Kind::AdHoc,
        };
        Some(Self {
            uuid: string(&plist, "UUID")?,
            name: string(&plist, "Name")?,
            team: string(&plist, "TeamName").unwrap_or_default(),
            team_ids: strings(&plist, "TeamIdentifier"),
            kind,
            app_id: entitlements
                .and_then(|e| string(e, "application-identifier"))
                .unwrap_or_default(),
            devices,
            certificates: plist
                .get("DeveloperCertificates")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|v| Some(STANDARD.encode(v.as_data()?)))
                .collect(),
            created: plist.get("CreationDate").and_then(Value::as_date),
            expires: plist.get("ExpirationDate").and_then(Value::as_date),
        })
    }

    fn covers(&self, app_id: &str) -> bool {
        let id = self.app_id.split_once('.').map_or("", |(_, id)| id);
        match id.strip_suffix('*') {
            Some(prefix) => app_id.starts_with(prefix.trim_end_matches('.')),
            None => id == app_id,
        }
    }
}

pub fn all() -> Vec<Profile> {
    let mut seen = HashSet::new();
    FOLDERS
        .iter()
        .map(|folder| home().join(folder))
        .flat_map(|folder| {
            let files = fsx::list(&folder);
            files.into_iter().map(move |file| folder.join(file)).collect::<Vec<PathBuf>>()
        })
        .filter(|file| file.extension().is_some_and(|e| e == "mobileprovision"))
        .filter_map(|file| Profile::read(&file))
        .filter(|profile| seen.insert(profile.uuid.clone()))
        .collect()
}

/// The start of every certificate in the key chain that can sign code.
fn signing_certificates() -> HashSet<String> {
    let output = |args: &[&str]| {
        run("security")
            .args(args)
            .try_capture()
            .map_or(String::new(), |o| o.stdout)
    };
    let identities = output(&["find-identity", "-p", "codesigning"]);
    let valid = identities.rsplit("Valid identities only").next().unwrap_or_default();
    let identity = Regex::new(r#"(?m)^\s*\d+\) ([0-9A-F]{40}) "[^"]*"\s*$"#).unwrap();
    let valid: HashSet<&str> = identity
        .captures_iter(valid)
        .map(|c| c.get(1).unwrap().as_str())
        .collect();
    let certificates = output(&["find-certificate", "-apZ"]);
    let certificate = Regex::new(
        r"SHA-1 hash: ([0-9A-F]{40})\s*-----BEGIN CERTIFICATE-----\s*([A-Za-z0-9+/=\s]+?)-----END",
    )
    .unwrap();
    certificate
        .captures_iter(&certificates)
        .filter(|c| valid.contains(&c[1]))
        .map(|c| c[2].split_whitespace().collect::<String>())
        .map(|pem| pem.chars().take(PEM_HEAD).collect())
        .collect()
}

/// Keeps the newest profile of each name.
fn newest(profiles: Vec<Profile>) -> Vec<Profile> {
    let mut kept: Vec<Profile> = vec![];
    for profile in profiles {
        match kept.iter_mut().find(|k| k.name == profile.name) {
            Some(known) if time(&known.created) < time(&profile.created) => *known = profile,
            Some(_) => {}
            None => kept.push(profile),
        }
    }
    kept
}

fn time(date: &Option<plist::Date>) -> Option<SystemTime> {
    date.map(SystemTime::from)
}

/// The profiles that can sign the app here, and the ones that cannot.
fn matching(app_id: &str) -> (Vec<Profile>, Vec<Profile>) {
    let certificates = signing_certificates();
    let now = SystemTime::now();
    let (eligible, others): (Vec<_>, Vec<_>) = all().into_iter().partition(|profile| {
        time(&profile.expires).is_some_and(|expires| expires >= now)
            && profile.covers(app_id)
            && profile
                .certificates
                .iter()
                .any(|c| c.get(..PEM_HEAD).is_some_and(|head| certificates.contains(head)))
    });
    let eligible = newest(eligible);
    let others = newest(others)
        .into_iter()
        .filter(|o| eligible.iter().all(|e| e.name != o.name))
        .collect();
    (eligible, others)
}

pub fn pick(uuid_or_name: &str, app_id: &str) -> Option<Profile> {
    let (eligible, others) = matching(app_id);
    [eligible, others].into_iter().find_map(|profiles| {
        let find = |by: fn(&Profile) -> &str| {
            profiles.iter().find(|p| by(p) == uuid_or_name).cloned()
        };
        find(|p| &p.uuid).or_else(|| find(|p| &p.name))
    })
}

fn day(date: &Option<plist::Date>) -> String {
    let text = date.map_or(String::new(), |d| d.to_xml_format());
    let parts: Vec<&str> = text.split(['-', 'T']).collect();
    let [year, month, day, ..] = parts[..] else {
        return String::new();
    };
    let months = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let month = month.parse::<usize>().ok().and_then(|m| months.get(m.wrapping_sub(1)));
    format!("{} {} {year}", day.trim_start_matches('0'), month.unwrap_or(&""))
}

fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\"'\"'"))
}

pub fn print_profiles(ctx: &Ctx, app_id: &str) {
    let (eligible, others) = matching(app_id);
    let connected = match ctx.string("device") {
        Some(device) => vec![device.to_string()],
        None => crate::devices::connected_ios(ctx),
    };
    let mut rows = vec![];
    for profile in eligible {
        let development = profile.kind == Kind::Development;
        let total = match profile.kind {
            Kind::Development => format!("{} total", profile.devices.len()),
            Kind::AdHoc => "all".into(),
            _ => String::new(),
        };
        let targets = match development && !connected.is_empty() {
            true => {
                let covered = connected.iter().filter(|d| profile.devices.contains(d)).count();
                format!("{covered}/{} targets", connected.len())
            }
            false => String::new(),
        };
        let team = profile.team_ids.first().map_or(String::new(), |id| format!("({id})"));
        rows.push(vec![String::new()]);
        rows.push(vec![
            quoted(&profile.name),
            profile.team.clone(),
            format!("{:?}", profile.kind),
            total,
        ]);
        rows.push(vec![profile.uuid.clone(), team, day(&profile.expires), targets]);
        rows.push(vec![profile.app_id.clone()]);
    }
    let head = [
        "Provision Name / Provision UUID / App Id",
        "Team",
        "Type / Due",
        "Devices",
    ];
    ui::info(ui::table(&head, &rows));
    ui::info("");
    ui::info(format!(
        "There are also {} non-eligible provisioning profiles.",
        others.len()
    ));
    ui::info("");
}

/// (id, name) of every team with a profile on this machine.
pub fn teams() -> Vec<(String, String)> {
    let mut teams: Vec<(String, String)> = vec![];
    for profile in all() {
        for id in profile.team_ids {
            let team = (id, profile.team.clone());
            if !teams.contains(&team) {
                teams.push(team);
            }
        }
    }
    let order: Vec<String> = teams.iter().map(|(_, name)| name.clone()).collect();
    teams.sort_by_key(|(_, name)| order.iter().position(|o| o == name));
    teams
}

pub fn team_ids_named(name: &str) -> Vec<String> {
    teams()
        .into_iter()
        .filter(|(_, team)| team == name)
        .map(|(id, _)| id)
        .collect()
}

pub fn print_teams() {
    let rows: Vec<Vec<String>> = teams()
        .into_iter()
        .map(|(id, name)| vec![quoted(&name), id])
        .collect();
    ui::info(ui::table(&["Team Name", "Team ID"], &rows));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(app_id: &str) -> Option<Profile> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.mobileprovision");
        let text = format!(
            "signed\0stuff<plist version=\"1.0\"><dict><key>UUID</key><string>U</string><key>Name</key><string>N</string><key>ProvisionedDevices</key><array><string>d</string></array><key>ExpirationDate</key><date>2031-02-05T10:00:00Z</date><key>Entitlements</key><dict><key>application-identifier</key><string>{app_id}</string><key>get-task-allow</key><true/></dict></dict></plist>more"
        );
        std::fs::write(&path, text).unwrap();
        Profile::read(&path)
    }

    #[test]
    fn profiles_are_read_out_of_their_signature() {
        let found = profile("TEAM.org.app").unwrap();
        assert_eq!((found.uuid.as_str(), found.kind), ("U", Kind::Development));
        assert_eq!(day(&found.expires), "5 Feb 2031");
        assert!(found.covers("org.app") && !found.covers("org.app.x"));
        let wild = profile("TEAM.org.*").unwrap();
        assert!(wild.covers("org.app") && !wild.covers("com.app"));
        assert!(profile("TEAM.*").unwrap().covers("anything"));
    }
}
