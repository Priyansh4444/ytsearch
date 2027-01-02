//! Differential checks of the Blood query parsers against the master Rust
//! implementation. The oracle is the parser this crate shipped before the swap.

use super::*;

#[derive(Debug, PartialEq, Eq)]
struct OracleQuery {
    terms: Vec<String>,
    sequence: Vec<String>,
    phrases: Vec<Vec<String>>,
    excluded_terms: Vec<String>,
    excluded_phrases: Vec<Vec<String>>,
}

#[derive(Default)]
struct OracleParser {
    seen: HashSet<String>,
    excluded_seen: HashSet<String>,
    terms: Vec<String>,
    sequence: Vec<String>,
    phrases: Vec<Vec<String>>,
    excluded_terms: Vec<String>,
    excluded_phrases: Vec<Vec<String>>,
}

fn oracle_parse_query(value: &str) -> Result<OracleQuery> {
    let mut parser = OracleParser::default();
    let mut segment = String::new();
    let mut quoted = false;
    let mut quote_excluded = false;
    let mut allow_leading_exclusion = true;
    let mut characters = value.chars().peekable();
    while let Some(character) = characters.next() {
        if character == '\\'
            && characters
                .peek()
                .is_some_and(|next| matches!(next, '"' | '\\'))
        {
            segment.push(characters.next().expect("peeked escaped character"));
            continue;
        }
        if character == '"' {
            if quoted {
                oracle_record_quoted(&mut segment, quote_excluded, &mut parser)?;
                quoted = false;
                allow_leading_exclusion = false;
            } else {
                quote_excluded =
                    oracle_take_negative_phrase_marker(&mut segment, allow_leading_exclusion);
                oracle_record_unquoted(&mut segment, allow_leading_exclusion, &mut parser)?;
                quoted = true;
            }
        } else {
            segment.push(character);
        }
    }
    if quoted {
        return Err(Error::InvalidInput(
            "query contains an unterminated quoted phrase".to_string(),
        ));
    }
    oracle_record_unquoted(&mut segment, allow_leading_exclusion, &mut parser)?;
    Ok(OracleQuery {
        terms: parser.terms,
        sequence: parser.sequence,
        phrases: parser.phrases,
        excluded_terms: parser.excluded_terms,
        excluded_phrases: parser.excluded_phrases,
    })
}

fn oracle_record_quoted(
    segment: &mut String,
    excluded: bool,
    parser: &mut OracleParser,
) -> Result<()> {
    let tokens = ordered_tokens(segment);
    segment.clear();
    if tokens.is_empty() {
        return Err(Error::InvalidInput(
            "quoted phrase must contain at least one searchable token".to_string(),
        ));
    }
    if tokens.len() > MAX_PHRASE_TOKENS {
        return Err(Error::InvalidInput(format!(
            "quoted phrase exceeds {MAX_PHRASE_TOKENS} tokens"
        )));
    }
    if excluded {
        if tokens.len() == 1 {
            let token = tokens.into_iter().next().expect("one quoted token");
            if parser.excluded_seen.insert(token.clone()) {
                parser.excluded_terms.push(token);
            }
        } else if !parser.excluded_phrases.contains(&tokens) {
            parser.excluded_phrases.push(tokens);
        }
    } else {
        for token in &tokens {
            if parser.seen.insert(token.clone()) {
                parser.terms.push(token.clone());
            }
        }
        parser.phrases.push(tokens);
    }
    Ok(())
}

fn oracle_record_unquoted(
    segment: &mut String,
    allow_leading_exclusion: bool,
    parser: &mut OracleParser,
) -> Result<()> {
    for (token, excluded) in oracle_signed_tokens(segment, allow_leading_exclusion)? {
        if excluded {
            if parser.excluded_seen.insert(token.clone()) {
                parser.excluded_terms.push(token);
            }
        } else {
            if parser.seen.insert(token.clone()) {
                parser.terms.push(token.clone());
            }
            parser.sequence.push(token);
        }
    }
    segment.clear();
    Ok(())
}

fn oracle_take_negative_phrase_marker(segment: &mut String, allow_leading_exclusion: bool) -> bool {
    let Some(marker_index) = segment.len().checked_sub(1) else {
        return false;
    };
    if segment.as_bytes()[marker_index] != b'-' {
        return false;
    }
    let valid = if marker_index == 0 {
        allow_leading_exclusion
    } else {
        segment
            .get(..marker_index)
            .and_then(|prefix| prefix.chars().next_back())
            .is_some_and(char::is_whitespace)
    };
    if valid {
        segment.truncate(marker_index);
    }
    valid
}

