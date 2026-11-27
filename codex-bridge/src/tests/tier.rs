use super::*;
use serde_json::json;

fn rpc(state: &mut BridgeState, id: u32, method: &str, params: Value) {
    state.observe_client_message(&json!({"id": id, "method": method, "params": params}));
}

fn ack(state: &mut BridgeState, id: u32, result: Value) -> Vec<BridgeRecord> {
    state.server_records(&json!({"id": id, "result": result}))
}

fn turn(state: &mut BridgeState, thread: &str, id: &str, mut params: Value) {
    params["threadId"] = json!(thread);
    rpc(state, 20, "turn/start", params);
    assert!(ack(state, 20, json!({"turn":{"id":id}})).is_empty());
}

fn sample(state: &mut BridgeState, thread: &str, id: &str, seq: u64) -> Value {
    let mut msg = usage(seq * 1000, 80, 40);
    msg["params"]["threadId"] = json!(thread);
    msg["params"]["turnId"] = json!(id);
    let record = state.observe_server_message(&msg).unwrap();
    serde_json::to_value(record).unwrap()
}

fn tier(record: &Value) -> Option<&str> {
    record
        .get("requestedServiceTier")
        .map(|v| v.as_str().unwrap())
}

#[test]
fn persistent_and_one_turn_overrides_have_different_null_semantics() {
    let mut s = BridgeState::default();
    fork_side_thread(&mut s);
    let cases = [
        (
            "a",
            json!({"serviceTier":"priority", "serviceTierForTurn":"standard"}),
            Some("default"),
        ),
        ("b", json!({"serviceTierForTurn":null}), Some("fast")),
        (
            "c",
            json!({"serviceTier":null, "serviceTierForTurn":"fast"}),
            Some("fast"),
        ),
        ("d", json!({}), None),
        ("e", json!({"serviceTier":" default "}), Some("default")),
        (
            "f",
            json!({"serviceTierForTurn":"unrecognized-private-value"}),
            None,
        ),
        ("g", json!({}), Some("default")),
        ("h", json!({"serviceTier":null}), None),
        ("i", json!({"serviceTier":"ultrafast"}), Some("ultrafast")),
        ("j", json!({"serviceTier":"PRIORITY"}), None),
    ];
    for (id, params, expected) in cases {
        turn(&mut s, "side", id, params);
        let record = sample(&mut s, "side", id, 1);
        assert_eq!(tier(&record), expected, "{id}");
        assert!(!record.to_string().contains("unrecognized-private-value"));
    }
}

#[test]
fn fork_settings_belong_to_the_result_thread_and_resume_prefers_the_confirmed_setting() {
    let mut s = BridgeState::default();
    fork_side_thread(&mut s);
    turn(
        &mut s,
        "side",
        "shared-id",
        json!({"serviceTier":"priority"}),
    );
    rpc(
        &mut s,
        21,
        "thread/fork",
        json!({"threadId":"side","ephemeral":true}),
    );
    ack(
        &mut s,
        21,
        json!({"thread":{"id":"child","ephemeral":true}}),
    );
    // A fork with no tier is not evidence that the parent tier was selected.
    turn(&mut s, "child", "shared-id", json!({}));
    assert_eq!(tier(&sample(&mut s, "child", "shared-id", 1)), None);
    assert_eq!(tier(&sample(&mut s, "side", "shared-id", 1)), Some("fast"));

    rpc(
        &mut s,
        22,
        "thread/fork",
        json!({
            "threadId":"side", "ephemeral":true, "config":{"service_tier":"standard"}
        }),
    );
    ack(
        &mut s,
        22,
        json!({"thread":{"id":"configured","ephemeral":true}}),
    );
    turn(&mut s, "configured", "c1", json!({}));
    assert_eq!(
        tier(&sample(&mut s, "configured", "c1", 1)),
        Some("default")
    );

    rpc(
        &mut s,
        23,
        "thread/resume",
        json!({"threadId":"configured","serviceTier":"fast"}),
    );
    ack(
        &mut s,
        23,
        json!({"thread":{"id":"configured","ephemeral":true},"serviceTier":null}),
    );
    turn(&mut s, "configured", "c2", json!({}));
    assert_eq!(tier(&sample(&mut s, "configured", "c2", 1)), None);
    assert_eq!(
        tier(&sample(&mut s, "configured", "c1", 2)),
        Some("default")
    );
}

