//# init --edition 2024.beta

//# publish
module 0x42::m {
    public struct S has drop {
        f: u64,
    }

    fun inc(x: &mut u64): u64 {
        *x = *x + 1;
        0
    }

    // Same evaluation order as the legacy edition: RHS before LHS effects.
    public fun if_lhs(): u64 {
        let mut x = 5;
        let mut a = 0;
        let mut b = 0;
        *(if (inc(&mut x) == 0) &mut a else &mut b) = x;
        a * 10 + x
    }

    // An effect-free LHS does not force the RHS into a temporary first.
    public fun pure_if_move_rhs(): u64 {
        let s = S { f: 7 };
        let mut a = S { f: 0 };
        let mut b = S { f: 0 };
        *(if (s.f > 0) &mut a else &mut b) = s;
        a.f
    }
}

//# run
module 0x43::test_if_lhs { public fun main() { assert!(0x42::m::if_lhs() == 56, 0); } }

//# run
module 0x44::test_pure_if_move_rhs { public fun main() { assert!(0x42::m::pure_if_move_rhs() == 7, 1); } }
