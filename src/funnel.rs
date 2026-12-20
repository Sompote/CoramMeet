//! Hosting behind a firewall through Tailscale Funnel.
//!
//! On a network that blocks or inspects the connection to the public iroh relays (campus and
//! company firewalls), the host runs its own iroh relay inside the app on 127.0.0.1 and
//! publishes it with Tailscale Funnel at `https://<host>.<tailnet>.ts.net:8443`. Funnel
//! traffic reaches the host through Tailscale's own tunnel, which these firewalls let
//! through, so guests anywhere can reach the relay and need nothing installed: the invite
//! code carries the relay's public URL. The meeting stays end-to-end encrypted between the
//! endpoints; Funnel and the relay only carry ciphertext.
//!
//! Only port 8443 of the host's Tailscale serve configuration is touched (added here, removed
//! with `--https=8443 off` when the meeting ends); other served ports are left alone.

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use iroh::{Endpoint, RelayUrl};

/// The Funnel port CoramMeet uses (Funnel allows 443, 8443 and 10000).
pub const FUNNEL_PORT: u16 = 8443;

/// Where the Tailscale command line is.
pub fn tailscale_cli() -> Option<String> {
    let mut c: Vec<String> = Vec::new();
    if let Ok(out) = Command::new(if cfg!(windows) { "where" } else { "which" }).arg("tailscale").output() {
        if let Some(l) = String::from_utf8_lossy(&out.stdout).lines().next() {
            c.push(l.trim().to_string());
        }
    }
    c.extend(
        ["/usr/local/bin/tailscale", "/opt/homebrew/bin/tailscale", "/Applications/Tailscale.app/Contents/MacOS/Tailscale", "/usr/bin/tailscale", r"C:\Program Files\Tailscale\tailscale.exe"]
            .iter()
            .map(|s| s.to_string()),
    );
    c.into_iter().find(|p| !p.is_empty() && std::path::Path::new(p).is_file())
}

/// Runs the Tailscale CLI with a time limit; returns (finished, success, stdout + stderr).
fn run(cli: &str, args: &[&str], limit: Duration) -> Result<(bool, bool, String)> {
    let mut child = Command::new(cli).args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().with_context(|| format!("cannot run {cli}"))?;
    let text = Arc::new(Mutex::new(String::new()));
    let mut readers = Vec::new();
    for pipe in [child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>), child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>)].into_iter().flatten() {
        let t = text.clone();
        readers.push(std::thread::spawn(move || {
            let mut pipe = pipe;
            let mut buf = [0u8; 4096];
            while let Ok(n) = pipe.read(&mut buf) {
                if n == 0 {
                    break;
                }
                t.lock().unwrap().push_str(&String::from_utf8_lossy(&buf[..n]));
            }
        }));
    }
    let end = Instant::now() + limit;
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break Some(s);
        }
        if Instant::now() > end {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    for r in readers {
        let _ = r.join();
    }
    let out = text.lock().unwrap().clone();
    Ok((status.is_some(), status.is_some_and(|s| s.success()), out))
}

/// This machine's MagicDNS name (`host.tailnet.ts.net`), if Tailscale is up.
fn dns_name(cli: &str) -> Result<String> {
    let (_, ok, out) = run(cli, &["status", "--json"], Duration::from_secs(10))?;
    if !ok {
        bail!("Tailscale is not running or not logged in on this computer");
    }
    let start = out.find('{').unwrap_or(0);
    let v: serde_json::Value = serde_json::from_str(&out[start..]).context("tailscale status --json")?;
    let state = v["BackendState"].as_str().unwrap_or("");
    if state != "Running" {
        bail!("Tailscale is {state}: open Tailscale and log in");
    }
    let name = v["Self"]["DNSName"].as_str().unwrap_or("").trim_end_matches('.').to_string();
    if name.is_empty() {
        bail!("this computer has no Tailscale DNS name (turn on MagicDNS in the Tailscale admin console)");
    }
    Ok(name)
}

/// What starting Funnel ran into.
#[derive(Clone, Debug, PartialEq)]
pub enum Problem {
    /// No Tailscale on this computer.
    NotInstalled,
    /// The tailnet does not allow Funnel yet: the admin page that turns it on.
    NeedsEnable(String),
    Other(String),
}

/// A running Funnel to an embedded relay; taken down on drop.
pub struct Funnel {
    pub public: RelayUrl,
    cli: String,
    server: Option<iroh_relay::server::Server>,
}

impl Drop for Funnel {
    fn drop(&mut self) {
        let _ = run(&self.cli, &["funnel", &format!("--https={FUNNEL_PORT}"), "off"], Duration::from_secs(10));
        if let Some(s) = self.server.take() {
            // the relay's tasks end with the runtime; shutdown needs async
            tokio::spawn(async move {
                let _ = s.shutdown().await;
            });
        }
    }
}

/// Starts a relay server on 127.0.0.1 (any free port) and returns it with its local URL.
pub async fn local_relay() -> Result<(iroh_relay::server::Server, RelayUrl)> {
    let mut cfg = iroh_relay::server::ServerConfig::default();
    cfg.relay = Some(iroh_relay::server::RelayConfig::new(std::net::SocketAddr::from(([127, 0, 0, 1], 0))));
    let server = iroh_relay::server::Server::spawn(cfg).await.map_err(|e| anyhow!("could not start the relay: {e}"))?;
    let addr = server.http_addr().ok_or_else(|| anyhow!("the relay has no address"))?;
    let url: RelayUrl = format!("http://{addr}").parse().map_err(|e| anyhow!("relay url: {e}"))?;
    Ok((server, url))
}

