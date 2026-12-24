//! Talks to an owner's MCP server during setup: is it an MCP server at all,
//! what tools does it have, and does it reject requests whose MCP headers
//! disagree with the body.
//!
//! Every request goes to the IP we validated and pinned, never follows a
//! redirect, and reads at most `MAX_BODY` bytes, because the URL is untrusted.

use crate::validate::{read_capped, Invalid, Upstream};
use serde::Serialize;
use serde_json::{json, Value};
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

const MAX_BODY: usize = 1 << 20;
const MAX_PAGES: usize = 5;
pub const MAX_TOOLS: usize = 200;
/// The protocol version we ask for. Servers on newer or older versions answer
/// with one they support, which is all we need for discovery.
const PROBE_VERSION: &str = "2025-06-18";
/// The first version whose requests carry `Mcp-Method` and `Mcp-Name`. It has no
/// `initialize`, so a server that speaks nothing older refuses that.
const HEADER_VERSION: &str = "2026-07-28";
/// Sent with every request the gateway forwards.
const SECRET_HEADER: &str = "X-L402-Gateway-Secret";

fn initialize() -> Value {
    json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {
            "protocolVersion": PROBE_VERSION,
            "capabilities": {},
            "clientInfo": { "name": "ngx-l402-hosted", "version": "0.1" }
        }
    })
}

/// A 2026-07-28 request, which says in `_meta` what `initialize` used to.
fn modern(id: &Value, method: &str, mut params: Value) -> Value {
    params["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": HEADER_VERSION,
        "io.modelcontextprotocol/clientCapabilities": {},
        "io.modelcontextprotocol/clientInfo": { "name": "ngx-l402-hosted", "version": "0.1" }
    });
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

/// Text from the server, on one line: line breaks and tabs become spaces.
fn one_line(text: &str, max: usize) -> String {
    text.split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(max)
        .collect()
}

#[derive(Clone, Debug, Serialize)]
pub struct Tool {
    pub name: String,
    pub description: String,
    /// Whether the name can be priced on its own. Other tools cost the default.
    pub priceable: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct McpInfo {
    pub server_name: String,
    pub server_version: String,
    pub protocol_version: String,
    pub tools: Vec<Tool>,
    /// The server refused requests whose `Mcp-Method` or `Mcp-Name` header
    /// disagreed with the body. If not, the gateway only serves clients it can price from the
    /// body (see `nginx::render`).
    pub headers_enforced: bool,
}

/// Tool names that can safely go into `l402_mcp_tool <name> ...;`.
/// The MCP spec recommends exactly this alphabet for tool names.
pub fn tool_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

struct Session {
    client: reqwest::Client,
    url: String,
    session_id: Option<String>,
    version: Option<String>,
    /// The gateway secret, for a server that already requires it.
    secret: Option<String>,
}

fn client(up: &Upstream, ip: IpAddr) -> Result<reqwest::Client, Invalid> {
    let mut b = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(8))
        .user_agent("ngx-l402-hosted/0.1 (MCP discovery)");
    if !up.is_ip_literal() {
        b = b.resolve(&up.host, SocketAddr::new(ip, up.port));
    }
    b.build()
        .map_err(|_| Invalid("Internal error building HTTP client.".into()))
}

/// The JSON-RPC message with this `id`, from a JSON body or an SSE stream.
fn find_message(body: &[u8], id: &Value) -> Option<Value> {
    let text = std::str::from_utf8(body).ok()?;
    let matches = |v: &Value| v.get("id") == Some(id);
    if let Ok(v) = serde_json::from_str::<Value>(text.trim()) {
        return match v {
            Value::Array(items) => items.into_iter().find(matches),
            v if matches(&v) => Some(v),
            _ => None,
        };
    }
    // SSE: events separated by blank lines, payload in `data:` lines.
    let mut data = String::new();
    for line in text.lines().chain(std::iter::once("")) {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            if let Ok(v) = serde_json::from_str::<Value>(&data) {
                if matches(&v) {
                    return Some(v);
                }
            }
            data.clear();
        } else if let Some(d) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(d.strip_prefix(' ').unwrap_or(d));
        }
    }
    None
}

impl Session {
    fn post(&self, body: &Value) -> reqwest::RequestBuilder {
        self.post_as(body, self.version.as_deref())
    }

