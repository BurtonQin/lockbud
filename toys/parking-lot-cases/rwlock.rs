use parking_lot::RwLock;

fn main() {
    let lock = RwLock::new(0_i32);
    let _read = lock.read();
    let _write = lock.write();
}
