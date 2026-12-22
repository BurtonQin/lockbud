mod callbacks;

use parking_lot::Mutex;
use std::sync::Arc;

fn main() {
    let lock = Arc::new(Mutex::new(0_i32));
    let target = Arc::clone(&lock);
    let _registration = callbacks::register(move || {
        let _held = target.lock();
    });
    let _held = lock.lock();
}