    /// `post` with another `MCP-Protocol-Version` than the negotiated one.
    /// `RequestBuilder::header` appends, so adding it afterwards would send two.
    fn post_as(&self, body: &Value, version: Option<&str>) -> reqwest::RequestBuilder {
        let mut r = self
            .client
            .post(&self.url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .json(body);
        if let Some(s) = &self.session_id {
            r = r.header("Mcp-Session-Id", s);
        }
        if let Some(v) = version {
            r = r.header("MCP-Protocol-Version", v);
        }
        if let Some(v) = &self.secret {
            r = r.header(SECRET_HEADER, v);
        }
        r
    }

    /// Whether the server refuses 2026-07-28 requests whose `Mcp-Method` or
    /// `Mcp-Name` disagrees with the body. Each is asked twice, with a matching
    /// header and with a wrong one, and only a different answer counts: a server
    /// that refuses both just doesn't speak this version, which proves nothing.
    async fn enforces_headers(&self) -> bool {
        let list = ("tools/list", json!({}));
        let listed = self.ask_with_headers(&list, "tools/list", None).await;
        let wrong = self.ask_with_headers(&list, "ping", None).await;
        if listed != Some(Ok(())) || !matches!(wrong, Some(Err(_))) {
            return false;
        }
        // A tool that doesn't exist, so nothing runs whatever the server checks.
        let tool = "ngx-l402-header-check";
        let call = ("tools/call", json!({ "name": tool, "arguments": {} }));
        let unknown = self.ask_with_headers(&call, "tools/call", Some(tool)).await;
        let wrong = self
            .ask_with_headers(&call, "tools/call", Some("other"))
            .await;
        matches!(wrong, Some(Err(_))) && unknown.is_some() && unknown != wrong
    }

    /// Send a 2026-07-28 request with these MCP headers. `Err` carries the
    /// JSON-RPC error code, if there was one. `None`: no answer.
    async fn ask_with_headers(
        &self,
        (method, params): &(&str, Value),
        header_method: &str,
        header_name: Option<&str>,
    ) -> Option<Result<(), Option<i64>>> {
        let mut req = self
            .post_as(
                &modern(&json!(99), method, params.clone()),
                Some(HEADER_VERSION),
            )
            .header("Mcp-Method", header_method);
        if let Some(n) = header_name {
            req = req.header("Mcp-Name", n);
        }
        let resp = req.send().await.ok()?;
        let ok = resp.status().is_success();
        let msg =
            find_message(&read_capped(resp, MAX_BODY).await?, &json!(99)).unwrap_or(Value::Null);
        if ok && msg.get("result").is_some() {
            return Some(Ok(()));
        }
        Some(Err(msg["error"]["code"].as_i64()))
    }

    /// One request/response. `Ok(None)` means the server answered, but not
    /// with a JSON-RPC reply to this request.
    async fn request(
        &self,
        id: Value,
        method: &str,
        params: Value,
    ) -> Result<Option<(u16, Value)>, ()> {
        let req = if self.version.as_deref() == Some(HEADER_VERSION) {
            self.post(&modern(&id, method, params))
                .header("Mcp-Method", method)
        } else {
            self.post(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
        };
        let resp = req.send().await.map_err(|_| ())?;
        let status = resp.status().as_u16();
        let bytes = read_capped(resp, MAX_BODY).await.ok_or(())?;
        Ok(find_message(&bytes, &id).map(|m| (status, m)))
    }
}

/// Check whether the URL is an MCP server and read its tools.
/// `Ok(None)`: it answered, but not as an MCP server.
pub async fn discover(
    up: &Upstream,
    ip: IpAddr,
    secret: Option<&str>,
) -> Result<Option<McpInfo>, Invalid> {
    let mut s = Session {
        client: client(up, ip)?,
        url: up.url(),
        session_id: None,
        version: None,
        secret: secret.map(str::to_string),
    };

    // 1. initialize. A server that refuses it may still speak 2026-07-28.
    let resp = match s.post(&initialize()).send().await {
        Ok(r) => r,
        Err(e) if e.is_timeout() => {
            return Err(Invalid(format!(
                "Timed out connecting to {}.",
                up.authority()
            )))
        }
        Err(_) => {
            return Err(Invalid(format!(
                "Couldn't connect to {}. Check the URL and that the server is publicly reachable.",
                up.authority()
            )))
        }
    };
    let session_id = resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .filter(|v| v.len() <= 256 && v.chars().all(|c| c.is_ascii_graphic()))
        .map(str::to_string);
    let init = if resp.status().is_success() {
        read_capped(resp, MAX_BODY)
            .await
            .and_then(|b| find_message(&b, &json!(1)))
            .and_then(|m| m.get("result").cloned())
    } else {
        None
    };
    let modern_only = init.is_none();
    let mut info = Value::Null;
    let mut protocol_version = HEADER_VERSION.to_string();
    if let Some(result) = init {
        s.session_id = session_id;
        info = result["serverInfo"].clone();
        protocol_version = result["protocolVersion"]
            .as_str()
            .unwrap_or(PROBE_VERSION)
            .chars()
            .take(20)
            .collect();
    }
    s.version = Some(protocol_version.clone());

    // 2. initialized notification (a 202 with no body)
    if !modern_only {
        let note = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        let _ = s.post(&note).send().await;
    }

    // 3. tools/list, following cursors
    let mut listed = false;
    let mut tools = Vec::new();
    let mut cursor: Option<String> = None;
    for page in 0..MAX_PAGES {
        let params = match &cursor {
            Some(c) => json!({ "cursor": c }),
            None => json!({}),
        };
        let Ok(Some((_, msg))) = s.request(json!(10 + page), "tools/list", params).await else {
            break;
        };
        let Some(result) = msg.get("result") else {
            break;
        };
        listed |= result["tools"].is_array();
        if info.is_null() {
            info = result["_meta"]["io.modelcontextprotocol/serverInfo"].clone();
        }
        for t in result
            .get("tools")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(name) = t.get("name").and_then(Value::as_str) else {
                continue;
            };
            if tools.len() >= MAX_TOOLS {
                break;
            }
            let description = one_line(
                t.get("description").and_then(Value::as_str).unwrap_or(""),
                160,
            );
            tools.push(Tool {
                name: name.chars().take(128).collect(),
                description,
                priceable: tool_name_ok(name),
            });
        }
        cursor = result
            .get("nextCursor")
            .and_then(Value::as_str)
            .map(str::to_string);
        if cursor.is_none() || tools.len() >= MAX_TOOLS {
            break;
        }
    }

    if modern_only && !listed {
        return Ok(None);
    }

    // 4. Does it reject headers that disagree with the body?
    let headers_enforced = s.enforces_headers().await;
    if modern_only && !headers_enforced {
        return Err(Invalid(
            "This MCP server only speaks 2026-07-28 and answers requests whose Mcp-Method or Mcp-Name header disagrees with the body. The gateway prices calls by those headers, so your server has to refuse such requests, as the MCP spec requires.".into(),
        ));
    }

    // 5. End the session, best effort.
    if let Some(id) = &s.session_id {
        let _ = s
            .client
            .delete(&s.url)
            .header("Mcp-Session-Id", id)
            .header(SECRET_HEADER, s.secret.as_deref().unwrap_or(""))
            .send()
            .await;
    }

    let text = |k: &str| one_line(info[k].as_str().unwrap_or(""), 60);
    Ok(Some(McpInfo {
        server_name: text("name"),
        server_version: text("version"),
        protocol_version,
        tools,
        headers_enforced,
    }))
}

/// What an upstream does with the gateway secret.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SecretCheck {
    /// It refuses requests without the secret and accepts the right one. Only
    /// someone who runs the server can arrange that, so it also proves the
    /// owner's right to charge for it.
    Enforced,
    /// It answered without the secret: anyone with its URL skips the paywall.
    Open,
    /// It refuses requests without the header but accepts a wrong value.
    AnyValue,
    /// It refuses the right secret too.
    RefusesGateway,
    /// We couldn't connect, so nothing is proven.
    Unreachable,
    /// It answered with something that is neither acceptance nor 401/403.
    Unclear,
}