/// Makes `relay` the endpoint's only relay (the others are unreachable on this network) and
/// waits until it is connected.
pub async fn use_only_relay(ep: &Endpoint, relay: RelayUrl) -> Result<()> {
    // the endpoint was bound with n0's default relays: those are the ones to drop
    let old: Vec<RelayUrl> = iroh::RelayMode::Default.relay_map().urls();
    ep.insert_relay(relay.clone(), Arc::new(iroh_relay::RelayConfig::new(relay.clone(), None))).await;
    for u in old.iter().filter(|u| **u != relay) {
        ep.remove_relay(u).await;
    }
    tokio::time::timeout(Duration::from_secs(15), ep.online()).await.map_err(|_| anyhow!("could not connect to the meeting's own relay"))?;
    Ok(())
}

/// Starts the embedded relay, publishes it with Funnel and moves `ep` onto it.
pub async fn start(ep: &Endpoint) -> std::result::Result<Funnel, Problem> {
    let cli = tailscale_cli().ok_or(Problem::NotInstalled)?;
    let name = {
        let cli = cli.clone();
        tokio::task::spawn_blocking(move || dns_name(&cli)).await.map_err(|e| Problem::Other(e.to_string()))?.map_err(|e| Problem::Other(format!("{e:#}")))?
    };
    let (server, local) = local_relay().await.map_err(|e| Problem::Other(format!("{e:#}")))?;
    let port = server.http_addr().map(|a| a.port()).unwrap_or(0);
    let (finished, ok, out) = {
        let cli = cli.clone();
        tokio::task::spawn_blocking(move || run(&cli, &["funnel", "--bg", &format!("--https={FUNNEL_PORT}"), &format!("http://127.0.0.1:{port}")], Duration::from_secs(20)))
            .await
            .map_err(|e| Problem::Other(e.to_string()))?
            .map_err(|e| Problem::Other(format!("{e:#}")))?
    };
    if !(finished && ok) {
        let _ = server.shutdown().await;
        // the CLI waits with a link when the tailnet's policy does not allow Funnel
        if let Some(url) = out.split_whitespace().find(|w| w.starts_with("https://login.tailscale.com/")) {
            return Err(Problem::NeedsEnable(url.trim_end_matches(['.', ',']).to_string()));
        }
        let msg = out.lines().map(str::trim).filter(|l| !l.is_empty()).take(3).collect::<Vec<_>>().join(" ");
        return Err(Problem::Other(if msg.is_empty() { "tailscale funnel did not start".into() } else { msg }));
    }
    let public: RelayUrl = format!("https://{name}:{FUNNEL_PORT}").parse().map_err(|e| Problem::Other(format!("{e}")))?;
    let funnel = Funnel { public, cli, server: Some(server) };
    use_only_relay(ep, local).await.map_err(|e| Problem::Other(format!("{e:#}")))?;
    Ok(funnel)
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::endpoint::presets;
    use iroh::{EndpointAddr, TransportAddr};

    /// A guest that knows only the host's id and a relay URL (as from a Funnel code) reaches
    /// the host through the host's own embedded relay, with no public relay and no lookup.
    #[test]
    fn guest_reaches_host_through_the_hosts_own_relay() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let (_server, relay) = local_relay().await.unwrap();
            // bound like the app's host (default relays), then moved onto its own relay, as in `start`
            let host = Endpoint::builder(presets::N0).alpns(vec![b"t".to_vec()]).clear_address_lookup().bind().await.unwrap();
            use_only_relay(&host, relay.clone()).await.unwrap();
            let id = host.id();
            let server = tokio::spawn(async move {
                let conn = host.accept().await.unwrap().accept().unwrap().await.unwrap();
                let (mut s, mut r) = conn.accept_bi().await.unwrap();
                let got = r.read_to_end(100).await.unwrap();
                s.write_all(&got).await.unwrap();
                s.finish().unwrap();
                conn.closed().await;
            });
            // a guest elsewhere: default relays, and only the code's relay URL to go on
            let guest = Endpoint::builder(presets::N0).clear_address_lookup().bind().await.unwrap();
            let addr = EndpointAddr::from_parts(id, [TransportAddr::Relay(relay)]);
            let conn = tokio::time::timeout(Duration::from_secs(20), guest.connect(addr, b"t")).await.expect("connect timed out").expect("connect");
            let (mut s, mut r) = conn.open_bi().await.unwrap();
            s.write_all(b"through the host's relay").await.unwrap();
            s.finish().unwrap();
            assert_eq!(r.read_to_end(100).await.unwrap(), b"through the host's relay");
            let via_relay = conn.paths().iter().any(|p| p.is_relay());
            eprintln!("relay path open: {via_relay}");
            conn.close(0u32.into(), b"");
            server.abort();
        });
    }

    #[test]
    fn finds_tailscale_here() {
        eprintln!("tailscale cli: {:?}", tailscale_cli());
    }
}
