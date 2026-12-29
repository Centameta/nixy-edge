//! Talks to `xtask mcp` the way a coding agent's client does. Running a slice
//! through it takes minutes and is covered by `bench/check-mcp.py`.

use std::{
    error::Error,
    io::Write as _,
    process::{Command, Stdio},
};

use serde_json::{Value, json};

/// Send `requests` in one session and return every response.
fn session(requests: &[Value]) -> Result<Vec<Value>, Box<dyn Error>> {
    let mut server = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut input = server.stdin.take().ok_or("no standard input")?;
    for request in requests {
        writeln!(input, "{request}")?;
    }
    drop(input);
    let output = server.wait_with_output()?;
    assert!(output.status.success());
    String::from_utf8(output.stdout)?
        .lines()
        .map(|line| Ok(serde_json::from_str(line)?))
        .collect()
}

fn call(id: u32, tool: &str, arguments: &Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
           "params": {"name": tool, "arguments": arguments}})
}

fn text(response: &Value) -> &str {
    response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
}

#[test]
fn a_client_connects_and_lists_devices() -> Result<(), Box<dyn Error>> {
    let responses = session(&[
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "test-client", "version": "0"}}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        call(3, "list_devices", &json!({})),
        json!({"jsonrpc": "2.0", "id": 4, "method": "ping"}),
    ])?;
    assert_eq!(responses.len(), 4, "a notification gets no answer");
    assert_eq!(responses[0]["result"]["protocolVersion"], "2025-06-18");
    let tools: Vec<_> = responses[1]["result"]["tools"]
        .as_array()
        .ok_or("no tools")?
        .iter()
        .map(|tool| tool["name"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(
        tools,
        [
            "list_devices",
            "run_slice",
            "get_run",
            "read_log",
            "debug_firmware"
        ]
    );
    let devices: Value = serde_json::from_str(text(&responses[2]))?;
    let devices = devices["devices"].as_array().ok_or("no devices")?;
    assert!(
        devices
            .iter()
            .any(|d| d["device"] == "stm32-bme280" && d["summary"].is_string()),
        "{devices:?}"
    );
    Ok(())
}

#[test]
fn bad_calls_are_answered_without_starting_a_run() -> Result<(), Box<dyn Error>> {
    let calls = [
        ("run_slice", json!({}), "task"),
        ("run_slice", json!({"task": "t"}), "agent must not be empty"),
        (
            "run_slice",
            json!({"task": "t", "agent": "a", "device": "../x"}),
            "unknown device",
        ),
        ("run_slice", json!({"task": "t", "fast": true}), "fast"),
        ("get_run", json!({"run_id": "../../etc"}), "run ID"),
        ("get_run", json!({"run_id": "1-1"}), "there is no run"),
        ("read_log", json!({"run_id": "1-1"}), "there is no run"),
    ];
    let requests: Vec<_> = calls
        .iter()
        .zip(1..)
        .map(|((tool, arguments, _), id)| call(id, tool, arguments))
        .collect();
    let responses = session(&requests)?;
    assert_eq!(responses.len(), calls.len());
    for (response, (tool, _, wanted)) in responses.iter().zip(&calls) {
        assert_eq!(response["result"]["isError"], true, "{tool}: {response}");
        assert!(text(response).contains(wanted), "{tool}: {response}");
    }
    Ok(())
}

#[test]
fn protocol_errors_carry_json_rpc_codes() -> Result<(), Box<dyn Error>> {
    let responses = session(&[
        json!("not a request"),
        json!({"jsonrpc": "2.0", "id": 1, "method": "resources/list"}),
        call(2, "no_such_tool", &json!({})),
        json!({"jsonrpc": "2.0", "id": 3, "method": "initialize",
               "params": {"protocolVersion": "1999-01-01"}}),
    ])?;
    let codes: Vec<_> = responses[..3]
        .iter()
        .map(|response| response["error"]["code"].as_i64())
        .collect();
    assert_eq!(codes, [Some(-32600), Some(-32601), Some(-32602)]);
    assert_eq!(responses[3]["result"]["protocolVersion"], "2025-11-25");
    Ok(())
}
