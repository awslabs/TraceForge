#![cfg(feature = "symbolic")]
//! Symbolic constraints and backward revisits: every consistent execution is
//! explored, and every explored execution has satisfiable constraints.

use std::sync::{Arc, Mutex};
use traceforge::{
    recv_tagged_msg_block, send_tagged_msg, symbolic, thread, verify, Config, SchedulePolicy,
};

fn config() -> Config {
    Config::builder()
        .with_policy(SchedulePolicy::LTR)
        .with_symbolic(true)
        .with_keep_going_after_error(true)
        .build()
}

/// The receiver reads 0 or 1 into `r`, then evaluates `x >= 0`, `x <= 0` and
/// `x != 0` for a symbolic `x`. Three outcomes are possible (`x = 0`, `x > 0`,
/// `x < 0`), so there are six executions. One of them (`r = 1`, `x = 0`)
/// violates the assertion.
#[test]
fn a_revisit_past_a_forced_constraint_is_explored() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_in = seen.clone();
    let stats = verify(config(), move || {
        let receiver = thread::spawn(|| {
            let r: u32 = recv_tagged_msg_block(|_, t| t == Some(1));
            let x: symbolic::SymExpr = recv_tagged_msg_block(|_, t| t == Some(2));
            let ge = symbolic::eval(x.clone().ge(symbolic::int_val(0)));
            let le = symbolic::eval(x.clone().le(symbolic::int_val(0)));
            let ne = symbolic::eval(x.equals(symbolic::int_val(0)).not());
            (r, ge, le, ne)
        });
        let receiver_id = receiver.thread().id();
        send_tagged_msg(receiver_id, 1, 0u32);
        let sender = thread::spawn(move || send_tagged_msg(receiver_id, 1, 1u32));
        send_tagged_msg(receiver_id, 2, symbolic::fresh_int());
        let out = receiver.join().unwrap();
        sender.join().unwrap();
        seen_in.lock().unwrap().push(out);
        let (r, _, _, ne) = out;
        traceforge::assert(r == 0 || ne);
    });

    let mut seen = seen.lock().unwrap().clone();
    seen.sort();
    assert_eq!(
        seen,
        vec![
            (0, false, true, true),
            (0, true, false, true),
            (0, true, true, false),
            (1, false, true, true),
            (1, true, false, true),
            (1, true, true, false),
        ]
    );
    // The failing execution is counted as blocked.
    assert_eq!((stats.execs, stats.block), (5, 1));
}