/// One answer from the upstream, reduced to what the secret check needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Answer {
    Accepted,
    Refused,
    Unreachable,
    Other,
}

fn classify_answer(status: u16, is_mcp: bool) -> Answer {
    match status {
        401 | 403 => Answer::Refused,
        200..=299 => Answer::Accepted,
        // An API base URL often has nothing at its root. Getting as far as a
        // redirect or a 404 still means the request was let in. An MCP server
        // has to answer one of our requests.
        300..=399 | 400 | 404 | 405 if !is_mcp => Answer::Accepted,
        _ => Answer::Other,
    }
}

/// Combine the answers to: no secret, a wrong secret, the right secret.
fn judge(none: Answer, wrong: Answer, right: Answer) -> SecretCheck {
    let all = [none, wrong, right];
    if all.contains(&Answer::Unreachable) {
        return SecretCheck::Unreachable;
    }
    match all {
        [Answer::Accepted, ..] => SecretCheck::Open,
        [Answer::Refused, Answer::Accepted, _] => SecretCheck::AnyValue,
        [Answer::Refused, Answer::Refused, Answer::Accepted] => SecretCheck::Enforced,
        [Answer::Refused, Answer::Refused, Answer::Refused] => SecretCheck::RefusesGateway,
        _ => SecretCheck::Unclear,
    }
}

