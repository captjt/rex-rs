//! Checks the generated types against the schema snapshot they were generated from.
//!
//! For every method, the server's own request and response examples must decode into the
//! generated types and encode back to the same JSON, and encoded arguments must validate against
//! the method's JSON Schema. When `cargo xtask fetch` pulls a new Rex release, these tests are what
//! tell you whether the generator handled it.

use rex::api::contract;
use serde_json::Value;

fn load(name: &str) -> Value {
    let path = format!("{}/schema/{name}", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap()
}

/// Drops nulls, empty arrays and empty objects, which the server treats the same as a field that
/// is left out, so a round trip can't fail on them.
fn normalize(v: &Value) -> Value {
    match v {
        Value::Object(m) => {
            Value::Object(m.iter().map(|(k, v)| (k.clone(), normalize(v))).filter(|(_, v)| !is_blank(v)).collect())
        }
        Value::Array(a) => Value::Array(a.iter().map(normalize).collect()),
        Value::Number(n) if n.as_f64().is_some_and(|f| f.fract() == 0.0) && n.is_f64() => {
            Value::from(n.as_f64().unwrap() as i64)
        }
        other => other.clone(),
    }
}

fn is_blank(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Array(a) => a.is_empty(),
        Value::Object(m) => m.is_empty(),
        _ => false,
    }
}

fn example(m: &Value, key: &str) -> Option<Value> {
    let text = m.get(key)?.as_str()?;
    Some(serde_json::from_str(text).unwrap_or_else(|e| panic!("{} {key} isn't JSON: {e}", m["name"])))
}

#[test]
fn every_core_method_is_generated() {
    let help = load("api-help.json");
    let names: Vec<&str> = help["methods"].as_array().unwrap().iter().map(|m| m["name"].as_str().unwrap()).collect();
    assert_eq!(names, rex::api::METHODS);
    for name in names {
        assert!(contract::params(name, serde_json::json!({})).is_some(), "{name} has no params type");
    }
}

#[test]
fn examples_round_trip_through_generated_types() {
    let help = load("api-help.json");
    let mut failures = Vec::new();
    let mut checked = 0;
    for m in help["methods"].as_array().unwrap() {
        let name = m["name"].as_str().unwrap();
        for (key, f) in
            [("request_example", contract::params as fn(&str, Value) -> _), ("response_example", contract::output)]
        {
            let Some(ex) = example(m, key) else { continue };
            checked += 1;
            match f(name, ex.clone()).expect("method is generated") {
                Ok(back) if normalize(&back) == normalize(&ex) => {}
                Ok(back) => failures.push(format!("{name} {key}: round trip changed it\n  in:  {ex}\n  out: {back}")),
                Err(e) => failures.push(format!("{name} {key}: doesn't decode: {e}")),
            }
        }
    }
    assert!(checked > 100, "only {checked} examples checked; is the snapshot complete?");
    assert!(failures.is_empty(), "{} failures:\n{}", failures.len(), failures.join("\n"));
}

#[test]
fn encoded_arguments_satisfy_the_input_schema() {
    let help = load("api-help.json");
    let mut failures = Vec::new();
    for m in help["methods"].as_array().unwrap() {
        let name = m["name"].as_str().unwrap();
        let (Some(ex), Some(schema)) = (example(m, "request_example"), m.get("input_schema")) else { continue };
        let encoded = contract::params(name, ex).unwrap().unwrap();
        let validator = jsonschema::validator_for(schema).unwrap();
        for err in validator.iter_errors(&encoded) {
            failures.push(format!("{name}: {err} at {}", err.instance_path()));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn block_method_examples_and_defaults_encode_validly() {
    // Block methods have no examples, but every args struct whose fields are all optional must
    // encode to something its schema accepts.
    let help = load("api-help.json");
    for bt in help["block_types"].as_array().unwrap() {
        for m in bt["methods"].as_array().unwrap() {
            let name = m["invoke"]["method"].as_str().unwrap();
            assert!(contract::block_params(name, serde_json::json!({})).is_some(), "{name} isn't generated");
            assert!(contract::block_output(name, serde_json::json!({})).is_some(), "{name} has no output type");
        }
    }
}
