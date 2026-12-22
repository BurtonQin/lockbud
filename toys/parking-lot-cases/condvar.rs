use parking_lot::{Condvar, Mutex};
use std::{sync::Arc, thread};

struct Pair {
    ready: Mutex<bool>,
    condvar: Condvar,
    other: Mutex<i32>,
}

impl Pair {
    fn wait(&self) {
        let _held = self.other.lock();
        let mut ready = self.ready.lock();
        while !*ready {
            self.condvar.wait(&mut ready);
        }
    }

    fn notify(&self) {
        let _held = self.other.lock();
        let mut ready = self.ready.lock();
        *ready = true;
        self.condvar.notify_one();
    }
}

fn main() {
    let pair = Arc::new(Pair {
        ready: Mutex::new(false),
        condvar: Condvar::new(),
        other: Mutex::new(0),
    });
    let waiting_pair = Arc::clone(&pair);
    let waiter = thread::spawn(move || waiting_pair.wait());
    pair.notify();
    waiter.join().unwrap();
}
