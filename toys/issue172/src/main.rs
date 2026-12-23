//! Regression case for issue #172: the second lock is more than one call
//! away from the first. lockbud must report two DoubleLocks, both on the
//! `lock()` in `bump`: `main` reaches it through `forward` while holding
//! `m`, and through the closure `apply` while holding `n`.
use std::sync::Mutex;

fn bump(m: &Mutex<i32>) {
    let mut g = m.lock().unwrap();
    *g += 1;
}

#[inline(never)]
fn forward(m: &Mutex<i32>) {
    bump(m)
}

fn main() {
    let m = Mutex::new(0i32);
    let a = m.lock().unwrap();
    forward(&m);
    println!("{}", *a);

    let n = Mutex::new(0i32);
    let b = n.lock().unwrap();
    let apply = |x: &Mutex<i32>| bump(x);
    apply(&n);
    println!("{}", *b);
}
