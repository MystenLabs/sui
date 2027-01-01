module 0x42::M {
    struct S has drop { f: u64 }

    // The LHS only reads `s`, so moving `s` on the RHS remains valid: an
    // effect-free LHS must not force the RHS to be evaluated (and moved) first.
    fun pure_if_move_rhs(s: S, a: &mut S, b: &mut S) {
        *(if (s.f > 0) a else b) = s;
    }

    fun pure_if_move_local(a: &mut u64, b: &mut u64) {
        let v = 5;
        *(if (v == 5) a else b) = move v;
    }
}
