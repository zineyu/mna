use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;

use mini_nix_agent::core::{
    CancellationToken, CostRates, Message, ToolCall, ToolDefinition, ToolResult,
};
use mini_nix_agent::model::{create_model, ModelConfig, ModelDelta, ModelRequest};
use serde_json::{json, Value};

fn read_http_request(stream: &mut std::net::TcpStream) -> String {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut tmp).unwrap();
        if n == 0 {
            break buf.len();
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let content_length: usize = headers
        .lines()
        .find_map(|line| {
            let (k, v) = line.split_once(':')?;
            if k.eq_ignore_ascii_case("content-length") {
                v.trim().parse().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);
    while buf.len() < header_end + content_length {
        let n = stream.read(&mut tmp).unwrap();
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    String::from_utf8_lossy(&buf).into_owned()
}

fn spawn_mock_server_with_type(
    responses: Vec<(u16, &'static str, String)>,
) -> (String, thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("http://{addr}");

    let handle = thread::spawn(move || {
        let mut recorded = Vec::new();
        for (status, content_type, body) in responses {
            let (mut stream, _) = listener.accept().unwrap();
            let req = read_http_request(&mut stream);
            recorded.push(req);
            let reason = match status {
                200 => "OK",
                503 => "Service Unavailable",
                _ => "Error",
            };
            let reply = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(reply.as_bytes()).unwrap();
            stream.flush().unwrap();
        }
        recorded
    });

    (url, handle)
}

fn spawn_mock_server(responses: Vec<(u16, String)>) -> (String, thread::JoinHandle<Vec<String>>) {
    spawn_mock_server_with_type(
        responses
            .into_iter()
            .map(|(status, body)| (status, "application/json", body))
            .collect(),
    )
}

#[tokio::test]
async fn openai_compatible_model_and_retry() {
    let (base_url, handle) = spawn_mock_server(vec![
        (503, r#"{"error":"temporary"}"#.to_string()),
        (
            200,
            r#"{"choices":[{"message":{"content":"```bash\necho hi\n```"}}],"usage":{"prompt_tokens":1000,"completion_tokens":500}}"#
                .to_string(),
        ),
    ]);

    let model = create_model(ModelConfig {
        provider: "openai".to_string(),
        model_name: "gpt-4o".to_string(),
        base_url: Some(format!("{base_url}/v1")),
        api_key: Some("test-key".to_string()),
        max_retries: 2,
        prompt_caching: false,
        ..Default::default()
    })
    .unwrap();

    let messages = [Message::system("sys", 1.0), Message::user("hello", 2.0)];
    let req = ModelRequest {
        messages: &messages,
        tools: &[],
    };
    let res = model
        .generate(&req, None, CancellationToken::new())
        .await
        .unwrap();

    let recorded = handle.join().unwrap();
    assert_eq!(recorded.len(), 2);
    assert!(recorded[0].starts_with("POST /v1/chat/completions HTTP/1.1"));
    assert!(recorded[0]
        .to_lowercase()
        .contains("authorization: bearer test-key"));
    let body: Value = serde_json::from_str(recorded[0].split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(
        body["messages"],
        serde_json::json!([
            {"role": "system", "content": "sys"},
            {"role": "user", "content": "hello"}
        ])
    );

    assert_eq!(res.content, "```bash\necho hi\n```");
    assert_eq!(res.tool_calls, Vec::new());
    assert_eq!(res.usage.prompt_tokens, 1000);
    assert_eq!(res.usage.completion_tokens, 500);
    let rates = CostRates {
        input_per_million: 2.0,
        cached_input_per_million: None,
        output_per_million: 10.0,
    };
    assert!((rates.compute(res.usage) - 0.007).abs() < 1e-9);
}

#[tokio::test]
async fn openai_streaming_emits_deltas_and_returns_response() {
    let sse = concat!(
        "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hel\"}}]}\n\n",
        "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"lo!\"}}]}\n\n",
        "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":4}}\n\n",
        "data: [DONE]\n\n"
    )
    .to_string();
    let (base_url, handle) = spawn_mock_server_with_type(vec![(200, "text/event-stream", sse)]);

    let model = create_model(ModelConfig {
        provider: "openai".to_string(),
        model_name: "gpt-4o".to_string(),
        base_url: Some(format!("{base_url}/v1")),
        api_key: Some("stream-key".to_string()),
        streaming: true,
        ..Default::default()
    })
    .unwrap();

    let messages = [Message::user("say hi", 1.0)];
    let req = ModelRequest {
        messages: &messages,
        tools: &[],
    };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let resp = model
        .generate(&req, Some(&tx), CancellationToken::new())
        .await
        .unwrap();
    drop(tx);

    let mut deltas = Vec::new();
    while let Some(d) = rx.recv().await {
        deltas.push(d);
    }
    let _ = handle.join().unwrap();

    assert_eq!(resp.content, "Hello!");
    assert_eq!(resp.usage.prompt_tokens, 12);
    assert_eq!(resp.usage.completion_tokens, 4);
    assert!(deltas.contains(&ModelDelta::RequestStarted { attempt: 1 }));
    let streamed_text: String = deltas
        .into_iter()
        .filter_map(|d| match d {
            ModelDelta::Text(t) => Some(t),
            _ => None,
        })
        .collect();
    assert_eq!(streamed_text, "Hello!");
}

#[tokio::test]
async fn anthropic_model_parsing_and_system_split() {
    let (base_url, handle) = spawn_mock_server(vec![(
        200,
        r#"{"content":[{"type":"text","text":"Checking."},{"type":"text","text":"```bash\npwd\n```"}],"usage":{"input_tokens":200,"output_tokens":100}}"#
            .to_string(),
    )]);

    let model = create_model(ModelConfig {
        provider: "anthropic".to_string(),
        model_name: "claude-sonnet-4-20250514".to_string(),
        base_url: Some(base_url),
        api_key: Some("ant-key".to_string()),
        prompt_caching: false,
        ..Default::default()
    })
    .unwrap();

    let messages = [
        Message::system("sys prompt", 1.0),
        Message::user("do task", 2.0),
    ];
    let req = ModelRequest {
        messages: &messages,
        tools: &[],
    };
    let res = model
        .generate(&req, None, CancellationToken::new())
        .await
        .unwrap();

    let recorded = handle.join().unwrap();
    assert_eq!(recorded.len(), 1);
    assert!(recorded[0].starts_with("POST /v1/messages HTTP/1.1"));
    assert!(recorded[0].to_lowercase().contains("x-api-key: ant-key"));
    assert!(recorded[0]
        .to_lowercase()
        .contains("anthropic-version: 2023-06-01"));

    let body: Value = serde_json::from_str(recorded[0].split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(body["system"], "sys prompt");
    assert_eq!(
        body["messages"],
        serde_json::json!([{"role": "user", "content": "do task"}])
    );

    assert!(res.content.contains("Checking."));
    assert!(res.content.contains("```bash\npwd\n```"));
    let rates = CostRates {
        input_per_million: 3.0,
        cached_input_per_million: None,
        output_per_million: 15.0,
    };
    assert!((rates.compute(res.usage) - 0.0021).abs() < 1e-9);
}

#[tokio::test]
async fn openai_tool_calling_round_trip() {
    let (base_url, handle) = spawn_mock_server(vec![(
        200,
        json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_123",
                        "type": "function",
                        "function": {
                            "name": "bash",
                            "arguments": "{\"command\":\"ls -la\"}"
                        }
                    }]
                }
            }],
            "usage": {
                "prompt_tokens": 120,
                "completion_tokens": 30,
                "prompt_tokens_details": { "cached_tokens": 80 }
            }
        })
        .to_string(),
    )]);

    let model = create_model(ModelConfig {
        provider: "openai".to_string(),
        model_name: "gpt-4o".to_string(),
        base_url: Some(format!("{base_url}/v1")),
        api_key: Some("k".to_string()),
        ..Default::default()
    })
    .unwrap();

    let tools = vec![ToolDefinition {
        name: "bash".to_string(),
        description: "Run bash".to_string(),
        parameters: json!({
            "type": "object",
            "properties": { "command": { "type": "string" } },
            "required": ["command"]
        }),
    }];
    let messages = vec![
        Message::user("list files", 1.0),
        Message::assistant(
            "",
            None,
            Vec::new(),
            vec![ToolCall {
                id: "prev_1".to_string(),
                name: "bash".to_string(),
                arguments: json!({ "command": "pwd" }),
                thought_signatures: None,
            }],
            None,
            2.0,
        ),
        Message::tool(
            "prev_1",
            "bash",
            ToolResult::bash("/workspace\n", 0, None, 0, 0),
            3.0,
        ),
    ];

    let req = ModelRequest {
        messages: &messages,
        tools: &tools,
    };
    let resp = model
        .generate(&req, None, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(resp.tool_calls.len(), 1);
    assert_eq!(resp.tool_calls[0].id, "call_123");
    assert_eq!(resp.tool_calls[0].name, "bash");
    assert_eq!(resp.tool_calls[0].arguments["command"], "ls -la");
    assert_eq!(resp.usage.cached_tokens, 80);

    let req_raw = handle.join().unwrap();
    let body: Value = serde_json::from_str(req_raw[0].split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(body["tools"].as_array().unwrap().len(), 1);
    assert_eq!(body["tools"][0]["function"]["name"], "bash");
    assert!(body["tools"][0].get("cache_control").is_none());
    assert_eq!(body["messages"][1]["tool_calls"][0]["id"], "prev_1");
    assert_eq!(body["messages"][2]["role"], "tool");
    assert_eq!(body["messages"][2]["tool_call_id"], "prev_1");
}

#[tokio::test]
async fn anthropic_tool_calling_and_prompt_caching_breakpoints_and_cached_tokens() {
    let (base_url, handle) = spawn_mock_server(vec![(
        200,
        json!({
            "content": [
                {
                    "type": "tool_use",
                    "id": "toolu_01",
                    "name": "submit",
                    "input": { "summary": "all done" }
                }
            ],
            "usage": {
                "input_tokens": 500,
                "output_tokens": 40,
                "cache_read_input_tokens": 400
            }
        })
        .to_string(),
    )]);

    let model = create_model(ModelConfig {
        provider: "anthropic".to_string(),
        model_name: "claude-sonnet-4-20250514".to_string(),
        base_url: Some(base_url),
        api_key: Some("k".to_string()),
        prompt_caching: true,
        ..Default::default()
    })
    .unwrap();

    let tools = vec![ToolDefinition {
        name: "submit".to_string(),
        description: "Submit task".to_string(),
        parameters: json!({
            "type": "object",
            "properties": { "summary": { "type": "string" } },
            "required": ["summary"]
        }),
    }];
    let messages = [
        Message::system("stable system prompt", 1.0),
        Message::user("finish it", 2.0),
    ];
    let req = ModelRequest {
        messages: &messages,
        tools: &tools,
    };
    let resp = model
        .generate(&req, None, CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(resp.tool_calls.len(), 1);
    assert_eq!(resp.tool_calls[0].id, "toolu_01");
    assert_eq!(resp.tool_calls[0].name, "submit");
    assert_eq!(resp.tool_calls[0].arguments["summary"], "all done");

    let req_raw = handle.join().unwrap();
    let body: Value = serde_json::from_str(req_raw[0].split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(
        body["tools"][0].get("cache_control"),
        Some(&json!({"type": "ephemeral"})),
        "last tool should have cache_control breakpoint: {body}"
    );
    let system_arr = body["system"]
        .as_array()
        .expect("system should be array when cache_control is applied");
    assert_eq!(
        system_arr.last().and_then(|p| p.get("cache_control")),
        Some(&json!({"type": "ephemeral"})),
        "system block should have cache_control breakpoint: {body}"
    );
    assert_eq!(
        body["messages"][0]["content"][0].get("cache_control"),
        Some(&json!({"type": "ephemeral"})),
        "last message should have cache_control breakpoint: {body}"
    );
    assert_eq!(resp.usage.cached_tokens, 400);
    let rates = CostRates {
        input_per_million: 3.0,
        cached_input_per_million: Some(0.3),
        output_per_million: 15.0,
    };
    assert!((rates.compute(resp.usage) - 0.00222).abs() < 1e-9);
}

#[tokio::test]
async fn temperature_omitted_by_default_and_anthropic_v1_not_duplicated() {
    let (openai_url, openai_handle) = spawn_mock_server(vec![(
        200,
        r#"{"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#
            .to_string(),
    )]);
    let openai = create_model(ModelConfig {
        provider: "openai".to_string(),
        model_name: "gpt-4o".to_string(),
        base_url: Some(format!("{openai_url}/v1")),
        api_key: Some("k".to_string()),
        ..Default::default()
    })
    .unwrap();
    let msg = [Message::user("hi", 1.0)];
    let req = ModelRequest {
        messages: &msg,
        tools: &[],
    };
    openai
        .generate(&req, None, CancellationToken::new())
        .await
        .unwrap();
    let openai_req = openai_handle.join().unwrap();
    let openai_body: Value =
        serde_json::from_str(openai_req[0].split_once("\r\n\r\n").unwrap().1).unwrap();
    assert!(
        openai_body.get("temperature").is_none(),
        "temperature should be omitted by default, got: {openai_body}"
    );

    let (ant_url, ant_handle) = spawn_mock_server(vec![(
        200,
        r#"{"content":[{"type":"text","text":"ok"}],"usage":{"input_tokens":10,"output_tokens":5}}"#
            .to_string(),
    )]);
    let ant = create_model(ModelConfig {
        provider: "anthropic".to_string(),
        model_name: "claude-sonnet-4-20250514".to_string(),
        base_url: Some(format!("{ant_url}/v1")),
        api_key: Some("k".to_string()),
        ..Default::default()
    })
    .unwrap();
    ant.generate(&req, None, CancellationToken::new())
        .await
        .unwrap();
    let ant_req = ant_handle.join().unwrap();
    assert!(
        ant_req[0].starts_with("POST /v1/messages HTTP/1.1"),
        "expected /v1/messages without duplication, got: {}",
        ant_req[0].lines().next().unwrap_or("")
    );
}

#[test]
fn provider_inference_from_model_name() {
    let claude = create_model(ModelConfig {
        provider: String::new(),
        model_name: "claude-3-5-sonnet".to_string(),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(claude.descriptor().provider, "anthropic");

    let gpt = create_model(ModelConfig {
        provider: String::new(),
        model_name: "gpt-4o".to_string(),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(gpt.descriptor().provider, "openai");
}

#[test]
fn provider_inference_handles_gemini_deepseek_ollama() {
    let gemini = create_model(ModelConfig {
        provider: String::new(),
        model_name: "gemini-2.5-pro".to_string(),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(gemini.descriptor().provider, "gemini");

    let deepseek = create_model(ModelConfig {
        provider: String::new(),
        model_name: "deepseek-chat".to_string(),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(deepseek.descriptor().provider, "deepseek");

    let ollama = create_model(ModelConfig {
        provider: String::new(),
        model_name: "llama3.2".to_string(),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(ollama.descriptor().provider, "ollama");
}