fn oracle_signed_tokens(value: &str, allow_leading_exclusion: bool) -> Result<Vec<(String, bool)>> {
    let mut output = Vec::new();
    let mut token = String::new();
    let mut excluded = false;
    let mut can_exclude = allow_leading_exclusion;
    for character in value.chars() {
        if character.is_alphanumeric() {
            token.extend(character.to_lowercase());
            can_exclude = false;
        } else if character == '-' && token.is_empty() && can_exclude {
            excluded = true;
            can_exclude = false;
        } else {
            if excluded && token.is_empty() {
                return Err(Error::InvalidInput(
                    "negative marker must directly prefix a searchable token".to_string(),
                ));
            }
            if !token.is_empty() {
                output.push((std::mem::take(&mut token), excluded));
                excluded = false;
            }
            can_exclude = character.is_whitespace();
        }
    }
    if excluded && token.is_empty() {
        return Err(Error::InvalidInput(
            "negative marker must directly prefix a searchable token".to_string(),
        ));
    }
    if !token.is_empty() {
        output.push((token, excluded));
    }
    Ok(output)
}

fn oracle_parse_filter(filter: Option<&str>) -> Result<Option<(&str, &str)>> {
    let Some(filter) = filter else {
        return Ok(None);
    };
    let (field, value) = filter
        .split_once(":=")
        .ok_or_else(|| Error::InvalidInput("filter_by must use an exact := filter".to_string()))?;
    let field = field.trim();
    if !matches!(field, "video_id" | "youtuber_handle") {
        return Err(Error::InvalidInput(format!(
            "unsupported filter_by field: {field}"
        )));
    }
    let value = value.trim();
    if value.contains(":=")
        || value.contains("&&")
        || value.contains("||")
        || value.chars().any(|character| {
            matches!(
                character,
                '[' | ']' | '(' | ')' | '{' | '}' | ',' | '<' | '>'
            )
        })
    {
        return Err(Error::InvalidInput(
            "compound filter_by expressions are unsupported".to_string(),
        ));
    }
    let value = match (value.strip_prefix('`'), value.strip_suffix('`')) {
        (Some(without_prefix), Some(_)) => without_prefix
            .strip_suffix('`')
            .ok_or_else(|| Error::InvalidInput("filter_by has malformed backticks".to_string()))?,
        (None, None) => value,
        _ => {
            return Err(Error::InvalidInput(
                "filter_by has malformed backticks".to_string(),
            ));
        }
    };
    if value.contains('`') {
        return Err(Error::InvalidInput(
            "filter_by has malformed backticks".to_string(),
        ));
    }
    if value.is_empty() {
        return Err(Error::InvalidInput(
            "filter_by value cannot be empty".to_string(),
        ));
    }
    if value.len() > MAX_FILTER_VALUE_BYTES {
        return Err(Error::InvalidInput(format!(
            "filter_by value exceeds {MAX_FILTER_VALUE_BYTES} bytes"
        )));
    }
    Ok(Some((field, value)))
}

fn parsed_eq(left: &ParsedQuery, right: &OracleQuery) -> bool {
    left.terms == right.terms
        && left.sequence == right.sequence
        && left.phrases == right.phrases
        && left.excluded_terms == right.excluded_terms
        && left.excluded_phrases == right.excluded_phrases
}

fn assert_query_parity(value: &str) {
    match (parse_query(value), oracle_parse_query(value)) {
        (Ok(left), Ok(right)) => assert!(
            parsed_eq(&left, &right),
            "query {value:?}\nblood={left:?}\nmaster={right:?}"
        ),
        (Err(left), Err(right)) => {
            assert_eq!(left.to_string(), right.to_string(), "query {value:?}");
        }
        (left, right) => panic!("query {value:?} diverged: blood={left:?} master={right:?}"),
    }
}

fn assert_filter_parity(value: Option<&str>) {
    match (parse_filter(value), oracle_parse_filter(value)) {
        (Ok(left), Ok(right)) => assert_eq!(left, right, "filter {value:?}"),
        (Err(left), Err(right)) => {
            assert_eq!(left.to_string(), right.to_string(), "filter {value:?}");
        }
        (left, right) => panic!("filter {value:?} diverged: blood={left:?} master={right:?}"),
    }
}

fn next_u64(state: &mut u64) -> u64 {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1);
    *state
}

fn random_char(state: &mut u64) -> char {
    loop {
        let scalar = u32::try_from(next_u64(state) % 0x0011_0000).expect("Unicode scalar");
        if let Some(character) = char::from_u32(scalar) {
            return character;
        }
    }
}

#[test]
fn query_parser_matches_master_on_contract_examples() {
    for value in [
        "",
        "   ",
        "*",
        "the end of the world",
        r#"outside "black black hole" tail"#,
        r#"say \"hello\""#,
        "say \\\\now",
        "alpha -beta x-ray -beta",
        r#"outside -"black black hole" -"tail""#,
        r#""alpha"-beta"#,
        r#""unterminated"#,
        r#"empty "" phrase"#,
        "alpha - beta",
        "alpha -",
        "--alpha",
        r#"alpha - "beta""#,
        "CAFÉ ΣΟΦΟΣ İstanbul 2024",
        "ΟΔΟΣ οδος",
        "ﬀ ǅ Ǆ ² Ⅰ ①",
        "a\u{00A0}-b",
        "\u{3000}\"hi\"",
        "-\"solo\"",
        "\"one two three four five six seven eight nine ten eleven twelve thirteen fourteen fifteen sixteen seventeen eighteen nineteen twenty twentyone twentytwo twentythree twentyfour twentyfive twentysix twentyseven twentyeight twentynine thirty thirtyone\"",
        "\"one two three four five six seven eight nine ten eleven twelve thirteen fourteen fifteen sixteen seventeen eighteen nineteen twenty twentyone twentytwo twentythree twentyfour twentyfive twentysix twentyseven twentyeight twentynine thirty thirtyone thirtytwo thirtythree\"",
    ] {
        assert_query_parity(value);
    }
}

