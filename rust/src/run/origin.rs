//! Where the app on each device finds the Vite dev server.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::process::Child;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::{Value, json};

use crate::cleanup;
use crate::devices::{Connection, Device, adb::Adb};
use crate::fsx;
use crate::native::{Event, Platform, bundler};
use crate::packages::semver;
use crate::proc::run;
use crate::ui;

const LOOPBACK: &str = "127.0.0.1";
const ANDROID_EMULATOR_HOST: &str = "10.0.2.2";
const HOLD_SECONDS: u64 = 365 * 24 * 60 * 60;
const TUNNEL_PATIENCE: Duration = Duration::from_secs(10);
const REOPEN_INTERVAL: Duration = Duration::from_secs(60);

fn is_on(name: &str) -> bool {
    let off = ["", "0", "false", "off", "no"];
    std::env::var(name).is_ok_and(|v| !off.contains(&v.trim().to_lowercase().as_str()))
}

fn given_host() -> Option<String> {
    let host = std::env::var("NS_HMR_HOST").ok()?;
    Some(host.trim().to_string()).filter(|h| !h.is_empty())
}

/// Whether nothing asked for another way than a direct line to the device.
fn is_direct_wanted() -> bool {
    !is_on("NS_HMR_PREFER_LAN_HOST") && given_host().is_none()
}

fn is_reverse_wanted() -> bool {
    is_direct_wanted() && !is_on("NS_HMR_NO_ADB_REVERSE")
}

struct Interface {
    address: IpAddr,
    mask: Option<IpAddr>,
    loopback: bool,
}

#[cfg(unix)]
fn interfaces() -> Vec<Interface> {
    use std::net::Ipv4Addr;

    unsafe fn address(from: *const libc::sockaddr) -> Option<IpAddr> {
        // SAFETY: getifaddrs gives either null or an address of the size its family has.
        unsafe {
            match i32::from(from.as_ref()?.sa_family) {
                libc::AF_INET => {
                    let from = &*from.cast::<libc::sockaddr_in>();
                    Some(Ipv4Addr::from(u32::from_be(from.sin_addr.s_addr)).into())
                }
                libc::AF_INET6 => {
                    let from = &*from.cast::<libc::sockaddr_in6>();
                    Some(Ipv6Addr::from(from.sin6_addr.s6_addr).into())
                }
                _ => None,
            }
        }
    }

    let mut found = vec![];
    let mut first = std::ptr::null_mut();
    // SAFETY: the list is only read between getifaddrs and freeifaddrs.
    unsafe {
        if libc::getifaddrs(&mut first) != 0 {
            return found;
        }
        let mut next = first;
        while let Some(entry) = next.as_ref() {
            next = entry.ifa_next;
            if let Some(ip) = address(entry.ifa_addr) {
                found.push(Interface {
                    address: ip,
                    mask: address(entry.ifa_netmask),
                    loopback: entry.ifa_flags & libc::IFF_LOOPBACK as u32 != 0,
                });
            }
        }
        libc::freeifaddrs(first);
    }
    found
}

/// The address used to reach the outside, which is as good as any.
#[cfg(not(unix))]
fn interfaces() -> Vec<Interface> {
    let outward = std::net::UdpSocket::bind("0.0.0.0:0").and_then(|socket| {
        socket.connect("192.0.2.1:9")?;
        socket.local_addr()
    });
    let interface = |address| Interface { address, mask: None, loopback: false };
    outward.map(|a| interface(a.ip())).into_iter().collect()
}

pub fn lan_address() -> Option<String> {
    interfaces().iter().find_map(|i| match i.address {
        IpAddr::V4(ip) if !i.loopback && !ip.is_link_local() => Some(ip.to_string()),
        _ => None,
    })
}

/// Every address of this machine a device could reach, one per interface.
pub fn addresses() -> Vec<String> {
    interfaces()
        .iter()
        .filter(|i| i.address.is_ipv4())
        .map(|i| i.address.to_string())
        .collect()
}

fn address_towards(device: Ipv6Addr) -> Option<String> {
    interfaces().iter().find_map(|i| match (i.address, i.mask) {
        (IpAddr::V6(own), Some(IpAddr::V6(mask))) if own != device => {
            let network = |ip: Ipv6Addr| u128::from(ip) & u128::from(mask);
            (network(own) == network(device)).then(|| own.to_string())
        }
        _ => None,
    })
}

