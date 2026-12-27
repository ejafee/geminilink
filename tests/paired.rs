use axum::{
    body::{to_bytes, Body},
    http::Request,
    response::Response,
    Router,
};
use serde_json::{json, Value};
use std::sync::mpsc::Receiver;
use tokio::sync::mpsc;
use tower::ServiceExt;
const CALLBACK: &str = "https://oauth-redirect.googleusercontent.com/r/test-project";
const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";

fn init() -> (Router, Receiver<String>, mpsc::Sender<bool>) {
    let (tx, events) = std::sync::mpsc::channel();
    let (send, rx) = mpsc::channel(4);
    let api = geminilink::probe("https://pc.example", tx.clone());
    (
        pairing::router("https://pc.example".to_owned(), tx, rx, api),
        events,
        send,
    )
}
async fn body(r: Response) -> String {
    String::from_utf8(to_bytes(r.into_body(), 16384).await.unwrap().to_vec()).unwrap()
}
async fn get_uri(r: &Router, path: &str) -> Response {
    r.clone()
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap()
}
async fn post(r: &Router, path: &str, text: String) -> Response {
    let content = if path == "/register" {
        "application/json"
    } else {
        "application/x-www-form-urlencoded"
    };
    r.clone()
        .oneshot(
            Request::post(path)
                .header("content-type", content)
                .body(Body::from(text))
                .unwrap(),
        )
        .await
        .unwrap()
}
async fn register(r: &Router, url: &str) -> Response {
    post(
        r,
        "/register",
        json!({"redirect_uris":[url],"token_endpoint_auth_method":"none"}).to_string(),
    )
    .await
}
async fn client(r: &Router) -> String {
    let reg = register(r, CALLBACK).await;
    assert_eq!(reg.status(), 201);
    let v: Value = serde_json::from_str(&body(reg).await).unwrap();
    v["client_id"].as_str().unwrap().into()
}
async fn auth(r: &Router, id: &str, url: &str) -> Response {
    get_uri(r,&format!("/authorize?response_type=code&client_id={id}&redirect_uri={url}&state=xyz&code_challenge={CHALLENGE}&code_challenge_method=S256")).await
}
async fn prompt(r: &Router, id: &str, events: &Receiver<String>) -> String {
    let page = auth(r, id, CALLBACK).await;
    assert_eq!(page.status(), 200);
    let text = body(page).await;
    let nonce = text
        .split("name=\"nonce\" value=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    let prompt = events.try_recv().unwrap();
    let pin = prompt
        .split_whitespace()
        .find(|x| x.len() == 6 && x.bytes().all(|b| b.is_ascii_digit()))
        .unwrap();
    assert!(!text.contains(&format!("value=\"{pin}\"")));
    format!("nonce={nonce}&pin={pin}")
}
async fn rpc(r: &Router, token: &str, data: Value) -> Response {
    let mut req = Request::post("/mcp")
        .header("host", "pc.example")
        .header("accept", "application/json, text/event-stream")
        .header("content-type", "application/json")
        .header("mcp-protocol-version", "2025-11-25");
    if !token.is_empty() {
        req = req.header("authorization", format!("Bearer {token}"));
    }
    r.clone()
        .oneshot(req.body(Body::from(data.to_string())).unwrap())
        .await
        .unwrap()
}

async fn result(r: &Router, token: &str, data: Value) -> Value {
    let id = data["id"].clone();
    let res = rpc(r, token, data).await;
    assert_eq!(res.status(), 200);
    let out: Value = serde_json::from_str(&body(res).await).unwrap();
    assert_eq!(out["id"], id);
    assert!(out.get("error").is_none());
    out["result"].clone()
}

#[tokio::test]
async fn paired_mcp_round_trip_and_revocation() {
    let (r, events, decisions) = init();
    let id = client(&r).await;
    let form = prompt(&r, &id, &events).await;
    decisions.send(true).await.unwrap();
    let redirect = post(&r, "/authorize", form).await;
    assert_eq!(redirect.status(), 303);
    let location = redirect.headers()["location"].to_str().unwrap();
    assert!(location.starts_with(CALLBACK) && location.ends_with("&state=xyz"));
    let code = location
        .split("code=")
        .nth(1)
        .unwrap()
        .split('&')
        .next()
        .unwrap();
    let request=format!("grant_type=authorization_code&client_id={id}&code={code}&code_verifier={VERIFIER}&redirect_uri={CALLBACK}");
    let token = post(&r, "/token", request.clone()).await;
    assert_eq!(token.status(), 200);
    assert_eq!(token.headers()["cache-control"], "no-store");
    assert_eq!(post(&r, "/token", request).await.status(), 400);
    let data: Value = serde_json::from_str(&body(token).await).unwrap();
    let access = data["access_token"].as_str().unwrap();
    let refresh = data["refresh_token"].as_str().unwrap();
    let hello = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
        "protocolVersion":"2025-11-25","capabilities":{},
        "clientInfo":{"name":"verification","version":"0.1"}
    }});
    assert_eq!(rpc(&r, "", hello.clone()).await.status(), 401);
    assert_eq!(rpc(&r, "invalid", hello.clone()).await.status(), 401);
    let server = result(&r, access, hello.clone()).await;
    assert_eq!(server["protocolVersion"], "2025-11-25");
    assert!(server["capabilities"]["tools"].is_object());
    let notice = rpc(
        &r,
        access,
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
    )
    .await;
    assert_eq!(notice.status(), 202);
    assert!(body(notice).await.is_empty());

    let inventory = result(
        &r,
        access,
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
    )
    .await;
    let tools = inventory["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "geminilink_status");
    assert_eq!(tools[0]["annotations"]["readOnlyHint"], true);
    let mut previous = String::new();
    for id in [3, 4] {
        let call = result(
            &r,
            access,
            json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
            "params":{"name":"geminilink_status","arguments":{}}}),
        )
        .await;
        assert_ne!(call["isError"], true);
        let text = call["content"][0]["text"].as_str().unwrap();
        let number = text.split_whitespace().last().unwrap();
        assert_ne!(number, previous);
        assert!(events
            .try_iter()
            .any(|msg| msg.starts_with("status:") && msg.ends_with(number)));
        previous = number.into();
    }
    assert_eq!(
        post(&r, "/revoke", format!("token={refresh}"))
            .await
            .status(),
        200
    );
    assert_eq!(rpc(&r, access, hello).await.status(), 401);
}
