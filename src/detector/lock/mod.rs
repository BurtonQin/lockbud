//! DeadlockDetector: detects doublelock and conflictlock.
extern crate rustc_data_structures;
extern crate rustc_span;

pub mod report;
use super::report::{Report, ReportContent};
use report::DeadlockDiagnosis;

use crate::analysis::callgraph::{CallGraph, CallGraphNode, InstanceId};
use crate::analysis::defuse::{categorize, find_uses, DefUse};
use crate::analysis::pointsto::{AliasAnalysis, AliasId, ApproximateAliasKind};
use crate::interest::concurrency::condvar::{CondvarApi, ParkingLotCondvarApi, StdCondvarApi};
use crate::interest::concurrency::lock::{
    DeadlockPossibility, LockGuardCollector, LockGuardId, LockGuardMap, LockGuardTy,
};

use petgraph::algo;
use petgraph::dot::{Config, Dot};
use petgraph::graph::NodeIndex;

use petgraph::visit::{depth_first_search, Control, DfsEvent, EdgeRef, IntoNodeReferences};
use petgraph::{Directed, Direction, Graph};

use rustc_data_structures::fx::{FxHashMap, FxHashSet};
use rustc_middle::mir::visit::{PlaceContext, Visitor};
use rustc_middle::mir::{
    BasicBlock, Body, Local, Location, Operand, Place, Rvalue, StatementKind, Terminator,
    TerminatorKind,
};
use rustc_middle::ty::{TyCtxt, TypingEnv};

use std::collections::{BTreeSet, VecDeque};

use self::report::{CondvarDeadlockDiagnosis, WaitNotifyLocks};

#[derive(Clone, Debug, Default)]
struct LiveLockGuards(FxHashSet<LockGuardId>);

impl LiveLockGuards {
    fn insert(&mut self, lockguard_id: LockGuardId) -> bool {
        self.0.insert(lockguard_id)
    }
    fn raw_lockguard_ids(&self) -> &FxHashSet<LockGuardId> {
        &self.0
    }
    // self = self \ other, if changed return true
    fn difference_in_place(&mut self, other: &Self) -> bool {
        let old_len = self.0.len();
        for id in &other.0 {
            self.0.remove(id);
        }
        old_len != self.0.len()
    }
    // self = self U other, if changed return true
    fn union_in_place(&mut self, other: Self) -> bool {
        let old_len = self.0.len();
        self.0.extend(other.0);
        old_len != self.0.len()
    }
}

type LockGuardsBeforeCallSites = FxHashMap<(InstanceId, Location), LiveLockGuards>;

// Follow the value through moves, borrows, containers, and call results. A type
// comparison alone loses closures after Box<dyn Fn()> coercions.
struct ClosureValueFlow<'a, 'tcx> {
    body: &'a Body<'tcx>,
    tcx: TyCtxt<'tcx>,
    destination: Option<Local>,
    successors: FxHashMap<Local, FxHashSet<Local>>,
}

impl<'tcx> Visitor<'tcx> for ClosureValueFlow<'_, 'tcx> {
    fn visit_assign(&mut self, place: &Place<'tcx>, rvalue: &Rvalue<'tcx>, location: Location) {
        self.destination = Some(place.local);
        self.visit_rvalue(rvalue, location);
        if let Rvalue::Ref(_, _, referent) | Rvalue::RawPtr(_, referent) = rvalue {
            // Stores through a borrow update the value in its referent.
            self.successors
                .entry(place.local)
                .or_default()
                .insert(referent.local);
        }
        self.destination = None;
    }

    fn visit_local(&mut self, local: Local, context: PlaceContext, _location: Location) {
        if let Some(destination) = self.destination {
            if matches!(categorize(context), Some(DefUse::Use)) {
                self.successors
                    .entry(local)
                    .or_default()
                    .insert(destination);
            }
        }
    }

    fn visit_terminator(&mut self, terminator: &Terminator<'tcx>, location: Location) {
        if let TerminatorKind::Call {
            args,
            func,
            destination,
            ..
        } = &terminator.kind
        {
            let locals: Vec<_> = args
                .iter()
                .map(|arg| &arg.node)
                .chain(std::iter::once(func))
                .filter_map(|operand| operand.place().map(|place| place.local))
                .collect();
            // An opaque call may retain an argument in another argument's
            // container, even when its return value is unit.
            for source in &locals {
                let successors = self.successors.entry(*source).or_default();
                successors.insert(destination.local);
                successors.extend(locals.iter().copied());
            }
            if matches!(
                destination.ty(self.body, self.tcx).ty.kind(),
                rustc_middle::ty::Ref(..) | rustc_middle::ty::RawPtr(..)
            ) {
                // A returned borrow can be used to store into an input container.
                self.successors
                    .entry(destination.local)
                    .or_default()
                    .extend(locals);
            }
        }
        self.super_terminator(terminator, location);
    }
}

fn closure_use_sites<'tcx>(
    body: &Body<'tcx>,
    closure: Local,
    tcx: TyCtxt<'tcx>,
) -> BTreeSet<Location> {
    let mut flow = ClosureValueFlow {
        body,
        tcx,
        destination: None,
        successors: FxHashMap::default(),
    };
    flow.visit_body(body);
    let mut aliases = FxHashSet::default();
    let mut worklist = VecDeque::from([closure]);
    while let Some(local) = worklist.pop_front() {
        if !aliases.insert(local) {
            continue;
        }
        if let Some(successors) = flow.successors.get(&local) {
            worklist.extend(successors.iter().copied());
        }
    }
    aliases
        .into_iter()
        .flat_map(|local| find_uses(body, local))
        .collect()
}

/// Detect doublelock and conflictlock.
pub struct DeadlockDetector<'tcx> {
    tcx: TyCtxt<'tcx>,
    typing_env: TypingEnv<'tcx>,
    pub lockguard_relations: FxHashSet<(LockGuardId, LockGuardId)>,
}

