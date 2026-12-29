//! Regression for issue #175: a closure that captures a local `Mutex` and
//! locks it again must be reported as DoubleLock when the enclosing
//! function already holds that mutex's guard.

use std::sync::Mutex;

fn main() {
    let m = Mutex::new(1i32);
    let a = m.lock().unwrap();
    let bump = || {
        *m.lock().unwrap() += 1;
    };
    bump();
    println!("{}", *a);
}