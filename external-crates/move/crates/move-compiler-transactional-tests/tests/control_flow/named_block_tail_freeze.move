//# init --edition 2024.alpha

//# publish
module 0x42::m {
    public struct S has drop { f: u64, g: u64 }

    fun named_block(x: &mut u64, cond: bool): (&u64, u64) {
        'block: {
            if (cond) return 'block (x, 1);
            *x = *x + 1;
            (x, 2)
        }
    }

    fun nested(x: &mut u64, cond: bool): (&u64, u64) {
        'outer: {
            'inner: {
                if (cond) return 'outer (x, 1);
                *x = *x + 1;
                return 'inner (x, 2)
            }
        }
    }

    fun count_to(x: &mut u64, n: u64): (&u64, u64) {
        let mut steps = 0;
        loop {
            if (*x == n) break (x, steps);
            *x = *x + 1;
            steps = steps + 1;
        }
    }

    #[allow(unused_mut_ref)]
    fun fields(s: &mut S): (&mut u64, &u64) {
        'block: {
            (&mut s.f, &mut s.g)
        }
    }

    entry fun main() {
        let mut v = 0;

        let (r, n) = named_block(&mut v, true);
        assert!(*r == 0 && n == 1, 0);
        let (r, n) = named_block(&mut v, false);
        assert!(*r == 1 && n == 2, 1);

        let (r, n) = nested(&mut v, true);
        assert!(*r == 1 && n == 1, 2);
        let (r, n) = nested(&mut v, false);
        assert!(*r == 2 && n == 2, 3);

        let (r, n) = count_to(&mut v, 5);
        assert!(*r == 5 && n == 3, 4);

        let mut s = S { f: 1, g: 2 };
        let (f, g) = fields(&mut s);
        *f = *f + *g;
        assert!(s.f == 3 && s.g == 2, 5);
    }
}

//# run 0x42::m::main
