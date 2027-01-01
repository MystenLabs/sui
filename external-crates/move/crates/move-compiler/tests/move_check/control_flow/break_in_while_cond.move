address 0x42 {
module M {

    // A `break` in a `while` condition exits the enclosing `loop`, so that loop can be
    // exited even though the break is not in the loop's body. The loop used to be
    // recomputed as having no break, which dropped everything after it; the loop's exit
    // stayed an empty but reachable block and the CFG builder panicked unwrapping it.

    // Unit `loop` in tail position.
    fun t0() {
        loop { while (break) {} }
    }

    // Loop in value position.
    fun t1(): u64 {
        let r = loop { while (break 7) {} };
        r
    }

    // Value-producing `loop` in tail position.
    fun t2(): u64 {
        loop { while (break 7) {} }
    }

}
}
