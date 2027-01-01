// Tests that a tuple is frozen after the loop or named block that computes it, and not before
module a::m {

    public struct S { f: u64, g: u64 }

    fun named_block(s: &mut S): (&S, u64) {
        'block: {
            (s, 0)
        }
    }

    fun named_block_return(s: &mut S, cond: bool): (&S, u64) {
        'block: {
            if (cond) return 'block (s, 0);
            (s, 1)
        }
    }

    fun nested_named_blocks(s: &mut S, cond: bool): (&S, u64) {
        'outer: {
            'inner: {
                if (cond) return 'outer (s, 0);
                return 'inner (s, 1)
            }
        }
    }

    fun loop_break(s: &mut S): (&S, u64) {
        loop {
            break (s, 0)
        }
    }

    fun labeled_loop_break(s: &mut S): (&S, u64) {
        'outer: loop {
            loop {
                break 'outer (s, 0)
            }
        }
    }

    fun loop_without_reachable_break(s: &mut S): (&S, u64) {
        loop {
            if (s.f == 0) return (s, 0);
            s.f = s.f - 1;
        }
    }

    fun in_branches(s: &mut S, cond: bool): (&S, u64) {
        if (cond) {
            'block: { (s, 0) }
        } else {
            loop { break (s, 1) }
        }
    }

    #[allow(unused_mut_ref)]
    fun some_frozen(s: &mut S): (&mut u64, &u64) {
        'block: {
            (&mut s.f, &mut s.g)
        }
    }

}
