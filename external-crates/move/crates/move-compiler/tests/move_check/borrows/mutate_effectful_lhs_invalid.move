module 0x42::M {
    struct S has drop { f: u64 }

    fun check(s: &S): bool {
        s.f > 0
    }

    // The LHS has a call, so the RHS is evaluated first and moving `s` there
    // conflicts with the borrow the LHS still needs.
    fun effectful_if_move_rhs(s: S, a: &mut S, b: &mut S) {
        *(if (check(&s)) a else b) = s;
    }
}
