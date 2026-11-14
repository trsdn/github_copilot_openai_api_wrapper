//! Integration tests for the copilot-wrapper API routes.
//!
//! These tests spin up the axum app with a mock Copilot backend (wiremock)
//! so no real GitHub/Copilot credentials are needed.

use std::sync::Arc;

use axum::body::Body;
use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use http_body_util::BodyExt;
use image::ImageEncoder;
use hyper::Request;
use serde_json::{json, Value};
use tower::ServiceExt;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_partial_json, header, method, path},
};

use copilot_wrapper::auth::CopilotAuth;
use copilot_wrapper::copilot::CopilotClient;
use copilot_wrapper::{AppState, build_app};

/// Build a test app backed by a wiremock mock for the Copilot API.
async fn test_app() -> (axum::Router, MockServer) {
    let mock_server = MockServer::start().await;

    let auth = CopilotAuth::new(Some("ghp_fake_test_token".into()));
    {
        use copilot_wrapper::auth::now_secs;
        *auth.copilot_token.write().await = Some("cp_test_token".into());
        *auth.copilot_expires_at.write().await = now_secs() + 7200.0;
    }

    let client = CopilotClient::new_with_base_urls(
        auth,
        &format!("{}/chat/completions", mock_server.uri()),
        &format!("{}/models", mock_server.uri()),
    );
    let state = Arc::new(AppState { client });
    let app = build_app(state);

    (app, mock_server)
}

/// Helper: send a GET request and return (status, body as Value).
async fn get_json(app: axum::Router, uri: &str) -> (u16, Value) {
    let resp = app
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let value: Value = serde_json::from_slice(&body).unwrap();
    (status, value)
}

/// Helper: send a POST request with JSON body.
async fn post_json(app: axum::Router, uri: &str, payload: &Value) -> (u16, Vec<u8>) {
    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("Content-Type", "application/json")
                .body(Body::from(serde_json::to_vec(payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let body = resp.into_body().collect().await.unwrap().to_bytes().to_vec();
    (status, body)
}

#[tokio::test]
async fn health_returns_ok() {
    let (app, _mock) = test_app().await;
    let (status, body) = get_json(app, "/health").await;
    assert_eq!(status, 200);
    assert_eq!(body, json!({"status": "ok"}));
}

#[tokio::test]
async fn models_returns_list_from_upstream() {
    let (app, mock) = test_app().await;

    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {"id": "gpt-4o", "object": "model", "created": 1000, "owned_by": "github-copilot"},
                {"id": "gpt-4o-mini", "object": "model", "created": 1001, "owned_by": "github-copilot"},
            ]
        })))
        .mount(&mock)
        .await;

    let (status, body) = get_json(app, "/v1/models").await;
    assert_eq!(status, 200);
    assert_eq!(body["object"], "list");
    let data = body["data"].as_array().unwrap();
    assert_eq!(data.len(), 2);
    assert_eq!(data[0]["id"], "gpt-4o");
}

#[tokio::test]
async fn models_fallback_when_upstream_fails() {
    let (app, mock) = test_app().await;

    Mock::given(method("GET"))
        .and(path("/models"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&mock)
        .await;

    let (status, body) = get_json(app, "/v1/models").await;
    assert_eq!(status, 200);
    let data = body["data"].as_array().unwrap();
    assert!(!data.is_empty());
    let ids: Vec<&str> = data.iter().filter_map(|m| m["id"].as_str()).collect();
    assert!(ids.contains(&"gpt-4o"));
    assert!(ids.contains(&"gpt-4o-mini"));
}

#[tokio::test]
async fn chat_completions_non_streaming() {
    let (app, mock) = test_app().await;

    let upstream_response = json!({
        "id": "chatcmpl-test123",
        "object": "chat.completion",
        "created": 1234567890,
        "model": "gpt-4o-mini",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "Hello!"},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
    });

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&upstream_response))
        .mount(&mock)
        .await;

    let payload = json!({
        "model": "gpt-4o-mini",
        "messages": [{"role": "user", "content": "Hi"}],
        "stream": false
    });
    let (status, raw) = post_json(app, "/v1/chat/completions", &payload).await;
    let body: Value = serde_json::from_slice(&raw).unwrap();

    assert_eq!(status, 200);
    assert_eq!(body["id"], "chatcmpl-test123");
    assert_eq!(body["choices"][0]["message"]["content"], "Hello!");
}

