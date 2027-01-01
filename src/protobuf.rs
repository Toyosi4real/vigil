//! Reads the protobuf encoding of an OTLP trace export, which is what most OpenTelemetry SDKs send unless told
//! otherwise, and some send only. It is turned into the JSON encoding of the same message, so that there is one
//! reading of spans, in `otlp.rs`, whichever way they arrived.
//!
//! Only the fields Vigil uses are picked out, by their numbers in opentelemetry-proto. The rest are skipped, as
//! protobuf means them to be.

use serde_json::{json, Map, Value};

/// How deep attribute values may nest. Real ones go a few levels; without a limit a small request could exhaust the stack.
const DEEPEST: usize = 64;

/// One field's value, as far as the wire format tells.
enum Field<'a> {
    Number(u64),
    Bytes(&'a [u8]),
}

impl<'a> Field<'a> {
    fn bytes(self) -> Result<&'a [u8], String> {
        match self {
            Field::Bytes(bytes) => Ok(bytes),
            Field::Number(_) => Err("a field holds a number where a message was expected".into()),
        }
    }
    fn number(self) -> Result<u64, String> {
        match self {
            Field::Number(number) => Ok(number),
            Field::Bytes(_) => Err("a field holds a message where a number was expected".into()),
        }
    }
    fn text(self) -> Result<Value, String> {
        Ok(Value::String(String::from_utf8_lossy(self.bytes()?).into_owned()))
    }
    fn hex(self) -> Result<Value, String> {
        Ok(Value::String(crate::keys::hex(self.bytes()?)))
    }
    /// A 64-bit number the way OTLP's JSON writes one: in digits, as a string.
    fn digits(self) -> Result<Value, String> {
        Ok(Value::String(self.number()?.to_string()))
    }
}

fn cut_short() -> String {
    "the message ends in the middle of a field".into()
}

fn varint(bytes: &mut &[u8]) -> Result<u64, String> {
    let mut out = 0u64;
    for index in 0..10 {
        let (first, rest) = bytes.split_first().ok_or_else(cut_short)?;
        *bytes = rest;
        out |= ((first & 0x7f) as u64) << (7 * index);
        if first & 0x80 == 0 {
            return Ok(out);
        }
    }
    Err("a number is longer than 64 bits".into())
}

fn split<'a>(bytes: &mut &'a [u8], count: u64) -> Result<&'a [u8], String> {
    let count = usize::try_from(count).ok().filter(|count| *count <= bytes.len()).ok_or_else(cut_short)?;
    let (head, rest) = bytes.split_at(count);
    *bytes = rest;
    Ok(head)
}

/// Hands each field of a message to `each`, with its number, in the order they were written.
fn fields<'a>(mut bytes: &'a [u8], mut each: impl FnMut(u64, Field<'a>) -> Result<(), String>) -> Result<(), String> {
    while !bytes.is_empty() {
        let tag = varint(&mut bytes)?;
        let field = match tag & 7 {
            0 => Field::Number(varint(&mut bytes)?),
            1 => Field::Number(u64::from_le_bytes(split(&mut bytes, 8)?.try_into().unwrap())),
            2 => {
                let length = varint(&mut bytes)?;
                Field::Bytes(split(&mut bytes, length)?)
            }
            5 => Field::Number(u32::from_le_bytes(split(&mut bytes, 4)?.try_into().unwrap()) as u64),
            other => return Err(format!("there is no field type {other}")),
        };
        each(tag >> 3, field)?;
    }
    Ok(())
}

/// Collects the repeated field `number` of a message, each read by `read`.
fn repeated(bytes: &[u8], number: u64, read: impl Fn(&[u8]) -> Result<Value, String>) -> Result<Value, String> {
    let mut out = Vec::new();
    fields(bytes, |at, field| {
        if at == number {
            out.push(read(field.bytes()?)?);
        }
        Ok(())
    })?;
    Ok(Value::Array(out))
}

fn any_value(bytes: &[u8], depth: usize) -> Result<Value, String> {
    if depth > DEEPEST {
        return Err(format!("an attribute is nested more than {DEEPEST} levels deep"));
    }
    let mut out = Map::new();
    fields(bytes, |at, field| {
        let (name, value) = match at {
            1 => ("stringValue", field.text()?),
            2 => ("boolValue", Value::Bool(field.number()? != 0)),
            3 => ("intValue", Value::String((field.number()? as i64).to_string())),
            4 => ("doubleValue", json!(f64::from_bits(field.number()?))),
            5 => ("arrayValue", json!({ "values": repeated(field.bytes()?, 1, |one| any_value(one, depth + 1))? })),
            6 => ("kvlistValue", json!({ "values": repeated(field.bytes()?, 1, |one| key_value(one, depth + 1))? })),
            _ => return Ok(()),
        };
        // One of these at a time; should there be several, the last one counts.
        out.clear();
        out.insert(name.into(), value);
        Ok(())
    })?;
    Ok(Value::Object(out))
}

