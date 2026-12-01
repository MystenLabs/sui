//# init --edition development

//# publish
module 0x42::vector_patterns {
    const ONE: u64 = 1;
    const NINE: u64 = 9;
    const WHOLE: vector<u64> = vector[4, 5];

    public enum Entry<T> has drop {
        Some(T),
        None,
    }

    public struct Token { value: u64 }

    fun contextual_vector_name(x: u64): u64 {
        match (x) {
            vector => vector,
        }
    }

    fun first(v: vector<u64>): u64 {
        match (v) {
            vector[] => 100,
            vector[x, ...] => x,
        }
    }

    fun rest(v: vector<u64>): vector<u64> {
        match (v) {
            vector[] => vector[],
            vector[_, ...tail] => tail,
        }
    }

    fun middle(v: vector<u64>): vector<u64> {
        match (v) {
            vector[ONE, ...middle, NINE] => middle,
            _ => vector[100],
        }
    }

    fun whole_rest(v: vector<u64>): vector<u64> {
        match (v) {
            vector[...all] => all,
        }
    }

    fun classify(v: vector<u64>): u64 {
        match (v) {
            vector[1, x] => 10 + x,
            vector[1, ...] => 20,
            vector[..., 9] => 30,
            vector[x, ...] => x,
            vector[] => 0,
        }
    }

    fun typed(v: vector<u64>): u64 {
        match (v) {
            vector<u64>[x, ...] => x,
            vector<u64>[] => 0,
        }
    }

    fun generic<T>(v: vector<T>): vector<T> {
        match (v) {
            vector[...rest] => rest,
        }
    }

    fun whole_constant(v: vector<u64>): bool {
        match (v) {
            WHOLE => true,
            _ => false,
        }
    }

    fun borrowed(v: &vector<u64>): u64 {
        match (v) {
            vector[1, x, ...] => *x,
            vector[x, ...] => *x,
            vector[] => 100,
        }
    }

    fun borrowed_last(v: &vector<u64>, default: &u64): &u64 {
        match (v) {
            vector[..., x] => x,
            vector[] => default,
        }
    }

    fun borrowed_ends(v: &vector<u64>): u64 {
        match (v) {
            vector[ONE, ..., NINE] => 1,
            _ => 0,
        }
    }

    fun mutable_first(v: &mut vector<u64>): &mut u64 {
        match (v) {
            vector[x, ...] => x,
            vector[] => abort 0,
        }
    }

    fun mutable_exact(v: &mut vector<u64>): &mut u64 {
        match (v) {
            vector[x] => x,
            _ => abort 0,
        }
    }

    fun mutable_any(v: &mut vector<u64>): bool {
        match (v) {
            vector[...] => true,
        }
    }

    fun mutable_last(v: &mut vector<u64>): &mut u64 {
        match (v) {
            vector[..., x] => x,
            vector[] => abort 0,
        }
    }

    fun mutable_guard(v: &mut vector<u64>) {
        match (v) {
            vector[x, ...] if (*x == 8) => *x = 9,
            _ => (),
        }
    }

    fun mutate_owned(v: vector<u64>): u64 {
        match (v) {
            vector[mut first, ...mut middle, last] => {
                first = first + 10;
                middle.push_back(20);
                first + middle.length() + last
            },
            _ => 0,
        }
    }

    fun nested(v: vector<vector<u64>>): u64 {
        match (v) {
            vector[] => 100,
            vector[vector[], ...] => 200,
            vector[vector[x, ...], ..., vector[..., y]] => x + y,
            _ => 0,
        }
    }

    fun enum_elements(v: vector<Entry<u64>>): u64 {
        match (v) {
            vector[Entry::Some(x), ..., Entry::Some(y)] => x + y,
            _ => 0,
        }
    }

    fun either_end(v: vector<u64>): bool {
        match (v) {
            vector[0, ...] | vector[..., 0] => true,
            _ => false,
        }
    }

    fun token(v: vector<Token>): u64 {
        match (v) {
            vector[Token { value }, ...rest,] => {
                rest.destroy_empty();
                value
            },
            vector[] => 0,
        }
    }

    fun guarded(v: vector<u64>): u64 {
        match (v) {
            vector[x, ..., y] if (*x == 0) => x + y,
            vector[x, ...] => x + 1,
            vector[] => 100,
        }
    }

    fun subject(count: &mut u64): vector<u64> {
        *count = *count + 1;
        vector[6, 7]
    }

    fun evaluated_once(count: &mut u64): u64 {
        match (subject(count)) {
            vector[..., x] => x,
            vector[] => 0,
        }
    }

    fun overlap_precedence(v: vector<u64>): u64 {
        match (v) {
            vector[x] => 10 + x,
            vector[..., y] => 20 + y,
            vector[x, ...] => 30 + x,
            vector[] => 0,
        }
    }

    fun overlap_spread_before_exact(v: vector<u64>): u64 {
        match (v) {
            vector[x, ...] => 10 + x,
            vector[x] => 20 + x,
            vector[] => 0,
        }
    }

    fun overlap_middle_before_exact(v: vector<u64>): u64 {
        match (v) {
            vector[_, ..., _] => 10,
            vector[_, _] => 20,
            _ => 30,
        }
    }

    fun trailing_commas(v: vector<u64>): u64 {
        match (v) {
            vector[x,] => x,
            vector[x, ..., y,] => x + y,
            vector[...,] => 100,
        }
    }

    fun threshold_exhaustive(v: vector<u64>): u64 {
        match (v) {
            vector[] => 0,
            vector[_] => 1,
            vector[0, _] => 20,
            vector[_, 9] => 29,
            vector[_, _] => 2,
            vector[0, 1, ...] => 310,
            vector[..., 8, 9] => 389,
            vector[_, _, ...] => 3,
        }
    }

    fun borrowed_unused_nested(v: &vector<Entry<u64>>): u64 {
        match (v) {
            vector[Entry::Some(_), ...] => 1,
            vector[Entry::None, ...] => 2,
            vector[] => 0,
        }
    }

    fun mutable_unused_nested(v: &mut vector<Entry<u64>>): u64 {
        match (v) {
            vector[Entry::Some(_unused), ...] => 1,
            vector[Entry::None, ...] => 2,
            vector[] => 0,
        }
    }

    public fun run() {
        assert!(contextual_vector_name(5) == 5);
        assert!(first(vector[]) == 100);
        assert!(first(vector[7]) == 7);
        assert!(classify(vector[1, 5]) == 15);
        assert!(classify(vector[1, 5, 8]) == 20);
        assert!(classify(vector[2, 9]) == 30);
        assert!(classify(vector[8, 7]) == 8);
        assert!(typed(vector[]) == 0);
        assert!(typed(vector[7, 8]) == 7);
        assert!(generic<u64>(vector[3, 4]) == vector[3, 4]);

        assert!(rest(vector[1]) == vector[]);
        assert!(rest(vector[1, 2, 3]) == vector[2, 3]);
        assert!(middle(vector[1, 9]) == vector[]);
        assert!(middle(vector[1, 2, 3, 9]) == vector[2, 3]);
        assert!(middle(vector[1, 2, 8]) == vector[100]);
        assert!(whole_rest(vector[]) == vector[]);
        assert!(whole_rest(vector[1, 2]) == vector[1, 2]);

        assert!(whole_constant(vector[4, 5]));
        assert!(!whole_constant(vector[5, 4]));

        assert!(borrowed(&vector[]) == 100);
        assert!(borrowed(&vector[9]) == 9);
        assert!(borrowed(&vector[1, 4, 8]) == 4);
        let default = 77;
        assert!(*borrowed_last(&vector[], &default) == 77);
        assert!(*borrowed_last(&vector[1, 2, 3], &default) == 3);
        assert!(borrowed_ends(&vector[1, 9]) == 1);
        assert!(borrowed_ends(&vector[1, 2, 9]) == 1);
        assert!(borrowed_ends(&vector[2, 9]) == 0);

        let mut v = vector[1, 2, 3];
        *mutable_first(&mut v) = 10;
        assert!(v == vector[10, 2, 3]);
        *mutable_last(&mut v) = 30;
        assert!(v == vector[10, 2, 30]);
        let mut singleton = vector[7];
        *mutable_exact(&mut singleton) = 8;
        assert!(singleton == vector[8]);
        mutable_guard(&mut singleton);
        assert!(singleton == vector[9]);
        assert!(mutable_any(&mut singleton));
        assert!(mutable_any(&mut vector[]));

        assert!(mutate_owned(vector[1, 2, 3]) == 16);

        assert!(nested(vector[]) == 100);
        assert!(nested(vector[vector[]]) == 200);
        assert!(nested(vector[vector[7, 8], vector[0], vector[9, 10]]) == 17);
        assert!(enum_elements(vector[Entry::Some(2), Entry::None, Entry::Some(3)]) == 5);
        assert!(either_end(vector[0, 2]));
        assert!(either_end(vector[2, 0]));
        assert!(!either_end(vector[2, 3]));
        assert!(token(vector[Token { value: 7 }]) == 7);

        assert!(guarded(vector[0, 7]) == 7);
        assert!(guarded(vector[1, 7]) == 2);
        let mut count = 0;
        assert!(evaluated_once(&mut count) == 7);
        assert!(count == 1);

        assert!(overlap_precedence(vector[7]) == 17);
        assert!(overlap_precedence(vector[5, 6]) == 26);
        assert!(overlap_spread_before_exact(vector[7]) == 17);
        assert!(overlap_middle_before_exact(vector[1, 2]) == 10);
        assert!(trailing_commas(vector[7]) == 7);
        assert!(trailing_commas(vector[1, 2]) == 3);
        assert!(trailing_commas(vector[]) == 100);

        assert!(threshold_exhaustive(vector[]) == 0);
        assert!(threshold_exhaustive(vector[7]) == 1);
        assert!(threshold_exhaustive(vector[0, 5]) == 20);
        assert!(threshold_exhaustive(vector[5, 9]) == 29);
        assert!(threshold_exhaustive(vector[5, 6]) == 2);
        assert!(threshold_exhaustive(vector[0, 1, 2]) == 310);
        assert!(threshold_exhaustive(vector[7, 8, 9]) == 389);
        assert!(threshold_exhaustive(vector[4, 5, 6]) == 3);

        assert!(borrowed_unused_nested(&vector[Entry::Some(1)]) == 1);
        assert!(borrowed_unused_nested(&vector[Entry::None]) == 2);
        assert!(borrowed_unused_nested(&vector[]) == 0);
        assert!(mutable_unused_nested(&mut vector[Entry::Some(1)]) == 1);
        assert!(mutable_unused_nested(&mut vector[Entry::None]) == 2);
        assert!(mutable_unused_nested(&mut vector[]) == 0);
    }
}

//# run 0x42::vector_patterns::run
