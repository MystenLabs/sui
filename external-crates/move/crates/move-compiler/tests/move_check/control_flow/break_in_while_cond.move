address 0x42 {
module M {

    // A `break` in a `while` condition exits the enclosing `loop`, so that loop has a
    // break even though the break is not in the loop's body. This used to leave the code
    // after the loop as an empty, reachable block and ICE the CFG builder.
    fun t0() {
        let x = 0u64;
        loop {
            while (break) { x = x + 1; };
            x = x + 1;
        };
        let _ = x;
    }

    // The same, with the loop producing a value.
    fun t1(): u64 {
        let r = loop {
            while (break 7) {};
        };
        r
    }

    // And the same in tail position.
    fun t2(): u64 {
        loop {
            while (break 7) {};
        }
    }

}
}