impl<'tcx> DeadlockDetector<'tcx> {
    pub fn new(tcx: TyCtxt<'tcx>, typing_env: TypingEnv<'tcx>) -> Self {
        Self {
            tcx,
            typing_env,
            lockguard_relations: Default::default(),
        }
    }

    fn collect_lockguards(
        &self,
        callgraph: &CallGraph<'tcx>,
    ) -> FxHashMap<InstanceId, LockGuardMap<'tcx>> {
        let mut lockguards = FxHashMap::default();
        for (instance_id, node) in callgraph.graph.node_references() {
            let instance = match node {
                CallGraphNode::WithBody(instance) => instance,
                _ => continue,
            };
            // Only analyze local fn with body
            if !instance.def_id().is_local() {
                continue;
            }
            let body = self.tcx.instance_mir(instance.def);
            let mut lockguard_collector =
                LockGuardCollector::new(instance_id, instance, body, self.tcx, self.typing_env);
            lockguard_collector.analyze();
            if !lockguard_collector.lockguards.is_empty() {
                lockguards.insert(instance_id, lockguard_collector.lockguards);
            }
        }
        lockguards
    }

    /// Collect condvar APIs.
    /// Return the condvar API's InstanceId and kind.
    fn collect_condvars(&self, callgraph: &CallGraph<'tcx>) -> FxHashMap<InstanceId, CondvarApi> {
        callgraph
            .graph
            .node_references()
            .filter_map(|(instance_id, node)| {
                CondvarApi::from_instance(node.instance(), self.tcx)
                    .map(|condvar_api| (instance_id, condvar_api))
            })
            .collect()
    }

    /// Detect deadlock inter-procedurally and returns bug report.
    pub fn detect<'a>(
        &mut self,
        callgraph: &'a CallGraph<'tcx>,
        alias_analysis: &mut AliasAnalysis<'a, 'tcx>,
    ) -> Vec<Report> {
        let lockguards = self.collect_lockguards(callgraph);
        let condvar_apis = self.collect_condvars(callgraph);
        let mut lockguards_before_condvar_apis: FxHashMap<InstanceId, LockGuardsBeforeCallSites> =
            condvar_apis
                .keys()
                .map(|instance_id| (*instance_id, FxHashMap::default()))
                .collect();
        // Init `worklist` with all the `InstanceId`s
        let mut worklist = callgraph
            .graph
            .node_references()
            .map(|(instance_id, _)| instance_id)
            .collect::<VecDeque<_>>();
        // `contexts` records live lockguards before calling each instance, init empty
        let mut contexts = worklist
            .iter()
            .copied()
            .map(|id| (id, LiveLockGuards::default()))
            .collect::<FxHashMap<_, _>>();
        // The fixed-point algorithm
        while let Some(id) = worklist.pop_front() {
            if let Some(lockguard_info) = lockguards.get(&id) {
                let instance = match callgraph.index_to_instance(id).unwrap() {
                    CallGraphNode::WithBody(instance) => instance,
                    _ => continue,
                };
                let body = self.tcx.instance_mir(instance.def);
                let context = contexts[&id].clone();
                let states = self.intraproc_gen_kill(id, body, &context, lockguard_info);
                for edge in callgraph.graph.edges_directed(id, Direction::Outgoing) {
                    let callee = edge.target();
                    for callsite in edge.weight() {
                        if let Some(loc) = callsite.location() {
                            // The caller's guards are not held by a spawned
                            // thread: keep them from leaking through the
                            // spawn machinery into the closure's context
                            // (#106).
                            if callgraph.is_spawn_like(callee) {
                                continue;
                            }
                            let callsite_state = states[&loc].clone();
                            let changed = contexts
                                .get_mut(&callee)
                                .unwrap()
                                .union_in_place(callsite_state);
                            if changed {
                                worklist.push_back(callee);
                            }
                            if condvar_apis.contains_key(&callee) {
                                lockguards_before_condvar_apis
                                    .entry(callee)
                                    .or_default()
                                    .entry((id, loc))
                                    .or_default()
                                    .union_in_place(states[&loc].clone());
                            }
                        } else if let crate::analysis::callgraph::CallSiteLocation::ClosureDef(
                            closure_local,
                            None,
                        ) = callsite
                        {
                            // A closure observes guards live at its use sites; a closure
                            // spawned on another thread only owns the guards
                            // moved into its captures (#106).
                            let mut closure_context = LiveLockGuards::default();
                            if callgraph.is_spawned_closure(callee) {
                                for (_dest, rvalue) in assignments_to_local(body, *closure_local) {
                                    if let Rvalue::Aggregate(_, ops) = rvalue {
                                        for op in ops.iter() {
                                            if let Operand::Move(place) = op {
                                                if place.projection.is_empty() {
                                                    let guard_id =
                                                        LockGuardId::new(id, place.local);
                                                    if lockguard_info.contains_key(&guard_id) {
                                                        closure_context.insert(guard_id);
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            } else {
                                for location in closure_use_sites(body, *closure_local, self.tcx) {
                                    if let Some(state) = states.get(&location) {
                                        closure_context.union_in_place(state.clone());
                                    }
                                }
                            }
                            let changed = contexts
                                .get_mut(&callee)
                                .unwrap()
                                .union_in_place(closure_context.clone());
                            if changed {
                                worklist.push_back(callee);
                            }
                            if condvar_apis.contains_key(&callee) {
                                lockguards_before_condvar_apis
                                    .entry(callee)
                                    .or_default()
                                    .entry((id, Location::START))
                                    .or_default()
                                    .union_in_place(closure_context);
                            }
                        }
                    }
                }
            } else {
                for edge in callgraph.graph.edges_directed(id, Direction::Outgoing) {
                    let callee = edge.target();
                    let context = contexts[&id].clone();
                    let changed = contexts.get_mut(&callee).unwrap().union_in_place(context);
                    if changed {
                        worklist.push_back(callee);
                    }
                    if condvar_apis.contains_key(&callee) {
                        for callsite in edge.weight() {
                            if let Some(loc) = callsite.location() {
                                lockguards_before_condvar_apis
                                    .entry(callee)
                                    .or_default()
                                    .entry((id, loc))
                                    .or_default()
                                    .union_in_place(contexts[&id].clone());
                            }
                        }
                    }
                }
            }
        }

        // Get lockguard info
        let mut info = FxHashMap::default();
        for (_, map) in lockguards.into_iter() {
            info.extend(map);
        }

        let mut reports = self.detect_deadlock(&info, callgraph, alias_analysis);
        if !lockguards_before_condvar_apis.is_empty() {
            reports.extend(self.detect_condvar_misuse(
                &lockguards_before_condvar_apis,
                &condvar_apis,
                &info,
                callgraph,
                alias_analysis,
            ));
        }
        reports
    }

    /// Detect condvar misuse.
    /// First collect Condvar APIs info: callsites to (Condvar, MutexGuard)
    /// - std::sync::Condvar::wait(&Condvar, MutexGuard) -> MutexGuard
    /// - std::sync::Condvar::notify(&Condvar)
    /// - parking_lot::Condvar::wait(&Condvar, &mut MutexGuard)
    /// - parking_lot::Condvar::notify(&Condvar)
    ///
    /// Then match `wait` and `notify` if their Condvars alias with each other.
    /// Finally check LiveLockGuards before `wait` and `notify`:
    /// if they have aliasing LockGuards that are not aliased with MutexGuard in `wait` then possibly deadlock
    /// else if LiveLockGuards before `notify` does not contain a LockGuard aliasing with
    /// the MutexLock in `wait`, then possibly missing lock before notify.
    /// Note that the `missing lock` warning is imprecise because the rule rigidly follows the
    /// Condvar example code. In fact, it is correct as long as there is a LockGuard aliasing with
    /// the MutexGuard in `wait` that dominates `notify`.
    /// TODO(boqin): check if an aliased MutexGuard dominates `notify` instead.
    fn detect_condvar_misuse<'a>(
        &self,
        lockguards_before_condvar_apis: &FxHashMap<InstanceId, LockGuardsBeforeCallSites>,
        condvar_apis: &FxHashMap<InstanceId, CondvarApi>,
        lockguards: &LockGuardMap<'tcx>,
        callgraph: &'a CallGraph<'tcx>,
        alias_analysis: &mut AliasAnalysis<'a, 'tcx>,
    ) -> Vec<Report> {
        let mut reports = Vec::new();
        // Collect Condvar API info
        // callee_instance -> (Caller, Location, Callee) -> (&Condvar, MutexGuard)
        let mut std_notify = FxHashMap::default();
        // callee_instance -> (Caller, Location, Callee) -> &Condvar
        let mut std_wait = FxHashMap::default();
        // callee_instance -> (Caller, Location, Callee) -> (&Condvar, &mut MutexGuard)
        let mut parking_lot_notify = FxHashMap::default();
        // callee_instance -> (Caller, Location, Callee) -> &Condvar
        let mut parking_lot_wait = FxHashMap::default();
        for (callee_id, callsite_lockguards) in lockguards_before_condvar_apis {
            let condvar_api = condvar_apis.get(callee_id).unwrap();
            for (caller_id, loc) in callsite_lockguards.keys() {
                let body = self.tcx.instance_mir(
                    callgraph
                        .index_to_instance(*caller_id)
                        .unwrap()
                        .instance()
                        .def,
                );
                let term = body[loc.block].terminator();
                let args = match &term.kind {
                    TerminatorKind::Call { func: _, args, .. } => args.clone(),
                    _ => continue,
                };
                match condvar_api {
                    CondvarApi::Std(StdCondvarApi::Wait(_)) => {
                        if let (Some(condvar_ref), Some(mutex_guard)) =
                            (args[0].node.place(), args[1].node.place())
                        {
                            // callsite -> (&Condvar, MutexGuard)
                            std_wait.insert(
                                (*caller_id, *loc, *callee_id),
                                (
                                    AliasId {
                                        instance_id: *caller_id,
                                        local: condvar_ref.local,
                                    },
                                    AliasId {
                                        instance_id: *caller_id,
                                        local: mutex_guard.local,
                                    },
                                ),
                            );
                        }
                    }
                    CondvarApi::ParkingLot(ParkingLotCondvarApi::Wait(_)) => {
                        if let (Some(condvar_ref), Some(mutex_guard_ref)) =
                            (args[0].node.place(), args[1].node.place())
                        {
                            // callsite -> (&Condvar, &mut MutexGuard)
                            parking_lot_wait.insert(
                                (*caller_id, *loc, *callee_id),
                                (
                                    AliasId {
                                        instance_id: *caller_id,
                                        local: condvar_ref.local,
                                    },
                                    AliasId {
                                        instance_id: *caller_id,
                                        local: mutex_guard_ref.local,
                                    },
                                ),
                            );
                        }
                    }
                    CondvarApi::Std(StdCondvarApi::Notify(_)) => {
                        if let Some(condvar_ref) = args[0].node.place() {
                            // callsite -> &Condvar
                            std_notify.insert(
                                (*caller_id, *loc, *callee_id),
                                AliasId {
                                    instance_id: *caller_id,
                                    local: condvar_ref.local,
                                },
                            );
                        }
                    }
                    CondvarApi::ParkingLot(ParkingLotCondvarApi::Notify(_)) => {
                        if let Some(condvar_ref) = args[0].node.place() {
                            // callsite -> &Condvar
                            parking_lot_notify.insert(
                                (*caller_id, *loc, *callee_id),
                                AliasId {
                                    instance_id: *caller_id,
                                    local: condvar_ref.local,
                                },
                            );
                        }
                    }
                }
            }
        }
        // Check std::sync::Condvar
        for ((caller_id1, loc1, callee_id1), (condvar_ref1, mutex_guard1)) in std_wait.iter() {
            for ((caller_id2, loc2, callee_id2), condvar_ref2) in std_notify.iter() {
                let res = alias_analysis.alias(*condvar_ref1, *condvar_ref2);
                match res {
                    ApproximateAliasKind::Possibly | ApproximateAliasKind::Probably => {
                        // live1: LiveLockGuards before `wait`
                        // live2: LiveLockGuards before `notify`
                        let live1 = lockguards_before_condvar_apis
                            .get(callee_id1)
                            .and_then(|cs| cs.get(&(*caller_id1, *loc1)));
                        let live2 = lockguards_before_condvar_apis
                            .get(callee_id2)
                            .and_then(|cs| cs.get(&(*caller_id2, *loc2)));
                        match (live1, live2) {
                            (Some(live1), Some(live2)) => {
                                // aliased_pairs = {(l1, l2) | (l1, l2) in live1 X live2 and alias(l1, l2)}
                                let live1 = live1.raw_lockguard_ids().iter();
                                let live2 = live2.raw_lockguard_ids().iter();
                                let cartesian_product =
                                    live2.flat_map(|g2| live1.clone().map(move |g1| (*g1, *g2)));
                                let aliased_pairs = cartesian_product
                                    .filter(|(g1, g2)| {
                                        alias_analysis.alias((*g1).into(), (*g2).into())
                                            > ApproximateAliasKind::Unlikely
                                            && deadlock_possibility(
                                                g1,
                                                g2,
                                                lockguards,
                                                alias_analysis,
                                            )
                                            .0 > DeadlockPossibility::Unlikely
                                    })
                                    .collect::<Vec<_>>();
                                // exists (g1, g2) in aliased_pairs: alias(g2, mutex_guard1)
                                // LockGuard pairs that do not alias with MutexGuard in `wait`
                                let mut no_mutex_guards = Vec::new();
                                for (g1, g2) in aliased_pairs.iter() {
                                    if AliasId::from(*g1) != *mutex_guard1 {
                                        no_mutex_guards.push((g1, g2));
                                    }
                                }
                                if !no_mutex_guards.is_empty() {
                                    let diagnosis = diagnose_condvar_deadlock(
                                        (*caller_id1, *loc1),
                                        (*caller_id2, *loc2),
                                        true,
                                        &no_mutex_guards,
                                        lockguards,
                                        callgraph,
                                        self.tcx,
                                    );
                                    let content = ReportContent::new(
                                        "Deadlock before Condvar::wait and notify".to_owned(),
                                        "Possibly".to_owned(),
                                        diagnosis,
                                        "The same lock before Condvar::wait and notify".to_owned(),
                                    );
                                    let report = Report::CondvarDeadlock(content);
                                    reports.push(report);
                                }
                            }
                            (Some(_), None) => {}
                            _ => {
                                // There must be a MutexGuard before `wait`.
                                unreachable!()
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        // Check parking_lot::Condvar
        for ((caller_id1, loc1, callee_id1), (condvar_ref1, mutex_guard1)) in
            parking_lot_wait.iter()
        {
            for ((caller_id2, loc2, callee_id2), condvar_ref2) in parking_lot_notify.iter() {
                let res = alias_analysis.alias(*condvar_ref1, *condvar_ref2);
                match res {
                    ApproximateAliasKind::Possibly | ApproximateAliasKind::Probably => {
                        // live1: LiveLockGuards before `wait`
                        // live2: LiveLockGuards before `notify`
                        let live1 = lockguards_before_condvar_apis
                            .get(callee_id1)
                            .and_then(|cs| cs.get(&(*caller_id1, *loc1)));
                        let live2 = lockguards_before_condvar_apis
                            .get(callee_id2)
                            .and_then(|cs| cs.get(&(*caller_id2, *loc2)));
                        match (live1, live2) {
                            (Some(live1), Some(live2)) => {
                                // aliased_pairs = {(l1, l2) | (l1, l2) in live1 X live2 and alias(l1, l2)}
                                let live1 = live1.raw_lockguard_ids().iter();
                                let live2 = live2.raw_lockguard_ids().iter();
                                let cartesian_product =
                                    live2.flat_map(|g2| live1.clone().map(move |g1| (*g1, *g2)));
                                let aliased_pairs = cartesian_product
                                    .filter(|(g1, g2)| {
                                        alias_analysis.alias((*g1).into(), (*g2).into())
                                            > ApproximateAliasKind::Unlikely
                                            && deadlock_possibility(
                                                g1,
                                                g2,
                                                lockguards,
                                                alias_analysis,
                                            )
                                            .0 > DeadlockPossibility::Unlikely
                                    })
                                    .collect::<Vec<_>>();
                                // exists (g1, g2) in aliased_pairs: alias(g2, mutex_guard1)
                                // LockGuard pairs that do not alias with MutexGuard in `wait`
                                let mut no_mutex_guards = Vec::new();
                                for (g1, g2) in aliased_pairs.iter() {
                                    if !matches!(
                                        alias_analysis.points_to(*mutex_guard1, AliasId::from(*g1)),
                                        ApproximateAliasKind::Possibly
                                            | ApproximateAliasKind::Probably
                                    ) {
                                        no_mutex_guards.push((g1, g2));
                                    }
                                }
                                if !no_mutex_guards.is_empty() {
                                    let diagnosis = diagnose_condvar_deadlock(
                                        (*caller_id1, *loc1),
                                        (*caller_id2, *loc2),
                                        false,
                                        &no_mutex_guards,
                                        lockguards,
                                        callgraph,
                                        self.tcx,
                                    );
                                    let content = ReportContent::new(
                                        "Deadlock before Condvar::wait and notify".to_owned(),
                                        "Possibly".to_owned(),
                                        diagnosis,
                                        "The same lock before Condvar::wait and notify".to_owned(),
                                    );
                                    let report = Report::CondvarDeadlock(content);
                                    reports.push(report);
                                }
                            }
                            (Some(_), None) => {}
                            _ => {
                                // There must be a MutexGuard before `wait`.
                                unreachable!()
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        reports
    }

    /// Collect gen/kill info for related locations.
    fn gen_kill_locations(
        lockguard_map: &LockGuardMap<'tcx>,
    ) -> (
        FxHashMap<Location, LiveLockGuards>,
        FxHashMap<Location, LiveLockGuards>,
    ) {
        let mut gen_map: FxHashMap<Location, LiveLockGuards> = Default::default();
        let mut kill_map: FxHashMap<Location, LiveLockGuards> = Default::default();
        for (id, info) in lockguard_map {
            for loc in &info.gen_locs {
                gen_map.entry(*loc).or_default().insert(*id);
            }
            for loc in &info.kill_locs {
                kill_map.entry(*loc).or_default().insert(*id);
            }
        }
        (gen_map, kill_map)
    }

    /// state' = state \ kill U gen
    /// return lockguard relation(a, b) where a is still live when b becomes live.
    fn apply_gen_kill(
        state: &mut LiveLockGuards,
        gen: Option<&LiveLockGuards>,
        kill: Option<&LiveLockGuards>,
    ) -> FxHashSet<(LockGuardId, LockGuardId)> {
        // First kill, then gen
        if let Some(kill) = kill {
            state.difference_in_place(kill);
        }
        let mut relations = FxHashSet::default();
        if let Some(gen) = gen {
            for s in state.raw_lockguard_ids() {
                for g in gen.raw_lockguard_ids() {
                    relations.insert((*s, *g));
                }
            }
            state.union_in_place(gen.clone());
        }
        relations
    }

    /// Apply Gen/Kill to get live lockguards for each location in the same fn.
    fn intraproc_gen_kill(
        &mut self,
        instance_id: InstanceId,
        body: &'tcx Body<'tcx>,
        context: &LiveLockGuards,
        lockguard_info: &LockGuardMap<'tcx>,
    ) -> FxHashMap<Location, LiveLockGuards> {
        let (gen_map, kill_map) = Self::gen_kill_locations(lockguard_info);
        // Guards passed by value as `copy` call arguments die on the
        // normal-return edge of that call, but stay live on unwind (#121).
        let mut copy_arg_kill_map: FxHashMap<Location, FxHashSet<LockGuardId>> =
            FxHashMap::default();
        for (id, info) in lockguard_info {
            if id.instance_id != instance_id {
                continue;
            }
            for loc in &info.copy_arg_kill_locs {
                copy_arg_kill_map.entry(*loc).or_default().insert(*id);
            }
        }
        let mut worklist: VecDeque<Location> = Default::default();
        for (bb, bb_data) in body.basic_blocks.iter_enumerated() {
            for stmt_idx in 0..bb_data.statements.len() + 1 {
                worklist.push_back(Location {
                    block: bb,
                    statement_index: stmt_idx,
                });
            }
        }
        let mut states: FxHashMap<Location, LiveLockGuards> = worklist
            .iter()
            .copied()
            .map(|loc| (loc, LiveLockGuards::default()))
            .collect();
        *states.get_mut(&Location::START).unwrap() = context.clone();
        while let Some(loc) = worklist.pop_front() {
            let mut after = states[&loc].clone();
            let relation = Self::apply_gen_kill(&mut after, gen_map.get(&loc), kill_map.get(&loc));
            self.lockguard_relations.extend(relation);
            let term_loc = body.terminator_loc(loc.block);
            if loc != term_loc {
                // if not terminator
                let succ = loc.successor_within_block();
                // check lockguard relations
                // union and reprocess if changed
                let changed = states.get_mut(&succ).unwrap().union_in_place(after);
                if changed {
                    worklist.push_back(succ);
                }
            } else {
                // if is terminator
                for succ_bb in body[loc.block].terminator().successors() {
                    let succ = Location {
                        block: succ_bb,
                        statement_index: 0,
                    };
                    let mut state = after.clone();
                    if let Some(local) = flag_skipped_drop(body, loc.block, succ_bb) {
                        state
                            .0
                            .retain(|id| !(id.local == local && lockguard_info.contains_key(id)));
                    }
                    // Guards passed by value as `copy` arguments die on the
                    // normal-return edge of the call; on unwind the caller
                    // still owns and drops them.
                    if let TerminatorKind::Call { target, .. } = &body[loc.block].terminator().kind
                    {
                        if *target == Some(succ_bb) {
                            if let Some(kill_ids) = copy_arg_kill_map.get(&loc) {
                                state.0.retain(|id| !kill_ids.contains(id));
                            }
                        }
                    }
                    // union and reprocess if changed
                    let changed = states.get_mut(&succ).unwrap().union_in_place(state);
                    if changed {
                        worklist.push_back(succ);
                    }
                }
            }
        }
        states
    }

    /// First detect doublelock on each relation(a, b),
    /// use non-doublelock relations to build `ConflictLockGraph`.
    /// Then find the cycles in `ConflictLockGraph` as conflictlock.
    fn detect_deadlock<'a>(
        &self,
        lockguards: &LockGuardMap<'tcx>,
        callgraph: &'a CallGraph<'tcx>,
        alias_analysis: &mut AliasAnalysis<'a, 'tcx>,
    ) -> Vec<Report> {
        let mut reports = Vec::new();
        let mut conflictlock_graph = ConflictLockGraph::new();
        let mut relation_to_nodes = FxHashMap::default();
        // Canonicalize relations: a guard that is only ever moved in holds
        // the very acquisition of the guard it was moved from, so collapse
        // both sides onto the guard produced by a lock call. This keeps a
        // renamed guard's lock-order edges in the conflict graph and makes
        // the move site report under the real acquisition's spans instead
        // of as another acquisition (#129, #130).
        let mut canonical_relations: Vec<(LockGuardId, LockGuardId)> = Vec::new();
        let mut seen: FxHashSet<(LockGuardId, LockGuardId)> = FxHashSet::default();
        for (a, b) in &self.lockguard_relations {
            let ca = canonical_guard(*a, lockguards);
            let cb = canonical_guard(*b, lockguards);
            if ca != cb && seen.insert((ca, cb)) {
                canonical_relations.push((ca, cb));
            }
        }
        // Detect doublelock:
        // forall relation(a, b): deadlock(a, b) => doublelock(a, b)
        for (a, b) in &canonical_relations {
            let (possibility, reason) = deadlock_possibility(a, b, lockguards, alias_analysis);
            // A guard that is only ever moved in (never produced by a lock
            // call) does not acquire a lock itself; its lock was already
            // acquired by the guard it was moved from, and that acquisition
            // is reported through the source relation. Reporting the moved
            // guard would duplicate the same doublelock at the move site.
            let b_acquires = !lockguards[b].is_gen_only_by_move();
            match possibility {
                DeadlockPossibility::Probably | DeadlockPossibility::Possibly if b_acquires => {
                    let diagnosis = diagnose_doublelock(a, b, lockguards, callgraph, self.tcx);
                    let report = Report::DoubleLock(ReportContent::new(
                        "DoubleLock".to_owned(),
                        format!("{:?}", possibility),
                        diagnosis,
                        "The first lock is not released when acquiring the second lock".to_owned(),
                    ));
                    reports.push(report);
                }
                // A relation whose second guard is moved in duplicates the
                // source guard's relation; skip it entirely.
                DeadlockPossibility::Probably | DeadlockPossibility::Possibly => {}
                _ if NotDeadlockReason::RecursiveRead != reason
                    && NotDeadlockReason::SameSpan != reason =>
                {
                    // if unlikely doublelock, add the pair into graph to check conflictlock.
                    // A moved guard still holds its lock, so relations through
                    // it are real lock-order edges even though it never
                    // acquired the lock itself.
                    let node = conflictlock_graph.add_node((*a, *b));
                    relation_to_nodes.insert((*a, *b), node);
                }
                _ => {}
            }
        }
        // Detect conflictlock:
        // forall relation(a, b), relation(c, d): deadlock(b, c) and deadlock(d, a) => conflictlock((a, b), (c, d))
        // forall relation(a, b), relation(c, d), relation(e, f): deadlock(b, c) and deadlock(d, e) and deadlock(f, a) => conflictlock((a, b), (c, d), (e, f))
        // ...
        // In general, forall relation(a, b), relation(c, d): deadlock(b, c) => edge(relation(a, b), relation(c, d))
        // if exists a cycle, i.e., edge(r1, r2), edge(r2, r3), ..., edge(rn, r1) then conflictlock((r1, r2, r3, ..., rn))
        for ((_, a), node1) in relation_to_nodes.iter() {
            for ((b, _), node2) in relation_to_nodes.iter() {
                let (possibility, _) = deadlock_possibility(a, b, lockguards, alias_analysis);
                match possibility {
                    DeadlockPossibility::Probably | DeadlockPossibility::Possibly => {
                        conflictlock_graph.add_edge(*node1, *node2, possibility);
                    }
                    _ => {}
                };
            }
        }
        let cycle_paths = conflictlock_graph.cycle_paths();
        // Different cycle paths may denote the same conflict: e.g. a guard
        // renamed by a move adds a parallel relation to the same lock pair,
        // and petgraph enumerates every simple path. Deduplicate by the set
        // of guards a cycle involves, so one logical conflict yields one
        // report regardless of how many relation paths express it.
        let mut seen_cycle_guards: FxHashSet<BTreeSet<LockGuardId>> = FxHashSet::default();
        for path in cycle_paths {
            let guard_set: BTreeSet<LockGuardId> = path
                .iter()
                .filter_map(|relation_id| conflictlock_graph.node_weight(*relation_id))
                .flat_map(|(a, b)| [*a, *b])
                .collect();
            if !seen_cycle_guards.insert(guard_set) {
                continue;
            }
            let diagnosis = path
                .into_iter()
                .map(|relation_id| {
                    let (a, b) = conflictlock_graph.node_weight(relation_id).unwrap();
                    diagnose_one_relation(a, b, lockguards, callgraph, self.tcx)
                })
                .collect::<Vec<_>>();
            let report = Report::ConflictLock(ReportContent::new(
                "ConflictLock".to_owned(),
                "Possibly".to_owned(),
                diagnosis,
                "Locks mutually wait for each other to form a cycle".to_owned(),
            ));
            reports.push(report);
        }
        reports
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NotDeadlockReason {
    TrueDeadlock,
    RecursiveRead,
    SameSpan,
    // TODO,
}

/// Check deadlock possibility.
/// for two lockguards, first check if their types may deadlock;
/// if so, then check if they may alias.
/// Drop elaboration releases a maybe-moved guard behind its drop flag:
/// `switchInt(flag) -> [0: next, otherwise: d]` where `d` only runs `drop(guard) -> next`.
/// The `0` edge is taken only after the guard was moved out, so it is not live there.
fn flag_skipped_drop(body: &Body<'_>, block: BasicBlock, succ: BasicBlock) -> Option<Local> {
    let TerminatorKind::SwitchInt { targets, .. } = &body[block].terminator().kind else {
        return None;
    };
    if targets.all_targets().len() != 2 || targets.target_for_value(0) != succ {
        return None;
    }
    let dropping = &body[targets.otherwise()];
    let only_storage = dropping.statements.iter().all(|statement| {
        matches!(
            statement.kind,
            StatementKind::StorageLive(_) | StatementKind::StorageDead(_) | StatementKind::Nop
        )
    });
    match &dropping.terminator().kind {
        TerminatorKind::Drop { place, target, .. }
            if *target == succ && only_storage && place.projection.is_empty() =>
        {
            Some(place.local)
        }
        _ => None,
    }
}

/// All assignments whose destination is `local`, as (destination, rvalue).
fn assignments_to_local<'a, 'tcx>(
    body: &'a Body<'tcx>,
    local: Local,
) -> Vec<(Place<'tcx>, &'a Rvalue<'tcx>)> {
    let mut out = Vec::new();
    for block_data in body.basic_blocks.iter() {
        for statement in &block_data.statements {
            if let StatementKind::Assign(boxed) = &statement.kind {
                let (dest, rvalue) = &**boxed;
                if dest.local == local {
                    out.push((*dest, rvalue));
                }
            }
        }
    }
    out
}

/// Collapse a guard onto the guard that acquired the lock it holds:
/// follow `move_source` chains while the guard is only ever produced by
/// moving another guard in. A guard acquired by a lock call, or a
/// parameter with no recorded source, is its own canonical guard.
fn canonical_guard(mut id: LockGuardId, lockguards: &LockGuardMap<'_>) -> LockGuardId {
    let mut seen = FxHashSet::default();
    while let Some(info) = lockguards.get(&id) {
        if !info.is_gen_only_by_move() {
            break;
        }
        match info.move_source {
            Some(src) => {
                let next = LockGuardId::new(id.instance_id, src);
                if !seen.insert(next) {
                    break;
                }
                id = next;
            }
            None => break,
        }
    }
    id
}

fn deadlock_possibility(
    a: &LockGuardId,
    b: &LockGuardId,
    lockguards: &LockGuardMap<'_>,
    alias_analysis: &mut AliasAnalysis,
) -> (DeadlockPossibility, NotDeadlockReason) {
    let a_ty = &lockguards[a].lockguard_ty;
    let b_ty = &lockguards[b].lockguard_ty;
    if let (LockGuardTy::ParkingLotRead(_), LockGuardTy::ParkingLotRead(_)) = (a_ty, b_ty) {
        if lockguards[b].is_gen_only_by_recursive() {
            return (
                DeadlockPossibility::Unlikely,
                NotDeadlockReason::RecursiveRead,
            );
        }
    }
    // Assume that a lock in a loop or recursive functions will not deadlock with itself,
    // in which case the lock spans of the two locks are the same.
    // This may miss some bugs but can reduce many FPs.
    if lockguards[a].span == lockguards[b].span {
        return (DeadlockPossibility::Unlikely, NotDeadlockReason::SameSpan);
    }
    let possibility = match a_ty.deadlock_with(b_ty) {
        DeadlockPossibility::Probably => match alias_analysis.alias((*a).into(), (*b).into()) {
            ApproximateAliasKind::Probably => DeadlockPossibility::Probably,
            ApproximateAliasKind::Possibly => DeadlockPossibility::Possibly,
            ApproximateAliasKind::Unlikely => DeadlockPossibility::Unlikely,
            ApproximateAliasKind::Unknown => DeadlockPossibility::Unknown,
        },
        DeadlockPossibility::Possibly => match alias_analysis.alias((*a).into(), (*b).into()) {
            ApproximateAliasKind::Probably => DeadlockPossibility::Possibly,
            ApproximateAliasKind::Possibly => DeadlockPossibility::Possibly,
            ApproximateAliasKind::Unlikely => DeadlockPossibility::Unlikely,
            ApproximateAliasKind::Unknown => DeadlockPossibility::Unknown,
        },
        _ => DeadlockPossibility::Unlikely,
    };
    (possibility, NotDeadlockReason::TrueDeadlock)
}

/// Generate doublelock diagnosis.
fn diagnose_doublelock<'tcx>(
    a: &LockGuardId,
    b: &LockGuardId,
    lockguards: &LockGuardMap<'tcx>,
    callgraph: &CallGraph<'tcx>,
    tcx: TyCtxt<'tcx>,
) -> report::DeadlockDiagnosis {
    diagnose_one_relation(a, b, lockguards, callgraph, tcx)
}

/// Find all the callchains: source -> target
// e.g., for one path: source --|callsites1|--> medium --|callsites2|--> target,
// first extract callsite locations on edge, namely, [callsites1, callsites2],
// then map locations to spans [spans1, spans2].
fn track_callchains<'tcx>(
    source: InstanceId,
    target: InstanceId,
    callgraph: &CallGraph<'tcx>,
    tcx: TyCtxt<'tcx>,
) -> Vec<Vec<Vec<String>>> {
    let paths = callgraph.all_simple_paths(source, target);
    paths
        .into_iter()
        .map(|vec| {
            vec.windows(2)
                .map(|window| {
                    let (caller, callee) = (window[0], window[1]);
                    let caller_instance = match callgraph.index_to_instance(caller).unwrap() {
                        CallGraphNode::WithBody(instance) => instance,
                        n => panic!("CallGraphNode {:?} must own body", n),
                    };
                    let caller_body = tcx.instance_mir(caller_instance.def);
                    let callsites = callgraph.callsites(caller, callee).unwrap();
                    callsites
                        .into_iter()
                        .filter_map(|location| {
                            location
                                .location()
                                .map(|loc| format!("{:?}", caller_body.source_info(loc).span))
                        })
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>()
}

// Find the diagnosis info for relation(a, b), including a's ty & span, b's ty & span, and callchains.
fn diagnose_one_relation<'tcx>(
    a: &LockGuardId,
    b: &LockGuardId,
    lockguards: &LockGuardMap<'tcx>,
    callgraph: &CallGraph<'tcx>,
    tcx: TyCtxt<'tcx>,
) -> DeadlockDiagnosis {
    let a_info = &lockguards[a];
    let b_info = &lockguards[b];
    let first_lock = (
        format!("{:?}", a_info.lockguard_ty),
        format!("{:?}", a_info.span),
    );
    let second_lock = (
        format!("{:?}", b_info.lockguard_ty),
        format!("{:?}", b_info.span),
    );
    let callchains = track_callchains(a.instance_id, b.instance_id, callgraph, tcx);
    DeadlockDiagnosis::new(
        first_lock.0,
        first_lock.1,
        second_lock.0,
        second_lock.1,
        callchains,
    )
}

fn diagnose_condvar_deadlock<'tcx>(
    callsite1: (InstanceId, Location),
    callsite2: (InstanceId, Location),
    is_std_condvar: bool,
    aliased_pairs: &[(&LockGuardId, &LockGuardId)],
    lockguards: &LockGuardMap<'tcx>,
    callgraph: &CallGraph<'tcx>,
    tcx: TyCtxt<'tcx>,
) -> CondvarDeadlockDiagnosis {
    let (caller_id1, loc1) = callsite1;
    let (caller_id2, loc2) = callsite2;
    let caller_body1 = tcx.instance_mir(
        callgraph
            .index_to_instance(caller_id1)
            .unwrap()
            .instance()
            .def,
    );
    let caller_body2 = tcx.instance_mir(
        callgraph
            .index_to_instance(caller_id2)
            .unwrap()
            .instance()
            .def,
    );
    let wait_span = format!("{:?}", caller_body1.source_info(loc1).span);
    let notify_span = format!("{:?}", caller_body2.source_info(loc2).span);
    let wait_notify_locks = aliased_pairs
        .iter()
        .map(|(a, b)| {
            let a_info = &lockguards[a];
            let b_info = &lockguards[b];
            WaitNotifyLocks::new(
                format!("{:?}", a_info.lockguard_ty),
                format!("{:?}", a_info.span),
                format!("{:?}", b_info.lockguard_ty),
                format!("{:?}", b_info.span),
            )
        })
        .collect::<Vec<_>>();
    if is_std_condvar {
        CondvarDeadlockDiagnosis::new(
            "std::sync::Condvar::wait".to_owned(),
            wait_span,
            "std::sync::Condvar::notify".to_owned(),
            notify_span,
            wait_notify_locks,
        )
    } else {
        CondvarDeadlockDiagnosis::new(
            "parking_lot::Condvar::wait".to_owned(),
            wait_span,
            "parking_lot::Condvar::notify".to_owned(),
            notify_span,
            wait_notify_locks,
        )
    }
}

/// The NodeIndex in ConflictLockGraph, denoting a unique relation(a, b) in ConflictLockGraph,
/// where a and b are LockGuardId.
type RelationId = NodeIndex;

/// forall relation(a, b), relation(c, d): if b and c are probably/possibly deadlock,
/// then add edge between relation(a, b) and relation(c, d).
/// The cycles in the graph may be conflictlock bugs.
struct ConflictLockGraph {
    graph: Graph<(LockGuardId, LockGuardId), DeadlockPossibility, Directed>,
}

impl ConflictLockGraph {
    fn new() -> Self {
        Self {
            graph: Graph::new(),
        }
    }
    fn add_node(&mut self, relation: (LockGuardId, LockGuardId)) -> RelationId {
        self.graph.add_node(relation)
    }

    fn add_edge(&mut self, a: RelationId, b: RelationId, weight: DeadlockPossibility) {
        self.graph.add_edge(a, b, weight);
    }

    fn node_weight(&self, a: RelationId) -> Option<&(LockGuardId, LockGuardId)> {
        self.graph.node_weight(a)
    }

    /// Find all the back-edges in the graph.
    fn back_edges(&self) -> Vec<(RelationId, RelationId)> {
        let mut back_edges = Vec::new();
        let nodes = self.graph.node_indices();
        for start in nodes {
            depth_first_search(&self.graph, Some(start), |event| {
                match event {
                    DfsEvent::BackEdge(u, v) => {
                        if !back_edges.contains(&(u, v)) && !back_edges.contains(&(v, u)) {
                            back_edges.push((u, v));
                        }
                    }
                    DfsEvent::Finish(_, _) => {
                        return Control::Break(());
                    }
                    _ => {}
                };
                Control::Continue
            });
        }
        back_edges
    }

    /// Find all the cycles in the graph.
    fn cycle_paths(&self) -> Vec<Vec<RelationId>> {
        let mut dedup = Vec::new();
        let mut edge_sets = Vec::new();
        for (src, target) in self.back_edges() {
            // FIXME(boqin): all_simple_paths may return infinitely many paths. I think this is a bug in petgraph.
            // The issue is tracked in https://github.com/petgraph/petgraph/issues/680.
            // Before a patch is available, I limit the path number with MAX_PATH_NUM = 100. I think 100 is enough for most cases.
            const MAX_PATH_NUM: usize = 100;
            let cycle_paths =
                algo::all_simple_paths::<Vec<_>, _>(&self.graph, target, src, 0, None)
                    .take(MAX_PATH_NUM)
                    .collect::<Vec<_>>();
            for path in cycle_paths {
                // `path` forms a cycle, where adjacent nodes are directly connected and last_node connects to first_node.
                // Different `path`s beginning with different nodes may denote the same cycle if their edges are the same.
                // Thus we use `edge_sets` to deduplicate the cycle paths.
                let set = path
                    .iter()
                    .zip(path.iter().skip(1).chain(path.first()))
                    .map(|(a, b)| (*a, *b))
                    .collect::<FxHashSet<_>>();
                if !edge_sets.contains(&set) {
                    edge_sets.push(set);
                    dedup.push(path);
                }
            }
        }
        dedup
    }

    /// Print the ConflictGraph in dot format.
    #[allow(dead_code)]
    fn dot(&self) {
        println!(
            "{:?}",
            Dot::with_config(&self.graph, &[Config::GraphContentOnly])
        );
    }
}
