module 0x42::vector_pattern {
    fun classify(v: vector<u64>): u64 {
        match (v) {
            vector[] => 0,
            vector<u64>[x] => x,
            vector[...] => 1,
            vector[...rest] => rest.length(),
            vector[..., last] => last,
            vector[first, ...] => first,
            vector[first, ...middle, last] => first + middle.length() + last,
            vector[first, ..._, last] => first + last,
        }
    }

    fun bindings(v: vector<u64>): u64 {
        match (v) {
            all @ vector[mut first, ...mut rest, last] => {
                first = first+1;
                rest.push_back(last);
                all.length()+first+rest.length()
            },
            vector[0, ...] | vector[..., 0] => 0,
            _ => 1,
        }
    }

    fun nested(v: vector<vector<u64>>): u64 {
        match (v) {
            vector[vector[x, ...], ..., vector[..., y]] => x+y,
            _ => 0,
        }
    }
}
