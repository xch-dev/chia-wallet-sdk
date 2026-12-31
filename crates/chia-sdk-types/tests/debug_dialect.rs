use chia_sdk_types::{is_debug_dialect_enabled, run_puzzle_with_flags, set_debug_dialect_enabled};
use chialisp::classic::clvm_tools::binutils::assemble;
use clvmr::{Allocator, ClvmFlags, NodePtr};

// Keep the process-wide override isolated from the puzzle tests.
#[test]
fn debug_dialect_is_opt_in() {
    let expected = option_env!("DEBUG_CLVM")
        .is_some_and(|s| matches!(s.to_ascii_lowercase().as_str(), "yes" | "1" | "true"));
    assert_eq!(is_debug_dialect_enabled(), expected);

    let mut allocator = Allocator::new();
    let puzzle = assemble(&mut allocator, "(debug_print (q . location) (q . 42))").unwrap();
    for enabled in [false, true, false] {
        set_debug_dialect_enabled(enabled);
        let result = run_puzzle_with_flags(
            &mut allocator,
            puzzle,
            NodePtr::NIL,
            1_000_000,
            ClvmFlags::NO_UNKNOWN_OPS,
        );
        assert_eq!(result.is_ok(), enabled, "{result:?}");
    }
}
