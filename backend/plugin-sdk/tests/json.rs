extern crate alloc;

#[path = "../src/json.rs"]
mod json;

#[test]
fn escaped_surrogate_pairs_preserve_unicode_text_and_keys() {
    let escaped = json::parse(br#"{"\ud83d\ude00":"\ud83d\ude00\ud834\udd1e"}"#).unwrap();
    let direct = json::parse("{\"😀\":\"😀𝄞\"}".as_bytes()).unwrap();
    assert_eq!(escaped.get("😀").unwrap().as_str(), Some("😀𝄞"));
    assert_eq!(escaped.to_bytes(), direct.to_bytes());
}

#[test]
fn malformed_surrogates_are_rejected_instead_of_silently_replaced() {
    for input in [
        br#""\ud83d""#.as_slice(),
        br#""\ude00""#.as_slice(),
        br#""\ud83d\u0041""#.as_slice(),
        br#""\ud83d\ud83d""#.as_slice(),
        br#""\ud83dA""#.as_slice(),
        br#""\ud83d\u12""#.as_slice(),
    ] {
        assert!(json::parse(input).is_err(), "accepted {input:?}");
    }
}