#[test]
fn only_thread_scoped_settings_apply_to_future_locally_matched_starts() {
    let mut s = BridgeState::default();
    fork_side_thread(&mut s);
    let settings = |v| {
        json!({"method":"thread/settings/updated","params":{
            "threadId":"side","threadSettings":v
        }})
    };
    s.server_records(&settings(json!({"serviceTier":"fast"})));
    rpc(&mut s, 30, "turn/start", json!({"threadId":"side"}));
    s.server_records(
        &json!({"method":"turn/started","params":{"threadId":"side","turn":{"id":"frozen"}}}),
    );
    s.server_records(&settings(json!({"serviceTier":"default"})));
    ack(&mut s, 30, json!({"turn":{"id":"frozen"}}));
    rpc(
        &mut s,
        31,
        "thread/settings/update",
        json!({"threadId":"side","serviceTier":"priority"}),
    );
    s.server_records(&json!({"id":31,"error":{"code":-1}}));
    s.server_records(&settings(json!({"model":"another-model"})));
    turn(&mut s, "side", "later", json!({}));
    assert_eq!(tier(&sample(&mut s, "side", "frozen", 1)), Some("fast"));
    assert_eq!(tier(&sample(&mut s, "side", "later", 1)), Some("default"));

    rpc(
        &mut s,
        32,
        "thread/settings/update",
        json!({"threadId":"side","serviceTier":"fast"}),
    );
    turn(&mut s, "side", "racing", json!({}));
    assert_eq!(tier(&sample(&mut s, "side", "racing", 1)), None);
    ack(&mut s, 32, json!({}));
    turn(&mut s, "side", "accepted", json!({}));
    assert_eq!(tier(&sample(&mut s, "side", "accepted", 1)), Some("fast"));
    s.server_records(&settings(json!({"serviceTier":null})));
    turn(&mut s, "side", "cleared", json!({}));
    assert_eq!(tier(&sample(&mut s, "side", "cleared", 1)), None);
}

#[test]
fn an_inherited_tier_must_still_be_known_when_the_turn_starts() {
    let mut s = BridgeState::default();
    fork_side_thread(&mut s);
    turn(&mut s, "side", "first", json!({"serviceTier":"priority"}));
    rpc(&mut s, 35, "turn/start", json!({"threadId":"side"}));
    for selected in ["default", "priority"] {
        s.server_records(&json!({"method":"thread/settings/updated","params":{
            "threadId":"side","threadSettings":{"serviceTier":selected}}}));
    }
    ack(&mut s, 35, json!({"turn":{"id":"racing"}}));
    assert_eq!(tier(&sample(&mut s, "side", "racing", 1)), None);
    rpc(
        &mut s,
        36,
        "thread/settings/update",
        json!({"threadId":"side","serviceTier":"default"}),
    );
    rpc(
        &mut s,
        37,
        "thread/settings/update",
        json!({"threadId":"side","serviceTier":"fast"}),
    );
    ack(&mut s, 37, json!({}));
    ack(&mut s, 36, json!({}));
    turn(&mut s, "side", "after-both-replies", json!({}));
    assert_eq!(tier(&sample(&mut s, "side", "after-both-replies", 1)), None);
}

#[test]
fn late_correlated_replies_enrich_exact_event_ids_without_retaining_text() {
    let mut s = BridgeState::default();
    fork_side_thread(&mut s);
    for (id, speed) in [(40, "fast"), (41, "standard")] {
        rpc(
            &mut s,
            id,
            "turn/start",
            json!({"threadId":"side","serviceTierForTurn":speed,
            "input":[{"type":"text","text":"private prompt"}]}),
        );
    }
    for t in ["a", "b"] {
        s.server_records(
            &json!({"method":"turn/started","params":{"threadId":"side","turn":{"id":t}}}),
        );
    }
    let a1 = sample(&mut s, "side", "a", 1);
    let a2 = sample(&mut s, "side", "a", 2);
    let b = sample(&mut s, "side", "b", 1);
    assert!([&a1, &a2, &b].into_iter().all(|r| tier(r).is_none()));
    // A server request can reuse a client RPC ID. It is not its response.
    s.server_records(
        &json!({"id":40,"method":"item/commandExecution/requestApproval","params":{}}),
    );
    for (id, t, originals, expected) in [
        (41, "b", vec![b], "default"),
        (40, "a", vec![a1, a2], "fast"),
    ] {
        let records = ack(&mut s, id, json!({"turn":{"id":t}}));
        assert_eq!(records.len(), originals.len());
        for (record, mut original) in records.into_iter().zip(originals) {
            original["requestedServiceTier"] = json!(expected);
            assert_eq!(serde_json::to_value(record).unwrap(), original);
            assert!(!original.to_string().contains("private prompt"));
        }
    }
    // A notification replay or steering an existing turn does not replace its one-shot choice.
    s.server_records(
        &json!({"method":"turn/started","params":{"threadId":"side","turn":{"id":"a"}}}),
    );
    turn(
        &mut s,
        "side",
        "a",
        json!({"serviceTierForTurn":"default","toolOutput":{"name":"t","output":"private"}}),
    );
    assert_eq!(tier(&sample(&mut s, "side", "a", 3)), Some("fast"));
}

