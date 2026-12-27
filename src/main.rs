#![cfg_attr(windows, windows_subsystem = "windows")]
mod tunnel;
use std::{
    sync::mpsc::{self, Receiver, Sender},
    time::Duration,
};
use tokio::{net::TcpListener, sync::mpsc as channel};

type Result<T> = std::result::Result<T, &'static str>;

async fn session(events: Sender<String>, mut commands: channel::Receiver<String>) -> Result<()> {
    let origin = tunnel::origin().await?;
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|_| "Local socket unavailable.")?;
    let port = listener
        .local_addr()
        .map_err(|_| "Missing local address.")?
        .port();
    let (decide, decisions) = channel::channel(1);
    let app = pairing::router(
        origin.clone(),
        events.clone(),
        decisions,
        geminilink::probe(&origin, events.clone()),
    );
    let mut server = tokio::spawn(async move { axum::serve(listener, app).await });
    let mut funnel = tunnel::open(port, &origin, &events).await?;
    let _ = events.send(format!("url:{origin}/mcp"));
    let _ = events.send("status:Waiting for Gemini".into());
    let _ = events.send("log:Started status-only service".into());
    loop {
        tokio::select! {
            _=&mut server=>return Err("Local server stopped unexpectedly."),
            _=funnel.wait()=>return Err("Funnel disconnected."),
            msg=commands.recv()=>match msg.as_deref(){
                Some("allow")=>{let _=decide.try_send(true);}
                Some("deny")=>{let _=decide.try_send(false);}
                _=>break,
            }
        }
    }
    server.abort();
    let _ = funnel.kill().await;
    Ok(())
}

// Dropping the per-run runtime also destroys all in-memory OAuth grants.
fn worker(commands: Receiver<String>, events: Sender<String>) {
    while let Ok(msg) = commands.recv() {
        if msg == "exit" {
            return;
        }
        if msg != "start" {
            continue;
        }
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            let _ = events.send("status:Error starting runtime".into());
            continue;
        };
        let (tx, rx) = channel::channel(4);
        let mut task = runtime.spawn(session(events.clone(), rx));
        let result=runtime.block_on(async {
            loop {
                tokio::select!{
                    end=&mut task=> return end.unwrap_or(Err("Server failed.")),
                    _=tokio::time::sleep(Duration::from_millis(60))=>{
                        match commands.try_recv(){
                            Ok(cmd) if cmd=="stop" =>return Ok(()),
                            Ok(cmd) if cmd=="exit" =>return Err("exit"),
                            Ok(cmd) if matches!(cmd.as_str(),"allow"|"deny")=>{let _=tx.try_send(cmd);}
                            Err(mpsc::TryRecvError::Disconnected)=>return Err("exit"),
                            _=>{}
                        }
                    }
                }
            }
        });
        task.abort();
        drop(runtime);
        let _ = events.send("pair:".into());
        let _ = events.send("url:".into());
        match result {
            Err("exit") => return,
            Err(e) => {
                let _ = events.send(format!("status:Error. {e}"));
            }
            Ok(()) => {
                let _ = events.send("status:Stopped".into());
            }
        }
    }
}
fn main() {
    let (commands, rx) = mpsc::channel();
    let (events, updates) = mpsc::channel();
    let task = std::thread::spawn(move || worker(rx, events));
    desktop::run(commands, updates);
    let _ = task.join();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "Requires explicit permission for a temporary public Tailscale Funnel"]
    async fn temporary_funnel() {
        let origin = tunnel::origin().await.expect("Tailscale preflight");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();
        let (_keep, decisions) = channel::channel(1);
        let app = pairing::router(
            origin.clone(),
            tx.clone(),
            decisions,
            geminilink::probe(&origin, tx.clone()),
        );
        let task = tokio::spawn(async move { axum::serve(listener, app).await });
        let status = tokio::process::Command::new("python")
            .args([
                "-B",
                "verification/smoke.py",
                &format!("http://127.0.0.1:{port}"),
                &origin,
            ])
            .status()
            .await
            .unwrap();
        assert!(status.success());
        let mut child = match tunnel::open(port, &origin, &tx).await {
            Ok(child) => child,
            Err(e) => {
                for line in rx
                    .try_iter()
                    .filter(|v| v.starts_with("log:Funnel setup required."))
                {
                    println!("{line}");
                }
                panic!("{e}");
            }
        };
        let result = tokio::process::Command::new("curl.exe")
            .args([
                "--silent",
                "--max-time",
                "15",
                "--retry",
                "2",
                "--retry-delay",
                "2",
                "--output",
                "NUL",
                "--write-out",
                "%{http_code}",
                &format!("{origin}/mcp"),
            ])
            .output()
            .await;
        child.kill().await.unwrap();
        task.abort();
        assert_eq!(result.unwrap().stdout, b"401");
    }
}
