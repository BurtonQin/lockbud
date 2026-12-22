pub fn register<F: Fn()>(callback: F) -> F {
    callback();
    callback
}
