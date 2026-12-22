//! Denotes Condvar APIs in std and parking_lot.
//!
//! 1. std::Condvar::wait.*(&Condvar, MutexGuard,.*) -> MutexGuard
//! 2. std::Condvar::notify.*(&Condvar)
//! 3. parking_lot::Condvar::wait.*(&Condvar, &mut MutexGuard,.*)
//! 4. parking_lot::Condvar::notify.*(&Condvar)
use rustc_middle::ty::{self, Instance, TyCtxt};

#[derive(Clone, Copy, Debug)]
pub enum CondvarApi {
    Std(StdCondvarApi),
    ParkingLot(ParkingLotCondvarApi),
}

impl CondvarApi {
    pub fn from_instance<'tcx>(instance: &Instance<'tcx>, tcx: TyCtxt<'tcx>) -> Option<Self> {
        let path = tcx.def_path_str_with_args(instance.def_id(), instance.args);
        let std_condvar = "std::sync::Condvar::";
        let parking_lot_condvar = "parking_lot::Condvar::";
        if path.starts_with(std_condvar) {
            let tail = &path.as_bytes()[std_condvar.len()..];
            let std_condvar_api = if tail.starts_with("wait::".as_bytes()) {
                StdCondvarApi::Wait(StdWait::Wait)
            } else if tail.starts_with("wait_timeout::".as_bytes()) {
                StdCondvarApi::Wait(StdWait::WaitTimeout)
            } else if tail.starts_with("wait_timeout_ms::".as_bytes()) {
                StdCondvarApi::Wait(StdWait::WaitTimeoutMs)
            } else if tail.starts_with("wait_timeout_while::".as_bytes()) {
                StdCondvarApi::Wait(StdWait::WaitTimeoutWhile)
            } else if tail.starts_with("wait_while::".as_bytes()) {
                StdCondvarApi::Wait(StdWait::WaitWhile)
            } else if tail == "notify_all".as_bytes() {
                StdCondvarApi::Notify(StdNotify::NotifyAll)
            } else if tail == "notify_one".as_bytes() {
                StdCondvarApi::Notify(StdNotify::NotifyOne)
            } else {
                return None;
            };
            Some(CondvarApi::Std(std_condvar_api))
        } else if path.starts_with(parking_lot_condvar) || is_lock_api_condvar(instance, tcx) {
            let method = tcx.item_name(instance.def_id());
            let parking_lot_condvar_api = match method.as_str() {
                "wait" => ParkingLotCondvarApi::Wait(ParkingLotWait::Wait),
                "wait_for" => ParkingLotCondvarApi::Wait(ParkingLotWait::WaitFor),
                "wait_until" => ParkingLotCondvarApi::Wait(ParkingLotWait::WaitUntil),
                "wait_while" => ParkingLotCondvarApi::Wait(ParkingLotWait::WaitWhile),
                "wait_while_for" => ParkingLotCondvarApi::Wait(ParkingLotWait::WaitWhileFor),
                "wait_while_until" => ParkingLotCondvarApi::Wait(ParkingLotWait::WaitWhileUntil),
                "notify_all" => ParkingLotCondvarApi::Notify(ParkingLotNotify::NotifyAll),
                "notify_one" => ParkingLotCondvarApi::Notify(ParkingLotNotify::NotifyOne),
                _ => return None,
            };
            Some(CondvarApi::ParkingLot(parking_lot_condvar_api))
        } else {
            None
        }
    }
}

// Since parking_lot 0.13, Condvar methods belong to the generic lock_api type.
// Identify its defining crate and ADT rather than its printed generic arguments.
fn is_lock_api_condvar<'tcx>(instance: &Instance<'tcx>, tcx: TyCtxt<'tcx>) -> bool {
    let Some(impl_id) = tcx.impl_of_assoc(instance.def_id()) else {
        return false;
    };
    let self_ty = tcx.normalize_erasing_regions(
        ty::TypingEnv::fully_monomorphized(),
        tcx.type_of(impl_id).instantiate(tcx, instance.args),
    );
    let ty::Adt(adt, _) = self_ty.kind() else {
        return false;
    };
    tcx.crate_name(adt.did().krate).as_str() == "lock_api"
        && tcx.item_name(adt.did()).as_str() == "Condvar"
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug)]
pub enum StdCondvarApi {
    Wait(StdWait),
    Notify(StdNotify),
}

#[derive(Clone, Copy, Debug)]
pub enum StdWait {
    Wait,
    WaitTimeout,
    WaitTimeoutMs,
    WaitTimeoutWhile,
    WaitWhile,
}

#[derive(Clone, Copy, Debug)]
pub enum StdNotify {
    NotifyAll,
    NotifyOne,
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug)]
pub enum ParkingLotCondvarApi {
    Wait(ParkingLotWait),
    Notify(ParkingLotNotify),
}

#[derive(Clone, Copy, Debug)]
pub enum ParkingLotWait {
    Wait,
    WaitFor,
    WaitUntil,
    WaitWhile,
    WaitWhileFor,
    WaitWhileUntil,
}

#[derive(Clone, Copy, Debug)]
pub enum ParkingLotNotify {
    NotifyAll,
    NotifyOne,
}
