use parking_lot::Mutex;
use std::sync::Arc;

fn main() {
    let lock = Arc::new(Mutex::new(0_i32));
    let target = Arc::clone(&lock);
    let callback = move || {
        let _held = target.lock();
    };
    let moved = callback;
    let boxed: Box<dyn Fn()> = Box::new(moved);
    let borrowed = &boxed;
    let _held = lock.lock();
    borrowed();
}
