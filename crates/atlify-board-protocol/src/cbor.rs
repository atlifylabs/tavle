use ciborium::Value;
use serde::Serialize;

/// Encode any serializable value into deterministic canonical CBOR per RFC 8949 Section 4.2.
/// Map keys are sorted by encoded byte length first, then lexicographically (RFC 8949 4.2.1).
pub fn canonical_cbor_bytes<T: Serialize>(value: &T) -> Result<Vec<u8>, String> {
    let val = Value::serialized(value).map_err(|e| format!("cbor value conversion failed: {e}"))?;
    let canonical = canonicalize_value(val)?;
    let mut out = Vec::new();
    ciborium::into_writer(&canonical, &mut out)
        .map_err(|e| format!("cbor encoding failed: {e}"))?;
    Ok(out)
}

fn canonicalize_value(val: Value) -> Result<Value, String> {
    match val {
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(canonicalize_value(item)?);
            }
            Ok(Value::Array(out))
        }
        Value::Map(entries) => {
            let mut encoded_entries: Vec<(Vec<u8>, Value, Value)> =
                Vec::with_capacity(entries.len());
            for (k, v) in entries {
                let ck = canonicalize_value(k)?;
                let cv = canonicalize_value(v)?;
                let mut k_bytes = Vec::new();
                ciborium::into_writer(&ck, &mut k_bytes)
                    .map_err(|e| format!("cbor key encode failed: {e}"))?;
                encoded_entries.push((k_bytes, ck, cv));
            }
            // RFC 8949 Section 4.2.1 deterministic map key sorting: length first, then bytewise lex.
            encoded_entries.sort_by(|a, b| a.0.len().cmp(&b.0.len()).then_with(|| a.0.cmp(&b.0)));
            let sorted = encoded_entries
                .into_iter()
                .map(|(_, k, v)| (k, v))
                .collect();
            Ok(Value::Map(sorted))
        }
        Value::Tag(tag, inner) => Ok(Value::Tag(tag, Box::new(canonicalize_value(*inner)?))),
        other => Ok(other),
    }
}
