//# publish
module 0x42::m {
    struct S has drop {
        f: u64,
    }

    fun inc(x: &mut u64): u64 {
        *x = *x + 1;
        0
    }

    fun id_ref(r: &mut u64, _n: u64): &mut u64 {
        r
    }

    // The RHS of an assignment through a reference is evaluated before the LHS,
    // regardless of the shape of the LHS.

    public fun if_lhs(): u64 {
        let x = 5;
        let a = 0;
        let b = 0;
        *(if (inc(&mut x) == 0) &mut a else &mut b) = x;
        a * 10 + x
    }

    public fun block_lhs(): u64 {
        let x = 0;
        let y = 0;
        *({ x = 10; &mut y }) = { x = x + 20; x };
        y * 100 + x
    }

    public fun call_lhs(): u64 {
        let x = 5;
        let a = 0;
        *id_ref(&mut a, inc(&mut x)) = x;
        a * 10 + x
    }

    public fun field_if_lhs(): u64 {
        let x = 5;
        let s1 = S { f: 0 };
        let s2 = S { f: 0 };
        (if (inc(&mut x) == 0) &mut s1 else &mut s2).f = x;
        s1.f * 10 + x
    }

    // An effect-free LHS does not force the RHS into a temporary first, so an RHS
    // that moves a local the LHS only reads remains valid.
    public fun pure_if_move_rhs(): u64 {
        let s = S { f: 7 };
        let a = S { f: 0 };
        let b = S { f: 0 };
        *(if (s.f > 0) &mut a else &mut b) = s;
        a.f
    }

    fun withdraw(pool: &mut u64, amt: u64): u64 {
        *pool = *pool - amt;
        amt
    }

    // The RHS runs before an early exit in the LHS: withdraw happens (pool 100 -> 90)
    // even though the LHS returns.
    public fun early_return_rhs_first(): u64 {
        let pool = 100;
        let dst = 0;
        *(if (true) return pool else &mut dst) = withdraw(&mut pool, 10);
        dst
    }

    fun boom(): bool {
        abort 7
    }

    // The RHS abort wins over the LHS abort: this aborts with ARITHMETIC_ERROR, not 7.
    #[allow(always_errors)]
    public fun abort_order_rhs_first(): u64 {
        let a = 0;
        let b = 0;
        *(if (boom()) &mut a else &mut b) = 1u64 / 0;
        a
    }
}

//# run
module 0x43::test_if_lhs { public fun main() { assert!(0x42::m::if_lhs() == 56, 0); } }

//# run
module 0x44::test_block_lhs { public fun main() { assert!(0x42::m::block_lhs() == 2010, 1); } }

//# run
module 0x45::test_call_lhs { public fun main() { assert!(0x42::m::call_lhs() == 56, 2); } }

//# run
module 0x46::test_field_if_lhs { public fun main() { assert!(0x42::m::field_if_lhs() == 56, 3); } }

//# run
module 0x47::test_pure_if_move_rhs { public fun main() { assert!(0x42::m::pure_if_move_rhs() == 7, 4); } }

//# run
module 0x48::test_early_return { public fun main() { assert!(0x42::m::early_return_rhs_first() == 90, 5); } }

//# run
module 0x49::test_abort_order { public fun main() { 0x42::m::abort_order_rhs_first(); } }
