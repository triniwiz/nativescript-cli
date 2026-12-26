use std::path::PathBuf;

use anyhow::Result;
use regex::Regex;
use serde_json::{Value, json};

use crate::ctx::Ctx;
use crate::errors::{fail, fail_with_help};
use crate::fsx;
use crate::net::Proxy;
use crate::ui;

const INVALID_URL: &str =
    "The url you have entered is invalid please enter a valid url containing a valid protocol and hostname.";
const NOT_INTERACTIVE: &str =
    "Console is not interactive - you need to supply all command parameters.";

fn cache(ctx: &Ctx) -> PathBuf {
    ctx.profile_dir().join("proxy-cache.json")
}

fn text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn address(settings: &Value) -> Option<String> {
    let host = text(&settings["PROXY_HOSTNAME"]);
    let port = text(&settings["PROXY_PORT"]);
    let protocol = match text(&settings["PROXY_PROTOCOL"]) {
        p if p.is_empty() => "http:".to_string(),
        p => p,
    };
    (!host.is_empty() && !port.is_empty()).then(|| format!("{protocol}//{host}:{port}"))
}

pub fn configured(ctx: &Ctx) -> Option<Proxy> {
    let settings = fsx::try_json(&cache(ctx))?;
    Some(Proxy {
        url: address(&settings)?,
        insecure: settings["ALLOW_INSECURE"] == true,
    })
}

fn summary(ctx: &Ctx) -> String {
    match configured(ctx) {
        Some(proxy) => format!("Proxy Url: {}\nProxy is Enabled", proxy.url),
        None => "No proxy set".into(),
    }
}

pub fn get(ctx: &Ctx) -> Result<()> {
    ui::info(summary(ctx));
    Ok(())
}

pub fn clear(ctx: &Ctx) -> Result<()> {
    fsx::remove(&cache(ctx))?;
    ui::info("Successfully cleared proxy.");
    Ok(())
}

#[derive(Debug, PartialEq)]
struct Address {
    protocol: String,
    user: String,
    password: String,
    host: String,
    port: String,
}

fn parse(url: &str) -> Option<Address> {
    let pattern =
        Regex::new(r"^([A-Za-z][\w+.-]*:)//(?:([^@/]*)@)?(\[[^\]]+\]|[^:/?#]+)(?::(\d*))?").unwrap();
    let parts = pattern.captures(url)?;
    let part = |i| parts.get(i).map_or("", |m: regex::Match| m.as_str()).to_string();
    let auth = part(2);
    let (user, password) = auth.split_once(':').unwrap_or((&auth, ""));
    Some(Address {
        protocol: part(1).to_lowercase(),
        user: user.into(),
        password: password.into(),
        host: part(3),
        port: part(4),
    })
}

fn valid_port(port: &str) -> Option<u16> {
    port.parse().ok().filter(|p| *p > 0)
}

pub fn set(ctx: &Ctx) -> Result<()> {
    let interactive = ui::is_interactive();
    let mut url = ctx.arg(0).unwrap_or_default().to_string();
    if url.is_empty() {
        if !interactive {
            return Err(fail_with_help(NOT_INTERACTIVE));
        }
        url = ui::prompt("Url")?;
    }
    let address = loop {
        match parse(&url) {
            Some(address) => break address,
            None if !interactive => return Err(fail(INVALID_URL)),
            None => {
                ui::warn(INVALID_URL);
                url = ui::prompt("Url")?;
            }
        }
    };

    let given = |i| ctx.arg(i).unwrap_or_default().to_string();
    let (mut user, mut password) = (given(1), given(2));
    let differs = |a: &str, b: &str| !a.is_empty() && !b.is_empty() && a != b;
    if differs(&user, &address.user) || differs(&password, &address.password) {
        return Err(fail(
            "The credentials you have provided in the url address mismatch those passed as command line arguments.",
        ));
    }
    if user.is_empty() {
        user = address.user;
    }
    if password.is_empty() {
        password = address.password;
    }

    let default_port = match address.protocol.as_str() {
        "http:" => "80",
        "https:" => "443",
        _ => "",
    };
    let wanted = if address.port.is_empty() { default_port } else { &address.port };
    let port = match valid_port(wanted) {
        Some(port) => port,
        None if !interactive => {
            let shown = if wanted.is_empty() { "none" } else { wanted };
            return Err(fail(format!("The port you have specified ({shown}) is not valid.")));
        }
        None => loop {
            let port = ui::prompt("Port")?;
            match valid_port(&port) {
                Some(port) => break port,
                None => ui::warn(format!(
                    "Specified port {port} is not valid. Please enter a value between 1 and 65535."
                )),
            }
        },
    };
    if !interactive && !user.is_empty() && password.is_empty() {
        return Err(fail_with_help(NOT_INTERACTIVE));
    }
    let os = if cfg!(target_os = "macos") { "darwin" } else { std::env::consts::OS };
    ui::warn(format!("Note that storing credentials is not supported on {os} yet."));
    ui::warn("Note that `npm` needs to be configured separately to work with a proxy.\nRun 'ns proxy set --help' for more information.");
    let settings = json!({
        "PROXY_PROTOCOL": address.protocol,
        "PROXY_HOSTNAME": address.host,
        "PROXY_PORT": port.to_string(),
        "ALLOW_INSECURE": ctx.flag("insecure"),
    });
    fsx::write(&cache(ctx), fsx::to_json(&settings, "\t"))?;
    ui::info("Successfully setup proxy.\n");
    ui::info(summary(ctx));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_split_into_their_parts() {
        let address = parse("HTTP://me:secret@proxy.local:8080/x").unwrap();
        assert_eq!(address.protocol, "http:");
        assert_eq!((address.user.as_str(), address.password.as_str()), ("me", "secret"));
        assert_eq!((address.host.as_str(), address.port.as_str()), ("proxy.local", "8080"));
        assert_eq!(parse("proxy.local:8080"), None);
        assert_eq!(valid_port("70000"), None);
    }

    #[test]
    fn addresses_need_a_host_and_a_port() {
        let settings = json!({"PROXY_HOSTNAME": "h", "PROXY_PORT": 80, "PROXY_PROTOCOL": "https:"});
        assert_eq!(address(&settings).as_deref(), Some("https://h:80"));
        assert_eq!(address(&json!({"PROXY_HOSTNAME": "h"})), None);
    }
}
