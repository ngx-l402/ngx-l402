#![no_main]

//! `classify_mcp_body` decides a request from the raw bytes an older MCP
//! client sends, so arbitrary bytes must always yield a decision, never a
//! panic.

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let charged: Vec<String> = vec!["tools/call".to_string()];
    let tools = vec![
        ("ping".to_string(), ngx_l402_core::McpToolPrice::Free),
        (
            "summarize".to_string(),
            ngx_l402_core::McpToolPrice::Msat(1000),
        ),
    ];
    ngx_l402_core::classify_mcp_body(data, &charged, &tools);
});
