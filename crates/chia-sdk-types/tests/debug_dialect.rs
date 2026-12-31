use chia_sdk_types::{is_debug_dialect_enabled, set_debug_dialect_enabled};

// Keep the process-wide override isolated from the puzzle tests.
#[test]
fn debug_dialect_is_opt_in() {
    let expected = option_env!("DEBUG_CLVM")
        .is_some_and(|s| matches!(s.to_ascii_lowercase().as_str(), "yes" | "1" | "true"));
    assert_eq!(is_debug_dialect_enabled(), expected);
    set_debug_dialect_enabled(true);
    assert!(is_debug_dialect_enabled());
    set_debug_dialect_enabled(false);
    assert!(!is_debug_dialect_enabled());
}
