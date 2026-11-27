use super::*;
use crate::{
    database::Database,
    mode::stack::StackTarget,
    provider::{Provider, ProviderMeta},
    proxy::hyper_client::ProxyResponse,
};
use rusqlite::OptionalExtension;
use rust_decimal::Decimal;
use std::{sync::Arc, time::Duration};

const MODEL: &str = "tier-test-model";

fn buffered(content_type: &'static str, payload: String) -> ProxyResponse {
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        "content-type",
        axum::http::HeaderValue::from_static(content_type),
    );
    ProxyResponse::buffered(StatusCode::OK, headers, Bytes::from(payload))
}

#[tokio::test]
async fn requested_service_tier_follows_client_through_response_paths() {
    let state = ProxyState::for_test(Arc::new(Database::memory().unwrap()));
    state.db.conn.lock().unwrap().execute(
        "INSERT INTO model_pricing (model_id, display_name, input_cost_per_million, output_cost_per_million)
         VALUES (?1, ?1, '2', '0')", [MODEL],
    ).unwrap();

    for (index, (app, app_name, format, stream, selected, expected)) in [
        (AppType::Codex, "codex", "native", false, None, None),
        (
            AppType::Codex,
            "codex",
            "native-429",
            false,
            Some(json!("priority")),
            Some("fast"),
        ),
        (
            AppType::Codex,
            "codex",
            "native",
            false,
            Some(json!(7)),
            None,
        ),
        (
            AppType::Codex,
            "codex",
            "chat",
            false,
            Some(json!("priority")),
            Some("fast"),
        ),
        (
            AppType::Codex,
            "codex",
            "chat",
            true,
            Some(json!("standard")),
            Some("default"),
        ),
        (
            AppType::Codex,
            "codex",
            "messages",
            false,
            Some(json!("fast")),
            Some("fast"),
        ),
        (
            AppType::Codex,
            "codex",
            "messages",
            true,
            Some(json!("priority")),
            Some("fast"),
        ),
        (
            AppType::Codex,
            "codex",
            "xai",
            false,
            Some(json!("priority")),
            Some("fast"),
        ),
        (
            AppType::GrokBuild,
            "grokbuild",
            "native",
            false,
            Some(json!("priority")),
            None,
        ),
        (
            AppType::Claude,
            "claude",
            "claude",
            false,
            Some(json!("fast")),
            None,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("tier-case-{index}");
        let mut request =
            json!({"model": MODEL, "stream": stream, "metadata": {"service_tier": "fast"}});
        if let Some(selected) = selected {
            request["service_tier"] = selected;
        }
        let mut provider = Provider::with_id(
            id.clone(),
            id.clone(),
            json!({"service_tier": "fast"}),
            None,
        );
        provider.meta = Some(ProviderMeta {
            billing_multiplier: Some("1.25".into()),
            ..Default::default()
        });
        let ctx = RequestContext::new(
            &state,
            &request,
            &axum::http::HeaderMap::new(),
            app,
            app_name,
            app_name,
            Some(StackTarget {
                provider,
                upstream_model: MODEL.into(),
                original_model: MODEL.into(),
            }),
        )
        .await
        .unwrap();
        assert_eq!(ctx.requested_service_tier, expected, "{id}");

        // Make the upstream tier contradict the request on every path.
        let served = if expected == Some("fast") {
            "default"
        } else {
            "priority"
        };
        let mut upstream = json!({"id": id, "model": MODEL, "service_tier": served,
            "usage": {"input_tokens": 1_000_000, "output_tokens": 2}});
        let response = match format {
            "native-429" => process_response(
                ProxyResponse::buffered(StatusCode::TOO_MANY_REQUESTS, Default::default(), Bytes::from(upstream.to_string())),
                &ctx, &state, &CODEX_PARSER_CONFIG, false, None,
            ).await,
            "chat" => {
                upstream["usage"] = json!({"prompt_tokens": 1_000_000, "completion_tokens": 2});
                let response = if stream {
                    upstream["choices"] = json!([{"index":0, "delta":{"content":"ok"}, "finish_reason":"stop"}]);
                    buffered("text/event-stream", format!("data: {upstream}\n\ndata: [DONE]\n\n"))
                } else {
                    upstream["choices"] = json!([{"index":0, "message":{"role":"assistant","content":"ok"}, "finish_reason":"stop"}]);
                    buffered("application/json", upstream.to_string())
                };
                handle_codex_chat_to_responses_transform(response, &ctx, &state, stream, None, Default::default()).await
            }
            "messages" => {
                upstream["type"] = json!("message");
                upstream["role"] = json!("assistant");
                upstream["content"] = json!([{"type":"text","text":"ok"}]);
                upstream["stop_reason"] = json!("end_turn");
                handle_codex_anthropic_to_responses_transform(
                    buffered("application/json", upstream.to_string()), &ctx, &state, stream, None, Default::default(),
                ).await
            }
            "xai" => handle_codex_xai_native_responses_rewrite(
                buffered("application/json", upstream.to_string()), &ctx, &state, None, stream, Default::default(),
            ).await,
            _ => process_response(buffered("application/json", upstream.to_string()), &ctx, &state,
                if format == "claude" { &CLAUDE_PARSER_CONFIG } else { &CODEX_PARSER_CONFIG }, stream, None).await,
        }.unwrap();
        if format == "native-429" {
            assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        }
        axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();

        let (tier, multiplier, total, streaming) =
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    let row = state.db.conn.lock().unwrap().query_row(
                    "SELECT requested_service_tier, cost_multiplier, total_cost_usd, is_streaming
                     FROM proxy_request_logs WHERE provider_id = ?1", [&id],
                    |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?, r.get::<_, bool>(3)?)),
                ).optional().unwrap();
                    if let Some(row) = row {
                        break row;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("missing usage row for {id} ({format})"));
        assert_eq!(tier.as_deref(), expected, "{id}");
        let expected_multiplier = if expected == Some("fast") {
            Decimal::new(25, 1)
        } else {
            Decimal::new(125, 2)
        };
        assert_eq!(
            multiplier.parse::<Decimal>().unwrap(),
            expected_multiplier,
            "{id}"
        );
        assert_eq!(
            total.parse::<Decimal>().unwrap(),
            Decimal::from(2) * expected_multiplier,
            "{id}"
        );
        assert_eq!(streaming, stream, "{id}");
    }
}
