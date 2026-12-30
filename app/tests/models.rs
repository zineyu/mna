use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;

use mini_nix_agent::model::{create_model, Message, ModelConfig};
use serde_json::Value;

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

fn spawn_mock_server(responses: Vec<(u16, String)>) -> (String, thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("http://{addr}");

    let handle = thread::spawn(move || {
        let mut recorded = Vec::new();
        for (status, body) in responses {
            let (mut stream, _) = listener.accept().unwrap();
            let req = read_http_request(&mut stream);
            recorded.push(req);
            let reason = match status {
                200 => "OK",
                503 => "Service Unavailable",
                _ => "Error",
            };
            let reply = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(reply.as_bytes()).unwrap();
            stream.flush().unwrap();
        }
        recorded
    });

    (url, handle)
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

    let mut model = create_model(ModelConfig {
        provider: "openai".to_string(),
        model_name: "gpt-4o".to_string(),
        base_url: Some(format!("{base_url}/v1")),
        api_key: Some("test-key".to_string()),
        input_cost_per_million: 2.0,
        output_cost_per_million: 10.0,
        max_retries: 2,
        ..Default::default()
    })
    .unwrap();

    let res = model
        .query(&[
            Message {
                role: "system".to_string(),
                content: "sys".to_string(),
                timestamp: 1.0,
                extra: Default::default(),
            },
            Message {
                role: "user".to_string(),
                content: "hello".to_string(),
                timestamp: 2.0,
                extra: Default::default(),
            },
        ])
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
    let stats = model.stats();
    assert_eq!(stats.n_calls, 1);
    assert_eq!(stats.prompt_tokens, 1000);
    assert_eq!(stats.completion_tokens, 500);
    assert!((stats.cost - 0.007).abs() < 1e-9);
}

#[tokio::test]
async fn anthropic_model_parsing_and_system_split() {
    let (base_url, handle) = spawn_mock_server(vec![(
        200,
        r#"{"content":[{"type":"text","text":"Checking."},{"type":"text","text":"```bash\npwd\n```"}],"usage":{"input_tokens":200,"output_tokens":100}}"#
            .to_string(),
    )]);

    let mut model = create_model(ModelConfig {
        provider: "anthropic".to_string(),
        model_name: "claude-sonnet-4-20250514".to_string(),
        base_url: Some(base_url),
        api_key: Some("ant-key".to_string()),
        input_cost_per_million: 3.0,
        output_cost_per_million: 15.0,
        ..Default::default()
    })
    .unwrap();

    let res = model
        .query(&[
            Message {
                role: "system".to_string(),
                content: "sys prompt".to_string(),
                timestamp: 1.0,
                extra: Default::default(),
            },
            Message {
                role: "user".to_string(),
                content: "do task".to_string(),
                timestamp: 2.0,
                extra: Default::default(),
            },
        ])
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
    assert!((model.stats().cost - 0.0021).abs() < 1e-9);
}

#[tokio::test]
async fn temperature_omitted_by_default_and_anthropic_v1_not_duplicated() {
    let (openai_url, openai_handle) = spawn_mock_server(vec![(
        200,
        r#"{"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":10,"completion_tokens":5}}"#
            .to_string(),
    )]);
    let mut openai = create_model(ModelConfig {
        provider: "openai".to_string(),
        model_name: "gpt-4o".to_string(),
        base_url: Some(format!("{openai_url}/v1")),
        api_key: Some("k".to_string()),
        ..Default::default()
    })
    .unwrap();
    openai
        .query(&[Message {
            role: "user".to_string(),
            content: "hi".to_string(),
            timestamp: 1.0,
            extra: Default::default(),
        }])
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
    let mut ant = create_model(ModelConfig {
        provider: "anthropic".to_string(),
        model_name: "claude-sonnet-4-20250514".to_string(),
        base_url: Some(format!("{ant_url}/v1")),
        api_key: Some("k".to_string()),
        ..Default::default()
    })
    .unwrap();
    ant.query(&[Message {
        role: "user".to_string(),
        content: "hi".to_string(),
        timestamp: 1.0,
        extra: Default::default(),
    }])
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
    assert_eq!(claude.stats().provider, "anthropic");

    let gpt = create_model(ModelConfig {
        provider: String::new(),
        model_name: "gpt-4o".to_string(),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(gpt.stats().provider, "openai");
}

#[test]
fn provider_inference_handles_gemini_deepseek_ollama() {
    let gemini = create_model(ModelConfig {
        provider: String::new(),
        model_name: "gemini-2.5-pro".to_string(),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(gemini.stats().provider, "gemini");

    let deepseek = create_model(ModelConfig {
        provider: String::new(),
        model_name: "deepseek-chat".to_string(),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(deepseek.stats().provider, "deepseek");

    let ollama = create_model(ModelConfig {
        provider: String::new(),
        model_name: "llama3.2".to_string(),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(ollama.stats().provider, "ollama");
}
