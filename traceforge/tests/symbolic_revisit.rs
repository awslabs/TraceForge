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

/// Two threads evaluate the complementary constraints `x > 0` and `x <= 0`, so
/// exactly one of them holds. The second then sends the message that revisits
/// the receive of `r`. Its own outcome survives the revisit, the first
/// thread's is evaluated again, and the two must still not contradict.
#[test]
fn constraints_kept_by_a_revisit_bind_the_other_threads() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_in = seen.clone();
    let stats = verify(config(), move || {
        let receiver = thread::spawn(|| -> u32 { recv_tagged_msg_block(|_, t| t == Some(1)) });
        let receiver_id = receiver.thread().id();
        let positive = thread::spawn(|| {
            let x: symbolic::SymExpr = recv_tagged_msg_block(|_, t| t == Some(2));
            symbolic::eval(x.gt(symbolic::int_val(0)))
        });
        let non_positive = thread::spawn(move || {
            let x: symbolic::SymExpr = recv_tagged_msg_block(|_, t| t == Some(2));
            let holds = symbolic::eval(x.le(symbolic::int_val(0)));
            send_tagged_msg(receiver_id, 1, 1u32);
            holds
        });
        send_tagged_msg(receiver_id, 1, 0u32);
        let x = symbolic::fresh_int();
        send_tagged_msg(positive.thread().id(), 2, x.clone());
        send_tagged_msg(non_positive.thread().id(), 2, x);
        let out = (
            receiver.join().unwrap(),
            positive.join().unwrap(),
            non_positive.join().unwrap(),
        );
        seen_in.lock().unwrap().push(out);
    });

    let mut seen = seen.lock().unwrap().clone();
    seen.sort();
    assert_eq!(
        seen,
        vec![
            (0, false, true),
            (0, true, false),
            (1, false, true),
            (1, true, false),
        ]
    );
    assert_eq!((stats.execs, stats.block), (4, 0));
}
