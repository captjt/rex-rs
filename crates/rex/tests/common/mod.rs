#![allow(dead_code)]

use rex::testing::MockServer;
use serde_json::Value;

/// Checks every request the mock server received against the method's input schema from the
/// snapshot, so tests also prove the client sends what the server accepts.
pub fn assert_requests_valid(server: &MockServer) {
    let help: Value = serde_json::from_str(include_str!("../../schema/api-help.json")).unwrap();
    let mut schemas = std::collections::HashMap::new();
    for m in help["methods"].as_array().unwrap() {
        schemas.insert(m["name"].as_str().unwrap().to_owned(), m["input_schema"].clone());
    }
    for bt in help["block_types"].as_array().unwrap() {
        for m in bt["methods"].as_array().unwrap() {
            // Block methods wrap their own arguments.
            let wrapped = serde_json::json!({
                "type": "object",
                "properties": {"session_id": {"type": "string"}, "block_id": {"type": "string"}, "args": m["args_schema"]},
                "required": ["session_id", "block_id"],
                "additionalProperties": false
            });
            schemas.insert(m["invoke"]["method"].as_str().unwrap().to_owned(), wrapped);
        }
    }
    for r in server.requests() {
        let Some(schema) = schemas.get(&r.method).filter(|s| !s.is_null()) else { continue };
        let payload = if r.payload.is_null() { serde_json::json!({}) } else { r.payload.clone() };
        let v = jsonschema::validator_for(schema).unwrap();
        let errors: Vec<String> = v.iter_errors(&payload).map(|e| format!("{e} at {}", e.instance_path())).collect();
        assert!(errors.is_empty(), "{} sent invalid arguments {payload}: {errors:?}", r.method);
    }
}

pub fn version_result() -> Value {
    serde_json::json!({
        "rex_version": "test", "platform": "test", "commit": "c", "built_at": "now", "dirty": false,
        "api_revision": rex::api::API_REVISION
    })
}
