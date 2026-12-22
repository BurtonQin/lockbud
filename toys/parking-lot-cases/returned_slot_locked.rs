use parking_lot::Mutex;
use std::sync::Arc;

fn borrow_slot(slot: &mut Option<Box<dyn Fn()>>) -> &mut Option<Box<dyn Fn()>> {
    slot
}

fn main() {
    let lock = Arc::new(Mutex::new(0_i32));
    let target = Arc::clone(&lock);
    let mut slot: Option<Box<dyn Fn()>> = None;
    let output = borrow_slot(&mut slot);
    *output = Some(Box::new(move || {
        let _held = target.lock();
    }));
    let _held = lock.lock();
    (slot.as_ref().unwrap())();
}