#[tokio::test]
async fn chat_completions_streaming() {
    let (app, mock) = test_app().await;

    let sse_body = [
        "data: {\"id\":\"chatcmpl-s1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"\"}}],\"created\":1234,\"model\":\"gpt-4o-mini\"}\n\n",
        "data: {\"id\":\"chatcmpl-s1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hi\"}}],\"created\":1234,\"model\":\"gpt-4o-mini\"}\n\n",
        "data: {\"id\":\"chatcmpl-s1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"!\"}}],\"created\":1234,\"model\":\"gpt-4o-mini\"}\n\n",
        "data: [DONE]\n\n",
    ].concat();

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "text/event-stream")
                .set_body_string(sse_body),
        )
        .mount(&mock)
        .await;

    let payload = json!({
        "model": "gpt-4o-mini",
        "messages": [{"role": "user", "content": "Hi"}],
        "stream": true
    });
    let (status, raw) = post_json(app, "/v1/chat/completions", &payload).await;
    let body_text = String::from_utf8(raw).unwrap();

    assert_eq!(status, 200);
    assert!(body_text.contains("data: "), "Should contain SSE data frames");
    assert!(body_text.contains("[DONE]"), "Should contain [DONE] marker");
    assert!(body_text.contains("\"content\":\"Hi\""), "Should contain streamed content");
}

#[tokio::test]
async fn chat_completions_upstream_error_returns_502() {
    let (app, mock) = test_app().await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(500).set_body_string("internal error"))
        .mount(&mock)
        .await;

    let payload = json!({
        "model": "gpt-4o",
        "messages": [{"role": "user", "content": "Hi"}],
        "stream": false
    });
    let (status, raw) = post_json(app, "/v1/chat/completions", &payload).await;
    let body: Value = serde_json::from_slice(&raw).unwrap();

    assert_eq!(status, 502);
    assert_eq!(body["error"]["code"], 502);
}

#[tokio::test]
async fn chat_completions_retries_unsupported_model_via_responses() {
    let (app, mock) = test_app().await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": {
                "message": "model is not accessible via the /chat/completions endpoint",
                "code": "unsupported_api_for_model"
            }
        })))
        .expect(1)
        .mount(&mock)
        .await;

    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "resp-test123",
            "created_at": 1234567890,
            "model": "future-responses-model",
            "output": [{
                "type": "message",
                "content": [{"type": "output_text", "text": "Hello via responses"}]
            }],
            "usage": {"input_tokens": 10, "output_tokens": 4}
        })))
        .expect(1)
        .mount(&mock)
        .await;

    let payload = json!({
        "model": "future-responses-model",
        "messages": [{"role": "user", "content": "Hi"}],
        "stream": false
    });
    let (status, raw) = post_json(app, "/v1/chat/completions", &payload).await;
    let body: Value = serde_json::from_slice(&raw).unwrap();

    assert_eq!(status, 200);
    assert_eq!(body["choices"][0]["message"]["content"], "Hello via responses");
}

#[tokio::test]
async fn streaming_chat_completions_retries_unsupported_model_via_responses() {
    let (app, mock) = test_app().await;

    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": {"code": "unsupported_api_for_model"}
        })))
        .expect(1)
        .mount(&mock)
        .await;

    let sse_body = [
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-stream\"}}\n\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Hello\"}\n\n",
        "data: {\"type\":\"response.completed\"}\n\n",
    ]
    .concat();
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "text/event-stream")
                .set_body_string(sse_body),
        )
        .expect(1)
        .mount(&mock)
        .await;

    let payload = json!({
        "model": "future-responses-model",
        "messages": [{"role": "user", "content": "Hi"}],
        "stream": true
    });
    let (status, raw) = post_json(app, "/v1/chat/completions", &payload).await;
    let body = String::from_utf8(raw).unwrap();

    assert_eq!(status, 200);
    assert!(body.contains("\"content\":\"Hello\""));
    assert!(body.contains("data: [DONE]"));
}

