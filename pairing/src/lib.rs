//! In-memory OAuth for a single Gemini connection. No session survives Stop.
use axum::{
    extract::{DefaultBodyLimit, Form, Query, Request, State},
    http::{header, HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
    Json, Router,
};
use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine,
};
use rand::{rngs::OsRng, Rng, RngCore};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{mpsc::Sender, Arc, Mutex},
    time::Duration,
};
use subtle::ConstantTimeEq;
use tokio::{
    sync::{mpsc::Receiver, oneshot, Mutex as AsyncMutex},
    time::{timeout, Instant},
};

const MINUTE: Duration = Duration::from_secs(60);
const ACCESS_SECS: u64 = 3600;
type Shared = Arc<Server>;
struct Server {
    origin: String,
    events: Sender<String>,
    decisions: Arc<AsyncMutex<Receiver<bool>>>,
    db: Mutex<Store>,
}

#[derive(Default)]
struct Store {
    clients: HashMap<String, Client>,
    pending: Option<Pending>,
    code: Option<Code>,
    grant: Option<Grant>,
}
struct Client {
    secret: Option<String>,
    method: String,
    redirects: Vec<String>,
    expires: Instant,
}
struct Pending {
    nonce: String,
    pin: String,
    consent: Option<oneshot::Receiver<bool>>,
    auth: Authorization,
}
struct Code {
    value: String,
    expires: Instant,
    auth: Authorization,
}
struct Grant {
    client: String,
    access: String,
    refresh: String,
    access_until: Instant,
    refresh_until: Instant,
}

fn random() -> String {
    let mut bytes = [0; 32];
    OsRng.fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

fn matches_secret(actual: &str, expected: &str) -> bool {
    actual.as_bytes().ct_eq(expected.as_bytes()).into()
}

fn fail(code: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({"error":code}))).into_response()
}

async fn no_store(req: Request, next: Next) -> Response {
    let mut response = next.run(req).await;
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    headers.insert(header::REFERRER_POLICY, "no-referrer".parse().unwrap());
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        "default-src 'none'; frame-ancestors 'none'; base-uri 'none'"
            .parse()
            .unwrap(),
    );
    response
}

/// origin must be the trusted HTTPS tunnel origin, never a request Host header.
/// Supply a dedicated approval channel, closed on Stop.
pub fn router(
    origin: String,
    tx: Sender<String>,
    decisions: Receiver<bool>,
    protected: Router,
) -> Router {
    let server = Arc::new(Server {
        origin: origin.trim_end_matches('/').to_owned(),
        events: tx,
        decisions: Arc::new(AsyncMutex::new(decisions)),
        db: Mutex::default(),
    });
    let gated = protected.layer(middleware::from_fn_with_state(server.clone(), bearer));
    Router::new()
        .route("/.well-known/oauth-authorization-server", get(discovery))
        .route("/.well-known/oauth-protected-resource", get(metadata))
        .route("/.well-known/oauth-protected-resource/mcp", get(metadata))
        .route("/register", post(register))
        .route("/authorize", get(authorize).post(confirm))
        .route("/token", post(token))
        .route("/revoke", post(revoke))
        .layer(DefaultBodyLimit::max(16384))
        .with_state(server)
        .merge(gated)
        .layer(middleware::from_fn(no_store))
}

async fn discovery(State(s): State<Shared>) -> Json<Value> {
    let o = &s.origin;
    Json(json!({
        "issuer":o,"registration_endpoint":format!("{o}/register"),
        "authorization_endpoint":format!("{o}/authorize"),"token_endpoint":format!("{o}/token"),
        "revocation_endpoint":format!("{o}/revoke"),
        "response_types_supported":["code"],"grant_types_supported":["authorization_code","refresh_token"],
        "token_endpoint_auth_methods_supported":["client_secret_basic","client_secret_post","none"],
        "code_challenge_methods_supported":["S256"],"scopes_supported":["mcp"]
    }))
}
async fn metadata(State(s): State<Shared>) -> Json<Value> {
    Json(
        json!({"resource":format!("{}/mcp",s.origin),"authorization_servers":[s.origin],
        "bearer_methods_supported":["header"],"scopes_supported":["mcp"]}),
    )
}