fn key_value(bytes: &[u8], depth: usize) -> Result<Value, String> {
    let mut out = Map::new();
    fields(bytes, |at, field| {
        match at {
            1 => { out.insert("key".into(), field.text()?); }
            2 => { out.insert("value".into(), any_value(field.bytes()?, depth)?); }
            _ => {}
        }
        Ok(())
    })?;
    Ok(Value::Object(out))
}

fn attribute(bytes: &[u8]) -> Result<Value, String> {
    key_value(bytes, 0)
}

fn event(bytes: &[u8]) -> Result<Value, String> {
    let mut out = json!({ "attributes": repeated(bytes, 3, attribute)? });
    fields(bytes, |at, field| {
        if at == 2 {
            out["name"] = field.text()?;
        }
        Ok(())
    })?;
    Ok(out)
}

fn status(bytes: &[u8]) -> Result<Value, String> {
    let mut out = json!({});
    fields(bytes, |at, field| {
        match at {
            2 => out["message"] = field.text()?,
            3 => out["code"] = json!(field.number()?),
            _ => {}
        }
        Ok(())
    })?;
    Ok(out)
}

fn span(bytes: &[u8]) -> Result<Value, String> {
    let (mut out, mut attributes, mut events) = (Map::new(), Vec::new(), Vec::new());
    fields(bytes, |at, field| {
        let (name, value) = match at {
            1 => ("traceId", field.hex()?),
            2 => ("spanId", field.hex()?),
            4 => ("parentSpanId", field.hex()?),
            5 => ("name", field.text()?),
            7 => ("startTimeUnixNano", field.digits()?),
            8 => ("endTimeUnixNano", field.digits()?),
            9 => { attributes.push(attribute(field.bytes()?)?); return Ok(()) }
            11 => { events.push(event(field.bytes()?)?); return Ok(()) }
            15 => ("status", status(field.bytes()?)?),
            _ => return Ok(()),
        };
        out.insert(name.into(), value);
        Ok(())
    })?;
    out.insert("attributes".into(), Value::Array(attributes));
    out.insert("events".into(), Value::Array(events));
    Ok(Value::Object(out))
}

fn resource_spans(bytes: &[u8]) -> Result<Value, String> {
    let mut resource = json!({});
    fields(bytes, |at, field| {
        if at == 1 {
            resource = json!({ "attributes": repeated(field.bytes()?, 1, attribute)? });
        }
        Ok(())
    })?;
    Ok(json!({ "resource": resource, "scopeSpans": repeated(bytes, 2, |scope| Ok(json!({ "spans": repeated(scope, 2, span)? })))? }))
}

/// An `ExportTraceServiceRequest`, as the JSON encoding of the same request.
pub fn request(bytes: &[u8]) -> Result<Value, String> {
    Ok(json!({ "resourceSpans": repeated(bytes, 1, resource_spans)? }))
}

fn write_varint(mut number: u64, out: &mut Vec<u8>) {
    while number >= 0x80 {
        out.push(number as u8 | 0x80);
        number >>= 7;
    }
    out.push(number as u8);
}

fn write_bytes(number: u64, bytes: &[u8], out: &mut Vec<u8>) {
    write_varint(number << 3 | 2, out);
    write_varint(bytes.len() as u64, out);
    out.extend_from_slice(bytes);
}

