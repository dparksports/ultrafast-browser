//! Hand-rolled ES5-ish JavaScript interpreter.

#[cfg(test)]
mod smoke {
    #[test]
    fn compiles() {
        // engine lands in the M4 commit; ensure basic math while scaffolding
        assert_eq!(1 + 1, 2);
    }
}
