//! Declarations the derives and the function attribute refuse, each with
//! the error the macro writes.

#[test]
fn refusals() {
    trybuild::TestCases::new().compile_fail("tests/ui/*.rs");
}
