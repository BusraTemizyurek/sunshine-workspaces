//! Expected issues were captured from the contract's zod schemas.

use serde_json::{json, Value};

use super::*;

fn issues_of<T>(r: Result<T, Issues>) -> Value {
    let Err(e) = r else { panic!("expected issues") };
    serde_json::from_str(&e.message()).unwrap()
}

fn query(s: &str) -> Query {
    Query::parse(Some(s))
}

#[test]
fn coerces_query_numbers_like_js() {
    assert_eq!(js_number(""), 0.0);
    assert_eq!(js_number(" 7 "), 7.0);
    assert_eq!(js_number("0x10"), 16.0);
    assert_eq!(js_number("1e3"), 1000.0);
    assert!(js_number("abc").is_nan());
    assert!(js_number("inf").is_nan());
    assert_eq!(js_number("-Infinity"), f64::NEG_INFINITY);
    assert_eq!(list_query(&query("limit=%207%20")).unwrap().limit, 7);
    assert_eq!(list_query(&query("")).unwrap().limit, 100);
}

#[test]
fn reports_number_issues() {
    assert_eq!(
        issues_of(list_query(&query("limit=abc"))),
        json!([{"expected":"number","code":"invalid_type","received":"NaN","path":["limit"],"message":"Invalid input: expected number, received NaN"}])
    );
    assert_eq!(
        issues_of(list_query(&query("limit=1.5"))),
        json!([{"expected":"int","format":"safeint","code":"invalid_type","path":["limit"],"message":"Invalid input: expected int, received number"}])
    );
    assert_eq!(
        issues_of(list_query(&query("limit=1e20"))),
        json!([
            {"code":"too_big","maximum":9007199254740991_u64,"note":"Integers must be within the safe integer range.","origin":"int","inclusive":true,"path":["limit"],"message":"Too big: expected int to be <=9007199254740991"},
            {"origin":"number","code":"too_big","maximum":1000,"inclusive":true,"path":["limit"],"message":"Too big: expected number to be <=1000"}
        ])
    );
    assert_eq!(
        issues_of(list_query(&query("limit="))),
        json!([{"origin":"number","code":"too_small","minimum":1,"inclusive":true,"path":["limit"],"message":"Too small: expected number to be >=1"}])
    );
    assert_eq!(
        issues_of(session_query(&query("offset=Infinity"))),
        json!([{"expected":"number","code":"invalid_type","received":"Infinity","path":["offset"],"message":"Invalid input: expected number, received Infinity"}])
    );
}

#[test]
fn reports_workspace_list_query_issues_in_schema_order() {
    assert_eq!(
        issues_of(workspace_list_query(&query("label=a&state=x"))),
        json!([
            {"code":"invalid_value","values":["creating","ready","running","hibernating","hibernated","resuming","terminating","failed","terminated"],"path":["state"],"message":"Invalid option: expected one of \"creating\"|\"ready\"|\"running\"|\"hibernating\"|\"hibernated\"|\"resuming\"|\"terminating\"|\"failed\"|\"terminated\""},
            {"origin":"string","code":"invalid_format","format":"regex","pattern":"/^[^=]+=/","path":["label",0],"message":"Expected name=value"}
        ])
    );
    let q = workspace_list_query(&query("label=a%3Db&label=c=d&state=ready")).unwrap();
    assert_eq!(q.label, ["a=b", "c=d"]);
    assert_eq!(q.limit, 50);
}

#[test]
fn reports_workspace_body_issues() {
    assert_eq!(
        issues_of(workspace_body(&json!({"ttl": "x", "labels": {"a": 1}}))),
        json!([
            {"origin":"string","code":"invalid_format","format":"regex","pattern":"/^P(?!$)(\\d+D)?(T(?=\\d)(\\d+H)?(\\d+M)?(\\d+S)?)?$/","path":["ttl"],"message":"Expected an ISO 8601 duration"},
            {"expected":"string","code":"invalid_type","path":["labels","a"],"message":"Invalid input: expected string, received number"}
        ])
    );
    assert_eq!(
        issues_of(workspace_body(&json!([]))),
        json!([{"expected":"object","code":"invalid_type","path":[],"message":"Invalid input: expected object, received array"}])
    );
    assert_eq!(
        issues_of(workspace_body(&json!({"labels": []}))),
        json!([{"expected":"record","code":"invalid_type","path":["labels"],"message":"Invalid input: expected record, received array"}])
    );
    assert_eq!(
        create_workspace_body(&json!({"instructions": "hi"}))
            .unwrap()
            .instructions
            .as_deref(),
        Some("hi")
    );
    assert_eq!(
        workspace_body(&json!({"instructions": "hi"}))
            .unwrap()
            .instructions,
        None
    );
    let long = "x".repeat(100_001);
    assert_eq!(
        issues_of(create_workspace_body(
            &json!({"ttl": "x", "instructions": long})
        ))[1]["path"],
        json!(["instructions"])
    );
    for ok in ["P1D", "PT1H", "P1DT30M", "PT0S"] {
        assert!(is_duration(ok), "{ok}");
    }
    for bad in ["P", "PT", "P1DT", "1D", "P1H"] {
        assert!(!is_duration(bad), "{bad}");
    }
}