#[tokio::test]
async fn gpt_6_sol_uses_responses_directly_in_both_modes() {
    for stream in [false, true] {
        let (app, mock) = test_app().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(400))
            .expect(0)
            .mount(&mock)
            .await;

        let response = if stream {
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "text/event-stream")
                .set_body_string(concat!(
                    "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-sol\"}}\n\n",
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"OK\"}\n\n",
                    "data: {\"type\":\"response.completed\"}\n\n",
                ))
        } else {
            ResponseTemplate::new(200).set_body_json(json!({
                "id": "resp-sol",
                "model": "gpt-6-sol",
                "output": [{
                    "type": "message",
                    "content": [{"type": "output_text", "text": "OK"}],
                }],
                "usage": {"input_tokens": 10, "output_tokens": 1},
            }))
        };
        Mock::given(method("POST"))
            .and(path("/responses"))
            .and(header("User-Agent", "GitHubCopilotChat/0.48.1"))
            .and(header("Editor-Version", "vscode/1.132.0"))
            .and(header("Editor-Plugin-Version", "copilot-chat/0.48.1"))
            .and(header("Accept", if stream { "text/event-stream" } else { "application/json" }))
            .and(body_partial_json(json!({
                "model": "gpt-6-sol",
                "input": [{"role": "user", "content": "Reply OK"}],
                "max_output_tokens": 128,
                "stream": stream,
            })))
            .respond_with(response)
            .expect(1)
            .mount(&mock)
            .await;

        let (status, raw) = post_json(app, "/v1/chat/completions", &json!({
            "model": "gpt-6-sol",
            "messages": [{"role": "user", "content": "Reply OK"}],
            "max_tokens": 128,
            "stream": stream,
        })).await;
        assert_eq!(status, 200, "stream={stream}");
        if stream {
            let text = String::from_utf8(raw).unwrap();
            let events: Vec<Value> = text.lines()
                .filter_map(|line| line.strip_prefix("data: "))
                .filter(|data| *data != "[DONE]")
                .map(|data| serde_json::from_str(data).unwrap())
                .collect();
            assert_eq!(events[1]["choices"][0]["delta"]["content"], "OK");
            assert_eq!(events[2]["choices"][0]["finish_reason"], "stop");
            assert!(text.ends_with("data: [DONE]\n\n"));
        } else {
            let body: Value = serde_json::from_slice(&raw).unwrap();
            assert_eq!(body["model"], "gpt-6-sol");
            assert_eq!(body["choices"][0]["message"]["content"], "OK");
            assert_eq!(body["choices"][0]["finish_reason"], "stop");
            assert_eq!(body["usage"]["total_tokens"], 11);
        }
    }
}

