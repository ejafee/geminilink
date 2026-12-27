use axum::{
    body::{to_bytes, Body},
    http::Request,
    response::Response,
    routing::get,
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
    let api = Router::new().route("/mcp", get(|| async { "ready" }));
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
async fn mcp(r: &Router, token: &str) -> u16 {
    let request = Request::get("/mcp")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    r.clone().oneshot(request).await.unwrap().status().as_u16()
}
#[tokio::test]
async fn rejects_foreign_or_unregistered_callbacks() {
    let (r, _, _) = init();
    for url in [
        "https://evil.example/r/app",
        "https://oauth-redirect.googleusercontent.com/r/../app",
        "https://oauth-redirect.googleusercontent.com/r/app?next=other",
    ] {
        assert_eq!(register(&r, url).await.status(), 400)
    }
    let id = client(&r).await;
    assert_eq!(auth(&r, &id, &format!("{CALLBACK}2")).await.status(), 400);
    assert_eq!(mcp(&r, "bad").await, 401);
}
#[tokio::test(start_paused = true)]
async fn stale_approval_is_ignored_and_timeout_fails_closed() {
    let (r, events, decisions) = init();
    let id = client(&r).await;
    decisions.send(true).await.unwrap();
    let form = prompt(&r, &id, &events).await;
    assert_eq!(post(&r, "/authorize", form).await.status(), 400);
    assert_eq!(events.try_recv().unwrap(), "pair:");
}
#[tokio::test]
async fn denial_cannot_be_replayed() {
    let (r, events, decisions) = init();
    let id = client(&r).await;
    let form = prompt(&r, &id, &events).await;
    decisions.send(false).await.unwrap();
    assert_eq!(post(&r, "/authorize", form.clone()).await.status(), 400);
    decisions.send(true).await.unwrap();
    assert_eq!(post(&r, "/authorize", form).await.status(), 400)
}
#[tokio::test(start_paused = true)]
async fn approved_pkce_refresh_and_revoke() {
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
    assert_eq!(mcp(&r, access).await, 200);
    tokio::time::advance(std::time::Duration::from_secs(3601)).await;
    assert_eq!(mcp(&r, access).await, 401);
    let req = format!("grant_type=refresh_token&client_id={id}&refresh_token={refresh}");
    let renewed = post(&r, "/token", req.clone()).await;
    assert_eq!(renewed.status(), 200);
    let data: Value = serde_json::from_str(&body(renewed).await).unwrap();
    let new = data["access_token"].as_str().unwrap();
    assert_eq!(mcp(&r, new).await, 200);
    assert_eq!(
        post(&r, "/revoke", format!("token={refresh}"))
            .await
            .status(),
        200
    );
    assert_eq!(mcp(&r, new).await, 401);
    assert_eq!(post(&r, "/token", req).await.status(), 400);
}
#[tokio::test]
async fn approval_alone_does_not_redeem_an_incorrect_pin() {
    let (r, events, decisions) = init();
    let id = client(&r).await;
    let form = prompt(&r, &id, &events).await;
    decisions.send(true).await.unwrap();
    assert_eq!(
        post(&r, "/authorize", format!("{form}7")).await.status(),
        400
    );
    assert_eq!(post(&r, "/authorize", form).await.status(), 400);
}
#[tokio::test]
async fn pkce_rejects_another_verifier() {
    let (r, events, decisions) = init();
    let id = client(&r).await;
    let form = prompt(&r, &id, &events).await;
    decisions.send(true).await.unwrap();
    let redirect = post(&r, "/authorize", form).await;
    let location = redirect.headers()["location"].to_str().unwrap();
    let code = location
        .split("code=")
        .nth(1)
        .unwrap()
        .split('&')
        .next()
        .unwrap();
    let request=format!("grant_type=authorization_code&client_id={id}&code={code}&code_verifier={VERIFIER}A&redirect_uri={CALLBACK}");
    assert_eq!(post(&r, "/token", request).await.status(), 400);
}
