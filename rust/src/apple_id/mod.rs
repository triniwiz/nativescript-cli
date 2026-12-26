//! Sessions with App Store Connect.

mod srp;

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use serde_json::{Value, json};
use sha1::{Digest, Sha1};

use crate::errors::fail;
use crate::net::{self, Response};
use crate::ui;

const PORTAL: &str = "https://appstoreconnect.apple.com";
const AUTH: &str = "https://idmsa.apple.com/appleauth";
const WIDGET_KEY: &str = "e0b80c3bf78523bfe80974d320935bfa30add02e1bff88ec2166c6bd5a706c42";
const USER_COOKIES: [&str; 6] = ["myacinfo", "dqsid", "itctx", "itcdq", "acn01", "DES"];
const WEB_COOKIES: [&str; 3] = ["wosid", "woinst", "itctx"];
const JSON: (&str, &str) = ("Content-Type", "application/json");

type Cookies = BTreeMap<String, String>;

fn take_cookies<'a>(from: impl Iterator<Item = &'a str>, wanted: &[&str]) -> Cookies {
    from.flat_map(|header| header.split(';'))
        .filter_map(|cookie| cookie.trim().split_once('='))
        .filter(|(name, _)| wanted.iter().any(|wanted| name.starts_with(wanted)))
        .map(|(name, value)| (name.into(), value.into()))
        .collect()
}

fn cookie_header(cookies: &Cookies) -> String {
    cookies.iter().map(|(name, value)| format!("{name}={value}")).collect::<Vec<_>>().join("; ")
}

#[derive(Default)]
pub struct Options<'a> {
    pub session: Option<&'a str>,
    pub app_password: Option<&'a str>,
    /// The password is going to be used for an upload, which needs its own with two factors.
    pub uploads: bool,
}

pub struct Session {
    cookies: Cookies,
    pub are_credentials_valid: bool,
    accounts: Vec<Value>,
}

pub struct App {
    pub name: String,
    pub bundle_id: String,
}

fn seconds_since_epoch() -> i64 {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    now.map_or(0, |time| time.as_secs() as i64)
}

fn compact_date(seconds: i64) -> String {
    let (days, rest) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let of_era = shifted.rem_euclid(146_097);
    let year_of_era = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * of_year + 2) / 153;
    let day = of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 { shifted_month + 3 } else { shifted_month - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!("{year}{month:02}{day:02}{:02}{:02}{:02}", rest / 3600, rest % 3600 / 60, rest % 60)
}

fn starts_with_zeros(digest: &[u8], bits: usize) -> bool {
    (0..bits.min(digest.len() * 8)).all(|bit| digest[bit / 8] >> (7 - bit % 8) & 1 == 0)
}

/// The proof of work Apple asks for before it checks a password.
fn hashcash(bits: usize, challenge: &str, date: &str) -> String {
    (0u64..)
        .map(|counter| format!("1:{bits}:{date}:{challenge}::{counter}"))
        .find(|attempt| starts_with_zeros(&Sha1::digest(attempt), bits))
        .expect("the counter does not run out")
}

fn answer_challenge(response: &Response) -> Option<String> {
    let bits = response.header("X-Apple-HC-Bits")?.parse().ok().filter(|bits| *bits <= 32)?;
    let challenge = response.header("X-Apple-HC-Challenge")?;
    Some(hashcash(bits, challenge, &compact_date(seconds_since_epoch())))
}

/// The key App Store Connect currently identifies itself with.
fn widget_key() -> String {
    let from_logout = || {
        let response = net::request("HEAD", &format!("{PORTAL}/logout"), &[], None).ok()?;
        let query = response.header("location")?.split_once('?')?.1;
        let key = query.split('&').find_map(|pair| pair.strip_prefix("widgetKey="))?;
        Some(key.to_string()).filter(|key| !key.is_empty())
    };
    let from_config = || {
        let url = format!("{PORTAL}/olympus/v1/app/config?hostname=itunesconnect.apple.com");
        let config = net::request("GET", &url, &[], None).ok()?.accepted().ok()?.json().ok()?;
        config["authServiceKey"].as_str().map(String::from)
    };
    from_logout().or_else(from_config).unwrap_or_else(|| WIDGET_KEY.into())
}

