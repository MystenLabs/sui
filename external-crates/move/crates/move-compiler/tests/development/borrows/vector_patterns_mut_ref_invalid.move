module 0x42::vector_patterns_mut_ref_invalid {
    fun mutable_two_live(v: &mut vector<u64>) {
        match (v) {
            vector[x, y, ...] => {
                *x = *x + 10;
                *y = *y + 20;
            },
            _ => (),
        }
    }
}
