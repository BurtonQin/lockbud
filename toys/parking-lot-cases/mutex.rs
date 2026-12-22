use parking_lot::Mutex;

fn main() {
    let mutex = Mutex::new(0_i32);
    let _first = mutex.lock();
    let _second = mutex.lock();
}
