use serde_json::Value;
use std::{process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
    time::timeout,
};

type Result<T> = std::result::Result<T, &'static str>;
const EXE: &str = r"C:\Program Files\Tailscale\tailscale.exe";

fn command() -> Command {
    let mut cmd = Command::new(EXE);
    cmd.stdin(Stdio::null()).kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    cmd
}

async fn query(args: &[&str]) -> Result<Value> {
    let output = timeout(Duration::from_secs(10), command().args(args).output())
        .await
        .map_err(|_| "Tailscale timed out.")?
        .map_err(|_| "Install Tailscale for Windows.")?;
    if !output.status.success() {
        return Err("Check Tailscale sign-in and try again.");
    }
    serde_json::from_slice(&output.stdout).map_err(|_| "Cannot read Tailscale state.")
}

fn origin_for(status: &Value, config: &Value) -> Result<String> {
    if status["BackendState"] != "Running" {
        return Err("Connect Tailscale first.");
    }
    if !config.as_object().is_some_and(|c| c.is_empty()) {
        return Err("Existing Serve or Funnel configuration. No change made.");
    }
    let dns = status["Self"]["DNSName"]
        .as_str()
        .unwrap_or("")
        .trim_end_matches('.');
    if !dns.ends_with(".ts.net")
        || !dns
            .split('.')
            .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
    {
        return Err("Check your Tailscale DNS name.");
    }
    Ok(format!("https://{dns}"))
}

pub async fn origin() -> Result<String> {
    origin_for(
        &query(&["status", "--json"]).await?,
        &query(&["funnel", "status", "--json"]).await?,
    )
}

// A foreground Funnel belongs to this process. Never reset another app's share.
pub async fn open(
    port: u16,
    origin: &str,
    events: &std::sync::mpsc::Sender<String>,
) -> Result<Child> {
    let target = format!("http://127.0.0.1:{port}");
    let mut child = command()
        .args(["funnel", "--https=443", &target])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| "Could not start Funnel.")?;
    let mut out = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut err = BufReader::new(child.stderr.take().unwrap()).lines();
    let mut seen = false;
    let mut stdout = true;
    let mut stderr = true;
    let deadline = tokio::time::sleep(Duration::from_secs(50));
    tokio::pin!(deadline);
    while stdout || stderr {
        let line = tokio::select! {
            _=&mut deadline => return Err("Check Funnel permissions and retry."),
            l=out.next_line(),if stdout=>{if !matches!(l,Ok(Some(_))){stdout=false;} l},
            l=err.next_line(),if stderr=>{if !matches!(l,Ok(Some(_))){stderr=false;} l}
        };
        let Ok(Some(line)) = line else { continue };
        if let Some(link) = line
            .split_whitespace()
            .find(|s| s.starts_with("https://login.tailscale.com/"))
        {
            let _ = events.send(format!("log:Funnel setup required. {link}"));
            return Err("Enable Funnel in Tailscale first. See Activity.");
        }
        seen |= line.trim().trim_end_matches('/') == origin;
        if seen && line.contains(&target) {
            // Keep the streams drained for the lifetime of this run.
            tokio::spawn(async move { while let Ok(Some(_)) = out.next_line().await {} });
            tokio::spawn(async move { while let Ok(Some(_)) = err.next_line().await {} });
            return Ok(child);
        }
    }
    Err("Could not confirm the Funnel address.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn avoid_existing_routes_and_unexpected_names() {
        let mut s = json!({"BackendState":"Running","Self":{"DNSName":"pc.example.ts.net."}});
        assert_eq!(
            origin_for(&s, &json!({})).unwrap(),
            "https://pc.example.ts.net"
        );
        assert!(origin_for(&s, &json!({"TCP":{}})).is_err());
        s["Self"]["DNSName"] = json!("pc.example/other.ts.net");
        assert!(origin_for(&s, &json!({})).is_err());
    }
}
