use parking_lot::Mutex;
use std::sync::Arc;

fn main() {
    let lock = Arc::new(Mutex::new(0_i32));
    let target = Arc::clone(&lock);
    let mut callbacks: Vec<Box<dyn Fn()>> = Vec::new();
    callbacks.push(Box::new(move || {
        let _held = target.lock();
    }));
    let _held = lock.lock();
    callbacks[0]();
}
