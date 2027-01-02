//! Compact JSON for search responses, written in Blood (`blood/json`).
//!
//! Rust walks the `Value` into a tagged tape. Blood escapes strings and writes
//! the same compact form `serde_json` emits, including key order.

use serde_json::Value;

const TAG_NULL: u8 = 0;
const TAG_FALSE: u8 = 1;
const TAG_TRUE: u8 = 2;
const TAG_I64: u8 = 3;
const TAG_U64: u8 = 4;
const TAG_F64: u8 = 5;
const TAG_STRING: u8 = 6;
const TAG_ARRAY: u8 = 7;
const TAG_OBJECT: u8 = 8;

unsafe extern "C" {
    fn ytsearch_json_serialize(
        tape: *const u8,
        tape_len: usize,
        out: *mut u8,
        out_len: usize,
        written: *mut u64,
    ) -> bool;
}

/// Serializes `value` to the compact JSON bytes a search response uses.
pub fn serialize_response(value: &Value) -> Result<Vec<u8>, String> {
    let mut tape = Vec::new();
    encode_value(value, &mut tape)?;
    write_tape(&tape)
}

fn encode_value(value: &Value, tape: &mut Vec<u8>) -> Result<(), String> {
    match value {
        Value::Null => tape.push(TAG_NULL),
        Value::Bool(false) => tape.push(TAG_FALSE),
        Value::Bool(true) => tape.push(TAG_TRUE),
        Value::Number(number) => encode_number(number, tape)?,
        Value::String(text) => encode_string(text, tape)?,
        Value::Array(items) => {
            tape.push(TAG_ARRAY);
            push_len(tape, items.len())?;
            for item in items {
                encode_value(item, tape)?;
            }
        }
        Value::Object(fields) => {
            tape.push(TAG_OBJECT);
            push_len(tape, fields.len())?;
            for (key, item) in fields {
                encode_string(key, tape)?;
                encode_value(item, tape)?;
            }
        }
    }
    Ok(())
}

fn encode_number(number: &serde_json::Number, tape: &mut Vec<u8>) -> Result<(), String> {
    if let Some(value) = number.as_i64() {
        tape.push(TAG_I64);
        tape.extend_from_slice(&value.to_le_bytes());
        return Ok(());
    }
    if let Some(value) = number.as_u64() {
        tape.push(TAG_U64);
        tape.extend_from_slice(&value.to_le_bytes());
        return Ok(());
    }
    let text = number.to_string();
    tape.push(TAG_F64);
    encode_bytes(text.as_bytes(), tape)
}

fn encode_string(text: &str, tape: &mut Vec<u8>) -> Result<(), String> {
    tape.push(TAG_STRING);
    encode_bytes(text.as_bytes(), tape)
}

fn encode_bytes(bytes: &[u8], tape: &mut Vec<u8>) -> Result<(), String> {
    push_len(tape, bytes.len())?;
    tape.extend_from_slice(bytes);
    Ok(())
}

fn push_len(tape: &mut Vec<u8>, len: usize) -> Result<(), String> {
    let len = u32::try_from(len).map_err(|_| "JSON value is too large to serialize".to_string())?;
    tape.extend_from_slice(&len.to_le_bytes());
    Ok(())
}

fn write_tape(tape: &[u8]) -> Result<Vec<u8>, String> {
    // Each input byte of a control character becomes six output bytes.
    let mut capacity = tape.len().saturating_mul(6).saturating_add(2);
    for _ in 0..3 {
        let mut out = vec![0_u8; capacity];
        let mut written = 0_u64;
        // SAFETY: `tape` and `out` are valid for the lengths beside them, `written`
        // is exclusive, and the callee keeps no pointer. A trap returns false.
        let ok = unsafe {
            ytsearch_json_serialize(
                tape.as_ptr(),
                tape.len(),
                out.as_mut_ptr(),
                out.len(),
                &raw mut written,
            )
        };
        if ok {
            let written = usize::try_from(written)
                .map_err(|_| "JSON length does not fit in memory".to_string())?;
            if written > out.len() {
                return Err("JSON writer reported more bytes than it wrote".to_string());
            }
            out.truncate(written);
            return Ok(out);
        }
        let needed = usize::try_from(written).unwrap_or(0);
        if needed > capacity {
            capacity = needed;
            continue;
        }
        return Err("JSON writer rejected the response".to_string());
    }
    Err("JSON writer did not fit the response".to_string())
}