#[tokio::test]
async fn vision_requests_translate_images_for_direct_and_fallback_responses() {
    let image = image::RgbImage::from_pixel(1800, 900, image::Rgb([255, 0, 0]));
    let mut png = Vec::new();
    image::codecs::png::PngEncoder::new(&mut png)
        .write_image(image.as_raw(), image.width(), image.height(), image::ExtendedColorType::Rgb8)
        .unwrap();
    let image_url = format!("data:image/png;base64,{}", BASE64_STANDARD.encode(png));

    for model in ["gpt-6-sol", "future-vision-model"] {
        for stream in [false, true] {
            let (app, mock) = test_app().await;
            let fallback = model == "future-vision-model";
            Mock::given(method("POST"))
                .and(path("/chat/completions"))
                .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                    "error": {"code": "unsupported_api_for_model"},
                })))
                .expect(if fallback { 1 } else { 0 })
                .mount(&mock)
                .await;
            let response = if stream {
                ResponseTemplate::new(200)
                    .insert_header("Content-Type", "text/event-stream")
                    .set_body_string(concat!(
                        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-vision\"}}\n\n",
                        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"red\"}\n\n",
                        "data: {\"type\":\"response.completed\"}\n\n",
                    ))
            } else {
                ResponseTemplate::new(200).set_body_json(json!({
                    "id": "resp-vision",
                    "model": model,
                    "output": [{
                        "type": "message",
                        "content": [{"type": "output_text", "text": "red"}],
                    }],
                }))
            };
            Mock::given(method("POST"))
                .and(path("/responses"))
                .respond_with(response)
                .expect(1)
                .mount(&mock)
                .await;

            let (status, raw) = post_json(app, "/v1/chat/completions", &json!({
                "model": model,
                "messages": [
                    {
                        "role": "user",
                        "content": [
                            {"type": "text", "text": "What color fills the image?"},
                            {"type": "image_url", "image_url": {"url": image_url, "detail": "high"}},
                        ],
                    },
                    {"role": "assistant", "content": [{"type": "text", "text": "I see the image."}]},
                    {"role": "user", "content": "Please answer."},
                ],
                "max_tokens": 256,
                "stream": stream,
            })).await;
            assert_eq!(status, 200, "model={model}, stream={stream}");
            if stream {
                let text = String::from_utf8(raw).unwrap();
                assert!(text.contains("\"content\":\"red\""));
                assert!(text.contains("\"finish_reason\":\"stop\""));
                assert!(text.ends_with("data: [DONE]\n\n"));
            } else {
                let body: Value = serde_json::from_slice(&raw).unwrap();
                assert_eq!(body["choices"][0]["message"]["content"], "red");
                assert_eq!(body["choices"][0]["finish_reason"], "stop");
            }

            let requests = mock.received_requests().await.unwrap();
            let upstream = requests.iter().find(|request| request.url.path() == "/responses").unwrap();
            let body: Value = upstream.body_json().unwrap();
            assert!(body.get("messages").is_none());
            assert!(body.get("max_tokens").is_none());
            assert!(body.get("max_completion_tokens").is_none());
            assert_eq!(body["model"], model);
            assert_eq!(body["stream"], stream);
            assert_eq!(body["max_output_tokens"], 256);
            assert_eq!(body["input"][1], json!({
                "role": "assistant",
                "content": [{"type": "output_text", "text": "I see the image."}],
            }));
            assert_eq!(body["input"][2], json!({"role": "user", "content": "Please answer."}));
            let content = &body["input"][0]["content"];
            assert_eq!(content.as_array().unwrap().len(), 2);
            assert_eq!(content[0], json!({"type": "input_text", "text": "What color fills the image?"}));
            assert_eq!(content[1]["type"], "input_image");
            assert_eq!(content[1]["detail"], "high");
            assert_eq!(content[1].as_object().unwrap().len(), 3);
            let data_url = content[1]["image_url"].as_str().unwrap();
            let encoded = data_url.strip_prefix("data:image/jpeg;base64,").unwrap();
            let compressed = image::load_from_memory(&BASE64_STANDARD.decode(encoded).unwrap()).unwrap();
            assert_eq!((compressed.width(), compressed.height()), (1536, 768));
            let pixel = compressed.to_rgb8().get_pixel(0, 0).0;
            assert!(pixel[0] > 240 && pixel[1] < 10 && pixel[2] < 10);

            if fallback {
                let chat: Value = requests[0].body_json().unwrap();
                assert_eq!(chat["messages"][0]["content"][0]["type"], "text");
                assert_eq!(chat["messages"][0]["content"][1]["type"], "image_url");
                assert_eq!(chat["messages"][0]["content"][1]["image_url"]["url"], data_url);
                assert_eq!(chat["messages"][1]["content"][0]["type"], "text");
            }
        }
    }
}

#[tokio::test]
async fn vision_chat_requests_keep_chat_content_in_both_modes() {
    let messages = json!([{
        "role": "user",
        "content": [
            {"type": "text", "text": "Describe this image."},
            {
                "type": "image_url",
                "image_url": {"url": "https://example.invalid/image.png", "detail": "low"},
            },
        ],
    }]);
    for stream in [false, true] {
        let (app, mock) = test_app().await;
        let response = if stream {
            ResponseTemplate::new(200)
                .insert_header("Content-Type", "text/event-stream")
                .set_body_string(concat!(
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"red\"}}]}\n\n",
                    "data: [DONE]\n\n",
                ))
        } else {
            ResponseTemplate::new(200).set_body_json(json!({
                "choices": [{"message": {"role": "assistant", "content": "red"}}],
            }))
        };
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .and(body_partial_json(json!({"messages": messages, "stream": stream})))
            .respond_with(response)
            .expect(1)
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(ResponseTemplate::new(400))
            .expect(0)
            .mount(&mock)
            .await;
        let (status, raw) = post_json(app, "/v1/chat/completions", &json!({
            "model": "gpt-4.1", "messages": messages, "stream": stream,
        })).await;
        assert_eq!(status, 200);
        assert!(String::from_utf8(raw).unwrap().contains("\"content\":\"red\""));
    }
}

