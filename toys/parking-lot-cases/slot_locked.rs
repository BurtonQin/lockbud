use parking_lot::Mutex;
use std::sync::Arc;

fn main() {
    let lock = Arc::new(Mutex::new(0_i32));
    let target = Arc::clone(&lock);
    let mut slot: Option<Box<dyn Fn()>> = None;
    let output = &mut slot;
    *output = Some(Box::new(move || {
        let _held = target.lock();
    }));
    let _held = lock.lock();
    (slot.as_ref().unwrap())();
}
