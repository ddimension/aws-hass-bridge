//! Conversion between plain JSON and DynamoDB attribute values (S, N, BOOL, NULL, M, L).

use crate::Error;
use serde_json::{Map, Number, Value, json};

/// JSON value to DynamoDB attribute value.
pub fn to_attr(v: &Value) -> Value {
    match v {
        Value::Null => json!({"NULL": true}),
        Value::Bool(b) => json!({"BOOL": b}),
        Value::Number(n) => json!({"N": n.to_string()}),
        Value::String(s) => json!({"S": s}),
        Value::Array(a) => json!({"L": a.iter().map(to_attr).collect::<Vec<_>>()}),
        Value::Object(o) => json!({"M": to_attr_map(o)}),
    }
}

/// JSON object to a DynamoDB item (map of attribute values).
pub fn to_attr_map(o: &Map<String, Value>) -> Value {
    Value::Object(o.iter().map(|(k, v)| (k.clone(), to_attr(v))).collect())
}

/// DynamoDB attribute value to JSON.
pub fn from_attr(a: &Value) -> Result<Value, Error> {
    let o = a
        .as_object()
        .filter(|o| o.len() == 1)
        .ok_or_else(|| Error::new("malformed DynamoDB attribute"))?;
    let (t, v) = o
        .iter()
        .next()
        .ok_or_else(|| Error::new("empty attribute"))?;
    match (t.as_str(), v) {
        ("NULL", _) => Ok(Value::Null),
        ("BOOL", Value::Bool(b)) => Ok(Value::Bool(*b)),
        ("S", Value::String(s)) => Ok(Value::String(s.clone())),
        ("N", Value::String(s)) => parse_number(s),
        ("L", Value::Array(l)) => Ok(Value::Array(
            l.iter().map(from_attr).collect::<Result<_, _>>()?,
        )),
        ("M", Value::Object(m)) => from_item(m),
        _ => Err(Error::new(format!(
            "unsupported DynamoDB attribute type {t}"
        ))),
    }
}

/// DynamoDB item (map of attribute values) to a JSON object.
pub fn from_item(m: &Map<String, Value>) -> Result<Value, Error> {
    let mut out = Map::new();
    for (k, v) in m {
        out.insert(k.clone(), from_attr(v)?);
    }
    Ok(Value::Object(out))
}

fn parse_number(s: &str) -> Result<Value, Error> {
    if let Ok(i) = s.parse::<i64>() {
        return Ok(Value::Number(i.into()));
    }
    if let Ok(u) = s.parse::<u64>() {
        return Ok(Value::Number(u.into()));
    }
    s.parse::<f64>()
        .ok()
        .and_then(Number::from_f64)
        .map(Value::Number)
        .ok_or_else(|| Error::new("invalid DynamoDB number"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scalar_encoding() {
        assert_eq!(to_attr(&json!("x")), json!({"S":"x"}));
        assert_eq!(to_attr(&json!(42)), json!({"N":"42"}));
        assert_eq!(to_attr(&json!(1.5)), json!({"N":"1.5"}));
        assert_eq!(to_attr(&json!(true)), json!({"BOOL":true}));
        assert_eq!(to_attr(&json!(null)), json!({"NULL":true}));
        assert_eq!(
            to_attr(&json!({"a":[1,"b"]})),
            json!({"M":{"a":{"L":[{"N":"1"},{"S":"b"}]}}})
        );
    }

    #[test]
    fn round_trip() {
        let v = json!({
            "pk":"state#light#a","ts":1765300000000u64,"neg":-3,"f":21.5,"empty":"",
            "report":{"context":{"properties":[{"name":"powerState","value":"ON"},{"x":null,"y":false}]},
            "list":[],"obj":{}}
        });
        let enc = to_attr(&v);
        assert_eq!(from_attr(&enc).unwrap(), v);
        let item = to_attr_map(v.as_object().unwrap());
        assert_eq!(from_item(item.as_object().unwrap()).unwrap(), v);
    }

    #[test]
    fn iot_rule_items_decode() {
        // dynamodbv2 stores numbers as N, nested objects as M
        let item = json!({"pk":{"S":"hb"},"ts":{"N":"1765300000123"},"v":{"N":"1"},
            "n":{"N":"1E+2"},"o":{"M":{"k":{"BOOL":true}}}});
        let v = from_item(item.as_object().unwrap()).unwrap();
        assert_eq!(v["ts"], json!(1765300000123u64));
        assert_eq!(v["v"], json!(1));
        assert_eq!(v["n"].as_f64(), Some(100.0));
        assert_eq!(v["o"]["k"], json!(true));
    }

    #[test]
    fn rejects_unsupported() {
        assert!(from_attr(&json!({"SS":["a"]})).is_err());
        assert!(from_attr(&json!({"S":1})).is_err());
        assert!(from_attr(&json!("x")).is_err());
        assert!(from_attr(&json!({"N":"abc"})).is_err());
    }
}