#[test]
fn reports_send_message_issues() {
    assert_eq!(
        issues_of(send_message(&json!({}))),
        json!([{"expected":"string","code":"invalid_type","path":["text"],"message":"Invalid input: expected string, received undefined"}])
    );
    assert_eq!(
        issues_of(send_message(&json!({"text": ""}))),
        json!([{"origin":"string","code":"too_small","minimum":1,"inclusive":true,"path":["text"],"message":"Too small: expected string to have >=1 characters"}])
    );
    assert_eq!(
        issues_of(send_message(&json!({"text": "x".repeat(100_001)}))),
        json!([{"origin":"string","code":"too_big","maximum":100000,"inclusive":true,"path":["text"],"message":"Too big: expected string to have <=100000 characters"}])
    );
    assert_eq!(
        send_message(&json!({"text": "a", "x": 1})).unwrap(),
        ("a".into(), None)
    );
    assert_eq!(
        send_message(&json!({"text": "a", "idempotencyKey": "delivery"})).unwrap(),
        ("a".into(), Some("delivery".into()))
    );
    for key in [json!(""), json!("x".repeat(257)), Value::Null, json!(1)] {
        assert!(send_message(&json!({"text": "a", "idempotencyKey": key})).is_err());
    }
}

#[test]
fn reports_message_result_issues_like_a_zod_union() {
    assert_eq!(
        issues_of(message_result(&json!({}))),
        json!([{"code":"invalid_union","errors":[
            [{"expected":"string","code":"invalid_type","path":["answer"],"message":"Invalid input: expected string, received undefined"}],
            [{"expected":"string","code":"invalid_type","path":["error"],"message":"Invalid input: expected string, received undefined"}]
        ],"path":[],"message":"Invalid input"}])
    );
    assert_eq!(
        issues_of(message_result(&json!({"answer": "a", "extra": 1}))),
        json!([{"code":"unrecognized_keys","keys":["extra"],"path":[],"message":"Unrecognized key: \"extra\""}])
    );
    assert_eq!(
        issues_of(message_result(&json!({"answer": 1}))),
        json!([{"code":"invalid_union","errors":[
            [{"expected":"string","code":"invalid_type","path":["answer"],"message":"Invalid input: expected string, received number"}],
            [
                {"expected":"string","code":"invalid_type","path":["error"],"message":"Invalid input: expected string, received undefined"},
                {"code":"unrecognized_keys","keys":["answer"],"path":[],"message":"Unrecognized key: \"answer\""}
            ]
        ],"path":[],"message":"Invalid input"}])
    );
    assert_eq!(
        issues_of(message_result(&json!({"answer": "a", "error": "b"}))),
        json!([{"code":"invalid_union","errors":[
            [{"code":"unrecognized_keys","keys":["error"],"path":[],"message":"Unrecognized key: \"error\""}],
            [{"code":"unrecognized_keys","keys":["answer"],"path":[],"message":"Unrecognized key: \"answer\""}]
        ],"path":[],"message":"Invalid input"}])
    );
}

#[test]
fn reports_session_events_issues() {
    assert_eq!(
        issues_of(session_events(&json!({}))),
        json!([
            {"expected":"number","code":"invalid_type","path":["offset"],"message":"Invalid input: expected number, received undefined"},
            {"expected":"array","code":"invalid_type","path":["lines"],"message":"Invalid input: expected array, received undefined"}
        ])
    );
    assert_eq!(
        issues_of(session_events(&json!({"offset": -1, "lines": [1]}))),
        json!([
            {"origin":"number","code":"too_small","minimum":0,"inclusive":true,"path":["offset"],"message":"Too small: expected number to be >=0"},
            {"expected":"string","code":"invalid_type","path":["lines",0],"message":"Invalid input: expected string, received number"}
        ])
    );
}

#[test]
fn formats_the_detail_as_json_stringify_with_two_spaces() {
    let msg = send_message(&json!({})).err().unwrap().message();
    assert_eq!(
        msg,
        "[\n  {\n    \"expected\": \"string\",\n    \"code\": \"invalid_type\",\n    \"path\": [\n      \"text\"\n    ],\n    \"message\": \"Invalid input: expected string, received undefined\"\n  }\n]"
    );
    let empty_path = workspace_body(&json!(null)).err().unwrap().message();
    assert!(empty_path.contains("\"path\": [],"), "{empty_path}");
}

#[test]
fn reports_init_result_and_output_issues() {
    assert_eq!(init_result(&json!({})).unwrap(), (None, None));
    assert_eq!(
        init_result(&json!({"error": "e", "logTail": "t"})).unwrap(),
        (Some("e".into()), Some("t".into()))
    );
    assert_eq!(
        issues_of(init_result(&json!({"error": ""}))),
        json!([{"origin":"string","code":"too_small","minimum":1,"inclusive":true,"path":["error"],"message":"Too small: expected string to have >=1 characters"}])
    );
    assert_eq!(
        issues_of(init_result(&json!({"error": 1, "logTail": null}))),
        json!([
            {"expected":"string","code":"invalid_type","path":["error"],"message":"Invalid input: expected string, received number"},
            {"expected":"string","code":"invalid_type","path":["logTail"],"message":"Invalid input: expected string, received null"}
        ])
    );
    assert_eq!(
        issues_of(init_result(&json!({"x": 1}))),
        json!([{"code":"unrecognized_keys","keys":["x"],"path":[],"message":"Unrecognized key: \"x\""}])
    );
    assert_eq!(
        issues_of(init_output(&json!({"text": 1}))),
        json!([{"expected":"string","code":"invalid_type","path":["text"],"message":"Invalid input: expected string, received number"}])
    );
    assert_eq!(init_output(&json!({"text": "a", "y": 1})).unwrap(), "a");
}