/// The `ExportTraceServiceResponse`: empty when every span was taken, and otherwise how many were not and why.
pub fn response(rejected: usize, message: &str) -> Vec<u8> {
    let mut out = Vec::new();
    if rejected > 0 {
        let mut partial = Vec::new();
        write_varint(1 << 3, &mut partial);
        write_varint(rejected as u64, &mut partial);
        write_bytes(2, message.as_bytes(), &mut partial);
        write_bytes(1, &partial, &mut out);
    }
    out
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::model::Kind;

    fn bytes(number: u64, inner: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        write_bytes(number, inner, &mut out);
        out
    }
    fn number(field: u64, value: u64) -> Vec<u8> {
        let mut out = Vec::new();
        write_varint(field << 3, &mut out);
        write_varint(value, &mut out);
        out
    }
    fn fixed(field: u64, value: u64) -> Vec<u8> {
        let mut out = Vec::new();
        write_varint(field << 3 | 1, &mut out);
        out.extend_from_slice(&value.to_le_bytes());
        out
    }
    fn pair(key: &str, value: Vec<u8>) -> Vec<u8> {
        [bytes(1, key.as_bytes()), bytes(2, &value)].concat()
    }

    /// A request of one failed tool call with a structured argument, and one span without ids, as an SDK would encode it.
    pub fn sample(start_ns: u64) -> Vec<u8> {
        let args = bytes(6, &[bytes(1, &pair("order", number(3, 7))), bytes(1, &pair("delta", number(3, -2i64 as u64))), bytes(1, &pair("tags", bytes(5, &[bytes(1, &bytes(1, b"a")), bytes(1, &number(2, 1))].concat())))].concat());
        let raised = [fixed(1, start_ns), bytes(2, b"exception"), bytes(3, &pair("exception.message", bytes(1, b"upstream down")))].concat();
        let call = [
            bytes(1, &[0xAB; 16]), bytes(2, &[0xCD; 8]), bytes(4, &[0x01; 8]), bytes(5, "execute_tool \u{e9}".as_bytes()), number(6, 1), fixed(7, start_ns), fixed(8, start_ns + 2_000_000),
            bytes(9, &pair("gen_ai.tool.name", bytes(1, b"lookup_order"))), bytes(9, &pair("gen_ai.tool.call.arguments", args)), bytes(9, &pair("score", fixed(4, 0.5f64.to_bits()))),
            bytes(11, &raised), bytes(15, &number(3, 2)),
            // A field this version of Vigil does not know, of the one wire type not used above.
            vec![(99u64 << 3 | 5) as u8 | 0x80, (99u64 << 3 >> 7) as u8, 1, 2, 3, 4],
        ].concat();
        let resource = bytes(1, &pair("service.name", bytes(1, b"support-agent")));
        bytes(1, &[bytes(1, &resource), bytes(2, &[bytes(1, &bytes(1, b"a scope")), bytes(2, &call), bytes(2, &bytes(5, b"no ids"))].concat())].concat())
    }

    #[test]
    fn a_protobuf_request_is_read_like_its_json_counterpart() {
        let (spans, skipped) = crate::otlp::parse(&request(&sample(1_700_000_000_000_000_000)).unwrap()).unwrap();
        assert_eq!((spans.len(), skipped), (1, 1));
        let span = &spans[0];
        assert_eq!((span.trace_id.as_str(), span.span_id.as_str(), span.parent_id.as_deref()), (&*"ab".repeat(16), &*"cd".repeat(8), Some(&*"01".repeat(8))));
        assert_eq!((span.name.as_str(), span.kind, span.service.as_str(), span.tool.as_deref()), ("execute_tool \u{e9}", Kind::Tool, "support-agent", Some("lookup_order")));
        assert_eq!((span.start_ns, span.duration_us()), (1_700_000_000_000_000_000, 2_000));
        assert_eq!(span.error.as_deref(), Some("upstream down"));
        assert_eq!(serde_json::from_str::<Value>(span.tool_args.as_deref().unwrap()).unwrap(), json!({ "order": 7, "delta": -2, "tags": ["a", true] }));
        assert_eq!(span.attrs["score"], "0.5");
        assert_eq!(crate::otlp::parse(&request(&[]).unwrap()).unwrap().0.len(), 0, "an empty message is an export of nothing");
    }

    #[test]
    fn a_damaged_request_is_an_error_wherever_it_was_cut_and_never_a_panic() {
        let whole = sample(5);
        for length in 1..whole.len() {
            assert!(request(&whole[..length]).is_err(), "cut to {length}");
        }
        for index in 0..whole.len() {
            let mut bent = whole.clone();
            bent[index] ^= 0xff;
            let _ = request(&bent);
        }
        let mut deep = bytes(1, b"x");
        for _ in 0..5_000 {
            deep = bytes(5, &bytes(1, &deep));
        }
        assert!(any_value(&deep, 0).unwrap_err().contains("nested"));
    }

    #[test]
    fn the_answer_is_empty_or_names_the_spans_left_out() {
        assert!(response(0, "anything").is_empty());
        assert_eq!(response(300, "why"), [0x0a, 8, 0x08, 0xac, 0x02, 0x12, 3, b'w', b'h', b'y']);
    }
}
