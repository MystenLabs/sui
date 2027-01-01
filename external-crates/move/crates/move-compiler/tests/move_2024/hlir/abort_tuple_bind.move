module 0x42::m;

public fun let_abort() {
    let (_, _): (u64, u64) = abort 0;
}

public fun let_loop() {
    let (_, _): (u64, u64) = loop {};
}

public fun let_return(): u64 {
    let (_, _): (u64, u64) = return 1;
    2
}

public fun let_block() {
    let (_, _, _): (u64, u64, u64) = { abort 0 };
}

public fun assign_abort(): u64 {
    let (mut x, mut y) = (1u64, 2u64);
    (x, y) = abort 0;
    x + y
}