fn sign_in(user: &str, password: &str, key: &str) -> Result<Response> {
    let headers = [
        JSON,
        ("X-Requested-With", "XMLHttpRequest"),
        ("X-Apple-Widget-Key", key),
        ("Accept", "application/json, text/javascript"),
    ];
    let client = srp::Client::new()?;
    let hello = json!({
        "a": client.public(),
        "protocols": ["s2k", "s2k_fo"],
        "accountName": user,
    });
    let url = format!("{AUTH}/auth/signin/init");
    let offer = net::request("POST", &url, &headers, Some(&hello))?;
    if offer.status != 200 {
        return Ok(offer);
    }
    let offer = offer.json()?;
    let bytes = |name: &str| {
        BASE64_STANDARD
            .decode(offer[name].as_str().unwrap_or_default())
            .with_context(|| format!("Apple sent an invalid {name}."))
    };
    let proof = client.prove(
        user,
        password,
        offer["protocol"].as_str().unwrap_or_default(),
        &bytes("salt")?,
        offer["iteration"].as_u64().unwrap_or_default().try_into()?,
        &bytes("b")?,
    )?;
    let page = net::request("GET", &format!("{AUTH}/auth/signin?widgetKey={key}"), &[], None)?;
    let work = answer_challenge(&page).unwrap_or_default();
    let mut headers = headers.to_vec();
    headers.push(("X-Apple-HC", &work));
    let answer = json!({
        "accountName": user,
        "m1": proof.m1,
        "m2": proof.m2,
        "c": offer["c"],
    });
    let url = format!("{AUTH}/auth/signin/complete?isRememberMeEnabled=false");
    net::request("POST", &url, &headers, Some(&answer))
}

impl Session {
    pub fn open(user: &str, password: &str, options: &Options) -> Result<Self> {
        let mut session =
            Self { cookies: Cookies::new(), are_credentials_valid: true, accounts: vec![] };
        match options.session {
            Some(encoded) => {
                let decoded = BASE64_STANDARD
                    .decode(encoded.trim())
                    .map_err(|_| fail("The --appleSessionBase64 value is not valid base64."))?;
                let decoded = String::from_utf8_lossy(&decoded).into_owned();
                session.cookies = take_cookies(std::iter::once(decoded.as_str()), &USER_COOKIES);
            }
            None => session.log_in(user, password, options)?,
        }
        if session.are_credentials_valid {
            session.load_accounts()?;
        }
        Ok(session)
    }

    fn remember(&mut self, response: &Response) {
        self.cookies.extend(take_cookies(response.all("set-cookie"), &USER_COOKIES));
    }

    fn log_in(&mut self, user: &str, password: &str, options: &Options) -> Result<()> {
        let key = widget_key();
        let response = sign_in(user, password, &key)?;
        match response.status {
            401 | 403 => {
                self.are_credentials_valid = false;
                return Ok(());
            }
            409 => {
                if options.uploads && options.app_password.is_none() {
                    return Err(fail("Your account has two-factor authentication enabled but --appleApplicationSpecificPassword option is not provided.\nTo generate an application-specific password, please go to https://appleid.apple.com/account/manage.\nThis password will be used for the iTunes Transporter, which is used to upload your application."));
                }
                if options.uploads && !ui::is_interactive() {
                    return Err(fail("Your account has two-factor authentication enabled, but your console is not interactive.\nFor more details how to set up your environment, please execute \"ns publish ios --help\"."));
                }
                self.confirm(&response, &key)?;
            }
            _ => self.remember(&response.accepted()?),
        }
        let session = net::request(
            "GET",
            &format!("{PORTAL}/olympus/v1/session"),
            &[("Cookie", &self.cookie())],
            None,
        )?;
        self.remember(&session.accepted()?);
        Ok(())
    }