#[test]
fn a_queued_tool_result_cannot_claim_an_unconfirmed_turn() {
    let mut s = BridgeState::default();
    fork_side_thread(&mut s);
    rpc(
        &mut s,
        45,
        "turn/start",
        json!({"threadId":"side","input":[],"serviceTier":"default"}),
    );
    rpc(
        &mut s,
        46,
        "turn/start",
        json!({"threadId":"side","input":[],
        "toolOutput":{"name":"tool","output":"private"},"serviceTierForTurn":"fast"}),
    );
    s.server_records(
        &json!({"method":"turn/started","params":{"threadId":"side","turn":{"id":"a"}}}),
    );
    assert!(ack(&mut s, 46, json!({"turn":{"id":"a"}})).is_empty());
    assert_eq!(tier(&sample(&mut s, "side", "a", 1)), None);
    let records = ack(&mut s, 45, json!({"turn":{"id":"a"}}));
    assert_eq!(records.len(), 1);
    assert_eq!(
        tier(&serde_json::to_value(&records[0]).unwrap()),
        Some("default")
    );
}

#[test]
fn tool_output_on_an_unseen_running_turn_is_not_a_new_fast_request() {
    let mut s = BridgeState::default();
    fork_side_thread(&mut s);
    let output = json!({"threadId":"side","input":[],"toolOutput":{"name":"tool","output":"private"},"serviceTierForTurn":"fast"});
    turn(&mut s, "side", "already-running", output.clone());
    assert_eq!(tier(&sample(&mut s, "side", "already-running", 1)), None);
    rpc(&mut s, 47, "turn/start", output);
    s.server_records(
        &json!({"method":"turn/started","params":{"threadId":"side","turn":{"id":"delayed"}}}),
    );
    assert_eq!(tier(&sample(&mut s, "side", "delayed", 1)), None);
    assert!(ack(&mut s, 47, json!({"turn":{"id":"delayed"}})).is_empty());
    assert_eq!(tier(&sample(&mut s, "side", "delayed", 2)), None);
}

#[test]
fn a_turn_start_reply_cannot_undo_an_applied_clear_for_that_turn() {
    let mut s = BridgeState::default();
    fork_side_thread(&mut s);
    rpc(
        &mut s,
        48,
        "turn/start",
        json!({"threadId":"side","serviceTierForTurn":"fast"}),
    );
    rpc(
        &mut s,
        49,
        "turn/settings/update",
        json!({"threadId":"side","turnId":"turn-1","serviceTier":null}),
    );
    ack(&mut s, 49, json!({"status":"applied"}));
    // The update by itself does not admit replayed or inherited usage.
    assert!(s.server_records(&usage(1000, 80, 40)).is_empty());
    ack(&mut s, 48, json!({"turn":{"id":"turn-1"}}));
    assert_eq!(tier(&sample(&mut s, "side", "turn-1", 2)), None);
    assert_eq!(tier(&sample(&mut s, "side", "turn-1", 3)), None);
}

#[test]
fn reversed_live_update_replies_cannot_charge_a_default_sample_as_fast() {
    let mut s = BridgeState::default();
    fork_side_thread(&mut s);
    turn(&mut s, "side", "a", json!({"serviceTier":"fast"}));
    for (id, selected) in [(55, "default"), (56, "fast")] {
        rpc(
            &mut s,
            id,
            "turn/settings/update",
            json!({"threadId":"side","turnId":"a","serviceTier":selected}),
        );
    }
    ack(&mut s, 56, json!({"status":"applied"}));
    ack(&mut s, 55, json!({"status":"applied"}));
    for seq in [1, 2] {
        assert_eq!(tier(&sample(&mut s, "side", "a", seq)), None);
    }
}

