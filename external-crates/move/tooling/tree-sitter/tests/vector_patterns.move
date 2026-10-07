module 0x42::vector_patterns {
    fun f(v: vector<u64>): u64 {
        match (v) {
            vector[] => 0,
            vector<u64>[x] => x,
            vector[...] => 1,
            vector[...rest] => rest.length(),
            vector[..., last] => last,
            vector[first, ...] => first,
            vector[first, ...middle, last] => first + middle.length() + last,
            vector[first, ..._, last] => first + last,
            all @ vector[mut first, ...mut middle, last] => all.length() + first + middle.length() + last,
            vector[0, ...] | vector[..., 0] => 0,
            vector[vector[x, ...], ..., vector[..., y]] => x + y,
        }
    }
}