struct Choice<'a> {
    port: u16,
    https: bool,
    given: Option<&'a str>,
    prefer_lan: bool,
    android: bool,
    emulator: bool,
    reversed: bool,
    tunnel: Option<&'a str>,
    lan: Option<&'a str>,
}

impl Choice<'_> {
    fn host(&self) -> &str {
        if let Some(lan) = self.lan.filter(|_| self.prefer_lan) {
            return lan;
        }
        let direct = match (self.android, self.emulator) {
            (true, _) if self.reversed => Some(LOOPBACK),
            (true, true) => Some(ANDROID_EMULATOR_HOST),
            (true, false) => None,
            (false, true) => Some(LOOPBACK),
            (false, false) => self.tunnel,
        };
        direct.or(self.lan).unwrap_or(LOOPBACK)
    }

    fn origin(&self) -> String {
        let scheme = if self.https { "https" } else { "http" };
        let host = self.given.unwrap_or_else(|| self.host());
        let port = |text: &str| text.parse::<u16>().ok().filter(|p| *p > 0);
        let (host, port) = if let Some((address, rest)) =
            host.strip_prefix('[').and_then(|h| h.split_once(']'))
        {
            (format!("[{address}]"), rest.strip_prefix(':').and_then(port).unwrap_or(self.port))
        } else if host.parse::<Ipv6Addr>().is_ok() {
            (format!("[{host}]"), self.port)
        } else {
            match host.split_once(':').and_then(|(h, p)| Some((h, port(p)?))) {
                Some((host, port)) => (host.into(), port),
                None => (host.into(), self.port),
            }
        };
        format!("{scheme}://{host}:{port}")
    }
}