async fn bearer(State(s): State<Shared>, mut req: Request, next: Next) -> Response {
    let valid = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split_once(' '))
        .is_some_and(|(scheme, bearer)| {
            scheme.eq_ignore_ascii_case("bearer")
                && s.db.lock().unwrap().grant.as_ref().is_some_and(|g| {
                    g.access_until > Instant::now() && matches_secret(bearer, &g.access)
                })
        });
    if valid {
        req.headers_mut().remove(header::AUTHORIZATION);
        return next.run(req).await;
    }
    (StatusCode::UNAUTHORIZED,[(header::WWW_AUTHENTICATE,
        format!("Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource/mcp\", scope=\"mcp\"",s.origin))]).into_response()
}

// Google Connected Apps OAuth guide. Only a single unescaped application ID
// after the Google /r/ or /a/ prefix. Pin each full URI at registration.
fn callback(uri: &str) -> bool {
    let Some((host, path)) = uri.strip_prefix("https://").and_then(|v| v.split_once('/')) else {
        return false;
    };
    matches!(
        host,
        "oauth-redirect.googleusercontent.com"
            | "oauth-redirect-test.googleusercontent.com"
            | "oauth-redirect-sandbox.googleusercontent.com"
    ) && path.split_once('/').is_some_and(|(kind, id)| {
        matches!(kind, "a" | "r")
            && (1..=256).contains(&id.len())
            && !matches!(id, "." | "..")
            && id.bytes().all(unreserved)
    })
}
fn unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"-._~".contains(&b)
}

#[derive(Deserialize)]
struct Registration {
    redirect_uris: Vec<String>,
    token_endpoint_auth_method: Option<String>,
    scope: Option<String>,
}
async fn register(State(s): State<Shared>, Json(r): Json<Registration>) -> Response {
    if r.redirect_uris.is_empty()
        || r.redirect_uris.len() > 12
        || !r.redirect_uris.iter().all(|uri| callback(uri))
    {
        return fail("invalid_redirect_uri");
    }
    let method = r
        .token_endpoint_auth_method
        .unwrap_or_else(|| "client_secret_basic".into());
    if !matches!(
        method.as_str(),
        "client_secret_basic" | "client_secret_post" | "none"
    ) || !scope_ok(r.scope.as_deref())
    {
        return fail("invalid_client_metadata");
    }
    let mut db = s.db.lock().unwrap();
    db.clients
        .retain(|_, client| client.expires > Instant::now());
    if db.clients.len() >= 64 {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    }
    let id = random();
    let secret = (method != "none").then(random);
    let mut data = json!({"client_id":id,"redirect_uris":r.redirect_uris,"token_endpoint_auth_method":method,
        "grant_types":["authorization_code","refresh_token"],"response_types":["code"],"scope":"mcp"});
    if let Some(value) = &secret {
        data["client_secret"] = json!(value);
        data["client_secret_expires_at"] = json!(0);
    }
    db.clients.insert(
        id,
        Client {
            secret,
            method,
            redirects: r.redirect_uris,
            expires: Instant::now() + 10 * MINUTE,
        },
    );
    (StatusCode::CREATED, Json(data)).into_response()
}
fn scope_ok(scope: Option<&str>) -> bool {
    matches!(scope, None | Some("mcp") | Some(""))
}
fn resource_ok(s: &Server, resource: Option<&str>) -> bool {
    resource.is_none_or(|r| r == format!("{}/mcp", s.origin))
}

#[derive(Deserialize)]
struct Authorization {
    response_type: String,
    client_id: String,
    redirect_uri: String,
    code_challenge_method: String,
    code_challenge: String,
    state: String,
    scope: Option<String>,
    resource: Option<String>,
}