    fn confirm(&mut self, sign_in: &Response, key: &str) -> Result<()> {
        let work = answer_challenge(sign_in).unwrap_or_default();
        let headers = [
            JSON,
            ("Accept", "application/json"),
            ("scnt", sign_in.header("scnt").unwrap_or_default()),
            ("X-Apple-Id-Session-Id", sign_in.header("x-apple-id-session-id").unwrap_or_default()),
            ("X-Apple-Widget-Key", key),
            ("X-Apple-HC", &work),
        ];
        let options = net::request("GET", &format!("{AUTH}/auth"), &headers, None)?.accepted()?;
        let options = options.json()?;
        let phones = options["trustedPhoneNumbers"].as_array().cloned().unwrap_or_default();
        let only_phones = options["noTrustedDevices"] == true;
        let [first, others @ ..] = phones.as_slice() else {
            return Err(fail("Although response from Apple indicated activated Two-step Verification or Two-factor Authentication, NativeScript CLI don't know how to handle this response."));
        };
        if only_phones && !others.is_empty() {
            return Err(fail("The NativeScript CLI does not support SMS authenticaton with multiple registered phone numbers."));
        }
        let length = options["securityCode"]["length"].as_u64().unwrap_or(6);
        let code = ui::prompt(&format!("Please enter the {length} digit code"))?;
        let mut answer = json!({"securityCode": {"code": code.trim()}});
        let mut by = "trusteddevice";
        if only_phones {
            by = "phone";
            answer["mode"] = "sms".into();
            answer["phoneNumber"] = json!({"id": first["id"]});
        }
        let url = format!("{AUTH}/auth/verify/{by}/securitycode");
        net::request("POST", &url, &headers, Some(&answer))?.accepted()?;
        let trust = net::request("GET", &format!("{AUTH}/auth/2sv/trust"), &headers, None)?;
        self.remember(&trust.accepted()?);
        Ok(())
    }

    fn load_accounts(&mut self) -> Result<()> {
        let url = format!("{PORTAL}/WebObjects/iTunesConnect.woa/ra/user/detail");
        let response = net::request("GET", &url, &[JSON, ("Cookie", &self.cookie())], None)?;
        let response = response.accepted()?;
        self.remember(&response);
        let details = response.json()?;
        self.accounts =
            details["data"]["associatedAccounts"].as_array().cloned().unwrap_or_default();
        Ok(())
    }

    pub fn cookie(&self) -> String {
        cookie_header(&self.cookies)
    }

    fn cookie_for(&self, provider: &Value) -> Result<String> {
        let response = net::request(
            "POST",
            &format!("{PORTAL}/olympus/v1/session"),
            &[
                JSON,
                ("Accept", "application/json, text/plain, */*"),
                ("X-Csrf-Itc", "itc"),
                ("X-Requested-With", "olympus-ui"),
                ("Cookie", &self.cookie()),
            ],
            Some(&json!({"provider": {"providerId": provider}})),
        )?
        .accepted()?;
        let mut cookies = self.cookies.clone();
        cookies.extend(take_cookies(response.all("set-cookie"), &WEB_COOKIES));
        Ok(cookie_header(&cookies))
    }

    pub fn apps(&self) -> Result<Vec<App>> {
        let mut apps = vec![];
        for account in &self.accounts {
            let cookie = self.cookie_for(&account["contentProvider"]["contentProviderId"])?;
            let mut page = Some(format!("{PORTAL}/iris/v1/apps?include=appStoreVersions"));
            while let Some(url) = page.filter(|url| url.starts_with(PORTAL)) {
                let response = net::request("GET", &url, &[JSON, ("Cookie", &cookie)], None)?;
                let list = response.accepted()?.json()?;
                let text = |app: &Value, key: &str| {
                    app["attributes"][key].as_str().unwrap_or_default().to_string()
                };
                apps.extend(list["data"].as_array().into_iter().flatten().map(|app| App {
                    name: text(app, "name"),
                    bundle_id: text(app, "bundleId"),
                }));
                page = list["links"]["next"].as_str().map(String::from);
            }
        }
        Ok(apps)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_known_cookies_are_kept() {
        let headers = ["myacinfo=abc==; Domain=apple.com; Path=/", "DES5x=1; Secure", "other=2"];
        let cookies = take_cookies(headers.into_iter(), &USER_COOKIES);
        assert_eq!(cookie_header(&cookies), "DES5x=1; myacinfo=abc==");
    }

    #[test]
    fn work_starts_with_the_wanted_zeros() {
        let work = hashcash(10, "4d74fb15eb23f465f1f6fcbf534e5877", "20230223170600");
        assert!(work.starts_with("1:10:20230223170600:4d74fb15eb23f465f1f6fcbf534e5877::"));
        assert!(starts_with_zeros(&Sha1::digest(&work), 10));
        assert!(!starts_with_zeros(&[0, 0b0010_0000], 11) && starts_with_zeros(&[0, 0x20], 10));
    }

    #[test]
    fn dates_are_compact() {
        assert_eq!(compact_date(0), "19700101000000");
        assert_eq!(compact_date(1_709_210_096), "20240229123456");
    }
}
