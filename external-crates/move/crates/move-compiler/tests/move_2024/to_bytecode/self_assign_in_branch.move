module 0x42::m;

public fun if_self_assign(c: bool, mut x: u64): u64 {
    if (c) x = x;
    x
}

public fun if_else_self_assign(c: bool, mut x: u64): u64 {
    if (c) x = x else x = x;
    x
}

public fun loop_self_assign(mut x: u64): u64 {
    let mut i = 0u64;
    while (i < 3) {
        x = x;
        i = i + 1;
    };
    x
}
