#[allow(ide_path_autocomplete,ide_dot_autocomplete)]
module 0x42::missing_match_vector {
    public fun missing_suffix(v: vector<u64>): u64 {
        match (v) {
            vector[] => 0,
            vector[0, ...] => 1,
        }
    }

    public fun missing_long(v: vector<u64>): u64 {
        match (v) {
            vector[] => 0,
            vector[_] => 1,
        }
    }
}