async fn authorize(State(s): State<Shared>, Query(a): Query<Authorization>) -> Response {
    if a.response_type != "code"
        || a.code_challenge_method != "S256"
        || a.code_challenge.len() != 43
        || !a
            .code_challenge
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
        || a.state.is_empty()
        || a.state.len() > 4096
        || !resource_ok(&s, a.resource.as_deref())
    {
        return fail("invalid_request");
    }
    if !scope_ok(a.scope.as_deref()) {
        return fail("invalid_scope");
    }

    let Ok(mut decisions) = s.decisions.clone().try_lock_owned() else {
        return fail("temporarily_unavailable");
    };
    let mut db = s.db.lock().unwrap();
    let now = Instant::now();
    if !db
        .clients
        .get(&a.client_id)
        .is_some_and(|c| c.expires > now && c.redirects.contains(&a.redirect_uri))
    {
        return fail("invalid_client");
    }
    if db.pending.is_some()
        || db.code.as_ref().is_some_and(|c| c.expires > now)
        || db.grant.as_ref().is_some_and(|g| g.refresh_until > now)
    {
        return fail("temporarily_unavailable");
    }
    while decisions.try_recv().is_ok() {}
    let pin = format!("{:06}", OsRng.gen_range(0..1_000_000u32));
    let nonce = random();
    let (sender, consent) = oneshot::channel();
    if s.events
        .send(format!(
            "pair:Approve only your own request. Enter {pin} in the pairing page."
        ))
        .is_err()
    {
        return fail("access_denied");
    }
    db.pending = Some(Pending {
        nonce: nonce.clone(),
        pin,
        auth: a,
        consent: Some(consent),
    });
    drop(db);

    let check = nonce.clone();
    tokio::spawn(async move {
        let accepted = matches!(timeout(MINUTE, decisions.recv()).await, Ok(Some(true)));
        let _ = s.events.send("pair:".into());
        let _ = sender.send(accepted);
        if accepted {
            drop(decisions);
            tokio::time::sleep(MINUTE).await;
        }
        let mut db = s.db.lock().unwrap();
        if db.pending.as_ref().is_some_and(|p| p.nonce == check) {
            db.pending = None;
        }
    });
    Html(format!(r#"<!doctype html><html lang="en"><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>Pair geminilink</title><h1>Connect Gemini to this PC</h1>
<p>Only continue if you started this connection in Gemini. This test allows Gemini to check server status.</p>
<p>Enter the six digits from geminilink, then approve on your PC within one minute. Never share this code.</p>
<form method="post" action="/authorize"><input type="hidden" name="nonce" value="{nonce}">
<label>Pairing code <input name="pin" inputmode="numeric" autocomplete="off" pattern="[0-9]{{6}}" required maxlength="6"></label>
<button>Connect</button></form></html>"#)).into_response()
}

#[derive(Deserialize)]
struct Confirmation {
    nonce: String,
    pin: String,
}
async fn confirm(State(s): State<Shared>, Form(form): Form<Confirmation>) -> Response {
    let consent = {
        let mut db = s.db.lock().unwrap();
        if !db
            .pending
            .as_ref()
            .is_some_and(|p| matches_secret(&form.nonce, &p.nonce))
        {
            return fail("access_denied");
        }
        let p = db.pending.as_mut().unwrap();
        let Some(receive) = p.consent.take() else {
            return fail("access_denied");
        };
        if !matches_secret(&form.pin, &p.pin) {
            db.pending = None;
            return fail("access_denied");
        }
        receive
    };
    // Consume the form on the first attempt, even on an incorrect PIN.
    if !matches!(consent.await, Ok(true)) {
        return fail("access_denied");
    }
    let mut db = s.db.lock().unwrap();
    if !db
        .pending
        .as_ref()
        .is_some_and(|p| matches_secret(&form.nonce, &p.nonce))
    {
        return fail("access_denied");
    }
    let auth = db.pending.take().unwrap().auth;
    let value = random();
    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair("code", &value)
        .append_pair("state", &auth.state)
        .finish();
    let redirect = format!("{}?{}", auth.redirect_uri, query);
    db.code = Some(Code {
        value,
        expires: Instant::now() + MINUTE,
        auth,
    });
    Redirect::to(&redirect).into_response()
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Exchange {
    client_id: Option<String>,
    client_secret: Option<String>,
    grant_type: String,
    code: String,
    code_verifier: String,
    redirect_uri: String,
    refresh_token: String,
    resource: Option<String>,
    scope: Option<String>,
}
impl Exchange {
    fn credentials(&self, h: &HeaderMap) -> Option<(String, Option<String>, &'static str)> {
        if let Some(v) = h.get(header::AUTHORIZATION) {
            if self.client_secret.is_some() {
                return None;
            }
            let (auth, encoded) = v.to_str().ok()?.split_once(' ')?;
            if !auth.eq_ignore_ascii_case("basic") {
                return None;
            }
            let credentials = String::from_utf8(STANDARD.decode(encoded).ok()?).ok()?;
            let (client, secret) = credentials.split_once(':')?;
            if self.client_id.as_deref().is_some_and(|c| c != client) {
                return None;
            }
            Some((client.into(), Some(secret.into()), "client_secret_basic"))
        } else {
            let method = if self.client_secret.is_some() {
                "client_secret_post"
            } else {
                "none"
            };
            Some((self.client_id.clone()?, self.client_secret.clone(), method))
        }
    }
}

async fn token(
    State(s): State<Shared>,
    headers: HeaderMap,
    Form(form): Form<Exchange>,
) -> Response {
    if !scope_ok(form.scope.as_deref()) {
        return fail("invalid_scope");
    }
    if !resource_ok(&s, form.resource.as_deref()) {
        return fail("invalid_target");
    }
    let Some((id, secret, method)) = form.credentials(&headers) else {
        return fail("invalid_client");
    };
    let mut db = s.db.lock().unwrap();
    let now = Instant::now();
    if !db.clients.get(&id).is_some_and(|c| {
        c.expires > now
            && c.method == method
            && matches_secret(
                c.secret.as_deref().unwrap_or_default(),
                secret.as_deref().unwrap_or_default(),
            )
    }) {
        return fail("invalid_client");
    }
    let refresh = match form.grant_type.as_str() {
        "authorization_code" => {
            let Some(code) = &db.code else {
                return fail("invalid_grant");
            };
            if code.expires <= now
                || code.auth.client_id != id
                || code.auth.redirect_uri != form.redirect_uri
                || !matches_secret(&form.code, &code.value)
            {
                return fail("invalid_grant");
            }
            let code = db.code.take().unwrap();
            let v = &form.code_verifier;
            if !(43..=128).contains(&v.len())
                || !v.bytes().all(unreserved)
                || !matches_secret(
                    &URL_SAFE_NO_PAD.encode(Sha256::digest(v.as_bytes())),
                    &code.auth.code_challenge,
                )
            {
                return fail("invalid_grant");
            }
            random()
        }
        "refresh_token" => {
            let Some(g) = &db.grant else {
                return fail("invalid_grant");
            };
            if g.client != id
                || g.refresh_until <= now
                || !matches_secret(&form.refresh_token, &g.refresh)
            {
                return fail("invalid_grant");
            }
            g.refresh.clone()
        }
        _ => return fail("unsupported_grant_type"),
    };
    let access = random();
    let reply = json!({"access_token":access,"refresh_token":refresh,"expires_in":ACCESS_SECS,"token_type":"Bearer","scope":"mcp"});
    let refresh_until = now + Duration::from_secs(86400);
    db.clients.get_mut(&id).unwrap().expires = refresh_until;
    db.grant = Some(Grant {
        client: id,
        access,
        refresh,
        access_until: now + Duration::from_secs(ACCESS_SECS),
        refresh_until,
    });
    Json(reply).into_response()
}

#[derive(Deserialize)]
struct Revocation {
    token: String,
}
async fn revoke(State(s): State<Shared>, Form(form): Form<Revocation>) -> StatusCode {
    let mut db = s.db.lock().unwrap();
    if db.grant.as_ref().is_some_and(|g| {
        matches_secret(&form.token, &g.access) || matches_secret(&form.token, &g.refresh)
    }) {
        db.grant = None;
    }
    StatusCode::OK
}