#[tokio::test]
async fn paperless_luna_function_call_compatibility_is_preserved() {
    let (app, mock) = test_app().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(400))
        .expect(0)
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .and(body_partial_json(json!({
            "model": "gpt-5.6-luna",
            "tools": [{
                "type": "function", "name": "report_status",
                "parameters": {"type": "object"},
            }],
            "tool_choice": {"type": "function", "name": "report_status"},
            "stream": false,
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "resp-tools",
            "model": "gpt-5.6-luna",
            "output": [{
                "type": "function_call", "id": "fc_1", "call_id": "call_1",
                "name": "report_status", "arguments": "{\"status\":\"OK\"}",
            }],
        })))
        .expect(1)
        .mount(&mock)
        .await;

    let (status, raw) = post_json(app, "/v1/chat/completions", &json!({
        "model": "gpt-5.6-luna",
        "messages": [{"role": "user", "content": "Report OK"}],
        "tools": [{
            "type": "function",
            "function": {"name": "report_status", "parameters": {"type": "object"}},
        }],
        "tool_choice": {"type": "function", "function": {"name": "report_status"}},
    })).await;
    let body: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(status, 200);
    assert_eq!(body["choices"][0]["finish_reason"], "tool_calls");
    assert_eq!(body["choices"][0]["message"]["content"], Value::Null);
    assert_eq!(body["choices"][0]["message"]["tool_calls"][0], json!({
        "id": "call_1",
        "type": "function",
        "function": {"name": "report_status", "arguments": "{\"status\":\"OK\"}"},
    }));
}

#[tokio::test]
async fn other_upstream_errors_are_not_retried_in_either_mode() {
    for stream in [false, true] {
        for (upstream_status, code) in [
            (400, "invalid_request_error"),
            (401, "unsupported_api_for_model"),
            (429, "rate_limit_exceeded"),
            (502, "unsupported_api_for_model"),
        ] {
            let (app, mock) = test_app().await;
            Mock::given(method("POST"))
                .and(path("/chat/completions"))
                .respond_with(ResponseTemplate::new(upstream_status).set_body_json(json!({
                    "error": {"code": code},
                })))
                .expect(1)
                .mount(&mock)
                .await;
            Mock::given(method("POST"))
                .and(path("/responses"))
                .respond_with(ResponseTemplate::new(500))
                .expect(0)
                .mount(&mock)
                .await;

            let (status, raw) = post_json(app, "/v1/chat/completions", &json!({
                "model": "gpt-4.1",
                "messages": [{"role": "user", "content": "Hi"}],
                "stream": stream,
            })).await;
            let expected = if !stream && upstream_status == 401 { 401 } else { 502 };
            assert_eq!(status, expected, "upstream={upstream_status}, stream={stream}");
            let body: Value = serde_json::from_slice(&raw).unwrap();
            assert!(body["error"]["message"].as_str().unwrap().contains(code));
        }
    }
}

#[tokio::test]
async fn responses_retry_failure_is_returned_without_another_retry() {
    for stream in [false, true] {
        let (app, mock) = test_app().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": {"code": "unsupported_api_for_model"},
            })))
            .expect(1)
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(ResponseTemplate::new(429).set_body_json(json!({
                "error": {"code": "rate_limit_exceeded"},
            })))
            .expect(1)
            .mount(&mock)
            .await;

        let (status, raw) = post_json(app, "/v1/chat/completions", &json!({
            "model": "future-responses-model",
            "messages": [{"role": "user", "content": "Hi"}],
            "stream": stream,
        })).await;
        let body: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(status, 502);
        let message = body["error"]["message"].as_str().unwrap();
        assert!(message.contains("HTTP 429"));
        assert!(message.contains("rate_limit_exceeded"));
    }
}

#[tokio::test]
async fn cors_headers_present() {
    let (app, _mock) = test_app().await;
    let resp = app
        .oneshot(Request::builder().uri("/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get("access-control-allow-origin").unwrap(),
        "*"
    );
}