fn has_reverse(adb: &Adb, port: u16) -> Result<bool> {
    let port = format!("tcp:{port}");
    adb.attempt(&["wait-for-device"])?;
    for _ in 0..3 {
        adb.attempt(&["reverse", &port, &port])?;
        if adb.attempt(&["reverse", "--list"])?.contains(&port) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Lets Vite plugins that expect it find the dev server on the device's own loopback address.
pub fn reverse_before_build(device: &Device) -> Result<()> {
    let Some(adb) = device.host.adb().filter(|_| {
        !is_on("NS_HMR_NO_ADB_REVERSE") && !is_on("NS_HMR_PREFER_LAN_HOST")
    }) else {
        return Ok(());
    };
    let (id, port) = (device.id(), bundler::dev_server_port(Platform::Android)?);
    bundler::pass_on("NS_ADB_PATH", &crate::android::tools::adb().to_string_lossy());
    bundler::pass_on("NS_DEVICE_SERIAL", id);
    if has_reverse(adb, port)? {
        bundler::pass_on("NS_ADB_REVERSE_READY", "1");
        ui::info(format!(
            "Set up adb reverse tcp:{port} tcp:{port} for {id} (Vite HMR routes device-side 127.0.0.1:{port} through ADB)."
        ));
    } else {
        ui::warn(format!(
            "Could not confirm 'adb reverse tcp:{port}' on {id} (device adbd slow/unresponsive). Vite HMR will fall back to 10.0.2.2. If this persists, cold-boot/wipe the emulator, or set NS_HMR_NO_ADB_REVERSE=1."
        ));
    }
    Ok(())
}

pub fn reverse_before_launch(device: &Device) -> Result<()> {
    let Some(adb) = device.host.adb().filter(|_| bundler::is_passed_on("NS_ADB_REVERSE_READY"))
    else {
        return Ok(());
    };
    let (id, port) = (device.id(), bundler::dev_server_port(Platform::Android)?);
    if !has_reverse(adb, port)? {
        ui::warn(format!(
            "adb reverse tcp:{port} was not active before launch on {id}; the app may fail to reach the Vite dev server at 127.0.0.1:{port}."
        ));
    }
    Ok(())
}

struct Tunnel {
    address: Option<String>,
    holder: Option<Arc<Mutex<Child>>>,
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        if let Some(holder) = &self.holder {
            let mut holder = holder.lock().unwrap();
            cleanup::keep(holder.id());
            let _ = holder.kill();
            let _ = holder.wait();
        }
    }
}

/// What CoreDevice knows about the way a device is connected.
fn connection(id: &str) -> Option<Value> {
    let dir = tempfile::Builder::new().prefix("ns-devicectl-").tempdir().ok()?;
    let report = dir.path().join("devices.json");
    run("xcrun")
        .args(["devicectl", "list", "devices", "--quiet", "--timeout", "10", "--json-output"])
        .arg(&report)
        .capture()
        .ok()?;
    let report = fsx::try_json(&report)?;
    let devices = report["result"]["devices"].as_array()?;
    let device = devices.iter().find(|d| d["hardwareProperties"]["udid"] == id)?;
    Some(device["connectionProperties"].clone())
}

fn why_no_tunnel(device: &Device) -> Option<String> {
    let version = device.info.version.as_deref().unwrap_or_default();
    if !cfg!(target_os = "macos") {
        Some("not on macOS".into())
    } else if device.emulator {
        Some("it is a simulator".into())
    } else if !device.info.connections.contains(&Connection::Usb) {
        Some("it is not connected over USB".into())
    } else if device.platform() == Platform::Ios && !semver::coerced_gte(version, "17.0.0") {
        Some(format!("iOS {version} has no CoreDevice tunnel"))
    } else {
        None
    }
}

fn open_tunnel(device: &Device, events: &Sender<Event>) -> Tunnel {
    let id = device.id();
    let mut tunnel = Tunnel { address: None, holder: None };
    let without = |reason: &str| ui::trace(format!("Not using a USB tunnel for {id}: {reason}."));
    if let Some(reason) = why_no_tunnel(device) {
        without(&reason);
        return tunnel;
    }
    if connection(id).is_none_or(|c| c["transportType"] != "wired") {
        without("devicectl does not see it on a cable");
        return tunnel;
    }
    let holder = run("xcrun")
        .args(["devicectl", "device", "notification", "observe", "--device", id])
        .args(["--name", "org.nativescript.cli.usb-tunnel"])
        .args(["--session-timeout", &HOLD_SECONDS.to_string()])
        .args(["--timeout", &(HOLD_SECONDS + 60).to_string(), "--quiet"])
        .command()
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    let holder = match holder {
        Ok(holder) => holder,
        Err(error) => {
            without(&error.to_string());
            return tunnel;
        }
    };
    cleanup::kill(holder.id());
    let holder = Arc::new(Mutex::new(holder));
    tunnel.holder = Some(holder.clone());
    let deadline = Instant::now() + TUNNEL_PATIENCE;
    let address = loop {
        let state = connection(id).unwrap_or_default();
        if state["tunnelState"] == "connected"
            && let Some(address) = state["tunnelIPAddress"].as_str()
        {
            break address.parse().ok().and_then(address_towards);
        }
        let ended = !matches!(holder.lock().unwrap().try_wait(), Ok(None));
        if ended || Instant::now() >= deadline {
            break None;
        }
        std::thread::sleep(Duration::from_millis(500));
    };
    let Some(address) = address else {
        without("the tunnel did not come up");
        return Tunnel { address: None, holder: tunnel.holder.take() };
    };
    ui::info(format!(
        "Using the USB tunnel to {} (Mac address {address}) for the Vite dev server.",
        device.info.name
    ));
    tunnel.address = Some(address.clone());
    let (id, events, holder) = (id.to_string(), events.clone(), Arc::downgrade(&holder));
    std::thread::spawn(move || {
        while let Some(holder) = holder.upgrade() {
            if !matches!(holder.lock().unwrap().try_wait(), Ok(None)) {
                ui::warn(format!(
                    "The USB tunnel to {id} closed, so the app can no longer reach the Vite dev server at {address}."
                ));
                let _ = events.send(Event::TunnelLost(id));
                return;
            }
            drop(holder);
            std::thread::sleep(Duration::from_millis(500));
        }
    });
    tunnel
}

#[derive(Default)]
pub struct Origins {
    chosen: HashMap<String, (Platform, String)>,
    tunnels: HashMap<String, Tunnel>,
    reopened: HashMap<String, Instant>,
}

impl Origins {
    fn choose(&mut self, device: &Device, reversed: bool) -> Result<String> {
        let (platform, id) = (device.platform(), device.id());
        let (given, lan) = (given_host(), lan_address());
        let tunnel = self.tunnels.get(id).and_then(|t| t.address.as_deref());
        let android = platform == Platform::Android;
        let choice = Choice {
            port: bundler::dev_server_port(platform)?,
            https: std::env::var("NS_HTTPS").is_ok_and(|v| v == "1" || v == "true"),
            given: given.as_deref(),
            prefer_lan: is_on("NS_HMR_PREFER_LAN_HOST"),
            android,
            emulator: device.emulator,
            reversed,
            tunnel,
            lan: lan.as_deref(),
        };
        let origin = choice.origin();
        let unreachable = !device.emulator && !(android && reversed);
        if unreachable && given.is_none() && tunnel.is_none() && lan.is_none() {
            ui::warn(format!(
                "Found no LAN address on this machine, so {} may not reach the Vite dev server at {origin}. Set NS_HMR_HOST to an address the device can reach.",
                device.info.name
            ));
        }
        self.chosen.insert(id.into(), (platform, origin.clone()));
        Ok(origin)
    }

    fn open_tunnel(&mut self, device: &Device, events: &Sender<Event>) {
        if device.platform().is_apple() && !device.emulator && is_direct_wanted() {
            self.tunnels.insert(device.id().into(), open_tunnel(device, events));
        }
    }

    /// Finds the best way from the device to the dev server.
    pub fn prepare(&mut self, device: &Device, events: &Sender<Event>) -> Result<()> {
        let id = device.id();
        let mut unconfirmed = None;
        let mut reversed = false;
        if let Some(adb) = device.host.adb() {
            if is_reverse_wanted() {
                let port = bundler::dev_server_port(Platform::Android)?;
                reversed = has_reverse(adb, port).unwrap_or(false);
                unconfirmed = (!reversed).then_some(port);
            }
        } else if !self.tunnels.contains_key(id) {
            self.open_tunnel(device, events);
        }
        let origin = self.choose(device, reversed)?;
        match unconfirmed {
            Some(port) => ui::warn(format!(
                "Could not confirm 'adb reverse tcp:{port}' on {id}, so the app uses the Vite dev server at {origin}. If this persists, cold-boot or wipe the emulator, or set NS_HMR_NO_ADB_REVERSE=1."
            )),
            None => {
                ui::info(format!("{} uses the Vite dev server at {origin}.", device.info.name))
            }
        }
        Ok(())
    }

    /// Finds another way once the tunnel is gone. Gives nothing when there is no other.
    pub fn after_lost_tunnel(
        &mut self,
        device: &Device,
        events: &Sender<Event>,
    ) -> Result<Option<String>> {
        let id = device.id();
        let Some((_, previous)) = self.chosen.get(id).cloned() else {
            return Ok(None);
        };
        self.tunnels.remove(id);
        if self.reopened.get(id).is_none_or(|at| at.elapsed() >= REOPEN_INTERVAL) {
            self.reopened.insert(id.into(), Instant::now());
            self.open_tunnel(device, events);
        }
        let origin = self.choose(device, false)?;
        Ok(Some(origin).filter(|origin| *origin != previous))
    }

    pub fn file(&self, device: &str) -> Option<String> {
        let (platform, origin) = self.chosen.get(device)?;
        let token = bundler::dev_server_token(*platform);
        Some(json!({"origin": origin, "token": token}).to_string())
    }

    pub fn forget(&mut self, device: &str) {
        self.chosen.remove(device);
        self.tunnels.remove(device);
        self.reopened.remove(device);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn origin(change: impl FnOnce(&mut Choice<'static>)) -> String {
        let mut choice = Choice {
            port: 5173,
            https: false,
            given: None,
            prefer_lan: false,
            android: false,
            emulator: true,
            reversed: false,
            tunnel: None,
            lan: Some("192.168.1.2"),
        };
        change(&mut choice);
        choice.origin()
    }

    #[test]
    fn the_shortest_way_to_the_dev_server_wins() {
        assert_eq!(origin(|_| {}), "http://127.0.0.1:5173");
        assert_eq!(origin(|c| c.android = true), "http://10.0.2.2:5173");
        assert_eq!(origin(|c| c.prefer_lan = true), "http://192.168.1.2:5173");
        assert_eq!(origin(|c| c.emulator = false), "http://192.168.1.2:5173");
        let tunneled = |c: &mut Choice| {
            c.emulator = false;
            c.tunnel = Some("fd00::1");
        };
        assert_eq!(origin(tunneled), "http://[fd00::1]:5173");
        let reversed = |c: &mut Choice| (c.android, c.reversed) = (true, true);
        assert_eq!(origin(reversed), "http://127.0.0.1:5173");
    }

    #[test]
    fn a_given_host_can_carry_a_port() {
        let given = |host| origin(|c| c.given = Some(host));
        assert_eq!(given("dev.local"), "http://dev.local:5173");
        assert_eq!(given("dev.local:80"), "http://dev.local:80");
        assert_eq!(given("[::1]:81"), "http://[::1]:81");
        assert_eq!(given("::1"), "http://[::1]:5173");
        assert_eq!(origin(|c| (c.given, c.https) = (Some("a:0"), true)), "https://a:0:5173");
    }
}
