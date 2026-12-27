use axum::{
    body::{to_bytes, Body},
    http::Request,
};
use serde_json::{json, Value};
use tower::ServiceExt;

async fn rpc(app: &axum::Router, data: Value) -> Value {
    let req = Request::post("/mcp")
        .header("host", "demo.example")
        .header("accept", "application/json, text/event-stream")
        .header("content-type", "application/json")
        .header("mcp-protocol-version", "2025-11-25")
        .body(Body::from(data.to_string()))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let code = res.status();
    let bytes = to_bytes(res.into_body(), 65536).await.unwrap();
    assert_eq!(code, 200, "{bytes:?}");
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn only_a_read_only_status_tool_is_exposed() {
    let (tx, rx) = std::sync::mpsc::channel();
    let app = geminilink::probe("https://demo.example", tx);
    let list = rpc(&app, json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})).await;
    let tools = list["result"]["tools"].as_array().expect("tool inventory");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "geminilink_status");
    assert_eq!(tools[0]["annotations"]["readOnlyHint"], true);
    let mut last = String::new();
    for n in 2..4 {
        let reply=rpc(&app,json!({"jsonrpc":"2.0","id":n,"method":"tools/call","params":{"name":"geminilink_status","arguments":{}}})).await;
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .expect("status");
        assert_ne!(last, text);
        let id = text.split_whitespace().last().unwrap();
        assert!(rx.try_recv().unwrap().ends_with(id));
        assert!(rx.try_recv().unwrap().ends_with(id));
        last = text.into();
    }
    let bad=rpc(&app,json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"write_file","arguments":{}}})).await;
    assert!(bad.get("error").is_some() || bad["result"]["isError"] == true);
}