#[cfg(test)]
fn serialize_tape(tape: &[u8], out: &mut [u8]) -> (bool, u64) {
    let mut written = 0_u64;
    // SAFETY: as in `write_tape`.
    let ok = unsafe {
        ytsearch_json_serialize(
            tape.as_ptr(),
            tape.len(),
            out.as_mut_ptr(),
            out.len(),
            &raw mut written,
        )
    };
    (ok, written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            self.0
        }

        fn byte(&mut self) -> u8 {
            u8::try_from(self.next() & 0xff).unwrap_or(0)
        }
    }

    fn assert_same(value: &Value) {
        let expected = serde_json::to_vec(value).expect("serde_json");
        let actual = serialize_response(value).expect("blood");
        assert_eq!(
            actual,
            expected,
            "mismatch for {value}\n blood={}\n serde={}",
            String::from_utf8_lossy(&actual),
            String::from_utf8_lossy(&expected)
        );
    }

    #[test]
    fn matches_serde_json_on_fixed_values() {
        for value in [
            json!(null),
            json!(true),
            json!(false),
            json!(0),
            json!(-1),
            json!(i64::MIN),
            json!(i64::MAX),
            json!(u64::MAX),
            json!(1.0),
            json!(1.5),
            json!(1e20),
            json!(1e-7),
            json!(-0.0),
            json!(""),
            json!("a\"b\\c"),
            json!("\u{0000}\u{0008}\t\n\u{000c}\r\u{001f}/"),
            json!("café 日本語 😀"),
            json!({"b": 1, "a": 2}),
            json!([1, "x", null, {"z": true}]),
            json!({"snippet": "<mark>hi</mark> & \"x\""}),
            json!({}),
            json!([]),
        ] {
            assert_same(&value);
        }
    }

    #[test]
    fn matches_serde_json_on_every_latin1_control_and_escape() {
        for code in 0_u32..=0xff {
            if let Some(ch) = char::from_u32(code) {
                assert_same(&json!(ch.to_string()));
            }
        }
        assert_same(&json!("\u{007f}\u{0085}\u{2028}\u{2029}"));
    }

    #[test]
    fn matches_serde_json_on_parsed_numbers() {
        for raw in [
            "0",
            "-0",
            "1.0",
            "1.50",
            "1e2",
            "1E-2",
            "1e+20",
            "-1.25e-8",
            "18446744073709551615",
            "-9223372036854775808",
        ] {
            let value: Value = serde_json::from_str(raw).expect(raw);
            assert_same(&value);
        }
    }

    #[test]
    fn matches_serde_json_on_random_unicode_and_nested_values() {
        let mut rng = Lcg(0x9e37_79b9_7f4a_7c15);
        for _ in 0..2_000 {
            assert_same(&random_value(&mut rng, 0));
        }
    }

    fn random_value(rng: &mut Lcg, depth: u8) -> Value {
        let modulus = if depth >= 4 { 6 } else { 8 };
        let choice = rng.byte().checked_rem(modulus).unwrap_or(0);
        match choice {
            0 => Value::Null,
            1 => Value::Bool(rng.byte() & 1 == 1),
            2 => json!(i64::from_ne_bytes(rng.next().to_ne_bytes())),
            3 => {
                if rng.byte() & 1 == 1 {
                    json!(rng.next())
                } else {
                    let bits = rng.next();
                    let float = f64::from_bits(bits);
                    serde_json::Number::from_f64(float).map_or(Value::Null, Value::Number)
                }
            }
            4 | 5 => Value::String(random_string(rng)),
            6 => {
                let len = usize::from(rng.byte().checked_rem(5).unwrap_or(0));
                Value::Array(
                    (0..len)
                        .map(|_| random_value(rng, depth.saturating_add(1)))
                        .collect(),
                )
            }
            _ => {
                let len = usize::from(rng.byte().checked_rem(5).unwrap_or(0));
                let mut fields = serde_json::Map::new();
                for _ in 0..len {
                    fields.insert(
                        random_string(rng),
                        random_value(rng, depth.saturating_add(1)),
                    );
                }
                Value::Object(fields)
            }
        }
    }

    fn random_string(rng: &mut Lcg) -> String {
        let len = usize::from(rng.byte().checked_rem(24).unwrap_or(0));
        let mut text = String::new();
        for _ in 0..len {
            let code = match rng.byte().checked_rem(6).unwrap_or(0) {
                0 => u32::from(rng.byte().checked_rem(32).unwrap_or(0)),
                1 => 0x22,
                2 => 0x5c,
                3 => u32::from(rng.byte()),
                4 => 0x1f600_u32.saturating_add(u32::from(rng.byte().checked_rem(16).unwrap_or(0))),
                _ => (u32::from(rng.byte()) << 8) | u32::from(rng.byte()),
            };
            text.push(char::from_u32(code).unwrap_or('\u{fffd}'));
        }
        text
    }

    #[test]
    fn matches_serde_json_on_deep_arrays_and_long_strings() {
        let mut nested = json!(1);
        for _ in 0..256 {
            nested = Value::Array(vec![nested]);
        }
        assert_same(&nested);

        let long = "é".repeat(10_000);
        assert_same(&json!({ "text": long, "n": 3 }));
    }

    #[test]
    fn rejects_malformed_tapes_without_writing_json() {
        let mut out = [0_u8; 32];
        for tape in [
            &[][..],
            &[9][..],
            &[6, 2, 0, 0, 0, b'a'][..],
            &[0, 0][..],
            &[6, 1, 0, 0, 0, 0xff][..],
            &[8, 1, 0, 0, 0, 0][..],
            &[5, 3, 0, 0, 0, b'1', b'.', b'e'][..],
            &[3, 1, 0, 0][..],
        ] {
            let (ok, written) = serialize_tape(tape, &mut out);
            assert!(!ok, "accepted {tape:?}");
            assert_eq!(written, 0, "malformed tape reported a length");
        }
    }

    #[test]
    fn reports_needed_capacity_when_the_buffer_is_short() {
        let tape = [TAG_NULL];
        let mut out = [0_u8; 1];
        let (ok, written) = serialize_tape(&tape, &mut out);
        assert!(!ok);
        assert_eq!(written, 4);
        let mut out = [0_u8; 4];
        let (ok, written) = serialize_tape(&tape, &mut out);
        assert!(ok);
        assert_eq!(written, 4);
        assert_eq!(&out, b"null");
    }

    #[test]
    fn random_tapes_either_match_json_or_fail_closed() {
        let mut rng = Lcg(0xd1b5_4a32_d192_ed03);
        for _ in 0..4_000 {
            let len = usize::from(rng.byte().checked_rem(48).unwrap_or(0));
            let tape: Vec<u8> = (0..len).map(|_| rng.byte()).collect();
            let mut out = vec![0_u8; 512];
            let (ok, written) = serialize_tape(&tape, &mut out);
            if ok {
                let written = usize::try_from(written).expect("length");
                assert!(written <= out.len());
                serde_json::from_slice::<Value>(&out[..written]).expect("valid JSON");
            } else if written > 0 {
                let needed = usize::try_from(written).expect("needed");
                assert!(needed > out.len());
                let mut bigger = vec![0_u8; needed];
                let (retry_ok, retry_written) = serialize_tape(&tape, &mut bigger);
                assert!(retry_ok);
                assert_eq!(retry_written, written);
                serde_json::from_slice::<Value>(&bigger).expect("valid JSON");
            }
        }
    }

    #[test]
    fn rejects_truncated_containers_and_overlong_lengths() {
        let mut out = [0_u8; 64];
        for tape in [
            &[TAG_ARRAY, 1, 0, 0, 0][..],
            &[TAG_OBJECT, 1, 0, 0, 0, TAG_STRING, 1, 0, 0, 0, b'a'][..],
            &[TAG_STRING, 255, 255, 255, 255][..],
            &[TAG_F64, 1, 0, 0, 0, b'+'][..],
            &[TAG_F64, 2, 0, 0, 0, b'0', b'1'][..],
            &[
                TAG_OBJECT, 1, 0, 0, 0, TAG_STRING, 1, 0, 0, 0, b'k', TAG_NULL, 0,
            ][..],
        ] {
            let (ok, written) = serialize_tape(tape, &mut out);
            assert!(!ok, "accepted {tape:?}");
            assert_eq!(written, 0, "malformed tape reported a length");
        }
    }

    #[test]
    #[ignore = "measurement: SEARCH_JSON=response.json MEASURE_OUT=out.txt cargo test -p youtube_search_service --release --lib json::tests::measure_serialize_component -- --ignored --exact"]
    fn measure_serialize_component() {
        let value: Value = std::env::var("SEARCH_JSON").map_or_else(
            |_| {
                json!({
                    "found": 21,
                    "hits": (0..21).map(|i| json!({
                        "document": {
                            "id": format!("vid_{i}"),
                            "text": "the end of the world and then fire",
                            "title": "The end explained",
                        },
                        "highlight": {"snippet": "the <mark>end</mark> of the world"},
                    })).collect::<Vec<_>>(),
                })
            },
            |path| {
                serde_json::from_slice(&std::fs::read(path).expect("SEARCH_JSON")).expect("json")
            },
        );
        let expected = serde_json::to_vec(&value).expect("serde");
        let actual = serialize_response(&value).expect("blood");
        assert_eq!(actual, expected);

        let iters = 2_000_u32;
        for _ in 0..50 {
            let _ = serde_json::to_vec(&value).expect("serde");
            let _ = serialize_response(&value).expect("blood");
        }
        let started = std::time::Instant::now();
        let mut checksum = 0_u64;
        for _ in 0..iters {
            let len = u64::try_from(serde_json::to_vec(&value).expect("serde").len()).expect("len");
            checksum = checksum.wrapping_add(len);
        }
        let serde_ns = started
            .elapsed()
            .as_nanos()
            .checked_div(u128::from(iters))
            .expect("iters");
        let started = std::time::Instant::now();
        for _ in 0..iters {
            let len = u64::try_from(serialize_response(&value).expect("blood").len()).expect("len");
            checksum = checksum.wrapping_add(len);
        }
        let blood_ns = started
            .elapsed()
            .as_nanos()
            .checked_div(u128::from(iters))
            .expect("iters");
        let report = format!(
            "serialize bytes={} iters={iters} serde_ns={serde_ns} blood_ns={blood_ns} checksum={checksum}\n",
            expected.len()
        );
        if let Ok(path) = std::env::var("MEASURE_OUT") {
            std::fs::write(path, report).expect("MEASURE_OUT");
        }
    }
}