#[test]
fn filter_parser_matches_master_on_contract_examples() {
    for value in [
        None,
        Some("video_id:=abc"),
        Some(" youtuber_handle := @TWO "),
        Some("video_id:=`a`"),
        Some("video_id:abc"),
        Some("published_at:=2026"),
        Some("video_id:=abc && youtuber_handle:=@one"),
        Some("video_id:=[abc,def]"),
        Some("video_id:=abc:=def"),
        Some("video_id:=`abc"),
        Some("video_id:=abc`"),
        Some("video_id:=`"),
        Some("video_id:=``"),
        Some("video_id:="),
        Some("video_id:=   "),
        Some("video_id:=\u{00A0}abc\u{00A0}"),
        Some("\u{3000}video_id:=abc"),
        Some("video_id:=`a`b`"),
        Some(&format!("video_id:={}", "x".repeat(256))),
        Some(&format!("video_id:={}", "x".repeat(257))),
    ] {
        assert_filter_parity(value);
    }
}

#[test]
fn query_and_filter_match_master_on_every_unicode_scalar() {
    for scalar in 0_u32..=0x0010_FFFF {
        let Some(character) = char::from_u32(scalar) else {
            continue;
        };
        let text = character.to_string();
        assert_query_parity(&text);
        assert_query_parity(&format!("-{text}"));
        assert_query_parity(&format!("\"{text}\""));
        assert_filter_parity(Some(&format!("{text}video_id:=a")));
        assert_filter_parity(Some(&format!("video_id:={text}abc")));
        assert_filter_parity(Some(&format!("video_id:=abc{text}")));
    }
}

#[test]
fn query_parser_matches_master_on_random_and_malformed_inputs() {
    let mut state = 0x00C0_FFEE_u64;
    for _ in 0..8_000 {
        let len = usize::try_from(next_u64(&mut state) % 48).expect("query length");
        let mut value = String::new();
        for _ in 0..len {
            match next_u64(&mut state) % 12 {
                0 => value.push('"'),
                1 => value.push('\\'),
                2 => value.push('-'),
                3 => value.push(' '),
                4 => value.push('\u{00A0}'),
                5 => value.push_str(":= "),
                _ => value.push(random_char(&mut state)),
            }
        }
        assert_query_parity(&value);
        assert_filter_parity(Some(&value));
        assert_filter_parity(Some(&format!("video_id:={value}")));
        assert_filter_parity(Some(&format!("youtuber_handle:={value}")));
    }
}

#[test]
fn query_and_filter_match_master_on_request_sized_boundaries() {
    let istanbul = "İ".repeat(MAX_QUERY_BYTES / "İ".len());
    let spaced = "a ".repeat(MAX_QUERY_BYTES / 2);
    let quoted = "\"a\" ".repeat(MAX_QUERY_BYTES / 4);
    let dotted = "İ ".repeat(MAX_QUERY_BYTES / "İ ".len());
    for value in [
        istanbul.as_str(),
        spaced.trim_end(),
        quoted.trim_end(),
        dotted.trim_end(),
        &"x".repeat(MAX_QUERY_BYTES),
        &format!("\"{}\"", "w ".repeat(MAX_PHRASE_TOKENS)),
        &format!("\"{}\"", "w ".repeat(MAX_PHRASE_TOKENS + 1)),
    ] {
        assert_query_parity(value);
    }
    for value in [
        format!("video_id:={}", "x".repeat(MAX_FILTER_VALUE_BYTES)),
        format!("video_id:={}", "x".repeat(MAX_FILTER_VALUE_BYTES + 1)),
        format!(
            " youtuber_handle := `{}` ",
            "h".repeat(MAX_FILTER_VALUE_BYTES)
        ),
        format!("video_id:=\u{00A0}{}\u{3000}", "İ".repeat(8)),
        "video_id:=`".to_string(),
        "video_id:=```".to_string(),
        "video_id:=`a`b`".to_string(),
    ] {
        assert_filter_parity(Some(&value));
    }
}

#[test]
fn unquoted_query_tokens_match_document_tokenizer() {
    for value in [
        "plain lowercase words",
        "Mixed CASE Words, with punctuation!",
        "café ΣΟΦΟΣ straße İstanbul 2024 x86_64",
        "ΟΔΟΣ οδος",
        "İstanbul",
    ] {
        let parsed = parse_query(value).expect("plain query");
        assert_eq!(parsed.sequence, ordered_tokens(value), "{value}");
    }
}
