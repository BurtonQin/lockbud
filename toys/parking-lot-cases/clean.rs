use parking_lot::{Condvar, Mutex, RwLock};
use std::{sync::Arc, thread};

fn main() {
    let lock = RwLock::new(0_i32);
    {
        let _read = lock.read();
    }
    {
        let _write = lock.write();
    }
    let pair = Arc::new((Mutex::new(false), Condvar::new()));
    let waiting_pair = Arc::clone(&pair);
    let waiter = thread::spawn(move || {
        let mut ready = waiting_pair.0.lock();
        while !*ready {
            waiting_pair.1.wait(&mut ready);
        }
    });
    let mut ready = pair.0.lock();
    *ready = true;
    pair.1.notify_one();
    drop(ready);
    waiter.join().unwrap();
}