#[test]
fn applied_live_changes_do_not_reprice_a_captured_step_or_future_turns() {
    let mut s = BridgeState::default();
    fork_side_thread(&mut s);
    turn(&mut s, "side", "a", json!({"serviceTier":"default"}));
    let update = |v: Value| json!({"threadId":"side","turnId":"a","serviceTier":v});
    rpc(&mut s, 51, "turn/settings/update", update(json!("fast")));
    ack(&mut s, 51, json!({"status":"targetUnavailable"}));
    assert_eq!(tier(&sample(&mut s, "side", "a", 1)), Some("default"));
    rpc(
        &mut s,
        52,
        "turn/settings/update",
        update(json!("priority")),
    );
    ack(&mut s, 52, json!({"status":"applied"}));
    let mut replay = usage(1000, 80, 62);
    replay["params"]["turnId"] = json!("a");
    let enriched = serde_json::to_value(s.observe_server_message(&replay).unwrap()).unwrap();
    assert_eq!(tier(&enriched), Some("default"));
    assert_eq!(tier(&sample(&mut s, "side", "a", 2)), None);
    assert_eq!(tier(&sample(&mut s, "side", "a", 3)), Some("fast"));
    rpc(&mut s, 53, "turn/settings/update", update(Value::Null));
    ack(&mut s, 53, json!({"status":"applied"}));
    assert_eq!(tier(&sample(&mut s, "side", "a", 4)), None);
    turn(&mut s, "side", "b", json!({}));
    assert_eq!(tier(&sample(&mut s, "side", "b", 1)), Some("default"));
}

#[test]
fn unscoped_config_payloads_and_other_clients_do_not_prove_a_request_tier() {
    let mut s = BridgeState::default();
    fork_side_thread(&mut s);
    rpc(&mut s, 60, "config/read", json!({"cwd":"somewhere"}));
    ack(&mut s, 60, json!({"config":{"service_tier":"priority"}}));
    rpc(
        &mut s,
        61,
        "config/value/write",
        json!({"keyPath":"service_tier","value":"priority"}),
    );
    ack(&mut s, 61, json!({}));
    turn(
        &mut s,
        "side",
        "ordinary",
        json!({"input":[{"text":"serviceTier: fast"}],
        "outputSchema":{"serviceTier":"priority"},"parentTurnId":"fast"}),
    );
    assert_eq!(tier(&sample(&mut s, "side", "ordinary", 1)), None);
    turn(&mut s, "side", "local", json!({"serviceTier":"priority"}));
    s.server_records(
        &json!({"method":"turn/started","params":{"threadId":"side","turn":{"id":"other"}}}),
    );
    assert_eq!(tier(&sample(&mut s, "side", "other", 1)), None);
}

#[test]
fn closed_threads_and_stale_settings_replies_do_not_reintroduce_fast() {
    let mut s = BridgeState::default();
    fork_side_thread(&mut s);
    rpc(
        &mut s,
        71,
        "thread/settings/update",
        json!({"threadId":"side","serviceTier":"fast"}),
    );
    s.server_records(&json!({"method":"thread/settings/updated","params":{
        "threadId":"side","threadSettings":{"serviceTier":null}
    }}));
    ack(&mut s, 71, json!({}));
    turn(&mut s, "side", "a", json!({}));
    assert_eq!(tier(&sample(&mut s, "side", "a", 1)), None);
    rpc(
        &mut s,
        72,
        "turn/start",
        json!({"threadId":"side","serviceTier":"priority"}),
    );
    s.server_records(&json!({"method":"thread/closed","params":{"threadId":"side"}}));
    ack(&mut s, 72, json!({"turn":{"id":"a"}}));
    fork_side_thread(&mut s);
    turn(&mut s, "side", "a", json!({}));
    assert_eq!(tier(&sample(&mut s, "side", "a", 1)), None);
}

#[test]
fn stdio_forwards_bytes_but_persists_only_whitelisted_metadata() {
    let state = Arc::new(Mutex::new(BridgeState::default()));
    let input = concat!(
        r#"{"method":"thread/start","id":1,"params":{"ephemeral":true}}"#,
        "\r\n",
        r#"{"method":"turn/start","id":2,"params":{"threadId":"side","serviceTierForTurn":"priority","input":[{"type":"text","text":"private question"}]}}"#,
        "\n"
    );
    let mut forwarded = Vec::new();
    forward_client_input(input.as_bytes(), &mut forwarded, Arc::clone(&state)).unwrap();
    assert_eq!(&forwarded, input.as_bytes());
    let output = format!(
        "{}\r\n{}\n{}\n{}\n",
        json!({"id":1,"result":{"thread":{"id":"side","ephemeral":true},"serviceTier":"default"}}),
        json!({"id":2,"result":{"turn":{"id":"turn-1"}}}),
        json!({"method":"item/agentMessage/delta","params":{
            "threadId":"side","turnId":"turn-1","itemId":"m","delta":"private answer"}}),
        usage(6000, 80, 40)
    );
    forwarded.clear();
    let mut records = Vec::new();
    forward_server_output(output.as_bytes(), &mut forwarded, state, |r| {
        records.push(serde_json::to_value(r).unwrap());
        Ok(())
    })
    .unwrap();
    assert_eq!(&forwarded, output.as_bytes());
    assert_eq!(records.len(), 1);
    assert_eq!(tier(&records[0]), Some("fast"));
    assert!(!records[0].to_string().contains("private"));
}
