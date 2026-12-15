//! Talks to an owner's MCP server during setup: is it an MCP server at all,
//! what tools does it have, and does it reject requests whose MCP headers
//! disagree with the body.
//!
//! Every request goes to the IP we validated and pinned, never follows a
//! redirect, and reads at most `MAX_BODY` bytes, because the URL is untrusted.

use crate::validate::{Invalid, Upstream};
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
    /// The server refused a request whose `Mcp-Method` header disagreed with
    /// its body. If not, the gateway only serves clients it can price from the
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

/// Read a response body, capped. Streamable HTTP may answer with JSON or with
/// an event stream; either way the server closes it after our one response.
async fn read_capped(mut resp: reqwest::Response) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    while let Ok(Some(chunk)) = resp.chunk().await {
        out.extend_from_slice(&chunk);
        if out.len() > MAX_BODY {
            return None;
        }
    }
    Some(out)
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
        let mut r = self
            .client
            .post(&self.url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .json(body);
        if let Some(s) = &self.session_id {
            r = r.header("Mcp-Session-Id", s);
        }
        if let Some(v) = &self.version {
            r = r.header("MCP-Protocol-Version", v);
        }
        r
    }

    /// One request/response. `Ok(None)` means the server answered, but not
    /// with a JSON-RPC reply to this request.
    async fn request(
        &self,
        id: Value,
        method: &str,
        params: Value,
    ) -> Result<Option<(u16, Value)>, ()> {
        let body = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let resp = self.post(&body).send().await.map_err(|_| ())?;
        let status = resp.status().as_u16();
        let bytes = read_capped(resp).await.ok_or(())?;
        Ok(find_message(&bytes, &id).map(|m| (status, m)))
    }
}

/// Check whether the URL is an MCP server and read its tools.
/// `Ok(None)`: it answered, but not as an MCP server.
pub async fn discover(up: &Upstream, ip: IpAddr) -> Result<Option<McpInfo>, Invalid> {
    let mut s = Session {
        client: client(up, ip)?,
        url: up.url(),
        session_id: None,
        version: None,
    };

    // 1. initialize
    let body = json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {
            "protocolVersion": PROBE_VERSION,
            "capabilities": {},
            "clientInfo": { "name": "ngx-l402-hosted", "version": "0.1" }
        }
    });
    let resp = match s.post(&body).send().await {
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
    if !resp.status().is_success() {
        return Ok(None);
    }
    s.session_id = resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .filter(|v| v.len() <= 256 && v.chars().all(|c| c.is_ascii_graphic()))
        .map(str::to_string);
    let Some(bytes) = read_capped(resp).await else {
        return Ok(None);
    };
    let Some(init) = find_message(&bytes, &json!(1)) else {
        return Ok(None);
    };
    let Some(result) = init.get("result") else {
        return Ok(None);
    };
    let protocol_version = result
        .get("protocolVersion")
        .and_then(Value::as_str)
        .unwrap_or(PROBE_VERSION)
        .chars()
        .take(20)
        .collect::<String>();
    let info = result.get("serverInfo");
    let text = |k: &str| {
        info.and_then(|i| i.get(k))
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .filter(|c| !c.is_control())
            .take(60)
            .collect::<String>()
    };
    let (server_name, server_version) = (text("name"), text("version"));
    s.version = Some(protocol_version.clone());

    // 2. initialized notification (a 202 with no body)
    let note = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
    let _ = s.post(&note).send().await;

    // 3. tools/list, following cursors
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
            let description = t
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .filter(|c| !c.is_control())
                .take(160)
                .collect();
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

    // 4. Does it reject a header that disagrees with the body? Headers say
    // `ping`, the body says `tools/list`; both are harmless. Only a reply
    // carrying the tool list means the server ignored the headers.
    let mut probe =
        s.post(&json!({ "jsonrpc": "2.0", "id": 99, "method": "tools/list", "params": {} }));
    probe = probe
        .header("MCP-Protocol-Version", "2026-07-28")
        .header("Mcp-Method", "ping");
    let headers_enforced = match probe.send().await {
        Ok(resp) => {
            let ok = resp.status().is_success();
            let listed = match read_capped(resp).await {
                Some(b) => find_message(&b, &json!(99)).is_some_and(|m| m.get("result").is_some()),
                None => false,
            };
            !(ok && listed)
        }
        // No answer at all: assume the worst.
        Err(_) => false,
    };

    // 5. End the session, best effort.
    if let Some(id) = &s.session_id {
        let _ = s
            .client
            .delete(&s.url)
            .header("Mcp-Session-Id", id)
            .send()
            .await;
    }

    Ok(Some(McpInfo {
        server_name,
        server_version,
        protocol_version,
        tools,
        headers_enforced,
    }))
}

/// Whether the upstream answers a request that skipped the gateway.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SideDoor {
    /// It answered 2xx without the gateway secret.
    Open,
    /// It refused (401/403) or wouldn't connect.
    Closed,
    /// Anything else: we can't tell.
    Unknown,
}

/// Call the upstream the way someone who found its URL would: no secret.
pub async fn side_door(up: &Upstream, ip: IpAddr, is_mcp: bool) -> Result<SideDoor, Invalid> {
    let c = client(up, ip)?;
    let req = if is_mcp {
        c.post(up.url())
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .body(
                json!({
                    "jsonrpc": "2.0", "id": 1, "method": "initialize",
                    "params": {
                        "protocolVersion": PROBE_VERSION,
                        "capabilities": {},
                        "clientInfo": { "name": "ngx-l402-hosted", "version": "0.1" }
                    }
                })
                .to_string(),
            )
    } else {
        c.get(up.url())
    };
    Ok(match req.send().await {
        Ok(r) if r.status().is_success() => SideDoor::Open,
        Ok(r) if matches!(r.status().as_u16(), 401 | 403) => SideDoor::Closed,
        Ok(_) => SideDoor::Unknown,
        Err(e) if e.is_connect() => SideDoor::Closed,
        Err(_) => SideDoor::Unknown,
    })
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
}