/// Whether the upstream can tell the gateway secret from none and from a wrong
/// one. It has to twice: a refusal can have another cause, such as a rate limit
/// that resets just before the right secret is sent.
pub async fn check_secret(
    up: &Upstream,
    ip: IpAddr,
    is_mcp: bool,
    secret: &str,
    wrong: &str,
) -> Result<SecretCheck, Invalid> {
    match check_secret_once(up, ip, is_mcp, secret, wrong).await? {
        SecretCheck::Enforced => check_secret_once(up, ip, is_mcp, secret, wrong).await,
        failed => Ok(failed),
    }
}

/// Call the upstream without the gateway secret, with a wrong one and with the
/// right one, and compare its answers.
async fn check_secret_once(
    up: &Upstream,
    ip: IpAddr,
    is_mcp: bool,
    secret: &str,
    wrong: &str,
) -> Result<SecretCheck, Invalid> {
    let c = client(up, ip)?;
    let mut answers = [Answer::Other; 3];
    for (answer, value) in answers.iter_mut().zip([None, Some(wrong), Some(secret)]) {
        let post = |body: &Value| {
            c.post(up.url())
                .header("Accept", "application/json, text/event-stream")
                .json(body)
        };
        let requests = if is_mcp {
            vec![
                post(&initialize()),
                // For a server that only speaks 2026-07-28.
                post(&modern(&json!(1), "tools/list", json!({})))
                    .header("MCP-Protocol-Version", HEADER_VERSION)
                    .header("Mcp-Method", "tools/list"),
            ]
        } else {
            vec![c.get(up.url())]
        };
        for mut req in requests {
            if let Some(v) = value {
                req = req.header(SECRET_HEADER, v);
            }
            *answer = match req.send().await {
                Ok(r) => {
                    let a = classify_answer(r.status().as_u16(), is_mcp);
                    if let (true, Some(id)) = (is_mcp, r.headers().get("mcp-session-id")) {
                        let mut end = c.delete(up.url()).header("Mcp-Session-Id", id);
                        if let Some(v) = value {
                            end = end.header(SECRET_HEADER, v);
                        }
                        let _ = end.send().await;
                    }
                    a
                }
                Err(_) => Answer::Unreachable,
            };
            if *answer != Answer::Other {
                break;
            }
        }
        if *answer == Answer::Unreachable {
            break;
        }
    }
    Ok(judge(answers[0], answers[1], answers[2]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_reply_in_json_and_sse() {
        let j = br#"{"jsonrpc":"2.0","id":1,"result":{}}"#;
        assert!(find_message(j, &json!(1)).is_some());
        assert!(find_message(j, &json!(2)).is_none());
        let sse = b"event: message\r\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"n\"}\r\n\r\nevent: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\n";
        assert!(find_message(sse, &json!(1)).is_none());
        let sse =
            b"event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}\n\n";
        assert_eq!(
            find_message(sse, &json!(1)).unwrap()["result"]["ok"],
            json!(true)
        );
    }

    #[test]
    fn tool_names() {
        assert!(tool_name_ok("get_forecast"));
        assert!(tool_name_ok("search.v2-beta"));
        assert!(!tool_name_ok(""));
        assert!(!tool_name_ok("get weather"));
        assert!(!tool_name_ok("a;b"));
        assert!(!tool_name_ok("a\"b"));
        assert!(!tool_name_ok(&"x".repeat(129)));
    }

    #[test]
    fn descriptions_keep_a_space_at_line_breaks() {
        assert_eq!(
            one_line("Get an answer\ngrounded  in\r\n\tthe repo.\n", 160),
            "Get an answer grounded in the repo."
        );
        assert_eq!(one_line("abcdef", 3), "abc");
    }

    #[test]
    fn only_telling_secrets_apart_counts_as_enforced() {
        use Answer::*;
        assert_eq!(judge(Refused, Refused, Accepted), SecretCheck::Enforced);
        assert_eq!(judge(Accepted, Accepted, Accepted), SecretCheck::Open);
        assert_eq!(judge(Refused, Accepted, Accepted), SecretCheck::AnyValue);
        assert_eq!(
            judge(Refused, Refused, Refused),
            SecretCheck::RefusesGateway
        );
        // A server we can't reach proves nothing about who runs it.
        assert_eq!(judge(Unreachable, Other, Other), SecretCheck::Unreachable);
        assert_eq!(
            judge(Refused, Refused, Unreachable),
            SecretCheck::Unreachable
        );
        assert_eq!(judge(Other, Refused, Accepted), SecretCheck::Unclear);
        assert_eq!(judge(Refused, Refused, Other), SecretCheck::Unclear);
    }

    #[tokio::test]
    async fn servers_without_initialize_work() {
        use axum::http::{HeaderMap, StatusCode};
        use axum::Json;

        /// Speaks only 2026-07-28, and only with the gateway secret.
        async fn server(h: HeaderMap, Json(msg): Json<Value>) -> (StatusCode, Json<Value>) {
            let header = |k: &str| json!(h.get(k).map(|v| v.to_str().unwrap()));
            let reply = |status, mut r: Value| {
                r["id"] = msg["id"].clone();
                (status, Json(r))
            };
            if header(SECRET_HEADER) != "right" {
                return reply(StatusCode::UNAUTHORIZED, json!({}));
            }
            if header("mcp-protocol-version") != HEADER_VERSION
                || header("mcp-method") != msg["method"]
                || header("mcp-name") != msg["params"]["name"]
            {
                return reply(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": { "code": -32020 } }),
                );
            }
            if msg["method"] != "tools/list" {
                return reply(StatusCode::OK, json!({ "error": { "code": -32602 } }));
            }
            let result = if msg["params"]["cursor"] == "2" {
                json!({ "tools": [{ "name": "news" }] })
            } else {
                let info = json!({ "io.modelcontextprotocol/serverInfo": { "name": "Shop" } });
                json!({ "tools": [{ "name": "weather" }], "nextCursor": "2", "_meta": info })
            };
            reply(StatusCode::OK, json!({ "result": result }))
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new().route("/mcp", axum::routing::post(server));
        tokio::spawn(async move { axum::serve(listener, app).await });
        let up = Upstream {
            scheme: "http".into(),
            host: "127.0.0.1".into(),
            port: addr.port(),
            path: "/mcp".into(),
        };

        let found = discover(&up, addr.ip(), Some("right"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found.server_name, "Shop");
        let tools: Vec<_> = found.tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(tools, ["weather", "news"]);
        assert!(found.headers_enforced);
        let check = check_secret(&up, addr.ip(), true, "right", "wrong").await;
        assert_eq!(check.unwrap(), SecretCheck::Enforced);
    }

    /// A server that never looks at the secret, and whose 403 is a rate limit
    /// that resets during the check.
    #[tokio::test]
    async fn a_rate_limit_that_resets_is_not_a_secret_check() {
        use axum::http::StatusCode;
        use std::sync::atomic::{AtomicUsize, Ordering};

        static HITS: AtomicUsize = AtomicUsize::new(0);
        async fn server() -> StatusCode {
            match HITS.fetch_add(1, Ordering::SeqCst) {
                0 | 1 => StatusCode::FORBIDDEN,
                _ => StatusCode::OK,
            }
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new().route("/", axum::routing::get(server));
        tokio::spawn(async move { axum::serve(listener, app).await });
        let up = Upstream {
            scheme: "http".into(),
            host: "127.0.0.1".into(),
            port: addr.port(),
            path: "/".into(),
        };

        let check = check_secret(&up, addr.ip(), false, "right", "wrong").await;
        assert_eq!(check.unwrap(), SecretCheck::Open);
    }

    #[test]
    fn answers() {
        assert_eq!(classify_answer(403, true), Answer::Refused);
        assert_eq!(classify_answer(200, true), Answer::Accepted);
        assert_eq!(classify_answer(404, true), Answer::Other);
        assert_eq!(classify_answer(404, false), Answer::Accepted);
        assert_eq!(classify_answer(429, false), Answer::Other);
        assert_eq!(classify_answer(502, false), Answer::Other);
    }
}
